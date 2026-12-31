//! Target bitrate based on what the delay based detectors say.

use super::link_capacity_estimator::LinkCapacityEstimator;
use super::types::{bytes_in, BandwidthUsage, NetworkStateEstimate, RateControlInput};
use crate::rtc::consts::BWE_MIN_BITRATE;

const DEFAULT_RTT_US: i64 = 200_000;
/// How long the throughput must be measured to be taken as the initial bitrate.
const INITIALIZATION_TIME_US: i64 = 5_000_000;
/// Limits of how often the bitrate may be reduced, based on the RTT.
const MIN_BITRATE_REDUCTION_INTERVAL_US: i64 = 10_000;
const MAX_BITRATE_REDUCTION_INTERVAL_US: i64 = 200_000;
/// Bitrate before anything is measured.
const MAX_CONFIGURED_BITRATE: i64 = 30_000_000;
/// Added to the measured throughput when increasing.
const INCREASE_LIMIT_HEADROOM: i64 = 10_000;
/// Subtracted when decreasing to get rid of any self-induced delay.
const DECREASE_MARGIN: i64 = 5000;
const MIN_MULTIPLICATIVE_INCREASE: i64 = 1000;
/// 8% per second.
const MULTIPLICATIVE_INCREASE_ALPHA: f64 = 1.08;
/// How long without reducing the bitrate until the estimated capacity of the link is forgotten.
const LINK_CAPACITY_TIMEOUT_US: i64 = 30_000_000;
/// Values assumed when computing the additive increase.
const FRAME_INTERVAL_US: i64 = 1_000_000 / 30;
const PACKET_SIZE_BYTES: f64 = 1200.0;
const DETECTOR_DELAY_US: i64 = 100_000;
const MIN_INCREASE_RATE_BPS_PER_SECOND: i64 = 4000;
/// Assumed size of a feedback packet.
const RTCP_SIZE_BYTES: i64 = 80;
const FEEDBACK_BANDWIDTH_FRACTION: f64 = 0.05;
const MIN_FEEDBACK_INTERVAL_US: i64 = 200_000;
const MAX_FEEDBACK_INTERVAL_US: i64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
pub(crate) struct AimdRateControlOptions {
    /// Fraction of the throughput to which the bitrate is reduced on overuse.
    pub(crate) backoff_factor: f64,
    /// Do not increase the bitrate in the application limited region.
    pub(crate) no_bitrate_increase_in_alr: bool,
    /// Whether the link capacity estimate limits the bitrate, and whether such a limit cannot be
    /// lower than the current bitrate.
    pub(crate) estimate_bounded_increase: bool,
    pub(crate) use_current_estimate_as_min_upper_bound: bool,
    /// Whether it runs in the endpoint that sends the media.
    pub(crate) send_side: bool,
}

impl Default for AimdRateControlOptions {
    fn default() -> Self {
        Self {
            backoff_factor: 0.85,
            no_bitrate_increase_in_alr: false,
            estimate_bounded_increase: true,
            use_current_estimate_as_min_upper_bound: true,
            send_side: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Hold,
    Increase,
}

/// Additive increase and multiplicative decrease.
///
/// While there is no overuse the bitrate increases: multiplicatively if the capacity of the link is
/// unknown, or additively otherwise. On overuse it falls below the throughput and it is held until
/// the queues are drained.
#[derive(Debug, Clone)]
pub(crate) struct AimdRateControl {
    options: AimdRateControlOptions,
    min_configured_bitrate: i64,
    current_bitrate: i64,
    latest_estimated_throughput: i64,
    link_capacity: LinkCapacityEstimator,
    network_estimate: Option<NetworkStateEstimate>,
    state: State,
    last_bitrate_change_us: Option<i64>,
    /// Last time that there was congestion.
    last_decrease_us: Option<i64>,
    first_throughput_estimate_us: Option<i64>,
    bitrate_is_initialized: bool,
    in_alr: bool,
    /// Whether the bitrate must not increase no matter what is measured.
    is_increase_inhibited: bool,
    rtt_us: i64,
}

impl Default for AimdRateControl {
    fn default() -> Self {
        Self::new(AimdRateControlOptions::default())
    }
}

impl AimdRateControl {
    pub(crate) fn new(options: AimdRateControlOptions) -> Self {
        Self {
            options,
            min_configured_bitrate: BWE_MIN_BITRATE,
            current_bitrate: MAX_CONFIGURED_BITRATE,
            latest_estimated_throughput: MAX_CONFIGURED_BITRATE,
            link_capacity: LinkCapacityEstimator::default(),
            network_estimate: None,
            state: State::Hold,
            last_bitrate_change_us: None,
            last_decrease_us: None,
            first_throughput_estimate_us: None,
            bitrate_is_initialized: false,
            in_alr: false,
            is_increase_inhibited: false,
            rtt_us: DEFAULT_RTT_US,
        }
    }

    pub(crate) fn is_valid_estimate(&self) -> bool {
        self.bitrate_is_initialized
    }

    pub(crate) fn latest_estimate(&self) -> i64 {
        self.current_bitrate
    }

    /// Returns the new target bitrate.
    pub(crate) fn update(&mut self, input: RateControlInput, now_us: i64) -> i64 {
        if !self.bitrate_is_initialized {
            if let Some(throughput) = input.estimated_throughput {
                let first_us = *self.first_throughput_estimate_us.get_or_insert(now_us);

                if now_us - first_us > INITIALIZATION_TIME_US {
                    self.current_bitrate = throughput;
                    self.bitrate_is_initialized = true;
                }
            }
        }

        self.change_bitrate(input, now_us);

        self.current_bitrate
    }

    /// Sets a bitrate that comes from elsewhere, such as a probe.
    pub(crate) fn set_estimate(&mut self, bitrate: i64, now_us: i64) {
        self.bitrate_is_initialized = true;
        self.current_bitrate = self.clamp_bitrate(bitrate);
        self.last_bitrate_change_us = Some(now_us);
    }

    /// Same as above because of congestion that comes from elsewhere.
    pub(crate) fn reduce(&mut self, bitrate: i64, now_us: i64) {
        self.set_estimate(bitrate, now_us);
        self.last_decrease_us = Some(now_us);
    }

    pub(crate) fn set_start_bitrate(&mut self, bitrate: i64) {
        self.current_bitrate = bitrate;
        self.latest_estimated_throughput = bitrate;
        self.bitrate_is_initialized = true;
    }

    pub(crate) fn set_min_bitrate(&mut self, min_bitrate: i64) {
        self.min_configured_bitrate = min_bitrate;
        self.current_bitrate = self.current_bitrate.max(min_bitrate);
    }

    pub(crate) fn set_rtt_us(&mut self, rtt_us: i64) {
        self.rtt_us = rtt_us;
    }

    pub(crate) fn set_in_application_limited_region(&mut self, in_alr: bool) {
        self.in_alr = in_alr;
    }

    pub(crate) fn inhibit_increase(&mut self, inhibit: bool) {
        self.is_increase_inhibited = inhibit;
    }

    pub(crate) fn set_network_state_estimate(&mut self, estimate: Option<NetworkStateEstimate>) {
        self.network_estimate = estimate;
    }

    /// Whether the bitrate can be reduced again: it was not changed for more than an RTT, or the
    /// throughput is far below the current bitrate.
    pub(crate) fn is_time_to_reduce_further(&self, now_us: i64, throughput: i64) -> bool {
        let Some(last_change_us) = self.last_bitrate_change_us else {
            return true;
        };
        let interval_us = self.rtt_us.clamp(
            MIN_BITRATE_REDUCTION_INTERVAL_US,
            MAX_BITRATE_REDUCTION_INTERVAL_US,
        );

        now_us - last_change_us >= interval_us
            || (self.is_valid_estimate()
                && throughput < (0.5 * self.current_bitrate as f64).round() as i64)
    }

    /// Same as above, to be used if the throughput was not measured yet.
    pub(crate) fn is_initial_time_to_reduce_further(&self, now_us: i64) -> bool {
        self.is_valid_estimate()
            && self.is_time_to_reduce_further(now_us, self.current_bitrate / 2 - 1)
    }

    /// Increase rate once near the capacity of the link, in bps per second.
    pub(crate) fn near_max_increase_rate(&self) -> i64 {
        let frame_size_bytes = bytes_in(self.current_bitrate, FRAME_INTERVAL_US).max(1) as f64;
        let packets_per_frame = (frame_size_bytes / PACKET_SIZE_BYTES).ceil();
        let avg_packet_size_bytes = (frame_size_bytes / packets_per_frame).round() as i64;
        let response_time_us = ((self.rtt_us + DETECTOR_DELAY_US) * 2).max(1);

        (avg_packet_size_bytes * 8_000_000 / response_time_us).max(MIN_INCREASE_RATE_BPS_PER_SECOND)
    }

    /// How often feedback can be sent without using more than 5% of the bitrate.
    pub(crate) fn feedback_interval_us(&self) -> i64 {
        let rtcp_bitrate =
            ((FEEDBACK_BANDWIDTH_FRACTION * self.current_bitrate as f64).round() as i64).max(1);

        (RTCP_SIZE_BYTES * 8_000_000 / rtcp_bitrate)
            .clamp(MIN_FEEDBACK_INTERVAL_US, MAX_FEEDBACK_INTERVAL_US)
    }

    fn change_bitrate(&mut self, input: RateControlInput, now_us: i64) {
        if let Some(throughput) = input.estimated_throughput {
            self.latest_estimated_throughput = throughput;
        }

        let throughput = self.latest_estimated_throughput;

        // An overuse always reduces the bitrate, even before the first estimate.
        if !self.bitrate_is_initialized && input.bandwidth_usage != BandwidthUsage::Overusing {
            return;
        }

        let new_bitrate = match input.bandwidth_usage {
            BandwidthUsage::Overusing => self.decrease(throughput, now_us),
            BandwidthUsage::Underusing => {
                self.state = State::Hold;

                None
            }
            BandwidthUsage::Normal => {
                if self.state == State::Hold {
                    self.last_bitrate_change_us = Some(now_us);
                    self.state = State::Increase;
                }

                self.increase(throughput, now_us)
            }
        };

        self.current_bitrate = self.clamp_bitrate(new_bitrate.unwrap_or(self.current_bitrate));
    }

    fn increase(&mut self, throughput: i64, now_us: i64) -> Option<i64> {
        // The estimated capacity is not the one of this link anymore.
        if throughput > self.link_capacity.upper_bound() {
            self.link_capacity.reset();
        }

        // Same if there was no congestion for a while. Otherwise the bitrate may take minutes to reach
        // the new capacity. It is disabled by default in libwebrtc (WebRTC-Bwe-AimdFastRecovery).
        if self.options.send_side
            && self
                .last_decrease_us
                .is_some_and(|last_us| now_us - last_us >= LINK_CAPACITY_TIMEOUT_US)
        {
            self.link_capacity.reset();
        }

        // In the application limited region nothing tells whether the increase is correct.
        let limit =
            if self.options.send_side && self.in_alr && self.options.no_bitrate_increase_in_alr {
                self.current_bitrate
            } else {
                ((1.5 * throughput as f64).round() as i64).saturating_add(INCREASE_LIMIT_HEADROOM)
            };
        let last_change_us = self.last_bitrate_change_us.replace(now_us);

        (self.current_bitrate < limit && !self.is_increase_inhibited).then(|| {
            let elapsed_seconds =
                last_change_us.map(|last_us| (now_us - last_us) as f64 / 1_000_000.0);
            let increase = if self.link_capacity.estimate().is_some() {
                (self.near_max_increase_rate() as f64 * elapsed_seconds.unwrap_or(0.0)) as i64
            } else {
                let alpha =
                    MULTIPLICATIVE_INCREASE_ALPHA.powf(elapsed_seconds.unwrap_or(1.0).min(1.0));

                ((self.current_bitrate as f64 * (alpha - 1.0)).round() as i64)
                    .max(MIN_MULTIPLICATIVE_INCREASE)
            };

            self.current_bitrate.saturating_add(increase).min(limit)
        })
    }

    fn decrease(&mut self, throughput: i64, now_us: i64) -> Option<i64> {
        let backoff = |bitrate: i64| (self.options.backoff_factor * bitrate as f64).round() as i64;
        let mut bitrate = backoff(throughput);

        if bitrate > DECREASE_MARGIN {
            bitrate -= DECREASE_MARGIN;
        }

        if bitrate > self.current_bitrate {
            if let Some(link_capacity) = self.link_capacity.estimate() {
                bitrate = backoff(link_capacity);
            }
        }

        // The estimated capacity is not the one of this link anymore.
        if throughput < self.link_capacity.lower_bound() {
            self.link_capacity.reset();
        }

        self.bitrate_is_initialized = true;
        self.link_capacity.on_overuse_detected(throughput);
        // Wait until the queues are drained.
        self.state = State::Hold;
        self.last_bitrate_change_us = Some(now_us);
        self.last_decrease_us = Some(now_us);

        // Do not increase while overusing.
        (bitrate < self.current_bitrate).then_some(bitrate)
    }

    fn clamp_bitrate(&self, mut bitrate: i64) -> i64 {
        if let Some(estimate) = self.network_estimate {
            if let (true, Some(upper)) = (
                self.options.estimate_bounded_increase,
                estimate.link_capacity_upper,
            ) {
                bitrate = bitrate.min(if self.options.use_current_estimate_as_min_upper_bound {
                    upper.max(self.current_bitrate)
                } else {
                    upper
                });
            }

            if let Some(lower) = estimate.link_capacity_lower {
                if bitrate < self.current_bitrate {
                    let lower = (self.options.backoff_factor * lower as f64).round() as i64;

                    bitrate = bitrate.max(lower).min(self.current_bitrate);
                }
            }
        }

        bitrate.max(self.min_configured_bitrate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BandwidthUsage::{Normal, Overusing};

    const START_US: i64 = 123_456_000;

    fn send_side() -> AimdRateControlOptions {
        AimdRateControlOptions {
            send_side: true,
            ..Default::default()
        }
    }

    fn update(
        control: &mut AimdRateControl,
        bandwidth_usage: BandwidthUsage,
        estimated_throughput: Option<i64>,
        now_us: i64,
    ) {
        control.update(
            RateControlInput {
                bandwidth_usage,
                estimated_throughput,
            },
            now_us,
        );
    }

    /// Updates every 100 ms during the given number of times. Returns the last time.
    fn run(
        control: &mut AimdRateControl,
        count: i64,
        throughput: Option<i64>,
        start_us: i64,
    ) -> i64 {
        for i in 0..count {
            update(control, Normal, throughput, start_us + i * 100_000);
        }

        start_us + count * 100_000
    }

    #[test]
    fn near_max_increase_rate() {
        for (bitrate, rtt_us, rate) in [
            (30_000, DEFAULT_RTT_US, 4000),
            (90_000, DEFAULT_RTT_US, 5000),
            (60_000, 100_000, 5000),
        ] {
            let mut control = AimdRateControl::default();

            control.set_estimate(bitrate, START_US);
            control.set_rtt_us(rtt_us);
            assert_eq!(control.near_max_increase_rate(), rate);
        }

        let mut control = AimdRateControl::default();

        control.set_estimate(300_000, START_US);
        update(&mut control, Overusing, Some(300_000), START_US);
        assert!((13_000..=15_000).contains(&control.near_max_increase_rate()));
    }

    #[test]
    fn throughput_limits_the_increase() {
        let mut control = AimdRateControl::default();

        control.set_estimate(10_000, START_US);

        let now_us = run(&mut control, 200, Some(10_000), START_US);

        assert_eq!(control.latest_estimate(), 25_000);
        // But it does not reduce the bitrate.
        update(&mut control, Normal, Some(5000), now_us);
        assert_eq!(control.latest_estimate(), 25_000);
    }

    #[test]
    fn overuse_reduces_the_bitrate() {
        let mut control = AimdRateControl::default();
        let throughput = ((216_000.0 + 5000.0) / 0.85_f64).round() as i64;

        control.set_estimate(264_000, START_US);
        update(
            &mut control,
            Overusing,
            Some(throughput),
            START_US + 100_000,
        );
        assert_eq!(control.latest_estimate(), 216_000);
        assert_eq!(control.near_max_increase_rate(), 12_000);
    }

    #[test]
    fn the_link_capacity_is_forgotten_without_congestion() {
        const THROUGHPUT: i64 = 1_000_000;

        // Increase during the second that follows the given time without an overuse.
        let increase = |options, elapsed_us, reduced_us: Option<i64>| {
            let mut control = AimdRateControl::new(options);

            control.set_estimate(THROUGHPUT, START_US);
            update(&mut control, Overusing, Some(THROUGHPUT), START_US);

            if let Some(reduced_us) = reduced_us {
                control.reduce(control.latest_estimate(), START_US + reduced_us);
            }

            // It is not updated meanwhile so that the bitrate is always the same.
            let now_us = START_US + elapsed_us;

            update(&mut control, Normal, Some(THROUGHPUT), now_us);

            let bitrate = control.latest_estimate();

            run(&mut control, 11, Some(THROUGHPUT), now_us);

            control.latest_estimate() - bitrate
        };
        let additive = 5000..30_000;
        let multiplicative = 60_000..80_000;

        assert!(additive.contains(&increase(send_side(), 29_000_000 - 100_000, None)));
        assert!(multiplicative.contains(&increase(send_side(), 30_000_000, None)));
        // Other kinds of congestion count.
        assert!(additive.contains(&increase(send_side(), 30_000_000, Some(10_000_000))));
        assert!(additive.contains(&increase(
            AimdRateControlOptions::default(),
            30_000_000,
            None
        )));
    }

    #[test]
    fn initial_bitrate() {
        let mut control = AimdRateControl::default();

        update(&mut control, Normal, Some(123_000), START_US);
        assert!(!control.is_valid_estimate());
        update(&mut control, Normal, Some(123_000), START_US + 5_001_000);
        assert!(control.is_valid_estimate());
        run(&mut control, 100, None, START_US + 5_001_000);
        assert!(control.latest_estimate() <= 3 * 123_000 / 2 + 10_000);
    }

    #[test]
    fn application_limited_region() {
        for in_alr in [true, false] {
            let mut control = AimdRateControl::new(AimdRateControlOptions {
                no_bitrate_increase_in_alr: true,
                ..send_side()
            });

            control.set_estimate(123_000, START_US);
            control.set_in_application_limited_region(in_alr);
            update(&mut control, Normal, Some(123_000), START_US);
            run(&mut control, 100, None, START_US);
            assert_eq!(control.latest_estimate() == 123_000, in_alr);

            control.set_estimate(246_000, START_US);
            assert_eq!(control.latest_estimate(), 246_000);
        }
    }

    #[test]
    fn network_state_estimate() {
        let min_upper = |use_current_estimate_as_min_upper_bound| AimdRateControlOptions {
            use_current_estimate_as_min_upper_bound,
            ..send_side()
        };

        // (options, initial bitrate, lower and upper capacity, new bitrate, expected bitrate)
        for (options, initial, lower, upper, bitrate, expected) in [
            (
                send_side(),
                Some(300_000),
                None,
                Some(400_000),
                500_000,
                400_000,
            ),
            (
                min_upper(true),
                Some(500_000),
                None,
                Some(300_000),
                700_000,
                500_000,
            ),
            (
                min_upper(false),
                Some(500_000),
                None,
                Some(300_000),
                700_000,
                300_000,
            ),
            (send_side(), None, Some(400_000), None, 100_000, 340_000),
            (
                send_side(),
                Some(200_000),
                Some(400_000),
                None,
                100_000,
                200_000,
            ),
        ] {
            let mut control = AimdRateControl::new(options);

            if let Some(initial) = initial {
                control.set_estimate(initial, START_US);
                assert_eq!(control.latest_estimate(), initial);
            }

            control.set_network_state_estimate(Some(NetworkStateEstimate {
                link_capacity_lower: lower,
                link_capacity_upper: upper,
            }));
            control.set_estimate(bitrate, START_US);
            assert_eq!(control.latest_estimate(), expected);
        }

        let mut control = AimdRateControl::new(AimdRateControlOptions {
            estimate_bounded_increase: false,
            ..send_side()
        });

        control.set_estimate(123_000, START_US);
        control.set_network_state_estimate(Some(NetworkStateEstimate {
            link_capacity_lower: None,
            link_capacity_upper: Some(150_000),
        }));
        run(&mut control, 100, None, START_US);
        assert!(control.latest_estimate() > 150_000);
    }
}
