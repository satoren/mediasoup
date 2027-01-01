use crate::channel::RouterEntity;
use crate::channel::{ChannelMessageRegistrator, ChannelSocket};
use crate::clock::Clock;
use crate::net::Net;
use crate::rtc::dtls::DtlsContext;
use crate::rtc::keys::{RouterKey, TransportKey, WebRtcServerKey};
use crate::rtc::port_manager::PortManager;
use crate::rtc::web_rtc_listener::WebRtcListener;
use crate::threads::ThreadLinks;
use crate::timers::Timers;
use mio::Registry;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// Who receives what comes through a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SocketOwner {
    WebRtcServer(WebRtcServerKey),
    Transport(RouterKey, TransportKey),
}

/// What all the entities of a Worker share.
pub(crate) struct Shared {
    pub(crate) channel: Rc<ChannelSocket>,
    pub(crate) registrator: ChannelMessageRegistrator,
    /// The one of all threads, since each port can only be used by one of them.
    pub(crate) port_manager: Arc<Mutex<PortManager>>,
    pub(crate) net: Net<SocketOwner>,
    pub(crate) threads: ThreadLinks,
    pub(crate) clock: Clock,
    pub(crate) dtls_context: Rc<DtlsContext>,
    /// Those of the WebRtcServers, by id.
    pub(crate) web_rtc_listeners: RefCell<HashMap<String, Rc<WebRtcListener>>>,
    /// Entities of the Routers that must be told when the time comes.
    pub(crate) timers: RefCell<Timers<(RouterKey, RouterEntity)>>,
}

impl Shared {
    pub(crate) fn new(
        channel: Rc<ChannelSocket>,
        registry: Registry,
        dtls_context: DtlsContext,
        threads: ThreadLinks,
    ) -> Self {
        Self {
            channel,
            registrator: ChannelMessageRegistrator::default(),
            port_manager: threads
                .threads()
                .map(|threads| Arc::clone(&threads.port_manager))
                .unwrap_or_default(),
            net: Net::new(registry),
            threads,
            clock: Clock::new(),
            dtls_context: Rc::new(dtls_context),
            web_rtc_listeners: RefCell::default(),
            timers: RefCell::default(),
        }
    }

    /// Messages sent through its channel are lost.
    #[cfg(any(test, fuzzing))]
    pub(crate) fn new_for_tests() -> Self {
        Self::with_pipe_for_tests(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .expect("cannot open /dev/null"),
        )
    }

    /// Messages sent through its channel are written into the given pipe.
    #[cfg(any(test, fuzzing))]
    pub(crate) fn with_pipe_for_tests(pipe: std::fs::File) -> Self {
        let channel = ChannelSocket::from_pipe(pipe);
        let poll = mio::Poll::new().expect("cannot create event loop");

        Self::new(
            Rc::new(channel),
            poll.registry().try_clone().expect("cannot clone registry"),
            DtlsContext::generate().expect("cannot generate certificate"),
            ThreadLinks::default(),
        )
    }
}
