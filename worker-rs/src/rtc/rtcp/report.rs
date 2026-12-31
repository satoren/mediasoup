//! Sender Report and Receiver Report (RFC 3550).

use super::{RtcpPacket, COMMON_HEADER_LEN, RR, SR};
use crate::utils::bytes;
use crate::utils::time::Ntp;

const SENDER_INFO_LEN: usize = 24;
const RECEIVER_INFO_LEN: usize = 4;

pub(crate) const REPORT_BLOCK_LEN: usize = 24;
/// The reception report count has 5 bits.
pub(crate) const MAX_REPORT_BLOCKS: usize = 31;
/// Length of a Sender Report without report blocks.
pub(crate) const SENDER_REPORT_HEADER_LEN: usize = COMMON_HEADER_LEN + SENDER_INFO_LEN;
/// Length of a Receiver Report without report blocks.
pub(crate) const RECEIVER_REPORT_HEADER_LEN: usize = COMMON_HEADER_LEN + RECEIVER_INFO_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ReportBlock {
    pub(crate) ssrc: u32,
    /// Since the previous report, in units of 1/256.
    pub(crate) fraction_lost: u8,
    /// Clamped to 24 bits when serialized.
    pub(crate) total_lost: i32,
    pub(crate) extended_highest_seq: u32,
    pub(crate) jitter: u32,
    /// Compact NTP, or 0 if none was received.
    pub(crate) last_sender_report: u32,
    /// In units of 1/65536 seconds.
    pub(crate) delay_since_last_sender_report: u32,
}

impl ReportBlock {
    fn parse(data: &[u8]) -> Self {
        Self {
            ssrc: bytes::get_u32(data, 0),
            fraction_lost: data[4],
            total_lost: bytes::get_i24(data, 5),
            extended_highest_seq: bytes::get_u32(data, 8),
            jitter: bytes::get_u32(data, 12),
            last_sender_report: bytes::get_u32(data, 16),
            delay_since_last_sender_report: bytes::get_u32(data, 20),
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        // Clamped as in RFC 3550 Appendix A.3.
        let total_lost = self.total_lost.clamp(-(1 << 23), (1 << 23) - 1) as u32 & 0x00FF_FFFF;

        super::write_u32s(
            out,
            &[
                self.ssrc,
                u32::from(self.fraction_lost) << 24 | total_lost,
                self.extended_highest_seq,
                self.jitter,
                self.last_sender_report,
                self.delay_since_last_sender_report,
            ],
        );
    }
}

/// Profile-specific extensions after the report blocks are ignored.
fn parse_report_blocks(count: u8, data: &[u8]) -> Option<Vec<ReportBlock>> {
    let blocks = data.get(..usize::from(count) * REPORT_BLOCK_LEN)?;

    Some(
        blocks
            .as_chunks::<REPORT_BLOCK_LEN>()
            .0
            .iter()
            .map(|block| ReportBlock::parse(block))
            .collect(),
    )
}

/// Those that fit in the packet.
fn valid_report_blocks(report_blocks: &[ReportBlock]) -> &[ReportBlock] {
    &report_blocks[..report_blocks.len().min(MAX_REPORT_BLOCKS)]
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SenderReport {
    pub(crate) ssrc: u32,
    pub(crate) ntp: Ntp,
    pub(crate) rtp_timestamp: u32,
    pub(crate) packet_count: u32,
    pub(crate) octet_count: u32,
    /// Up to [`MAX_REPORT_BLOCKS`], the remaining ones are not serialized.
    pub(crate) report_blocks: Vec<ReportBlock>,
}

impl SenderReport {
    pub(super) fn parse(count: u8, content: &[u8]) -> Option<Self> {
        let (info, report_blocks) = content.split_at_checked(SENDER_INFO_LEN)?;

        Some(Self {
            ssrc: bytes::get_u32(info, 0),
            ntp: Ntp {
                seconds: bytes::get_u32(info, 4),
                fractions: bytes::get_u32(info, 8),
            },
            rtp_timestamp: bytes::get_u32(info, 12),
            packet_count: bytes::get_u32(info, 16),
            octet_count: bytes::get_u32(info, 20),
            report_blocks: parse_report_blocks(count, report_blocks)?,
        })
    }
}

impl RtcpPacket for SenderReport {
    fn packet_type(&self) -> u8 {
        SR
    }

    fn count(&self) -> u8 {
        valid_report_blocks(&self.report_blocks).len() as u8
    }

    fn content_len(&self) -> usize {
        SENDER_INFO_LEN + usize::from(self.count()) * REPORT_BLOCK_LEN
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(
            out,
            &[
                self.ssrc,
                self.ntp.seconds,
                self.ntp.fractions,
                self.rtp_timestamp,
                self.packet_count,
                self.octet_count,
            ],
        );

        for report_block in valid_report_blocks(&self.report_blocks) {
            report_block.write(out);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ReceiverReport {
    pub(crate) ssrc: u32,
    /// Up to [`MAX_REPORT_BLOCKS`], the remaining ones are not serialized.
    pub(crate) report_blocks: Vec<ReportBlock>,
}

impl ReceiverReport {
    pub(super) fn parse(count: u8, content: &[u8]) -> Option<Self> {
        let (info, report_blocks) = content.split_at_checked(RECEIVER_INFO_LEN)?;

        Some(Self {
            ssrc: bytes::get_u32(info, 0),
            report_blocks: parse_report_blocks(count, report_blocks)?,
        })
    }
}

impl RtcpPacket for ReceiverReport {
    fn packet_type(&self) -> u8 {
        RR
    }

    fn count(&self) -> u8 {
        valid_report_blocks(&self.report_blocks).len() as u8
    }

    fn content_len(&self) -> usize {
        RECEIVER_INFO_LEN + usize::from(self.count()) * REPORT_BLOCK_LEN
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, &[self.ssrc]);

        for report_block in valid_report_blocks(&self.report_blocks) {
            report_block.write(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    const REPORT_BLOCK: ReportBlock = ReportBlock {
        ssrc: 0x0193_2DB4,
        fraction_lost: 5,
        total_lost: 258,
        extended_highest_seq: 131_088,
        jitter: 15,
        last_sender_report: 0xB2C3_1234,
        delay_since_last_sender_report: 32768,
    };

    #[rustfmt::skip]
    const REPORT_BLOCK_DATA: [u8; 24] = [
        0x01, 0x93, 0x2D, 0xB4,
        5, 0, 1, 2,
        0, 2, 0, 0x10,
        0, 0, 0, 15,
        0xB2, 0xC3, 0x12, 0x34,
        0, 0, 0x80, 0,
    ];

    #[test]
    fn sender_report() {
        #[rustfmt::skip]
        let info = [
            0x81, 200, 0, 12,
            0x5D, 0x93, 0x15, 0x34,
            0xE7, 0xA1, 0xB2, 0xC3,
            0x12, 0x34, 0x56, 0x78,
            0x0A, 0x0B, 0x0C, 0x0D,
            0, 0, 3, 0xE8,
            0, 1, 0xE2, 0x40,
        ];

        check_round_trip(
            SenderReport {
                ssrc: 0x5D93_1534,
                ntp: Ntp {
                    seconds: 0xE7A1_B2C3,
                    fractions: 0x1234_5678,
                },
                rtp_timestamp: 0x0A0B_0C0D,
                packet_count: 1000,
                octet_count: 123_456,
                report_blocks: vec![REPORT_BLOCK],
            },
            &[&info[..], &REPORT_BLOCK_DATA].concat(),
        );
        // The announced report block is missing.
        assert_eq!(
            Packet::parse(&[&info[..3], &[6], &info[4..]].concat()),
            None
        );
        // Without sender info.
        assert_eq!(Packet::parse(&[0x80, 200, 0, 1, 0, 0, 4, 87]), None);
    }

    #[test]
    fn receiver_report() {
        let header = [0x82, 201, 0, 13, 0, 0, 4, 87];
        let last_block = ReportBlock {
            ssrc: 1234,
            total_lost: -1,
            extended_highest_seq: u32::MAX,
            ..Default::default()
        };
        #[rustfmt::skip]
        let last_block_data = [
            0, 0, 4, 0xD2,
            0, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF,
            0, 0, 0, 0,
            0, 0, 0, 0,
            0, 0, 0, 0,
        ];
        let packet = ReceiverReport {
            ssrc: 1111,
            report_blocks: vec![REPORT_BLOCK, last_block],
        };
        let mut data = [&header[..], &REPORT_BLOCK_DATA, &last_block_data].concat();

        check_round_trip(packet.clone(), &data);

        // Profile-specific extensions are ignored.
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        data[3] += 1;
        assert_eq!(Packet::parse(&data), Some((packet.into(), 60)));

        for data in [
            &[0x80, 201, 0, 0][..],
            &[0x81, 201, 0, 1, 0, 0, 4, 87],
            &[&[0x82, 201, 0, 7], &data[4..32]].concat(),
        ] {
            assert_eq!(Packet::parse(data), None);
        }
    }

    #[test]
    fn limits() {
        let packet = ReceiverReport {
            ssrc: 1,
            report_blocks: [8_388_607, 8_388_608, -8_388_608, -8_388_609]
                .into_iter()
                .chain([0; 30])
                .map(|total_lost| ReportBlock {
                    total_lost,
                    ..Default::default()
                })
                .collect(),
        };
        let Some((Packet::ReceiverReport(parsed), len)) = Packet::parse(&packet.to_vec()) else {
            panic!("wrong packet");
        };
        let total_losts: Vec<_> = parsed.report_blocks.iter().map(|b| b.total_lost).collect();

        assert_eq!((len, packet.len()), (8 + 31 * 24, 8 + 31 * 24));
        assert_eq!(total_losts.len(), MAX_REPORT_BLOCKS);
        assert_eq!(
            total_losts[..4],
            [8_388_607, 8_388_607, -8_388_608, -8_388_608]
        );
    }
}
