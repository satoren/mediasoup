//! Detection of congestion out of how much the delay between groups of received packets grows.

use super::types::BandwidthUsage;

/// Samples further than this from the threshold do not adapt it.
const MAX_ADAPT_OFFSET_MS: f64 = 15.0;
/// How long the threshold must be exceeded.
const OVERUSING_TIME_THRESHOLD_MS: f64 = 10.0;
const MAX_NUM_DELTAS: i64 = 60;
/// How fast the threshold adapts, per millisecond.
const THRESHOLD_UP_COEF: f64 = 0.0087;
const THRESHOLD_DOWN_COEF: f64 = 0.039;
const INITIAL_THRESHOLD: f64 = 12.5;
const MIN_THRESHOLD: f64 = 6.0;
const MAX_THRESHOLD: f64 = 600.0;
const MAX_THRESHOLD_UPDATE_DELTA_MS: f64 = 100.0;

/// It compares the offset of [`OveruseEstimator`] with a threshold that adapts to the usual noise.
///
/// [`OveruseEstimator`]: super::overuse_estimator::OveruseEstimator
#[derive(Debug, Clone)]
pub(crate) struct OveruseDetector {
    threshold: f64,
    last_sample_arrival_time_us: Option<i64>,
    previous_offset_ms: f64,
    /// How long the threshold has been exceeded.
    overusing_time_ms: Option<f64>,
    overuse_counter: u32,
    state: BandwidthUsage,
}

impl Default for OveruseDetector {
    fn default() -> Self {
        Self {
            threshold: INITIAL_THRESHOLD,
            last_sample_arrival_time_us: None,
            previous_offset_ms: 0.0,
            overusing_time_ms: None,
            overuse_counter: 0,
            state: BandwidthUsage::Normal,
        }
    }
}

impl OveruseDetector {
    /// `num_deltas` is the number of samples in which the offset is based.
    pub(crate) fn detect(
        &mut self,
        offset_ms: f64,
        send_delta_ms: f64,
        num_deltas: i64,
        arrival_time_us: i64,
    ) -> BandwidthUsage {
        if num_deltas < 2 {
            return BandwidthUsage::Normal;
        }

        let modified_offset_ms = num_deltas.min(MAX_NUM_DELTAS) as f64 * offset_ms;

        if modified_offset_ms > self.threshold {
            // Assume that it was overused during half of the time since the previous sample.
            let overusing_time_ms = match self.overusing_time_ms {
                None => send_delta_ms / 2.0,
                Some(time_ms) => time_ms + send_delta_ms,
            };

            self.overusing_time_ms = Some(overusing_time_ms);
            self.overuse_counter += 1;

            // It must last, otherwise it is just jitter.
            if overusing_time_ms > OVERUSING_TIME_THRESHOLD_MS
                && self.overuse_counter > 1
                && offset_ms >= self.previous_offset_ms
            {
                self.overusing_time_ms = Some(0.0);
                self.overuse_counter = 0;
                self.state = BandwidthUsage::Overusing;
            }
        } else {
            self.overusing_time_ms = None;
            self.overuse_counter = 0;
            self.state = if modified_offset_ms < -self.threshold {
                BandwidthUsage::Underusing
            } else {
                BandwidthUsage::Normal
            };
        }

        self.previous_offset_ms = offset_ms;
        self.update_threshold(modified_offset_ms, arrival_time_us);

        self.state
    }

    pub(crate) fn state(&self) -> BandwidthUsage {
        self.state
    }

    fn update_threshold(&mut self, modified_offset_ms: f64, arrival_time_us: i64) {
        let last_us = self
            .last_sample_arrival_time_us
            .replace(arrival_time_us)
            .unwrap_or(arrival_time_us);
        let offset_ms = modified_offset_ms.abs();

        // Do not adapt to big spikes, such as those of a sudden capacity drop.
        if offset_ms > self.threshold + MAX_ADAPT_OFFSET_MS {
            return;
        }

        let coef = if offset_ms < self.threshold {
            THRESHOLD_DOWN_COEF
        } else {
            THRESHOLD_UP_COEF
        };
        let elapsed_ms =
            ((arrival_time_us - last_us) as f64 / 1000.0).min(MAX_THRESHOLD_UPDATE_DELTA_MS);

        self.threshold = (self.threshold + coef * (offset_ms - self.threshold) * elapsed_ms)
            .clamp(MIN_THRESHOLD, MAX_THRESHOLD);
    }
}

#[cfg(test)]
mod tests {
    use super::super::inter_arrival::InterArrival;
    use super::super::overuse_estimator::OveruseEstimator;
    use super::*;

    const PACKET_SIZE: usize = 1200;

    /// Same generator as the one of the C++ tests, since the expectations depend on it.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;

            self.0.wrapping_mul(2_685_821_657_736_338_717)
        }

        fn zero_or_one(&mut self) -> i64 {
            (((self.next() & 0xFFFF_FFFF) * 2) >> 32) as i64
        }

        fn gaussian(&mut self, deviation: f64) -> f64 {
            let u1 = self.next() as f64 / u64::MAX as f64;
            let u2 = self.next() as f64 / u64::MAX as f64;

            deviation * (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
        }
    }

    struct Simulation {
        now_ms: i64,
        receive_time_ms: i64,
        rtp_timestamp: u32,
        detector: OveruseDetector,
        estimator: OveruseEstimator,
        inter_arrival: InterArrival,
        random: Random,
    }

    impl Simulation {
        fn new() -> Self {
            Self {
                now_ms: 0,
                receive_time_ms: 0,
                rtp_timestamp: 10 * 90,
                detector: OveruseDetector::default(),
                estimator: OveruseEstimator::default(),
                inter_arrival: InterArrival::new(5 * 90, 1000.0 / 90.0),
                random: Random(123_456_789),
            }
        }

        fn update(&mut self, rtp_timestamp: u32, receive_time_ms: i64) -> BandwidthUsage {
            let receive_time_us = receive_time_ms * 1000;

            if let Some(deltas) = self.inter_arrival.compute_deltas(
                rtp_timestamp,
                receive_time_us,
                receive_time_us,
                PACKET_SIZE,
            ) {
                let send_delta_ms = f64::from(deltas.timestamp_delta) / 90.0;

                self.estimator.update(
                    deltas.arrival_delta_us as f64 / 1000.0,
                    send_delta_ms,
                    deltas.size_delta,
                    self.detector.state(),
                );
                self.detector.detect(
                    self.estimator.offset_ms(),
                    send_delta_ms,
                    self.estimator.num_deltas(),
                    receive_time_us,
                );
            }

            self.detector.state()
        }

        /// Sends a frame, and tells whether there is overuse.
        fn frame(
            &mut self,
            packets_per_frame: usize,
            duration_ms: i64,
            deviation_ms: f64,
            drift_ms: i64,
        ) -> bool {
            for _ in 0..packets_per_frame {
                self.update(self.rtp_timestamp, self.receive_time_ms);
            }

            self.rtp_timestamp = self.rtp_timestamp.wrapping_add(duration_ms as u32 * 90);
            self.now_ms += duration_ms + drift_ms;

            let jitter_ms = (self.random.gaussian(deviation_ms) + 0.5) as i64;

            self.receive_time_ms = self.receive_time_ms.max(self.now_ms + jitter_ms);

            self.detector.state() == BandwidthUsage::Overusing
        }
    }

    #[test]
    fn steady_streams_do_not_overuse() {
        // Frame duration, and how much every other frame moves its arrival and its timestamp.
        for (duration_ms, arrival_ms, timestamp_ms) in [(33, 0, 0), (10, 5, 0), (10, 0, 5)] {
            let mut simulation = Simulation::new();
            let mut now_ms = 0;
            let mut timestamp_total_ms = 10;

            for idx in 0..1000 {
                let sign = if idx % 2 == 0 { 1 } else { -1 };

                assert_eq!(
                    simulation.update(timestamp_total_ms as u32 * 90, now_ms),
                    BandwidthUsage::Normal
                );
                now_ms += duration_ms + sign * arrival_ms;
                timestamp_total_ms += duration_ms + sign * timestamp_ms;
            }
        }
    }

    #[test]
    fn frames_until_overuse() {
        for (packets_per_frame, duration_ms, drift_ms, deviation_ms, frames) in [
            (6, 33, 1, 0.0, 7),
            (1, 100, 1, 0.0, 7),
            (1, 333, 1, 3.0, 20),
            (1, 333, 100, 3.0, 4),
            (1, 333, 1, 10.0, 44),
            (1, 333, 100, 10.0, 4),
            (2, 200, 1, 3.0, 20),
            (2, 200, 1, 10.0, 44),
            (1, 100, 1, 3.0, 20),
            (1, 100, 1, 10.0, 44),
            (1, 33, 1, 3.0, 19),
            (1, 33, 10, 3.0, 5),
            (1, 33, 1, 10.0, 44),
            (1, 33, 10, 10.0, 10),
            (3, 33, 1, 3.0, 19),
            (3, 33, 10, 3.0, 5),
            (3, 33, 1, 10.0, 44),
            (3, 33, 10, 10.0, 10),
            (6, 33, 1, 3.0, 19),
            (6, 33, 10, 3.0, 5),
            (6, 33, 1, 10.0, 44),
            (6, 33, 10, 10.0, 10),
        ] {
            let mut simulation = Simulation::new();

            assert!((0..100_000).all(|_| !simulation.frame(
                packets_per_frame,
                duration_ms,
                deviation_ms,
                0
            )));
            assert_eq!(
                (1..=1000).find(|_| simulation.frame(
                    packets_per_frame,
                    duration_ms,
                    deviation_ms,
                    drift_ms
                )),
                Some(frames),
                "{packets_per_frame} {duration_ms} {drift_ms} {deviation_ms}"
            );
        }
    }

    #[test]
    fn delay_that_builds_up() {
        let mut simulation = Simulation::new();
        let mut now_ms = 0;
        let mut timestamp = 33 * 90;
        let mut offset_ms = 0;

        for idx in 0..1003 {
            for _ in 0..6 {
                simulation.update(timestamp, now_ms);
            }

            timestamp += 33 * 90;
            now_ms += 33;

            if idx >= 1000 {
                now_ms += 6;
            } else if idx % 2 != 0 {
                offset_ms = simulation.random.zero_or_one();
                now_ms -= offset_ms;
            } else {
                now_ms += offset_ms;
            }

            assert_eq!(simulation.detector.state(), BandwidthUsage::Normal);
        }

        assert_eq!(
            simulation.update(timestamp, now_ms),
            BandwidthUsage::Overusing
        );
    }

    #[test]
    fn threshold_adaptation() {
        const OFFSET_MS: f64 = 0.21;

        // Each batch has a number of samples, their offset, a pause before it and whether overuse is
        // detected. The second one has an isolated spike.
        for batches in [
            &[
                (10, OFFSET_MS, 0, true),
                (10, 1.1 * OFFSET_MS, 0, true),
                (10, OFFSET_MS, 0, false),
                (150, 0.7 * OFFSET_MS, 0, false),
                (10, OFFSET_MS, 0, true),
            ][..],
            &[
                (10, 1.0, 0, true),
                (3, 20.0, 100_000, true),
                (10, 1.0, 0, true),
            ],
        ] {
            let mut detector = OveruseDetector::default();
            let mut now_us = 0;
            let mut num_deltas = 60;

            for (idx, (len, offset_ms, pause_us, overuse)) in batches.iter().enumerate() {
                let mut detected = false;

                now_us += pause_us;

                for _ in 0..*len {
                    detected |= detector.detect(*offset_ms, 3000.0, num_deltas, now_us)
                        == BandwidthUsage::Overusing;
                    num_deltas += 1;
                    now_us += 5000;
                }

                assert_eq!(detected, *overuse, "{idx}");
            }
        }
    }
}
