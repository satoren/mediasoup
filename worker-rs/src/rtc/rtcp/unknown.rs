//! Packets that are not supported.

use super::{RtcpPacket, FEEDBACK_SSRCS_LEN};
use crate::utils::bytes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnknownPacket {
    pub(crate) packet_type: u8,
    pub(crate) count: u8,
    pub(crate) content: Vec<u8>,
}

impl RtcpPacket for UnknownPacket {
    fn packet_type(&self) -> u8 {
        self.packet_type
    }

    fn count(&self) -> u8 {
        self.count
    }

    fn content_len(&self) -> usize {
        self.content.len()
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.content);
    }
}

/// RTPFB or PSFB packet with an unknown message type, or AFB that is not REMB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnknownFeedback {
    pub(crate) packet_type: u8,
    pub(crate) message_type: u8,
    pub(crate) sender_ssrc: u32,
    pub(crate) media_ssrc: u32,
    /// Feedback Control Information.
    pub(crate) fci: Vec<u8>,
}

impl UnknownFeedback {
    /// The content must have both SSRCs.
    pub(super) fn parse(packet_type: u8, message_type: u8, content: &[u8]) -> Self {
        Self {
            packet_type,
            message_type,
            sender_ssrc: bytes::get_u32(content, 0),
            media_ssrc: bytes::get_u32(content, 4),
            fci: content[FEEDBACK_SSRCS_LEN..].to_vec(),
        }
    }
}

impl RtcpPacket for UnknownFeedback {
    fn packet_type(&self) -> u8 {
        self.packet_type
    }

    fn count(&self) -> u8 {
        self.message_type
    }

    fn content_len(&self) -> usize {
        FEEDBACK_SSRCS_LEN + self.fci.len()
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, &[self.sender_ssrc, self.media_ssrc]);
        out.extend_from_slice(&self.fci);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::{FMT_AFB, PSFB, RTPFB};
    use super::*;

    #[test]
    fn unknown_feedback() {
        for (packet_type, message_type) in [(RTPFB, 9), (PSFB, 3), (PSFB, FMT_AFB)] {
            check_round_trip(
                UnknownFeedback {
                    packet_type,
                    message_type,
                    sender_ssrc: 0xFA17_FA17,
                    media_ssrc: 1,
                    fci: vec![0, 0, 0, 1],
                },
                &[
                    0x80 | message_type,
                    packet_type,
                    0,
                    3,
                    0xFA,
                    0x17,
                    0xFA,
                    0x17,
                    0,
                    0,
                    0,
                    1,
                    0,
                    0,
                    0,
                    1,
                ],
            );
        }
    }
}
