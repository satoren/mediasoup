//! Target bitrate and all limits that apply to it.
//!
//! Port of `SendSideBandwidthEstimation` of libwebrtc.

use super::loss_based_controller::{LossBasedController, LossBasedState};
use super::types::{apply_bitrate_factor, PacketResult, BITRATE_INFINITE};
use crate::rtc::consts::{BWE_MAX_BITRATE, BWE_MIN_BITRATE};
use std::collections::VecDeque;

/// How far back the lowest target is taken when increasing.
const BWE_INCREASE_INTERVAL_US: i64 = 1_000_000;
/// Minimum time between decreases due to losses, besides the RTT.
const BWE_DECREASE_INTERVAL_US: i64 = 300_000;
/// Time since the first loss report in which the target just follows its limits.
const START_PHASE_US: i64 = 2_000_000;
/// Packets that a loss report must cover.
const LIMIT_NUM_PACKETS: i64 = 20;
const MAX_LOSS_REPORT_AGE_US: i64 = 6_000_000;

#[derive(Debug, Clone, Copy)]
pub(crate) struct TargetRateControllerOptions {
    /// Loss below which the bitrate increases, and above which it decreases.
    pub(crate) low_loss_threshold: f64,
    pub(crate) high_loss_threshold: f64,
    /// Bitrate below which losses are ignored.
    pub(crate) bitrate_threshold: i64,
    /// Whether the limit of the receiver affects how the target changes, rather than just limiting
    /// the reported value.
    pub(crate) disable_receiver_limit_caps_only: bool,
    /// RTT above which the bitrate is reduced, and how much and how often.
    pub(crate) max_rtt_us: i64,
    pub(crate) rtt_backoff_drop_fraction: f64,
    pub(crate) rtt_backoff_drop_interval_us: i64,
    pub(crate) rtt_backoff_bitrate_floor: i64,
}

impl Default for TargetRateControllerOptions {
    fn default() -> Self {
        Self {
            low_loss_threshold: 0.02,
            high_loss_threshold: 0.1,
            bitrate_threshold: 0,
            disable_receiver_limit_caps_only: false,
            max_rtt_us: 3_000_000,
            rtt_backoff_drop_fraction: 0.8,
            rtt_backoff_drop_interval_us: 1_000_000,
            rtt_backoff_bitrate_floor: 5000,
        }
    }
}

/// RTT measured with transport feedback.
#[derive(Debug, Clone, Copy, Default)]
struct RttBackoff {
    last_propagation_rtt_at_us: Option<i64>,
    last_packet_sent_us: Option<i64>,
    last_propagation_rtt_us: i64,
}

impl RttBackoff {
    /// It grows if packets are sent without getting feedback.
    fn corrected_rtt_us(&self) -> i64 {
        let correction_us = match (self.last_packet_sent_us, self.last_propagation_rtt_at_us) {
            (Some(sent_us), Some(rtt_at_us)) => (sent_us - rtt_at_us).max(0),
            _ => 0,
        };

        correction_us + self.last_propagation_rtt_us
    }
}

/// Until the loss based controller is ready, the target depends on the reported losses: it increases
/// if they are low and decreases if they are high.
#[derive(Debug, Clone)]
pub(crate) struct TargetRateController {
    options: TargetRateControllerOptions,
    loss_based_controller: LossBasedController,
    loss_based_state: LossBasedState,
    rtt_backoff: RttBackoff,
    /// Sliding window minimum of the targets of the last second, along with their times.
    min_bitrate_history: VecDeque<(i64, i64)>,
    /// Accumulated until they cover enough packets.
    lost_packets_since_last_loss_update: i64,
    expected_packets_since_last_loss_update: i64,
    current_target: i64,
    min_bitrate_configured: i64,
    max_bitrate_configured: i64,
    first_loss_report_us: Option<i64>,
    last_loss_report_us: Option<i64>,
    last_decrease_us: Option<i64>,
    has_decreased_since_last_fraction_loss: bool,
    last_fraction_lost: u8,
    last_rtt_us: i64,
    receiver_limit: i64,
    delay_based_limit: i64,
}

impl Default for TargetRateController {
    fn default() -> Self {
        Self::new(TargetRateControllerOptions::default())
    }
}

impl TargetRateController {
    pub(crate) fn new(options: TargetRateControllerOptions) -> Self {
        let mut controller = Self {
            options,
            loss_based_controller: LossBasedController::default(),
            loss_based_state: LossBasedState::DelayBasedEstimate,
            rtt_backoff: RttBackoff::default(),
            min_bitrate_history: VecDeque::new(),
            lost_packets_since_last_loss_update: 0,
            expected_packets_since_last_loss_update: 0,
            current_target: 0,
            min_bitrate_configured: BWE_MIN_BITRATE,
            max_bitrate_configured: BWE_MAX_BITRATE,
            first_loss_report_us: None,
            last_loss_report_us: None,
            last_decrease_us: None,
            has_decreased_since_last_fraction_loss: false,
            last_fraction_lost: 0,
            last_rtt_us: 0,
            receiver_limit: BITRATE_INFINITE,
            delay_based_limit: BITRATE_INFINITE,
        };

        controller
            .loss_based_controller
            .set_bitrate_limits(BWE_MIN_BITRATE, BWE_MAX_BITRATE);

        controller
    }

    /// Target bitrate within all limits.
    pub(crate) fn target_bitrate(&self) -> i64 {
        if self.options.disable_receiver_limit_caps_only {
            self.current_target
        } else {
            self.current_target.min(self.receiver_limit)
        }
        .max(self.min_bitrate_configured)
    }

    /// Limits that have nothing to do with how the link is.
    pub(crate) fn min_bitrate(&self) -> i64 {
        self.min_bitrate_configured
    }

    pub(crate) fn max_bitrate(&self) -> i64 {
        self.max_bitrate_configured.min(self.receiver_limit)
    }

    /// Last reported fraction of lost packets, in units of 1/256.
    pub(crate) fn fraction_lost(&self) -> u8 {
        self.last_fraction_lost
    }

    pub(crate) fn rtt_us(&self) -> i64 {
        self.last_rtt_us
    }

    /// Whether the RTT is so high that it means congestion.
    pub(crate) fn is_rtt_above_limit(&self) -> bool {
        self.rtt_backoff.corrected_rtt_us() > self.options.max_rtt_us
    }

    /// Forgets everything about the network, including the limits set by the application.
    #[cfg(test)]
    pub(crate) fn on_route_change(&mut self) {
        self.lost_packets_since_last_loss_update = 0;
        self.expected_packets_since_last_loss_update = 0;
        self.current_target = 0;
        self.min_bitrate_configured = BWE_MIN_BITRATE;
        self.max_bitrate_configured = BWE_MAX_BITRATE;
        self.has_decreased_since_last_fraction_loss = false;
        self.last_fraction_lost = 0;
        self.last_rtt_us = 0;
        self.receiver_limit = BITRATE_INFINITE;
        self.delay_based_limit = BITRATE_INFINITE;
        self.first_loss_report_us = None;
        self.last_loss_report_us = None;
        self.last_decrease_us = None;

        if self.loss_based_controller.is_used_in_start_phase() {
            self.loss_based_controller.reset();
        }
    }

    /// A maximum of 0 or [`BITRATE_INFINITE`] means that there is no limit.
    pub(crate) fn set_bitrate_limits(&mut self, min_bitrate: i64, max_bitrate: i64) {
        self.min_bitrate_configured = min_bitrate.max(BWE_MIN_BITRATE);
        self.max_bitrate_configured = if max_bitrate > 0 && max_bitrate != BITRATE_INFINITE {
            max_bitrate.max(self.min_bitrate_configured)
        } else {
            BWE_MAX_BITRATE
        };
        self.loss_based_controller
            .set_bitrate_limits(self.min_bitrate_configured, self.max_bitrate_configured);
    }

    /// Forces the target, forgetting what could limit it.
    pub(crate) fn set_send_bitrate(&mut self, bitrate: i64) {
        self.delay_based_limit = BITRATE_INFINITE;
        self.set_target_bitrate(bitrate);
        self.min_bitrate_history.clear();
    }

    /// Limit of the delay based path. 0 means that there is no limit.
    pub(crate) fn set_delay_based_estimate(&mut self, bitrate: i64) {
        self.delay_based_limit = if bitrate == 0 {
            BITRATE_INFINITE
        } else {
            bitrate
        };
        self.apply_target_limits();
    }

    pub(crate) fn receiver_limit(&self) -> i64 {
        self.receiver_limit
    }

    /// Limit asked by the receiver by means of REMB. 0 means that there is no limit.
    pub(crate) fn set_receiver_estimate(&mut self, bitrate: i64) {
        self.receiver_limit = if bitrate == 0 {
            BITRATE_INFINITE
        } else {
            bitrate
        };
        self.apply_target_limits();
    }

    /// Losses since the previous Receiver Report.
    pub(crate) fn update_packets_lost(
        &mut self,
        lost_packets: i64,
        total_packets: i64,
        now_us: i64,
    ) {
        self.first_loss_report_us.get_or_insert(now_us);

        if total_packets <= 0 {
            return;
        }

        let expected_packets = self
            .expected_packets_since_last_loss_update
            .saturating_add(total_packets);
        let lost_packets = self
            .lost_packets_since_last_loss_update
            .saturating_add(lost_packets);

        if expected_packets < LIMIT_NUM_PACKETS {
            self.expected_packets_since_last_loss_update = expected_packets;
            self.lost_packets_since_last_loss_update = lost_packets;

            return;
        }

        self.has_decreased_since_last_fraction_loss = false;
        self.last_fraction_lost =
            (lost_packets.max(0).saturating_mul(256) / expected_packets).min(255) as u8;
        self.lost_packets_since_last_loss_update = 0;
        self.expected_packets_since_last_loss_update = 0;
        self.last_loss_report_us = Some(now_us);
        self.update(now_us);
    }

    pub(crate) fn update_rtt(&mut self, rtt_us: i64) {
        if rtt_us > 0 {
            self.last_rtt_us = rtt_us;
        }
    }

    /// RTT measured with transport feedback rather than with RTCP reports.
    pub(crate) fn update_propagation_rtt(&mut self, rtt_us: i64, now_us: i64) {
        self.rtt_backoff.last_propagation_rtt_at_us = Some(now_us);
        self.rtt_backoff.last_propagation_rtt_us = rtt_us;
    }

    /// A packet that will be reported by the feedback was sent.
    pub(crate) fn on_packet_sent(&mut self, sent_at_us: i64) {
        self.rtt_backoff.last_packet_sent_us = Some(sent_at_us);
    }

    /// To be called periodically, since the increase depends on the elapsed time.
    pub(crate) fn update(&mut self, now_us: i64) {
        let decreased_within = |last_decrease_us: Option<i64>, interval_us: i64| {
            last_decrease_us.is_some_and(|last_us| now_us - last_us < interval_us)
        };

        if self.is_rtt_above_limit() {
            if self.current_target > self.options.rtt_backoff_bitrate_floor
                && !decreased_within(
                    self.last_decrease_us,
                    self.options.rtt_backoff_drop_interval_us,
                )
            {
                self.last_decrease_us = Some(now_us);
                self.set_target_bitrate(
                    apply_bitrate_factor(
                        self.current_target,
                        self.options.rtt_backoff_drop_fraction,
                    )
                    .max(self.options.rtt_backoff_bitrate_floor),
                );
            } else {
                self.apply_target_limits();
            }

            return;
        }

        // Trust the limits at the beginning if there are no losses, so that the initial probing can
        // raise the target.
        if self.last_fraction_lost == 0
            && self.is_in_start_phase(now_us)
            && !self.loss_based_controller.is_ready_to_use_in_start_phase()
        {
            let bitrate = [self.receiver_limit, self.delay_based_limit]
                .into_iter()
                .filter(|limit| *limit != BITRATE_INFINITE)
                .fold(self.current_target, i64::max);

            if bitrate != self.current_target {
                self.min_bitrate_history.clear();
                self.min_bitrate_history
                    .push_back((now_us, self.current_target));
                self.set_target_bitrate(bitrate);

                return;
            }
        }

        let lowest_bitrate = self.update_min_bitrate_history(now_us);

        if let Some(result) = self.loss_based_controller.ready_result() {
            self.loss_based_state = result.state;
            self.set_target_bitrate(result.bitrate);

            return;
        }

        if self
            .last_loss_report_us
            .is_some_and(|last_us| now_us - last_us < MAX_LOSS_REPORT_AGE_US)
        {
            let loss = f64::from(self.last_fraction_lost) / 256.0;

            if self.current_target < self.options.bitrate_threshold
                || loss <= self.options.low_loss_threshold
            {
                // The additional 1 kbps avoids getting stuck at low bitrates.
                self.set_target_bitrate(
                    apply_bitrate_factor(lowest_bitrate, 1.08).saturating_add(1000),
                );

                return;
            }

            if self.current_target > self.options.bitrate_threshold
                && loss > self.options.high_loss_threshold
                && !self.has_decreased_since_last_fraction_loss
                && !decreased_within(
                    self.last_decrease_us,
                    BWE_DECREASE_INTERVAL_US + self.last_rtt_us,
                )
            {
                self.last_decrease_us = Some(now_us);
                self.has_decreased_since_last_fraction_loss = true;
                // target * (1 - 0.5 * loss)
                self.set_target_bitrate(
                    (self.current_target as f64
                        * f64::from(512 - i32::from(self.last_fraction_lost))
                        / 512.0) as i64,
                );

                return;
            }
        }

        self.apply_target_limits();
    }

    /// `None` if unknown, and then the last one is kept.
    pub(crate) fn set_acknowledged_bitrate(&mut self, bitrate: Option<i64>) {
        if let Some(bitrate) = bitrate {
            self.loss_based_controller.set_acknowledged_bitrate(bitrate);
        }
    }

    /// Previous losses do not describe the link anymore. The target does not change.
    pub(crate) fn forget_losses(&mut self) {
        self.loss_based_controller.forget_observations();
        self.loss_based_state = LossBasedState::DelayBasedEstimate;
        self.lost_packets_since_last_loss_update = 0;
        self.expected_packets_since_last_loss_update = 0;
        self.last_fraction_lost = 0;
        self.last_loss_report_us = None;
    }

    /// Results of a feedback packet, including lost packets.
    pub(crate) fn update_loss_based_controller(
        &mut self,
        packets: &[PacketResult],
        in_alr: bool,
        now_us: i64,
    ) {
        // NOTE: Losses get old as others are reported rather than over time. If the estimate is so low
        // that nothing but a probe is sent from time to time, the losses that lowered it would prevail over
        // the results of the probes for more than one minute.
        if self
            .loss_based_controller
            .are_observations_outdated(packets)
        {
            self.forget_losses();
        }

        self.loss_based_controller
            .update_bitrate_estimate(packets, self.delay_based_limit, in_alr);
        self.update(now_us);
    }

    pub(crate) fn loss_based_state(&self) -> LossBasedState {
        self.loss_based_state
    }

    fn is_in_start_phase(&self, now_us: i64) -> bool {
        self.first_loss_report_us
            .is_none_or(|first_us| now_us - first_us < START_PHASE_US)
    }

    /// Returns the lowest target in the last second.
    fn update_min_bitrate_history(&mut self, now_us: i64) -> i64 {
        // The window ends one millisecond earlier so that a target that was just raised does not
        // delay the increase.
        while self
            .min_bitrate_history
            .front()
            .is_some_and(|(at_us, _)| now_us - at_us + 1000 > BWE_INCREASE_INTERVAL_US)
        {
            self.min_bitrate_history.pop_front();
        }

        while self
            .min_bitrate_history
            .back()
            .is_some_and(|(_, bitrate)| self.current_target <= *bitrate)
        {
            self.min_bitrate_history.pop_back();
        }

        self.min_bitrate_history
            .push_back((now_us, self.current_target));

        self.min_bitrate_history
            .front()
            .map_or(self.current_target, |(_, bitrate)| *bitrate)
    }

    fn set_target_bitrate(&mut self, bitrate: i64) {
        let mut upper_limit = self.delay_based_limit.min(self.max_bitrate_configured);

        if self.options.disable_receiver_limit_caps_only {
            upper_limit = upper_limit.min(self.receiver_limit);
        }

        self.current_target = bitrate.min(upper_limit).max(self.min_bitrate_configured);
    }

    fn apply_target_limits(&mut self) {
        self.set_target_bitrate(self.current_target);
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::SentPacket;
    use super::*;

    const NOW_US: i64 = 123_456_000;

    fn controller(min_bitrate: i64, max_bitrate: i64, bitrate: i64) -> TargetRateController {
        let mut controller = TargetRateController::default();

        controller.set_bitrate_limits(min_bitrate, max_bitrate);
        controller.set_send_bitrate(bitrate);

        controller
    }

    #[test]
    fn only_the_first_limit_applies_immediately() {
        let set_limit: [fn(&mut TargetRateController, i64); 2] = [
            TargetRateController::set_receiver_estimate,
            TargetRateController::set_delay_based_estimate,
        ];

        for set_limit in set_limit {
            let mut controller = controller(100_000, 1_500_000, 200_000);

            controller.update_packets_lost(0, 1, NOW_US);
            controller.update_rtt(50_000);
            set_limit(&mut controller, 1_000_000);
            controller.update(NOW_US);
            assert_eq!(controller.target_bitrate(), 1_000_000);

            set_limit(&mut controller, 1_500_000);
            controller.update(NOW_US + 2_001_000);
            assert_eq!(controller.target_bitrate(), 1_000_000);
        }
    }

    #[test]
    fn decrease_is_not_repeated_for_the_same_losses() {
        let mut controller = controller(100_000, 1_500_000, 1_000_000);

        assert_eq!((controller.fraction_lost(), controller.rtt_us()), (0, 0));
        controller.update_packets_lost(50, 100, NOW_US);
        controller.update_rtt(50_000);
        controller.update(NOW_US + 1_000_000);
        assert_eq!(controller.target_bitrate(), 750_000);
        controller.update(NOW_US + 2_000_000);
        assert_eq!(controller.target_bitrate(), 750_000);
        assert_eq!(
            (controller.fraction_lost(), controller.rtt_us()),
            (128, 50_000)
        );
    }

    #[test]
    fn send_bitrate_overrides_the_delay_based_limit() {
        let mut controller = controller(10_000, 10_000_000, 300_000);

        controller.set_delay_based_estimate(350_000);
        controller.update(NOW_US);
        assert!((300_000..=350_000).contains(&controller.target_bitrate()));
        controller.set_send_bitrate(2_500_000);
        assert_eq!(controller.target_bitrate(), 2_500_000);

        controller.on_route_change();
        assert_eq!(controller.target_bitrate(), BWE_MIN_BITRATE);
    }

    #[test]
    fn wrong_losses() {
        let mut controller = controller(100_000, 1_500_000, 1_000_000);

        controller.update_packets_lost(-1, 100, NOW_US);
        assert_eq!(controller.fraction_lost(), 0);
        controller.update_packets_lost(i64::MIN, 1, NOW_US);
        controller.update_packets_lost(-1, i64::MAX, NOW_US);
        controller.update_packets_lost(i64::MAX, 20, NOW_US);
        assert_eq!(controller.fraction_lost(), 255);
    }

    #[test]
    fn rtt_backoff() {
        let mut controller = controller(10_000, 10_000_000, 300_000);

        controller.update_propagation_rtt(1_000_000, NOW_US);
        assert!(!controller.is_rtt_above_limit());
        controller.update_propagation_rtt(5_000_000, NOW_US);
        assert!(controller.is_rtt_above_limit());

        for (elapsed_us, bitrate) in [(0, 240_000), (500_000, 240_000), (1_000_000, 192_000)] {
            controller.update(NOW_US + elapsed_us);
            assert_eq!(controller.target_bitrate(), bitrate);
        }

        // Without feedback.
        controller.update_propagation_rtt(1_000_000, NOW_US);
        controller.on_packet_sent(NOW_US + 2_000_001);
        assert!(controller.is_rtt_above_limit());

        let mut controller = TargetRateController::new(TargetRateControllerOptions {
            max_rtt_us: i64::MAX,
            ..Default::default()
        });

        controller.update_propagation_rtt(5_000_000, NOW_US);
        assert!(!controller.is_rtt_above_limit());
    }

    #[test]
    fn increase_without_losses() {
        let mut controller = controller(10_000, 10_000_000, 300_000);

        controller.update_packets_lost(0, 100, NOW_US);
        assert_eq!(controller.target_bitrate(), 325_000);
        controller.update(NOW_US + 2_001_000);
        assert_eq!(controller.target_bitrate(), 352_000);
    }

    #[test]
    fn loss_based_controller_rules_once_it_is_ready() {
        let mut controller = controller(10_000, 10_000_000, 600_000);

        controller.set_delay_based_estimate(600_000);

        for i in 0..3 {
            let now_us = NOW_US + i * 500_000;
            let packets = [0, 1].map(|idx| PacketResult {
                sent_packet: SentPacket {
                    sequence_number: i * 2 + idx,
                    send_time_us: now_us + idx * 250_000,
                    size: 15_000,
                    ..Default::default()
                },
                ..Default::default()
            });

            controller.update_loss_based_controller(&packets, false, now_us);

            if i < 2 {
                assert_eq!(
                    controller.loss_based_state(),
                    LossBasedState::DelayBasedEstimate
                );
                assert_eq!(controller.target_bitrate(), 600_000);
            }
        }

        assert_eq!(controller.loss_based_state(), LossBasedState::Decreasing);
        assert!(controller.target_bitrate() < 600_000);
    }
}
