//! Extended Reports (RFC 3611).

use super::{RtcpPacket, COMMON_HEADER_LEN, XR};
use crate::utils::bytes;
use crate::utils::time::Ntp;

const BLOCK_HEADER_LEN: usize = 4;
const RRT_CONTENT_LEN: usize = 8;

/// Block types.
const BT_RRT: u8 = 4;
const BT_DLRR: u8 = 5;

pub(crate) const DLRR_SUB_BLOCK_LEN: usize = 12;
/// Length of a packet without blocks.
pub(crate) const XR_HEADER_LEN: usize = COMMON_HEADER_LEN + 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DlrrSubBlock {
    pub(crate) ssrc: u32,
    /// Compact NTP, or 0 if none was received.
    pub(crate) last_receiver_report: u32,
    /// In units of 1/65536 seconds.
    pub(crate) delay_since_last_receiver_report: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExtendedReport {
    ReceiverReferenceTime(Ntp),
    Dlrr(Vec<DlrrSubBlock>),
    Unknown {
        block_type: u8,
        type_specific: u8,
        /// Its length must be multiple of 4.
        content: Vec<u8>,
    },
}

impl ExtendedReport {
    /// Length once serialized.
    pub(crate) fn len(&self) -> usize {
        BLOCK_HEADER_LEN
            + match self {
                Self::ReceiverReferenceTime(_) => RRT_CONTENT_LEN,
                Self::Dlrr(sub_blocks) => sub_blocks.len() * DLRR_SUB_BLOCK_LEN,
                Self::Unknown { content, .. } => bytes::pad_to_4_bytes(content.len()),
            }
    }

    /// Returns it along with the remaining data.
    fn parse(data: &[u8]) -> Option<(Self, &[u8])> {
        let header = data.get(..BLOCK_HEADER_LEN)?;
        let len = (usize::from(bytes::get_u16(header, 2)) + 1) * 4;
        let content = data.get(BLOCK_HEADER_LEN..len)?;
        let report = match header[0] {
            BT_RRT => {
                if content.len() != RRT_CONTENT_LEN {
                    return None;
                }

                Self::ReceiverReferenceTime(Ntp {
                    seconds: bytes::get_u32(content, 0),
                    fractions: bytes::get_u32(content, 4),
                })
            }
            BT_DLRR => {
                let (sub_blocks, remainder) = content.as_chunks::<DLRR_SUB_BLOCK_LEN>();

                if !remainder.is_empty() {
                    return None;
                }

                Self::Dlrr(
                    sub_blocks
                        .iter()
                        .map(|sub_block| DlrrSubBlock {
                            ssrc: bytes::get_u32(sub_block, 0),
                            last_receiver_report: bytes::get_u32(sub_block, 4),
                            delay_since_last_receiver_report: bytes::get_u32(sub_block, 8),
                        })
                        .collect(),
                )
            }
            block_type => Self::Unknown {
                block_type,
                type_specific: header[1],
                content: content.to_vec(),
            },
        };

        Some((report, &data[len..]))
    }

    fn write(&self, out: &mut Vec<u8>) {
        let start = out.len();
        let (block_type, type_specific) = match self {
            Self::ReceiverReferenceTime(_) => (BT_RRT, 0),
            Self::Dlrr(_) => (BT_DLRR, 0),
            Self::Unknown {
                block_type,
                type_specific,
                ..
            } => (*block_type, *type_specific),
        };

        out.extend_from_slice(&[block_type, type_specific]);
        out.extend_from_slice(&((self.len() / 4 - 1) as u16).to_be_bytes());

        match self {
            Self::ReceiverReferenceTime(ntp) => {
                super::write_u32s(out, &[ntp.seconds, ntp.fractions]);
            }
            Self::Dlrr(sub_blocks) => {
                for sub_block in sub_blocks {
                    super::write_u32s(
                        out,
                        &[
                            sub_block.ssrc,
                            sub_block.last_receiver_report,
                            sub_block.delay_since_last_receiver_report,
                        ],
                    );
                }
            }
            Self::Unknown { content, .. } => {
                out.extend_from_slice(content);
                out.resize(start + self.len(), 0);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Xr {
    pub(crate) ssrc: u32,
    pub(crate) reports: Vec<ExtendedReport>,
}

impl Xr {
    pub(super) fn parse(content: &[u8]) -> Option<Self> {
        let (ssrc, mut remaining) = content.split_at_checked(4)?;
        let mut reports = Vec::new();

        while !remaining.is_empty() {
            let report;

            (report, remaining) = ExtendedReport::parse(remaining)?;
            reports.push(report);
        }

        Some(Self {
            ssrc: bytes::get_u32(ssrc, 0),
            reports,
        })
    }
}

impl RtcpPacket for Xr {
    fn packet_type(&self) -> u8 {
        XR
    }

    fn count(&self) -> u8 {
        0
    }

    fn content_len(&self) -> usize {
        4 + self.reports.iter().map(ExtendedReport::len).sum::<usize>()
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, &[self.ssrc]);

        for report in &self.reports {
            report.write(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    #[test]
    fn round_trip() {
        #[rustfmt::skip]
        let data = [
            0x80, 207, 0, 10,
            0x12, 0x34, 0x56, 0x78,
            4, 0, 0, 2, 0, 0, 4, 87, 0, 0, 8, 174,
            5, 0, 0, 3, 0, 0, 13, 5, 0, 0, 17, 92, 0, 0, 21, 179,
            9, 8, 0, 1, 1, 2, 3, 4,
        ];

        check_round_trip(
            Xr {
                ssrc: 0x1234_5678,
                reports: vec![
                    ExtendedReport::ReceiverReferenceTime(Ntp {
                        seconds: 1111,
                        fractions: 2222,
                    }),
                    ExtendedReport::Dlrr(vec![DlrrSubBlock {
                        ssrc: 3333,
                        last_receiver_report: 4444,
                        delay_since_last_receiver_report: 5555,
                    }]),
                    ExtendedReport::Unknown {
                        block_type: 9,
                        type_specific: 8,
                        content: vec![1, 2, 3, 4],
                    },
                ],
            },
            &data,
        );
        check_round_trip(
            Xr {
                ssrc: 1,
                reports: vec![ExtendedReport::Dlrr(Vec::new())],
            },
            &[0x80, 207, 0, 2, 0, 0, 0, 1, 5, 0, 0, 0],
        );
    }

    #[test]
    fn malformed() {
        for data in [
            &[0x80, 207, 0, 0][..],
            // Too high length of the block.
            &[0x80, 207, 0, 2, 0, 0, 0, 1, 9, 0, 0, 1],
            // Wrong length of RRT and DLRR.
            &[0x80, 207, 0, 3, 0, 0, 0, 1, 4, 0, 0, 1, 0, 0, 0, 0],
            &[0x80, 207, 0, 3, 0, 0, 0, 1, 5, 0, 0, 1, 0, 0, 0, 0],
        ] {
            assert_eq!(Packet::parse(data), None, "{data:?}");
        }
    }

    #[test]
    fn number_of_blocks() {
        // Without blocks, and with one without content.
        for (reports, data) in [
            (vec![], &[0x80, 207, 0, 1, 0, 0, 0, 1][..]),
            (
                vec![ExtendedReport::Unknown {
                    block_type: 99,
                    type_specific: 0,
                    content: Vec::new(),
                }],
                &[0x80, 207, 0, 2, 0, 0, 0, 1, 99, 0, 0, 0],
            ),
        ] {
            check_round_trip(Xr { ssrc: 1, reports }, data);
        }

        // Many sub-blocks.
        let packet = Xr {
            ssrc: 1,
            reports: vec![ExtendedReport::Dlrr(
                (1..=50)
                    .map(|idx| DlrrSubBlock {
                        ssrc: idx,
                        last_receiver_report: 1000 + idx,
                        delay_since_last_receiver_report: 2000 + idx,
                    })
                    .collect(),
            )],
        };
        let data = packet.to_vec();

        assert_eq!(data.len(), 8 + 4 + 50 * 12);
        check_round_trip(packet, &data);
    }
}
