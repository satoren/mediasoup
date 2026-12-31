//! Congestion control feedback (RFC 8888).

use super::{RtcpPacket, FMT_CCFB, RTPFB};
use crate::rtc::ecn::Ecn;
use crate::utils::bytes;

/// Maximum number of packets in the report about a stream.
pub(crate) const MAX_PACKETS_PER_STREAM: usize = 16384;
/// Sender SSRC and report timestamp.
const FIXED_LEN: usize = 8;
const STREAM_HEADER_LEN: usize = 8;
const METRIC_LEN: usize = 2;

const RECEIVED_BIT: u16 = 0x8000;
const ECN_SHIFT: u16 = 13;
const OFFSET_MASK: u16 = 0x1FFF;
/// Arrival time offsets are expressed in units of 1/1024 seconds.
const OFFSET_UNITS_PER_SECOND: i64 = 1024;
/// The packet arrived too long before the report timestamp for the offset to be represented.
const OFFSET_OVERFLOW: u16 = 0x1FFE;
/// The arrival time is unknown or later than the report timestamp.
const OFFSET_UNAVAILABLE: u16 = 0x1FFF;

/// What is told about a packet that was received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CcfbArrival {
    pub(crate) ecn: Ecn,
    /// Time between the arrival and the report timestamp, or `None` if it could not be represented.
    pub(crate) offset_us: Option<i64>,
}

impl CcfbArrival {
    fn from_metric(metric: u16) -> Option<Self> {
        (metric & RECEIVED_BIT != 0).then(|| {
            let offset = metric & OFFSET_MASK;

            Self {
                ecn: Ecn::from_bits((metric >> ECN_SHIFT) as u8),
                offset_us: (offset < OFFSET_OVERFLOW)
                    .then(|| i64::from(offset) * 1_000_000 / OFFSET_UNITS_PER_SECOND),
            }
        })
    }

    fn to_metric(self) -> u16 {
        let offset = match self.offset_us {
            None => OFFSET_UNAVAILABLE,
            Some(offset_us) if offset_us < 0 => OFFSET_UNAVAILABLE,
            Some(offset_us) => (offset_us.saturating_mul(OFFSET_UNITS_PER_SECOND) / 1_000_000)
                .min(i64::from(OFFSET_OVERFLOW)) as u16,
        };

        RECEIVED_BIT | u16::from(self.ecn.to_bits()) << ECN_SHIFT | offset
    }
}

/// Consecutive packets of a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CcfbStream {
    pub(crate) ssrc: u32,
    begin_sequence_number: u16,
    /// They are kept encoded so that a malicious packet does not take much memory.
    metrics: Vec<u16>,
}

impl CcfbStream {
    pub(crate) fn new(ssrc: u32, begin_sequence_number: u16) -> Self {
        Self {
            ssrc,
            begin_sequence_number,
            metrics: Vec::new(),
        }
    }

    /// Adds the next packet, which is `None` if it was not received.
    pub(crate) fn push(&mut self, arrival: Option<CcfbArrival>) {
        debug_assert!(self.metrics.len() < MAX_PACKETS_PER_STREAM);

        self.metrics.push(arrival.map_or(0, CcfbArrival::to_metric));
    }

    /// Sequence number of each packet along with its arrival, or `None` if it was not received.
    pub(crate) fn packets(&self) -> impl Iterator<Item = (u16, Option<CcfbArrival>)> + '_ {
        self.metrics.iter().enumerate().map(|(index, metric)| {
            (
                self.begin_sequence_number.wrapping_add(index as u16),
                CcfbArrival::from_metric(*metric),
            )
        })
    }

    /// Length of the report about a stream with the given number of packets.
    pub(crate) fn len_with(num_packets: usize) -> usize {
        STREAM_HEADER_LEN + bytes::pad_to_4_bytes(num_packets * METRIC_LEN)
    }

    /// Number of packets that fit in a report with the given maximum length.
    pub(crate) fn max_packets(max_len: usize) -> usize {
        // NOTE: An odd number of them takes the same as one more.
        (max_len.saturating_sub(STREAM_HEADER_LEN) / 4 * 4 / METRIC_LEN).min(MAX_PACKETS_PER_STREAM)
    }

    fn parse(data: &[u8]) -> Option<(Self, &[u8])> {
        let (header, rest) = data.split_at_checked(STREAM_HEADER_LEN)?;
        // NOTE: The text of the RFC says that the range is inclusive, which contradicts both that
        // there are no metrics if it is 0 and the known implementations.
        let num_packets = usize::from(bytes::get_u16(header, 6));

        if num_packets > MAX_PACKETS_PER_STREAM {
            return None;
        }

        let (metrics, rest) =
            rest.split_at_checked(bytes::pad_to_4_bytes(num_packets * METRIC_LEN))?;

        Some((
            Self {
                ssrc: bytes::get_u32(header, 0),
                begin_sequence_number: bytes::get_u16(header, 4),
                metrics: metrics
                    .as_chunks::<METRIC_LEN>()
                    .0
                    .iter()
                    .take(num_packets)
                    .map(|metric| {
                        let metric = bytes::get_u16(metric, 0);

                        // The other fields have no meaning if it was not received.
                        if metric & RECEIVED_BIT == 0 {
                            0
                        } else {
                            metric
                        }
                    })
                    .collect(),
            },
            rest,
        ))
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.ssrc.to_be_bytes());
        out.extend_from_slice(&self.begin_sequence_number.to_be_bytes());
        out.extend_from_slice(&(self.metrics.len() as u16).to_be_bytes());

        for metric in &self.metrics {
            out.extend_from_slice(&metric.to_be_bytes());
        }

        if !self.metrics.len().is_multiple_of(2) {
            out.extend_from_slice(&[0; METRIC_LEN]);
        }
    }
}

/// It tells when each packet arrived and its ECN mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ccfb {
    pub(crate) sender_ssrc: u32,
    pub(crate) streams: Vec<CcfbStream>,
    /// When it was generated, as a compact NTP timestamp of the clock of the Sender Reports.
    pub(crate) report_timestamp: u32,
}

impl Ccfb {
    /// Length of a packet without streams.
    pub(crate) const MIN_LEN: usize = super::COMMON_HEADER_LEN + FIXED_LEN;

    pub(super) fn parse(content: &[u8]) -> Option<Self> {
        let (sender_ssrc, rest) = content.split_first_chunk()?;
        let (mut encoded, report_timestamp) = rest.split_last_chunk()?;
        let mut streams = Vec::new();

        while !encoded.is_empty() {
            let (stream, rest) = CcfbStream::parse(encoded)?;

            streams.push(stream);
            encoded = rest;
        }

        Some(Self {
            sender_ssrc: u32::from_be_bytes(*sender_ssrc),
            streams,
            report_timestamp: u32::from_be_bytes(*report_timestamp),
        })
    }
}

impl RtcpPacket for Ccfb {
    fn packet_type(&self) -> u8 {
        RTPFB
    }

    fn count(&self) -> u8 {
        FMT_CCFB
    }

    fn content_len(&self) -> usize {
        FIXED_LEN
            + self
                .streams
                .iter()
                .map(|stream| CcfbStream::len_with(stream.metrics.len()))
                .sum::<usize>()
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.sender_ssrc.to_be_bytes());

        for stream in &self.streams {
            stream.write(out);
        }

        out.extend_from_slice(&self.report_timestamp.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    fn arrival(ecn: Ecn, offset_us: i64) -> Option<CcfbArrival> {
        Some(CcfbArrival {
            ecn,
            offset_us: Some(offset_us),
        })
    }

    fn stream(ssrc: u32, begin: u16, packets: &[Option<CcfbArrival>]) -> CcfbStream {
        let mut stream = CcfbStream::new(ssrc, begin);

        for packet in packets {
            stream.push(*packet);
        }

        stream
    }

    #[test]
    fn round_trip() {
        check_round_trip(
            Ccfb {
                sender_ssrc: 0x0102_0304,
                streams: vec![
                    stream(
                        0x1111_1111,
                        0xFFFF,
                        &[
                            arrival(Ecn::Ect1, 0),
                            None,
                            // 1024 units.
                            arrival(Ecn::Ce, 1_000_000),
                        ],
                    ),
                    stream(0x2222_2222, 7, &[]),
                    stream(
                        0x3333_3333,
                        8,
                        &[arrival(Ecn::NotEct, 500_000), arrival(Ecn::Ect0, 250_000)],
                    ),
                ],
                report_timestamp: 0x0A0B_0C0D,
            },
            &[
                0x8B, 205, 0, 11, 1, 2, 3, 4, // Header.
                0x11, 0x11, 0x11, 0x11, 0xFF, 0xFF, 0, 3, // First stream.
                0xA0, 0, 0, 0, 0xE4, 0, 0, 0, // Its last 2 bytes are padding.
                0x22, 0x22, 0x22, 0x22, 0, 7, 0, 0, // Second stream.
                0x33, 0x33, 0x33, 0x33, 0, 8, 0, 2, // Third stream.
                0x82, 0, 0xC1, 0, 0x0A, 0x0B, 0x0C, 0x0D,
            ],
        );
        // Without streams.
        check_round_trip(
            Ccfb {
                sender_ssrc: 1,
                streams: Vec::new(),
                report_timestamp: 2,
            },
            &[0x8B, 205, 0, 2, 0, 0, 0, 1, 0, 0, 0, 2],
        );
    }

    #[test]
    fn offsets() {
        for (offset_us, metric, parsed_us) in [
            (Some(0), 0x8000, Some(0)),
            (Some(976), 0x8000, Some(0)),
            (Some(977), 0x8001, Some(976)),
            // The highest one.
            (Some(7_998_046), 0x9FFD, Some(7_997_070)),
            (Some(7_998_047), 0x9FFE, None),
            (Some(i64::MAX), 0x9FFE, None),
            (Some(-1), 0x9FFF, None),
            (None, 0x9FFF, None),
        ] {
            let arrival = CcfbArrival {
                ecn: Ecn::NotEct,
                offset_us,
            };

            assert_eq!(arrival.to_metric(), metric, "{offset_us:?}");
            assert_eq!(
                CcfbArrival::from_metric(metric).unwrap().offset_us,
                parsed_us
            );
        }
    }

    #[test]
    fn sequence_numbers_wrap() {
        let stream = stream(1, 65535, &[arrival(Ecn::NotEct, 0), None]);
        let packets: Vec<_> = stream
            .packets()
            .map(|(sequence_number, arrival)| (sequence_number, arrival.is_some()))
            .collect();

        assert_eq!(packets, [(65535, true), (0, false)]);
    }

    #[test]
    fn lengths() {
        for (num_packets, len) in [(0, 8), (1, 12), (2, 12), (3, 16)] {
            assert_eq!(CcfbStream::len_with(num_packets), len);
        }

        for (max_len, num_packets) in [
            (0, 0),
            (8, 0),
            (11, 0),
            (12, 2),
            (15, 2),
            (16, 4),
            (1 << 20, MAX_PACKETS_PER_STREAM),
        ] {
            assert_eq!(CcfbStream::max_packets(max_len), num_packets);
        }
    }

    #[test]
    fn what_is_told_about_lost_packets_is_ignored() {
        let data = [
            0x8B, 205, 0, 5, 0, 0, 0, 1, 0, 0, 0, 2, 0, 3, 0, 1, 0x7F, 0xFF, 0xFF, 0xFF, 0, 0, 0, 4,
        ];
        let (Packet::Ccfb(packet), _) = Packet::parse(&data).unwrap() else {
            panic!();
        };

        assert_eq!(packet.streams[0].packets().collect::<Vec<_>>(), [(3, None)]);
    }

    #[test]
    fn malformed() {
        for data in [
            // Truncated header of a stream.
            &[0x8B, 205, 0, 3, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 0][..],
            // Announced metrics do not fit.
            &[
                0x8B, 205, 0, 5, 0, 0, 0, 1, 0, 0, 0, 2, 0, 3, 0, 3, 0x80, 0, 0x80, 0, 0, 0, 0, 0,
            ],
            // Too many packets.
            &[
                0x8B, 205, 0, 5, 0, 0, 0, 1, 0, 0, 0, 2, 0, 3, 0x40, 1, 0x80, 0, 0x80, 0, 0, 0, 0,
                0,
            ],
        ] {
            assert_eq!(Packet::parse(data), None, "{data:?}");
        }
    }
}
