//! Bandwidth estimation of a Transport.

use super::SendOutcome;
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::protocol::TransportOptions;
use crate::rtc::bwe::bitrate_allocator::BitrateAllocator;
use crate::rtc::bwe::pacer::{Pacer, PacketPriority};
use crate::rtc::bwe::probe_packet_generator::ProbePacket;
use crate::rtc::bwe::receiver_transport_congestion_controller::{
    ReceivedRtpPacket, ReceiverTransportCongestionController,
};
use crate::rtc::bwe::retransmission_limiter::RetransmissionLimiter;
use crate::rtc::bwe::sender_transport_congestion_controller::{
    OutgoingRtpPacket, PacketToBeSent, SenderTransportCongestionController,
    SenderTransportCongestionControllerOptions, TransportFeedback,
};
use crate::rtc::consts::{
    BWE_PROBE_RTP_CLOCK_RATE, BWE_PROBE_RTP_CNAME, BWE_PROBE_RTP_MID, BWE_PROBE_RTP_PAYLOAD_TYPE,
    BWE_PROBE_RTP_SSRC, OUTGOING_RTCP_PACKET_MAX_SIZE,
};
use crate::rtc::ecn::Ecn;
use crate::rtc::keys::ConsumerKey;
use crate::rtc::producer::mapped_extension_id;
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::{Extension, Packet};
use crate::rtc::rtp::parameters::{
    CodecMimeType, ExtensionMapping, MediaKind, RtpHeaderExtensionUri,
};
use crate::rtc::rtp::rtp_stream::RtpStreamParams;
use crate::rtc::rtp::rtp_stream_send::RtpStreamSend;
use crate::types::{MimeType, MimeTypeVideo, TransportStats};
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Transport";

const ABSOLUTE_MIN_BITRATE: i64 = 30_000;
const ABSOLUTE_MAX_BITRATE: i64 = 1_000_000_000;
const DEFAULT_INITIAL_AVAILABLE_OUTGOING_BITRATE: i64 = 600_000;

pub(crate) struct Sender {
    pub(crate) controller: SenderTransportCongestionController,
    /// Stream of the probe packets.
    pub(crate) probator: RtpStreamSend,
    retransmission_limiter: RetransmissionLimiter,
}

/// What depends on the state of the Transport when a controller is needed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TransportState {
    pub(crate) connected: bool,
    pub(crate) has_consumers: bool,
    pub(crate) packet_overhead: usize,
    pub(crate) rtcp_ssrc: u32,
    /// Difference between NTP time and the clock of the Worker.
    pub(crate) ntp_offset_us: i64,
}

/// Mechanisms supported by what is negotiated by a Consumer or Producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct BweSupport {
    pub(crate) transport_cc: bool,
    pub(crate) remb: bool,
    /// RFC 8888.
    pub(crate) ccfb: bool,
}

/// What is supported by all the Consumers or Producers of a Transport.
#[derive(Debug, Clone, Copy, Default)]
struct TransportSupport {
    /// By any of them, even if it is already closed.
    any: BweSupport,
    num_entities: usize,
    num_with_ccfb: usize,
}

impl TransportSupport {
    fn add(&mut self, support: BweSupport) {
        self.any.transport_cc |= support.transport_cc;
        self.any.remb |= support.remb;
        self.any.ccfb |= support.ccfb;
        self.num_entities += 1;
        self.num_with_ccfb += usize::from(support.ccfb);
    }

    fn remove(&mut self, support: BweSupport) {
        self.num_entities -= 1;
        self.num_with_ccfb -= usize::from(support.ccfb);
    }

    fn supports_any(&self) -> bool {
        self.any.transport_cc || self.any.remb || self.any.ccfb
    }

    /// RFC 8888 reports about all the packets of the transport, so browsers only use it if all their
    /// media sections agree. Then it prevails over the others.
    fn uses_ccfb(&self) -> bool {
        self.num_entities > 0 && self.num_with_ccfb == self.num_entities
    }

    fn transport_feedback(&self) -> TransportFeedback {
        if self.uses_ccfb() {
            TransportFeedback::Ccfb
        } else if self.any.transport_cc {
            TransportFeedback::TransportCc
        } else {
            TransportFeedback::None
        }
    }
}

/// Packet of a Consumer that waits to be sent.
pub(crate) struct PacedPacket {
    pub(crate) consumer: ConsumerKey,
    pub(crate) packet: Box<Packet>,
    pub(crate) stream_index: usize,
    pub(crate) is_retransmission: bool,
}

pub(crate) struct Bwe {
    /// Both given by the application and by the kind of Transport.
    enabled: bool,
    pub(crate) sender: Option<Sender>,
    pub(crate) receiver: Option<ReceiverTransportCongestionController>,
    pub(crate) allocator: BitrateAllocator,
    pub(crate) outgoing_desired_bitrate: i64,
    pub(crate) min_outgoing_bitrate: i64,
    pub(crate) max_outgoing_bitrate: i64,
    initial_available_outgoing_bitrate: i64,
    enable_l4s: bool,
    max_incoming_bitrate: i64,
    send_support: TransportSupport,
    recv_support: TransportSupport,
    pacer: Pacer<PacedPacket>,
    ccfb_messages_sent: u64,
    ccfb_messages_received: u64,
}

impl Bwe {
    pub(super) fn new(options: &TransportOptions, congestion_control_supported: bool) -> Self {
        let mut this = Self {
            enabled: options.enable_bwe && congestion_control_supported,
            sender: None,
            receiver: None,
            allocator: BitrateAllocator::default(),
            outgoing_desired_bitrate: 0,
            min_outgoing_bitrate: options
                .min_outgoing_bitrate
                .map_or(ABSOLUTE_MIN_BITRATE, to_bitrate),
            max_outgoing_bitrate: options
                .max_outgoing_bitrate
                .map_or(ABSOLUTE_MAX_BITRATE, to_bitrate),
            initial_available_outgoing_bitrate: options
                .initial_available_outgoing_bitrate
                .map_or(DEFAULT_INITIAL_AVAILABLE_OUTGOING_BITRATE, to_bitrate),
            enable_l4s: options.enable_l4s,
            max_incoming_bitrate: options
                .max_incoming_bitrate
                .map_or(ABSOLUTE_MAX_BITRATE, to_bitrate),
            send_support: TransportSupport::default(),
            recv_support: TransportSupport::default(),
            pacer: Pacer::default(),
            ccfb_messages_sent: 0,
            ccfb_messages_received: 0,
        };

        this.fix_limits();
        this
    }

    fn fix_limits(&mut self) {
        let clamp = |bitrate: i64| bitrate.clamp(ABSOLUTE_MIN_BITRATE, ABSOLUTE_MAX_BITRATE);

        self.max_incoming_bitrate = clamp(self.max_incoming_bitrate);
        self.min_outgoing_bitrate = clamp(self.min_outgoing_bitrate);
        self.max_outgoing_bitrate = clamp(self.max_outgoing_bitrate).max(self.min_outgoing_bitrate);
        self.initial_available_outgoing_bitrate = self
            .initial_available_outgoing_bitrate
            .clamp(self.min_outgoing_bitrate, self.max_outgoing_bitrate);
    }

    /// 0 means no limit, as in the ones below.
    pub(crate) fn set_max_incoming_bitrate(&mut self, bitrate: u64, now_us: i64) {
        self.max_incoming_bitrate = limit(bitrate, ABSOLUTE_MAX_BITRATE);
        self.fix_limits();
        self.apply_max_incoming_bitrate(true, now_us);
    }

    /// It travels to the remote side in a REMB, so it cannot be applied if it is not supported.
    fn apply_max_incoming_bitrate(&mut self, may_be_removed: bool, now_us: i64) {
        let bitrate =
            Some(self.max_incoming_bitrate).filter(|bitrate| *bitrate != ABSOLUTE_MAX_BITRATE);
        let Some(receiver) = &mut self.receiver else {
            return;
        };

        if self.recv_support.any.remb {
            if bitrate.is_some() || may_be_removed {
                receiver.set_max_incoming_bitrate(bitrate, now_us);
            }
        } else if bitrate.is_some() {
            ms_warn_tag!(
                Bwe,
                "SetMaxIncomingBitrate",
                "cannot apply maximum incoming bitrate since remote peer does not support REMB"
            );
        }
    }

    pub(crate) fn set_max_outgoing_bitrate(&mut self, bitrate: u64, now_us: i64) {
        self.max_outgoing_bitrate = limit(bitrate, ABSOLUTE_MAX_BITRATE);
        self.apply_outgoing_limits(now_us);
    }

    pub(crate) fn set_min_outgoing_bitrate(&mut self, bitrate: u64, now_us: i64) {
        self.min_outgoing_bitrate = limit(bitrate, ABSOLUTE_MIN_BITRATE);
        self.apply_outgoing_limits(now_us);
    }

    /// Bitrate that must not be exceeded no matter what the link delivers.
    pub(crate) fn max_bitrate_to_send(&self) -> i64 {
        self.sender
            .as_ref()
            .map_or(i64::MAX, |sender| sender.controller.receiver_limit())
            .min(self.max_outgoing_bitrate)
    }

    pub(crate) fn is_bitrate_measured(&self, now_us: i64) -> bool {
        self.sender
            .as_ref()
            .is_some_and(|sender| sender.controller.is_bitrate_measured(now_us))
    }

    /// Whether the link has just got congested, and somebody was given bitrate because it was not.
    pub(crate) fn must_check_congestion(&self, now_us: i64) -> bool {
        self.allocator.relies_on_free_link()
            && self
                .sender
                .as_ref()
                .is_some_and(|sender| sender.controller.is_link_full(now_us))
    }

    fn apply_outgoing_limits(&mut self, now_us: i64) {
        self.fix_limits();

        if let Some(sender) = &mut self.sender {
            sender.controller.set_bitrate_limits(
                self.min_outgoing_bitrate,
                self.max_outgoing_bitrate,
                now_us,
            );
        }
    }

    pub(crate) fn producer_added(
        &mut self,
        support: BweSupport,
        state: TransportState,
        now_us: i64,
    ) {
        self.recv_support.add(support);

        // It may be the one that brings REMB.
        if !self.may_create_receiver(state, now_us) && self.recv_support.any.remb {
            self.apply_max_incoming_bitrate(false, now_us);
        }

        self.update_receiver_ccfb(state);
    }

    pub(crate) fn producer_removed(&mut self, support: BweSupport, state: TransportState) {
        self.recv_support.remove(support);
        self.update_receiver_ccfb(state);
    }

    fn update_receiver_ccfb(&mut self, state: TransportState) {
        if let Some(receiver) = &mut self.receiver {
            receiver.set_ccfb(self.recv_support.uses_ccfb(), state.ntp_offset_us);
        }
    }

    pub(crate) fn consumer_added(&mut self, support: BweSupport) {
        self.send_support.add(support);
    }

    pub(crate) fn consumer_removed(&mut self, support: BweSupport) {
        self.send_support.remove(support);

        if let Some(sender) = &mut self.sender {
            // There may be feedback in flight about what the last one sent.
            if self.send_support.num_entities > 0 {
                sender
                    .controller
                    .set_transport_feedback(self.send_support.transport_feedback());
            }
        }
    }

    /// Returns the packet if it must be sent right now.
    pub(crate) fn pace(
        &mut self,
        paced: PacedPacket,
        is_audio: bool,
        packet_overhead: usize,
        now_us: i64,
    ) -> Option<PacedPacket> {
        let must_pace = self
            .sender
            .as_ref()
            .is_some_and(|sender| sender.controller.must_pace(now_us));

        // Audio packets are small and they are not sent in bursts, so delaying them is useless.
        if is_audio || (!must_pace && self.pacer.is_empty()) {
            return Some(paced);
        }

        let size = paced.packet.len() + packet_overhead;
        let priority = if paced.is_retransmission {
            PacketPriority::Retransmission
        } else {
            PacketPriority::Media
        };

        self.pacer.push(paced, size, priority);

        None
    }

    /// `None` if the retransmissions must not be limited.
    pub(super) fn retransmission_limiter(
        &mut self,
        packet_overhead: usize,
        now_us: i64,
    ) -> Option<&mut RetransmissionLimiter> {
        // NOTE: Otherwise the bitrate is not measured here, so it may stay well below the real one if
        // there are some losses. REMB just limits it.
        if self.send_support.transport_feedback() == TransportFeedback::None {
            return None;
        }

        let sender = self.sender.as_mut()?;

        // NOTE: While the queue of the link is being drained it is lower than the estimate, on purpose. Otherwise
        // the retransmissions would take what is needed to drain it, and the video would be frozen for longer.
        sender.retransmission_limiter.refill(
            sender.controller.available_bitrate(),
            packet_overhead,
            now_us,
        );

        Some(&mut sender.retransmission_limiter)
    }

    /// Next packet whose time has come.
    pub(crate) fn poll_paced_packet(&mut self, now_us: i64) -> Option<PacedPacket> {
        let controller = &self.sender.as_ref()?.controller;
        let bitrate = if controller.must_pace(now_us) {
            controller.available_bitrate()
        } else {
            // The feedback stopped, so send all those that remain.
            i64::MAX
        };

        self.pacer.pop(bitrate, now_us)
    }

    pub(crate) fn may_create_receiver(&mut self, state: TransportState, now_us: i64) -> bool {
        if !self.enabled
            || self.receiver.is_some()
            || !state.connected
            || !self.recv_support.supports_any()
        {
            return false;
        }

        ms_debug_tag!(
            Bwe,
            "MayCreateReceiver",
            "enabling ReceiverTransportCongestionController"
        );

        let mut receiver = ReceiverTransportCongestionController::new(
            OUTGOING_RTCP_PACKET_MAX_SIZE,
            state.rtcp_ssrc,
        );

        receiver.set_ccfb(self.recv_support.uses_ccfb(), state.ntp_offset_us);

        self.receiver = Some(receiver);
        self.apply_max_incoming_bitrate(false, now_us);

        true
    }

    /// NOTE: Unlike the receiving side, this one does not wait for a Consumer that negotiated anything,
    /// since the loss is reported in the Receiver Reports anyway.
    pub(crate) fn may_create_or_update_sender(&mut self, state: TransportState, now_us: i64) {
        if !self.enabled || !state.connected || !state.has_consumers {
            return;
        }

        let options = SenderTransportCongestionControllerOptions {
            start_bitrate: self.initial_available_outgoing_bitrate,
            min_bitrate: self.min_outgoing_bitrate,
            max_bitrate: self.max_outgoing_bitrate,
            enable_l4s: self.enable_l4s,
        };
        let sender = self.sender.get_or_insert_with(|| {
            ms_debug_tag!(
                Bwe,
                "MayCreateSender",
                "enabling SenderTransportCongestionController"
            );

            Sender {
                controller: SenderTransportCongestionController::new(options, now_us),
                probator: RtpStreamSend::new(probator_params(), Some(BWE_PROBE_RTP_MID), None),
                retransmission_limiter: RetransmissionLimiter::default(),
            }
        });
        let controller = &mut sender.controller;

        controller.set_packet_overhead(state.packet_overhead);
        controller.set_transport_feedback(self.send_support.transport_feedback());
        // Probing only makes sense towards a peer that measures what reaches it.
        // NOTE: This goes before telling that the network is available, which starts the probing.
        controller.set_enable_probing(self.send_support.supports_any());
        controller.set_network_available(true, now_us);
    }

    pub(crate) fn disconnected(&mut self, now_us: i64) {
        self.pacer.clear();

        if let Some(sender) = &mut self.sender {
            sender.controller.set_enable_probing(false);
            sender.controller.set_network_available(false, now_us);
        }
    }

    /// Feedback about what we send.
    pub(crate) fn receive_feedback(&mut self, packet: &rtcp::Packet, now_us: i64) {
        if let rtcp::Packet::Ccfb(_) = packet {
            self.ccfb_messages_received += 1;
        }

        let Some(Sender { controller, .. }) = &mut self.sender else {
            return;
        };

        // NOTE: Regarding the other ones, the controller ignores the one that is not in use.
        match packet {
            rtcp::Packet::Remb(remb) if self.send_support.any.remb => {
                controller.handle_remb(remb.bitrate);
            }
            rtcp::Packet::TransportWideCc(feedback) => {
                controller.handle_transport_wide_cc_feedback(feedback, now_us);
            }
            rtcp::Packet::Ccfb(feedback) => controller.handle_ccfb(feedback, now_us),
            _ => {}
        }
    }

    /// Next RTCP packet with feedback about what we receive.
    pub(crate) fn poll_feedback(&mut self) -> Option<rtcp::Packet> {
        let packet = self.receiver.as_mut()?.poll_event()?;

        if let rtcp::Packet::Ccfb(_) = packet {
            self.ccfb_messages_sent += 1;
        }

        Some(packet)
    }

    /// Packets are sent through another path from now on.
    pub(crate) fn path_changed(&mut self, now_us: i64) {
        if let Some(sender) = &mut self.sender {
            sender.controller.path_changed(now_us);
        }
    }

    pub(crate) fn receive_rtp_packet(
        &mut self,
        packet: &Packet,
        ecn: Ecn,
        kind: Option<MediaKind>,
        now_us: i64,
    ) {
        if let Some(receiver) = &mut self.receiver {
            receiver.receive_rtp_packet(
                &ReceivedRtpPacket {
                    ssrc: packet.ssrc(),
                    sequence_number: packet.sequence_number(),
                    marker: packet.has_marker(),
                    ecn,
                    is_video: kind == Some(MediaKind::Video),
                    len: packet.len(),
                    payload_len: packet.payload_len() + packet.padding_len(),
                    wide_sequence_number: packet.transport_wide_cc01(),
                    abs_send_time: packet.abs_send_time(),
                },
                now_us,
                now_us,
            );
        }
    }

    /// Writes the header extensions of a packet that is about to be sent. Returns its sequence number
    /// for [`Self::packet_sent()`] and its mark.
    pub(super) fn prepare_packet(
        &mut self,
        packet: &mut Packet,
        is_audio: bool,
        is_retransmission: bool,
        now_us: i64,
    ) -> (Option<i64>, Ecn) {
        let Some(sender) = &mut self.sender else {
            return (None, Ecn::NotEct);
        };
        let values = sender.controller.on_packet_to_be_sent(
            &OutgoingRtpPacket {
                ssrc: packet.ssrc(),
                sequence_number: packet.sequence_number(),
                len: packet.len(),
                is_audio,
                is_retransmission,
                has_transport_wide_cc: packet.transport_wide_cc01().is_some(),
            },
            now_us,
        );

        if let Some(abs_send_time) = values.abs_send_time {
            // NOTE: It does nothing if the packet does not have it.
            packet.update_abs_send_time(abs_send_time);
        }

        if let Some(sequence_number) = values.sequence_number {
            // NOTE: Same as above.
            packet.update_transport_wide_cc01(sequence_number as u16);
        }

        (values.sequence_number, values.ecn)
    }

    /// `len` is the length of the packet without protection.
    pub(super) fn packet_sent(
        &mut self,
        sequence_number: Option<i64>,
        len: usize,
        outcome: SendOutcome,
        now_us: i64,
    ) {
        if let (Some(sender), SendOutcome::Sent(_)) = (&mut self.sender, outcome) {
            sender
                .controller
                .on_packet_sent(sequence_number, len, now_us);
        }
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        let sender = self
            .sender
            .as_ref()
            .and_then(|sender| sender.controller.next_timeout());
        let receiver = self
            .receiver
            .as_ref()
            .and_then(ReceiverTransportCongestionController::next_timeout);

        sender
            .into_iter()
            .chain(receiver)
            .chain(self.pacer.next_timeout())
            .chain(self.allocator.next_timeout())
            .min()
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        if let Some(sender) = &mut self.sender {
            if sender
                .controller
                .next_timeout()
                .is_some_and(|timeout| timeout <= now_us)
            {
                sender.controller.handle_timeout(now_us);
            }
        }

        if let Some(receiver) = &mut self.receiver {
            if receiver
                .next_timeout()
                .is_some_and(|timeout| timeout <= now_us)
            {
                receiver.handle_timeout(now_us);
            }
        }
    }

    /// The one that the remote side can send, if known, and the one that can be sent to it.
    pub(super) fn fill_stats(&self, stats: &mut TransportStats) {
        let to_u64 = |bitrate: i64| u64::try_from(bitrate).unwrap_or(0);

        stats.ccfb_messages_sent = self.ccfb_messages_sent;
        stats.ccfb_messages_received = self.ccfb_messages_received;
        stats.available_outgoing_bitrate = self
            .sender
            .as_ref()
            .map(|sender| to_u64(sender.controller.available_bitrate()));
        stats.available_incoming_bitrate = self
            .receiver
            .as_ref()
            .and_then(ReceiverTransportCongestionController::available_bitrate)
            .map(to_u64);
    }
}

fn to_bitrate(bitrate: u64) -> i64 {
    bitrate.min(ABSOLUTE_MAX_BITRATE as u64) as i64
}

fn limit(bitrate: u64, none: i64) -> i64 {
    match bitrate {
        0 => none,
        _ => to_bitrate(bitrate),
    }
}

fn probator_params() -> RtpStreamParams {
    let mut params = RtpStreamParams::new(
        BWE_PROBE_RTP_SSRC,
        BWE_PROBE_RTP_PAYLOAD_TYPE,
        CodecMimeType(MimeType::Video(MimeTypeVideo::Vp8)),
        BWE_PROBE_RTP_CLOCK_RATE,
    );

    BWE_PROBE_RTP_CNAME.clone_into(&mut params.cname);
    params
}

/// Builds a probe packet, whose payload is made of zeroes. `None` if it cannot be built. `mapping` is
/// only given if its header extensions do not have the ids of the Router.
pub(super) fn create_probe_packet(
    description: ProbePacket,
    extensions: PacketToBeSent,
    mapping: Option<&ExtensionMapping>,
) -> Option<Rc<Packet>> {
    use RtpHeaderExtensionUri as Uri;

    let abs_send_time = extensions.abs_send_time.unwrap_or(0).to_be_bytes();
    let wide_seq = (extensions.sequence_number.unwrap_or(0) as u16).to_be_bytes();
    let mut packet = Packet::new();

    packet.set_payload_type(description.payload_type);
    packet.set_ssrc(description.ssrc);
    packet.set_sequence_number(description.sequence_number);
    packet.set_timestamp(description.timestamp);

    let built = packet.set_extensions(&[
        Extension {
            uri: Uri::Mid,
            id: mapped_extension_id::MID,
            value: description.mid.as_bytes(),
        },
        Extension {
            uri: Uri::AbsSendTime,
            id: mapped_extension_id::ABS_SEND_TIME,
            value: &abs_send_time[1..],
        },
        Extension {
            uri: Uri::TransportWideCcDraft01,
            id: mapped_extension_id::TRANSPORT_WIDE_CC_01,
            value: &wide_seq,
        },
    ]) && packet.set_payload(&vec![0; description.payload_len()]);

    if let Some(mapping) = mapping {
        packet.replace_extension_ids(mapping);
    }

    built.then(|| Rc::new(packet))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::bwe::sender_transport_congestion_controller::SenderTransportCongestionControllerEvent;
    use crate::rtc::rtcp::ReportBlock;
    use crate::utils::time::Ntp;

    #[test]
    fn probe_packets_have_the_wanted_length() {
        let packet = create_probe_packet(
            ProbePacket {
                ssrc: BWE_PROBE_RTP_SSRC,
                payload_type: BWE_PROBE_RTP_PAYLOAD_TYPE,
                sequence_number: 7,
                timestamp: 1000,
                len: 1200,
                mid: BWE_PROBE_RTP_MID,
            },
            PacketToBeSent {
                abs_send_time: Some(0x0A_0B0C),
                sequence_number: Some(0x1_0203),
                ecn: Ecn::NotEct,
            },
            None,
        )
        .unwrap();

        assert_eq!(packet.len(), 1200);
        assert_eq!(packet.mid(), Some(BWE_PROBE_RTP_MID));
        assert_eq!(packet.abs_send_time(), Some(0x0A_0B0C));
        assert_eq!(packet.transport_wide_cc01(), Some(0x0203));
    }

    #[test]
    fn probe_packets_have_the_header_extension_ids_of_the_remote_side() {
        use crate::rtc::rtp::parameters::RtpHeaderExtensionParameters;
        use crate::types;
        use RtpHeaderExtensionUri as Uri;

        // The ones of the Router, swapped, and without abs-send-time.
        let parameters = [
            (Uri::Mid, mapped_extension_id::TRANSPORT_WIDE_CC_01),
            (Uri::TransportWideCcDraft01, mapped_extension_id::MID),
        ]
        .map(|(uri, id)| {
            RtpHeaderExtensionParameters::new(types::RtpHeaderExtensionParameters {
                uri,
                id,
                encrypt: None,
                parameters: Default::default(),
            })
            .unwrap()
        });
        let packet = create_probe_packet(
            ProbePacket {
                ssrc: BWE_PROBE_RTP_SSRC,
                payload_type: BWE_PROBE_RTP_PAYLOAD_TYPE,
                sequence_number: 7,
                timestamp: 1000,
                len: 1200,
                mid: BWE_PROBE_RTP_MID,
            },
            PacketToBeSent {
                abs_send_time: Some(0x0A_0B0C),
                sequence_number: Some(0x1_0203),
                ecn: Ecn::NotEct,
            },
            Some(&ExtensionMapping::new(&parameters)),
        )
        .unwrap();
        let packet = Packet::parse(packet.data().to_vec()).unwrap();

        assert_eq!(packet.len(), 1200);
        assert_eq!(
            packet.extension(mapped_extension_id::TRANSPORT_WIDE_CC_01),
            Some(BWE_PROBE_RTP_MID.as_bytes())
        );
        assert_eq!(
            packet.extension(mapped_extension_id::MID),
            Some(&[2, 3][..])
        );
        assert_eq!(packet.extension(mapped_extension_id::ABS_SEND_TIME), None);
    }

    /// Lets a whole burst out. `on_shot` is called before each packet, and also at the end, along with
    /// the current time. Returns the sequence numbers and the time at the end.
    fn run_burst(
        probator: &mut RtpStreamSend,
        mut on_shot: impl FnMut(&mut RtpStreamSend, i64),
    ) -> (Vec<u16>, i64) {
        let mut now_us = 100_000_000;
        let mut controller = SenderTransportCongestionController::new(
            SenderTransportCongestionControllerOptions {
                start_bitrate: 300_000,
                min_bitrate: 30_000,
                max_bitrate: 5_000_000,
                enable_l4s: false,
            },
            now_us,
        );
        let end_us = now_us + 500_000;
        let mut seqs = Vec::new();

        controller.set_transport_feedback(TransportFeedback::TransportCc);
        controller.set_enable_probing(true);
        controller.set_network_available(true, now_us);

        while let Some(next_us) = controller.next_timeout().filter(|us| *us < end_us) {
            now_us = now_us.max(next_us);
            controller.handle_timeout(now_us);

            while let Some(event) = controller.poll_event() {
                if let SenderTransportCongestionControllerEvent::SendProbePacket {
                    packet,
                    extensions,
                } = event
                {
                    let len = packet.len;
                    let packet = create_probe_packet(packet, extensions, None).unwrap();

                    assert_eq!((packet.len(), packet.len() % 4), (len, 0));
                    assert_eq!(
                        packet.transport_wide_cc01(),
                        extensions.sequence_number.map(|seq| seq as u16)
                    );
                    assert_eq!(packet.abs_send_time(), extensions.abs_send_time);
                    on_shot(probator, now_us);
                    assert!(probator.receive_packet(&packet, &packet, None, now_us));
                    seqs.push(packet.sequence_number());
                }
            }
        }

        on_shot(probator, now_us);

        (seqs, now_us)
    }

    fn report_block(extended_highest_seq: u32, total_lost: i32) -> ReportBlock {
        ReportBlock {
            ssrc: BWE_PROBE_RTP_SSRC,
            extended_highest_seq,
            total_lost,
            ..Default::default()
        }
    }

    #[test]
    fn loss_of_the_probator() {
        let mut probator = RtpStreamSend::new(probator_params(), Some(BWE_PROBE_RTP_MID), None);

        // Nothing was sent yet.
        let result = probator.receive_report_block(&report_block(1000, 0), 100_000_000, 0);

        assert_eq!(result.loss, None);

        let (seqs, now_us) = run_burst(&mut probator, |_, _| {});
        let highest_seq = u32::from(*seqs.last().unwrap());
        let loss = probator
            .receive_report_block(&report_block(highest_seq, 2), now_us, 0)
            .loss
            .unwrap();

        assert!(seqs.len() >= 2);
        assert_eq!(loss.lost_packets, 2);
        assert_eq!(loss.expected_packets, seqs.len() as i64);
    }

    #[test]
    fn rtt_of_the_probator() {
        const NTP_OFFSET_US: i64 = 3_900_000_000_000_000;

        let mut probator = RtpStreamSend::new(probator_params(), Some(BWE_PROBE_RTP_MID), None);
        let sent_at_us = 100_000_000;
        // Answered after half a second.
        let block = ReportBlock {
            last_sender_report: Ntp::from_time_us(sent_at_us + NTP_OFFSET_US).to_compact(),
            delay_since_last_sender_report: 0x8000,
            ..report_block(0, 0)
        };
        let rtt_us = probator
            .receive_report_block(&block, sent_at_us + 750_000, NTP_OFFSET_US)
            .rtt_us
            .unwrap();

        assert!((249_000..251_000).contains(&rtt_us));
    }

    #[test]
    fn timestamp_of_the_sender_reports_of_the_probator_never_goes_backwards() {
        let mut probator = RtpStreamSend::new(probator_params(), Some(BWE_PROBE_RTP_MID), None);
        let mut timestamps: Vec<u32> = Vec::new();

        run_burst(&mut probator, |probator, now_us| {
            if let Some(report) = probator.sender_report(now_us, 0) {
                timestamps.push(report.rtp_timestamp);
            }
        });

        assert!(timestamps.len() >= 2);
        assert!(timestamps
            .windows(2)
            .all(|pair| pair[1].wrapping_sub(pair[0]) < 1 << 31));
    }

    fn new_bwe(options: &TransportOptions) -> Bwe {
        Bwe::new(options, /* congestion_control_supported */ true)
    }

    #[test]
    fn limits() {
        const MIN: i64 = ABSOLUTE_MIN_BITRATE;
        const MAX: i64 = ABSOLUTE_MAX_BITRATE;

        let limits = |bwe: &Bwe| {
            (
                bwe.min_outgoing_bitrate,
                bwe.max_outgoing_bitrate,
                bwe.initial_available_outgoing_bitrate,
                bwe.max_incoming_bitrate,
            )
        };

        // Given ones in the order of the resulting ones.
        for (min, max, initial, max_incoming, expected) in [
            (None, None, None, None, (MIN, MAX, 600_000, MAX)),
            (Some(0), Some(0), Some(0), Some(0), (MIN, MIN, MIN, MIN)),
            (
                Some(u64::MAX),
                Some(u64::MAX),
                Some(u64::MAX),
                Some(u64::MAX),
                (MAX, MAX, MAX, MAX),
            ),
            (
                Some(500_000),
                Some(400_000),
                None,
                Some(100_000),
                (500_000, 500_000, 500_000, 100_000),
            ),
            (
                None,
                Some(300_000),
                None,
                None,
                (MIN, 300_000, 300_000, MAX),
            ),
        ] {
            let bwe = new_bwe(&TransportOptions {
                min_outgoing_bitrate: min,
                max_outgoing_bitrate: max,
                initial_available_outgoing_bitrate: initial,
                max_incoming_bitrate: max_incoming,
                ..Default::default()
            });

            assert_eq!(limits(&bwe), expected);
        }

        // Unlike above, 0 removes the limit.
        let mut bwe = new_bwe(&TransportOptions::default());

        bwe.set_max_outgoing_bitrate(1, 0);
        bwe.set_max_incoming_bitrate(1, 0);
        assert_eq!(limits(&bwe), (MIN, MIN, MIN, MIN));
        bwe.set_max_outgoing_bitrate(0, 0);
        bwe.set_max_incoming_bitrate(0, 0);
        assert_eq!(limits(&bwe), (MIN, MAX, MIN, MAX));
        bwe.set_min_outgoing_bitrate(700_000, 0);
        assert_eq!(limits(&bwe), (700_000, MAX, 700_000, MAX));
        // The maximum is raised up to the minimum.
        bwe.set_max_outgoing_bitrate(200_000, 0);
        assert_eq!(limits(&bwe), (700_000, 700_000, 700_000, MAX));
        bwe.set_min_outgoing_bitrate(0, 0);
        assert_eq!(limits(&bwe), (MIN, 700_000, 700_000, MAX));
    }

    #[test]
    fn controllers_are_created_when_needed() {
        let connected = TransportState {
            connected: true,
            has_consumers: true,
            packet_overhead: 50,
            rtcp_ssrc: 1,
            ntp_offset_us: 0,
        };
        let support = |transport_cc, remb| BweSupport {
            transport_cc,
            remb,
            ccfb: false,
        };
        let disconnected = TransportState {
            connected: false,
            ..connected
        };
        let without_consumers = TransportState {
            has_consumers: false,
            ..connected
        };
        let enabled = || {
            new_bwe(&TransportOptions {
                enable_bwe: true,
                max_incoming_bitrate: Some(100_000),
                ..Default::default()
            })
        };
        let mut disabled = new_bwe(&TransportOptions {
            enable_bwe: false,
            ..Default::default()
        });

        disabled.producer_added(support(true, true), connected, 0);
        disabled.may_create_or_update_sender(connected, 0);
        assert!(disabled.sender.is_none() && disabled.receiver.is_none());

        let mut bwe = enabled();

        bwe.producer_added(support(false, false), connected, 0);
        bwe.producer_added(support(true, false), disconnected, 0);
        bwe.may_create_or_update_sender(disconnected, 0);
        bwe.may_create_or_update_sender(without_consumers, 0);
        assert!(bwe.sender.is_none() && bwe.receiver.is_none());
        assert!(bwe.may_create_receiver(connected, 0));
        assert!(!bwe.may_create_receiver(connected, 0));
        bwe.may_create_or_update_sender(connected, 0);
        assert!(bwe.sender.is_some());

        // The limit is told by each Producer once there is REMB.
        let mut num_packets = |supports_remb, now_us| {
            bwe.producer_added(support(false, supports_remb), connected, now_us);
            let receiver = bwe.receiver.as_mut().unwrap();

            std::iter::from_fn(|| receiver.poll_event()).count()
        };

        assert_eq!(num_packets(false, 1_000_000), 0);
        assert_eq!(num_packets(true, 2_000_000), 1);
        assert_eq!(num_packets(false, 3_000_000), 1);
    }

    #[test]
    fn ccfb_is_used_if_everything_supports_it() {
        use TransportFeedback::{Ccfb, TransportCc};

        let both = BweSupport {
            transport_cc: true,
            remb: false,
            ccfb: true,
        };
        let transport_cc = BweSupport {
            ccfb: false,
            ..both
        };
        let mut support = TransportSupport::default();

        assert!(!support.supports_any());
        assert_eq!(support.transport_feedback(), TransportFeedback::None);
        support.add(both);
        assert!(support.supports_any());
        assert_eq!(support.transport_feedback(), Ccfb);
        support.add(transport_cc);
        assert_eq!(support.transport_feedback(), TransportCc);
        support.remove(transport_cc);
        assert_eq!(support.transport_feedback(), Ccfb);
        support.remove(both);
        assert_eq!(support.transport_feedback(), TransportCc);
    }
}
