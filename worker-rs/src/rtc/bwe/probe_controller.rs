//! When to probe and at what bitrate.

use super::types::{apply_bitrate_factor, ProbeClusterConfig, BITRATE_INFINITE};
use crate::logger::ms_debug_tag;

const MS_CLASS: &str = "RTC::BWE::ProbeController";

const MAX_WAITING_TIME_FOR_PROBING_RESULT_US: i64 = 1_000_000;
/// Highest bitrate to probe if the application sets no maximum.
const DEFAULT_MAX_PROBING_BITRATE: i64 = 10_000_000;
/// Fraction of the previous estimate below which there is a large drop.
const BITRATE_DROP_THRESHOLD: f64 = 0.66;
/// How long a large drop is worth being checked.
const BITRATE_DROP_TIMEOUT_US: i64 = 5_000_000;
/// Fraction of the bitrate before the drop that is probed.
const PROBE_FRACTION_AFTER_DROP: f64 = 0.85;
const ALR_ENDED_TIMEOUT_US: i64 = 3_000_000;
/// Minimum time between probes due to large drops.
const MIN_TIME_BETWEEN_ALR_PROBES_US: i64 = 5_000_000;
const PROBE_UNCERTAINTY: f64 = 0.05;
/// Time between probes while the estimate does not allow any video.
const STALLED_VIDEO_PROBING_INTERVAL_US: i64 = 1_000_000;

/// What does not let the estimate grow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BandwidthLimitedCause {
    LossLimitedBweIncreasing,
    LossLimitedBwe,
    DelayBasedLimited,
    DelayBasedLimitedDelayIncreased,
    RttBasedBackOffHighRtt,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ProbeControllerOptions {
    /// Factors applied to the start bitrate in the initial bursts.
    pub(crate) first_exponential_probe_scale: f64,
    pub(crate) second_exponential_probe_scale: Option<f64>,
    /// Factor applied to the measured bitrate in the bursts that follow a good one.
    pub(crate) further_exponential_probe_scale: f64,
    /// Fraction of the probed bitrate that must be measured to send another burst.
    pub(crate) further_probe_threshold: f64,
    /// Do not send more bursts once the estimate is higher than what the application wants.
    pub(crate) abort_further_probe_if_max_lower_than_current: bool,
    /// Period and properties of the repeated initial bursts.
    pub(crate) repeated_initial_probing_time_period_us: i64,
    pub(crate) initial_probe_duration_us: i64,
    pub(crate) initial_min_probe_delta_us: i64,
    /// Bursts while the sender does not fill the link.
    pub(crate) enable_periodic_alr_probing: bool,
    pub(crate) alr_probing_interval_us: i64,
    pub(crate) alr_probe_scale: f64,
    /// Bursts while the capacity of the link is known. The interval enables all of this.
    pub(crate) network_state_estimate_probing_interval_us: Option<i64>,
    pub(crate) probe_if_estimate_lower_than_network_state_estimate_ratio: f64,
    pub(crate) estimate_lower_than_network_state_estimate_probing_interval_us: Option<i64>,
    pub(crate) network_state_probe_scale: f64,
    pub(crate) network_state_probe_duration_us: i64,
    pub(crate) network_state_min_probe_delta_us: i64,
    /// Bursts when the application wants to send more.
    pub(crate) probe_on_max_allocated_bitrate_change: bool,
    pub(crate) probe_on_max_allocated_bitrate_change_without_alr: bool,
    pub(crate) first_allocation_probe_scale: Option<f64>,
    pub(crate) second_allocation_probe_scale: Option<f64>,
    pub(crate) allocation_probe_limit_by_current_scale: f64,
    /// Properties of the bursts.
    pub(crate) min_probe_packets_sent: i64,
    pub(crate) min_probe_duration_us: i64,
    pub(crate) min_probe_delta_us: i64,
    /// Factor applied to the estimate to limit the bursts while it is limited by losses.
    pub(crate) loss_limited_probe_scale: f64,
    /// Skip bursts if the estimate is higher than this fraction of the maximum. 0 to disable it.
    pub(crate) skip_if_estimate_larger_than_fraction_of_max: f64,
    pub(crate) skip_probe_max_allocated_scale: f64,
    /// Whether large drops are checked even if the sender fills the link.
    pub(crate) rapid_recovery_experiment: bool,
}

impl Default for ProbeControllerOptions {
    fn default() -> Self {
        Self {
            first_exponential_probe_scale: 3.0,
            second_exponential_probe_scale: Some(6.0),
            further_exponential_probe_scale: 2.0,
            further_probe_threshold: 0.7,
            abort_further_probe_if_max_lower_than_current: false,
            repeated_initial_probing_time_period_us: 5_000_000,
            initial_probe_duration_us: 100_000,
            initial_min_probe_delta_us: 20_000,
            enable_periodic_alr_probing: false,
            alr_probing_interval_us: 5_000_000,
            alr_probe_scale: 2.0,
            network_state_estimate_probing_interval_us: None,
            probe_if_estimate_lower_than_network_state_estimate_ratio: 0.0,
            estimate_lower_than_network_state_estimate_probing_interval_us: Some(3_000_000),
            network_state_probe_scale: 1.0,
            network_state_probe_duration_us: 15_000,
            network_state_min_probe_delta_us: 20_000,
            probe_on_max_allocated_bitrate_change: true,
            probe_on_max_allocated_bitrate_change_without_alr: true,
            first_allocation_probe_scale: Some(1.0),
            second_allocation_probe_scale: Some(2.0),
            allocation_probe_limit_by_current_scale: 2.0,
            min_probe_packets_sent: 5,
            min_probe_duration_us: 15_000,
            min_probe_delta_us: 2000,
            loss_limited_probe_scale: 1.5,
            skip_if_estimate_larger_than_fraction_of_max: 0.0,
            skip_probe_max_allocated_scale: 1.0,
            rapid_recovery_experiment: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Init,
    /// The result of a burst decides whether another one follows.
    WaitingForProbingResult,
    ProbingComplete,
}

/// Probing is the only way to discover capacity that is not used. Every method returns the bursts to
/// be sent.
#[derive(Debug, Clone)]
pub(crate) struct ProbeController {
    options: ProbeControllerOptions,
    state: State,
    network_available: bool,
    repeated_initial_probing_enabled: bool,
    bandwidth_limited_cause: BandwidthLimitedCause,
    last_allowed_repeated_initial_probe_us: Option<i64>,
    /// [`BITRATE_INFINITE`] if no burst follows.
    min_bitrate_to_probe_further: i64,
    last_probing_initiated_us: Option<i64>,
    estimated_bitrate: i64,
    link_capacity_upper_bound: Option<i64>,
    start_bitrate: i64,
    max_bitrate: i64,
    last_bwe_drop_probing_us: Option<i64>,
    alr_start_us: Option<i64>,
    alr_ended_us: Option<i64>,
    is_video_stalled: bool,
    last_large_drop_us: Option<i64>,
    bitrate_before_last_large_drop: i64,
    /// What the application wants to send.
    max_total_allocated_bitrate: i64,
    next_probe_cluster_id: i64,
}

impl ProbeController {
    pub(crate) fn new(options: ProbeControllerOptions) -> Self {
        Self {
            options,
            state: State::Init,
            network_available: false,
            repeated_initial_probing_enabled: false,
            bandwidth_limited_cause: BandwidthLimitedCause::DelayBasedLimited,
            last_allowed_repeated_initial_probe_us: None,
            min_bitrate_to_probe_further: BITRATE_INFINITE,
            last_probing_initiated_us: None,
            estimated_bitrate: 0,
            link_capacity_upper_bound: None,
            start_bitrate: 0,
            max_bitrate: DEFAULT_MAX_PROBING_BITRATE,
            last_bwe_drop_probing_us: None,
            alr_start_us: None,
            alr_ended_us: None,
            is_video_stalled: false,
            last_large_drop_us: None,
            bitrate_before_last_large_drop: 0,
            max_total_allocated_bitrate: 0,
            next_probe_cluster_id: 1,
        }
    }

    /// `start_bitrate` may be 0 to keep the current one, and `max_bitrate` may be
    /// [`BITRATE_INFINITE`].
    #[must_use]
    pub(crate) fn set_bitrates(
        &mut self,
        min_bitrate: i64,
        start_bitrate: i64,
        max_bitrate: i64,
        now_us: i64,
    ) -> Vec<ProbeClusterConfig> {
        if start_bitrate > 0 {
            self.start_bitrate = start_bitrate;
            self.estimated_bitrate = start_bitrate;
        } else if self.start_bitrate == 0 {
            self.start_bitrate = min_bitrate;
        }

        let old_max_bitrate = self.max_bitrate;

        self.max_bitrate = if max_bitrate == BITRATE_INFINITE {
            DEFAULT_MAX_PROBING_BITRATE
        } else {
            max_bitrate
        };

        match self.state {
            State::Init if self.network_available => self.initiate_exponential_probing(now_us),
            // There is new room to be discovered.
            State::ProbingComplete
                if self.estimated_bitrate != 0
                    && old_max_bitrate < self.max_bitrate
                    && self.estimated_bitrate < self.max_bitrate =>
            {
                self.initiate_probing(&[self.max_bitrate], /*probe_further*/ false, now_us)
            }
            _ => Vec::new(),
        }
    }

    /// Total bitrate that the application wants to send.
    #[must_use]
    pub(crate) fn on_max_total_allocated_bitrate(
        &mut self,
        max_total_allocated_bitrate: i64,
        now_us: i64,
    ) -> Vec<ProbeClusterConfig> {
        let may_probe = self.options.probe_on_max_allocated_bitrate_change
            && self.state == State::ProbingComplete
            && max_total_allocated_bitrate > self.max_total_allocated_bitrate
            && self.estimated_bitrate < self.max_bitrate
            && self.estimated_bitrate < max_total_allocated_bitrate
            && (self.alr_start_us.is_some()
                || self
                    .options
                    .probe_on_max_allocated_bitrate_change_without_alr);

        self.max_total_allocated_bitrate = max_total_allocated_bitrate;

        if !may_probe {
            // There is something to send, so do not repeat the initial bursts.
            if max_total_allocated_bitrate != 0 {
                self.last_allowed_repeated_initial_probe_us = Some(now_us);
            }

            return Vec::new();
        }

        let Some(first_scale) = self.options.first_allocation_probe_scale else {
            return Vec::new();
        };
        let current_bwe_limit = apply_bitrate_factor(
            self.estimated_bitrate,
            self.options.allocation_probe_limit_by_current_scale,
        );
        let first_bitrate = apply_bitrate_factor(max_total_allocated_bitrate, first_scale);
        let mut limited_by_current_bwe = current_bwe_limit < first_bitrate;
        let first_bitrate = first_bitrate.min(current_bwe_limit);
        let mut bitrates = vec![first_bitrate];

        if let (false, Some(second_scale)) = (
            limited_by_current_bwe,
            self.options.second_allocation_probe_scale,
        ) {
            let second_bitrate = apply_bitrate_factor(max_total_allocated_bitrate, second_scale);

            limited_by_current_bwe = current_bwe_limit < second_bitrate;

            let second_bitrate = second_bitrate.min(current_bwe_limit);

            if second_bitrate > first_bitrate {
                bitrates.push(second_bitrate);
            }
        }

        self.initiate_probing(
            &bitrates,
            /*probe_further*/ limited_by_current_bwe,
            now_us,
        )
    }

    #[must_use]
    pub(crate) fn on_network_availability(
        &mut self,
        network_available: bool,
        now_us: i64,
    ) -> Vec<ProbeClusterConfig> {
        self.network_available = network_available;

        if !network_available && self.state == State::WaitingForProbingResult {
            self.update_state(State::ProbingComplete);
        }

        if network_available && self.state == State::Init && self.start_bitrate != 0 {
            return self.initiate_exponential_probing(now_us);
        }

        Vec::new()
    }

    #[must_use]
    pub(crate) fn set_estimated_bitrate(
        &mut self,
        bitrate: i64,
        bandwidth_limited_cause: BandwidthLimitedCause,
        now_us: i64,
    ) -> Vec<ProbeClusterConfig> {
        self.bandwidth_limited_cause = bandwidth_limited_cause;

        if bitrate < apply_bitrate_factor(self.estimated_bitrate, BITRATE_DROP_THRESHOLD) {
            self.last_large_drop_us = Some(now_us);
            self.bitrate_before_last_large_drop = self.estimated_bitrate;
        }

        self.estimated_bitrate = bitrate;

        if self.state != State::WaitingForProbingResult {
            return Vec::new();
        }

        if self.options.abort_further_probe_if_max_lower_than_current
            && (bitrate > self.max_bitrate
                || (self.max_total_allocated_bitrate != 0
                    && bitrate > apply_bitrate_factor(self.max_total_allocated_bitrate, 2.0)))
        {
            self.min_bitrate_to_probe_further = BITRATE_INFINITE;
        }

        let network_state_limit = self
            .network_state_bound()
            .map_or(BITRATE_INFINITE, |bound| {
                apply_bitrate_factor(bound, self.options.further_probe_threshold)
            });

        if bitrate > self.min_bitrate_to_probe_further && bitrate <= network_state_limit {
            let bitrate =
                apply_bitrate_factor(bitrate, self.options.further_exponential_probe_scale);

            return self.initiate_probing(&[bitrate], /*probe_further*/ true, now_us);
        }

        Vec::new()
    }

    /// Repeats the initial bursts for a while until there is something to send.
    #[cfg(test)]
    pub(crate) fn enable_repeated_initial_probing(&mut self, enable: bool) {
        self.repeated_initial_probing_enabled = enable;
    }

    /// It must be up to date even if the estimate does not change, since it may prevent the bursts.
    pub(crate) fn set_bandwidth_limited_cause(&mut self, cause: BandwidthLimitedCause) {
        self.bandwidth_limited_cause = cause;
    }

    pub(crate) fn set_alr_start_us(&mut self, alr_start_us: Option<i64>) {
        self.alr_start_us = alr_start_us;
    }

    /// Whether no video was sent for a while.
    pub(crate) fn set_video_stalled(&mut self, is_video_stalled: bool) {
        self.is_video_stalled = is_video_stalled;
    }

    pub(crate) fn set_alr_ended_us(&mut self, alr_ended_us: i64) {
        self.alr_ended_us = Some(alr_ended_us);
    }

    /// To be used once the estimate is back to normal after a large drop, to check whether it was
    /// real.
    #[must_use]
    pub(crate) fn request_probe(&mut self, now_us: i64) -> Vec<ProbeClusterConfig> {
        let within = |since_us: Option<i64>, limit_us: i64| {
            since_us.is_some_and(|since_us| now_us - since_us < limit_us)
        };

        if (self.alr_start_us.is_none()
            && !within(self.alr_ended_us, ALR_ENDED_TIMEOUT_US)
            && !self.options.rapid_recovery_experiment)
            || self.state != State::ProbingComplete
        {
            return Vec::new();
        }

        let suggested_probe = apply_bitrate_factor(
            self.bitrate_before_last_large_drop,
            PROBE_FRACTION_AFTER_DROP,
        );
        let min_expected_result = apply_bitrate_factor(suggested_probe, 1.0 - PROBE_UNCERTAINTY);

        if min_expected_result > self.estimated_bitrate
            && within(self.last_large_drop_us, BITRATE_DROP_TIMEOUT_US)
            && !within(
                self.last_bwe_drop_probing_us,
                MIN_TIME_BETWEEN_ALR_PROBES_US + 1,
            )
        {
            self.last_bwe_drop_probing_us = Some(now_us);

            return self.initiate_probing(&[suggested_probe], /*probe_further*/ false, now_us);
        }

        Vec::new()
    }

    /// To be used once an outage is over, with a bitrate related to the one before it. What limited the
    /// estimate does not matter anymore.
    #[must_use]
    pub(crate) fn probe_after_outage(
        &mut self,
        bitrate: i64,
        now_us: i64,
    ) -> Vec<ProbeClusterConfig> {
        self.bandwidth_limited_cause = BandwidthLimitedCause::DelayBasedLimited;

        self.initiate_probing(&[bitrate], /*probe_further*/ true, now_us)
    }

    /// Capacity of the link measured by other means. `None` if unknown.
    #[cfg(test)]
    pub(crate) fn set_link_capacity_upper_bound(&mut self, upper_bound: Option<i64>) {
        self.link_capacity_upper_bound = upper_bound;
    }

    /// Resets everything but the settings.
    #[cfg(test)]
    pub(crate) fn reset(&mut self, now_us: i64) {
        self.bandwidth_limited_cause = BandwidthLimitedCause::DelayBasedLimited;
        self.state = State::Init;
        self.min_bitrate_to_probe_further = BITRATE_INFINITE;
        self.last_probing_initiated_us = None;
        self.estimated_bitrate = 0;
        self.link_capacity_upper_bound = None;
        self.start_bitrate = 0;
        self.max_bitrate = DEFAULT_MAX_PROBING_BITRATE;
        self.alr_ended_us = None;
        self.last_bwe_drop_probing_us = Some(now_us);
        self.last_large_drop_us = Some(now_us);
        self.bitrate_before_last_large_drop = 0;
    }

    /// To be called periodically.
    #[must_use]
    pub(crate) fn process(&mut self, now_us: i64) -> Vec<ProbeClusterConfig> {
        if self.state == State::WaitingForProbingResult
            && self
                .last_probing_initiated_us
                .is_none_or(|last_us| now_us - last_us > MAX_WAITING_TIME_FOR_PROBING_RESULT_US)
        {
            self.update_state(State::ProbingComplete);
        }

        if self.estimated_bitrate == 0 || self.state != State::ProbingComplete {
            return Vec::new();
        }

        let scale = if self.is_time_for_next_repeated_initial_probe(now_us)
            || self.is_time_for_stalled_video_probe(self.is_video_stalled, now_us)
        {
            self.options.first_exponential_probe_scale
        } else if self.is_time_for_alr_probe(self.alr_start_us, now_us)
            || self.is_time_for_network_state_probe(now_us)
        {
            self.options.alr_probe_scale
        } else {
            return Vec::new();
        };
        let bitrate = apply_bitrate_factor(self.estimated_bitrate, scale);

        self.initiate_probing(&[bitrate], /*probe_further*/ true, now_us)
    }

    fn update_state(&mut self, state: State) {
        self.state = state;

        if state == State::ProbingComplete {
            self.min_bitrate_to_probe_further = BITRATE_INFINITE;
        }
    }

    /// Capacity of the link, if it must be used for probing.
    fn network_state_bound(&self) -> Option<i64> {
        self.options
            .network_state_estimate_probing_interval_us
            .and(self.link_capacity_upper_bound)
    }

    fn initiate_exponential_probing(&mut self, now_us: i64) -> Vec<ProbeClusterConfig> {
        let mut bitrates = vec![apply_bitrate_factor(
            self.start_bitrate,
            self.options.first_exponential_probe_scale,
        )];

        if let Some(scale) = self
            .options
            .second_exponential_probe_scale
            .filter(|scale| *scale > 0.0)
        {
            bitrates.push(apply_bitrate_factor(self.start_bitrate, scale));
        }

        if self.repeated_initial_probing_enabled && self.max_total_allocated_bitrate == 0 {
            self.last_allowed_repeated_initial_probe_us =
                Some(now_us + self.options.repeated_initial_probing_time_period_us);
        }

        self.initiate_probing(&bitrates, /*probe_further*/ true, now_us)
    }

    /// Creates bursts with the given bitrates, unless something that does not depend on the capacity
    /// of the link limits the estimate.
    fn initiate_probing(
        &mut self,
        bitrates: &[i64],
        mut probe_further: bool,
        now_us: i64,
    ) -> Vec<ProbeClusterConfig> {
        let skip_fraction = self.options.skip_if_estimate_larger_than_fraction_of_max;

        if skip_fraction > 0.0 {
            let max_probe_bitrate = if self.max_total_allocated_bitrate == 0 {
                self.max_bitrate
            } else {
                apply_bitrate_factor(
                    self.max_total_allocated_bitrate,
                    self.options.skip_probe_max_allocated_scale,
                )
                .min(self.max_bitrate)
            };
            let estimate = self
                .link_capacity_upper_bound
                .unwrap_or(BITRATE_INFINITE)
                .min(self.estimated_bitrate);

            if estimate > apply_bitrate_factor(max_probe_bitrate, skip_fraction) {
                self.update_state(State::ProbingComplete);

                return Vec::new();
            }
        }

        let mut max_probe_bitrate = self.max_bitrate;

        // Bursts are usually received slightly below the target bitrate.
        if self.max_total_allocated_bitrate > 0 {
            max_probe_bitrate =
                max_probe_bitrate.min(apply_bitrate_factor(self.max_total_allocated_bitrate, 2.0));
        }

        match self.bandwidth_limited_cause {
            BandwidthLimitedCause::RttBasedBackOffHighRtt
            | BandwidthLimitedCause::DelayBasedLimitedDelayIncreased
            | BandwidthLimitedCause::LossLimitedBwe => {
                ms_debug_tag!(
                    Bwe,
                    "InitiateProbing",
                    "not probing while the estimate is limited"
                );

                return Vec::new();
            }
            BandwidthLimitedCause::LossLimitedBweIncreasing => {
                max_probe_bitrate = max_probe_bitrate.min(apply_bitrate_factor(
                    self.estimated_bitrate,
                    self.options.loss_limited_probe_scale,
                ));
            }
            BandwidthLimitedCause::DelayBasedLimited => {}
        }

        if let Some(bound) = self.network_state_bound() {
            if bound == 0 {
                return Vec::new();
            }

            max_probe_bitrate = max_probe_bitrate.min(
                apply_bitrate_factor(bound, self.options.network_state_probe_scale)
                    .max(self.estimated_bitrate),
            );
        }

        let mut clusters = Vec::with_capacity(bitrates.len());

        for bitrate in bitrates {
            // There is no estimate yet.
            if *bitrate == 0 {
                continue;
            }

            if *bitrate >= max_probe_bitrate {
                probe_further = false;
            }

            clusters.push(self.create_probe_cluster((*bitrate).min(max_probe_bitrate), now_us));
        }

        self.last_probing_initiated_us = Some(now_us);

        match clusters.last() {
            Some(last) if probe_further => {
                self.min_bitrate_to_probe_further =
                    apply_bitrate_factor(last.target_bitrate, self.options.further_probe_threshold);
                self.update_state(State::WaitingForProbingResult);
            }
            _ => self.update_state(State::ProbingComplete),
        }

        clusters
    }

    pub(crate) fn is_time_for_alr_probe(&self, alr_start_us: Option<i64>, now_us: i64) -> bool {
        self.options.enable_periodic_alr_probing
            && alr_start_us.is_some_and(|alr_start_us| {
                let since_us =
                    alr_start_us.max(self.last_probing_initiated_us.unwrap_or(alr_start_us));

                now_us >= since_us + self.options.alr_probing_interval_us
            })
    }

    /// Nothing but a probe may bring the video back.
    ///
    /// NOTE: It does not depend on ALR since the audio may be enough to fill such a low estimate.
    pub(crate) fn is_time_for_stalled_video_probe(
        &self,
        is_video_stalled: bool,
        now_us: i64,
    ) -> bool {
        self.options.enable_periodic_alr_probing
            && is_video_stalled
            && self.estimated_bitrate < self.max_total_allocated_bitrate
            && self
                .last_probing_initiated_us
                .is_none_or(|last_us| now_us >= last_us + STALLED_VIDEO_PROBING_INTERVAL_US)
    }

    fn is_time_for_network_state_probe(&self, now_us: i64) -> bool {
        let Some(bound) = self.link_capacity_upper_bound else {
            return false;
        };
        let elapsed = |interval_us: i64| {
            self.last_probing_initiated_us
                .is_none_or(|last_us| now_us >= last_us + interval_us)
        };
        let is_low = self.bandwidth_limited_cause == BandwidthLimitedCause::DelayBasedLimited
            && self.estimated_bitrate
                < apply_bitrate_factor(
                    bound,
                    self.options
                        .probe_if_estimate_lower_than_network_state_estimate_ratio,
                );

        if let (true, Some(interval_us)) = (
            is_low,
            self.options
                .estimate_lower_than_network_state_estimate_probing_interval_us,
        ) {
            return elapsed(interval_us);
        }

        self.estimated_bitrate < bound
            && self
                .options
                .network_state_estimate_probing_interval_us
                .is_some_and(elapsed)
    }

    fn is_time_for_next_repeated_initial_probe(&self, now_us: i64) -> bool {
        self.state != State::WaitingForProbingResult
            && self.is_repeating_initial_probes(now_us)
            && self
                .last_probing_initiated_us
                .is_none_or(|last_us| now_us >= last_us + MAX_WAITING_TIME_FOR_PROBING_RESULT_US)
    }

    fn is_repeating_initial_probes(&self, now_us: i64) -> bool {
        self.last_allowed_repeated_initial_probe_us
            .is_some_and(|last_us| now_us < last_us)
    }

    fn create_probe_cluster(&mut self, bitrate: i64, now_us: i64) -> ProbeClusterConfig {
        let options = &self.options;
        let (target_duration_us, min_probe_delta_us) = if self
            .network_state_bound()
            .is_some_and(|bound| bound >= bitrate)
        {
            (
                options.network_state_probe_duration_us,
                options.network_state_min_probe_delta_us,
            )
        // NOTE: Without media the burst is all there is to measure. If it was short, the jitter would make
        // the result, and so the next burst, lower and lower.
        } else if self.is_repeating_initial_probes(now_us) || self.is_video_stalled {
            (
                options.initial_probe_duration_us,
                options.initial_min_probe_delta_us,
            )
        } else {
            (options.min_probe_duration_us, options.min_probe_delta_us)
        };
        let id = self.next_probe_cluster_id;

        self.next_probe_cluster_id += 1;

        ProbeClusterConfig {
            id,
            at_us: now_us,
            target_bitrate: bitrate,
            target_duration_us,
            min_probe_delta_us,
            target_probe_count: self.options.min_probe_packets_sent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BandwidthLimitedCause::*;

    const MIN: i64 = 100;
    const START: i64 = 300;
    const MAX: i64 = 10_000;

    struct Simulation {
        controller: ProbeController,
        now_us: i64,
        last: Vec<ProbeClusterConfig>,
    }

    fn bitrates(probes: &[ProbeClusterConfig]) -> Vec<i64> {
        probes.iter().map(|probe| probe.target_bitrate).collect()
    }

    /// The methods return the bitrates of the bursts.
    impl Simulation {
        fn new(options: ProbeControllerOptions) -> Self {
            Self {
                controller: ProbeController::new(options),
                now_us: 100_000_000,
                last: Vec::new(),
            }
        }

        /// The initial bursts were already asked for.
        fn started(options: ProbeControllerOptions) -> Self {
            let mut simulation = Self::new(options);

            assert!(simulation.network(true).is_empty());
            simulation.set_max(MAX);

            simulation
        }

        fn done(&mut self, probes: Vec<ProbeClusterConfig>) -> Vec<i64> {
            self.last = probes;

            bitrates(&self.last)
        }

        fn network(&mut self, available: bool) -> Vec<i64> {
            let probes = self
                .controller
                .on_network_availability(available, self.now_us);

            self.done(probes)
        }

        fn set_max(&mut self, max: i64) -> Vec<i64> {
            let probes = self.controller.set_bitrates(MIN, START, max, self.now_us);

            self.done(probes)
        }

        fn estimate(&mut self, bitrate: i64) -> Vec<i64> {
            self.estimate_with(bitrate, DelayBasedLimited)
        }

        fn estimate_with(&mut self, bitrate: i64, cause: BandwidthLimitedCause) -> Vec<i64> {
            let probes = self
                .controller
                .set_estimated_bitrate(bitrate, cause, self.now_us);

            self.done(probes)
        }

        fn allocate(&mut self, bitrate: i64) -> Vec<i64> {
            let probes = self
                .controller
                .on_max_total_allocated_bitrate(bitrate, self.now_us);

            self.done(probes)
        }

        /// Processes after the given time.
        fn wait(&mut self, ms: i64) -> Vec<i64> {
            self.now_us += ms * 1000;

            let probes = self.controller.process(self.now_us);

            self.done(probes)
        }

        fn request(&mut self) -> Vec<i64> {
            let probes = self.controller.request_probe(self.now_us);

            self.done(probes)
        }

        fn start_alr(&mut self) {
            self.controller.set_alr_start_us(Some(self.now_us));
        }

        fn set_capacity(&mut self, bitrate: i64) {
            self.controller.set_link_capacity_upper_bound(Some(bitrate));
        }
    }

    fn options() -> ProbeControllerOptions {
        ProbeControllerOptions::default()
    }

    fn periodic() -> ProbeControllerOptions {
        ProbeControllerOptions {
            enable_periodic_alr_probing: true,
            ..options()
        }
    }

    fn with_capacity(interval_ms: i64) -> ProbeControllerOptions {
        ProbeControllerOptions {
            network_state_estimate_probing_interval_us: Some(interval_ms * 1000),
            ..options()
        }
    }

    #[test]
    fn initial_bursts() {
        let mut simulation = Simulation::new(options());

        assert_eq!(simulation.network(true), []);
        assert_eq!(simulation.set_max(MAX), [900, 1800]);
        assert_eq!(simulation.last[0].target_duration_us, 15_000);
        assert_eq!(simulation.last[0].target_probe_count, 5);

        // The network comes later.
        let mut simulation = Simulation::new(ProbeControllerOptions {
            first_exponential_probe_scale: 2.0,
            second_exponential_probe_scale: Some(3.0),
            min_probe_packets_sent: 2,
            min_probe_duration_us: 123_000,
            ..options()
        });

        assert_eq!(simulation.network(false), []);
        assert_eq!(simulation.set_max(MAX), []);
        assert_eq!(simulation.network(true), [600, 900]);
        assert_eq!(simulation.last[0].target_duration_us, 123_000);
        assert_eq!(simulation.last[0].target_probe_count, 2);

        let mut simulation = Simulation::new(ProbeControllerOptions {
            second_exponential_probe_scale: Some(0.0),
            ..options()
        });

        simulation.set_max(MAX);
        assert_eq!(simulation.network(true), [900]);
    }

    #[test]
    fn max_bitrate_is_raised() {
        for estimate in [START, MAX] {
            let mut simulation = Simulation::started(options());

            simulation.estimate(START);
            simulation.wait(5000);
            simulation.estimate(estimate);
            assert_eq!(simulation.set_max(MAX + 100), [MAX + 100]);
        }
    }

    #[test]
    fn application_wants_more() {
        let without_alr =
            |probe_on_max_allocated_bitrate_change_without_alr| ProbeControllerOptions {
                probe_on_max_allocated_bitrate_change_without_alr,
                ..options()
            };
        let disabled = ProbeControllerOptions {
            probe_on_max_allocated_bitrate_change: false,
            ..options()
        };

        for (options, in_alr, estimate, allocated, expected) in [
            (without_alr(false), true, MAX - 1, MAX + 1, &[MAX, MAX][..]),
            (without_alr(false), false, START, MAX, &[]),
            (without_alr(true), false, START, MAX, &[2 * START]),
            (disabled, true, MAX - 1, MAX + 1, &[]),
        ] {
            let mut simulation = Simulation::started(options);

            simulation.estimate(estimate);
            assert_eq!(simulation.wait(5000), []);

            if in_alr {
                simulation.start_alr();
            }

            assert_eq!(simulation.allocate(allocated), expected);
        }

        // Less and then more.
        let mut simulation = Simulation::started(options());

        assert_eq!(simulation.allocate(MAX), []);
        simulation.estimate(START);
        assert_eq!(simulation.wait(5000), []);
        assert_eq!(simulation.allocate(MAX / 2), []);
        assert_eq!(simulation.allocate(MAX * 3 / 4), [2 * START]);
        assert_eq!(simulation.estimate(450), [900]);
    }

    #[test]
    fn further_bursts() {
        let mut simulation = Simulation::started(options());

        assert_eq!(simulation.estimate(1000), []);
        assert_eq!(simulation.estimate(1800), [3600]);

        // The result never comes.
        let mut simulation = Simulation::started(options());

        assert_eq!(simulation.wait(5000), []);
        assert_eq!(simulation.estimate(1800), []);

        // The maximum is already reached.
        for abort in [true, false] {
            let options = ProbeControllerOptions {
                abort_further_probe_if_max_lower_than_current: abort,
                ..options()
            };
            let mut simulation = Simulation::started(options);

            assert_eq!(simulation.allocate(START), []);
            assert_eq!(
                simulation.estimate(1800),
                if abort { &[][..] } else { &[600] }
            );

            let mut simulation = Simulation::started(options);

            assert_eq!(simulation.set_max(START), []);
            assert_eq!(simulation.estimate(1800).is_empty(), abort);
        }

        let mut simulation = Simulation::started(options());
        let set = |simulation: &mut Simulation, start| {
            let probes =
                simulation
                    .controller
                    .set_bitrates(MIN, start, 100_000_000, simulation.now_us);

            simulation.done(probes)
        };

        simulation.controller.reset(simulation.now_us);
        set(&mut simulation, 10_000_000);
        assert_eq!(simulation.estimate(60_000_000), [100_000_000]);
        assert_eq!(simulation.estimate(100_000_000), []);
    }

    #[test]
    fn repeated_initial_bursts() {
        let mut simulation = Simulation::new(options());

        simulation.controller.enable_repeated_initial_probing(true);
        simulation.network(true);
        simulation.set_max(MAX);

        for i in 1..=50 {
            let probes = simulation.wait(100);

            // Every 1.1 seconds.
            assert_eq!(!probes.is_empty(), i % 11 == 0, "{i}");

            for probe in &simulation.last {
                assert_eq!(probe.min_probe_delta_us, 20_000);
                assert_eq!(probe.target_duration_us, 100_000);
            }
        }

        assert_eq!(simulation.wait(1000), []);

        // Until there is something to send.
        let mut simulation = Simulation::new(options());

        simulation.controller.enable_repeated_initial_probing(true);
        simulation.network(true);
        simulation.set_max(MAX);
        assert_eq!(simulation.wait(1100).len(), 1);
        simulation.allocate(MIN);
        assert_eq!(simulation.wait(1100), []);
    }

    #[test]
    fn large_drops() {
        // (is still in ALR, time since the drop in ms, bitrates)
        for (in_alr, elapsed_ms, expected) in [
            (true, 0, &[425][..]),
            (false, 2999, &[425]),
            (false, 3001, &[]),
            (true, 5001, &[]),
        ] {
            let mut simulation = Simulation::started(options());

            simulation.estimate(500);

            if in_alr {
                simulation.start_alr();
            }

            simulation.wait(5001);
            simulation.estimate(250);

            if !in_alr {
                simulation.controller.set_alr_ended_us(simulation.now_us);
            }

            simulation.now_us += elapsed_ms * 1000;
            assert_eq!(simulation.request(), expected);
        }
    }

    #[test]
    fn periodic_bursts() {
        let mut simulation = Simulation::started(periodic());

        simulation.estimate(500);
        simulation.start_alr();
        assert_eq!(simulation.wait(5000), [1000]);
        simulation.estimate(500);
        assert_eq!(simulation.wait(4000), []);
        assert_eq!(simulation.wait(1000), [1000]);

        // It starts over.
        simulation.controller.reset(simulation.now_us);
        assert_eq!(simulation.wait(10_000), []);
        assert_eq!(simulation.set_max(MAX).len(), 2);
        assert_eq!(simulation.wait(10_000), [600]);

        // Without network.
        let mut simulation = Simulation::new(periodic());

        simulation.network(false);
        assert_eq!(simulation.set_max(MAX), []);
        assert_eq!(simulation.wait(10_000), []);
        simulation.controller.reset(simulation.now_us);
        assert_eq!(simulation.set_max(MAX), []);
        assert_eq!(simulation.wait(10_000), []);

        // Limited by what the application wants to send.
        let mut simulation = Simulation::started(periodic());

        simulation.start_alr();
        simulation.estimate(5000);
        assert_eq!(simulation.allocate(4500), []);
        assert_eq!(simulation.wait(5000), [9000]);
        assert_eq!(simulation.allocate(0), []);
        assert_eq!(simulation.wait(5000), [MAX]);
    }

    /// It is not in ALR.
    #[test]
    fn bursts_while_video_is_stalled() {
        let mut simulation = Simulation::started(periodic());

        simulation.allocate(5000);
        simulation.estimate(500);
        assert_eq!(simulation.wait(2000), []);

        simulation.controller.set_video_stalled(true);
        assert_eq!(simulation.wait(0), [1500]);
        // Longer than the other ones.
        assert_eq!(simulation.last[0].target_duration_us, 100_000);
        assert_eq!(simulation.wait(900), []);
        assert_eq!(simulation.wait(200), [1500]);

        // The video is not stalled due to the estimate.
        simulation.allocate(400);
        assert_eq!(simulation.wait(10_000), []);

        simulation.allocate(5000);
        simulation.controller.set_video_stalled(false);
        assert_eq!(simulation.wait(10_000), []);
    }

    #[test]
    fn custom_scales() {
        let mut simulation = Simulation::started(ProbeControllerOptions {
            first_exponential_probe_scale: 2.0,
            second_exponential_probe_scale: Some(5.0),
            further_exponential_probe_scale: 3.0,
            further_probe_threshold: 0.8,
            first_allocation_probe_scale: Some(2.0),
            second_allocation_probe_scale: None,
            allocation_probe_limit_by_current_scale: 1000.0,
            ..options()
        });

        assert_eq!(bitrates(&simulation.last), [600, 1500]);
        assert_eq!(simulation.estimate(1100), []);
        assert_eq!(simulation.estimate(1250), [3750]);
        simulation.wait(5000);
        simulation.start_alr();
        assert_eq!(simulation.allocate(2000), [4000]);
    }

    #[test]
    fn limited_by_other_causes() {
        let mut simulation = Simulation::started(periodic());

        simulation.estimate(500);
        simulation.start_alr();
        simulation.wait(5000);
        simulation.estimate_with(500, LossLimitedBweIncreasing);
        assert_eq!(simulation.wait(6000), [750]);
        simulation.estimate(750);
        assert_eq!(simulation.wait(6000), [1500]);

        for (cause, in_alr, expected) in [
            (LossLimitedBweIncreasing, true, &[450][..]),
            (LossLimitedBweIncreasing, false, &[]),
            (LossLimitedBwe, true, &[]),
            (DelayBasedLimitedDelayIncreased, true, &[]),
            (RttBasedBackOffHighRtt, true, &[]),
        ] {
            let mut simulation = Simulation::started(periodic());

            simulation.estimate_with(START, cause);
            assert_eq!(simulation.wait(5000), []);

            if in_alr {
                simulation.start_alr();
            }

            assert_eq!(simulation.wait(5001), expected, "{cause:?}");
        }
    }

    #[test]
    fn known_link_capacity() {
        let mut simulation = Simulation::started(ProbeControllerOptions {
            network_state_probe_duration_us: 100_000,
            ..with_capacity(5000)
        });

        assert_eq!(simulation.estimate(5000), [MAX]);
        assert_eq!(simulation.last[0].target_duration_us, 15_000);
        simulation.set_capacity(6000);
        assert_eq!(simulation.wait(5000), [6000]);
        assert_eq!(simulation.last[0].target_duration_us, 100_000);
        assert_eq!(simulation.wait(5000), [6000]);

        // It limits the bursts even with losses, and also the periodic ones.
        let mut simulation = Simulation::started(with_capacity(5000));

        simulation.estimate(500);
        simulation.set_capacity(700);
        assert_eq!(simulation.wait(5000), [700]);
        simulation.estimate_with(500, LossLimitedBweIncreasing);
        assert_eq!(simulation.wait(5000), [700]);

        let mut simulation = Simulation::started(ProbeControllerOptions {
            enable_periodic_alr_probing: true,
            ..with_capacity(5000)
        });

        simulation.estimate(6000);
        simulation.start_alr();
        assert_eq!(simulation.wait(5000), [MAX]);
        simulation.set_capacity(8000);
        assert_eq!(simulation.wait(5000), [8000]);

        // Climbing up to the capacity.
        for (capacity, cause, expected) in [
            (5 * START, DelayBasedLimited, &[1200][..]),
            (3 * START, DelayBasedLimited, &[900]),
            (3 * START, LossLimitedBwe, &[]),
        ] {
            let mut simulation = Simulation::started(with_capacity(5000));

            assert_eq!(simulation.wait(1100), []);
            simulation.set_capacity(capacity);
            assert_eq!(simulation.wait(5000), [600]);
            assert_eq!(simulation.estimate_with(600, cause), expected);
        }

        // The capacity is lower than the estimate.
        let mut simulation = Simulation::started(ProbeControllerOptions {
            enable_periodic_alr_probing: true,
            ..with_capacity(5000)
        });

        simulation.estimate(START);
        simulation.set_capacity(START);
        assert_eq!(simulation.wait(1100), []);
        simulation.start_alr();
        simulation.set_capacity(START / 2);
        assert_eq!(simulation.wait(6000), [START]);
        assert_eq!(simulation.last[0].min_probe_delta_us, 2000);
        assert_eq!(simulation.last[0].target_duration_us, 15_000);
    }

    #[test]
    fn estimate_is_much_lower_than_the_link_capacity() {
        let mut simulation = Simulation::started(ProbeControllerOptions {
            probe_if_estimate_lower_than_network_state_estimate_ratio: 0.5,
            estimate_lower_than_network_state_estimate_probing_interval_us: Some(1_000_000),
            ..options()
        });

        simulation.estimate(START);
        assert_eq!(simulation.wait(1100), []);
        simulation.set_capacity(START);
        assert_eq!(simulation.wait(0), []);
        simulation.set_capacity(3 * START);
        assert_eq!(simulation.wait(0).len(), 1);
        assert_eq!(simulation.wait(1100).len(), 1);
        simulation.estimate(2 * START);
        assert_eq!(simulation.wait(1100), []);

        let mut simulation = Simulation::started(ProbeControllerOptions {
            probe_if_estimate_lower_than_network_state_estimate_ratio: 0.7,
            ..with_capacity(5000)
        });

        simulation.set_capacity(540);
        assert_eq!(simulation.estimate(450), []);
        assert_eq!(simulation.wait(5000), [540]);
        simulation.set_capacity(3 * START);
        assert_eq!(simulation.estimate(540), []);
        assert_eq!(simulation.wait(3000).len(), 1);
        assert_eq!(simulation.estimate(810), []);
    }

    #[test]
    fn estimate_is_near_the_maximum() {
        let skip = |options, fraction| ProbeControllerOptions {
            skip_if_estimate_larger_than_fraction_of_max: fraction,
            ..options
        };
        let mut simulation = Simulation::started(skip(with_capacity(2000), 0.9));

        simulation.set_capacity(2 * MAX);
        assert_eq!(simulation.estimate(8000), [MAX]);
        assert_eq!(simulation.estimate(8000), []);
        assert_eq!(simulation.wait(1000), []);
        assert_eq!(simulation.wait(1000).len(), 1);

        let mut simulation = Simulation::started(skip(with_capacity(2000), 0.9));

        simulation.set_capacity(2 * MAX);
        assert_eq!(simulation.estimate(MAX), []);
        assert_eq!(simulation.wait(10_000), []);

        let mut simulation = Simulation::started(skip(periodic(), 0.9));

        assert_eq!(simulation.estimate(MAX), []);
        simulation.start_alr();
        assert_eq!(simulation.wait(10_000), []);
        assert!(!simulation.set_max(2 * MAX).is_empty());

        let mut simulation = Simulation::started(skip(periodic(), 1.0));

        simulation.estimate(MAX / 2);
        simulation.now_us += 10_000_000;
        simulation.start_alr();
        assert_eq!(simulation.allocate(MAX / 2), []);
        assert_eq!(simulation.wait(2000), []);
        assert!(!simulation.allocate(MAX / 2 + 1).is_empty());

        let mut simulation = Simulation::started(ProbeControllerOptions {
            network_state_probe_duration_us: 100_000,
            ..skip(with_capacity(2000), 0.9)
        });

        simulation.set_capacity(2 * MAX);
        assert_eq!(simulation.estimate(MAX), []);
        simulation.now_us += 2_100_000;
        assert_eq!(simulation.estimate(START), []);
        simulation.set_capacity(2 * START);
        assert_eq!(simulation.wait(0), [600]);
        assert_eq!(simulation.last[0].min_probe_delta_us, 20_000);
        assert_eq!(simulation.last[0].target_duration_us, 100_000);
    }

    #[test]
    fn allocated_bitrate_survives_a_reset() {
        let mut simulation = Simulation::started(options());

        simulation.allocate(START / 4);
        simulation.controller.reset(simulation.now_us);
        assert_eq!(simulation.set_max(MAX)[0], START / 4 * 2);
    }
}
