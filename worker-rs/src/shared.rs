use crate::channel::RouterEntity;
use crate::channel::{ChannelMessageRegistrator, ChannelSocket};
use crate::clock::Clock;
use crate::net::Net;
use crate::rtc::keys::{RouterKey, TransportKey, WebRtcServerKey};
use crate::rtc::port_manager::PortManager;
use crate::timers::Timers;
use mio::Registry;
use std::cell::RefCell;
use std::rc::Rc;

/// Who receives what comes through a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// NOTE: Remove it once all are used.
#[allow(dead_code)]
pub(crate) enum SocketOwner {
    WebRtcServer(WebRtcServerKey),
    Transport(RouterKey, TransportKey),
}

/// What all the entities of a Worker share.
pub(crate) struct Shared {
    pub(crate) channel: Rc<ChannelSocket>,
    pub(crate) registrator: ChannelMessageRegistrator,
    pub(crate) port_manager: RefCell<PortManager>,
    pub(crate) net: Net<SocketOwner>,
    pub(crate) clock: Clock,
    /// Entities of the Routers that must be told when the time comes.
    pub(crate) timers: RefCell<Timers<(RouterKey, RouterEntity)>>,
}

impl Shared {
    pub(crate) fn new(channel: Rc<ChannelSocket>, registry: Registry) -> Self {
        Self {
            channel,
            registrator: ChannelMessageRegistrator::default(),
            port_manager: RefCell::default(),
            net: Net::new(registry),
            clock: Clock::new(),
            timers: RefCell::default(),
        }
    }

    /// Messages sent through its channel are lost.
    #[cfg(test)]
    pub(crate) fn new_for_tests() -> Self {
        let channel = ChannelSocket::from_pipe(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .expect("cannot open /dev/null"),
        );
        let poll = mio::Poll::new().expect("cannot create event loop");

        Self::new(
            Rc::new(channel),
            poll.registry().try_clone().expect("cannot clone registry"),
        )
    }
}
