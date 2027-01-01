//! Detection of congestion based on the trend of the delay.

use super::types::BandwidthUsage;
use std::collections::VecDeque;

/// Coefficient of the exponential filter of the accumulated delay.
const SMOOTHING_COEF: f64 = 0.9;
/// Gain of the slope before comparing it with the threshold.
const THRESHOLD_GAIN: f64 = 4.0;
/// Number of deltas needed for the trend not to be scaled down.
const MIN_NUM_DELTAS: u64 = 60;
const DELTA_COUNTER_MAX: u64 = 1000;
/// How long the trend must be above the threshold. Jitter usually exceeds it for less time.
///
/// It is 10 ms in libwebrtc, where a false overuse is harmless if the encoder fills the link. An SFU
/// only sends the layers that were chosen, so the bitrate falls below what they need, no matter how
/// much room there is.
const OVERUSING_TIME_THRESHOLD_MS: f64 = 150.0;
/// Same as above if the trend is higher than what jitter usually produces, so that the queue does not
/// grow meanwhile.
const HIGH_TREND_OVERUSING_TIME_THRESHOLD_MS: f64 = 10.0;
/// It is not relative to the threshold because the latter grows along with the trend.
const HIGH_TREND: f64 = 15.0;
/// Rates at which the threshold is adapted, per millisecond.
const THRESHOLD_UP_COEF: f64 = 0.0087;
const THRESHOLD_DOWN_COEF: f64 = 0.039;
const THRESHOLD_INITIAL: f64 = 12.5;
const THRESHOLD_MIN: f64 = 6.0;
const THRESHOLD_MAX: f64 = 600.0;
/// Distance from the threshold beyond which it is not adapted, so that latency spikes are ignored.
const MAX_ADAPT_OFFSET: f64 = 15.0;
const MAX_THRESHOLD_UPDATE_DELTA_MS: f64 = 100.0;

#[derive(Debug, Clone, Copy)]
pub(crate) struct TrendlineEstimatorOptions {
    /// Number of samples of the linear regression. At least 2.
    pub(crate) window_size: usize,
    /// Whether samples are kept sorted by arrival time.
    pub(crate) enable_sort: bool,
    /// Whether the slope is limited by the one of the least delayed packets of both ends of the
    /// window, which must fit in it.
    pub(crate) enable_cap: bool,
    pub(crate) beginning_packets: usize,
    pub(crate) end_packets: usize,
    pub(crate) cap_uncertainty: f64,
}

impl Default for TrendlineEstimatorOptions {
    fn default() -> Self {
        Self {
            window_size: 20,
            enable_sort: false,
            enable_cap: false,
            beginning_packets: 7,
            end_packets: 7,
            cap_uncertainty: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PacketTiming {
    arrival_time_us: f64,
    smoothed_delay_us: f64,
    raw_delay_us: f64,
}

/// Accumulates `arrival_delta - send_delta` of each pair of groups and fits a line over the last
/// samples. Its slope is about `(send_rate - capacity) / capacity`, so it is positive if queues are
/// filling up. The threshold adapts itself to the noise.
#[derive(Debug, Clone)]
pub(crate) struct TrendlineEstimator {
    options: TrendlineEstimatorOptions,
    num_of_deltas: u64,
    first_arrival_time_us: Option<i64>,
    accumulated_delay_us: f64,
    smoothed_delay_us: f64,
    delay_hist: VecDeque<PacketTiming>,
    threshold: f64,
    previous_trend: f64,
    time_over_using_us: Option<f64>,
    overuse_counter: u64,
    last_sample_arrival_time_us: Option<i64>,
    state: BandwidthUsage,
}

impl Default for TrendlineEstimator {
    fn default() -> Self {
        Self::new(TrendlineEstimatorOptions::default())
    }
}

impl TrendlineEstimator {
    pub(crate) fn new(options: TrendlineEstimatorOptions) -> Self {
        Self {
            options,
            num_of_deltas: 0,
            first_arrival_time_us: None,
            accumulated_delay_us: 0.0,
            smoothed_delay_us: 0.0,
            delay_hist: VecDeque::with_capacity(options.window_size + 1),
            threshold: THRESHOLD_INITIAL,
            previous_trend: 0.0,
            time_over_using_us: None,
            overuse_counter: 0,
            last_sample_arrival_time_us: None,
            state: BandwidthUsage::Normal,
        }
    }

    pub(crate) fn state(&self) -> BandwidthUsage {
        self.state
    }

    /// Deltas between two consecutive groups of packets, and arrival time of the last one.
    pub(crate) fn update(
        &mut self,
        send_delta_us: i64,
        arrival_delta_us: i64,
        arrival_time_us: i64,
    ) {
        let first_arrival_time_us = *self.first_arrival_time_us.get_or_insert(arrival_time_us);

        self.num_of_deltas = (self.num_of_deltas + 1).min(DELTA_COUNTER_MAX);
        self.accumulated_delay_us += (arrival_delta_us - send_delta_us) as f64;
        self.smoothed_delay_us = SMOOTHING_COEF * self.smoothed_delay_us
            + (1.0 - SMOOTHING_COEF) * self.accumulated_delay_us;
        self.delay_hist.push_back(PacketTiming {
            arrival_time_us: (arrival_time_us - first_arrival_time_us) as f64,
            smoothed_delay_us: self.smoothed_delay_us,
            raw_delay_us: self.accumulated_delay_us,
        });

        if self.options.enable_sort {
            for idx in (1..self.delay_hist.len()).rev() {
                if self.delay_hist[idx].arrival_time_us >= self.delay_hist[idx - 1].arrival_time_us
                {
                    break;
                }

                self.delay_hist.swap(idx, idx - 1);
            }
        }

        if self.delay_hist.len() > self.options.window_size {
            self.delay_hist.pop_front();
        }

        let mut trend = self.previous_trend;

        if self.delay_hist.len() == self.options.window_size {
            trend = self.linear_fit_slope().unwrap_or(trend);

            if self.options.enable_cap && trend >= 0.0 {
                if let Some(cap) = self.slope_cap() {
                    trend = trend.min(cap);
                }
            }
        }

        self.detect(trend, send_delta_us as f64, arrival_time_us);
    }

    /// `None` if all samples arrived at the same time.
    fn linear_fit_slope(&self) -> Option<f64> {
        let len = self.delay_hist.len() as f64;
        let (sum_x, sum_y) = self.delay_hist.iter().fold((0.0, 0.0), |(x, y), sample| {
            (x + sample.arrival_time_us, y + sample.smoothed_delay_us)
        });
        let (avg_x, avg_y) = (sum_x / len, sum_y / len);
        let mut numerator = 0.0;
        let mut denominator = 0.0;

        for sample in &self.delay_hist {
            let x = sample.arrival_time_us - avg_x;

            numerator += x * (sample.smoothed_delay_us - avg_y);
            denominator += x * x;
        }

        (denominator != 0.0).then(|| numerator / denominator)
    }

    /// Slope between the least delayed samples of both ends of the window. `None` if they are too
    /// close.
    fn slope_cap(&self) -> Option<f64> {
        let least_delayed = |samples: std::collections::vec_deque::Iter<'_, PacketTiming>| {
            samples.copied().reduce(|least, sample| {
                if sample.raw_delay_us < least.raw_delay_us {
                    sample
                } else {
                    least
                }
            })
        };
        let late_start = self
            .delay_hist
            .len()
            .saturating_sub(self.options.end_packets);
        let early_end = self.options.beginning_packets.min(late_start);
        let early = least_delayed(self.delay_hist.range(..early_end))?;
        let late = least_delayed(self.delay_hist.range(late_start..))?;
        let elapsed_us = late.arrival_time_us - early.arrival_time_us;

        (elapsed_us >= 1000.0).then(|| {
            (late.raw_delay_us - early.raw_delay_us) / elapsed_us + self.options.cap_uncertainty
        })
    }

    fn detect(&mut self, trend: f64, send_delta_us: f64, arrival_time_us: i64) {
        if self.num_of_deltas < 2 {
            self.state = BandwidthUsage::Normal;

            return;
        }

        // Scaled down while there are few deltas.
        let modified_trend = self.num_of_deltas.min(MIN_NUM_DELTAS) as f64 * trend * THRESHOLD_GAIN;

        if modified_trend > self.threshold {
            // At the beginning assume that half of the time was overusing.
            let time_over_using_us = self
                .time_over_using_us
                .map_or(send_delta_us / 2.0, |time_us| time_us + send_delta_us);

            self.time_over_using_us = Some(time_over_using_us);
            self.overuse_counter += 1;

            let time_threshold_ms = if modified_trend > HIGH_TREND {
                HIGH_TREND_OVERUSING_TIME_THRESHOLD_MS
            } else {
                OVERUSING_TIME_THRESHOLD_MS
            };

            // It must persist to filter out jitter.
            if time_over_using_us / 1000.0 > time_threshold_ms
                && self.overuse_counter > 1
                && trend >= self.previous_trend
            {
                self.time_over_using_us = Some(0.0);
                self.overuse_counter = 0;
                self.state = BandwidthUsage::Overusing;
            }
        } else {
            self.time_over_using_us = None;
            self.overuse_counter = 0;
            self.state = if modified_trend < -self.threshold {
                BandwidthUsage::Underusing
            } else {
                BandwidthUsage::Normal
            };
        }

        self.previous_trend = trend;
        self.update_threshold(modified_trend, arrival_time_us);
    }

    fn update_threshold(&mut self, modified_trend: f64, arrival_time_us: i64) {
        let last_arrival_time_us = self
            .last_sample_arrival_time_us
            .replace(arrival_time_us)
            .unwrap_or(arrival_time_us);
        let trend = modified_trend.abs();

        if trend > self.threshold + MAX_ADAPT_OFFSET {
            return;
        }

        let coef = if trend < self.threshold {
            THRESHOLD_DOWN_COEF
        } else {
            THRESHOLD_UP_COEF
        };
        let elapsed_ms = ((arrival_time_us - last_arrival_time_us) as f64 / 1000.0)
            .min(MAX_THRESHOLD_UPDATE_DELTA_MS);

        self.threshold = (self.threshold + coef * (trend - self.threshold) * elapsed_ms)
            .clamp(THRESHOLD_MIN, THRESHOLD_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BandwidthUsage::{Normal, Overusing, Underusing};

    const SEND_DELTA_US: i64 = 20_000;
    const START_US: i64 = 987_654_321_000;

    struct Simulation {
        estimator: TrendlineEstimator,
        now_us: i64,
        count: usize,
    }

    impl Simulation {
        fn new(options: TrendlineEstimatorOptions) -> Self {
            Self {
                estimator: TrendlineEstimator::new(options),
                now_us: START_US,
                count: 1,
            }
        }

        fn update(&mut self, arrival_delta_us: i64) {
            self.now_us += arrival_delta_us;
            self.estimator
                .update(SEND_DELTA_US, arrival_delta_us, self.now_us);
        }

        /// Returns the new state.
        fn run_until_state_change(&mut self, pace: f64, max_count: usize) -> BandwidthUsage {
            let initial_state = self.estimator.state();

            while self.count < max_count {
                self.update((SEND_DELTA_US as f64 * pace) as i64);

                if self.estimator.state() != initial_state {
                    break;
                }

                self.count += 1;
            }

            self.estimator.state()
        }
    }

    #[test]
    fn states() {
        for (pace, state) in [(1.0, Normal), (1.1, Overusing), (0.85, Underusing)] {
            let mut simulation = Simulation::new(TrendlineEstimatorOptions::default());

            assert_eq!(simulation.run_until_state_change(pace, 40), state);
            // And it does not change.
            assert_eq!(simulation.run_until_state_change(pace, 40), state);
            assert_eq!(simulation.count, 40);
        }
    }

    #[test]
    fn delay_spike() {
        let mut simulation = Simulation::new(TrendlineEstimatorOptions::default());

        simulation.run_until_state_change(1.0, 25);
        simulation.update(SEND_DELTA_US + 50_000);
        simulation.update(SEND_DELTA_US - 50_000);
        assert_eq!(simulation.estimator.state(), Normal);
    }

    /// The higher the trend the sooner it is detected.
    #[test]
    fn time_until_overuse() {
        let time_over_threshold_ms = |pace| {
            let mut simulation = Simulation::new(TrendlineEstimatorOptions::default());
            let mut count = 0;

            simulation.run_until_state_change(1.0, 100);

            while simulation.estimator.state() == Normal {
                simulation.update((SEND_DELTA_US as f64 * pace) as i64);
                count += i64::from(simulation.estimator.time_over_using_us.is_some());
            }

            count * SEND_DELTA_US / 1000
        };

        assert!((140..=200).contains(&time_over_threshold_ms(1.04)));
        assert!(time_over_threshold_ms(1.5) <= 80);
    }

    #[test]
    fn recovery() {
        let mut simulation = Simulation::new(TrendlineEstimatorOptions::default());

        assert_eq!(simulation.run_until_state_change(1.1, 100), Overusing);
        assert_eq!(simulation.run_until_state_change(1.0, 100), Normal);
    }

    #[test]
    fn cap_and_sort() {
        let options = TrendlineEstimatorOptions {
            enable_cap: true,
            enable_sort: true,
            ..Default::default()
        };

        assert_eq!(
            Simulation::new(options).run_until_state_change(1.1, 100),
            Overusing
        );

        let mut estimator = TrendlineEstimator::new(options);

        for idx in (0..30).chain([15]) {
            estimator.update(SEND_DELTA_US, SEND_DELTA_US, START_US + idx * SEND_DELTA_US);
            assert_eq!(estimator.state(), Normal);
        }
    }
}
