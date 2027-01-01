//! Worker and its event loop.

use crate::channel::{ChannelRequest, ChannelSocket, ConsumerSocket, HandlerId, ReadStatus};
use crate::error::{ms_new_error, ms_new_not_found_error, Result};
use crate::fbs;
use crate::fbs::channel::{
    ChannelNotificationBody, ChannelNotificationBodyRef, ChannelRequestBodyRef,
    ChannelRequestResponseBody, ChannelSocketMessageBodyRef, ChannelSocketMessageRef,
};
use crate::logger::{self, ms_error, ms_error_std};
use crate::net::NetEvent;
use crate::rtc::dtls::DtlsContext;
use crate::rtc::keys::{RouterKey, WebRtcServerKey};
use crate::rtc::router::Router;
use crate::rtc::web_rtc_server::WebRtcServer;
use crate::settings;
use crate::shared::{Shared, SocketOwner};
use crate::threads::{
    Limits, LoadMeter, Message, Placement, RemoteProducer, ThreadLinks, Threads, MAIN_THREAD,
};
use mio::event::Event;
use mio::net::UnixStream;
use mio::{Events, Interest, Poll, Token, Waker};
use planus::ReadAsRoot;
use signal_hook::consts::{SIGALRM, SIGHUP, SIGINT, SIGPIPE, SIGTERM, SIGUSR1, SIGUSR2};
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

const CHANNEL_CONSUMER_TOKEN: Token = Token(0);
const CHANNEL_PRODUCER_TOKEN: Token = Token(1);
const SIGNAL_TOKEN: Token = Token(2);
/// There may be messages of other threads or, if it is not a pipe, in the channel.
const WAKER_TOKEN: Token = Token(3);

const EVENTS_CAPACITY: usize = 1024;

/// Runs a Worker until it is closed. `args` are the ones already given to
/// [`settings::set_configuration()`].
pub(crate) fn run(
    args: &[String],
    channel: &Rc<ChannelSocket>,
    consumer: ConsumerSocket,
    handle_signals: bool,
) -> io::Result<()> {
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
        args,
        channel,
        consumer,
        handle_signals,
        test_threads.unwrap_or_else(settings::num_threads),
        placement,
    )
}

fn run_threads(
    args: &[String],
    channel: &Rc<ChannelSocket>,
    mut consumer: ConsumerSocket,
    handle_signals: bool,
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

    consumer.register(poll.registry(), CHANNEL_CONSUMER_TOKEN, waker)?;
    channel.register(poll.registry(), CHANNEL_PRODUCER_TOKEN)?;

    // NOTE: It must be kept alive in order to receive signals.
    let _signal_receiver = if handle_signals {
        ignore_signals()?;

        Some(register_closing_signals(&poll)?)
    } else {
        None
    };

    let mut event_loop = EventLoop::new(poll, Rc::clone(channel), threads.clone(), MAIN_THREAD)?;
    // NOTE: If something fails or panics from now on, they are terminated when it is dropped.
    let mut other_threads = OtherThreads::default();

    if let Some(threads) = threads {
        other_threads.spawn(args, &threads, polls)?;
    }

    // Tell the other side that we are running.
    channel.notify(
        process::id().to_string(),
        ChannelNotificationBody::WorkerRunning(Box::new(fbs::WorkerRunningNotification {})),
    );

    event_loop.run(Some(&mut consumer))?;

    let result = other_threads.join();

    // What they sent until the end.
    event_loop.worker.handle_thread_messages();
    channel.close();

    result
}

/// The one of each event loop, which can only have one.
fn create_wakers<'a>(polls: impl IntoIterator<Item = &'a Poll>) -> io::Result<Vec<Arc<Waker>>> {
    polls
        .into_iter()
        .map(|poll| Waker::new(poll.registry(), WAKER_TOKEN).map(Arc::new))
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
        args: &[String],
        threads: &Arc<Threads>,
        polls: impl IntoIterator<Item = Poll>,
    ) -> io::Result<()> {
        let (ready_sender, ready_receiver) = mpsc::channel();

        self.threads = Some(Arc::clone(threads));

        for (index, poll) in (MAIN_THREAD + 1..).zip(polls) {
            let (args, threads) = (args.to_vec(), Arc::clone(threads));
            let ready = ready_sender.clone();
            let handle = thread::Builder::new()
                .name(format!("mediasoup-{index}"))
                .spawn(move || run_other_thread(&args, &threads, index, poll, ready))?;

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
    args: &[String],
    threads: &Arc<Threads>,
    index: usize,
    poll: Poll,
    ready: mpsc::Sender<()>,
) -> io::Result<()> {
    /// If this thread terminates the Worker cannot go on.
    struct Guard<'a> {
        threads: &'a Threads,
        channel: &'a ChannelSocket,
    }

    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.channel.flush();
            // NOTE: It is ignored if the Worker is already being closed.
            self.threads
                .send_now(MAIN_THREAD, iter::once(Message::Failed));
        }
    }

    let channel = Rc::new(ChannelSocket::from_main_thread(Arc::clone(threads)));
    let _guard = Guard {
        threads,
        channel: &channel,
    };

    logger::set_channel(Some(Rc::clone(&channel)));
    settings::set_configuration(args).map_err(|error| io::Error::other(error.to_string()))?;

    let mut event_loop =
        EventLoop::new(poll, Rc::clone(&channel), Some(Arc::clone(threads)), index)?;

    // NOTE: It is only gone if the Worker is being closed.
    let _ = ready.send(());

    drop(ready);
    event_loop.run(None)
}

/// The one of a thread.
struct EventLoop {
    poll: Poll,
    worker: Worker,
}

impl EventLoop {
    fn new(
        poll: Poll,
        channel: Rc<ChannelSocket>,
        threads: Option<Arc<Threads>>,
        index: usize,
    ) -> io::Result<Self> {
        let dtls_context = match settings::dtls_files() {
            Some((certificate, private_key)) => DtlsContext::from_files(&certificate, &private_key),
            None => DtlsContext::generate(),
        }
        .map_err(|error| io::Error::other(error.to_string()))?;
        let mut shared = Shared::new(
            channel,
            poll.registry().try_clone()?,
            dtls_context,
            threads.map_or_else(ThreadLinks::default, |threads| {
                ThreadLinks::new(threads, index)
            }),
        );

        // NOTE: Experimental, so it is not a setting yet.
        if std::env::var_os("MEDIASOUP_EXPERIMENTAL_UDP_GSO").is_some_and(|value| value == "1") {
            shared.net.enable_udp_gso();
        }

        Ok(Self {
            poll,
            worker: Worker::new(Rc::new(shared)),
        })
    }

    /// Runs until the Worker is closed. Only the main thread has `consumer`.
    fn run(&mut self, mut consumer: Option<&mut ConsumerSocket>) -> io::Result<()> {
        let Self { poll, worker } = self;
        let mut events = Events::with_capacity(EVENTS_CAPACITY);
        let mut load_meter = LoadMeter::new();

        while !worker.closed {
            match poll.poll(&mut events, worker.poll_timeout()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }

            load_meter.start(&worker.shared.threads);

            worker.handle_timeout();

            for event in &events {
                match event.token() {
                    CHANNEL_CONSUMER_TOKEN => {
                        if let Some(consumer) = &mut consumer {
                            worker.read_channel(consumer);
                        }
                    }
                    CHANNEL_PRODUCER_TOKEN => worker.shared.channel.flush(),
                    SIGNAL_TOKEN => worker.close(),
                    WAKER_TOKEN => {
                        worker.handle_thread_messages();

                        match &mut consumer {
                            Some(consumer) if consumer.uses_waker() && !worker.closed => {
                                worker.read_channel(consumer);
                            }
                            _ => {}
                        }
                    }
                    _ => worker.handle_net_event(event),
                }

                if worker.closed {
                    break;
                }
            }

            load_meter.end(&worker.shared.threads);
        }

        Ok(())
    }
}

fn ignore_signals() -> io::Result<()> {
    for signal in [SIGPIPE, SIGHUP, SIGALRM, SIGUSR1, SIGUSR2] {
        // SAFETY: Ignoring a signal does not run any handler.
        if unsafe { libc::signal(signal, libc::SIG_IGN) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(())
}

/// Makes the event loop tell when a signal that must close the Worker is received.
fn register_closing_signals(poll: &Poll) -> io::Result<UnixStream> {
    let (sender, receiver) = std::os::unix::net::UnixStream::pair()?;

    receiver.set_nonblocking(true)?;

    let mut receiver = UnixStream::from_std(receiver);

    for signal in [SIGINT, SIGTERM] {
        signal_hook::low_level::pipe::register(signal, sender.try_clone()?)?;
    }

    poll.registry()
        .register(&mut receiver, SIGNAL_TOKEN, Interest::READABLE)?;

    Ok(receiver)
}

struct Worker {
    shared: Rc<Shared>,
    routers: SlotMap<RouterKey, Router>,
    web_rtc_servers: SlotMap<WebRtcServerKey, WebRtcServer>,
    /// Requests waiting for a Producer of other thread.
    parked_messages: HashMap<RemoteProducer, Vec<Vec<u8>>>,
    /// Whether other threads may not have closed yet something that was requested to be closed. Just used
    /// by the main thread, as the following ones.
    is_closing_entities: bool,
    /// Same but of something that is in all threads, which one after another are closing it.
    is_closing_in_all_threads: bool,
    /// Received through the channel after a request that waits for it, being that one the first one.
    /// `None` if nothing waits.
    waiting_messages: Option<Vec<Vec<u8>>>,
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
        let timeout_us = deadline_us - self.shared.clock.now_us();

        Some(Duration::from_micros(timeout_us.max(0) as u64))
    }

    fn handle_timeout(&mut self) {
        let shared = Rc::clone(&self.shared);
        let now_us = shared.clock.now_us();

        shared.net.batched(|| {
            shared
                .net
                .handle_timeout(now_us, |event| self.handle_packet(event, now_us));
            shared
                .net
                .handle_pending_reads(now_us, |event| self.handle_packet(event, now_us));
            self.handle_timers(now_us);
        });
        self.flush_threads();
    }

    fn read_channel(&mut self, consumer: &mut ConsumerSocket) {
        let status = consumer.read(|message| {
            self.dispatch_message(message);

            !self.closed
        });

        if status == ReadStatus::Closed && !self.closed {
            // It may mean that the process that owns us abruptly died, so we must die.
            ms_error_std!("OnChannelClosed", "channel remotely closed, closing myself");

            self.close();
        }
    }

    /// Gives to the other threads what was sent to them.
    fn flush_threads(&self) {
        self.shared.threads.flush();

        if self.shared.threads.index() != MAIN_THREAD {
            self.shared.channel.flush();
        }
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

        shared.net.batched(|| {
            shared
                .net
                .handle_event(event, now_us, |event| self.handle_packet(event, now_us));
        });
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

    fn handle_message(&mut self, message: &[u8]) {
        const FUNC: &str = "HandleMessage";

        match ChannelSocketMessageRef::read_as_root(message).and_then(|message| message.data()) {
            Ok(ChannelSocketMessageBodyRef::ChannelRequest(request)) => {
                let shared = Rc::clone(&self.shared);

                match ChannelRequest::new(&shared.channel, request) {
                    Ok(request) => {
                        if let Err(error) = self.handle_request(&request) {
                            if let (Some(threads), true) =
                                (shared.threads.threads(), creates_transport(&request.body))
                            {
                                threads
                                    .transport_removed(request.handler_id, shared.threads.index());
                            }

                            request.reject(&error);
                        }
                    }
                    Err(error) => ms_error!(FUNC, "discarding wrong request: {error}"),
                }
            }
            Ok(ChannelSocketMessageBodyRef::ChannelNotification(notification)) => {
                if let Err(error) = self.handle_notification(notification) {
                    ms_error!(FUNC, "notification failed: {error}");
                }
            }
            Ok(_) => ms_error!(FUNC, "discarding wrong Channel data"),
            Err(error) => ms_error!(FUNC, "discarding wrong Channel data: {error}"),
        }
    }

    fn handle_request(&mut self, request: &ChannelRequest<'_>) -> Result<()> {
        const FUNC: &str = "HandleRequest";

        let method = request.method;

        match request.body {
            ChannelRequestBodyRef::WorkerDump(_) => {
                request.accept_with(ChannelRequestResponseBody::WorkerDump(Box::new(
                    self.dump(),
                )));
            }
            ChannelRequestBodyRef::WorkerGetResourceUsage(_) => {
                request.accept_with(ChannelRequestResponseBody::WorkerGetResourceUsageResponse(
                    Box::new(resource_usage()?),
                ));
            }
            ChannelRequestBodyRef::WorkerUpdateSettings(body) => {
                settings::handle_update_request(request, body)?;
            }
            ChannelRequestBodyRef::WorkerCreateRouter(body) => {
                let router_id = body.router_id()?;

                if self.routers.values().any(|router| router.id() == router_id) {
                    return Err(ms_new_error!(
                        "CheckNoRouter",
                        "a Router with same routerId already exists [method:{method}]"
                    ));
                }

                self.routers
                    .try_insert_with_key(|key| Router::new(&self.shared, key, router_id))?;
                request.accept();
            }
            ChannelRequestBodyRef::WorkerCloseRouter(body) => {
                self.close_router(body.router_id()?, method)?;
                request.accept();
            }
            ChannelRequestBodyRef::WorkerCreateWebRtcServer(body) => {
                let web_rtc_server_id = body.web_rtc_server_id()?;

                if self
                    .web_rtc_servers
                    .values()
                    .any(|server| server.id() == web_rtc_server_id)
                {
                    return Err(ms_new_error!(
                        "CheckNoWebRtcServer",
                        "a WebRtcServer with same webRtcServerId already exists [method:{method}]"
                    ));
                }

                self.web_rtc_servers.try_insert_with_key(|key| {
                    WebRtcServer::new(&self.shared, key, web_rtc_server_id, body.listen_infos()?)
                })?;
                request.accept();
            }
            ChannelRequestBodyRef::WorkerCloseWebRtcServer(body) => {
                self.close_web_rtc_server(body.web_rtc_server_id()?, method)?;
                request.accept();
            }
            // Any other request must be delivered to the corresponding handler.
            _ => {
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
                        self.web_rtc_servers[key].handle_request(request)?;
                    }
                    HandlerId::Router(key) => self.routers[key].handle_request(request)?,
                    HandlerId::RouterEntity(key, entity) => {
                        self.routers[key].handle_entity_request(entity, request)?;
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
        notification: fbs::channel::ChannelNotificationRef<'_>,
    ) -> Result<()> {
        match notification.body()? {
            ChannelNotificationBodyRef::WorkerClose(_) => {
                self.close();

                Ok(())
            }
            body => {
                let handler_id = notification.handler_id()?;

                match self.shared.registrator.handler(handler_id) {
                    Some(HandlerId::RouterEntity(key, entity)) => {
                        self.routers[key].handle_entity_notification(entity, body)
                    }
                    _ => Err(ms_new_not_found_error!(
                        "HandleNotification",
                        "Channel notification handler with ID {handler_id} not found"
                    )),
                }
            }
        }
    }

    fn dump(&self) -> fbs::WorkerDump {
        fbs::WorkerDump {
            pid: process::id(),
            router_ids: self
                .routers
                .values()
                .map(|router| router.id().to_owned())
                .collect(),
            web_rtc_server_ids: self
                .web_rtc_servers
                .values()
                .map(|server| server.id().to_owned())
                .collect(),
            channel_message_handlers: Box::new(self.shared.registrator.dump()),
        }
    }
}

// The type of the fields of `rusage` depends on the platform.
#[allow(clippy::unnecessary_cast)]
fn resource_usage() -> Result<fbs::WorkerGetResourceUsageResponse> {
    // SAFETY: All zeros is a valid `rusage`.
    let mut usage = unsafe { mem::zeroed::<libc::rusage>() };

    // SAFETY: `usage` is valid to be written.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return Err(ms_new_error!(
            "resource_usage",
            "getrusage() failed: {}",
            io::Error::last_os_error()
        ));
    }

    let to_ms = |time: libc::timeval| time.tv_sec as u64 * 1000 + time.tv_usec as u64 / 1000;

    Ok(fbs::WorkerGetResourceUsageResponse {
        ru_utime: to_ms(usage.ru_utime),
        ru_stime: to_ms(usage.ru_stime),
        ru_maxrss: usage.ru_maxrss as u64,
        ru_ixrss: usage.ru_ixrss as u64,
        ru_idrss: usage.ru_idrss as u64,
        ru_isrss: usage.ru_isrss as u64,
        ru_minflt: usage.ru_minflt as u64,
        ru_majflt: usage.ru_majflt as u64,
        ru_nswap: usage.ru_nswap as u64,
        ru_inblock: usage.ru_inblock as u64,
        ru_oublock: usage.ru_oublock as u64,
        ru_msgsnd: usage.ru_msgsnd as u64,
        ru_msgrcv: usage.ru_msgrcv as u64,
        ru_nsignals: usage.ru_nsignals as u64,
        ru_nvcsw: usage.ru_nvcsw as u64,
        ru_nivcsw: usage.ru_nivcsw as u64,
    })
}
