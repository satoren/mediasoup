//! Worker and its event loop.

use crate::channel::{ChannelRequest, ChannelSocket, HandlerId, Waker, WorkerInput};
use crate::error::{ms_new_error, ms_new_not_found_error, Result};
use crate::logger::{self, ms_error};
use crate::net::NetEvent;
use crate::protocol::{
    OwnerMessage, OwnerMessageBody, OwnerNotification, RequestBody, ResponseData,
    WorkerNotification,
};
use crate::rtc::dtls::DtlsContext;
use crate::rtc::keys::{RouterKey, WebRtcServerKey};
use crate::rtc::router::Router;
use crate::rtc::web_rtc_server::WebRtcServer;
use crate::settings::{self, Settings};
use crate::shared::{Shared, SocketOwner};
use crate::sys;
use crate::threads::{
    Limits, LoadMeter, Message, Placement, RemoteProducer, ThreadLinks, Threads, MAIN_THREAD,
};
use crate::types::WorkerDump;
use mio::event::Event;
use mio::{Events, Poll, Token};
use slotmap::SlotMap;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::AtomicUsize;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{io, iter, mem, panic, process};

mod dispatch;
#[cfg(test)]
mod tests;

use dispatch::creates_transport;

const MS_CLASS: &str = "Worker";

/// There may be messages of the owner or of other threads.
const WAKER_TOKEN: Token = Token(0);

const EVENTS_CAPACITY: usize = 1024;

/// Messages of the owner, or of other threads, handled before giving a chance to sockets and timers. Otherwise an
/// application that sends a lot of data through direct transports, or a thread that forwards more than
/// this one can handle, would delay everything else.
const MAX_MESSAGES_AT_ONCE: usize = 32;

/// Runs a Worker until it is closed.
pub(crate) fn run(channel: &Rc<ChannelSocket>, input: impl WorkerInput) -> io::Result<()> {
    // NOTE: It is just to run any test with several threads, so it is not a setting.
    let test_threads = std::env::var("MEDIASOUP_TEST_THREADS")
        .ok()
        .and_then(|value| value.parse().ok());
    let placement = if test_threads.is_some() {
        Placement::RoundRobin(AtomicUsize::new(0))
    } else {
        Placement::Load(Limits::DEFAULT)
    };

    run_threads(
        channel,
        input,
        test_threads.unwrap_or(settings::initial().num_threads),
        placement,
    )
}

fn run_threads(
    channel: &Rc<ChannelSocket>,
    input: impl WorkerInput,
    num_threads: usize,
    placement: Placement,
) -> io::Result<()> {
    let mut polls = (0..num_threads)
        .map(|_| Poll::new())
        .collect::<io::Result<VecDeque<_>>>()?;
    let wakers = create_wakers(&polls)?;
    let threads = if num_threads > 1 {
        Some(Threads::new(&wakers, placement))
    } else {
        None
    };
    let (Some(poll), Some(waker)) = (polls.pop_front(), wakers.first()) else {
        return Err(io::Error::other("no threads"));
    };

    // The owner only knows the waker once we read, so do it as soon as the loop starts.
    waker.wake()?;

    let links = threads.as_ref().map_or_else(Rc::default, |threads| {
        Rc::new(ThreadLinks::new(Arc::clone(threads), MAIN_THREAD))
    });
    let mut event_loop = EventLoop::new(poll, Rc::clone(channel), links)?;
    // NOTE: If something fails or panics from now on, they are terminated when it is dropped.
    let mut other_threads = OtherThreads::default();

    if let Some(threads) = threads {
        other_threads.spawn(&settings::initial(), &threads, polls)?;
    }

    // Tell the other side that we are running.
    channel.notify(process::id().to_string(), WorkerNotification::WorkerRunning);

    event_loop.run(input, &Waker::new(waker))?;

    let result = other_threads.join();

    // What they sent until the end.
    while event_loop.worker.handle_thread_messages() {}

    channel.close();

    result
}

/// The one of each event loop, which can only have one.
fn create_wakers<'a>(
    polls: impl IntoIterator<Item = &'a Poll>,
) -> io::Result<Vec<Arc<mio::Waker>>> {
    polls
        .into_iter()
        .map(|poll| mio::Waker::new(poll.registry(), WAKER_TOKEN).map(Arc::new))
        .collect()
}

/// Threads of a Worker other than the main one, which are terminated when this is dropped.
#[derive(Default)]
struct OtherThreads {
    threads: Option<Arc<Threads>>,
    handles: Vec<JoinHandle<io::Result<()>>>,
}

impl OtherThreads {
    /// Takes the event loop of each one. It does not return until all of them are running, so a failure
    /// is known before telling the owner of the Worker that it works.
    fn spawn(
        &mut self,
        settings: &Settings,
        threads: &Arc<Threads>,
        polls: impl IntoIterator<Item = Poll>,
    ) -> io::Result<()> {
        let (ready_sender, ready_receiver) = mpsc::channel();

        self.threads = Some(Arc::clone(threads));

        for (index, poll) in (MAIN_THREAD + 1..).zip(polls) {
            let (settings, threads) = (settings.clone(), Arc::clone(threads));
            let ready = ready_sender.clone();
            let handle = thread::Builder::new()
                .name(format!("mediasoup-{index}"))
                .spawn(move || run_other_thread(settings, threads, index, poll, ready))?;

            self.handles.push(handle);
        }

        // So just the threads have it, and they drop it if they fail.
        drop(ready_sender);

        if ready_receiver.iter().count() == self.handles.len() {
            Ok(())
        } else {
            self.join()?;

            Err(io::Error::other("a thread could not start"))
        }
    }

    /// Waits for them to terminate, and panics if any of them did it.
    fn join(&mut self) -> io::Result<()> {
        if let Some(threads) = &self.threads {
            for thread in MAIN_THREAD + 1..threads.count() {
                threads.send_now(thread, iter::once(Message::Close));
            }
        }

        // NOTE: All of them must be joined.
        let results: Vec<_> = self.handles.drain(..).map(JoinHandle::join).collect();

        for result in results {
            result.unwrap_or_else(|error| {
                if thread::panicking() {
                    Ok(())
                } else {
                    panic::resume_unwind(error)
                }
            })?;
        }

        Ok(())
    }
}

impl Drop for OtherThreads {
    fn drop(&mut self) {
        if !self.handles.is_empty() {
            let _ = self.join();
        }
    }
}

fn run_other_thread(
    settings: Settings,
    threads: Arc<Threads>,
    index: usize,
    poll: Poll,
    ready: mpsc::Sender<()>,
) -> io::Result<()> {
    /// The owner only talks with the main thread.
    struct NoInput;

    impl WorkerInput for NoInput {
        fn next(&mut self, _waker: &Waker) -> Option<OwnerMessage> {
            None
        }
    }

    /// If this thread terminates the Worker cannot go on.
    struct Guard(Rc<ThreadLinks>);

    impl Drop for Guard {
        fn drop(&mut self) {
            // NOTE: It is ignored if the Worker is already being closed.
            self.0.send(MAIN_THREAD, Message::Failed);
            self.0.flush();
        }
    }

    let waker = Waker::new(threads.waker(index));
    let links = Rc::new(ThreadLinks::new(threads, index));
    let _guard = Guard(Rc::clone(&links));
    let channel = Rc::new(links.channel());

    logger::set_channel(Some(Rc::clone(&channel)));
    settings::apply(settings).map_err(|error| io::Error::other(error.to_string()))?;

    let mut event_loop = EventLoop::new(poll, channel, Rc::clone(&links))?;

    links.flush();
    // NOTE: It is only gone if the Worker is being closed.
    let _ = ready.send(());

    drop(ready);
    event_loop.run(NoInput, &waker)
}

/// The one of a thread.
struct EventLoop {
    poll: Poll,
    worker: Worker,
}

impl EventLoop {
    fn new(poll: Poll, channel: Rc<ChannelSocket>, links: Rc<ThreadLinks>) -> io::Result<Self> {
        let dtls_context = match settings::dtls_files() {
            Some(files) => DtlsContext::from_files(&files.certificate, &files.private_key),
            None => DtlsContext::generate(),
        }
        .map_err(|error| io::Error::other(error.to_string()))?;
        let shared = Shared::new(channel, poll.registry().try_clone()?, dtls_context, links);

        Ok(Self {
            poll,
            worker: Worker::new(Rc::new(shared)),
        })
    }

    /// Runs until the Worker is closed.
    fn run(&mut self, mut input: impl WorkerInput, waker: &Waker) -> io::Result<()> {
        let Self { poll, worker } = self;
        let mut events = Events::with_capacity(EVENTS_CAPACITY);
        let mut load_meter = LoadMeter::new();
        // Whether there may be messages of the owner, about which the waker will not tell again.
        let mut has_messages = false;
        // Same with those of other threads.
        let mut has_thread_messages = false;

        while !worker.closed {
            let timeout = if has_messages || has_thread_messages {
                Some(Duration::ZERO)
            } else {
                worker.poll_timeout()
            };

            match poll.poll(&mut events, timeout) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }

            load_meter.start(&worker.shared.threads);

            worker.handle_timeout();

            for event in &events {
                match event.token() {
                    WAKER_TOKEN => {
                        has_messages = true;
                        has_thread_messages = true;
                    }
                    _ => worker.handle_net_event(event),
                }

                if worker.closed {
                    break;
                }
            }

            if has_thread_messages && !worker.closed {
                has_thread_messages = worker.handle_thread_messages();
            }

            if has_messages && !worker.closed {
                has_messages = worker.handle_messages(&mut input, waker);
            }

            load_meter.end(&worker.shared.threads);
        }

        Ok(())
    }
}

struct Worker {
    shared: Rc<Shared>,
    routers: SlotMap<RouterKey, Router>,
    web_rtc_servers: SlotMap<WebRtcServerKey, WebRtcServer>,
    /// Requests waiting for a Producer of other thread.
    parked_messages: HashMap<RemoteProducer, Vec<OwnerMessage>>,
    /// Whether other threads may not have closed yet something that was requested to be closed. Just used
    /// by the main thread, as the following ones.
    is_closing_entities: bool,
    /// Same but of something that is in all threads, which one after another are closing it.
    is_closing_in_all_threads: bool,
    /// Sent by the owner after a request that waits for it, being that one the first one.
    /// `None` if nothing waits.
    waiting_messages: Option<Vec<OwnerMessage>>,
    closed: bool,
}

/// Everything handled by a thread.
impl Worker {
    fn new(shared: Rc<Shared>) -> Self {
        Self {
            shared,
            routers: SlotMap::default(),
            web_rtc_servers: SlotMap::default(),
            parked_messages: HashMap::new(),
            is_closing_entities: false,
            is_closing_in_all_threads: false,
            waiting_messages: None,
            closed: false,
        }
    }

    fn close(&mut self) {
        if mem::replace(&mut self.closed, true) {
            return;
        }

        // NOTE: Routers must be closed before the WebRtcServers that they use, and everything must
        // be closed before the channel since that may emit notifications.
        for (_, mut router) in self.routers.drain() {
            router.close();
        }

        self.web_rtc_servers.clear();
        self.flush_threads();

        // NOTE: Otherwise it is closed once all threads are terminated.
        if self.shared.threads.threads().is_none() {
            self.shared.channel.close();
        }
    }

    /// Time to wait for events.
    fn poll_timeout(&self) -> Option<Duration> {
        if self.shared.net.has_pending_reads() {
            return Some(Duration::ZERO);
        }

        let deadline_us = [
            self.shared.net.next_timeout(),
            self.shared.timers.borrow_mut().next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()?;
        let timeout_us = deadline_us.saturating_sub(self.shared.clock.now_us());

        Some(Duration::from_micros(timeout_us.max(0) as u64))
    }

    fn handle_timeout(&mut self) {
        let shared = Rc::clone(&self.shared);
        let now_us = shared.clock.now_us();

        shared
            .net
            .handle_timeout(now_us, |event| self.handle_packet(event, now_us));
        shared
            .net
            .handle_pending_reads(now_us, |event| self.handle_packet(event, now_us));
        self.handle_timers(now_us);
        self.flush_threads();
    }

    fn handle_timers(&mut self, now_us: i64) {
        let shared = Rc::clone(&self.shared);

        loop {
            // NOTE: Do not hold the borrow while handling it.
            let expired = shared.timers.borrow_mut().pop_expired(now_us);
            let Some((router, entity)) = expired else {
                break;
            };

            if let Some(router) = self.routers.get_mut(router) {
                router.handle_entity_timeout(entity, now_us);
            }
        }
    }

    fn handle_net_event(&mut self, event: &Event) {
        let shared = Rc::clone(&self.shared);
        let now_us = shared.clock.now_us();

        shared
            .net
            .handle_event(event, now_us, |event| self.handle_packet(event, now_us));
        self.flush_threads();
    }

    fn handle_packet(&mut self, event: NetEvent<'_, SocketOwner>, now_us: i64) {
        let (NetEvent::Packet { owner, .. } | NetEvent::TcpConnectionClosed { owner, .. }) = event;

        match owner {
            SocketOwner::Transport(router, transport) => {
                if let Some(router) = self.routers.get_mut(router) {
                    router.handle_net_event(transport, event, now_us);
                }
            }
            SocketOwner::WebRtcServer(server) => {
                let Some(server) = self.web_rtc_servers.get(server) else {
                    return;
                };
                let transport = match &event {
                    NetEvent::Packet { source, data, .. } => {
                        server.listener.transport_for_packet(source, data)
                    }
                    NetEvent::TcpConnectionClosed { socket_id, .. } => {
                        server.listener.transport_for_connection(*socket_id)
                    }
                };

                if let Some((router, transport)) = transport {
                    if let Some(router) = self.routers.get_mut(router) {
                        router.handle_net_event(transport, event, now_us);
                    }
                }
            }
        }
    }

    /// Gives to the other threads what was sent to them.
    fn flush_threads(&self) {
        self.shared.threads.flush();
    }

    /// Handles some of the messages of the owner. Returns `false` once there are no more.
    fn handle_messages(&mut self, input: &mut impl WorkerInput, waker: &Waker) -> bool {
        for _ in 0..MAX_MESSAGES_AT_ONCE {
            let Some(message) = input.next(waker) else {
                return false;
            };

            self.dispatch_message(message);

            if self.closed {
                return false;
            }
        }

        true
    }

    fn handle_message(&mut self, message: OwnerMessage) {
        let OwnerMessage { handler_id, body } = message;

        match body {
            OwnerMessageBody::Request { id, body } => {
                let shared = Rc::clone(&self.shared);
                let request = ChannelRequest::new(&shared.channel, id, body.method(), &handler_id);

                let creates_transport = creates_transport(&body);

                if let Err(error) = self.handle_request(&request, body) {
                    if let (Some(threads), true) = (shared.threads.threads(), creates_transport) {
                        threads.transport_removed(&handler_id, shared.threads.index());
                    }

                    request.reject(error);
                }
            }
            OwnerMessageBody::Notification(notification) => {
                if let Err(error) = self.handle_notification(&handler_id, notification) {
                    ms_error!("HandleMessage", "notification failed: {error}");
                }
            }
        }
    }

    fn handle_request(&mut self, request: &ChannelRequest<'_>, body: RequestBody) -> Result<()> {
        const FUNC: &str = "HandleRequest";

        let method = request.method;

        match body {
            RequestBody::WorkerDump => {
                request.accept_with(ResponseData::WorkerDump(Box::new(self.dump())));
            }
            RequestBody::WorkerGetResourceUsage => {
                let usage = sys::resource_usage()
                    .map_err(|error| ms_new_error!(FUNC, "cannot get resource usage: {error}"))?;

                request.accept_with(ResponseData::WorkerResourceUsage(Box::new(usage)));
            }
            RequestBody::WorkerUpdateSettings(body) => {
                settings::handle_update_request(request, body)?;
            }
            RequestBody::WorkerCreateRouter(body) => {
                self.routers
                    .try_insert_with_key(|key| Router::new(&self.shared, key, &body.router_id))?;
                request.accept();
            }
            RequestBody::WorkerCloseRouter(body) => {
                self.close_router(&body.router_id, method)?;
                request.accept();
            }
            RequestBody::WorkerCreateWebRtcServer(body) => {
                self.web_rtc_servers.try_insert_with_key(|key| {
                    WebRtcServer::new(
                        &self.shared,
                        key,
                        &body.web_rtc_server_id,
                        &body.listen_infos,
                    )
                })?;
                request.accept();
            }
            RequestBody::WorkerCloseWebRtcServer(body) => {
                self.close_web_rtc_server(&body.web_rtc_server_id, method)?;
                request.accept();
            }
            // Any other request must be delivered to the corresponding handler.
            body => {
                let handler_id = request.handler_id;
                let not_found = || {
                    ms_new_not_found_error!(
                        FUNC,
                        "Channel request handler with ID {handler_id} not found [method:{method}]"
                    )
                };

                // NOTE: Entities are unregistered when dropped, so the registered ones exist.
                match self
                    .shared
                    .registrator
                    .handler(handler_id)
                    .ok_or_else(not_found)?
                {
                    HandlerId::WebRtcServer(key) => {
                        self.web_rtc_servers[key].handle_request(request, &body)?;
                    }
                    HandlerId::Router(key) => self.routers[key].handle_request(request, body)?,
                    HandlerId::RouterEntity(key, entity) => {
                        self.routers[key].handle_entity_request(entity, request, body)?;
                    }
                }
            }
        }

        Ok(())
    }

    fn close_router(&mut self, id: &str, method: &str) -> Result<()> {
        let key = self
            .routers
            .iter()
            .find(|(_, router)| router.id() == id)
            .map(|(key, _)| key)
            .ok_or_else(|| {
                ms_new_not_found_error!(
                    "AssertAndGetRouterById",
                    "Router not found [method:{method}]"
                )
            })?;

        if let Some(mut router) = self.routers.remove(key) {
            router.close();
        }

        Ok(())
    }

    fn close_web_rtc_server(&mut self, id: &str, method: &str) -> Result<()> {
        let key = self
            .web_rtc_servers
            .iter()
            .find(|(_, server)| server.id() == id)
            .map(|(key, _)| key)
            .ok_or_else(|| {
                ms_new_not_found_error!(
                    "AssertAndGetWebRtcServerById",
                    "WebRtcServer not found [method:{method}]"
                )
            })?;

        // NOTE: Its WebRtcTransports must be closed first since they may need to send DTLS alerts
        // through its sockets.
        for (router, transport) in self.web_rtc_servers[key].listener.transports() {
            if let Some(router) = self.routers.get_mut(router) {
                router.listen_server_closed(transport);
            }
        }

        self.web_rtc_servers.remove(key);

        Ok(())
    }

    fn handle_notification(
        &mut self,
        handler_id: &str,
        notification: OwnerNotification,
    ) -> Result<()> {
        match notification {
            OwnerNotification::WorkerClose => {
                self.close();

                Ok(())
            }
            body => match self.shared.registrator.handler(handler_id) {
                Some(HandlerId::RouterEntity(key, entity)) => {
                    self.routers[key].handle_entity_notification(entity, body)
                }
                _ => Err(ms_new_not_found_error!(
                    "HandleNotification",
                    "Channel notification handler with ID {handler_id} not found"
                )),
            },
        }
    }

    fn dump(&self) -> WorkerDump {
        WorkerDump {
            pid: process::id(),
            router_ids: self
                .routers
                .values()
                .map(|router| router.id().to_owned())
                .collect(),
            webrtc_server_ids: self
                .web_rtc_servers
                .values()
                .map(|server| server.id().to_owned())
                .collect(),
            channel_message_handlers: self.shared.registrator.dump(),
        }
    }
}
