//! Congestion control of what a transport sends.

use super::alr_detector::AlrDetector;
use super::ccfb_adapter::CcfbAdapter;
use super::delay_based_bwe::{AckedBitrate, DelayBasedBwe};
use super::ect1_policy::Ect1Policy;
use super::feedback_adapter::FeedbackAdapter;
use super::l4s_controller::{L4sController, L4sResponse};
use super::loss_based_controller::LossBasedState;
use super::outage_detector::{LinkReport, OutageDetector};
use super::probe_bitrate_estimator::ProbeBitrateEstimator;
use super::probe_controller::{BandwidthLimitedCause, ProbeController, ProbeControllerOptions};
use super::probe_packet_generator::ProbePacket;
use super::probing_scheduler::ProbingScheduler;
use super::robust_throughput_estimator::RobustThroughputEstimator;
use super::send_packet_history::{RtpPacketId, SendPacketHistory};
use super::standing_queue::StandingQueue;
use super::target_rate_controller::TargetRateController;
use super::types::{
    apply_bitrate_factor, BandwidthUsage, ProbeCluster, ProbeClusterConfig, ReceivedPacket,
    TransportPacketsFeedback,
};
use crate::logger::ms_warn_tag;
use crate::rtc::consts::BWE_MIN_BITRATE;
use crate::rtc::ecn::Ecn;
use crate::rtc::rtcp::{Ccfb, TransportWideCc};
use crate::utils::time;
use std::collections::VecDeque;

const MS_CLASS: &str = "RTC::BWE::SenderTransportCongestionController";

/// How often everything that depends on the elapsed time is run.
const PROCESS_INTERVAL_US: i64 = 100_000;
/// Time without feedback about the sent packets after which it is taken as if it was not supported. Much
/// longer than any round trip time.
const FEEDBACK_TIMEOUT_US: i64 = 2_000_000;
/// Time after which there is no hope that it comes back, so it is as if it had not been negotiated.
const FEEDBACK_LOST_TIMEOUT_US: i64 = 10_000_000;
/// Time without sending anything after which the measures of the link are outdated.
const MEASURES_TIMEOUT_US: i64 = 2_000_000;
/// Jitter reduces what is received during some instants, but not during all this time.
const DELIVERED_BITRATE_WINDOW_US: i64 = 450_000;
/// Time during which the link must deliver a bitrate to be sure that it can.
const SUSTAINED_BITRATE_DURATION_US: i64 = 300_000;
const MIN_SUSTAINED_BITRATE_MEASURES: usize = 4;
/// A probe cannot reduce the estimate below this fraction of the throughput.
const PROBE_DROP_THROUGHPUT_FRACTION: f64 = 0.85;

#[derive(Debug, Clone, Copy)]
pub(crate) struct SenderTransportCongestionControllerOptions {
    /// It only matters until something is measured.
    pub(crate) start_bitrate: i64,
    pub(crate) min_bitrate: i64,
    /// [`super::types::BITRATE_INFINITE`] if there is no limit.
    pub(crate) max_bitrate: i64,
    /// Whether packets can be marked as ECT(1), which also needs RFC 8888.
    pub(crate) enable_l4s: bool,
}

/// What matters of a RTP packet about to be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutgoingRtpPacket {
    pub(crate) ssrc: u32,
    pub(crate) sequence_number: u16,
    /// Length of the whole packet.
    pub(crate) len: usize,
    pub(crate) is_audio: bool,
    /// Whether it was already sent, maybe with another SSRC and sequence number (RTX).
    pub(crate) is_retransmission: bool,
    pub(crate) has_transport_wide_cc: bool,
}

/// Mechanism by which the remote endpoint tells when packets arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TransportFeedback {
    #[default]
    None,
    TransportCc,
    /// RFC 8888.
    Ccfb,
}

/// How a packet must be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PacketToBeSent {
    /// Value of abs-send-time, if the packet has it. `None` in audio packets since REMB estimators
    /// ignore them.
    pub(crate) abs_send_time: Option<u32>,
    /// Its lowest 16 bits are the transport wide sequence number. It must be given back once the
    /// packet is sent. `None` if the remote endpoint cannot report about the packet.
    pub(crate) sequence_number: Option<i64>,
    /// Mark for the IP header.
    pub(crate) ecn: Ecn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SenderTransportCongestionControllerEvent {
    /// New available bitrate. It is also notified if something else that matters has changed.
    TargetBitrate(i64),
    /// The link looks congested, and this is the bitrate that it is able to deliver as far as it is
    /// known. It is notified after every feedback meanwhile.
    CongestedLink(i64),
    /// A probe packet must be sent. `extensions` has its values for the header extensions besides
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
    estimated_bitrate: i64,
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
    ccfb_adapter: CcfbAdapter,
    /// `None` if packets must not be marked.
    ect1_policy: Option<Ect1Policy>,
    l4s_controller: L4sController,
    delay_based_bwe: DelayBasedBwe,
    acknowledged_bitrate_estimator: RobustThroughputEstimator,
    /// What the last feedbacks told that the link was delivering, and when they were received.
    delivered_bitrates: VecDeque<(i64, i64)>,
    target_rate_controller: TargetRateController,
    outage_detector: OutageDetector,
    standing_queue: StandingQueue,
    /// Whether to check if the last drop was real as soon as it is possible.
    is_probe_pending: bool,
    alr_detector: AlrDetector,
    probe_controller: ProbeController,
    probe_bitrate_estimator: ProbeBitrateEstimator,
    probing_scheduler: ProbingScheduler,
    /// Bytes that every packet takes in the network besides its length.
    packet_overhead: usize,
    enable_probing: bool,
    transport_feedback: TransportFeedback,
    first_packet_sent: bool,
    last_sent_us: Option<i64>,
    last_video_sent_us: Option<i64>,
    was_video_stalled: bool,
    first_transport_feedback_received: bool,
    /// When the first packet of video after the last feedback was sent.
    waiting_for_feedback_since_us: Option<i64>,
    /// Same but of any kind that must be reported.
    unreported_since_us: Option<i64>,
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
            ccfb_adapter: CcfbAdapter::default(),
            ect1_policy: options.enable_l4s.then(Ect1Policy::default),
            l4s_controller: L4sController::default(),
            delay_based_bwe: DelayBasedBwe::default(),
            acknowledged_bitrate_estimator: RobustThroughputEstimator::default(),
            delivered_bitrates: VecDeque::new(),
            target_rate_controller: TargetRateController::default(),
            outage_detector: OutageDetector::default(),
            standing_queue: StandingQueue::default(),
            is_probe_pending: false,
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
            transport_feedback: TransportFeedback::None,
            first_packet_sent: false,
            last_sent_us: None,
            last_video_sent_us: None,
            was_video_stalled: false,
            first_transport_feedback_received: false,
            waiting_for_feedback_since_us: None,
            unreported_since_us: None,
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

    /// What the remote endpoint negotiated.
    pub(crate) fn set_transport_feedback(&mut self, transport_feedback: TransportFeedback) {
        self.transport_feedback = transport_feedback;
    }

    /// Packets go through another path from now on.
    pub(crate) fn path_changed(&mut self, now_us: i64) {
        if let Some(ect1_policy) = &mut self.ect1_policy {
            ect1_policy.path_changed(now_us);
        }

        self.l4s_controller = L4sController::default();
        // Neither the delay nor the capacity have anything to do with the previous ones.
        self.outage_detector = OutageDetector::default();
        self.standing_queue.path_changed(now_us);
        self.is_probe_pending = false;
        self.delay_based_bwe.inhibit_increase(false);
    }

    #[cfg(test)]
    pub(crate) fn next_wire_sequence_number(&self) -> u16 {
        self.send_packet_history.next_wire_sequence_number()
    }

    pub(crate) fn on_packet_to_be_sent(
        &mut self,
        packet: &OutgoingRtpPacket,
        now_us: i64,
    ) -> PacketToBeSent {
        if !packet.is_audio {
            self.waiting_for_feedback_since_us.get_or_insert(now_us);
            self.last_video_sent_us = Some(now_us);
        }

        let (sequence_number, ecn) =
            self.add_to_history(packet, self.probing_scheduler.cluster_for_media(), now_us);

        PacketToBeSent {
            abs_send_time: (!packet.is_audio).then(|| time::us_to_abs_send_time(now_us)),
            sequence_number,
            ecn,
        }
    }

    /// Whether packets must be spread over the time by means of a [`super::pacer::Pacer`].
    ///
    /// NOTE: Without feedback the available bitrate is not measured here, so it may be well below the real
    /// one. That it was negotiated does not mean that it comes.
    pub(crate) fn must_pace(&self, now_us: i64) -> bool {
        self.transport_feedback != TransportFeedback::None
            && self.first_transport_feedback_received
            && self
                .waiting_for_feedback_since_us
                .is_none_or(|since_us| now_us - since_us < FEEDBACK_TIMEOUT_US)
    }

    /// Whether the remote side tells what reaches it, so the available bitrate is measured.
    ///
    /// NOTE: It is not told by an outage of the link unless it is long. If nothing is being sent there is nothing
    /// to report.
    pub(crate) fn is_bitrate_measured(&self, now_us: i64) -> bool {
        self.transport_feedback != TransportFeedback::None
            && self.first_transport_feedback_received
            && self
                .unreported_since_us
                .is_none_or(|since_us| now_us - since_us < FEEDBACK_LOST_TIMEOUT_US)
    }

    fn must_mark(&self) -> bool {
        self.ect1_policy.as_ref().is_some_and(Ect1Policy::must_mark)
    }

    fn add_to_history(
        &mut self,
        packet: &OutgoingRtpPacket,
        probe_cluster: Option<ProbeCluster>,
        now_us: i64,
    ) -> (Option<i64>, Ecn) {
        let size = packet.len + self.packet_overhead;

        if self.transport_feedback == TransportFeedback::Ccfb
            || (self.transport_feedback == TransportFeedback::TransportCc
                && packet.has_transport_wide_cc)
        {
            self.unreported_since_us.get_or_insert(now_us);
        }

        match self.transport_feedback {
            TransportFeedback::Ccfb => {
                // NOTE: The other mechanism does not report the marks, so nothing could be done about
                // them.
                let ecn = if self.must_mark() {
                    Ecn::Ect1
                } else {
                    Ecn::NotEct
                };
                let sequence_number = self.send_packet_history.add_rtp_packet(
                    RtpPacketId {
                        ssrc: packet.ssrc,
                        sequence_number: packet.sequence_number,
                    },
                    packet.is_retransmission,
                    ecn,
                    size,
                    probe_cluster,
                    now_us,
                );

                (Some(sequence_number), ecn)
            }
            TransportFeedback::TransportCc if packet.has_transport_wide_cc => (
                Some(
                    self.send_packet_history
                        .add_packet(size, probe_cluster, now_us),
                ),
                Ecn::NotEct,
            ),
            _ => (None, Ecn::NotEct),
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

        if let Some(ect1_policy) = &mut self.ect1_policy {
            ect1_policy.packet_sent(packet.ecn, sent_at_us);
        }

        // NOTE: Probes are sent faster than what the link is expected to deliver, precisely because that is not known.
        // So it is not possible to tell how long they would wait for. If they were lost after an outage, it would
        // look like a long queue for a while.
        if packet.probe_cluster.is_none() {
            self.standing_queue.packet_sent(packet.size, sent_at_us);
        }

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
        if self.transport_feedback != TransportFeedback::TransportCc {
            return;
        }

        if let Some(feedback) =
            self.feedback_adapter
                .process(feedback, &mut self.send_packet_history, received_at_us)
        {
            self.handle_feedback(&feedback, received_at_us);
        }
    }

    /// Same as above with RFC 8888.
    pub(crate) fn handle_ccfb(&mut self, feedback: &Ccfb, received_at_us: i64) {
        if self.transport_feedback != TransportFeedback::Ccfb {
            return;
        }

        let Some(feedback) =
            self.ccfb_adapter
                .process(feedback, &mut self.send_packet_history, received_at_us)
        else {
            return;
        };

        if let Some(ect1_policy) = &mut self.ect1_policy {
            ect1_policy.feedback_received(&feedback.packets);
        }

        self.handle_feedback(&feedback, received_at_us);
        self.handle_marks(&feedback, received_at_us);
    }

    /// Reacts to the congestion marks. It goes after the delay, which prevails.
    fn handle_marks(&mut self, feedback: &TransportPacketsFeedback, now_us: i64) {
        let response = self.l4s_controller.feedback_received(
            &feedback.packets,
            self.target_rate_controller.rtt_us(),
            now_us,
        );

        self.delay_based_bwe
            .inhibit_increase(self.l4s_controller.is_congested());

        match response {
            Some(L4sResponse::Reduce(factor)) => {
                if let Some(bitrate) = self.delay_based_bwe.reduce(factor, now_us) {
                    self.target_rate_controller
                        .set_delay_based_estimate(bitrate);
                    self.may_notify_target_bitrate(now_us);
                }
            }
            // There may be room for more than before.
            Some(L4sResponse::Recovered) => self.is_probe_pending = true,
            None => {}
        }
    }

    fn request_probe(&mut self, now_us: i64) {
        self.probe_controller
            .set_alr_start_us(self.alr_detector.start_time_us());

        let configs = self.probe_controller.request_probe(now_us);

        self.add_probe_clusters(&configs, now_us);
    }

    fn handle_feedback(&mut self, feedback: &TransportPacketsFeedback, received_at_us: i64) {
        let received_packets = feedback.received_packets();

        self.first_transport_feedback_received = true;
        self.waiting_for_feedback_since_us = None;
        self.unreported_since_us = None;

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

        let in_alr = self.alr_detector.start_time_us().is_some();

        if self.previously_in_alr && !in_alr {
            self.probe_controller.set_alr_ended_us(received_at_us);
        }

        self.previously_in_alr = in_alr;
        self.acknowledged_bitrate_estimator
            .handle_packets(&received_packets);

        let acknowledged_bitrate = self.acknowledged_bitrate_estimator.bitrate();
        let recent_bitrate = self.acknowledged_bitrate_estimator.recent_bitrate();

        // If nothing was received the bitrate is still the previous one.
        if let Some(bitrate) = recent_bitrate.filter(|_| !received_packets.is_empty()) {
            self.delivered_bitrates.push_back((received_at_us, bitrate));
        }

        while self
            .delivered_bitrates
            .front()
            .is_some_and(|(at_us, _)| received_at_us - at_us > DELIVERED_BITRATE_WINDOW_US)
        {
            self.delivered_bitrates.pop_front();
        }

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
            AckedBitrate {
                average: acknowledged_bitrate,
                recent: recent_bitrate,
            },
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

        // NOTE: Otherwise it would have to wait until the queue that the outage left is drained.
        if let Some(bitrate) = self
            .outage_detector
            .recovering_since()
            .and_then(|since_us| self.sustained_delivered_bitrate(since_us, received_at_us))
        {
            let bitrate = apply_bitrate_factor(bitrate, PROBE_DROP_THROUGHPUT_FRACTION);

            if self.delay_based_bwe.raise(bitrate, received_at_us) {
                self.target_rate_controller
                    .set_delay_based_estimate(self.delay_based_bwe.last_reported_estimate());
            }
        }

        self.target_rate_controller.update_loss_based_controller(
            &feedback.packets,
            in_alr,
            received_at_us,
        );

        self.outage_detector.handle_report(
            LinkReport {
                num_packets: feedback.packets.len(),
                num_lost_packets: feedback.num_lost_packets(),
                delay_state: self.delay_based_bwe.last_state(),
                target_bitrate: self.estimated_bitrate(),
                max_bitrate: self.target_rate_controller.max_bitrate(),
            },
            received_at_us,
        );

        let was_draining = self.standing_queue.is_draining();

        self.update_standing_queue(feedback, &received_packets, recent_bitrate, received_at_us);

        if result.target_bitrate.is_some() || was_draining || self.standing_queue.is_draining() {
            self.may_notify_target_bitrate(received_at_us);
        }

        self.is_probe_pending |= result.recovered_from_overuse;
        self.may_send_pending_probe(received_at_us);
        self.may_probe_after_outage(received_at_us);

        // It goes after the target bitrate, so that the layers are already chosen according to it.
        if let Some(bitrate) = self.congested_link_bitrate() {
            self.events
                .push_back(SenderTransportCongestionControllerEvent::CongestedLink(
                    bitrate,
                ));
        }
    }

    fn update_standing_queue(
        &mut self,
        feedback: &TransportPacketsFeedback,
        received_packets: &[ReceivedPacket],
        recent_bitrate: Option<i64>,
        now_us: i64,
    ) {
        // While there is a queue the link delivers as much as it can, which may be more than the estimate.
        let link_bitrate = self.estimated_bitrate().max(recent_bitrate.unwrap_or(0));

        self.standing_queue.handle_feedback(
            received_packets,
            feedback.last_lost_sent_us(),
            link_bitrate,
            self.is_congested(),
            now_us,
        );

        // The queue of an outage is gone as soon as the link is back. Until then hardly anything would be sent, and
        // stopping the video would just delay the recovery.
        if self.outage_detector.is_link_down(now_us) {
            self.standing_queue.stop_draining();
        }
    }

    /// The request would be lost if it was done while there is still congestion, such as when the queue is being
    /// drained, and the next one would have to wait for some seconds.
    fn may_send_pending_probe(&mut self, now_us: i64) {
        let cause = self.bandwidth_limited_cause(now_us);

        if cause != BandwidthLimitedCause::DelayBasedLimitedDelayIncreased
            && std::mem::take(&mut self.is_probe_pending)
        {
            self.probe_controller.set_bandwidth_limited_cause(cause);
            self.request_probe(now_us);
        }
    }

    fn may_probe_after_outage(&mut self, now_us: i64) {
        // If the link was back its queue would be gone soon.
        if self.standing_queue.is_long() || self.l4s_controller.is_congested() {
            return;
        }

        // NOTE: The estimate may not have fallen, since nothing is reported meanwhile, and then there is nothing to probe.
        // But those losses would still lower it some seconds later.
        if self.outage_detector.take_outage_losses(now_us) {
            self.target_rate_controller.forget_losses();
        }

        let Some(bitrate) = self.outage_detector.bitrate_to_probe(now_us) else {
            return;
        };

        // NOTE: They only get old as other packets are reported, which takes long if there is not enough
        // bitrate to send much. They would prevail for some seconds over the result of the probe.
        self.target_rate_controller.forget_losses();

        let configs = self.probe_controller.probe_after_outage(bitrate, now_us);

        self.add_probe_clusters(&configs, now_us);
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

    /// The last one given to [`Self::handle_remb()`].
    pub(crate) fn receiver_limit(&self) -> i64 {
        self.target_rate_controller.receiver_limit()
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
            && (self
                .probe_controller
                .is_time_for_alr_probe(self.measured_alr_start_us(), now_us)
                || self
                    .probe_controller
                    .is_time_for_stalled_video_probe(self.is_video_stalled(now_us), now_us))
    }

    /// Bytes that every packet takes in the network besides its length.
    pub(crate) fn set_packet_overhead(&mut self, packet_overhead: usize) {
        self.packet_overhead = packet_overhead;
        self.probing_scheduler.set_packet_overhead(packet_overhead);
    }

    /// The available bitrate may be much lower than what the link delivers because of jitter that was
    /// taken as congestion, so what was actually delivered a moment ago also counts.
    fn congested_link_bitrate(&self) -> Option<i64> {
        self.is_congested().then(|| {
            self.delivered_bitrates
                .iter()
                .map(|(_, bitrate)| *bitrate)
                .fold(self.estimated_bitrate(), i64::max)
        })
    }

    /// Whether there are signs of congestion other than the estimate, which may fall just because of jitter.
    ///
    /// NOTE: [`StandingQueue::is_long()`] is not enough. A key frame that was just sent looks like a queue if the
    /// estimate is low, no matter what the link delivers. And what is lost during an outage says nothing about the
    /// capacity that the link will have once it is back, unless they do not end.
    pub(crate) fn is_link_full(&self, now_us: i64) -> bool {
        if self.outage_detector.is_link_down(now_us) {
            return self.outage_detector.is_link_flooded(now_us);
        }

        self.standing_queue.is_draining()
            || self.target_rate_controller.loss_based_state() == LossBasedState::Decreasing
    }

    /// Whether what was stopped may be sent again. Nothing would be received during an outage.
    pub(crate) fn may_send_more(&self, now_us: i64) -> bool {
        !self.outage_detector.is_link_down(now_us) && !self.is_link_full(now_us)
    }

    fn is_congested(&self) -> bool {
        self.delay_based_bwe.last_state() == BandwidthUsage::Overusing
            || self.target_rate_controller.loss_based_state() == LossBasedState::Decreasing
    }

    /// Lowest bitrate that the link delivered during the last instants, but after the given one. `None` if it
    /// was not measured for long enough.
    fn sustained_delivered_bitrate(&self, since_us: i64, now_us: i64) -> Option<i64> {
        let measures: Vec<_> = self
            .delivered_bitrates
            .iter()
            .filter(|(at_us, _)| *at_us > since_us)
            .collect();
        let is_long_enough = measures
            .first()
            .is_some_and(|(at_us, _)| now_us - at_us >= SUSTAINED_BITRATE_DURATION_US);

        measures
            .iter()
            .map(|(_, bitrate)| *bitrate)
            .min()
            .filter(|_| is_long_enough && measures.len() >= MIN_SUSTAINED_BITRATE_MEASURES)
    }

    /// Latest target bitrate. It is lower than [`Self::estimated_bitrate()`] while the queue of the link is being
    /// drained.
    pub(crate) fn available_bitrate(&self) -> i64 {
        self.standing_queue
            .limit_bitrate(self.estimated_bitrate())
            .max(self.target_rate_controller.min_bitrate())
    }

    /// What the link is expected to deliver.
    pub(crate) fn estimated_bitrate(&self) -> i64 {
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
            let (sequence_number, ecn) = self.add_to_history(
                &OutgoingRtpPacket {
                    ssrc: packet.ssrc,
                    sequence_number: packet.sequence_number,
                    len: packet.len,
                    is_audio: false,
                    is_retransmission: false,
                    has_transport_wide_cc: true,
                },
                Some(probe_cluster),
                now_us,
            );

            self.events
                .push_back(SenderTransportCongestionControllerEvent::SendProbePacket {
                    packet,
                    extensions: PacketToBeSent {
                        abs_send_time: Some(time::us_to_abs_send_time(now_us)),
                        sequence_number,
                        ecn,
                    },
                });
        }
    }

    pub(crate) fn poll_event(&mut self) -> Option<SenderTransportCongestionControllerEvent> {
        self.events.pop_front()
    }

    fn process(&mut self, now_us: i64) {
        let is_video_stalled = self.is_video_stalled(now_us);

        // NOTE: Losses get old as others are reported, which takes long if there is just audio. Those of
        // the video would prevail for some seconds over the bursts that may bring it back.
        if is_video_stalled && !self.was_video_stalled {
            self.target_rate_controller.forget_losses();
        }

        self.was_video_stalled = is_video_stalled;
        self.target_rate_controller.update(now_us);
        self.standing_queue.update(now_us);

        self.alr_detector.process(now_us);

        self.probe_controller
            .set_alr_start_us(self.measured_alr_start_us());
        self.probe_controller.set_video_stalled(is_video_stalled);

        self.may_notify_target_bitrate(now_us);
        self.may_send_pending_probe(now_us);
        self.may_probe_after_outage(now_us);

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

    /// Same as above about the feedback.
    fn is_video_stalled(&self, now_us: i64) -> bool {
        self.first_transport_feedback_received
            && self
                .last_video_sent_us
                .is_some_and(|last_us| now_us - last_us > MEASURES_TIMEOUT_US)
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
            target_bitrate: self.available_bitrate(),
            estimated_bitrate: self.estimated_bitrate(),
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

        // NOTE: Not the target one. If it is lower to drain a queue, that is not a drop of the estimate.
        let configs = self.probe_controller.set_estimated_bitrate(
            current.estimated_bitrate,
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

        if self.delay_based_bwe.last_state() != BandwidthUsage::Normal
            || self.l4s_controller.is_congested()
            || self.standing_queue.is_draining()
        {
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
    use super::SenderTransportCongestionControllerEvent::{
        CongestedLink, SendProbePacket, TargetBitrate,
    };
    use super::*;
    use crate::rtc::bwe::ccfb_generator::CcfbGenerator;
    use crate::rtc::bwe::pacer::{Pacer, PacketPriority};
    use crate::rtc::bwe::receiver_transport_congestion_controller::ReceivedRtpPacket;
    use crate::rtc::bwe::types::SentPacket;
    use crate::rtc::rtcp::{CcfbArrival, CcfbStream, Packet, TransportWideCcBuilder};

    const START_US: i64 = 100_000_000;
    const REMOTE_US: i64 = 1_000_000_000_000;
    const START_BITRATE: i64 = 300_000;
    const MIN_BITRATE: i64 = 30_000;
    const PACKET_LEN: usize = 1024;

    fn packet(sequence_number: u16, len: usize) -> OutgoingRtpPacket {
        OutgoingRtpPacket {
            ssrc: 1,
            sequence_number,
            len,
            is_audio: false,
            is_retransmission: false,
            has_transport_wide_cc: true,
        }
    }

    struct Simulation {
        controller: SenderTransportCongestionController,
        now_us: i64,
        targets: Vec<i64>,
        congested_link_bitrates: Vec<i64>,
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
                    enable_l4s: true,
                },
                START_US,
            );

            controller.set_transport_feedback(TransportFeedback::TransportCc);

            Self {
                controller,
                now_us: START_US,
                targets: Vec::new(),
                congested_link_bitrates: Vec::new(),
                probes: Vec::new(),
            }
        }

        fn handle_timeout(&mut self) {
            self.controller.handle_timeout(self.now_us);

            while let Some(event) = self.controller.poll_event() {
                match event {
                    TargetBitrate(bitrate) => self.targets.push(bitrate),
                    CongestedLink(bitrate) => self.congested_link_bitrates.push(bitrate),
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
                .on_packet_to_be_sent(&packet(0, PACKET_LEN), self.now_us)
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
        let mut prepare = |is_audio, has_transport_wide_cc| {
            simulation.controller.on_packet_to_be_sent(
                &OutgoingRtpPacket {
                    is_audio,
                    has_transport_wide_cc,
                    ..packet(0, 1000)
                },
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
                prepare(is_audio, has_transport_wide_cc),
                PacketToBeSent {
                    abs_send_time: abs_send_time.filter(|_| !is_audio),
                    sequence_number,
                    ecn: Ecn::NotEct,
                }
            );
        }

        simulation
            .controller
            .set_transport_feedback(TransportFeedback::None);
        assert_eq!(
            simulation
                .controller
                .on_packet_to_be_sent(&packet(0, 1000), START_US)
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

    /// Of a packet that is sent now.
    fn report_delay(
        controller: &mut SenderTransportCongestionController,
        queue_us: i64,
        is_congested: bool,
        now_us: i64,
    ) {
        let packet = ReceivedPacket {
            sent_packet: SentPacket {
                send_time_us: now_us,
                ..Default::default()
            },
            receive_time_us: REMOTE_US + now_us + queue_us,
        };

        controller
            .standing_queue
            .handle_feedback(&[packet], None, 1_000_000, is_congested, now_us);
    }

    /// Lets the controller know that there is a queue, after some seconds without it.
    fn fill_queue(controller: &mut SenderTransportCongestionController, queue_us: i64) -> i64 {
        let mut now_us = START_US;

        for index in 0..200 {
            let queue_us = if index < 100 { 0 } else { queue_us };

            report_delay(controller, queue_us, index >= 100, now_us);
            now_us += 10_000;
        }

        assert!(controller.standing_queue.is_draining());

        now_us
    }

    #[test]
    fn draining_the_queue_is_not_a_drop_of_the_estimate() {
        let mut simulation = Simulation::new();
        let controller = &mut simulation.controller;

        controller.set_network_available(true, START_US);

        for bitrate in [2_000_000, 800_000] {
            controller.target_rate_controller.set_send_bitrate(bitrate);
            controller.may_notify_target_bitrate(START_US);
        }

        let now_us = fill_queue(controller, 250_000);

        controller.may_notify_target_bitrate(now_us);
        assert_eq!(controller.estimated_bitrate(), 800_000);
        assert!(controller.available_bitrate() < 500_000);

        controller.standing_queue.update(now_us + 1_000_000);
        controller.may_notify_target_bitrate(now_us);
        controller.probe_controller.set_alr_start_us(Some(now_us));
        // The initial probes are over.
        let _ = controller.probe_controller.process(now_us);

        // The one before the real drop.
        let configs = controller.probe_controller.request_probe(now_us);

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].target_bitrate, 1_700_000);
    }

    #[test]
    fn it_probes_once_the_queue_is_drained() {
        let mut simulation = Simulation::new();
        let controller = &mut simulation.controller;

        controller.set_network_available(true, START_US);

        for bitrate in [2_000_000, 800_000] {
            controller.target_rate_controller.set_send_bitrate(bitrate);
            controller.may_notify_target_bitrate(START_US);
        }

        let now_us = fill_queue(controller, 250_000);
        let _ = controller.probe_controller.process(now_us);

        controller.may_notify_target_bitrate(now_us);
        controller.probe_controller.set_alr_ended_us(now_us);
        controller.is_probe_pending = true;
        controller.may_send_pending_probe(now_us);
        assert!(controller.is_probe_pending);

        // Nothing else was sent, so it is empty.
        controller.process(now_us + 300_000);
        assert!(!controller.is_probe_pending);
        // It was already done.
        controller.probe_controller.set_alr_ended_us(now_us);
        assert!(controller
            .probe_controller
            .request_probe(now_us + 300_000)
            .is_empty());
    }

    #[test]
    fn the_minimum_bitrate_is_kept_while_the_queue_is_drained() {
        let mut simulation = Simulation::new();
        let controller = &mut simulation.controller;

        controller.set_bitrate_limits(700_000, 5_000_000, START_US);
        controller
            .target_rate_controller
            .set_send_bitrate(1_000_000);
        fill_queue(controller, 400_000);
        assert_eq!(controller.available_bitrate(), 700_000);
    }

    #[test]
    fn pending_probes_wait_until_there_is_no_congestion() {
        let mut simulation = Simulation::new();
        let controller = &mut simulation.controller;

        controller.set_network_available(true, START_US);
        controller.is_probe_pending = true;
        controller.last_sent_us = Some(START_US);
        let now_us = fill_queue(controller, 250_000);

        controller.may_send_pending_probe(START_US);
        assert!(controller.is_probe_pending);
        controller.standing_queue.update(now_us + 1_000_000);
        controller.may_send_pending_probe(START_US);
        assert!(!controller.is_probe_pending);

        // It was about the previous path.
        controller.is_probe_pending = true;
        controller.path_changed(START_US);
        assert!(!controller.is_probe_pending);
    }

    #[test]
    fn a_burst_is_not_congestion() {
        for (queue_us, is_link_full) in [(0, false), (250_000, true)] {
            let mut simulation = Simulation::new();
            let controller = &mut simulation.controller;
            let mut now_us = START_US;

            for _ in 0..100 {
                report_delay(controller, 0, false, now_us);
                now_us += 10_000;
            }

            for _ in 0..30 {
                controller.standing_queue.packet_sent(1200, now_us);
            }

            report_delay(controller, queue_us, queue_us > 0, now_us - 1);
            assert!(controller.standing_queue.is_long());
            assert_eq!(controller.is_link_full(now_us), is_link_full);
        }
    }

    #[test]
    fn an_outage_is_not_congestion_unless_it_lasts() {
        let mut simulation = Simulation::new();
        let controller = &mut simulation.controller;
        let now_us = fill_queue(controller, 250_000);

        assert!(controller.is_link_full(now_us));
        controller.outage_detector.handle_report(
            LinkReport {
                num_packets: 20,
                num_lost_packets: 20,
                delay_state: BandwidthUsage::Normal,
                target_bitrate: 1_000_000,
                max_bitrate: 5_000_000,
            },
            now_us,
        );
        assert!(!controller.is_link_full(now_us));
        assert!(!controller.may_send_more(now_us));
        assert!(controller.is_link_full(now_us + 1_100_000));
    }

    #[test]
    fn what_was_measured_is_forgotten_if_the_path_changes() {
        let mut simulation = Simulation::new();
        let controller = &mut simulation.controller;
        let now_us = fill_queue(controller, 250_000);

        assert!(controller.available_bitrate() < controller.estimated_bitrate());
        controller.path_changed(now_us);
        assert_eq!(
            controller.available_bitrate(),
            controller.estimated_bitrate()
        );
        assert!(!controller.standing_queue.is_long());
    }

    #[test]
    fn what_was_delivered_before_an_outage_does_not_count() {
        let mut simulation = Simulation::new();
        let controller = &mut simulation.controller;

        controller.delivered_bitrates = (0..10)
            .map(|index| {
                let bitrate = if index < 4 { 50_000 } else { 2_000_000 + index };

                (START_US + index * 50_000, bitrate)
            })
            .collect();

        let now_us = START_US + 500_000;
        let sustained = |since_ms: i64| {
            controller.sustained_delivered_bitrate(START_US + since_ms * 1000, now_us)
        };

        assert_eq!(sustained(-1), Some(50_000));
        assert_eq!(sustained(150), Some(2_000_004));
        // For too short.
        assert_eq!(sustained(200), None);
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

    /// Relay with a queue between the SFU and a receiver that reports every 50 milliseconds, or as
    /// told by RFC 8888.
    struct Relay {
        simulation: Simulation,
        capacity: Option<i64>,
        /// Everything is lost.
        is_down: bool,
        /// When the relay ends sending what it has.
        busy_until_us: i64,
        /// `None` if transport-cc is used.
        ccfb_generator: Option<CcfbGenerator>,
        next_rtp_sequence_number: u16,
        /// Packets are marked if they have to wait for longer than this, if set.
        marking_threshold_us: Option<i64>,
        /// Whether the path removes the marks.
        is_bleaching: bool,
        /// Lengths of the packets of the frames that were not sent yet.
        pacer: Pacer<usize>,
        num_marked: usize,
        /// Longest time waited by a packet.
        max_queue_us: i64,
        /// Arrival time and sequence number of the packets which are not reported yet.
        arrivals: VecDeque<(i64, u16, ReceivedRtpPacket)>,
        /// Bitrates of the layers, of which only one is sent.
        layers: Vec<i64>,
        next_feedback_us: i64,
        /// First sequence number of the next report.
        next_reported: Option<u16>,
        next_frame_us: i64,
        /// `None` if there is no audio.
        next_audio_us: Option<i64>,
        /// The delay changes up to this much, in both directions, every 20 milliseconds.
        jitter_us: i64,
        jitter_offset_us: i64,
        next_jitter_us: i64,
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
                is_down: false,
                busy_until_us: 0,
                ccfb_generator: None,
                next_rtp_sequence_number: 0,
                marking_threshold_us: None,
                is_bleaching: false,
                pacer: Pacer::default(),
                num_marked: 0,
                max_queue_us: 0,
                arrivals: VecDeque::new(),
                layers: layers.to_vec(),
                next_feedback_us: START_US,
                next_reported: None,
                next_frame_us: START_US,
                next_audio_us: None,
                jitter_us: 0,
                jitter_offset_us: 0,
                next_jitter_us: START_US,
                random: seed,
            }
        }

        /// Same as above with RFC 8888.
        fn with_ccfb(layers: &[i64], seed: u32) -> Self {
            let mut relay = Self::new(layers, seed);

            relay
                .simulation
                .controller
                .set_transport_feedback(TransportFeedback::Ccfb);
            relay.ccfb_generator = Some(CcfbGenerator::new(1200, 1, REMOTE_US));

            relay
        }

        fn send(&mut self, packet_len: usize, is_audio: bool) {
            let now_us = self.simulation.now_us;
            let controller = &mut self.simulation.controller;
            let packet = OutgoingRtpPacket {
                is_audio,
                ..packet(self.next_rtp_sequence_number, packet_len)
            };
            let extensions = controller.on_packet_to_be_sent(&packet, now_us);

            self.next_rtp_sequence_number = self.next_rtp_sequence_number.wrapping_add(1);
            controller.on_packet_sent(extensions.sequence_number, packet_len, now_us);
            self.deliver(packet.ssrc, packet.sequence_number, packet_len, extensions);
        }

        fn deliver(
            &mut self,
            ssrc: u32,
            sequence_number: u16,
            len: usize,
            extensions: PacketToBeSent,
        ) {
            let now_us = self.simulation.now_us;
            let queue_us = self.busy_until_us - now_us;
            let mut ecn = extensions.ecn;

            if self.is_down {
                return;
            }

            self.max_queue_us = self.max_queue_us.max(queue_us);

            if self.is_bleaching {
                ecn = Ecn::NotEct;
            } else if ecn == Ecn::Ect1 && self.marking_threshold_us.is_some_and(|us| queue_us > us)
            {
                ecn = Ecn::Ce;
                self.num_marked += 1;
            }

            if let Some(capacity) = self.capacity {
                if self.busy_until_us - now_us > Self::MAX_QUEUE_US {
                    return;
                }

                self.busy_until_us =
                    self.busy_until_us.max(now_us) + len as i64 * 8_000_000 / capacity;
            } else {
                self.busy_until_us = self.busy_until_us.max(now_us) + 20;
            }

            // Packets are not reordered.
            let arrival_us = self
                .arrivals
                .back()
                .map_or(0, |(arrival_us, ..)| *arrival_us)
                .max(self.busy_until_us + Self::DELAY_US + self.jitter_offset());

            self.arrivals.push_back((
                arrival_us,
                extensions.sequence_number.unwrap() as u16,
                ReceivedRtpPacket {
                    ssrc,
                    sequence_number,
                    marker: false,
                    ecn,
                    is_video: true,
                    len,
                    payload_len: len,
                    wide_sequence_number: None,
                    abs_send_time: None,
                },
            ));
        }

        fn next_random(&mut self) -> i64 {
            self.random = self
                .random
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223);

            i64::from(self.random >> 16)
        }

        fn jitter_offset(&mut self) -> i64 {
            while self.jitter_us > 0 && self.next_jitter_us <= self.simulation.now_us {
                self.next_jitter_us += 20_000;
                self.jitter_offset_us =
                    self.next_random() * 2 * self.jitter_us / 0xFFFF - self.jitter_us;
            }

            self.jitter_offset_us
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
                    self.deliver(packet.ssrc, packet.sequence_number, packet.len, extensions);
                }

                if self.simulation.now_us >= self.next_frame_us {
                    self.next_frame_us += Self::FRAME_US;

                    // Sizes of the frames vary up to 30%.
                    let percentage = 70 + self.next_random() % 61;

                    self.send_frame(
                        self.sent_bitrate() * Self::FRAME_US / 8_000_000 * percentage / 100,
                    );
                }

                while let Some(len) = self.pacer.pop(
                    self.simulation.controller.available_bitrate(),
                    self.simulation.now_us,
                ) {
                    self.send(len, /*is_audio*/ false);
                }

                if let Some(next_audio_us) = &mut self.next_audio_us {
                    if self.simulation.now_us >= *next_audio_us {
                        *next_audio_us += 20_000;
                        self.send(100, /*is_audio*/ true);
                    }
                }

                if self.ccfb_generator.is_some() {
                    self.report_ccfb();
                } else if self.simulation.now_us >= self.next_feedback_us {
                    self.next_feedback_us += 50_000;
                    self.report();
                }
            }

            self.simulation.controller.available_bitrate()
        }

        /// All its packets arrive together.
        fn send_frame(&mut self, mut len: i64) {
            while len > 0 {
                let packet_len = len.min(1200) as usize;

                len -= packet_len as i64;

                if self.simulation.controller.must_pace(self.simulation.now_us)
                    || !self.pacer.is_empty()
                {
                    self.pacer
                        .push(packet_len, packet_len, PacketPriority::Media);
                } else {
                    self.send(packet_len, /*is_audio*/ false);
                }
            }
        }

        /// The receiver is always seen as it was some time ago.
        fn report_ccfb(&mut self) {
            let now_us = self.simulation.now_us;
            let remote_us = now_us - Self::DELAY_US;
            let generator = self.ccfb_generator.as_mut().unwrap();
            let mut feedback = Vec::new();

            while let Some((arrival_us, _, packet)) = self
                .arrivals
                .pop_front_if(|(arrival_us, ..)| *arrival_us <= remote_us)
            {
                feedback.extend(generator.receive_packet(&packet, arrival_us, remote_us));
            }

            feedback.extend(generator.handle_timeout(remote_us));

            for feedback in feedback {
                self.simulation.controller.handle_ccfb(&feedback, now_us);
            }
        }

        fn report(&mut self) {
            let now_us = self.simulation.now_us;
            let count = self
                .arrivals
                .iter()
                .take_while(|(arrival_us, ..)| *arrival_us + Self::DELAY_US <= now_us)
                .count();
            let mut arrivals = self.arrivals.drain(..count);
            let Some((arrival_us, sequence_number, _)) = arrivals.next() else {
                return;
            };
            let remote_us = |arrival_us: i64| REMOTE_US + arrival_us - START_US;
            let mut builder = TransportWideCcBuilder::new(1200, true);

            // What was lost since the previous one is also reported.
            builder.set_base(
                self.next_reported.unwrap_or(sequence_number),
                remote_us(arrival_us),
            );
            assert!(builder.add_received_packet(sequence_number, remote_us(arrival_us)));
            self.next_reported = Some(sequence_number.wrapping_add(1));

            for (arrival_us, sequence_number, _) in arrivals {
                assert!(builder.add_received_packet(sequence_number, remote_us(arrival_us)));
                self.next_reported = Some(sequence_number.wrapping_add(1));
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

    /// The link almost disappears for a while. What was measured meanwhile must not prevail over the
    /// bursts that are sent later.
    #[test]
    fn video_comes_back_soon_after_an_outage() {
        for has_audio in [false, true] {
            for seed in 1..=8 {
                let mut relay = Relay::new(&[150_000, 500_000, 1_500_000], seed);

                relay.next_audio_us = has_audio.then_some(START_US);
                relay.run(10_000_000);
                relay.capacity = Some(30_000);
                relay.run(1_700_000);
                relay.capacity = Some(2_300_000);

                relay.run(3_500_000);
                assert!(relay.sent_bitrate() > 0, "{has_audio} {seed}");
                relay.run(10_000_000);
                assert_eq!(relay.sent_bitrate(), 1_500_000, "{has_audio} {seed}");
            }
        }
    }

    /// The estimate does not change meanwhile since nothing is reported. But some seconds later, once less than before
    /// was delivered, what was lost looked like the consequence of sending more than that.
    #[test]
    fn what_is_lost_in_an_outage_does_not_lower_the_target_later() {
        for (outage_us, bitrate, retransmissions_us, last_bitrate) in [
            (3_000_000, 1_250_000, 2_000_000, 1_250_000),
            (1_000_000, 1_600_000, 1_000_000, 700_000),
        ] {
            for seed in 1..=8 {
                let mut relay = Relay::new(&[bitrate], seed);

                relay.next_audio_us = Some(START_US);
                relay.capacity = Some(2_600_000);
                relay.run(20_000_000);
                relay.is_down = true;
                relay.run(outage_us);
                relay.is_down = false;
                relay.layers = vec![2_200_000];
                relay.run(retransmissions_us);
                relay.layers = vec![last_bitrate];

                let lowest = (0..40).map(|_| relay.run(100_000)).min().unwrap();

                assert!(lowest > 2_000_000, "{outage_us} {seed} {lowest}");
            }
        }
    }

    /// Jitter is not congestion.
    ///
    /// https://github.com/versatica/mediasoup/issues/2045
    #[test]
    fn jitter_does_not_limit_the_target() {
        for seed in 1..=8 {
            let mut relay = Relay::new(&[190_000, 440_000, 1_540_000], seed);

            relay.next_audio_us = Some(START_US);
            relay.jitter_us = 20_000;
            relay.run(30_000_000);

            let average = (0..90)
                .map(|_| {
                    relay.run(1_000_000);
                    relay.sent_bitrate()
                })
                .sum::<i64>()
                / 90;

            assert!(average > 1_000_000, "{seed}: {average}");
        }
    }

    /// Whether the highest layer sent during the last second would not fit in the link at some instant of
    /// the next ones, as far as it is known.
    fn exceeds_the_link(relay: &mut Relay, duration_us: i64) -> bool {
        let mut sent = VecDeque::new();
        let mut exceeds = false;

        for _ in 0..duration_us / 50_000 {
            sent.push_back(relay.sent_bitrate());
            relay.run(50_000);

            if sent.len() > 20 {
                sent.pop_front();
            }

            let link_bitrates = std::mem::take(&mut relay.simulation.congested_link_bitrates);

            exceeds |= link_bitrates
                .iter()
                .any(|bitrate| Some(bitrate) < sent.iter().max());
        }

        exceeds
    }

    #[test]
    fn link_bitrate_during_congestion_and_jitter() {
        for seed in 1..=8 {
            let mut relay = Relay::new(&[190_000, 440_000, 1_540_000], seed);

            relay.jitter_us = 25_000;
            relay.run(10_000_000);
            assert!(!exceeds_the_link(&mut relay, 120_000_000), "{seed}");
            relay.jitter_us = 0;
            relay.run(5_000_000);
            relay.capacity = Some(500_000);
            assert!(exceeds_the_link(&mut relay, 1_500_000), "{seed}");
        }
    }

    #[test]
    fn the_target_follows_the_link_with_ccfb() {
        for seed in 1..=8 {
            let mut relay = Relay::with_ccfb(&[250_000, 900_000, 2_000_000], seed);

            assert!(relay.run(10_000_000) >= 2_000_000);
            relay.capacity = Some(900_000);

            let limited = relay.run(20_000_000);

            assert!((250_000..1_200_000).contains(&limited), "{limited}");
            relay.capacity = None;
            assert!(relay.run(30_000_000) >= 2_000_000);
            assert!(relay.simulation.controller.must_mark());
        }
    }

    /// Bitrate in many small steps, so that the queue depends on the estimate and not on the layers.
    fn fine_layers() -> Vec<i64> {
        (1..=60).map(|step| step * 50_000).collect()
    }

    /// The router asks for less before the queue grows, without wasting the link.
    #[test]
    fn l4s_keeps_the_queue_short() {
        const CAPACITY: i64 = 1_500_000;

        // Longest time in the queue, bitrate and number of marked packets.
        let average = |marking_threshold_us, seed| {
            let mut relay = Relay::with_ccfb(&fine_layers(), seed);

            relay.capacity = Some(CAPACITY);
            relay.marking_threshold_us = marking_threshold_us;

            if marking_threshold_us.is_none() {
                relay.simulation.controller.ect1_policy = None;
            }

            relay.run(20_000_000);
            relay.num_marked = 0;

            let (mut queue_us, mut bitrate) = (0, 0);

            for _ in 0..100 {
                relay.max_queue_us = 0;
                relay.run(400_000);
                bitrate += relay.sent_bitrate();
                queue_us += relay.max_queue_us;
            }

            (queue_us / 100, bitrate / 100, relay.num_marked)
        };

        for seed in 1..=4 {
            let without_l4s = average(None, seed);
            // The usual one of these routers.
            let with_l4s = average(Some(1000), seed);

            assert_eq!(without_l4s.2, 0);
            assert!(with_l4s.2 > 0);
            assert!(
                with_l4s.0 < without_l4s.0 / 4,
                "{with_l4s:?} {without_l4s:?}"
            );
            assert!(
                (CAPACITY * 6 / 10..CAPACITY).contains(&with_l4s.1),
                "{with_l4s:?} {without_l4s:?}"
            );
        }
    }

    /// The bursts of the frames are not taken as congestion.
    #[test]
    fn l4s_does_not_limit_media_that_fits() {
        for (capacity, bitrate) in [
            (1_500_000, 600_000),
            (3_000_000, 1_500_000),
            (5_000_000, 3_000_000),
            (20_000_000, 3_000_000),
        ] {
            for seed in 1..=4 {
                let mut relay =
                    Relay::with_ccfb(&fine_layers()[..(bitrate / 50_000) as usize], seed);

                relay.capacity = Some(capacity);
                relay.marking_threshold_us = Some(1000);
                relay.run(20_000_000);

                let average = (0..100)
                    .map(|_| {
                        relay.run(200_000);
                        relay.sent_bitrate()
                    })
                    .sum::<i64>()
                    / 100;

                assert!(relay
                    .simulation
                    .controller
                    .must_pace(relay.simulation.now_us));
                assert!(
                    average > bitrate * 95 / 100,
                    "{capacity} {bitrate} {average}"
                );
            }
        }
    }

    #[test]
    fn packets_are_not_marked_unless_enabled() {
        let mut relay = Relay::with_ccfb(&fine_layers(), 1);

        relay.simulation.controller.ect1_policy = None;
        relay.capacity = Some(1_500_000);
        relay.marking_threshold_us = Some(0);
        relay.run(5_000_000);
        assert_eq!(relay.num_marked, 0);
        assert!(relay.max_queue_us > 0);
    }

    #[test]
    fn marks_are_not_sent_if_the_path_removes_them() {
        let mut relay = Relay::with_ccfb(&fine_layers(), 1);

        relay.is_bleaching = true;
        relay.run(2_000_000);
        assert!(!relay.simulation.controller.must_mark());
        // It still works.
        assert!(relay.run(20_000_000) > 2_000_000);

        // The new path may be better.
        let now_us = relay.simulation.now_us;

        relay.simulation.controller.path_changed(now_us);
        relay.is_bleaching = false;
        relay.run(5_000_000);
        assert!(relay.simulation.controller.must_mark());
    }

    /// Otherwise the burst would measure what the media leaves.
    #[test]
    fn media_sent_during_a_burst_is_part_of_it() {
        let mut simulation = Simulation::new();
        let cluster_of = |simulation: &mut Simulation| {
            let id = simulation.send();

            simulation
                .controller
                .send_packet_history
                .retrieve_packet(id)
                .unwrap()
                .probe_cluster
        };

        assert_eq!(cluster_of(&mut simulation), None);

        let now_us = simulation.now_us;
        let controller = &mut simulation.controller;

        controller.probing_scheduler.create_probe_clusters(
            &[ProbeClusterConfig {
                id: 7,
                at_us: now_us,
                target_bitrate: 3_000_000,
                target_duration_us: 15_000,
                min_probe_delta_us: 2000,
                target_probe_count: 5,
            }],
            now_us,
        );
        // It did not start yet.
        assert_eq!(cluster_of(&mut simulation), None);
        simulation.controller.handle_timeout(now_us);

        let cluster = cluster_of(&mut simulation).unwrap();

        assert_eq!((cluster.id, cluster.is_probe), (7, false));

        while let Some(next_us) = simulation.controller.probing_scheduler.next_timeout() {
            simulation.controller.handle_timeout(next_us);
        }

        assert_eq!(cluster_of(&mut simulation), None);
    }

    #[test]
    fn video_is_paced_while_there_is_feedback() {
        let mut simulation = Simulation::new();
        let must_pace =
            |simulation: &Simulation| simulation.controller.must_pace(simulation.now_us);

        // It was negotiated but it may never come.
        simulation.send();
        assert!(!must_pace(&simulation));

        simulation.transmit(100_000, 0);
        assert!(must_pace(&simulation));
        // Nothing was sent, so there is nothing to report.
        simulation.now_us += 60_000_000;
        assert!(must_pace(&simulation));

        for (elapsed_us, expected) in [
            (0, true),
            (FEEDBACK_TIMEOUT_US - 1, true),
            (1, false),
            (1_000_000, false),
        ] {
            simulation.now_us += elapsed_us;
            simulation.send();
            assert_eq!(must_pace(&simulation), expected, "{elapsed_us}");
        }

        simulation.transmit(100_000, 0);
        assert!(must_pace(&simulation));
        simulation
            .controller
            .set_transport_feedback(TransportFeedback::None);
        assert!(!must_pace(&simulation));
    }

    /// Feedback of the mechanism that is not in use.
    #[test]
    fn other_feedback_is_ignored() {
        let mut simulation = Simulation::new();
        let ccfb = |sequence_number| {
            let mut stream = CcfbStream::new(1, sequence_number);

            stream.push(Some(CcfbArrival {
                ecn: Ecn::Ect1,
                offset_us: Some(0),
            }));

            Ccfb {
                sender_ssrc: 1,
                streams: vec![stream],
                report_timestamp: 1,
            }
        };
        let is_known = |simulation: &mut Simulation, id| {
            simulation.controller.send_packet_history.contains(id)
        };

        let first = simulation.send();

        simulation.controller.handle_ccfb(&ccfb(0), START_US);
        assert!(is_known(&mut simulation, first));

        simulation
            .controller
            .set_transport_feedback(TransportFeedback::Ccfb);

        let second = simulation.send();

        simulation
            .controller
            .handle_transport_wide_cc_feedback(&feedback(&[second as u16], REMOTE_US), START_US);
        assert!(is_known(&mut simulation, second));
        simulation.controller.handle_ccfb(&ccfb(0), START_US);
        assert!(!is_known(&mut simulation, second));
    }
}
