//! RTP packets of the probing bursts.

use crate::logger::ms_warn_tag;
use crate::rtc::consts::{
    BWE_PROBE_RTP_CLOCK_RATE, BWE_PROBE_RTP_MID, BWE_PROBE_RTP_PAYLOAD_TYPE, BWE_PROBE_RTP_SSRC,
};
use crate::utils::{bytes, crypto};

const MS_CLASS: &str = "RTC::BWE::ProbePacketGenerator";

/// It leaves room for the overhead of SRTP.
const MAX_PACKET_LEN: usize = 1400;
/// 1 Gbps during 20 ms.
const MAX_GENERATE_PACKETS_SIZE: usize = 2_500_000;
/// RTP header plus the header extensions, being the latter one byte header ones: MID,
/// abs-send-time and transport-wide-cc.
pub(crate) const MIN_PACKET_LEN: usize =
    12 + 4 + (1 + BWE_PROBE_RTP_MID.len() + 1 + 3 + 1 + 2usize).next_multiple_of(4);

/// Description of a packet to be built and sent. Its payload is made of zeroes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbePacket {
    pub(crate) ssrc: u32,
    pub(crate) payload_type: u8,
    pub(crate) sequence_number: u16,
    pub(crate) timestamp: u32,
    /// Length of the whole packet, which is [`MIN_PACKET_LEN`] plus the one of the payload.
    pub(crate) len: usize,
    /// Value of the MID extension.
    pub(crate) mid: &'static str,
}

impl ProbePacket {
    pub(crate) fn payload_len(&self) -> usize {
        self.len - MIN_PACKET_LEN
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProbePacketGenerator {
    last_sequence_number: u16,
    base_timestamp: u32,
    /// Clock ticks since `base_timestamp`.
    last_timestamp_ticks: Option<i64>,
}

impl Default for ProbePacketGenerator {
    fn default() -> Self {
        Self {
            last_sequence_number: crypto::random_u32() as u16,
            base_timestamp: crypto::random_u32(),
            last_timestamp_ticks: None,
        }
    }
}

impl ProbePacketGenerator {
    /// Generates packets that carry, at least, the given number of bytes.
    pub(crate) fn generate_packets(&mut self, size: usize, now_us: i64) -> Vec<ProbePacket> {
        if size > MAX_GENERATE_PACKETS_SIZE {
            ms_warn_tag!(
                Bwe,
                "GeneratePackets",
                "burst of more bytes than any real one could be, sending fewer [asked:{size}, sending:{MAX_GENERATE_PACKETS_SIZE}]"
            );
        }

        // It follows the clock so that Sender Reports, which extrapolate it, never go backwards.
        let now_ticks = now_us * i64::from(BWE_PROBE_RTP_CLOCK_RATE / 1000) / 1000;
        let mut remaining = size.min(MAX_GENERATE_PACKETS_SIZE);
        let mut packets = Vec::with_capacity(remaining.div_ceil(MAX_PACKET_LEN));

        while remaining > 0 {
            let ticks = self
                .last_timestamp_ticks
                .map_or(now_ticks, |last_ticks| now_ticks.max(last_ticks + 1));
            let len = bytes::pad_to_4_bytes(remaining).clamp(MIN_PACKET_LEN, MAX_PACKET_LEN);

            self.last_timestamp_ticks = Some(ticks);
            self.last_sequence_number = self.last_sequence_number.wrapping_add(1);
            remaining = remaining.saturating_sub(len);
            packets.push(ProbePacket {
                ssrc: BWE_PROBE_RTP_SSRC,
                payload_type: BWE_PROBE_RTP_PAYLOAD_TYPE,
                sequence_number: self.last_sequence_number,
                timestamp: self.base_timestamp.wrapping_add(ticks as u32),
                len,
                mid: BWE_PROBE_RTP_MID,
            });
        }

        packets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_US: i64 = 100_000_000;

    #[test]
    fn sizes() {
        let mut generator = ProbePacketGenerator::default();

        for (size, lens) in [
            (0, &[][..]),
            (1, &[32]),
            (1000, &[1000]),
            (1001, &[1004]),
            (1400, &[1400]),
            (1401, &[1400, 32]),
            (3000, &[1400, 1400, 200]),
        ] {
            let packets = generator.generate_packets(size, NOW_US);

            assert_eq!(packets.iter().map(|p| p.len).collect::<Vec<_>>(), lens);

            for packet in packets {
                assert_eq!(packet.payload_len(), packet.len - 32);
                assert_eq!((packet.ssrc, packet.payload_type), (1234, 127));
                assert_eq!(packet.mid, "probator");
            }
        }

        let packets = generator.generate_packets(usize::MAX, NOW_US);
        let total: usize = packets.iter().map(|packet| packet.len).sum();

        assert!((2_500_000..2_501_400).contains(&total));
    }

    #[test]
    fn sequence_numbers_and_timestamps() {
        let mut generator = ProbePacketGenerator::default();
        let mut packets = generator.generate_packets(2800, NOW_US);

        packets.extend(generator.generate_packets(1400, NOW_US));
        packets.extend(generator.generate_packets(1400, NOW_US + 1_000_000));

        let deltas: Vec<_> = packets
            .iter()
            .zip(&packets[1..])
            .map(|(a, b)| {
                (
                    b.sequence_number.wrapping_sub(a.sequence_number),
                    b.timestamp.wrapping_sub(a.timestamp),
                )
            })
            .collect();

        assert_eq!(deltas, [(1, 1), (1, 1), (1, 90_000 - 2)]);
    }
}
