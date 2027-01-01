//! Threads of a Worker, and links between them.
//!
//! Each thread runs its own event loop with its own sockets, and handles some of the Transports of each
//! Router. Nothing is shared but what is here: they talk by means of messages.
//!
//! What a Producer receives goes to the Consumers handled by other threads through a link, whose ends
//! are Transports, see [`crate::rtc::transport::LinkTransport`].

use crate::channel::ChannelSocket;
use crate::error::Error;
use crate::protocol::{
    OwnerMessage, ResponseData, TransportProduceDataRequest, TransportProduceRequest, WorkerMessage,
};
use crate::rtc::data_message::{DataMessage, MessageFilter};
use crate::rtc::keys::{RouterKey, TransportKey};
use crate::rtc::port_manager::PortManager;
use mio::Waker;
use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::mem;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Media waiting to be handled by a thread is dropped beyond it, and so is data. Each one has its own
/// limit, otherwise too much media would make reliable messages be lost.
///
/// NOTE: The remaining messages are not limited. They come from the owner of the Worker or go to it, and
/// must not be lost, as it happens with the ones that do not fit in the channel.
const MAX_QUEUED_LEN: usize = 16 * 1024 * 1024;
/// Memory used by a message besides its content, including what the allocator adds to it.
const MESSAGE_OVERHEAD: usize = mem::size_of::<Message>() + 32;

/// When a Router that is in a thread goes on in other one.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) load_percent: usize,
    /// Same but about the Transports of the Router that a thread handles. They cannot be moved later,
    /// and the load that they are going to have is unknown when they are created: everybody may join a
    /// room before sending anything.
    pub(crate) router_transports: usize,
}

impl Limits {
    /// The Transports are the ones of about 10 participants, so small rooms do not need links.
    pub(crate) const DEFAULT: Self = Self {
        load_percent: 50,
        router_transports: 20,
    };
}

const LOAD_WINDOW: Duration = Duration::from_millis(500);
/// A thread with nothing to do does not update its load.
const LOAD_VALIDITY: Duration = Duration::from_millis(1500);

/// The one that talks with the owner of the Worker.
pub(crate) const MAIN_THREAD: usize = 0;

/// Identifies both ends of a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct LinkId(u64);

/// What goes through a link.
#[derive(Debug)]
pub(crate) enum LinkMessage {
    /// RTP or RTCP packet.
    Packet(Vec<u8>),
    Data(DataMessage, MessageFilter),
    /// Some messages were dropped.
    DataLost,
    /// The Producer or DataProducer has been paused or resumed.
    Paused(bool),
    /// New scores of the streams of the Producer, by encoding.
    Scores(Vec<u8>),
    /// The highest spatial layer that the Consumers of the copy want, if any.
    WantedLayer(Option<u8>),
    /// The other end has been closed.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ProducerKind {
    Media,
    Data,
}

/// Producer or DataProducer of other thread that something of this one needs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RemoteProducer {
    /// NOTE: A Router must never get those of other ones.
    pub(crate) router_id: String,
    pub(crate) kind: ProducerKind,
    pub(crate) id: String,
    /// Tells it from others that had the same id before.
    pub(crate) serial: u64,
}

/// How to create the copy of a Producer or DataProducer in the thread that asked for it.
#[derive(Debug)]
pub(crate) enum ProducerCopy {
    Media {
        request: Box<TransportProduceRequest>,
        scores: Vec<u8>,
        /// Whether each encoding has a stream.
        active_encodings: Vec<bool>,
    },
    Data(Box<TransportProduceDataRequest>),
}

#[derive(Debug)]
pub(crate) enum Message {
    Link(LinkId, LinkMessage),
    /// Sent by the owner of the Worker to something handled by this thread.
    Owner(OwnerMessage),
    /// Request that all threads must handle, one after another. The last one replies to it.
    Broadcast {
        message: OwnerMessage,
        /// Merged one of the previous threads.
        response: ResponseData,
    },
    /// The same request failed in a later thread. Each one undoes it and tells it to the previous one,
    /// so the first one replies once nothing is left.
    Undo {
        message: OwnerMessage,
        error: Error,
    },
    /// Asks for a link through which the given Producer comes.
    OpenLink {
        /// Thread that asks for it.
        thread: usize,
        producer: RemoteProducer,
    },
    /// Answer to the previous one, being `None` if there is no such Producer.
    LinkOpened {
        /// Thread of the Producer.
        thread: usize,
        producer: RemoteProducer,
        link: Option<(LinkId, ProducerCopy)>,
    },
    /// Goes through all threads and comes back to the main one, once everything that the main one sent
    /// before has been handled.
    Barrier,
    /// For the owner of the Worker. Just for the main thread.
    Output(WorkerMessage),
    /// The Worker is being closed.
    Close,
    /// A thread terminated unexpectedly. Just for the main thread.
    Failed,
}

#[derive(Default)]
struct Queue {
    messages: Vec<Message>,
    packets_len: usize,
    data_len: usize,
    /// Those that have been told that some data was lost.
    lost_data: HashSet<LinkId>,
}

/// What other threads send to the one that owns it.
struct Inbox {
    queue: Mutex<Queue>,
    waker: Arc<Waker>,
}

impl Inbox {
    /// Returns how many packets were dropped.
    fn push(&self, messages: impl Iterator<Item = Message>) -> usize {
        let mut dropped = 0;
        let must_wake = {
            let mut queue = lock(&self.queue);
            let was_empty = queue.messages.is_empty();

            for message in messages {
                match &message {
                    Message::Link(_, LinkMessage::Packet(data)) => {
                        let len = data.len() + MESSAGE_OVERHEAD;

                        if queue.packets_len + len > MAX_QUEUED_LEN {
                            dropped += 1;

                            continue;
                        }

                        queue.packets_len += len;
                    }
                    Message::Link(id, LinkMessage::Data(data, filter)) => {
                        let len = data.payload.len()
                            + mem::size_of_val(filter.subchannels.as_slice())
                            + MESSAGE_OVERHEAD;

                        if queue.data_len + len > MAX_QUEUED_LEN {
                            // The application must know it, as when the SCTP buffer is full.
                            if queue.lost_data.insert(*id) {
                                queue
                                    .messages
                                    .push(Message::Link(*id, LinkMessage::DataLost));
                            }

                            continue;
                        }

                        queue.data_len += len;
                    }
                    _ => {}
                }

                queue.messages.push(message);
            }

            was_empty && !queue.messages.is_empty()
        };

        // Otherwise it was already told and it has not taken them yet.
        if must_wake {
            // NOTE: It just fails if the system has no resources. Nothing can be done about it.
            let _ = self.waker.wake();
        }

        dropped
    }

    fn take(&self) -> Vec<Message> {
        mem::take(&mut *lock(&self.queue)).messages
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // NOTE: What they protect is always consistent, even if a thread panicked.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Entity {
    pub(crate) thread: usize,
    /// Different in each one, even if they have the same id.
    pub(crate) serial: u64,
}

/// Which thread handles what.
struct Directory {
    /// Those of the Routers, by id, along with the id of their Router.
    entities: HashMap<String, (Entity, String)>,
    next_entity_serial: u64,
    /// Transports that each thread has of each Router, by id.
    transports: HashMap<String, Vec<usize>>,
    /// Same of all Routers.
    total_transports: Vec<usize>,
}

/// How to choose the thread of a new Transport.
pub(crate) enum Placement {
    /// Keep Routers in as few threads as possible, since links have a cost, unless they are busy.
    Load(Limits),
    /// Each one in the next thread, to test links as much as possible.
    RoundRobin(AtomicUsize),
}

/// It is waiting for events.
const NOT_BUSY: u64 = u64::MAX;

/// Fraction of time in which a thread was busy.
struct Load {
    percent: AtomicUsize,
    /// Milliseconds since the Worker started.
    updated_at_ms: AtomicU64,
    /// Same but of when it started to handle the current events, or [`NOT_BUSY`].
    busy_since_ms: AtomicU64,
}

/// What all threads of a Worker share.
pub(crate) struct Threads {
    inboxes: Vec<Inbox>,
    directory: Mutex<Directory>,
    placement: Placement,
    loads: Vec<Load>,
    started_at: Instant,
    next_link_id: AtomicU64,
    pub(crate) port_manager: Arc<Mutex<PortManager>>,
}

impl Threads {
    /// Takes the waker of the event loop of each thread, being the first one the main thread. It tells
    /// them that [`ThreadLinks::take()`] must be called.
    pub(crate) fn new(wakers: &[Arc<Waker>], placement: Placement) -> Arc<Self> {
        let inboxes: Vec<_> = wakers
            .iter()
            .map(|waker| Inbox {
                queue: Mutex::default(),
                waker: Arc::clone(waker),
            })
            .collect();

        Arc::new(Self {
            directory: Mutex::new(Directory {
                entities: HashMap::new(),
                next_entity_serial: 0,
                transports: HashMap::new(),
                total_transports: vec![0; inboxes.len()],
            }),
            placement,
            loads: inboxes
                .iter()
                .map(|_| Load {
                    percent: AtomicUsize::new(0),
                    updated_at_ms: AtomicU64::new(0),
                    busy_since_ms: AtomicU64::new(NOT_BUSY),
                })
                .collect(),
            inboxes,
            started_at: Instant::now(),
            next_link_id: AtomicU64::new(1),
            port_manager: Arc::default(),
        })
    }

    pub(crate) fn count(&self) -> usize {
        self.inboxes.len()
    }

    pub(crate) fn waker(&self, thread: usize) -> &Arc<Waker> {
        &self.inboxes[thread].waker
    }

    /// Unlike [`ThreadLinks::send()`], it does not wait for anything.
    pub(crate) fn send_now(&self, thread: usize, messages: impl Iterator<Item = Message>) {
        self.inboxes[thread].push(messages);
    }

    /// Returns `false` if there is already an entity with that id.
    #[must_use]
    pub(crate) fn add_entity(&self, router_id: &str, id: &str, thread: usize) -> bool {
        let directory = &mut *lock(&self.directory);

        match directory.entities.entry(id.to_owned()) {
            Entry::Vacant(entry) => {
                let entity = Entity {
                    thread,
                    serial: directory.next_entity_serial,
                };

                entry.insert((entity, router_id.to_owned()));
                directory.next_entity_serial += 1;

                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub(crate) fn remove_entity(&self, id: &str) {
        lock(&self.directory).entities.remove(id);
    }

    pub(crate) fn entity(&self, id: &str) -> Option<Entity> {
        lock(&self.directory)
            .entities
            .get(id)
            .map(|(entity, _)| *entity)
    }

    /// Id of the Router of an entity.
    pub(crate) fn router_of_entity(&self, id: &str) -> Option<String> {
        lock(&self.directory)
            .entities
            .get(id)
            .map(|(_, router_id)| router_id.clone())
    }

    pub(crate) fn entity_thread(&self, id: &str) -> Option<usize> {
        self.entity(id).map(|entity| entity.thread)
    }

    /// To be called when a Transport is closed, or if it could not be created.
    pub(crate) fn transport_removed(&self, router_id: &str, thread: usize) {
        let directory = &mut *lock(&self.directory);

        if let Some(counts) = directory.transports.get_mut(router_id) {
            counts[thread] -= 1;
            directory.total_transports[thread] -= 1;

            if counts.iter().all(|count| *count == 0) {
                directory.transports.remove(router_id);
            }
        }
    }

    /// Chooses the thread of a new Transport of the given Router. It counts from now on, since many of
    /// them may be requested at once.
    pub(crate) fn place_transport(&self, router_id: &str, id: &str) -> usize {
        let directory = &mut *lock(&self.directory);
        let counts = directory
            .transports
            .entry(router_id.to_owned())
            .or_insert_with(|| vec![0; self.count()]);
        let thread = match (directory.entities.get(id), &self.placement) {
            // It is going to fail there.
            (Some((entity, _)), _) => entity.thread,
            (None, Placement::RoundRobin(next)) => next.fetch_add(1, Relaxed) % self.count(),
            (None, Placement::Load(limits)) => choose_thread(
                *limits,
                &(0..self.count())
                    .map(|thread| Candidate {
                        load: self.load(thread),
                        router_transports: counts[thread],
                        total_transports: directory.total_transports[thread],
                    })
                    .collect::<Vec<_>>(),
            ),
        };

        counts[thread] += 1;
        directory.total_transports[thread] += 1;

        thread
    }

    fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn load(&self, thread: usize) -> usize {
        let load = &self.loads[thread];
        let since = |ms: &AtomicU64| {
            let started_at = Duration::from_millis(ms.load(Relaxed));

            self.started_at.elapsed().saturating_sub(started_at)
        };

        // NOTE: It does not update its load until it ends.
        if since(&load.busy_since_ms) > LOAD_WINDOW {
            100
        } else if since(&load.updated_at_ms) > LOAD_VALIDITY {
            0
        } else {
            load.percent.load(Relaxed)
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    /// Percentage.
    load: usize,
    router_transports: usize,
    total_transports: usize,
}

fn choose_thread(limits: Limits, candidates: &[Candidate]) -> usize {
    let indexed = || candidates.iter().enumerate();
    // Fill the threads already used by the Router one by one.
    let used = indexed()
        .filter(|(_, it)| {
            (1..limits.router_transports).contains(&it.router_transports)
                && it.load < limits.load_percent
        })
        .max_by_key(|(_, it)| it.router_transports);

    used.or_else(|| {
        indexed()
            // Small differences of load mean nothing.
            .min_by_key(|(_, it)| (it.load / 10, it.total_transports))
    })
    .map_or(MAIN_THREAD, |(thread, _)| thread)
}

/// Measures the load of a thread.
pub(crate) struct LoadMeter {
    window_started_at: Instant,
    busy_since: Instant,
    busy: Duration,
}

impl LoadMeter {
    pub(crate) fn new() -> Self {
        Self {
            window_started_at: Instant::now(),
            busy_since: Instant::now(),
            busy: Duration::ZERO,
        }
    }

    /// To be called before handling some events.
    pub(crate) fn start(&mut self, links: &ThreadLinks) {
        if let Some(Member { threads, index }) = &links.member {
            self.busy_since = Instant::now();
            threads.loads[*index]
                .busy_since_ms
                .store(threads.elapsed_ms(), Relaxed);
        }
    }

    /// To be called after handling them.
    pub(crate) fn end(&mut self, links: &ThreadLinks) {
        let Some(member) = &links.member else {
            return;
        };
        let load = &member.threads.loads[member.index];

        let now = Instant::now();
        let elapsed = now - self.window_started_at;

        self.busy += now - self.busy_since;

        if elapsed < LOAD_WINDOW {
            load.busy_since_ms.store(NOT_BUSY, Relaxed);

            return;
        }

        let percent = self.busy.as_secs_f64() / elapsed.as_secs_f64() * 100.0;

        load.percent.store(percent as usize, Relaxed);
        load.updated_at_ms
            .store(member.threads.elapsed_ms(), Relaxed);
        load.busy_since_ms.store(NOT_BUSY, Relaxed);
        self.window_started_at = now;
        self.busy = Duration::ZERO;
    }
}

struct Member {
    threads: Arc<Threads>,
    index: usize,
}

/// What a thread needs to talk with the others.
#[derive(Default)]
pub(crate) struct ThreadLinks {
    /// `None` if there are no other threads.
    member: Option<Member>,
    /// Ends of links that belong to this thread.
    ends: RefCell<HashMap<LinkId, (RouterKey, TransportKey)>>,
    /// What is being sent to each thread.
    outboxes: RefCell<Vec<Vec<Message>>>,
    /// Ids of closed entities that are still in the directory.
    closed_entities: RefCell<HashSet<String>>,
    dropped: Cell<usize>,
    /// Messages of other threads that have yet to be handled.
    received: RefCell<VecDeque<Message>>,
}

impl ThreadLinks {
    pub(crate) fn new(threads: Arc<Threads>, index: usize) -> Self {
        Self {
            outboxes: RefCell::new((0..threads.count()).map(|_| Vec::new()).collect()),
            member: Some(Member { threads, index }),
            ..Default::default()
        }
    }

    /// `None` if there are no other threads.
    pub(crate) fn threads(&self) -> Option<&Arc<Threads>> {
        self.member.as_ref().map(|member| &member.threads)
    }

    /// Index of this thread.
    pub(crate) fn index(&self) -> usize {
        self.member
            .as_ref()
            .map_or(MAIN_THREAD, |member| member.index)
    }

    /// Creates an end of a new link, whose other end must use the returned id.
    pub(crate) fn add_end(&self, owner: (RouterKey, TransportKey)) -> Option<LinkId> {
        let id = LinkId(self.threads()?.next_link_id.fetch_add(1, Relaxed));

        self.ends.borrow_mut().insert(id, owner);

        Some(id)
    }

    /// Returns `false` if there is already one with the same id. It must never be replaced, since the
    /// media of a Router would go to other one.
    #[must_use]
    pub(crate) fn add_other_end(&self, id: LinkId, owner: (RouterKey, TransportKey)) -> bool {
        match self.ends.borrow_mut().entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(owner);

                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub(crate) fn remove_end(&self, id: LinkId) {
        self.ends.borrow_mut().remove(&id);
    }

    /// `None` if it has been closed.
    pub(crate) fn end(&self, id: LinkId) -> Option<(RouterKey, TransportKey)> {
        self.ends.borrow().get(&id).copied()
    }

    /// Returns `false` if there is already an entity with that id. Nothing is done if there are no other
    /// threads.
    #[must_use]
    pub(crate) fn add_entity(&self, router_id: &str, id: &str) -> bool {
        self.member
            .as_ref()
            .is_none_or(|Member { threads, index }| {
                // It was in this thread, so it is known that it is closed.
                if self.closed_entities.borrow_mut().remove(id) {
                    threads.remove_entity(id);
                }

                threads.add_entity(router_id, id, *index)
            })
    }

    /// Its id cannot be used by other threads until [`Self::flush()`] is called. Otherwise it could be
    /// used in one that has not been told yet that its copy of a Producer must be closed.
    pub(crate) fn remove_entity(&self, id: &str) {
        if self.member.is_some() {
            self.closed_entities.borrow_mut().insert(id.to_owned());
        }
    }

    /// Channel of a thread other than the main one, which is who can talk with the owner of the Worker.
    pub(crate) fn channel(self: &Rc<Self>) -> ChannelSocket {
        let this = Rc::clone(self);

        ChannelSocket::new(move |message| this.send(MAIN_THREAD, Message::Output(message)))
    }

    /// It is not sent until [`Self::flush()`] is called.
    pub(crate) fn send(&self, thread: usize, message: Message) {
        self.outboxes.borrow_mut()[thread].push(message);
    }

    pub(crate) fn flush(&self) {
        let Some(member) = &self.member else {
            return;
        };

        let mut outboxes = self.outboxes.borrow_mut();
        let mut send = |thread: usize| {
            let messages = &mut outboxes[thread];

            if !messages.is_empty() {
                let dropped = member.threads.inboxes[thread].push(messages.drain(..));

                self.dropped.set(self.dropped.get() + dropped);
            }
        };

        (MAIN_THREAD + 1..member.threads.inboxes.len()).for_each(&mut send);

        for id in self.closed_entities.borrow_mut().drain() {
            member.threads.remove_entity(&id);
        }

        // NOTE: The last one, since the owner of the Worker can use those ids again once it gets the
        // replies. Its own copies are not a problem because after closing something it waits for all
        // threads before handling the next request, see `Barrier`.
        send(MAIN_THREAD);
    }

    /// Next message sent by other threads. Once there are no more the waker tells when there are.
    pub(crate) fn next(&self) -> Option<Message> {
        let member = self.member.as_ref()?;
        let mut received = self.received.borrow_mut();

        if received.is_empty() {
            *received = member.threads.inboxes[member.index].take().into();
        }

        received.pop_front()
    }

    #[cfg(test)]
    pub(crate) fn take(&self) -> Vec<Message> {
        std::iter::from_fn(|| self.next()).collect()
    }

    /// Packets not sent because the other thread was too busy, since the last call.
    pub(crate) fn take_dropped(&self) -> usize {
        self.dropped.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mio::{Events, Poll, Token};
    use slotmap::KeyData;
    use std::sync::mpsc;
    use std::{hint, thread};

    const TOKEN: Token = Token(5);

    fn two_threads() -> (Vec<Poll>, Arc<Threads>, ThreadLinks, ThreadLinks) {
        let polls = vec![Poll::new().unwrap(), Poll::new().unwrap()];
        let wakers =
            [0, 1].map(|i: usize| Arc::new(Waker::new(polls[i].registry(), TOKEN).unwrap()));
        let threads = Threads::new(&wakers, Placement::Load(Limits::DEFAULT));
        let [first, second] = [0, 1].map(|index| ThreadLinks::new(Arc::clone(&threads), index));

        (polls, threads, first, second)
    }

    fn packet(id: LinkId, data: &[u8]) -> Message {
        Message::Link(id, LinkMessage::Packet(data.to_vec()))
    }

    #[test]
    fn messages_are_sent_when_flushed() {
        let (mut polls, _threads, sender, receiver) = two_threads();
        let mut events = Events::with_capacity(4);
        let id = LinkId(1);

        for data in [[1], [2]] {
            sender.send(1, packet(id, &data));
        }

        assert!(receiver.take().is_empty());
        sender.flush();
        polls[1]
            .poll(&mut events, Some(Duration::from_secs(10)))
            .unwrap();
        assert!(events.iter().any(|event| event.token() == TOKEN));
        assert!(matches!(
            receiver.take().as_slice(),
            [
                Message::Link(_, LinkMessage::Packet(first)),
                Message::Link(_, LinkMessage::Packet(second))
            ] if first == &[1] && second == &[2]
        ));
        assert!(sender.take().is_empty());
    }

    /// Once the main thread knows that something was closed its id can be used.
    #[test]
    fn ids_are_released_before_telling_the_main_thread() {
        let (_polls, threads, _, _) = two_threads();
        let (reuse, reused) = mpsc::channel::<()>();
        let other = thread::spawn({
            let threads = Arc::clone(&threads);

            move || {
                let links = ThreadLinks::new(threads, 1);

                while reused.recv().is_ok() {
                    // It may not be the first one who notices that it is not in use.
                    while !links.add_entity("router", "id") {
                        thread::yield_now();
                    }

                    links.remove_entity("id");
                    links.send(MAIN_THREAD, packet(LinkId(1), &[1]));
                    links.flush();
                }
            }
        });

        for _ in 0..20_000 {
            reuse.send(()).unwrap();

            while threads.inboxes[MAIN_THREAD].take().is_empty() {
                hint::spin_loop();
            }

            assert!(threads.add_entity("router", "id", MAIN_THREAD));
            threads.remove_entity("id");
        }

        drop(reuse);
        other.join().unwrap();
    }

    #[test]
    fn too_much_media_does_not_drop_data() {
        let (_polls, _threads, sender, receiver) = two_threads();
        let id = LinkId(1);
        let len = MAX_QUEUED_LEN / 2 - MESSAGE_OVERHEAD;
        let data = || {
            let message = DataMessage {
                ppid: 51,
                payload: vec![0; len],
            };

            Message::Link(id, LinkMessage::Data(message, MessageFilter::default()))
        };

        for _ in 0..3 {
            sender.send(1, packet(id, &vec![0; len]));
        }

        for _ in 0..5 {
            sender.send(1, data());
        }

        sender.flush();
        assert_eq!(sender.take_dropped(), 1);
        // The receiver knows that some were lost.
        assert!(matches!(
            receiver.take().as_slice(),
            [
                Message::Link(_, LinkMessage::Packet(_)),
                Message::Link(_, LinkMessage::Packet(_)),
                Message::Link(_, LinkMessage::Data(..)),
                Message::Link(_, LinkMessage::Data(..)),
                Message::Link(_, LinkMessage::DataLost),
            ]
        ));

        // There is room again.
        sender.send(1, data());
        sender.flush();
        assert!(matches!(
            receiver.take().as_slice(),
            [Message::Link(_, LinkMessage::Data(..))]
        ));
    }

    #[test]
    fn load_of_a_stuck_thread() {
        let (_polls, threads, _first, second) = two_threads();
        let mut meter = LoadMeter::new();

        // It has nothing to do.
        meter.start(&second);
        meter.end(&second);
        assert_eq!(threads.load(1), 0);

        // It has not finished yet, so it could not tell its load.
        meter.start(&second);
        thread::sleep(LOAD_WINDOW + Duration::from_millis(50));
        assert_eq!(threads.load(1), 100);
        assert_eq!(threads.load(0), 0);

        meter.end(&second);
        assert!(threads.load(1) > 50);

        // And then nothing else.
        thread::sleep(LOAD_VALIDITY + Duration::from_millis(50));
        assert_eq!(threads.load(1), 0);
    }

    #[test]
    fn ends_are_never_replaced() {
        let (_polls, _threads, first, second) = two_threads();
        let owner = |id| {
            (
                RouterKey::from(KeyData::from_ffi(id)),
                TransportKey::from(KeyData::from_ffi(1)),
            )
        };
        let id = first.add_end(owner(1)).unwrap();

        assert_ne!(first.add_end(owner(1)), Some(id));
        assert!(second.add_other_end(id, owner(1)));
        assert!(!second.add_other_end(id, owner(2)));
        assert_eq!(second.end(id), Some(owner(1)));
        second.remove_end(id);
        assert_eq!(second.end(id), None);
    }

    #[test]
    fn queue_is_bounded() {
        let (_polls, _threads, sender, receiver) = two_threads();
        let id = LinkId(1);

        for _ in 0..3 {
            sender.send(
                1,
                packet(id, &vec![0; MAX_QUEUED_LEN / 2 - MESSAGE_OVERHEAD]),
            );
        }

        // Others must not be lost.
        sender.send(1, Message::Link(id, LinkMessage::Closed));
        sender.flush();
        assert_eq!((sender.take_dropped(), receiver.take().len()), (1, 3));
        // There is room again.
        sender.send(1, packet(id, &vec![0; MAX_QUEUED_LEN - MESSAGE_OVERHEAD]));
        sender.flush();
        assert_eq!((sender.take_dropped(), receiver.take().len()), (0, 1));
    }

    /// What is accounted is the used memory rather than the length of the content.
    #[test]
    fn queue_of_tiny_messages_is_bounded() {
        let (_polls, _threads, sender, receiver) = two_threads();
        let max = MAX_QUEUED_LEN / MESSAGE_OVERHEAD;

        for _ in 0..max + 100 {
            let message = DataMessage {
                ppid: 51,
                payload: vec![0],
            };

            for id in [LinkId(1), LinkId(2)] {
                sender.send(1, packet(id, &[0]));
                sender.send(
                    1,
                    Message::Link(
                        id,
                        LinkMessage::Data(message.clone(), MessageFilter::default()),
                    ),
                );
            }
        }

        sender.flush();
        assert!(sender.take_dropped() > max);

        let messages = receiver.take();
        let num_lost = messages
            .iter()
            .filter(|message| matches!(message, Message::Link(_, LinkMessage::DataLost)))
            .count();

        // Once per link.
        assert_eq!(num_lost, 2);
        assert!(messages.len() <= 2 * max + num_lost);
    }

    #[test]
    fn entities_have_unique_ids() {
        let (_polls, threads, ..) = two_threads();

        assert!(threads.add_entity("router", "a", 1));
        assert!(!threads.add_entity("router", "a", 0));
        assert_eq!(threads.entity_thread("a"), Some(1));
        threads.remove_entity("a");
        assert_eq!(threads.entity_thread("a"), None);
    }

    #[test]
    fn ids_are_released_when_flushed() {
        let (_polls, threads, first, second) = two_threads();

        assert!(first.add_entity("router", "a"));
        assert!(!first.add_entity("router", "a") && !second.add_entity("router", "a"));

        let entity = threads.entity("a").unwrap();

        first.send(1, Message::Link(LinkId(1), LinkMessage::Closed));
        first.remove_entity("a");
        // The other thread does not know it yet.
        assert!(!second.add_entity("router", "a"));
        assert_eq!(second.take().len(), 0);

        // But this one does. It is not the same one.
        assert!(first.add_entity("router", "a"));

        let other = threads.entity("a").unwrap();

        assert_eq!(other.thread, entity.thread);
        assert_ne!(other.serial, entity.serial);
        first.flush();
        assert_eq!(threads.entity("a"), Some(other));

        first.remove_entity("a");
        first.flush();
        assert_eq!(second.take().len(), 1);
        assert!(second.add_entity("router", "a"));
    }

    #[test]
    fn routers_use_as_few_threads_as_possible() {
        let choose = |candidates: &[(usize, usize, usize)]| {
            choose_thread(
                Limits::DEFAULT,
                &candidates
                    .iter()
                    .map(|(load, router_transports, total_transports)| Candidate {
                        load: *load,
                        router_transports: *router_transports,
                        total_transports: *total_transports,
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let full = Limits::DEFAULT.router_transports;

        // New ones go to the least busy thread and, if similar, to the one with less Transports.
        assert_eq!(choose(&[(30, 0, 1), (10, 0, 9)]), 1);
        assert_eq!(choose(&[(3, 0, 4), (5, 0, 2)]), 1);
        // The rest of their Transports too, even if there are others less busy.
        assert_eq!(choose(&[(0, 0, 0), (40, 1, 9)]), 1);
        // Until there is no room.
        assert_eq!(
            choose(&[(0, 0, 0), (Limits::DEFAULT.load_percent, 1, 9)]),
            0
        );
        assert_eq!(choose(&[(0, 0, 0), (0, full, full)]), 0);
        // The second one is also filled before using a third one.
        assert_eq!(choose(&[(0, full, full), (20, 5, 5), (0, 0, 0)]), 1);
        // There is no room at all.
        assert_eq!(choose(&[(90, full, full), (70, full, full)]), 1);
    }

    #[test]
    fn transports_are_counted() {
        let (_polls, threads, ..) = two_threads();

        // Both of the same Router, and then other one.
        assert_eq!(threads.place_transport("a", "t1"), 0);
        assert_eq!(threads.place_transport("a", "t2"), 0);
        assert_eq!(threads.place_transport("b", "t3"), 1);

        for (router, thread) in [("a", 0), ("a", 0), ("b", 1)] {
            threads.transport_removed(router, thread);
        }

        // The id is already used.
        assert!(threads.add_entity("router", "t4", 1));
        assert_eq!(threads.place_transport("a", "t4"), 1);
        threads.transport_removed("a", 1);
        assert!(lock(&threads.directory).transports.is_empty());
    }
}
