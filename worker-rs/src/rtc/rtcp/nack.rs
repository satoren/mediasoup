//! Generic NACK (RFC 4585).

use super::{RtcpPacket, FEEDBACK_HEADER_LEN, FEEDBACK_SSRCS_LEN, FMT_NACK, RTPFB};
use crate::utils::bytes;

const ITEM_LEN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NackItem {
    /// Sequence number of a lost packet.
    pub(crate) packet_id: u16,
    /// Bit `i` tells that `packet_id + i + 1` is also lost.
    pub(crate) lost_packet_bitmask: u16,
}

impl NackItem {
    /// Sequence numbers of all lost packets.
    pub(crate) fn sequence_numbers(self) -> impl Iterator<Item = u16> {
        std::iter::once(self.packet_id).chain(
            (0..16)
                .filter(move |bit| (self.lost_packet_bitmask >> bit) & 1 != 0)
                .map(move |bit| self.packet_id.wrapping_add(bit + 1)),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Nack {
    pub(crate) sender_ssrc: u32,
    pub(crate) media_ssrc: u32,
    /// It must have at least one.
    pub(crate) items: Vec<NackItem>,
}

impl Nack {
    /// Creates as many packets of up to `max_len` bytes as needed to notify the given lost packets,
    /// which must be sorted.
    pub(crate) fn from_sequence_numbers(
        sender_ssrc: u32,
        media_ssrc: u32,
        sequence_numbers: &[u16],
        max_len: usize,
    ) -> Vec<Self> {
        let max_items = (max_len.saturating_sub(FEEDBACK_HEADER_LEN) / ITEM_LEN).max(1);
        let mut items: Vec<NackItem> = Vec::new();

        for seq in sequence_numbers {
            if let Some(item) = items.last_mut() {
                let shift = seq.wrapping_sub(item.packet_id).wrapping_sub(1);

                if shift < 16 {
                    item.lost_packet_bitmask |= 1 << shift;

                    continue;
                }
            }

            items.push(NackItem {
                packet_id: *seq,
                lost_packet_bitmask: 0,
            });
        }

        items
            .chunks(max_items)
            .map(|items| Self {
                sender_ssrc,
                media_ssrc,
                items: items.to_vec(),
            })
            .collect()
    }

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
                .map(|item| NackItem {
                    packet_id: bytes::get_u16(item, 0),
                    lost_packet_bitmask: bytes::get_u16(item, 2),
                })
                .collect(),
        })
    }
}

impl RtcpPacket for Nack {
    fn packet_type(&self) -> u8 {
        RTPFB
    }

    fn count(&self) -> u8 {
        FMT_NACK
    }

    fn content_len(&self) -> usize {
        FEEDBACK_SSRCS_LEN + self.items.len() * ITEM_LEN
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, &[self.sender_ssrc, self.media_ssrc]);

        for item in &self.items {
            out.extend_from_slice(&item.packet_id.to_be_bytes());
            out.extend_from_slice(&item.lost_packet_bitmask.to_be_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    #[test]
    fn nack() {
        let mut data = [
            0x81, 205, 0, 4, 0, 0, 0, 1, 3, 0x30, 0xBD, 0xEE, 0x0B, 0x8F, 0, 5, 0xFF, 0xFF, 0x80, 0,
        ];
        let items = vec![
            NackItem {
                packet_id: 2959,
                lost_packet_bitmask: 5,
            },
            NackItem {
                packet_id: 65535,
                lost_packet_bitmask: 0x8000,
            },
        ];

        assert_eq!(
            items[0].sequence_numbers().collect::<Vec<_>>(),
            [2959, 2960, 2962]
        );
        assert_eq!(items[1].sequence_numbers().collect::<Vec<_>>(), [65535, 15]);
        check_round_trip(
            Nack {
                sender_ssrc: 1,
                media_ssrc: 0x0330_BDEE,
                items,
            },
            &data,
        );

        data[3] = 2;
        assert_eq!(Packet::parse(&data), None);
    }

    #[test]
    fn from_sequence_numbers() {
        let seqs = [65534, 65535, 14, 15, 100];
        let nacks = Nack::from_sequence_numbers(1, 2, &seqs, 20);
        let single = Nack::from_sequence_numbers(1, 2, &seqs, 1200);
        let nacked = |nacks: &[Nack]| {
            nacks
                .iter()
                .flat_map(|nack| &nack.items)
                .flat_map(|item| item.sequence_numbers())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            nacks.iter().map(RtcpPacket::len).collect::<Vec<_>>(),
            [20, 16]
        );
        assert_eq!(nacked(&nacks), seqs);
        assert_eq!(single.len(), 1);
        assert_eq!(nacked(&single), seqs);
        assert!(Nack::from_sequence_numbers(1, 2, &[], 1200).is_empty());
    }
}
