//! What the association generates: packets to be sent and events.

use crate::rtc::sctp::packet::PacketBuilder;
use crate::rtc::sctp::types::{AssociationEvent, ErrorKind};
use crate::rtc::sctp::Events;
use std::borrow::Cow;
use std::collections::VecDeque;

#[derive(Debug, Default)]
pub(super) struct Output {
    pub(super) packets: VecDeque<Vec<u8>>,
    pub(super) events: Events,
    pub(super) packets_count: u64,
}

impl Output {
    /// Packets without chunks are ignored.
    pub(super) fn send(&mut self, packet: PacketBuilder, write_checksum: bool) {
        if packet.is_empty() {
            return;
        }

        self.packets.push_back(packet.build(write_checksum));
        self.packets_count += 1;
    }

    pub(super) fn error(&mut self, kind: ErrorKind, message: impl Into<Cow<'static, str>>) {
        self.events.push_back(AssociationEvent::Error {
            kind,
            message: message.into(),
        });
    }
}
