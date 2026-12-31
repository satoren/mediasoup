//! Threads of a Worker, and links between them.
//!
//! Each thread runs its own event loop with its own sockets, and handles some of the Transports of each
//! Router. Nothing is shared but what is here: they talk by means of messages.
//!
//! What a Producer receives goes to the Consumers handled by other threads through a link, whose ends
//! are Transports, see [`crate::rtc::transport::LinkTransport`].

use crate::fbs::channel::ChannelRequestResponseBody;
use crate::fbs::rtc as fbs;
use crate::rtc::data_message::{DataMessage, MessageFilter};
use crate::rtc::keys::{RouterKey, TransportKey};
use mio::Waker;
use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::mem;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Media and data waiting to be handled by a thread are dropped beyond it.
const MAX_QUEUED_LEN: usize = 16 * 1024 * 1024;
/// Buffers that grew more than it due to a burst are not kept.
const MAX_IDLE_LEN: usize = 1024 * 1024;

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
    Data(DataMessage, MessageFilter),
    /// The Producer or DataProducer has been paused or resumed.
    Paused(bool),
    /// New scores of the streams of the Producer, by encoding.
    Scores(Vec<u8>),
    /// The other end has been closed.
    Closed,
}

impl LinkMessage {
    /// Length of those that can be lost.
    fn droppable_len(&self) -> Option<usize> {
        match self {
            Self::Data(message, _) => Some(message.payload.len()),
            Self::Paused(_) | Self::Scores(_) | Self::Closed => None,
        }
    }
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
}

/// How to create the copy of a Producer or DataProducer in the thread that asked for it.
#[derive(Debug)]
pub(crate) enum ProducerCopy {
    Media {
        request: Box<fbs::TransportProduceRequest>,
        scores: Vec<u8>,
    },
    Data(Box<fbs::TransportProduceDataRequest>),
}

#[derive(Debug)]
pub(crate) enum Message {
    Link(LinkId, LinkMessage),
    /// RTP or RTCP packet of the given length that goes through a link, see [`Batch::packets`].
    Packet(LinkId, usize),
    /// Received through the channel for something handled by this thread.
    Channel(Vec<u8>),
    /// Request that all threads must handle, one after another. The last one replies to it.
    Broadcast {
        message: Vec<u8>,
        /// Merged one of the previous threads.
        response: Option<ChannelRequestResponseBody>,
    },
    /// The same request failed in a later thread.
    Undo(Vec<u8>),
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
    /// To be written as is into the channel. Just for the main thread.
    Output(Vec<u8>),
    /// The Worker is being closed.
    Close,
    /// A thread terminated unexpectedly. Just for the main thread.
    Failed,
}

/// Messages for a thread.
#[derive(Debug, Default)]
pub(crate) struct Batch {
    pub(crate) messages: Vec<Message>,
    /// Content of each [`Message::Packet`], one after another.
    ///
    /// NOTE: They are not in the messages because then each one would be allocated by a thread and freed
    /// by other one, and the allocator makes both wait for each other.
    pub(crate) packets: Vec<u8>,
}

impl Batch {
    fn clear(&mut self) {
        self.messages.clear();
        self.packets.clear();
        self.packets.shrink_to(MAX_IDLE_LEN);
        self.messages
            .shrink_to(MAX_IDLE_LEN / mem::size_of::<Message>());
    }
}

#[derive(Default)]
struct Queue {
    batch: Batch,
    droppable_len: usize,
}

/// What other threads send to the one that owns it.
struct Inbox {
    queue: Mutex<Queue>,
    waker: Arc<Waker>,
}

impl Inbox {
    /// `packets` is the one of [`Batch`]. Returns how many messages were dropped.
    fn push(&self, messages: impl Iterator<Item = Message>, mut packets: &[u8]) -> usize {
        let mut dropped = 0;
        let must_wake = {
            let Queue {
                batch,
                droppable_len,
            } = &mut *lock(&self.queue);
            let was_empty = batch.messages.is_empty();

            for message in messages {
                let len = match &message {
                    Message::Link(_, message) => message.droppable_len(),
                    Message::Packet(_, len) => Some(*len),
                    _ => None,
                };
                let packet = match &message {
                    Message::Packet(_, len) => {
                        let (packet, rest) = packets.split_at(*len);

                        packets = rest;
                        packet
                    }
                    _ => &[],
                };

                match len {
                    Some(len) if *droppable_len + len > MAX_QUEUED_LEN => dropped += 1,
                    len => {
                        *droppable_len += len.unwrap_or(0);
                        batch.messages.push(message);
                        batch.packets.extend_from_slice(packet);
                    }
                }
            }

            was_empty && !batch.messages.is_empty()
        };

        // Otherwise it was already told and it has not taken them yet.
        if must_wake {
            // NOTE: It just fails if the system has no resources. Nothing can be done about it.
            let _ = self.waker.wake();
        }

        dropped
    }

    /// `empty` is the batch to be filled from now on.
    fn take(&self, empty: Batch) -> Batch {
        let queue = &mut *lock(&self.queue);

        queue.droppable_len = 0;

        mem::replace(&mut queue.batch, empty)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // NOTE: What they protect is always consistent, even if a thread panicked.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Which thread handles what.
struct Directory {
    /// Thread of each entity of the Routers, by id.
    entities: HashMap<String, usize>,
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

/// Fraction of time in which a thread was busy.
#[derive(Default)]
struct Load {
    percent: AtomicUsize,
    /// Milliseconds since the Worker started.
    updated_at_ms: AtomicU64,
}

/// What all threads of a Worker share.
pub(crate) struct Threads {
    inboxes: Vec<Inbox>,
    directory: Mutex<Directory>,
    placement: Placement,
    loads: Vec<Load>,
    started_at: Instant,
    next_link_id: AtomicU64,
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
                transports: HashMap::new(),
                total_transports: vec![0; inboxes.len()],
            }),
            placement,
            loads: inboxes.iter().map(|_| Load::default()).collect(),
            inboxes,
            started_at: Instant::now(),
            next_link_id: AtomicU64::new(1),
        })
    }

    /// Percentage of time in which a thread was busy lately.
    #[cfg(test)]
    pub(crate) fn current_load(&self, thread: usize) -> usize {
        self.load(thread)
    }

    pub(crate) fn count(&self) -> usize {
        self.inboxes.len()
    }

    /// Unlike [`ThreadLinks::send()`], it does not wait for anything.
    pub(crate) fn send_now(&self, thread: usize, messages: impl Iterator<Item = Message>) {
        self.inboxes[thread].push(messages, &[]);
    }

    /// Returns `false` if there is already an entity with that id.
    #[must_use]
    pub(crate) fn add_entity(&self, id: &str, thread: usize) -> bool {
        match lock(&self.directory).entities.entry(id.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(thread);

                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub(crate) fn remove_entity(&self, id: &str) {
        lock(&self.directory).entities.remove(id);
    }

    pub(crate) fn entity_thread(&self, id: &str) -> Option<usize> {
        lock(&self.directory).entities.get(id).copied()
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
            (Some(thread), _) => *thread,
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

    fn load(&self, thread: usize) -> usize {
        let load = &self.loads[thread];
        let age = self
            .started_at
            .elapsed()
            .saturating_sub(Duration::from_millis(load.updated_at_ms.load(Relaxed)));

        if age > LOAD_VALIDITY {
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
    busy: Duration,
}

impl LoadMeter {
    pub(crate) fn new() -> Self {
        Self {
            window_started_at: Instant::now(),
            busy: Duration::ZERO,
        }
    }

    /// To be called after handling some events. `busy_since` is when the thread started to do it.
    pub(crate) fn update(&mut self, busy_since: Instant, links: &ThreadLinks) {
        let Some(member) = &links.member else {
            return;
        };
        let now = Instant::now();
        let elapsed = now - self.window_started_at;

        self.busy += now - busy_since;

        if elapsed < LOAD_WINDOW {
            return;
        }

        let load = &member.threads.loads[member.index];
        let percent = self.busy.as_secs_f64() / elapsed.as_secs_f64() * 100.0;

        load.percent.store(percent as usize, Relaxed);
        load.updated_at_ms.store(
            member.threads.started_at.elapsed().as_millis() as u64,
            Relaxed,
        );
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
    outboxes: RefCell<Vec<Batch>>,
    /// Empty one whose memory is reused.
    idle_batch: RefCell<Batch>,
    dropped: Cell<usize>,
}

impl ThreadLinks {
    pub(crate) fn new(threads: Arc<Threads>, index: usize) -> Self {
        Self {
            outboxes: RefCell::new((0..threads.count()).map(|_| Batch::default()).collect()),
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

    /// It is not sent until [`Self::flush()`] is called.
    pub(crate) fn send(&self, thread: usize, message: Message) {
        self.outboxes.borrow_mut()[thread].messages.push(message);
    }

    /// Same but for a RTP or RTCP packet.
    pub(crate) fn send_packet(&self, thread: usize, link: LinkId, data: &[u8]) {
        let batch = &mut self.outboxes.borrow_mut()[thread];

        batch.messages.push(Message::Packet(link, data.len()));
        batch.packets.extend_from_slice(data);
    }

    pub(crate) fn flush(&self) {
        let Some(member) = &self.member else {
            return;
        };

        for (inbox, batch) in member
            .threads
            .inboxes
            .iter()
            .zip(&mut *self.outboxes.borrow_mut())
        {
            if !batch.messages.is_empty() {
                let dropped = inbox.push(batch.messages.drain(..), &batch.packets);

                self.dropped.set(self.dropped.get() + dropped);
                batch.clear();
            }
        }
    }

    /// Takes everything sent by other threads. It should be given to [`Self::recycle()`] later.
    pub(crate) fn take(&self) -> Batch {
        self.member.as_ref().map_or_else(Batch::default, |member| {
            member.threads.inboxes[member.index].take(self.idle_batch.take())
        })
    }

    pub(crate) fn recycle(&self, mut batch: Batch) {
        batch.clear();
        self.idle_batch.replace(batch);
    }

    /// Packets and data not sent because the other thread was too busy, since the last call.
    pub(crate) fn take_dropped(&self) -> usize {
        self.dropped.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mio::{Events, Poll, Token};
    use slotmap::KeyData;

    const TOKEN: Token = Token(5);

    fn two_threads() -> (Vec<Poll>, Arc<Threads>, ThreadLinks, ThreadLinks) {
        let polls = vec![Poll::new().unwrap(), Poll::new().unwrap()];
        let wakers =
            [0, 1].map(|i: usize| Arc::new(Waker::new(polls[i].registry(), TOKEN).unwrap()));
        let threads = Threads::new(&wakers, Placement::Load(Limits::DEFAULT));
        let [first, second] = [0, 1].map(|index| ThreadLinks::new(Arc::clone(&threads), index));

        (polls, threads, first, second)
    }

    #[test]
    fn messages_are_sent_when_flushed() {
        let (mut polls, _threads, sender, receiver) = two_threads();
        let mut events = Events::with_capacity(4);
        let id = LinkId(1);

        for data in [&[1][..], &[2, 3]] {
            sender.send_packet(1, id, data);
        }

        assert!(receiver.take().messages.is_empty());
        sender.flush();
        polls[1]
            .poll(&mut events, Some(Duration::from_secs(10)))
            .unwrap();
        assert!(events.iter().any(|event| event.token() == TOKEN));

        let batch = receiver.take();

        assert!(matches!(
            batch.messages.as_slice(),
            [Message::Packet(_, 1), Message::Packet(_, 2)]
        ));
        assert_eq!(batch.packets, [1, 2, 3]);
        assert!(sender.take().messages.is_empty());
    }

    #[test]
    fn batches_are_reused() {
        let (_polls, _threads, sender, receiver) = two_threads();
        let mut send = |len: usize| {
            sender.send_packet(1, LinkId(1), &vec![7; len]);
            sender.flush();

            let batch = receiver.take();
            let address = batch.packets.as_ptr();

            // Nothing remains of the previous ones.
            assert_eq!(batch.messages.len(), 1);
            assert_eq!(batch.packets, vec![7; len]);
            receiver.recycle(batch);
            address
        };
        let addresses = [1000, 1000, 1000, 500].map(&mut send);

        // One is filled while the other one is handled.
        assert_eq!(addresses[0], addresses[2]);
        assert_eq!(addresses[1], addresses[3]);
        // Huge ones are not kept.
        send(MAX_IDLE_LEN * 2);
        assert!(receiver.idle_batch.borrow().packets.capacity() <= MAX_IDLE_LEN);
        assert!(sender.outboxes.borrow()[1].packets.capacity() <= MAX_IDLE_LEN);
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
            sender.send_packet(1, id, &vec![0; MAX_QUEUED_LEN / 2]);
        }

        // Others must not be lost.
        sender.send(1, Message::Link(id, LinkMessage::Closed));
        sender.flush();

        let batch = receiver.take();

        assert_eq!((sender.take_dropped(), batch.messages.len()), (1, 3));
        assert_eq!(batch.packets.len(), MAX_QUEUED_LEN);
        // There is room again.
        sender.send_packet(1, id, &vec![0; MAX_QUEUED_LEN]);
        sender.flush();
        assert_eq!(
            (sender.take_dropped(), receiver.take().messages.len()),
            (0, 1)
        );
    }

    #[test]
    fn entities_have_unique_ids() {
        let (_polls, threads, ..) = two_threads();

        assert!(threads.add_entity("a", 1));
        assert!(!threads.add_entity("a", 0));
        assert_eq!(threads.entity_thread("a"), Some(1));
        threads.remove_entity("a");
        assert_eq!(threads.entity_thread("a"), None);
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
        assert!(threads.add_entity("t4", 1));
        assert_eq!(threads.place_transport("a", "t4"), 1);
        threads.transport_removed("a", 1);
        assert!(lock(&threads.directory).transports.is_empty());
    }
}
