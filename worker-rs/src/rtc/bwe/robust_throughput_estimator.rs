//! Bitrate acknowledged by the receiver.

use super::types::{bitrate_of, ReceivedPacket};
use crate::logger::ms_warn_tag;
use std::collections::VecDeque;

const MS_CLASS: &str = "RTC::BWE::RobustThroughputEstimator";

/// Difference between arrival times that resets the window.
const MAX_REORDERING_TIME_US: i64 = 1_000_000;
/// Shortest duration used to compute a rate.
const MIN_DURATION_US: i64 = 1000;
/// Long enough to have some frames.
const RECENT_DURATION_US: i64 = 150_000;

#[derive(Debug, Clone, Copy)]
pub(crate) struct RobustThroughputEstimatorOptions {
    /// Minimum and maximum number of packets in the window.
    pub(crate) window_packets: usize,
    pub(crate) max_window_packets: usize,
    pub(crate) min_window_duration_us: i64,
    pub(crate) max_window_duration_us: i64,
    /// Number of packets needed to produce an estimate. At least 1 and up to `window_packets`.
    pub(crate) required_packets: usize,
}

impl Default for RobustThroughputEstimatorOptions {
    fn default() -> Self {
        Self {
            window_packets: 20,
            max_window_packets: 500,
            min_window_duration_us: 1_000_000,
            max_window_duration_us: 5_000_000,
            required_packets: 10,
        }
    }
}

/// What is needed of a received packet. The whole window is read for each feedback, so it is kept small.
#[derive(Debug, Clone, Copy)]
struct Received {
    receive_time_us: i64,
    send_time_us: i64,
    size: i64,
    /// Including the ones sent before it that are not part of any feedback.
    size_with_unacked: i64,
}

impl From<&ReceivedPacket> for Received {
    fn from(packet: &ReceivedPacket) -> Self {
        let sent_packet = &packet.sent_packet;

        Self {
            receive_time_us: packet.receive_time_us,
            send_time_us: sent_packet.send_time_us,
            size: sent_packet.size as i64,
            size_with_unacked: (sent_packet.size + sent_packet.prior_unacked_data) as i64,
        }
    }
}

/// The estimate is the lowest of the send and receive rates over a sliding window of packets. The
/// largest gap between arrivals is replaced by the second largest one, so that a pause followed by a
/// burst of delayed packets does not reduce it.
#[derive(Debug, Clone, Default)]
pub(crate) struct RobustThroughputEstimator {
    options: RobustThroughputEstimatorOptions,
    /// Sorted by arrival time.
    window: VecDeque<Received>,
    latest_discarded_send_time_us: Option<i64>,
}

impl RobustThroughputEstimator {
    #[cfg(test)]
    pub(crate) fn new(options: RobustThroughputEstimatorOptions) -> Self {
        Self {
            options,
            ..Default::default()
        }
    }

    /// Packets must be sorted by arrival time.
    pub(crate) fn handle_packets(&mut self, packets: &[ReceivedPacket]) {
        for packet in packets {
            // Usually it goes at the end.
            let index = self
                .window
                .iter()
                .rposition(|other| other.receive_time_us <= packet.receive_time_us)
                .map_or(0, |index| index + 1);

            self.window.insert(index, packet.into());

            let receive_delta_us = self.window.back().map_or(0, |last| {
                last.receive_time_us.saturating_sub(packet.receive_time_us)
            });

            if receive_delta_us > MAX_REORDERING_TIME_US {
                ms_warn_tag!(
                    Bwe,
                    "IncomingPacketFeedbackVector",
                    "severe packet reordering or arrival time offset changed, dropping the window [receiveDelta:{receive_delta_us} us]"
                );
                self.window.clear();
                self.latest_discarded_send_time_us = None;
            }
        }

        while self.is_first_packet_outside_window() {
            if let Some(packet) = self.window.pop_front() {
                // NOTE: `None` is lower than any value.
                self.latest_discarded_send_time_us = self
                    .latest_discarded_send_time_us
                    .max(Some(packet.send_time_us));
            }
        }
    }

    /// `None` if it cannot be measured yet.
    pub(crate) fn bitrate(&self) -> Option<i64> {
        if self.window.len() < self.options.required_packets {
            return None;
        }

        let first = self.window.front()?;
        let last = self.window.back()?;
        let mut largest_gap_us = 0;
        let mut second_largest_gap_us = 0;
        let mut previous_receive_time_us = first.receive_time_us;
        let mut recv_size = 0;
        // Ignore reordered packets, whose send time may be too old.
        let oldest_send_time_us = self.latest_discarded_send_time_us.unwrap_or(i64::MIN);
        let mut send_size = 0;
        let mut num_sent_packets = 0;
        let mut first_send_time_us = i64::MAX;
        let mut last_send: Option<(i64, i64)> = None;

        for packet in &self.window {
            let gap_us = packet.receive_time_us - previous_receive_time_us;

            previous_receive_time_us = packet.receive_time_us;

            if gap_us > largest_gap_us {
                second_largest_gap_us = largest_gap_us;
                largest_gap_us = gap_us;
            } else if gap_us > second_largest_gap_us {
                second_largest_gap_us = gap_us;
            }

            recv_size += packet.size_with_unacked;

            if packet.send_time_us < oldest_send_time_us {
                continue;
            }

            if last_send.is_none_or(|(last_us, _)| packet.send_time_us > last_us) {
                last_send = Some((packet.send_time_us, packet.size_with_unacked));
            }

            first_send_time_us = first_send_time_us.min(packet.send_time_us);
            send_size += packet.size_with_unacked;
            num_sent_packets += 1;
        }

        // The time between N packets is the one needed to send N - 1, so ignore one of them: the
        // first one when receiving, and the last one when sending.
        recv_size -= first.size_with_unacked;

        // NOTE: It may overestimate, but the send rate limits the result.
        let recv_duration_us = (last.receive_time_us - first.receive_time_us - largest_gap_us
            + second_largest_gap_us)
            .max(MIN_DURATION_US);
        let recv_bitrate = bitrate_of(recv_size, recv_duration_us);

        match last_send {
            Some((last_send_time_us, last_send_size))
                if num_sent_packets >= self.options.required_packets =>
            {
                let send_duration_us =
                    (last_send_time_us - first_send_time_us).max(MIN_DURATION_US);

                Some(recv_bitrate.min(bitrate_of(send_size - last_send_size, send_duration_us)))
            }
            _ => Some(recv_bitrate),
        }
    }

    /// The one of the last [`RECENT_DURATION_US`], or `None` if it cannot be measured.
    pub(crate) fn recent_bitrate(&self) -> Option<i64> {
        let last_us = self.window.back()?.receive_time_us;
        let recent = || {
            self.window
                .iter()
                .rev()
                .take_while(|packet| last_us - packet.receive_time_us <= RECENT_DURATION_US)
        };
        let received = |packet: &Received| packet.receive_time_us;
        // Backwards, since the last ones are the ones to ignore when sending.
        let sent = |packet: &Received| -packet.send_time_us;
        // As above, packets that were held by the network and arrive together say nothing about its
        // capacity, so the send rate limits the result.
        let recv_bitrate = rate_after_first(recent(), received)?;
        let send_bitrate = rate_after_first(recent(), sent)?;

        Some(recv_bitrate.min(send_bitrate))
    }

    fn is_first_packet_outside_window(&self) -> bool {
        let (Some(first), Some(last)) = (self.window.front(), self.window.back()) else {
            return false;
        };
        let duration_us = last.receive_time_us - first.receive_time_us;

        self.window.len() > self.options.max_window_packets
            || duration_us > self.options.max_window_duration_us
            || (self.window.len() > self.options.window_packets
                && duration_us > self.options.min_window_duration_us)
    }
}

/// Rate of the packets without the ones with the lowest time. `None` if they are too close to each other.
fn rate_after_first<'a>(
    packets: impl Iterator<Item = &'a Received> + Clone,
    time_us: impl Fn(&Received) -> i64,
) -> Option<i64> {
    let first_us = packets.clone().map(&time_us).min()?;
    let last_us = packets.clone().map(&time_us).max()?;
    let size = packets
        .filter(|packet| time_us(packet) > first_us)
        .map(|packet| packet.size)
        .sum();

    (last_us - first_us > RECENT_DURATION_US / 2).then(|| bitrate_of(size, last_us - first_us))
}

#[cfg(test)]
mod tests {
    use super::super::types::SentPacket;
    use super::*;

    struct Generator {
        send_us: i64,
        receive_us: i64,
        sequence_number: i64,
    }

    impl Generator {
        fn new() -> Self {
            Self {
                send_us: 100_000_000,
                receive_us: 10_000_000,
                sequence_number: 100,
            }
        }

        /// Packets sent and received at the given kbps.
        fn packets(
            &mut self,
            count: usize,
            send_kbps: i64,
            receive_kbps: i64,
        ) -> Vec<ReceivedPacket> {
            (0..count)
                .map(|_| {
                    let sent_packet = SentPacket {
                        sequence_number: self.sequence_number,
                        send_time_us: self.send_us,
                        size: 1000,
                        ..Default::default()
                    };

                    self.sequence_number += 1;
                    self.send_us += 8_000_000 / send_kbps;
                    self.receive_us += 8_000_000 / receive_kbps;

                    ReceivedPacket {
                        sent_packet,
                        receive_time_us: self.receive_us,
                    }
                })
                .collect()
        }
    }

    fn assert_near(bitrate: Option<i64>, kbps: i64) {
        let bitrate = bitrate.unwrap();

        assert!((bitrate - kbps * 1000).abs() <= kbps * 50, "{bitrate}");
    }

    #[test]
    fn rates() {
        let mut generator = Generator::new();
        let mut estimator = RobustThroughputEstimator::default();

        // (packets, times, kbps, minimum and maximum expected kbps)
        for (count, times, kbps, min_kbps, max_kbps) in [
            (1, 1, 800, 800, 800),
            (15, 10, 800, 800, 800),
            (10, 20, 1600, 800, 1600),
            (10, 20, 1600, 1600, 1600),
            (10, 5, 400, 400, 1600),
            (10, 5, 400, 400, 400),
        ] {
            if estimator.window.is_empty() {
                estimator.handle_packets(&generator.packets(9, 800, 800));
                assert_eq!(estimator.bitrate(), None);
            }

            for _ in 0..times {
                estimator.handle_packets(&generator.packets(count, kbps, kbps));

                let bitrate = estimator.bitrate().unwrap();

                assert!(
                    (min_kbps * 1000..=max_kbps * 1000).contains(&bitrate),
                    "{bitrate}"
                );
            }
        }
    }

    #[test]
    fn it_is_the_lowest_of_both_rates() {
        for (send_kbps, receive_kbps) in [(800, 200), (400, 800)] {
            let mut estimator = RobustThroughputEstimator::default();

            estimator.handle_packets(&Generator::new().packets(20, send_kbps, receive_kbps));
            assert_near(estimator.bitrate(), send_kbps.min(receive_kbps));
        }

        // Half of the packets are lost.
        let mut estimator = RobustThroughputEstimator::default();
        let packets: Vec<_> = Generator::new()
            .packets(20, 800, 800)
            .into_iter()
            .step_by(2)
            .collect();

        estimator.handle_packets(&packets);
        assert_near(estimator.bitrate(), 400);
    }

    #[test]
    fn delays() {
        let options = RobustThroughputEstimatorOptions {
            min_window_duration_us: 500_000,
            ..Default::default()
        };
        // Delay spike.
        let mut generator = Generator::new();
        let mut estimator = RobustThroughputEstimator::new(options);

        estimator.handle_packets(&generator.packets(20, 800, 800));
        assert_eq!(estimator.bitrate(), Some(800_000));
        generator.receive_us += 250_000;

        for _ in 0..30 {
            estimator.handle_packets(&generator.packets(1, 800, 4800));
            assert_near(estimator.bitrate(), 800);
        }

        for _ in 0..20 {
            estimator.handle_packets(&generator.packets(5, 800, 800));
            assert_near(estimator.bitrate(), 800);
        }

        // Single packet too late.
        let mut generator = Generator::new();
        let mut estimator = RobustThroughputEstimator::new(options);
        let mut delayed = generator.packets(1, 800, 800);

        for _ in 0..10 {
            estimator.handle_packets(&generator.packets(10, 800, 800));
            assert_eq!(estimator.bitrate(), Some(800_000));
        }

        delayed[0].receive_time_us = generator.receive_us;
        estimator.handle_packets(&delayed);
        assert_near(estimator.bitrate(), 800);

        for _ in 0..10 {
            estimator.handle_packets(&generator.packets(10, 800, 800));
            assert_near(estimator.bitrate(), 800);
        }
    }

    #[test]
    fn reordered_feedback() {
        let mut generator = Generator::new();
        let mut estimator = RobustThroughputEstimator::default();

        estimator.handle_packets(&generator.packets(20, 800, 800));

        let delayed = generator.packets(10, 800, 800);

        estimator.handle_packets(&generator.packets(10, 800, 800));
        assert!(estimator.bitrate().unwrap() < 800_000);
        estimator.handle_packets(&delayed);
        assert_eq!(estimator.bitrate(), Some(800_000));

        for _ in 0..10 {
            estimator.handle_packets(&generator.packets(15, 800, 800));
            assert_eq!(estimator.bitrate(), Some(800_000));
        }
    }

    #[test]
    fn clock_jumps_and_pauses() {
        // Backwards.
        let mut generator = Generator::new();
        let mut estimator = RobustThroughputEstimator::default();

        estimator.handle_packets(&generator.packets(20, 800, 800));
        generator.receive_us -= 2_000_000;
        estimator.handle_packets(&generator.packets(20, 1600, 1600));
        assert_eq!(estimator.bitrate(), Some(1_600_000));

        // Paused for a while.
        generator.send_us += 60_000_000;
        generator.receive_us += 60_000_000;
        estimator.handle_packets(&generator.packets(5, 800, 800));
        assert_eq!(estimator.bitrate(), None);

        for _ in 0..4 {
            estimator.handle_packets(&generator.packets(5, 800, 800));
            assert_eq!(estimator.bitrate(), Some(800_000));
        }
    }

    #[test]
    fn recent_rate() {
        let mut generator = Generator::new();
        let mut estimator = RobustThroughputEstimator::default();

        assert_eq!(estimator.recent_bitrate(), None);
        // 7 intervals of 10 ms are not enough.
        estimator.handle_packets(&generator.packets(8, 800, 800));
        assert_eq!(estimator.recent_bitrate(), None);
        estimator.handle_packets(&generator.packets(92, 800, 800));
        assert_eq!(estimator.recent_bitrate(), Some(800_000));

        // The average needs more time.
        for (kbps, count) in [(1600, 31), (400, 9)] {
            estimator.handle_packets(&generator.packets(count, kbps, kbps));
            assert_near(estimator.recent_bitrate(), kbps);
            assert!((estimator.bitrate().unwrap() - kbps * 1000).abs() > 200_000);
        }
    }

    /// They were held for 300 ms.
    #[test]
    fn recent_rate_of_a_burst() {
        let mut generator = Generator::new();
        let mut estimator = RobustThroughputEstimator::default();

        estimator.handle_packets(&generator.packets(200, 1000, 1000));
        generator.receive_us += 300_000;
        estimator.handle_packets(&generator.packets(60, 1000, 4000));
        assert_near(estimator.recent_bitrate(), 1000);

        // They are not even enough if they arrive faster.
        generator.receive_us += 300_000;
        estimator.handle_packets(&generator.packets(60, 1000, 8000));
        assert_eq!(estimator.recent_bitrate(), None);
    }
}
