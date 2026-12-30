//! Full Intra Request (RFC 5104).

use super::{RtcpPacket, FEEDBACK_SSRCS_LEN, FMT_FIR, PSFB};
use crate::utils::bytes;

const ITEM_LEN: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FirItem {
    /// Media sender requested to send a key frame.
    pub(crate) ssrc: u32,
    pub(crate) sequence_number: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fir {
    pub(crate) sender_ssrc: u32,
    pub(crate) media_ssrc: u32,
    /// It must have at least one.
    pub(crate) items: Vec<FirItem>,
}

impl Fir {
    pub(super) fn parse(content: &[u8]) -> Option<Self> {
        let (items, remainder) = content.get(FEEDBACK_SSRCS_LEN..)?.as_chunks::<ITEM_LEN>();

        if items.is_empty() || !remainder.is_empty() {
            return None;
        }

        Some(Self {
            sender_ssrc: bytes::get_u32(content, 0),
            media_ssrc: bytes::get_u32(content, 4),
            items: items
                .iter()
                .map(|item| FirItem {
                    ssrc: bytes::get_u32(item, 0),
                    sequence_number: item[4],
                })
                .collect(),
        })
    }
}

impl RtcpPacket for Fir {
    fn packet_type(&self) -> u8 {
        PSFB
    }

    fn count(&self) -> u8 {
        FMT_FIR
    }

    fn content_len(&self) -> usize {
        FEEDBACK_SSRCS_LEN + self.items.len() * ITEM_LEN
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, &[self.sender_ssrc, self.media_ssrc]);

        for item in &self.items {
            out.extend_from_slice(&item.ssrc.to_be_bytes());
            // Followed by reserved bits.
            out.extend_from_slice(&[item.sequence_number, 0, 0, 0]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    #[test]
    fn fir() {
        let mut data = [
            0x84, 206, 0, 6, 0, 0, 0, 1, 0, 0, 0, 0, 2, 0xD0, 0x37, 2, 8, 0, 0, 0, 0, 0, 0, 5, 255,
            0, 0, 0,
        ];

        check_round_trip(
            Fir {
                sender_ssrc: 1,
                media_ssrc: 0,
                items: vec![
                    FirItem {
                        ssrc: 0x02D0_3702,
                        sequence_number: 8,
                    },
                    FirItem {
                        ssrc: 5,
                        sequence_number: 255,
                    },
                ],
            },
            &data,
        );

        // Without items and with incomplete ones.
        for words in [2, 3, 5] {
            data[3] = words;
            assert_eq!(Packet::parse(&data), None);
        }
    }
}
