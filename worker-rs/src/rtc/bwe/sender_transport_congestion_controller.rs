//! Congestion control of what a transport sends.

use super::alr_detector::AlrDetector;
use super::delay_based_bwe::DelayBasedBwe;
use super::feedback_adapter::FeedbackAdapter;
use super::loss_based_controller::LossBasedState;
use super::probe_bitrate_estimator::ProbeBitrateEstimator;
use super::probe_controller::{BandwidthLimitedCause, ProbeController, ProbeControllerOptions};
use super::probe_packet_generator::ProbePacket;
use super::probing_scheduler::ProbingScheduler;
use super::robust_throughput_estimator::RobustThroughputEstimator;
use super::send_packet_history::SendPacketHistory;
use super::target_rate_controller::TargetRateController;
use super::types::{apply_bitrate_factor, BandwidthUsage, ProbeClusterConfig};
use crate::logger::ms_warn_tag;
use crate::rtc::consts::BWE_MIN_BITRATE;
use crate::rtc::rtcp::TransportWideCc;
use crate::utils::time;
use std::collections::VecDeque;

const MS_CLASS: &str = "RTC::BWE::SenderTransportCongestionController";

/// How often everything that depends on the elapsed time is run.
const PROCESS_INTERVAL_US: i64 = 100_000;
/// Time without sending anything after which the measures of the link are outdated.
const MEASURES_TIMEOUT_US: i64 = 2_000_000;
/// A probe cannot reduce the estimate below this fraction of the throughput.
const PROBE_DROP_THROUGHPUT_FRACTION: f64 = 0.85;

#[derive(Debug, Clone, Copy)]
pub(crate) struct SenderTransportCongestionControllerOptions {
    /// It only matters until something is measured.
    pub(crate) start_bitrate: i64,
    pub(crate) min_bitrate: i64,
    /// [`super::types::BITRATE_INFINITE`] if there is no limit.
    pub(crate) max_bitrate: i64,
}

/// Values of the header extensions of a packet about to be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PacketToBeSent {
    /// Value of abs-send-time, if the packet has it. `None` in audio packets since REMB estimators
    /// ignore them.
    pub(crate) abs_send_time: Option<u32>,
    /// Its lowest 16 bits are the transport wide sequence number. It must be given back once the
    /// packet is sent. `None` if the remote endpoint cannot report about the packet.
    pub(crate) sequence_number: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SenderTransportCongestionControllerEvent {
    /// New available bitrate. It is also notified if something else that matters has changed.
    TargetBitrate(i64),
    /// A probe packet must be sent. `extensions` are its values for the header extensions besides
    /// MID, and [`SenderTransportCongestionController::on_packet_sent()`] must be called.
    SendProbePacket {
        packet: ProbePacket,
        extensions: PacketToBeSent,
    },
}

/// What was last notified, along with its causes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Notified {
    target_bitrate: i64,
    fraction_lost: u8,
    rtt_us: i64,
    loss_based_state: LossBasedState,
    is_bandwidth_limited: bool,
}

/// It takes what is sent and what the remote endpoint reports about it, and it gives the target
/// bitrate and the probe packets.
///
/// The stream of the probe packets (SSRC [`BWE_PROBE_RTP_SSRC`]) must be managed by the owner, in
/// order to send its Sender Reports and to get losses and RTT out of its report blocks.
///
/// [`BWE_PROBE_RTP_SSRC`]: crate::rtc::consts::BWE_PROBE_RTP_SSRC
#[derive(Debug)]
pub(crate) struct SenderTransportCongestionController {
    send_packet_history: SendPacketHistory,
    feedback_adapter: FeedbackAdapter,
    delay_based_bwe: DelayBasedBwe,
    acknowledged_bitrate_estimator: RobustThroughputEstimator,
    target_rate_controller: TargetRateController,
    alr_detector: AlrDetector,
    probe_controller: ProbeController,
    probe_bitrate_estimator: ProbeBitrateEstimator,
    probing_scheduler: ProbingScheduler,
    /// Bytes that every packet takes in the network besides its length.
    packet_overhead: usize,
    enable_probing: bool,
    transport_cc_feedback_supported: bool,
    first_packet_sent: bool,
    last_sent_us: Option<i64>,
    first_transport_feedback_received: bool,
    previously_in_alr: bool,
    last_notified: Option<Notified>,
    next_process_us: i64,
    events: VecDeque<SenderTransportCongestionControllerEvent>,
}

impl SenderTransportCongestionController {
    pub(crate) fn new(options: SenderTransportCongestionControllerOptions, now_us: i64) -> Self {
        let mut controller = Self {
            send_packet_history: SendPacketHistory::default(),
            feedback_adapter: FeedbackAdapter::default(),
            delay_based_bwe: DelayBasedBwe::default(),
            acknowledged_bitrate_estimator: RobustThroughputEstimator::default(),
            target_rate_controller: TargetRateController::default(),
            alr_detector: AlrDetector::default(),
            // An SFU cannot produce more media so usually it does not fill the link.
            probe_controller: ProbeController::new(ProbeControllerOptions {
                enable_periodic_alr_probing: true,
                ..Default::default()
            }),
            probe_bitrate_estimator: ProbeBitrateEstimator::default(),
            probing_scheduler: ProbingScheduler::default(),
            packet_overhead: 0,
            enable_probing: false,
            transport_cc_feedback_supported: false,
            first_packet_sent: false,
            last_sent_us: None,
            first_transport_feedback_received: false,
            previously_in_alr: false,
            last_notified: None,
            next_process_us: now_us + PROCESS_INTERVAL_US,
            events: VecDeque::new(),
        };

        controller.apply_bitrates(
            options.min_bitrate,
            Some(options.start_bitrate),
            options.max_bitrate,
            now_us,
        );

        controller
    }

    /// Whether the transport is able to send. The initial probing waits for it.
    pub(crate) fn set_network_available(&mut self, available: bool, now_us: i64) {
        let configs = self
            .probe_controller
            .on_network_availability(available, now_us);

        self.add_probe_clusters(&configs, now_us);
    }

    /// Whether probe packets may be sent, which needs a remote endpoint that reports about them.
    pub(crate) fn set_enable_probing(&mut self, enable: bool) {
        self.enable_probing = enable;

        if !enable {
            self.probing_scheduler.stop_probing();
        }
    }

    /// Whether the remote endpoint negotiated transport-cc.
    pub(crate) fn set_transport_cc_feedback_supported(&mut self, supported: bool) {
        self.transport_cc_feedback_supported = supported;
    }

    /// `len` is the length of the RTP packet, and `has_transport_wide_cc` tells whether it has that
    /// header extension.
    pub(crate) fn on_packet_to_be_sent(
        &mut self,
        len: usize,
        is_audio: bool,
        has_transport_wide_cc: bool,
        now_us: i64,
    ) -> PacketToBeSent {
        PacketToBeSent {
            abs_send_time: (!is_audio).then(|| time::us_to_abs_send_time(now_us)),
            sequence_number: (self.transport_cc_feedback_supported && has_transport_wide_cc).then(
                || {
                    self.send_packet_history
                        .add_packet(len + self.packet_overhead, None, now_us)
                },
            ),
        }
    }

    /// A packet has left. `sequence_number` was given by [`Self::on_packet_to_be_sent()`] and `len` is
    /// the length of the RTP packet.
    pub(crate) fn on_packet_sent(
        &mut self,
        sequence_number: Option<i64>,
        len: usize,
        sent_at_us: i64,
    ) {
        let Some(sequence_number) = sequence_number else {
            self.send_packet_history
                .process_sent_untracked_packet(len + self.packet_overhead);

            return;
        };
        let Some(packet) = self
            .send_packet_history
            .process_sent_packet(sequence_number, sent_at_us)
        else {
            return;
        };

        self.alr_detector
            .on_bytes_sent(packet.size as i64, sent_at_us);

        // Until there is feedback, the RTT is measured from the first packet.
        if !std::mem::replace(&mut self.first_packet_sent, true) {
            self.target_rate_controller
                .update_propagation_rtt(0, sent_at_us);
        }

        self.target_rate_controller.on_packet_sent(sent_at_us);
        self.last_sent_us = Some(sent_at_us);
    }

    pub(crate) fn handle_transport_wide_cc_feedback(
        &mut self,
        feedback: &TransportWideCc,
        received_at_us: i64,
    ) {
        let Some(feedback) =
            self.feedback_adapter
                .process(feedback, &mut self.send_packet_history, received_at_us)
        else {
            return;
        };
        let received_packets = feedback.received_packets();

        self.first_transport_feedback_received = true;

        // The lowest one, without the time that packets wait for the feedback to be sent.
        if let Some(last) = received_packets.last() {
            let propagation_rtt_us = received_packets
                .iter()
                .map(|packet| {
                    let pending_us = last.receive_time_us - packet.receive_time_us;

                    received_at_us - packet.sent_packet.send_time_us - pending_us
                })
                .min()
                .unwrap_or(0);

            self.target_rate_controller
                .update_propagation_rtt(propagation_rtt_us, received_at_us);
        }

        let alr_start_us = self.alr_detector.start_time_us();
        let in_alr = alr_start_us.is_some();

        if self.previously_in_alr && !in_alr {
            self.probe_controller.set_alr_ended_us(received_at_us);
        }

        self.previously_in_alr = in_alr;
        self.acknowledged_bitrate_estimator
            .handle_packets(&received_packets);

        let acknowledged_bitrate = self.acknowledged_bitrate_estimator.bitrate();

        self.target_rate_controller
            .set_acknowledged_bitrate(acknowledged_bitrate);

        for packet in &received_packets {
            self.probe_bitrate_estimator.handle_probe(packet);
        }

        let mut probe_bitrate = self.probe_bitrate_estimator.take_last_estimated_bitrate();

        // A probe far below what is acknowledged does not measure the link.
        if let (Some(probe_bitrate), Some(acknowledged_bitrate)) =
            (&mut probe_bitrate, acknowledged_bitrate)
        {
            let limit = apply_bitrate_factor(acknowledged_bitrate, PROBE_DROP_THROUGHPUT_FRACTION)
                .min(self.delay_based_bwe.last_reported_estimate());

            *probe_bitrate = (*probe_bitrate).max(limit);
        }

        let result = self.delay_based_bwe.handle_feedback(
            &received_packets,
            received_at_us,
            acknowledged_bitrate,
            probe_bitrate,
            /*network_estimate*/ None,
            in_alr,
        );

        if let Some(target_bitrate) = result.target_bitrate {
            // NOTE: It must be done before since it clears the delay based estimate.
            if result.probe {
                self.target_rate_controller.set_send_bitrate(target_bitrate);
            }

            self.target_rate_controller
                .set_delay_based_estimate(target_bitrate);
        }

        self.target_rate_controller.update_loss_based_controller(
            &feedback.packets,
            in_alr,
            received_at_us,
        );

        if result.target_bitrate.is_some() {
            self.may_notify_target_bitrate(received_at_us);
        }

        if result.recovered_from_overuse {
            self.probe_controller.set_alr_start_us(alr_start_us);

            let configs = self.probe_controller.request_probe(received_at_us);

            self.add_probe_clusters(&configs, received_at_us);
        }
    }

    /// Losses since the previous Receiver Report, added up over all the streams.
    pub(crate) fn handle_receiver_report(
        &mut self,
        lost_packets: i64,
        expected_packets: i64,
        now_us: i64,
    ) {
        // If nothing was received there is nothing to measure.
        if expected_packets < 1 || expected_packets.saturating_sub(lost_packets) < 1 {
            return;
        }

        self.target_rate_controller
            .update_packets_lost(lost_packets, expected_packets, now_us);
    }

    /// Bitrate that the remote endpoint is willing to receive.
    pub(crate) fn handle_remb(&mut self, bitrate: i64) {
        self.target_rate_controller.set_receiver_estimate(bitrate);
    }

    pub(crate) fn on_rtt_update(&mut self, rtt_us: i64) {
        // Rounded since the thresholds that it is compared with are milliseconds.
        let rtt_us = time::us_to_ms(rtt_us) * 1000;

        if rtt_us == 0 {
            return;
        }

        self.delay_based_bwe.on_rtt_update(rtt_us);
        self.target_rate_controller.update_rtt(rtt_us);
    }

    /// `max_bitrate` may be [`super::types::BITRATE_INFINITE`].
    pub(crate) fn set_bitrate_limits(&mut self, min_bitrate: i64, max_bitrate: i64, now_us: i64) {
        self.apply_bitrates(
            min_bitrate,
            /*start_bitrate*/ None,
            max_bitrate,
            now_us,
        );
        self.may_notify_target_bitrate(now_us);
    }

    /// Total bitrate that the streams would like to have, which tells whether it is worth probing.
    pub(crate) fn set_desired_bitrate(&mut self, bitrate: i64, now_us: i64) {
        let configs = self
            .probe_controller
            .on_max_total_allocated_bitrate(bitrate, now_us);

        self.add_probe_clusters(&configs, now_us);
    }

    /// Whether the next [`Self::handle_timeout()`] may probe because the sender has not filled the link
    /// for a while. If so, the desired bitrate must be up to date since it limits the burst.
    pub(crate) fn is_time_for_alr_probe(&self, now_us: i64) -> bool {
        self.enable_probing
            && now_us >= self.next_process_us
            && self
                .probe_controller
                .is_time_for_alr_probe(self.measured_alr_start_us(), now_us)
    }

    /// Bytes that every packet takes in the network besides its length.
    pub(crate) fn set_packet_overhead(&mut self, packet_overhead: usize) {
        self.packet_overhead = packet_overhead;
        self.probing_scheduler.set_packet_overhead(packet_overhead);
    }

    /// Latest target bitrate.
    pub(crate) fn available_bitrate(&self) -> i64 {
        self.target_rate_controller.target_bitrate()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.probing_scheduler
            .next_timeout()
            .into_iter()
            .chain([self.next_process_us])
            .min()
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        if now_us >= self.next_process_us {
            self.next_process_us = now_us + PROCESS_INTERVAL_US;
            self.process(now_us);
        }

        for (packet, probe_cluster) in self.probing_scheduler.handle_timeout(now_us) {
            let sequence_number = self.transport_cc_feedback_supported.then(|| {
                self.send_packet_history.add_packet(
                    packet.len + self.packet_overhead,
                    Some(probe_cluster),
                    now_us,
                )
            });

            self.events
                .push_back(SenderTransportCongestionControllerEvent::SendProbePacket {
                    packet,
                    extensions: PacketToBeSent {
                        abs_send_time: Some(time::us_to_abs_send_time(now_us)),
                        sequence_number,
                    },
                });
        }
    }

    pub(crate) fn poll_event(&mut self) -> Option<SenderTransportCongestionControllerEvent> {
        self.events.pop_front()
    }

    fn process(&mut self, now_us: i64) {
        self.target_rate_controller.update(now_us);

        self.alr_detector.process(now_us);

        self.probe_controller
            .set_alr_start_us(self.measured_alr_start_us());

        let configs = self.probe_controller.process(now_us);

        self.add_probe_clusters(&configs, now_us);
        self.may_notify_target_bitrate(now_us);
    }

    /// `None` also if nobody measures the probes, so it is not worth sending them.
    fn measured_alr_start_us(&self) -> Option<i64> {
        self.alr_detector
            .start_time_us()
            .filter(|_| self.first_transport_feedback_received)
    }

    fn add_probe_clusters(&mut self, configs: &[ProbeClusterConfig], now_us: i64) {
        // Otherwise they would be too old once probing is enabled.
        if self.enable_probing {
            self.probing_scheduler
                .create_probe_clusters(configs, now_us);
        }
    }

    /// Notifies the target bitrate if anything related to it has changed.
    fn may_notify_target_bitrate(&mut self, now_us: i64) {
        let current = Notified {
            target_bitrate: self.target_rate_controller.target_bitrate(),
            fraction_lost: self.target_rate_controller.fraction_lost(),
            rtt_us: self.target_rate_controller.rtt_us(),
            loss_based_state: self.target_rate_controller.loss_based_state(),
            is_bandwidth_limited: self.alr_detector.start_time_us().is_none(),
        };

        let bandwidth_limited_cause = self.bandwidth_limited_cause(now_us);

        // NOTE: Do it even if there is nothing to notify. If the link recovers while the sender does not
        // fill it, the estimate cannot change without probing, which the old cause would prevent.
        self.probe_controller
            .set_bandwidth_limited_cause(bandwidth_limited_cause);

        if self.last_notified.replace(current) == Some(current) {
            return;
        }

        self.alr_detector
            .set_estimated_bitrate(current.target_bitrate);

        let configs = self.probe_controller.set_estimated_bitrate(
            current.target_bitrate,
            bandwidth_limited_cause,
            now_us,
        );

        self.add_probe_clusters(&configs, now_us);
        self.events
            .push_back(SenderTransportCongestionControllerEvent::TargetBitrate(
                current.target_bitrate,
            ));
    }

    fn bandwidth_limited_cause(&self, now_us: i64) -> BandwidthLimitedCause {
        // Without packets there is no feedback, so what was measured stays as it was no matter how the
        // link is now. If it was congestion, probing is the only way to know that it is over.
        if self
            .last_sent_us
            .is_some_and(|last_us| now_us - last_us > MEASURES_TIMEOUT_US)
        {
            return BandwidthLimitedCause::DelayBasedLimited;
        }

        if self.delay_based_bwe.last_state() != BandwidthUsage::Normal {
            return BandwidthLimitedCause::DelayBasedLimitedDelayIncreased;
        }

        if self.target_rate_controller.is_rtt_above_limit() {
            return BandwidthLimitedCause::RttBasedBackOffHighRtt;
        }

        match self.target_rate_controller.loss_based_state() {
            LossBasedState::Decreasing => BandwidthLimitedCause::LossLimitedBwe,
            LossBasedState::Increasing => BandwidthLimitedCause::LossLimitedBweIncreasing,
            LossBasedState::DelayBasedEstimate => BandwidthLimitedCause::DelayBasedLimited,
        }
    }

    /// The start bitrate must only be given once. Otherwise everything learnt would be lost.
    fn apply_bitrates(
        &mut self,
        min_bitrate: i64,
        start_bitrate: Option<i64>,
        mut max_bitrate: i64,
        now_us: i64,
    ) {
        let min_bitrate = min_bitrate.max(BWE_MIN_BITRATE);

        if max_bitrate < min_bitrate {
            ms_warn_tag!(
                Bwe,
                "ResetConstraints",
                "max bitrate is lower than min bitrate [maxBitrate:{max_bitrate}, minBitrate:{min_bitrate}]"
            );
            max_bitrate = min_bitrate;
        }

        let start_bitrate = start_bitrate.map(|bitrate| bitrate.max(min_bitrate));

        self.target_rate_controller
            .set_bitrate_limits(min_bitrate, max_bitrate);
        self.delay_based_bwe.set_min_bitrate(min_bitrate);

        if let Some(start_bitrate) = start_bitrate {
            self.target_rate_controller.set_send_bitrate(start_bitrate);
            self.delay_based_bwe.set_start_bitrate(start_bitrate);
        }

        let configs = self.probe_controller.set_bitrates(
            min_bitrate,
            start_bitrate.unwrap_or(0),
            max_bitrate,
            now_us,
        );

        self.add_probe_clusters(&configs, now_us);
    }
}

#[cfg(test)]
mod tests {
    use super::SenderTransportCongestionControllerEvent::{SendProbePacket, TargetBitrate};
    use super::*;
    use crate::rtc::rtcp::{Packet, TransportWideCcBuilder};

    const START_US: i64 = 100_000_000;
    const REMOTE_US: i64 = 1_000_000_000_000;
    const START_BITRATE: i64 = 300_000;
    const MIN_BITRATE: i64 = 30_000;
    const PACKET_LEN: usize = 1024;

    struct Simulation {
        controller: SenderTransportCongestionController,
        now_us: i64,
        targets: Vec<i64>,
        probes: Vec<(ProbePacket, PacketToBeSent)>,
    }

    fn feedback(sequence_numbers: &[u16], remote_us: i64) -> TransportWideCc {
        let mut builder = TransportWideCcBuilder::new(1200, true);

        builder.set_base(sequence_numbers[0], remote_us);

        for (idx, sequence_number) in sequence_numbers.iter().enumerate() {
            assert!(builder.add_received_packet(*sequence_number, remote_us + idx as i64 * 10_000));
        }

        builder.build()
    }

    impl Simulation {
        fn new() -> Self {
            let mut controller = SenderTransportCongestionController::new(
                SenderTransportCongestionControllerOptions {
                    start_bitrate: START_BITRATE,
                    min_bitrate: MIN_BITRATE,
                    max_bitrate: 5_000_000,
                },
                START_US,
            );

            controller.set_transport_cc_feedback_supported(true);

            Self {
                controller,
                now_us: START_US,
                targets: Vec::new(),
                probes: Vec::new(),
            }
        }

        fn handle_timeout(&mut self) {
            self.controller.handle_timeout(self.now_us);

            while let Some(event) = self.controller.poll_event() {
                match event {
                    TargetBitrate(bitrate) => self.targets.push(bitrate),
                    SendProbePacket { packet, extensions } => {
                        self.probes.push((packet, extensions));
                        self.controller.on_packet_sent(
                            extensions.sequence_number,
                            packet.len,
                            self.now_us,
                        );
                    }
                }
            }
        }

        fn process(&mut self) {
            self.now_us += PROCESS_INTERVAL_US;
            self.handle_timeout();
        }

        /// Runs all timers until the given time.
        fn run(&mut self, duration_us: i64) {
            let end_us = self.now_us + duration_us;

            while let Some(next_us) = self.controller.next_timeout().filter(|us| *us <= end_us) {
                self.now_us = self.now_us.max(next_us);
                self.handle_timeout();
            }

            self.now_us = end_us;
        }

        fn send(&mut self) -> i64 {
            let sequence_number = self
                .controller
                .on_packet_to_be_sent(PACKET_LEN, false, true, self.now_us)
                .sequence_number;

            self.controller
                .on_packet_sent(sequence_number, PACKET_LEN, self.now_us);

            sequence_number.unwrap()
        }

        /// Sends packets for a while, being each one more delayed than the previous one, and returns
        /// the available bitrate.
        fn transmit(&mut self, duration_us: i64, delay_per_packet_us: i64) -> i64 {
            for idx in 0..duration_us / 50_000 {
                let sequence_number = self.send() as u16;
                let arrival_us = REMOTE_US + self.now_us - START_US + idx * delay_per_packet_us;

                self.controller.handle_transport_wide_cc_feedback(
                    &feedback(&[sequence_number], arrival_us),
                    self.now_us,
                );
                self.now_us += 50_000;
                self.handle_timeout();
            }

            self.controller.available_bitrate()
        }

        fn enable_probing(&mut self) {
            self.controller.set_enable_probing(true);
            self.controller.set_network_available(true, self.now_us);
        }
    }

    #[test]
    fn target_is_only_notified_if_something_changes() {
        let mut simulation = Simulation::new();

        for _ in 0..3 {
            simulation.process();
            assert_eq!(simulation.targets, [START_BITRATE]);
        }

        // Less than a millisecond.
        simulation.controller.on_rtt_update(400);
        simulation.process();
        assert_eq!(simulation.targets.len(), 1);
        simulation.controller.on_rtt_update(50_000);
        simulation.process();
        assert_eq!(simulation.targets, [START_BITRATE, START_BITRATE]);
    }

    #[test]
    fn remb_and_limits() {
        let mut simulation = Simulation::new();

        // 0 means that there is no limit.
        for (remb, target) in [
            (START_BITRATE / 2, START_BITRATE / 2),
            (START_BITRATE, START_BITRATE),
            (START_BITRATE / 2, START_BITRATE / 2),
            (0, START_BITRATE),
        ] {
            simulation.controller.handle_remb(remb);
            simulation.process();
            assert_eq!(simulation.targets.last(), Some(&target));
        }

        simulation.controller.handle_remb(START_BITRATE / 2);
        simulation
            .controller
            .set_bitrate_limits(MIN_BITRATE, 2_500_000, simulation.now_us);
        assert_eq!(simulation.controller.available_bitrate(), START_BITRATE / 2);
        simulation
            .controller
            .set_bitrate_limits(1, 1, simulation.now_us);
        // The estimate is not touched until the next update.
        simulation.process();
        assert_eq!(simulation.controller.available_bitrate(), BWE_MIN_BITRATE);
    }

    #[test]
    fn receiver_reports() {
        // If everything is lost there is nothing to measure.
        for (lost, decreases) in [(30, true), (100, false)] {
            let mut simulation = Simulation::new();

            for _ in 0..10 {
                simulation
                    .controller
                    .handle_receiver_report(lost, 100, simulation.now_us);
                simulation.process();
            }

            assert_eq!(
                simulation.targets.last().unwrap() < &START_BITRATE,
                decreases
            );
        }
    }

    #[test]
    fn extensions() {
        let mut simulation = Simulation::new();
        let mut packet = |is_audio, has_transport_wide_cc| {
            simulation.controller.on_packet_to_be_sent(
                1000,
                is_audio,
                has_transport_wide_cc,
                START_US,
            )
        };
        let abs_send_time = Some(time::us_to_abs_send_time(START_US));

        for (is_audio, has_transport_wide_cc, sequence_number) in [
            (false, true, Some(0)),
            (false, false, None),
            (true, true, Some(1)),
            (true, false, None),
            (false, true, Some(2)),
        ] {
            assert_eq!(
                packet(is_audio, has_transport_wide_cc),
                PacketToBeSent {
                    abs_send_time: abs_send_time.filter(|_| !is_audio),
                    sequence_number
                }
            );
        }

        simulation
            .controller
            .set_transport_cc_feedback_supported(false);
        assert_eq!(
            simulation
                .controller
                .on_packet_to_be_sent(1000, false, true, START_US)
                .sequence_number,
            None
        );
    }

    #[test]
    fn delay_reduces_the_target() {
        let mut simulation = Simulation::new();

        simulation.controller.set_network_available(true, START_US);

        let without_delay = simulation.transmit(6_000_000, 0);

        assert!(without_delay >= START_BITRATE);
        assert!(simulation.transmit(6_000_000, 50_000) < without_delay);
    }

    #[test]
    fn target_is_reduced_without_feedback() {
        let mut simulation = Simulation::new();

        simulation.controller.set_network_available(true, START_US);

        let with_feedback = simulation.transmit(2_000_000, 0);
        let mut targets = Vec::new();

        for _ in 0..160 {
            simulation.send();
            simulation.now_us += 50_000;
            simulation.handle_timeout();
            targets.push(simulation.controller.available_bitrate());
        }

        // It tolerates it for 3 seconds.
        assert!(targets[..58].iter().all(|target| *target >= with_feedback));
        assert!(targets[159] < with_feedback / 2);
        // It remains low enough to notice when the network is back.
        assert!(targets[159] >= BWE_MIN_BITRATE);
    }

    #[test]
    fn it_probes_once_recovered_from_an_overuse() {
        let mut simulation = Simulation::new();

        simulation.enable_probing();

        let good = simulation.transmit(6_000_000, 0);
        let num_probes = simulation.probes.len();
        // Each packet is more delayed than the previous one.
        let overused = simulation.transmit(1_500_000, 100_000);

        assert!(overused < good);

        let num_probes_while_overused = simulation.probes.len();

        simulation.transmit(5_000_000, 0);
        assert!(num_probes > 0);
        assert_eq!(num_probes_while_overused, num_probes);
        assert!(simulation.probes.len() > num_probes_while_overused);
    }

    #[test]
    fn unknown_packets_are_ignored() {
        let mut simulation = Simulation::new();

        simulation
            .controller
            .on_packet_sent(Some(12345), PACKET_LEN, START_US);
        simulation
            .controller
            .handle_transport_wide_cc_feedback(&feedback(&[1000, 1001], REMOTE_US), START_US);
        simulation.process();
        assert_eq!(simulation.targets, [START_BITRATE]);
    }

    #[test]
    fn probing() {
        // It needs both the network and to be enabled.
        for (enable, network) in [(false, true), (true, false), (true, true)] {
            let mut simulation = Simulation::new();

            simulation.controller.set_enable_probing(enable);

            if network {
                simulation.controller.set_network_available(true, START_US);
            }

            simulation.run(1_000_000);
            assert_eq!(!simulation.probes.is_empty(), enable && network);

            for (idx, (packet, extensions)) in simulation.probes.iter().enumerate() {
                assert_eq!(extensions.sequence_number, Some(idx as i64));
                assert!(extensions.abs_send_time.is_some());
                assert_eq!(packet.ssrc, 1234);
            }
        }

        // Probing is disabled in the meantime.
        let mut simulation = Simulation::new();

        simulation.enable_probing();
        simulation.controller.set_enable_probing(false);
        simulation.run(1_000_000);

        let count = simulation.probes.len();

        simulation.run(1_000_000);
        assert_eq!(simulation.probes.len(), count);
    }

    #[test]
    fn good_probes_raise_the_target() {
        let mut simulation = Simulation::new();

        simulation.enable_probing();

        // The link has unlimited capacity.
        for _ in 0..200 {
            let previous = simulation.probes.len();

            simulation.run(10_000);

            for (_, extensions) in simulation.probes.split_off(previous) {
                let sequence_number = extensions.sequence_number.unwrap() as u16;

                simulation.controller.handle_transport_wide_cc_feedback(
                    &feedback(
                        &[sequence_number],
                        REMOTE_US + i64::from(sequence_number) * 2000,
                    ),
                    simulation.now_us,
                );
            }
        }

        assert!(simulation.targets.last().unwrap() > &START_BITRATE);
    }

    #[test]
    fn size_of_the_bursts() {
        let burst = |packet_overhead, desired_bitrate| {
            let mut simulation = Simulation::new();

            simulation.controller.set_packet_overhead(packet_overhead);

            if desired_bitrate != 0 {
                simulation
                    .controller
                    .set_desired_bitrate(desired_bitrate, START_US);
            }

            simulation.enable_probing();
            simulation.run(1_000_000);

            let bytes: usize = simulation.probes.iter().map(|(packet, _)| packet.len).sum();

            (simulation.probes.len(), bytes)
        };

        // The overhead counts.
        assert!(burst(500, 0).0 < burst(0, 0).0);
        // What the application wants to send limits it.
        assert!(burst(0, MIN_BITRATE).1 < burst(0, 0).1);
    }

    #[test]
    fn random_feedback() {
        let mut simulation = Simulation::new();
        let mut random = 1u32;
        let mut num_parsed = 0;

        simulation.enable_probing();

        for idx in 0..5000u32 {
            // Fixed header of a feedback about recent packets, being random the rest.
            let mut data = vec![0x8F, 205, 0, 9, 0, 0, 0, 1, 0, 0, 0, 2];

            data.extend_from_slice(&(idx.saturating_sub(20) as u16).to_be_bytes());
            data.extend_from_slice(&[0, 20]);

            while data.len() < 40 {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                data.push((random >> 24) as u8);
            }

            simulation.send();

            if let Some((Packet::TransportWideCc(feedback), _)) = Packet::parse(&data) {
                num_parsed += 1;
                simulation
                    .controller
                    .handle_transport_wide_cc_feedback(&feedback, simulation.now_us);
            }

            simulation.controller.handle_receiver_report(
                i64::from(random as i32),
                i64::from(random >> 8),
                simulation.now_us,
            );
            simulation.controller.handle_remb(i64::from(random) << 31);
            simulation.controller.on_rtt_update(i64::from(random));
            simulation.run(5000);
        }

        assert!(num_parsed > 100);
        assert!(simulation.controller.available_bitrate() >= BWE_MIN_BITRATE);
    }

    /// Relay with a queue between the SFU and a receiver that reports every 50 milliseconds.
    struct Relay {
        simulation: Simulation,
        capacity: Option<i64>,
        /// When the relay ends sending what it has.
        busy_until_us: i64,
        /// Arrival time and sequence number of the packets which are not reported yet.
        arrivals: VecDeque<(i64, u16)>,
        /// Bitrates of the layers, of which only one is sent.
        layers: Vec<i64>,
        next_feedback_us: i64,
        next_frame_us: i64,
        /// `None` if there is no audio.
        next_audio_us: Option<i64>,
        random: u32,
    }

    impl Relay {
        const DELAY_US: i64 = 20_000;
        const MAX_QUEUE_US: i64 = 300_000;
        const FRAME_US: i64 = 33_333;

        fn new(layers: &[i64], seed: u32) -> Self {
            let mut simulation = Simulation::new();

            simulation.enable_probing();
            simulation
                .controller
                .set_desired_bitrate(*layers.last().unwrap(), START_US);

            Self {
                simulation,
                capacity: None,
                busy_until_us: 0,
                arrivals: VecDeque::new(),
                layers: layers.to_vec(),
                next_feedback_us: START_US,
                next_frame_us: START_US,
                next_audio_us: None,
                random: seed,
            }
        }

        fn send(&mut self, packet_len: usize) {
            let now_us = self.simulation.now_us;
            let controller = &mut self.simulation.controller;
            let sequence_number = controller
                .on_packet_to_be_sent(packet_len, false, true, now_us)
                .sequence_number;

            controller.on_packet_sent(sequence_number, packet_len, now_us);
            self.deliver(sequence_number.unwrap(), packet_len);
        }

        fn deliver(&mut self, sequence_number: i64, len: usize) {
            let now_us = self.simulation.now_us;

            if let Some(capacity) = self.capacity {
                if self.busy_until_us - now_us > Self::MAX_QUEUE_US {
                    return;
                }

                self.busy_until_us =
                    self.busy_until_us.max(now_us) + len as i64 * 8_000_000 / capacity;
            } else {
                self.busy_until_us = self.busy_until_us.max(now_us) + 20;
            }

            self.arrivals
                .push_back((self.busy_until_us + Self::DELAY_US, sequence_number as u16));
        }

        /// Bitrate of the highest layer that fits.
        fn sent_bitrate(&self) -> i64 {
            let available = self.simulation.controller.available_bitrate();

            self.layers
                .iter()
                .copied()
                .rfind(|bitrate| *bitrate <= available)
                .unwrap_or(0)
        }

        /// Returns the available bitrate.
        fn run(&mut self, duration_us: i64) -> i64 {
            let end_us = self.simulation.now_us + duration_us;

            while self.simulation.now_us < end_us {
                self.simulation.run(1000);

                for (packet, extensions) in std::mem::take(&mut self.simulation.probes) {
                    self.deliver(extensions.sequence_number.unwrap(), packet.len);
                }

                if self.simulation.now_us >= self.next_frame_us {
                    self.next_frame_us += Self::FRAME_US;
                    self.random = self
                        .random
                        .wrapping_mul(1_664_525)
                        .wrapping_add(1_013_904_223);

                    // Sizes of the frames vary up to 30%.
                    let percentage = 70 + i64::from(self.random >> 16) % 61;
                    let mut len =
                        self.sent_bitrate() * Self::FRAME_US / 8_000_000 * percentage / 100;

                    while len > 0 {
                        self.send(len.min(1200) as usize);
                        len -= 1200;
                    }
                }

                if let Some(next_audio_us) = &mut self.next_audio_us {
                    if self.simulation.now_us >= *next_audio_us {
                        *next_audio_us += 20_000;
                        self.send(100);
                    }
                }

                if self.simulation.now_us >= self.next_feedback_us {
                    self.next_feedback_us += 50_000;
                    self.report();
                }
            }

            self.simulation.controller.available_bitrate()
        }

        fn report(&mut self) {
            let now_us = self.simulation.now_us;
            let count = self
                .arrivals
                .iter()
                .take_while(|(arrival_us, _)| *arrival_us + Self::DELAY_US <= now_us)
                .count();
            let mut arrivals = self.arrivals.drain(..count);
            let Some((arrival_us, sequence_number)) = arrivals.next() else {
                return;
            };
            let remote_us = |arrival_us: i64| REMOTE_US + arrival_us - START_US;
            let mut builder = TransportWideCcBuilder::new(1200, true);

            builder.set_base(sequence_number, remote_us(arrival_us));
            assert!(builder.add_received_packet(sequence_number, remote_us(arrival_us)));

            for (arrival_us, sequence_number) in arrivals {
                assert!(builder.add_received_packet(sequence_number, remote_us(arrival_us)));
            }

            self.simulation
                .controller
                .handle_transport_wide_cc_feedback(&builder.build(), now_us);
        }
    }

    /// Once in ALR the estimate does not change by itself, so it depends on the bursts.
    #[test]
    fn the_target_recovers_once_the_link_does() {
        for seed in 1..=8 {
            let mut relay = Relay::new(&[250_000, 900_000, 2_000_000], seed);

            assert!(relay.run(10_000_000) >= 2_000_000);
            relay.capacity = Some(900_000);
            assert!(relay.run(20_000_000) < 1_200_000);
            relay.capacity = None;
            assert!(relay.run(15_000_000) >= 2_000_000, "{seed}");
        }
    }
    /// The link gets so narrow that no layer fits, and then its limit is gone.
    ///
    /// https://github.com/versatica/mediasoup/issues/2045
    #[test]
    fn video_comes_back_after_being_starved() {
        // Without audio nothing at all is sent, and with it the losses limit the target.
        for (capacity, has_audio) in [(40_000, false), (60_000, true), (250_000, false)] {
            for seed in 1..=8 {
                let mut relay = Relay::new(&[150_000, 500_000, 1_500_000], seed);

                relay.next_audio_us = has_audio.then_some(START_US);
                relay.run(10_000_000);
                assert_eq!(relay.sent_bitrate(), 1_500_000);
                relay.capacity = Some(capacity);
                relay.run(60_000_000);
                assert!(relay.sent_bitrate() <= 150_000);
                relay.capacity = None;
                relay.run(40_000_000);
                assert_eq!(relay.sent_bitrate(), 1_500_000, "{capacity} {seed}");
            }
        }
    }
}
