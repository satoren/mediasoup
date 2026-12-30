//! Worker and its event loop.

use crate::channel::{ChannelRequest, ChannelSocket, ConsumerSocket, HandlerId, ReadStatus};
use crate::error::{ms_new_error, ms_new_not_found_error, Result};
use crate::fbs;
use crate::fbs::channel::{
    ChannelNotificationBody, ChannelNotificationBodyRef, ChannelRequestBodyRef,
    ChannelRequestResponseBody, ChannelSocketMessageBodyRef, ChannelSocketMessageRef,
};
use crate::logger::{ms_error, ms_error_std};
use crate::rtc::router::Router;
use crate::rtc::web_rtc_server::WebRtcServer;
use crate::settings;
use crate::shared::Shared;
use mio::net::UnixStream;
use mio::{Events, Interest, Poll, Token};
use planus::ReadAsRoot;
use signal_hook::consts::{SIGALRM, SIGHUP, SIGINT, SIGPIPE, SIGTERM, SIGUSR1, SIGUSR2};
use std::collections::HashMap;
use std::rc::Rc;
use std::{io, mem, process};

const MS_CLASS: &str = "Worker";

const CHANNEL_CONSUMER_TOKEN: Token = Token(0);
const CHANNEL_PRODUCER_TOKEN: Token = Token(1);
const SIGNAL_TOKEN: Token = Token(2);

const EVENTS_CAPACITY: usize = 1024;

/// Runs a Worker until it is closed.
pub(crate) fn run(
    channel: &Rc<ChannelSocket>,
    mut consumer: ConsumerSocket,
    handle_signals: bool,
) -> io::Result<()> {
    let mut poll = Poll::new()?;
    let mut events = Events::with_capacity(EVENTS_CAPACITY);

    consumer.register(poll.registry(), CHANNEL_CONSUMER_TOKEN)?;
    channel.register(poll.registry(), CHANNEL_PRODUCER_TOKEN)?;

    // NOTE: It must be kept alive in order to receive signals.
    let _signal_receiver = if handle_signals {
        ignore_signals()?;

        Some(register_closing_signals(&poll)?)
    } else {
        None
    };

    let mut worker = Worker::new(Rc::new(Shared::new(Rc::clone(channel))));

    // Tell the other side that we are running.
    channel.notify(
        process::id().to_string(),
        ChannelNotificationBody::WorkerRunning(Box::new(fbs::WorkerRunningNotification {})),
    );

    while !worker.closed {
        match poll.poll(&mut events, None) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }

        for event in &events {
            match event.token() {
                CHANNEL_CONSUMER_TOKEN => {
                    let status = consumer.read(|message| {
                        worker.handle_message(message);

                        !worker.closed
                    });

                    if status == ReadStatus::Closed && !worker.closed {
                        // It may mean that the process that owns us abruptly died, so we must die.
                        ms_error_std!("OnChannelClosed", "channel remotely closed, closing myself");

                        worker.close();
                    }
                }
                CHANNEL_PRODUCER_TOKEN => channel.flush(),
                SIGNAL_TOKEN => worker.close(),
                token => unreachable!("unexpected {token:?}"),
            }

            if worker.closed {
                break;
            }
        }
    }

    Ok(())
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
    routers: HashMap<String, Router>,
    web_rtc_servers: HashMap<String, WebRtcServer>,
    closed: bool,
}

impl Worker {
    fn new(shared: Rc<Shared>) -> Self {
        Self {
            shared,
            routers: HashMap::new(),
            web_rtc_servers: HashMap::new(),
            closed: false,
        }
    }

    fn close(&mut self) {
        if mem::replace(&mut self.closed, true) {
            return;
        }

        // NOTE: Routers must be closed before the WebRtcServers that they use, and everything must
        // be closed before the channel since that may emit notifications.
        self.routers.clear();
        self.web_rtc_servers.clear();
        self.shared.channel.close();
    }

    fn handle_message(&mut self, message: &[u8]) {
        const FUNC: &str = "HandleMessage";

        match ChannelSocketMessageRef::read_as_root(message).and_then(|message| message.data()) {
            Ok(ChannelSocketMessageBodyRef::ChannelRequest(request)) => {
                let shared = Rc::clone(&self.shared);

                match ChannelRequest::new(&shared.channel, request) {
                    Ok(request) => {
                        if let Err(error) = self.handle_request(&request) {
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

                if self.routers.contains_key(router_id) {
                    return Err(ms_new_error!(
                        "CheckNoRouter",
                        "a Router with same routerId already exists [method:{method}]"
                    ));
                }

                let router = Router::new(&self.shared, router_id)?;

                self.routers.insert(router_id.to_owned(), router);
                request.accept();
            }
            ChannelRequestBodyRef::WorkerCloseRouter(body) => {
                if self.routers.remove(body.router_id()?).is_none() {
                    return Err(ms_new_not_found_error!(
                        "AssertAndGetRouterById",
                        "Router not found [method:{method}]"
                    ));
                }

                request.accept();
            }
            ChannelRequestBodyRef::WorkerCreateWebRtcServer(body) => {
                let web_rtc_server_id = body.web_rtc_server_id()?;

                if self.web_rtc_servers.contains_key(web_rtc_server_id) {
                    return Err(ms_new_error!(
                        "CheckNoWebRtcServer",
                        "a WebRtcServer with same webRtcServerId already exists [method:{method}]"
                    ));
                }

                let web_rtc_server =
                    WebRtcServer::new(&self.shared, web_rtc_server_id, body.listen_infos()?)?;

                self.web_rtc_servers
                    .insert(web_rtc_server_id.to_owned(), web_rtc_server);
                request.accept();
            }
            ChannelRequestBodyRef::WorkerCloseWebRtcServer(body) => {
                if self
                    .web_rtc_servers
                    .remove(body.web_rtc_server_id()?)
                    .is_none()
                {
                    return Err(ms_new_not_found_error!(
                        "AssertAndGetWebRtcServerById",
                        "WebRtcServer not found [method:{method}]"
                    ));
                }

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

                match self
                    .shared
                    .registrator
                    .request_handler(handler_id)
                    .ok_or_else(not_found)?
                {
                    HandlerId::Router(id) => self
                        .routers
                        .get_mut(&id)
                        .ok_or_else(not_found)?
                        .handle_request(request)?,
                    HandlerId::WebRtcServer(id) => self
                        .web_rtc_servers
                        .get_mut(&id)
                        .ok_or_else(not_found)?
                        .handle_request(request)?,
                }
            }
        }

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
            // No entity handling notifications has been ported yet.
            _ => Err(ms_new_not_found_error!(
                "HandleNotification",
                "Channel notification handler with ID {} not found",
                notification.handler_id()?
            )),
        }
    }

    fn dump(&self) -> fbs::WorkerDump {
        fbs::WorkerDump {
            pid: process::id(),
            router_ids: self.routers.keys().cloned().collect(),
            web_rtc_server_ids: self.web_rtc_servers.keys().cloned().collect(),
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
