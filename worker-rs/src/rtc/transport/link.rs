use super::{SendOutcome, TransportEvent};
use crate::error::{ms_new_error, Result};
use crate::logger::ms_warn_tag;
use crate::rtc::keys::{RouterKey, TransportKey};
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::shared::Shared;
use crate::threads::{LinkId, LinkMessage, Message};
use std::rc::Rc;

const MS_CLASS: &str = "RTC::LinkTransport";

/// End of a link with the same Router in other thread. It works as a PipeTransport, but packets are
/// copied rather than sent through the network. It is always connected.
///
/// The end in the thread of the Producer has a Consumer of type pipe, and the other end has a copy of
/// the Producer. None of them, nor the link itself, are known by the owner of the Worker.
pub(crate) struct LinkTransport {
    id: LinkId,
    /// The one of the other end.
    thread: usize,
    shared: Rc<Shared>,
}

impl LinkTransport {
    /// `id` is `None` if it is the first end.
    pub(crate) fn new(
        shared: &Rc<Shared>,
        id: Option<LinkId>,
        thread: usize,
        owner: (RouterKey, TransportKey),
    ) -> Result<Self> {
        let id = match id {
            Some(id) => shared.threads.add_other_end(id, owner).then_some(id),
            None => shared.threads.add_end(owner),
        }
        .ok_or_else(|| ms_new_error!("LinkTransport", "cannot create link"))?;

        Ok(Self {
            id,
            thread,
            shared: Rc::clone(shared),
        })
    }

    pub(crate) fn id(&self) -> LinkId {
        self.id
    }

    pub(crate) fn send(&self, message: LinkMessage) {
        self.shared
            .threads
            .send(self.thread, Message::Link(self.id, message));
    }

    pub(super) fn send_packet(&self, data: &[u8]) -> SendOutcome {
        self.shared.threads.send_packet(self.thread, self.id, data);

        SendOutcome::Sent(data.len())
    }

    pub(super) fn handle_packet(data: &[u8], events: &mut Vec<TransportEvent>) {
        const FUNC: &str = "HandlePacket";

        events.push(TransportEvent::PacketReceived(data.len()));

        if rtcp::is_rtcp(data) {
            match rtcp::CompoundPacket::parse(data) {
                Some(packet) => events.push(TransportEvent::Rtcp(packet)),
                None => ms_warn_tag!(Rtcp, FUNC, "received data is not a valid RTCP packet"),
            }
        } else {
            match Packet::parse(data.to_vec()) {
                Some(packet) => events.push(TransportEvent::Rtp(packet)),
                None => ms_warn_tag!(Rtp, FUNC, "received data is not a valid RTP packet"),
            }
        }
    }
}

impl Drop for LinkTransport {
    fn drop(&mut self) {
        self.shared.threads.remove_end(self.id);
    }
}
