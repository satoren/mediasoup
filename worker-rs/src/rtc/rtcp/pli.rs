//! Picture Loss Indication (RFC 4585).

use super::{RtcpPacket, FEEDBACK_SSRCS_LEN, FMT_PLI, PSFB};
use crate::utils::bytes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pli {
    pub(crate) sender_ssrc: u32,
    pub(crate) media_ssrc: u32,
}

impl Pli {
    pub(super) fn parse(content: &[u8]) -> Option<Self> {
        (content.len() == FEEDBACK_SSRCS_LEN).then(|| Self {
            sender_ssrc: bytes::get_u32(content, 0),
            media_ssrc: bytes::get_u32(content, 4),
        })
    }
}

impl RtcpPacket for Pli {
    fn packet_type(&self) -> u8 {
        PSFB
    }

    fn count(&self) -> u8 {
        FMT_PLI
    }

    fn content_len(&self) -> usize {
        FEEDBACK_SSRCS_LEN
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, &[self.sender_ssrc, self.media_ssrc]);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    #[test]
    fn pli() {
        let data = [0x81, 206, 0, 2, 0, 0, 0, 1, 3, 0xF7, 0x05, 0x64, 0, 0, 0, 0];

        check_round_trip(
            Pli {
                sender_ssrc: 1,
                media_ssrc: 0x03F7_0564,
            },
            &data[..12],
        );

        // With unexpected content.
        let mut data = data;

        data[3] = 3;
        assert_eq!(Packet::parse(&data), None);
    }
}
