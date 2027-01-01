//! Target bitrate based on the delay of the packets reported by transport-cc feedback.

use super::aimd_rate_control::{AimdRateControl, AimdRateControlOptions};
use super::inter_arrival_delta::InterArrivalDelta;
use super::trendline_estimator::TrendlineEstimator;
use super::types::{
    apply_bitrate_factor, BandwidthUsage, NetworkStateEstimate, RateControlInput, ReceivedPacket,
};
use crate::logger::{ms_debug_tag, ms_warn_tag};

const MS_CLASS: &str = "RTC::BWE::DelayBasedBwe";

/// Time without packets after which the state of the stream is reset.
const STREAM_TIMEOUT_US: i64 = 2_000_000;
/// A group has all packets sent within this time of the first one.
const SEND_TIME_GROUP_LENGTH_US: i64 = 5000;

/// How many times the recent bitrate the average one must be to take it as a fall of the capacity.
const CAPACITY_FALL_FACTOR: f64 = 1.5;

/// Bitrate acknowledged by the receiver.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AckedBitrate {
    pub(crate) average: Option<i64>,
    /// During the last frames.
    pub(crate) recent: Option<i64>,
}

impl AckedBitrate {
    /// What the link delivers during an overuse. The average says nothing about it if the capacity has
    /// just fallen, since it includes what was delivered before, nor right after a higher layer is sent,
    /// since it is still the one of the previous layer.
    ///
    /// What is measured in such a short time as the recent one is usually a bit lower than the capacity,
    /// so it only replaces the average if it is much lower. Otherwise every overuse would reduce the
    /// bitrate more than needed.
    fn during_overuse(self) -> Option<i64> {
        let average = self.average?;
        let recent = self.recent.unwrap_or(average);
        let has_capacity_fallen = apply_bitrate_factor(recent, CAPACITY_FALL_FACTOR) < average;

        Some(if has_capacity_fallen {
            recent
        } else {
            recent.max(average)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct DelayBasedBweResult {
    /// New target bitrate, if it was computed.
    pub(crate) target_bitrate: Option<i64>,
    /// Whether it comes from a probe.
    pub(crate) probe: bool,
    /// Whether the detector went back to normal after underusing.
    pub(crate) recovered_from_overuse: bool,
    pub(crate) delay_detector_state: BandwidthUsage,
}

/// Packets are grouped into bursts, the deltas between them feed the trendline detector and what it
/// says drives the rate control.
#[derive(Debug, Clone)]
pub(crate) struct DelayBasedBwe {
    inter_arrival_delta: InterArrivalDelta,
    delay_detector: TrendlineEstimator,
    last_seen_packet_us: Option<i64>,
    rate_control: AimdRateControl,
    previous_bitrate: i64,
    previous_state: BandwidthUsage,
}

impl Default for DelayBasedBwe {
    fn default() -> Self {
        Self {
            inter_arrival_delta: InterArrivalDelta::new(SEND_TIME_GROUP_LENGTH_US),
            delay_detector: TrendlineEstimator::default(),
            last_seen_packet_us: None,
            rate_control: AimdRateControl::new(AimdRateControlOptions {
                send_side: true,
                ..Default::default()
            }),
            previous_bitrate: 0,
            previous_state: BandwidthUsage::Normal,
        }
    }
}

impl DelayBasedBwe {
    /// Packets must be sorted by arrival time.
    pub(crate) fn handle_feedback(
        &mut self,
        packets: &[ReceivedPacket],
        feedback_time_us: i64,
        acked_bitrate: AckedBitrate,
        probe_bitrate: Option<i64>,
        network_estimate: Option<NetworkStateEstimate>,
        in_alr: bool,
    ) -> DelayBasedBweResult {
        if packets.is_empty() {
            ms_warn_tag!(
                Bwe,
                "IncomingPacketFeedbackVector",
                "very late feedback received"
            );

            return DelayBasedBweResult::default();
        }

        let mut recovered_from_overuse = false;

        for packet in packets {
            let previous_state = self.delay_detector.state();

            self.handle_packet(packet, feedback_time_us);
            recovered_from_overuse |= previous_state == BandwidthUsage::Underusing
                && self.delay_detector.state() == BandwidthUsage::Normal;
        }

        self.rate_control.set_in_application_limited_region(in_alr);
        self.rate_control
            .set_network_state_estimate(network_estimate);

        self.maybe_update_estimate(
            acked_bitrate,
            probe_bitrate,
            recovered_from_overuse,
            feedback_time_us,
        )
    }

    pub(crate) fn on_rtt_update(&mut self, rtt_us: i64) {
        self.rate_control.set_rtt_us(rtt_us);
    }

    pub(crate) fn set_start_bitrate(&mut self, bitrate: i64) {
        ms_debug_tag!(
            Bwe,
            "SetStartBitrate",
            "setting start bitrate [bitrate:{bitrate}]"
        );
        self.rate_control.set_start_bitrate(bitrate);
    }

    pub(crate) fn set_min_bitrate(&mut self, bitrate: i64) {
        self.rate_control.set_min_bitrate(bitrate);
    }

    /// Whether the bitrate must not increase, since the network says that there is congestion.
    pub(crate) fn inhibit_increase(&mut self, inhibit: bool) {
        self.rate_control.inhibit_increase(inhibit);
    }

    /// Reduces the bitrate because the network says that there is congestion. `None` if the delay
    /// already did it.
    pub(crate) fn reduce(&mut self, factor: f64, now_us: i64) -> Option<i64> {
        if self.previous_state == BandwidthUsage::Overusing {
            return None;
        }

        self.rate_control.set_estimate(
            apply_bitrate_factor(self.rate_control.latest_estimate(), factor),
            now_us,
        );
        self.previous_bitrate = self.rate_control.latest_estimate();

        Some(self.previous_bitrate)
    }

    /// Raises the bitrate to one that the link is known to deliver. Returns whether it was lower. Nothing is done
    /// while the increase is inhibited.
    pub(crate) fn raise(&mut self, bitrate: i64, now_us: i64) -> bool {
        if self.previous_bitrate >= bitrate || self.rate_control.is_increase_inhibited() {
            return false;
        }

        self.rate_control.set_estimate(bitrate, now_us);
        self.previous_bitrate = self.rate_control.latest_estimate();

        true
    }

    /// What the rate control holds, if it is valid.
    #[cfg(test)]
    pub(crate) fn latest_estimate(&self) -> Option<i64> {
        self.rate_control
            .is_valid_estimate()
            .then(|| self.rate_control.latest_estimate())
    }

    /// Last target bitrate that was reported.
    pub(crate) fn last_reported_estimate(&self) -> i64 {
        self.previous_bitrate
    }

    /// Last state of the detector that was reported.
    pub(crate) fn last_state(&self) -> BandwidthUsage {
        self.previous_state
    }

    fn handle_packet(&mut self, packet: &ReceivedPacket, now_us: i64) {
        // What was measured before such a silence does not describe the link anymore.
        if self
            .last_seen_packet_us
            .is_none_or(|last_us| now_us - last_us > STREAM_TIMEOUT_US)
        {
            self.inter_arrival_delta = InterArrivalDelta::new(SEND_TIME_GROUP_LENGTH_US);
            self.delay_detector = TrendlineEstimator::default();
        }

        self.last_seen_packet_us = Some(now_us);

        if let Some(deltas) = self.inter_arrival_delta.compute_deltas(
            packet.sent_packet.send_time_us,
            packet.receive_time_us,
            now_us,
            packet.sent_packet.size,
        ) {
            self.delay_detector.update(
                deltas.send_delta_us,
                deltas.arrival_delta_us,
                packet.receive_time_us,
            );
        }
    }

    fn maybe_update_estimate(
        &mut self,
        acked_bitrate: AckedBitrate,
        probe_bitrate: Option<i64>,
        recovered_from_overuse: bool,
        now_us: i64,
    ) -> DelayBasedBweResult {
        let state = self.delay_detector.state();
        let mut result = DelayBasedBweResult {
            delay_detector_state: state,
            ..Default::default()
        };

        if state == BandwidthUsage::Overusing {
            let acked_bitrate = acked_bitrate.during_overuse();

            match acked_bitrate {
                Some(bitrate) => {
                    if self.rate_control.is_time_to_reduce_further(now_us, bitrate) {
                        result.target_bitrate = self.update_estimate(acked_bitrate, now_us);
                    }
                }
                // The throughput is unknown so just halve the bitrate.
                None => {
                    if self.rate_control.is_initial_time_to_reduce_further(now_us) {
                        self.rate_control
                            .set_estimate(self.rate_control.latest_estimate() / 2, now_us);
                        result.target_bitrate = Some(self.rate_control.latest_estimate());
                    }
                }
            }
        } else if let Some(probe_bitrate) = probe_bitrate {
            self.rate_control.set_estimate(probe_bitrate, now_us);
            result.probe = true;
            result.target_bitrate = Some(self.rate_control.latest_estimate());
        } else {
            result.target_bitrate = self.update_estimate(acked_bitrate.average, now_us);
            result.recovered_from_overuse = recovered_from_overuse;
        }

        self.previous_state = state;

        if let Some(bitrate) = result.target_bitrate {
            self.previous_bitrate = bitrate;
        }

        result
    }

    /// `None` if there is no valid estimate.
    fn update_estimate(&mut self, acked_bitrate: Option<i64>, now_us: i64) -> Option<i64> {
        let input = RateControlInput {
            bandwidth_usage: self.delay_detector.state(),
            estimated_throughput: acked_bitrate,
        };
        let bitrate = self.rate_control.update(input, now_us);

        self.rate_control.is_valid_estimate().then_some(bitrate)
    }
}

#[cfg(test)]
mod tests {
    use super::super::link_simulator::LinkSimulator;
    use super::super::robust_throughput_estimator::RobustThroughputEstimator;
    use super::super::types::SentPacket;
    use super::*;

    const START_US: i64 = 100_000_000;

    struct Transport {
        now_us: i64,
        link: LinkSimulator,
        throughput_estimator: RobustThroughputEstimator,
        bwe: DelayBasedBwe,
        next_sequence_number: i64,
        arrival_time_offset_us: i64,
        latest_bitrate: i64,
        updated: bool,
        first_update: bool,
    }

    impl Transport {
        fn new() -> Self {
            Self {
                now_us: START_US,
                link: LinkSimulator::new(1_000_000, START_US),
                throughput_estimator: RobustThroughputEstimator::default(),
                bwe: DelayBasedBwe::default(),
                next_sequence_number: 0,
                arrival_time_offset_us: 0,
                latest_bitrate: 0,
                updated: false,
                first_update: true,
            }
        }

        fn feed(&mut self, packets: &mut [ReceivedPacket]) {
            for packet in &mut *packets {
                packet.receive_time_us += self.arrival_time_offset_us;
            }

            self.throughput_estimator.handle_packets(packets);

            let bitrate = self
                .bwe
                .handle_feedback(
                    packets,
                    self.now_us,
                    AckedBitrate {
                        average: self.throughput_estimator.bitrate(),
                        recent: self.throughput_estimator.recent_bitrate(),
                    },
                    None,
                    None,
                    false,
                )
                .target_bitrate;

            if let Some(bitrate) = bitrate {
                self.latest_bitrate = bitrate;
                self.updated = true;
            }
        }

        fn feed_packet(&mut self, send_time_us: i64, size: usize) {
            let sent_packet = SentPacket {
                sequence_number: self.next_sequence_number,
                send_time_us,
                size,
                ..Default::default()
            };

            self.next_sequence_number += 1;
            self.feed(&mut [ReceivedPacket {
                sent_packet,
                receive_time_us: self.now_us,
            }]);
        }

        /// Returns whether there was an overuse.
        fn process_frame(&mut self, bitrate: i64) -> bool {
            self.link.set_bitrate(bitrate);

            let (mut packets, next_us) = self
                .link
                .generate_frame(self.now_us, &mut self.next_sequence_number);
            let Some(last) = packets.last() else {
                return false;
            };

            self.updated = false;
            self.now_us = last.receive_time_us;
            self.feed(&mut packets);
            self.now_us = next_us;

            self.updated && !std::mem::take(&mut self.first_update) && self.latest_bitrate < bitrate
        }
    }

    #[test]
    fn acked_bitrate_during_overuse() {
        for (average, recent, expected) in [
            (None, None, None),
            (None, Some(1), None),
            (Some(2), None, Some(2)),
            (Some(1), Some(2), Some(2)),
            (Some(100), Some(67), Some(100)),
            (Some(100), Some(66), Some(66)),
        ] {
            assert_eq!(AckedBitrate { average, recent }.during_overuse(), expected);
        }
    }

    fn check_capacity_drop(expected_drop_delta_ms: i64, clock_offset_change_us: i64) {
        let mut transport = Transport::new();
        let mut bitrate = 900_000;
        let mut overused = false;

        transport.link.add_stream(30, 300_000);

        for _ in 0..300 {
            if transport.process_frame(bitrate) {
                assert!((800_001..1_100_000).contains(&transport.latest_bitrate));
                overused = true;
            }

            if transport.updated {
                bitrate = transport.latest_bitrate;
            }

            if overused && bitrate > 1_000_000 {
                break;
            }
        }

        assert!(overused);
        assert!((bitrate - 1_000_000).abs() < 180_000);

        transport.arrival_time_offset_us += clock_offset_change_us;
        transport.link.set_capacity(500_000);

        let start_us = transport.now_us;
        let mut drop_us = None;

        for _ in 0..100 {
            transport.process_frame(bitrate);

            if transport.latest_bitrate <= 500_000 {
                drop_us.get_or_insert(transport.now_us);
            }

            if transport.updated {
                bitrate = transport.latest_bitrate;
            }
        }

        let drop_delta_ms = (drop_us.unwrap() - start_us) / 1000;

        assert!(
            (drop_delta_ms - expected_drop_delta_ms).abs() <= 33,
            "{drop_delta_ms}"
        );
    }

    #[test]
    fn capacity_drops() {
        check_capacity_drop(599, 0);
        check_capacity_drop(867, 30_000_000);
        check_capacity_drop(933, -30_000_000);
    }

    #[test]
    fn initial_ramp_up() {
        let mut transport = Transport::new();
        let mut bitrate = 30_000;
        let mut iterations = 0;

        transport.link.add_stream(30, 300_000);

        while bitrate < 500_000 {
            if transport.process_frame(bitrate) || transport.updated {
                assert!(transport.latest_bitrate >= bitrate || !transport.updated);
                bitrate = transport.latest_bitrate;
            }

            iterations += 1;
        }

        assert_eq!(iterations, 617);
    }

    #[test]
    fn packets_sent_together() {
        let mut transport = Transport::new();
        let mut send_us = 0;

        for _ in 0..=300 {
            transport.feed_packet(send_us, 1000);
            transport.now_us += 20_000;
            send_us += 20_000;
        }

        assert!(transport.updated);
        assert!(transport.latest_bitrate >= 400_000);

        for _ in 0..100 {
            for _ in 0..15 {
                transport.feed_packet(send_us, 100);
                transport.now_us += 20_000 / 15;
                send_us += 1000;
            }

            transport.now_us += 10_000;
            send_us += 5000;
        }

        assert!(transport.latest_bitrate < 400_000);
    }

    #[test]
    fn silences() {
        for silence_us in [35_000_000, 640_000_000] {
            let mut transport = Transport::new();
            let mut send_us = 0;

            for _ in 0..3000 {
                transport.feed_packet(send_us, 1000);
                transport.now_us += 10_000;
                send_us += 10_000;
            }

            let before = transport.bwe.latest_estimate().unwrap();

            transport.now_us += silence_us;
            send_us += silence_us;

            for _ in 0..24 {
                transport.feed_packet(send_us, 1000);
                transport.now_us += 20_000;
                send_us += 10_000;
            }

            assert!(transport.bwe.latest_estimate().unwrap() < before);
        }
    }

    #[test]
    fn initial_overuse() {
        let mut transport = Transport::new();
        let mut bitrate = 300_000;

        transport.link.add_stream(90, 300_000);
        transport.link.set_capacity(200_000);
        transport.bwe.set_start_bitrate(300_000);

        let overused = (0..40).any(|_| {
            let overused = transport.process_frame(bitrate);

            if transport.updated {
                bitrate = transport.latest_bitrate;
            }

            overused
        });

        assert!(overused);
        assert!((160_001..=200_000).contains(&transport.latest_bitrate));
    }

    #[test]
    fn times_below_milliseconds() {
        let mut transport = Transport::new();
        let mut last_bitrate = 0;

        for _ in 0..1000 {
            transport.now_us += 500;
            transport.feed_packet(transport.now_us - 500, 1000);
            transport.now_us += 9500;
            transport.feed_packet(transport.now_us - 250, 1000);
            transport.now_us += 10_000;
            assert!(last_bitrate <= transport.latest_bitrate);
            last_bitrate = transport.latest_bitrate;
        }
    }

    #[test]
    fn bitrate_is_halved_if_the_throughput_is_unknown() {
        let mut bwe = DelayBasedBwe::default();
        let mut now_us = START_US;
        let mut num_reductions = 0;

        bwe.set_start_bitrate(400_000);

        // Each packet is more delayed than the previous one.
        for sequence_number in 0..100 {
            let sent_packet = SentPacket {
                sequence_number,
                send_time_us: START_US + sequence_number * 10_000,
                size: 1000,
                ..Default::default()
            };

            now_us += 15_000;

            let packets = [ReceivedPacket {
                sent_packet,
                receive_time_us: now_us,
            }];
            let previous = bwe.latest_estimate();
            let result =
                bwe.handle_feedback(&packets, now_us, AckedBitrate::default(), None, None, false);

            if result.delay_detector_state == BandwidthUsage::Overusing {
                if let Some(bitrate) = result.target_bitrate {
                    assert_eq!(
                        bitrate,
                        (previous.unwrap() / 2).max(crate::rtc::consts::BWE_MIN_BITRATE)
                    );
                    num_reductions += 1;
                }
            }
        }

        assert!(num_reductions > 1);
        assert_eq!(bwe.last_state(), BandwidthUsage::Overusing);
    }

    #[test]
    fn it_is_not_raised_while_the_increase_is_inhibited() {
        let mut bwe = DelayBasedBwe::default();

        bwe.set_start_bitrate(400_000);
        bwe.inhibit_increase(true);
        assert!(!bwe.raise(1_000_000, START_US));
        bwe.inhibit_increase(false);
        assert!(bwe.raise(1_000_000, START_US));
        assert_eq!(bwe.last_reported_estimate(), 1_000_000);
        assert!(!bwe.raise(900_000, START_US));
    }
}
