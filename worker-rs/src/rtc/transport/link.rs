use super::{SendOutcome, TransportEvent};
use crate::error::{ms_new_error, Result};
use crate::links::{Inbox, LinkId};
use crate::logger::ms_warn_tag;
use crate::rtc::keys::{RouterKey, TransportKey};
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::shared::Shared;
use std::rc::Rc;
use std::sync::Arc;

const MS_CLASS: &str = "RTC::LinkTransport";

/// End of a link with a Router in other thread. It works as a PipeTransport, but packets are moved
/// rather than sent through the network. It is always connected.
pub(crate) struct LinkTransport {
    id: LinkId,
    remote: Arc<Inbox>,
    shared: Rc<Shared>,
}

impl LinkTransport {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        id: LinkId,
        remote: Arc<Inbox>,
        owner: (RouterKey, TransportKey),
    ) -> Result<Self> {
        if !shared.links.add_end(id, owner) {
            return Err(ms_new_error!(
                "LinkTransport",
                "a link with same id already exists"
            ));
        }

        Ok(Self {
            id,
            remote,
            shared: Rc::clone(shared),
        })
    }

    pub(super) fn send(&self, data: Vec<u8>) -> SendOutcome {
        let len = data.len();

        self.shared.links.send(&self.remote, self.id, data);

        SendOutcome::Sent(len)
    }

    pub(super) fn handle_packet(data: Vec<u8>, events: &mut Vec<TransportEvent>) {
        const FUNC: &str = "HandlePacket";

        events.push(TransportEvent::PacketReceived(data.len()));

        if rtcp::is_rtcp(&data) {
            match rtcp::CompoundPacket::parse(&data) {
                Some(packet) => events.push(TransportEvent::Rtcp(packet)),
                None => ms_warn_tag!(Rtcp, FUNC, "received data is not a valid RTCP packet"),
            }
        } else {
            match Packet::parse(data) {
                Some(packet) => events.push(TransportEvent::Rtp(packet)),
                None => ms_warn_tag!(Rtp, FUNC, "received data is not a valid RTP packet"),
            }
        }
    }
}

impl Drop for LinkTransport {
    fn drop(&mut self) {
        self.shared.links.remove_end(self.id);
    }
}
