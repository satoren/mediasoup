use crate::channel::{ChannelMessageRegistrator, ChannelSocket};
use crate::rtc::port_manager::PortManager;
use std::cell::RefCell;
use std::rc::Rc;

/// What all the entities of a Worker share.
pub(crate) struct Shared {
    pub(crate) channel: Rc<ChannelSocket>,
    pub(crate) registrator: ChannelMessageRegistrator,
    pub(crate) port_manager: RefCell<PortManager>,
}

impl Shared {
    pub(crate) fn new(channel: Rc<ChannelSocket>) -> Self {
        Self {
            channel,
            registrator: ChannelMessageRegistrator::default(),
            port_manager: RefCell::default(),
        }
    }
}
