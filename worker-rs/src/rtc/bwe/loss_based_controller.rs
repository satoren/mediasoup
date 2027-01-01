//! Bitrate based on losses, telling those due to congestion from those inherent to the link.
//!
//! Port of `LossBasedBweV2` of libwebrtc.

use super::types::{apply_bitrate_factor, bitrate_of, PacketResult, BITRATE_INFINITE};
use crate::logger::ms_warn_tag;
use crate::rtc::consts::BWE_MIN_BITRATE;
use std::collections::HashMap;

const MS_CLASS: &str = "RTC::BWE::LossBasedController";

const INIT_HOLD_DURATION_US: i64 = 300_000;
const MAX_HOLD_DURATION_US: i64 = 60_000_000;
/// Time since the estimate was reduced from which the losses may be over.
const MIN_TIME_WITHOUT_REDUCTIONS_US: i64 = 4_000_000;
/// Time without packets from which the observations do not describe the link anymore. Same as in the delay
/// based estimation.
const OBSERVATIONS_TIMEOUT_US: i64 = 2_000_000;

#[derive(Debug, Clone)]
pub(crate) struct LossBasedControllerOptions {
    /// Factors applied to the current estimate to get the candidates.
    pub(crate) candidate_factors: Vec<f64>,
    /// How much the estimate may grow over the acknowledged bitrate while loss limited.
    pub(crate) bitrate_rampup_upper_bound_factor: f64,
    /// The same while the estimate is held.
    pub(crate) bitrate_rampup_upper_bound_factor_in_hold: f64,
    /// How far below the held bitrate the acknowledged one must be to use the previous factor.
    pub(crate) bitrate_rampup_hold_threshold: f64,
    /// How much of the acknowledged bitrate the estimate may additionally grow by, which depends on
    /// the time since it was reduced. 0 to disable it.
    pub(crate) rampup_acceleration_max_factor: f64,
    pub(crate) rampup_acceleration_maxout_time_us: i64,
    /// Weights of a higher bitrate, and of its logarithm, when choosing among candidates.
    pub(crate) higher_bitrate_bias_factor: f64,
    pub(crate) higher_log_bitrate_bias_factor: f64,
    /// Loss at which the preference for high bitrates is over, and how abruptly it fades.
    pub(crate) loss_threshold_of_high_bitrate_preference: f64,
    pub(crate) bitrate_preference_smoothing_factor: f64,
    /// Limits of the inherent loss. The upper one is `offset + balance / bitrate`.
    pub(crate) inherent_loss_lower_bound: f64,
    pub(crate) inherent_loss_upper_bound_offset: f64,
    pub(crate) inherent_loss_upper_bound_bitrate_balance: i64,
    pub(crate) initial_inherent_loss_estimate: f64,
    pub(crate) newton_iterations: usize,
    pub(crate) newton_step_size: f64,
    /// Additional candidates.
    pub(crate) append_acknowledged_rate_candidate: bool,
    pub(crate) append_delay_based_estimate_candidate: bool,
    pub(crate) append_upper_bound_candidate_in_alr: bool,
    /// Minimum span of send times of an observation.
    pub(crate) observation_duration_lower_bound_us: i64,
    /// Number of observations kept. At least 2.
    pub(crate) observation_window_size: usize,
    pub(crate) min_num_observations: usize,
    /// Weight of the sending rate of the previous observation. 0 to disable it.
    pub(crate) sending_rate_smoothing_factor: f64,
    /// Weight that observations lose as they get older.
    pub(crate) temporal_weight_factor: f64,
    pub(crate) immediate_upper_bound_temporal_weight_factor: f64,
    /// The immediate upper bound is `balance / (loss - offset)`.
    pub(crate) immediate_upper_bound_loss_offset: f64,
    pub(crate) immediate_upper_bound_bitrate_balance: i64,
    /// Fraction of the acknowledged bitrate that is always kept.
    pub(crate) lower_bound_by_acked_rate_factor: f64,
    /// Fraction of the acknowledged bitrate used as a candidate.
    pub(crate) bitrate_backoff_lower_bound_factor: f64,
    /// How much the estimate may grow in the window that follows a decrease.
    pub(crate) max_increase_factor: f64,
    pub(crate) delayed_increase_window_us: i64,
    pub(crate) not_increase_if_inherent_loss_less_than_average_loss: bool,
    pub(crate) not_use_acked_rate_in_alr: bool,
    pub(crate) use_in_start_phase: bool,
    /// How much longer each hold is. 0 to disable them.
    pub(crate) hold_duration_factor: f64,
    /// Average loss up to which the link is no longer considered loss limited.
    pub(crate) loss_over_threshold: f64,
    /// Whether losses are measured in bytes rather than in packets.
    pub(crate) use_byte_loss_rate: bool,
    /// Whether an estimate that exceeds its limits is reduced to them.
    pub(crate) bound_best_candidate: bool,
    /// Factor of the median sending rate above which losses are not filtered out as spikes.
    pub(crate) median_sending_rate_factor: f64,
}

impl Default for LossBasedControllerOptions {
    fn default() -> Self {
        Self {
            candidate_factors: vec![1.02, 1.0, 0.95],
            bitrate_rampup_upper_bound_factor: 1.5,
            bitrate_rampup_upper_bound_factor_in_hold: 1.2,
            bitrate_rampup_hold_threshold: 1.3,
            rampup_acceleration_max_factor: 0.0,
            rampup_acceleration_maxout_time_us: 60_000_000,
            higher_bitrate_bias_factor: 0.0002,
            higher_log_bitrate_bias_factor: 0.02,
            loss_threshold_of_high_bitrate_preference: 0.2,
            bitrate_preference_smoothing_factor: 0.002,
            inherent_loss_lower_bound: 1.0e-3,
            inherent_loss_upper_bound_offset: 0.05,
            inherent_loss_upper_bound_bitrate_balance: 100_000,
            initial_inherent_loss_estimate: 0.01,
            newton_iterations: 1,
            newton_step_size: 0.75,
            append_acknowledged_rate_candidate: true,
            append_delay_based_estimate_candidate: true,
            append_upper_bound_candidate_in_alr: false,
            observation_duration_lower_bound_us: 250_000,
            observation_window_size: 15,
            min_num_observations: 3,
            sending_rate_smoothing_factor: 0.0,
            temporal_weight_factor: 0.9,
            immediate_upper_bound_temporal_weight_factor: 0.9,
            immediate_upper_bound_loss_offset: 0.05,
            immediate_upper_bound_bitrate_balance: 100_000,
            lower_bound_by_acked_rate_factor: 1.0,
            bitrate_backoff_lower_bound_factor: 1.0,
            max_increase_factor: 1.3,
            delayed_increase_window_us: 300_000,
            not_increase_if_inherent_loss_less_than_average_loss: true,
            not_use_acked_rate_in_alr: true,
            use_in_start_phase: true,
            hold_duration_factor: 2.0,
            loss_over_threshold: 0.02,
            use_byte_loss_rate: true,
            bound_best_candidate: true,
            median_sending_rate_factor: 2.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LossBasedState {
    /// The link is loss limited, and the estimate is growing.
    Increasing,
    /// The link is loss limited, and the estimate is being reduced.
    Decreasing,
    /// The link is not loss limited, so the delay based estimate rules.
    DelayBasedEstimate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LossBasedResult {
    pub(crate) bitrate: i64,
    pub(crate) state: LossBasedState,
}

/// Values that describe the link.
#[derive(Debug, Clone, Copy)]
struct ChannelParameters {
    inherent_loss: f64,
    /// 0 if unknown.
    loss_limited_bitrate: i64,
}

/// What was sent and lost during a span of send times.
#[derive(Debug, Clone, Copy)]
struct Observation {
    id: usize,
    num_packets: i64,
    num_lost_packets: i64,
    size_bytes: i64,
    lost_size_bytes: i64,
    sending_rate: i64,
}

#[derive(Debug, Clone, Default)]
struct PartialObservation {
    /// Sizes by sequence number, so that a packet received later is removed.
    lost_packets: HashMap<i64, i64>,
    num_packets: i64,
    size_bytes: i64,
}

/// Bitrate that cannot be exceeded for a while.
#[derive(Debug, Clone, Copy)]
struct HoldInfo {
    until_us: i64,
    duration_us: i64,
    bitrate: i64,
}

impl Default for HoldInfo {
    fn default() -> Self {
        Self {
            until_us: 0,
            duration_us: INIT_HOLD_DURATION_US,
            bitrate: BITRATE_INFINITE,
        }
    }
}

/// Finds the pair of inherent loss and capacity of the link that makes the observed losses most
/// likely. On every update several candidates are tried, each one refined with Newton's method.
#[derive(Debug, Clone)]
pub(crate) struct LossBasedController {
    options: LossBasedControllerOptions,
    /// Ring indexed by `id`.
    observations: Vec<Observation>,
    partial_observation: PartialObservation,
    /// Number of observations ever made.
    num_observations: usize,
    current_best_estimate: ChannelParameters,
    last_hold_info: HoldInfo,
    result: LossBasedResult,
    /// Highest send time, which is used as the clock.
    last_send_time_us: Option<i64>,
    average_reported_loss_ratio: f64,
    acknowledged_bitrate: Option<i64>,
    delay_based_estimate: i64,
    min_bitrate: i64,
    max_bitrate: i64,
    immediate_upper_bound_bitrate: Option<i64>,
    immediate_lower_bound_bitrate: i64,
    /// Limit in the window that follows a decrease.
    bitrate_limit_in_current_window: i64,
    recovering_after_loss_us: Option<i64>,
    last_bitrate_reduced_us: Option<i64>,
}

impl Default for LossBasedController {
    fn default() -> Self {
        Self::new(LossBasedControllerOptions::default())
    }
}

/// Expected loss of the link when sending at the given rate.
fn loss_probability(parameters: &ChannelParameters, sending_rate: i64) -> f64 {
    let inherent_loss = parameters.inherent_loss.clamp(0.0, 1.0);
    let bitrate = parameters.loss_limited_bitrate;
    let mut probability = inherent_loss;

    if bitrate > 0 && sending_rate > bitrate {
        probability +=
            (1.0 - inherent_loss) * (sending_rate - bitrate) as f64 / sending_rate as f64;
    }

    // Its logarithm is needed.
    probability.clamp(1.0e-6, 1.0 - 1.0e-6)
}

/// The likelihood is computed in this unit to keep its terms in a sane range.
fn to_kilo_bytes(bytes: i64) -> f64 {
    bytes as f64 / 1000.0
}

impl LossBasedController {
    pub(crate) fn new(options: LossBasedControllerOptions) -> Self {
        Self {
            observations: Vec::with_capacity(options.observation_window_size),
            partial_observation: PartialObservation::default(),
            num_observations: 0,
            current_best_estimate: ChannelParameters {
                inherent_loss: options.initial_inherent_loss_estimate,
                loss_limited_bitrate: 0,
            },
            last_hold_info: HoldInfo::default(),
            result: LossBasedResult {
                bitrate: 0,
                state: LossBasedState::DelayBasedEstimate,
            },
            last_send_time_us: None,
            average_reported_loss_ratio: 0.0,
            acknowledged_bitrate: None,
            delay_based_estimate: BITRATE_INFINITE,
            min_bitrate: 0,
            max_bitrate: BITRATE_INFINITE,
            immediate_upper_bound_bitrate: None,
            immediate_lower_bound_bitrate: 0,
            bitrate_limit_in_current_window: BITRATE_INFINITE,
            recovering_after_loss_us: None,
            last_bitrate_reduced_us: None,
            options,
        }
    }

    /// Whether there are enough observations.
    pub(crate) fn is_ready(&self) -> bool {
        self.current_best_estimate.loss_limited_bitrate > 0
            && self.num_observations >= self.options.min_num_observations
    }

    pub(crate) fn is_ready_to_use_in_start_phase(&self) -> bool {
        self.is_ready() && self.options.use_in_start_phase
    }

    #[cfg(test)]
    pub(crate) fn is_used_in_start_phase(&self) -> bool {
        self.options.use_in_start_phase
    }

    /// Forgets everything, including the limits.
    #[cfg(test)]
    pub(crate) fn reset(&mut self) {
        *self = Self::new(self.options.clone());
    }

    /// Latest estimate, or `None` if not ready.
    pub(crate) fn ready_result(&self) -> Option<LossBasedResult> {
        self.is_ready().then_some(self.result)
    }

    /// Latest estimate, or the delay based one if not ready.
    #[cfg(test)]
    pub(crate) fn result(&self) -> LossBasedResult {
        self.ready_result().unwrap_or(LossBasedResult {
            bitrate: self.delay_based_estimate,
            state: LossBasedState::DelayBasedEstimate,
        })
    }

    pub(crate) fn set_acknowledged_bitrate(&mut self, bitrate: i64) {
        self.acknowledged_bitrate = Some(bitrate);
        self.calculate_immediate_lower_bound_bitrate();
    }

    pub(crate) fn set_bitrate_limits(&mut self, min_bitrate: i64, max_bitrate: i64) {
        self.min_bitrate = min_bitrate;
        self.max_bitrate = max_bitrate;
        self.calculate_immediate_lower_bound_bitrate();
    }

    pub(crate) fn set_bitrate_estimate(&mut self, bitrate: i64) {
        self.current_best_estimate.loss_limited_bitrate = bitrate;
        self.result = LossBasedResult {
            bitrate,
            state: LossBasedState::DelayBasedEstimate,
        };
    }

    /// Results of a feedback packet. `delay_based_estimate` may be [`BITRATE_INFINITE`].
    pub(crate) fn update_bitrate_estimate(
        &mut self,
        packets: &[PacketResult],
        delay_based_estimate: i64,
        in_alr: bool,
    ) {
        self.delay_based_estimate = delay_based_estimate;

        let Some(last_send_time_us) = self.push_back_observation(packets) else {
            return;
        };

        if self.current_best_estimate.loss_limited_bitrate == 0 {
            if delay_based_estimate == BITRATE_INFINITE {
                ms_warn_tag!(
                    Bwe,
                    "UpdateBitrateEstimate",
                    "no delay based estimate to start the loss based one from"
                );

                return;
            }

            self.set_bitrate_estimate(delay_based_estimate);
        }

        let mut best = self.best_candidate(in_alr);
        let current_bitrate = self.current_best_estimate.loss_limited_bitrate;

        if best.loss_limited_bitrate < current_bitrate {
            self.last_bitrate_reduced_us = Some(last_send_time_us);
        }

        // There are more losses than the inherent ones, so do not increase.
        if self.average_reported_loss_ratio > best.inherent_loss
            && self
                .options
                .not_increase_if_inherent_loss_less_than_average_loss
        {
            best.loss_limited_bitrate = best.loss_limited_bitrate.min(current_bitrate);
        }

        if self.is_in_loss_limited_state() && !self.is_loss_over(last_send_time_us) {
            self.limit_increase(&mut best, last_send_time_us);
        }

        let bounded_bitrate = best
            .loss_limited_bitrate
            .min(self.immediate_upper_bound_bitrate())
            .min(self.delay_based_estimate)
            .max(self.immediate_lower_bound_bitrate);

        if self.options.bound_best_candidate && bounded_bitrate < best.loss_limited_bitrate {
            self.current_best_estimate = ChannelParameters {
                inherent_loss: 0.0,
                loss_limited_bitrate: bounded_bitrate,
            };
        } else {
            self.current_best_estimate = best;

            if self.options.lower_bound_by_acked_rate_factor > 0.0 {
                self.current_best_estimate.loss_limited_bitrate = best
                    .loss_limited_bitrate
                    .max(self.immediate_lower_bound_bitrate);
            }
        }

        self.update_result(bounded_bitrate, last_send_time_us);
    }

    /// Candidate with the highest objective.
    fn best_candidate(&self, in_alr: bool) -> ChannelParameters {
        let mut best = self.current_best_estimate;
        let mut max_objective = f64::MIN;

        for mut candidate in self.candidates(in_alr) {
            self.apply_newtons_method(&mut candidate);

            let objective = self.objective(&candidate);

            if objective > max_objective
                || (objective == max_objective
                    && candidate.loss_limited_bitrate > best.loss_limited_bitrate)
            {
                max_objective = objective;
                best = candidate;
            }
        }

        best
    }

    /// Whether the losses that limited the estimate are gone.
    ///
    /// The estimate can only grow in proportion to what is acknowledged, which in turn does not grow
    /// unless the estimate allows a higher layer. Without this it could remain limited forever.
    fn is_loss_over(&self, last_send_time_us: i64) -> bool {
        self.last_hold_info.until_us <= last_send_time_us
            && self.last_bitrate_reduced_us.is_none_or(|reduced_us| {
                last_send_time_us - reduced_us >= MIN_TIME_WITHOUT_REDUCTIONS_US
            })
            && self.observations.len() == self.options.observation_window_size
            && self.average_reported_loss_ratio <= self.options.loss_over_threshold
    }

    /// Limits how much a loss limited estimate may grow.
    fn limit_increase(&self, best: &mut ChannelParameters, last_send_time_us: i64) {
        let current_bitrate = self.current_best_estimate.loss_limited_bitrate;

        // Do not go straight back to the bitrate that caused the losses.
        if self.recovering_after_loss_us.is_some_and(|recovering_us| {
            recovering_us + self.options.delayed_increase_window_us > last_send_time_us
        }) {
            best.loss_limited_bitrate = best
                .loss_limited_bitrate
                .min(self.bitrate_limit_in_current_window);
        }

        let Some(acknowledged_bitrate) = self.acknowledged_bitrate else {
            return;
        };

        if !self.is_increasing_when_loss_limited(current_bitrate, best.loss_limited_bitrate) {
            return;
        }

        let hold_bitrate = self.last_hold_info.bitrate;
        let rampup_factor = if hold_bitrate != BITRATE_INFINITE
            && acknowledged_bitrate
                < apply_bitrate_factor(hold_bitrate, self.options.bitrate_rampup_hold_threshold)
        {
            self.options.bitrate_rampup_upper_bound_factor_in_hold
        } else {
            self.options.bitrate_rampup_upper_bound_factor
        };

        best.loss_limited_bitrate = best
            .loss_limited_bitrate
            .min(apply_bitrate_factor(acknowledged_bitrate, rampup_factor))
            .max(current_bitrate);

        // Otherwise the state would be decreasing forever.
        if self.result.state == LossBasedState::Decreasing
            && best.loss_limited_bitrate == current_bitrate
        {
            best.loss_limited_bitrate = current_bitrate.saturating_add(1);
        }
    }

    fn update_result(&mut self, bitrate: i64, last_send_time_us: i64) {
        let is_limited_by_loss = bitrate < self.delay_based_estimate;

        // Hold the bitrate.
        if self.result.state == LossBasedState::Decreasing
            && self.last_hold_info.until_us > last_send_time_us
            && is_limited_by_loss
        {
            if self.options.lower_bound_by_acked_rate_factor > 0.0 {
                self.last_hold_info.bitrate = self
                    .last_hold_info
                    .bitrate
                    .max(self.immediate_lower_bound_bitrate);
            }

            self.result.bitrate = self.last_hold_info.bitrate.min(bitrate);

            return;
        }

        if !is_limited_by_loss || bitrate >= self.max_bitrate {
            self.last_hold_info = HoldInfo::default();
            self.result.state = LossBasedState::DelayBasedEstimate;
        } else if self.is_increasing_when_loss_limited(self.result.bitrate, bitrate) {
            self.result.state = LossBasedState::Increasing;
        } else {
            if self.result.state != LossBasedState::Decreasing
                && self.options.hold_duration_factor > 0.0
            {
                let duration_us = self.last_hold_info.duration_us;

                self.last_hold_info = HoldInfo {
                    until_us: last_send_time_us + duration_us,
                    duration_us: ((duration_us as f64 * self.options.hold_duration_factor).round()
                        as i64)
                        .min(MAX_HOLD_DURATION_US),
                    bitrate,
                };
            }

            self.result.state = LossBasedState::Decreasing;
        }

        self.result.bitrate = bitrate;

        // Open a new window in which the estimate cannot grow freely.
        if self.is_in_loss_limited_state()
            && self.recovering_after_loss_us.is_none_or(|recovering_us| {
                recovering_us + self.options.delayed_increase_window_us < last_send_time_us
            })
        {
            self.bitrate_limit_in_current_window = apply_bitrate_factor(
                self.current_best_estimate.loss_limited_bitrate,
                self.options.max_increase_factor,
            )
            .max(BWE_MIN_BITRATE);
            self.recovering_after_loss_us = Some(last_send_time_us);
        }
    }

    /// Whether nothing was sent for so long before these packets that the observations do not describe
    /// the link anymore.
    pub(crate) fn are_observations_outdated(&self, packets: &[PacketResult]) -> bool {
        let first_send_time_us = packets
            .iter()
            .map(|packet| packet.sent_packet.send_time_us)
            .min();

        matches!(
            (self.last_send_time_us, first_send_time_us),
            (Some(last_us), Some(first_us)) if first_us - last_us > OBSERVATIONS_TIMEOUT_US
        )
    }

    /// Starts again from the delay based estimate.
    pub(crate) fn forget_observations(&mut self) {
        *self = Self {
            acknowledged_bitrate: self.acknowledged_bitrate,
            delay_based_estimate: self.delay_based_estimate,
            min_bitrate: self.min_bitrate,
            max_bitrate: self.max_bitrate,
            immediate_lower_bound_bitrate: self.immediate_lower_bound_bitrate,
            ..Self::new(self.options.clone())
        };
    }

    /// Returns the last send time if a new observation was completed.
    fn push_back_observation(&mut self, packets: &[PacketResult]) -> Option<i64> {
        let send_times_us = packets.iter().map(|packet| packet.sent_packet.send_time_us);
        let first_send_time_us = send_times_us.clone().min()?;
        let last_send_time_us = send_times_us.max()?;
        let partial = &mut self.partial_observation;

        for packet in packets {
            let sequence_number = packet.sent_packet.sequence_number;
            let size = packet.sent_packet.size as i64;

            if packet.received {
                partial.lost_packets.remove(&sequence_number);
            } else {
                partial.lost_packets.entry(sequence_number).or_insert(size);
            }

            partial.num_packets += 1;
            partial.size_bytes += size;
        }

        let previous_us = *self.last_send_time_us.get_or_insert(first_send_time_us);
        let duration_us = last_send_time_us - previous_us;

        if duration_us <= 0 || duration_us < self.options.observation_duration_lower_bound_us {
            return None;
        }

        self.last_send_time_us = Some(last_send_time_us);

        let partial = std::mem::take(&mut self.partial_observation);
        let observation = Observation {
            id: self.num_observations,
            num_packets: partial.num_packets,
            num_lost_packets: partial.lost_packets.len() as i64,
            size_bytes: partial.size_bytes,
            lost_size_bytes: partial.lost_packets.values().sum(),
            sending_rate: self.smoothed_sending_rate(bitrate_of(partial.size_bytes, duration_us)),
        };

        let index = observation.id % self.options.observation_window_size;

        if let Some(oldest) = self.observations.get_mut(index) {
            *oldest = observation;
        } else {
            self.observations.push(observation);
        }

        self.num_observations += 1;
        self.average_reported_loss_ratio = if self.options.use_byte_loss_rate {
            self.average_reported_byte_loss_ratio()
        } else {
            self.average_reported_packet_loss_ratio()
        };
        self.calculate_immediate_upper_bound_bitrate();

        Some(last_send_time_us)
    }

    fn candidates(&self, in_alr: bool) -> Vec<ChannelParameters> {
        let current_bitrate = self.current_best_estimate.loss_limited_bitrate;
        let mut bitrates: Vec<_> = self
            .options
            .candidate_factors
            .iter()
            .map(|factor| apply_bitrate_factor(current_bitrate, *factor))
            .collect();

        if let Some(acknowledged_bitrate) = self.acknowledged_bitrate {
            // If the link is not filled it does not tell the capacity.
            if self.options.append_acknowledged_rate_candidate
                && !(self.options.not_use_acked_rate_in_alr && in_alr)
            {
                bitrates.push(apply_bitrate_factor(
                    acknowledged_bitrate,
                    self.options.bitrate_backoff_lower_bound_factor,
                ));
            }
        }

        if self.delay_based_estimate != BITRATE_INFINITE
            && self.options.append_delay_based_estimate_candidate
            && self.delay_based_estimate > current_bitrate
        {
            bitrates.push(self.delay_based_estimate);
        }

        if in_alr
            && self.options.append_upper_bound_candidate_in_alr
            && current_bitrate > self.immediate_upper_bound_bitrate()
        {
            bitrates.push(self.immediate_upper_bound_bitrate());
        }

        let upper_bound = self.candidate_bitrate_upper_bound().max(current_bitrate);

        bitrates
            .into_iter()
            .map(|bitrate| {
                let mut candidate = ChannelParameters {
                    loss_limited_bitrate: bitrate.min(upper_bound),
                    ..self.current_best_estimate
                };

                candidate.inherent_loss = self.feasible_inherent_loss(&candidate);

                candidate
            })
            .collect()
    }

    fn candidate_bitrate_upper_bound(&self) -> i64 {
        let upper_bound = if self.is_in_loss_limited_state()
            && self.bitrate_limit_in_current_window != BITRATE_INFINITE
        {
            self.bitrate_limit_in_current_window
        } else {
            self.max_bitrate
        };
        let max_factor = self.options.rampup_acceleration_max_factor;

        match self.acknowledged_bitrate {
            Some(acknowledged_bitrate) if max_factor > 0.0 => {
                let maxout_time_us = self.options.rampup_acceleration_maxout_time_us;
                let since_reduced_us = match (self.last_send_time_us, self.last_bitrate_reduced_us)
                {
                    (Some(now_us), Some(reduced_us)) => {
                        (now_us - reduced_us).max(0).min(maxout_time_us)
                    }
                    _ => maxout_time_us,
                };
                let acceleration = max_factor * since_reduced_us as f64 / maxout_time_us as f64;

                upper_bound.saturating_add(apply_bitrate_factor(acknowledged_bitrate, acceleration))
            }
            _ => upper_bound,
        }
    }

    /// Observations along with their weights, given the weight lost by them as they get older.
    fn weighted_observations(&self, factor: f64) -> impl Iterator<Item = (&Observation, f64)> {
        self.observations.iter().map(move |observation| {
            let age = self.num_observations - 1 - observation.id;

            (observation, factor.powf(age as f64))
        })
    }

    /// Lost, received and total amounts, in the unit used to measure losses.
    fn amounts(&self, observation: &Observation) -> (f64, f64, f64) {
        if self.options.use_byte_loss_rate {
            (
                to_kilo_bytes(observation.lost_size_bytes),
                to_kilo_bytes(observation.size_bytes - observation.lost_size_bytes),
                to_kilo_bytes(observation.size_bytes),
            )
        } else {
            (
                observation.num_lost_packets as f64,
                (observation.num_packets - observation.num_lost_packets) as f64,
                observation.num_packets as f64,
            )
        }
    }

    /// Likelihood of the observed losses if the link was as given, plus a bias towards higher
    /// bitrates.
    fn objective(&self, parameters: &ChannelParameters) -> f64 {
        let high_bitrate_bias = self.high_bitrate_bias(parameters.loss_limited_bitrate);
        let mut objective = 0.0;

        for (observation, weight) in self.weighted_observations(self.options.temporal_weight_factor)
        {
            let probability = loss_probability(parameters, observation.sending_rate);
            let (lost, received, total) = self.amounts(observation);

            objective += weight * (lost * probability.ln() + received * (1.0 - probability).ln());
            objective += weight * high_bitrate_bias * total;
        }

        objective
    }

    /// First and second derivatives of the likelihood with respect to the inherent loss.
    fn derivatives(&self, parameters: &ChannelParameters) -> (f64, f64) {
        let mut first = 0.0;
        let mut second = 0.0;

        for (observation, weight) in self.weighted_observations(self.options.temporal_weight_factor)
        {
            let probability = loss_probability(parameters, observation.sending_rate);
            let (lost, received, _) = self.amounts(observation);

            first += weight * (lost / probability - received / (1.0 - probability));
            second -=
                weight * (lost / probability.powi(2) + received / (1.0 - probability).powi(2));
        }

        // It can only be 0 due to rounding.
        (first, if second >= 0.0 { -1.0e-6 } else { second })
    }

    /// Refines the inherent loss.
    fn apply_newtons_method(&self, parameters: &mut ChannelParameters) {
        if self.num_observations == 0 {
            return;
        }

        for _ in 0..self.options.newton_iterations {
            let (first, second) = self.derivatives(parameters);

            parameters.inherent_loss -= self.options.newton_step_size * first / second;
            parameters.inherent_loss = self.feasible_inherent_loss(parameters);
        }
    }

    /// The lower the bitrate, the higher the losses that may be inherent.
    fn feasible_inherent_loss(&self, parameters: &ChannelParameters) -> f64 {
        let upper_bound = if parameters.loss_limited_bitrate == 0 {
            1.0
        } else {
            (self.options.inherent_loss_upper_bound_offset
                + self.options.inherent_loss_upper_bound_bitrate_balance as f64
                    / parameters.loss_limited_bitrate as f64)
                .min(1.0)
        };

        parameters
            .inherent_loss
            .max(self.options.inherent_loss_lower_bound)
            .min(upper_bound)
    }

    fn high_bitrate_bias(&self, bitrate: i64) -> f64 {
        if bitrate <= 0 {
            return 0.0;
        }

        let distance = self.options.loss_threshold_of_high_bitrate_preference
            - self.average_reported_loss_ratio;
        let adjust = |factor: f64| {
            factor * distance / (self.options.bitrate_preference_smoothing_factor + distance.abs())
        };
        let bitrate_kbps = (bitrate as f64 / 1000.0).round();

        adjust(self.options.higher_bitrate_bias_factor) * bitrate_kbps
            + adjust(self.options.higher_log_bitrate_bias_factor) * (1.0 + bitrate_kbps).ln()
    }

    fn smoothed_sending_rate(&self, sending_rate: i64) -> i64 {
        let factor = self.options.sending_rate_smoothing_factor;

        match self
            .observations
            .iter()
            .max_by_key(|observation| observation.id)
        {
            Some(previous) => apply_bitrate_factor(previous.sending_rate, factor)
                .saturating_add(apply_bitrate_factor(sending_rate, 1.0 - factor)),
            None => sending_rate,
        }
    }

    fn average_reported_packet_loss_ratio(&self) -> f64 {
        let factor = self.options.immediate_upper_bound_temporal_weight_factor;
        let (packets, lost) = self.weighted_observations(factor).fold(
            (0.0, 0.0),
            |(packets, lost), (observation, weight)| {
                (
                    packets + weight * observation.num_packets as f64,
                    lost + weight * observation.num_lost_packets as f64,
                )
            },
        );

        if packets == 0.0 {
            0.0
        } else {
            lost / packets
        }
    }

    /// The observations with the highest and the lowest losses are ignored, so that spikes do not
    /// matter.
    fn average_reported_byte_loss_ratio(&self) -> f64 {
        let factor = self.options.immediate_upper_bound_temporal_weight_factor;
        let mut total_bytes = 0;
        let mut lost_bytes = 0;
        // Loss rate, weighted lost and total bytes, and sending rate.
        let mut min = (1.0, 0, 0, 0);
        let mut max = (0.0, 0, 0, 0);

        for (observation, weight) in self.weighted_observations(factor) {
            let total = (weight * observation.size_bytes as f64).round() as i64;
            let lost = (weight * observation.lost_size_bytes as f64).round() as i64;
            let loss_rate = if observation.size_bytes == 0 {
                0.0
            } else {
                observation.lost_size_bytes as f64 / observation.size_bytes as f64
            };

            total_bytes += total;
            lost_bytes += lost;

            if self.num_observations <= 3 {
                continue;
            }

            if loss_rate > max.0 {
                max = (loss_rate, lost, total, observation.sending_rate);
            }

            if loss_rate < min.0 {
                min = (loss_rate, lost, total, observation.sending_rate);
            }
        }

        if total_bytes == 0 {
            return 0.0;
        }

        // A sudden jump of the sending rate explains the losses, so it is not a spike.
        let is_spike = apply_bitrate_factor(
            self.median_sending_rate(),
            self.options.median_sending_rate_factor,
        ) > max.3;

        if !is_spike || total_bytes == max.2 + min.2 {
            return lost_bytes as f64 / total_bytes as f64;
        }

        (lost_bytes - min.1 - max.1) as f64 / (total_bytes - max.2 - min.2) as f64
    }

    fn median_sending_rate(&self) -> i64 {
        let mut rates: Vec<_> = self
            .observations
            .iter()
            .map(|observation| observation.sending_rate)
            .filter(|rate| *rate != 0)
            .collect();
        let middle = rates.len() / 2;

        rates.sort_unstable();

        match rates.len() {
            0 => 0,
            len if len % 2 == 0 => (rates[middle - 1] + rates[middle]) / 2,
            _ => rates[middle],
        }
    }

    fn immediate_upper_bound_bitrate(&self) -> i64 {
        self.immediate_upper_bound_bitrate
            .unwrap_or(self.max_bitrate)
    }

    fn calculate_immediate_upper_bound_bitrate(&mut self) {
        let excess =
            self.average_reported_loss_ratio - self.options.immediate_upper_bound_loss_offset;
        let bitrate = if excess > 0.0 {
            // NOTE: The conversion saturates.
            (self.options.immediate_upper_bound_bitrate_balance as f64 / excess).round() as i64
        } else {
            BITRATE_INFINITE
        };

        self.immediate_upper_bound_bitrate = Some(bitrate.min(self.max_bitrate));
    }

    fn calculate_immediate_lower_bound_bitrate(&mut self) {
        self.immediate_lower_bound_bitrate = self
            .acknowledged_bitrate
            .map_or(0, |bitrate| {
                apply_bitrate_factor(bitrate, self.options.lower_bound_by_acked_rate_factor)
            })
            .max(self.min_bitrate);
    }

    fn is_in_loss_limited_state(&self) -> bool {
        self.result.state != LossBasedState::DelayBasedEstimate
    }

    fn is_increasing_when_loss_limited(&self, old_bitrate: i64, new_bitrate: i64) -> bool {
        self.is_in_loss_limited_state()
            && (old_bitrate < new_bitrate
                || (old_bitrate == new_bitrate && self.result.state == LossBasedState::Increasing))
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::SentPacket;
    use super::*;
    use LossBasedState::{Decreasing, DelayBasedEstimate, Increasing};

    const DURATION_US: i64 = 250_000;
    const PACKET_SIZE: usize = 15_000;

    /// Usable after a single observation.
    fn short_options() -> LossBasedControllerOptions {
        LossBasedControllerOptions {
            observation_window_size: 2,
            min_num_observations: 1,
            ..Default::default()
        }
    }

    fn packet(send_time_us: i64, size: usize, received: bool) -> PacketResult {
        use std::sync::atomic::{AtomicI64, Ordering};

        static NEXT_SEQUENCE_NUMBER: AtomicI64 = AtomicI64::new(0);

        PacketResult {
            sent_packet: SentPacket {
                sequence_number: NEXT_SEQUENCE_NUMBER.fetch_add(1, Ordering::Relaxed),
                send_time_us,
                size,
                ..Default::default()
            },
            received,
            receive_time_us: received.then_some(send_time_us + DURATION_US),
            ..Default::default()
        }
    }

    /// Evenly sent packets, being lost the last ones.
    fn results(first_us: i64, count: i64, lost: i64) -> Vec<PacketResult> {
        (0..count)
            .map(|idx| {
                packet(
                    first_us + idx * DURATION_US,
                    PACKET_SIZE,
                    idx < count - lost,
                )
            })
            .collect()
    }

    /// Lost packets sent together, but the last one.
    fn lost_results(first_us: i64, count: i64) -> Vec<PacketResult> {
        (0..count)
            .map(|idx| {
                let offset_us = if idx == count - 1 {
                    DURATION_US
                } else {
                    idx * 10_000
                };

                packet(first_us + offset_us, PACKET_SIZE, false)
            })
            .collect()
    }

    fn controller(
        options: LossBasedControllerOptions,
        bitrate: i64,
        acknowledged_bitrate: Option<i64>,
    ) -> LossBasedController {
        let mut controller = LossBasedController::new(options);

        controller.set_bitrate_estimate(bitrate);

        if let Some(bitrate) = acknowledged_bitrate {
            controller.set_acknowledged_bitrate(bitrate);
        }

        controller
    }

    /// Feeds a feedback without ALR and returns the new bitrate and state.
    fn update(
        controller: &mut LossBasedController,
        packets: &[PacketResult],
        delay_based_estimate: i64,
    ) -> (i64, LossBasedState) {
        controller.update_bitrate_estimate(packets, delay_based_estimate, false);

        let result = controller.result();

        (result.bitrate, result.state)
    }

    #[test]
    fn readiness() {
        // Without an estimate to start from.
        let mut controller = LossBasedController::default();

        update(&mut controller, &results(0, 2, 0), BITRATE_INFINITE);
        assert!(!controller.is_ready());
        assert_eq!(controller.result().bitrate, BITRATE_INFINITE);

        // The feedback does not cover a long enough span.
        let mut controller = super::tests::controller(short_options(), 600_000, None);

        update(
            &mut controller,
            &[
                packet(0, PACKET_SIZE, true),
                packet(DURATION_US / 2, PACKET_SIZE, true),
            ],
            BITRATE_INFINITE,
        );
        assert!(!controller.is_ready());

        for use_in_start_phase in [true, false] {
            let mut controller = super::tests::controller(
                LossBasedControllerOptions {
                    use_in_start_phase,
                    ..short_options()
                },
                600_000,
                None,
            );
            let packets = results(0, 2, 0);

            for _ in 0..2 {
                // The second time nothing changes since there is not a new observation.
                assert_eq!(
                    update(&mut controller, &packets, BITRATE_INFINITE).0,
                    612_000
                );
            }

            assert!(controller.is_ready());
            assert_eq!(
                controller.is_ready_to_use_in_start_phase(),
                use_in_start_phase
            );

            controller.reset();
            assert!(!controller.is_ready());
        }
    }

    #[test]
    fn single_updates() {
        let bound = LossBasedControllerOptions {
            candidate_factors: vec![1.0],
            immediate_upper_bound_bitrate_balance: 10_000,
            ..short_options()
        };
        let without_acked = |append_acknowledged_rate_candidate| LossBasedControllerOptions {
            append_acknowledged_rate_candidate,
            lower_bound_by_acked_rate_factor: 0.0,
            ..short_options()
        };
        let without_delay_based = LossBasedControllerOptions {
            append_delay_based_estimate_candidate: false,
            ..short_options()
        };

        // (options, initial and acknowledged bitrates, packets, delay based estimate, expected)
        for (options, initial, acked, packets, delay_based, expected) in [
            (
                short_options(),
                600_000,
                Some(100_000),
                lost_results(0, 2),
                5_000_000,
                100_000,
            ),
            (
                short_options(),
                600_000,
                None,
                results(0, 2, 0),
                400_000,
                400_000,
            ),
            (
                bound,
                500_000,
                Some(100_000),
                results(0, 10, 1),
                BITRATE_INFINITE,
                200_000,
            ),
            (
                without_acked(false),
                600_000,
                Some(1_000_000),
                results(0, 2, 0),
                BITRATE_INFINITE,
                612_000,
            ),
            (
                without_delay_based,
                600_000,
                None,
                results(0, 2, 0),
                1_000_000,
                612_000,
            ),
            (
                short_options(),
                600_000,
                None,
                results(0, 2, 0),
                1_000_000,
                1_000_000,
            ),
        ] {
            let mut controller = controller(options, initial, acked);

            controller.set_bitrate_limits(10_000, 1_000_000_000);

            let (bitrate, state) = update(&mut controller, &packets, delay_based);

            assert_eq!(bitrate, expected);
            // It was limited by the upper bound.
            assert!(expected != 200_000 || state == Decreasing);
        }

        // The acknowledged bitrate is a candidate.
        let mut controller = controller(without_acked(true), 600_000, Some(1_000_000));

        assert!(update(&mut controller, &results(0, 2, 0), BITRATE_INFINITE).0 > 612_000);
    }

    #[test]
    fn everything_is_lost() {
        let mut controller = super::tests::controller(short_options(), 600_000, None);
        let (bitrate, state) = update(&mut controller, &results(0, 2, 2), BITRATE_INFINITE);

        assert!(bitrate < 600_000);
        assert_eq!(state, Decreasing);

        let mut controller = super::tests::controller(short_options(), 600_000, Some(500_000));

        assert!(update(&mut controller, &results(0, 2, 2), BITRATE_INFINITE).0 >= 500_000);
    }

    #[test]
    fn limits() {
        let mut controller = controller(short_options(), 600_000, None);

        controller.set_bitrate_limits(0, 700_000);

        for i in 0..10 {
            let packets = results(i * 2 * DURATION_US, 2, 0);

            assert!(update(&mut controller, &packets, BITRATE_INFINITE).0 <= 700_000);
        }
    }

    #[test]
    fn application_limited_region() {
        // The acknowledged bitrate is ignored.
        let mut controller = super::tests::controller(short_options(), 600_000, Some(100_000));

        controller.set_bitrate_limits(10_000, 1_000_000_000);
        controller.update_bitrate_estimate(&lost_results(0, 2), 5_000_000, true);
        assert!((100_001..600_000).contains(&controller.result().bitrate));

        for (not_use_acked_rate_in_alr, is_ignored) in [(true, true), (false, false)] {
            let mut controller = super::tests::controller(
                LossBasedControllerOptions {
                    lower_bound_by_acked_rate_factor: 0.0,
                    not_use_acked_rate_in_alr,
                    ..short_options()
                },
                600_000,
                Some(1_000_000),
            );

            controller.update_bitrate_estimate(&results(0, 2, 0), BITRATE_INFINITE, true);
            assert_eq!(controller.result().bitrate == 612_000, is_ignored);
            assert!(controller.result().bitrate >= 612_000);
        }

        // It grows slowly from the bound due to losses.
        let mut controller = super::tests::controller(
            LossBasedControllerOptions {
                append_upper_bound_candidate_in_alr: true,
                ..short_options()
            },
            1_000_000,
            Some(150_000),
        );

        controller.update_bitrate_estimate(&results(0, 2, 1), BITRATE_INFINITE, true);

        let after_loss = controller.result();

        assert_eq!(after_loss.state, Decreasing);

        for i in 1..=3 {
            let packets = results(i * DURATION_US, 2, 0);

            controller.update_bitrate_estimate(&packets, BITRATE_INFINITE, true);
        }

        assert!(controller.result().bitrate < 2 * after_loss.bitrate);
    }

    /// Feeds good feedback until the given state is reached, and returns the bitrate.
    fn recover(
        controller: &mut LossBasedController,
        state: LossBasedState,
        first: i64,
        delay_based_estimate: i64,
    ) -> i64 {
        (first..100)
            .map(|i| {
                update(
                    controller,
                    &results(i * DURATION_US, 2, 0),
                    delay_based_estimate,
                )
            })
            .find(|result| result.1 == state)
            .unwrap()
            .0
    }

    #[test]
    fn recovery() {
        // By the hold factor.
        let mut controller = super::tests::controller(short_options(), 600_000, Some(100_000));
        let (bitrate, _) = update(&mut controller, &lost_results(0, 2), 5_000_000);

        assert_eq!(
            recover(&mut controller, Increasing, 2, 5_000_000),
            (bitrate as f64 * 1.2).round() as i64
        );

        // The acknowledged bitrate limits it.
        let mut controller = super::tests::controller(
            LossBasedControllerOptions {
                bitrate_rampup_upper_bound_factor: 1.2,
                loss_threshold_of_high_bitrate_preference: 0.99,
                immediate_upper_bound_bitrate_balance: 10_000_000,
                ..short_options()
            },
            600_000,
            Some(300_000),
        );
        let (bitrate, state) = update(&mut controller, &lost_results(0, 2), 5_000_000);

        assert_eq!(state, Decreasing);
        assert!(bitrate < 600_000);
        controller.set_acknowledged_bitrate(bitrate / 2);
        assert_eq!(
            recover(&mut controller, Increasing, 1, 5_000_000),
            bitrate + 1
        );

        // Up to the maximum.
        let mut controller = LossBasedController::new(short_options());

        controller.set_bitrate_limits(10_000, 1_000_000);
        assert_eq!(
            update(&mut controller, &results(0, 2, 0), 2_000_000),
            (1_000_000, DelayBasedEstimate)
        );

        let (bitrate, state) = update(&mut controller, &results(DURATION_US, 2, 1), 2_000_000);

        assert_eq!(state, Decreasing);
        assert!(bitrate < 1_000_000);
        assert_eq!(
            recover(&mut controller, DelayBasedEstimate, 2, 2_000_000),
            1_000_000
        );
    }

    #[test]
    fn spikes() {
        let options = LossBasedControllerOptions {
            observation_window_size: 5,
            ..Default::default()
        };
        let mut controller = controller(options, 500_000, None);

        for i in 0..5 {
            update(&mut controller, &results(i * DURATION_US, 2, 0), 500_000);
        }

        let mut jump = controller.clone();

        // A single lossy observation is ignored, but not the second one.
        update(&mut controller, &lost_results(5 * DURATION_US, 2), 500_000);
        assert_eq!(
            update(&mut controller, &results(6 * DURATION_US, 2, 0), 500_000),
            (500_000, DelayBasedEstimate)
        );

        let (bitrate, state) = update(&mut controller, &lost_results(7 * DURATION_US, 2), 500_000);

        assert_eq!(state, Decreasing);
        assert!(bitrate < 500_000);

        // The sending rate explains the losses.
        let (bitrate, state) = update(&mut jump, &lost_results(5 * DURATION_US, 5), 500_000);

        assert_eq!(state, Decreasing);
        assert!(bitrate <= 500_000);
    }

    #[test]
    fn losses_versus_inherent_loss() {
        let with_threshold = |threshold, guard| LossBasedControllerOptions {
            loss_threshold_of_high_bitrate_preference: threshold,
            not_increase_if_inherent_loss_less_than_average_loss: guard,
            ..short_options()
        };
        let with_factor = |guard| LossBasedControllerOptions {
            candidate_factors: vec![1.2],
            not_increase_if_inherent_loss_less_than_average_loss: guard,
            ..short_options()
        };

        for (options, delay_based, expected) in [
            (with_threshold(0.2, false), 5_000_000, 600_001..i64::MAX),
            (with_threshold(0.05, true), 5_000_000, 0..600_000),
            (with_factor(true), BITRATE_INFINITE, 600_000..600_001),
            (with_factor(false), BITRATE_INFINITE, 720_000..720_001),
        ] {
            let mut controller = controller(options, 600_000, None);

            for i in 0..2 {
                update(
                    &mut controller,
                    &results(i * DURATION_US, 10, 1),
                    delay_based,
                );
            }

            assert!(
                expected.contains(&controller.result().bitrate),
                "{expected:?}"
            );
        }
    }

    #[test]
    fn delayed_increase_window() {
        let options = LossBasedControllerOptions {
            min_num_observations: 1,
            ..Default::default()
        };
        let mut controller = controller(options, 600_000, Some(300_000));

        update(&mut controller, &results(0, 2, 0), 5_000_000);
        controller.set_acknowledged_bitrate(5_000_000);

        let mut other = controller.clone();
        let (bitrate, _) = update(&mut controller, &results(298_000, 2, 1), 5_000_000);

        assert_eq!(
            update(&mut controller, &results(299_000, 2, 0), 5_000_000).0,
            bitrate
        );

        let (bitrate, _) = update(&mut other, &results(299_000, 2, 0), 5_000_000);

        assert!(update(&mut other, &results(301_000, 2, 0), 5_000_000).0 >= bitrate);
    }

    #[test]
    fn highest_of_equal_candidates() {
        let mut controller = controller(short_options(), 1_000_000, None);

        update(&mut controller, &results(0, 2, 0), 1_000_000);
        assert_eq!(
            update(&mut controller, &results(DURATION_US, 2, 0), 1_020_008).0,
            1_020_008
        );
    }

    #[test]
    fn lost_packet_is_received_later() {
        let mut controller = controller(short_options(), 2_500_000, None);
        let mut first = [true, false, true].map(|received| packet(0, PACKET_SIZE, received));
        let mut second = [0, DURATION_US, 0].map(|at_us| packet(at_us, PACKET_SIZE, true));

        for (idx, packet) in first.iter_mut().enumerate() {
            packet.sent_packet.sequence_number = idx as i64 + 1;
        }

        for (packet, sequence_number) in second.iter_mut().zip([2, 4, 5]) {
            packet.sent_packet.sequence_number = sequence_number;
        }

        update(&mut controller, &first, 2_500_000);
        assert_eq!(update(&mut controller, &second, 2_500_000).0, 2_500_000);
    }

    #[test]
    fn holds() {
        // Never below the acknowledged bitrate.
        let options = LossBasedControllerOptions {
            hold_duration_factor: 10.0,
            ..short_options()
        };
        let mut controller = super::tests::controller(options, 2_500_000, None);

        assert_eq!(
            update(&mut controller, &results(0, 2, 1), BITRATE_INFINITE).1,
            Decreasing
        );
        controller.set_acknowledged_bitrate(1_000_000);
        assert_eq!(
            update(
                &mut controller,
                &results(DURATION_US, 2, 1),
                BITRATE_INFINITE
            ),
            (1_000_000, Decreasing)
        );

        // They end once the delay based estimate rules.
        let mut controller = super::tests::controller(short_options(), 2_500_000, None);
        let (bitrate, state) = update(&mut controller, &results(0, 2, 1), BITRATE_INFINITE);

        assert_eq!(state, Decreasing);

        for i in 1..=2 {
            update(
                &mut controller,
                &results(i * DURATION_US, 2, 0),
                bitrate + 10_000,
            );
        }

        assert_eq!(
            controller.result(),
            LossBasedResult {
                bitrate: bitrate + 10_000,
                state: DelayBasedEstimate
            }
        );
    }

    #[test]
    fn bounds() {
        let options = LossBasedControllerOptions {
            min_num_observations: 1,
            ..Default::default()
        };
        let mut controller = super::tests::controller(options.clone(), 600_000, None);

        assert!(update(&mut controller, &results(0, 2, 0), BITRATE_INFINITE).0 > 600_000);
        assert_eq!(
            update(&mut controller, &results(2 * DURATION_US, 2, 0), 500_000).0,
            500_000
        );

        // Strong overuse.
        let mut controller = super::tests::controller(options, 600_000, Some(300_000));

        update(&mut controller, &results(0, 2, 1), BITRATE_INFINITE);
        assert!(
            update(
                &mut controller,
                &lost_results(2 * DURATION_US, 2),
                BITRATE_INFINITE
            )
            .0 <= 300_000
        );

        // The acknowledged bitrate makes it increase.
        let mut controller = super::tests::controller(
            LossBasedControllerOptions {
                candidate_factors: vec![1.0],
                lower_bound_by_acked_rate_factor: 10.0,
                ..short_options()
            },
            500_000,
            Some(1000),
        );

        controller.set_bitrate_limits(10_000, 1_000_000_000);
        assert_eq!(
            update(&mut controller, &results(0, 2, 1), BITRATE_INFINITE).1,
            Decreasing
        );
        controller.set_acknowledged_bitrate(200_000);
        assert_eq!(
            update(
                &mut controller,
                &results(2 * DURATION_US, 2, 1),
                BITRATE_INFINITE
            ),
            (2_000_000, Increasing)
        );

        // The estimate is reduced to its bounds or not.
        for (bound_best_candidate, expected) in [(true, 510_000), (false, 624_240)] {
            let mut controller = super::tests::controller(
                LossBasedControllerOptions {
                    bound_best_candidate,
                    ..short_options()
                },
                600_000,
                None,
            );

            assert_eq!(
                update(&mut controller, &results(0, 2, 0), 500_000).0,
                500_000
            );
            assert_eq!(
                update(
                    &mut controller,
                    &results(DURATION_US, 2, 0),
                    BITRATE_INFINITE
                )
                .0,
                expected
            );
        }
    }

    #[test]
    fn losses_in_bytes_or_packets() {
        // The lost packet is tiny.
        let packets = [packet(0, PACKET_SIZE, true), packet(DURATION_US, 50, false)];
        let bitrates = [true, false].map(|use_byte_loss_rate| {
            let mut controller = controller(
                LossBasedControllerOptions {
                    use_byte_loss_rate,
                    ..short_options()
                },
                600_000,
                None,
            );

            update(&mut controller, &packets, BITRATE_INFINITE).0
        });

        assert!(bitrates[0] > bitrates[1]);
    }

    #[test]
    fn rampup_acceleration() {
        let bitrates = [0.0, 0.2].map(|rampup_acceleration_max_factor| {
            let mut controller = controller(
                LossBasedControllerOptions {
                    candidate_factors: vec![1.5],
                    rampup_acceleration_max_factor,
                    append_acknowledged_rate_candidate: false,
                    append_delay_based_estimate_candidate: false,
                    lower_bound_by_acked_rate_factor: 0.0,
                    ..short_options()
                },
                600_000,
                None,
            );

            update(&mut controller, &results(0, 2, 0), 5_000_000);
            controller.set_acknowledged_bitrate(5_000_000);
            update(&mut controller, &results(400_000, 2, 0), 5_000_000).0
        });

        assert_eq!(bitrates[0], 1_170_000);
        assert!(bitrates[1] > bitrates[0]);
    }
}
