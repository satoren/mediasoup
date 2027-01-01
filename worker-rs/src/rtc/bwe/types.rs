//! Types and arithmetic shared by the estimators.

use crate::rtc::ecn::Ecn;

/// There is no limit at all. It is a value, rather than `None`, since bitrates are mostly compared
/// and clamped.
pub(crate) const BITRATE_INFINITE: i64 = i64::MAX;

/// Applies a factor to a bitrate, rounding the result since truncating it every time would drift
/// downwards. It never overflows.
pub(crate) fn apply_bitrate_factor(bitrate: i64, factor: f64) -> i64 {
    // NOTE: The conversion saturates.
    ((bitrate as f64 * factor).round() as i64).max(0)
}

/// Bitrate that results from sending the given bytes.
pub(crate) fn bitrate_of(bytes: i64, duration_us: i64) -> i64 {
    bytes.saturating_mul(8_000_000) / duration_us
}

/// Bytes that the bitrate carries in the given time.
pub(crate) fn bytes_in(bitrate: i64, duration_us: i64) -> i64 {
    (bitrate.saturating_mul(duration_us)).saturating_add(4_000_000) / 8_000_000
}

/// How the network behaves according to the delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum BandwidthUsage {
    #[default]
    Normal,
    /// Queues are being emptied.
    Underusing,
    /// Queues are filling up.
    Overusing,
}

/// Capacity of the link measured by other means, used to bound the rate control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct NetworkStateEstimate {
    pub(crate) link_capacity_lower: Option<i64>,
    pub(crate) link_capacity_upper: Option<i64>,
}

/// Input of the rate control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RateControlInput {
    pub(crate) bandwidth_usage: BandwidthUsage,
    /// Bitrate acknowledged by the receiver, if measured.
    pub(crate) estimated_throughput: Option<i64>,
}

/// Burst of packets that a probe is sent as. It goes with each of them, so that the result is
/// discarded if too few come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ProbeCluster {
    pub(crate) id: i64,
    pub(crate) min_probes: i64,
    pub(crate) min_bytes: i64,
    /// Whether the packet was generated for the burst. Otherwise it is media sent in the meantime, which
    /// uses the same link.
    pub(crate) is_probe: bool,
}

/// Burst that was asked for but not sent yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeClusterConfig {
    pub(crate) id: i64,
    pub(crate) at_us: i64,
    pub(crate) target_bitrate: i64,
    pub(crate) target_duration_us: i64,
    /// Time between two consecutive shots of packets. It cannot be 0.
    pub(crate) min_probe_delta_us: i64,
    pub(crate) target_probe_count: i64,
}

/// Packet that was sent and whose feedback is awaited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SentPacket {
    /// Unwrapped wide sequence number.
    pub(crate) sequence_number: i64,
    pub(crate) send_time_us: i64,
    /// It includes the overhead up to the IP layer.
    pub(crate) size: usize,
    /// Size of the packets sent before this one that are not part of any feedback.
    pub(crate) prior_unacked_data: usize,
    pub(crate) probe_cluster: Option<ProbeCluster>,
    /// Mark with which it was sent.
    pub(crate) ecn: Ecn,
}

/// What a feedback says about a sent packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PacketResult {
    pub(crate) sent_packet: SentPacket,
    /// Whether it reached the receiver.
    pub(crate) received: bool,
    /// `None` if it was lost or if its arrival time is unknown.
    pub(crate) receive_time_us: Option<i64>,
    /// Mark with which it was received, if reported.
    pub(crate) ecn: Ecn,
}

/// Sent packet that reached the receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ReceivedPacket {
    pub(crate) sent_packet: SentPacket,
    pub(crate) receive_time_us: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct TransportPacketsFeedback {
    /// When this feedback was received, in the local clock.
    pub(crate) feedback_time_us: i64,
    /// All reported packets, received or not.
    pub(crate) packets: Vec<PacketResult>,
}

impl TransportPacketsFeedback {
    /// When the last packet that did not reach the receiver was sent.
    pub(crate) fn last_lost_sent_us(&self) -> Option<i64> {
        self.packets
            .iter()
            .filter(|packet| !packet.received)
            .map(|packet| packet.sent_packet.send_time_us)
            .max()
    }

    /// Packets that did not reach the receiver. The arrival time of the other ones may be unknown.
    pub(crate) fn num_lost_packets(&self) -> usize {
        self.packets
            .iter()
            .filter(|packet| !packet.received)
            .count()
    }

    /// Packets that reached the receiver at a known time, sorted by arrival time. Send time and sequence number
    /// break the ties, which are common since arrival times have a coarse resolution.
    pub(crate) fn received_packets(&self) -> Vec<ReceivedPacket> {
        let mut packets: Vec<_> = self
            .packets
            .iter()
            .filter_map(|packet| {
                Some(ReceivedPacket {
                    sent_packet: packet.sent_packet,
                    receive_time_us: packet.receive_time_us?,
                })
            })
            .collect();

        packets.sort_by_key(|packet| {
            (
                packet.receive_time_us,
                packet.sent_packet.send_time_us,
                packet.sent_packet.sequence_number,
            )
        });

        packets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_received_at_an_unknown_time_are_not_lost() {
        let result = |received, receive_time_us| PacketResult {
            received,
            receive_time_us,
            ..Default::default()
        };
        let feedback = TransportPacketsFeedback {
            feedback_time_us: 0,
            packets: vec![
                result(true, Some(1)),
                result(true, None),
                result(false, None),
            ],
        };

        assert_eq!(feedback.num_lost_packets(), 1);
        assert_eq!(feedback.received_packets().len(), 1);
    }

    #[test]
    fn bitrate_factors() {
        for (bitrate, factor, expected) in [
            (1000, 0.5, 500),
            (1_000_000, 1.08, 1_080_000),
            (1001, 0.5, 501),
            (1000, 0.0, 0),
            (1000, -1.0, 0),
            (0, 2.0, 0),
            (BITRATE_INFINITE, 2.0, BITRATE_INFINITE),
            (BITRATE_INFINITE, 1.0, BITRATE_INFINITE),
            (BITRATE_INFINITE / 2, 4.0, BITRATE_INFINITE),
            (600_000, 1.02, 612_000),
            (600_000, 0.95, 570_000),
            (600_000, 1.0, 600_000),
            // Rounded to the nearest.
            (3, 0.4, 1),
            (3, 0.5, 2),
            (7, 0.5, 4),
        ] {
            assert_eq!(apply_bitrate_factor(bitrate, factor), expected);
        }
    }
}
