//! Bandwidth estimation of a Transport.

use super::SendOutcome;
use crate::error::Result;
use crate::fbs::rtc as fbs;
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::bwe::bitrate_allocator::BitrateAllocator;
use crate::rtc::bwe::probe_packet_generator::ProbePacket;
use crate::rtc::bwe::receiver_transport_congestion_controller::{
    ReceivedRtpPacket, ReceiverTransportCongestionController,
};
use crate::rtc::bwe::sender_transport_congestion_controller::{
    PacketToBeSent, SenderTransportCongestionController, SenderTransportCongestionControllerOptions,
};
use crate::rtc::consts::{
    BWE_PROBE_RTP_CLOCK_RATE, BWE_PROBE_RTP_CNAME, BWE_PROBE_RTP_MID, BWE_PROBE_RTP_PAYLOAD_TYPE,
    BWE_PROBE_RTP_SSRC, OUTGOING_RTCP_PACKET_MAX_SIZE,
};
use crate::rtc::producer::mapped_extension_id;
use crate::rtc::rtp::packet::{Extension, Packet};
use crate::rtc::rtp::parameters::{
    CodecMimeType, ExtensionMapping, MediaKind, RtpHeaderExtensionUriType,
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
}

/// What depends on the state of the Transport when a controller is needed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TransportState {
    pub(crate) connected: bool,
    pub(crate) has_consumers: bool,
    pub(crate) packet_overhead: usize,
    pub(crate) rtcp_ssrc: u32,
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
    max_incoming_bitrate: i64,
    /// Whether what is negotiated by some Consumer or Producer supports them.
    send_supports_transport_cc: bool,
    send_supports_remb: bool,
    recv_supports_transport_cc: bool,
    recv_supports_remb: bool,
}

impl Bwe {
    pub(super) fn new(
        options: fbs::TransportOptionsRef<'_>,
        congestion_control_supported: bool,
    ) -> Result<Self> {
        let mut this = Self {
            enabled: options.enable_bwe()? && congestion_control_supported,
            sender: None,
            receiver: None,
            allocator: BitrateAllocator::default(),
            outgoing_desired_bitrate: 0,
            min_outgoing_bitrate: options
                .min_outgoing_bitrate()?
                .map_or(ABSOLUTE_MIN_BITRATE, to_bitrate),
            max_outgoing_bitrate: options
                .max_outgoing_bitrate()?
                .map_or(ABSOLUTE_MAX_BITRATE, to_bitrate),
            initial_available_outgoing_bitrate: options
                .initial_available_outgoing_bitrate()?
                .map_or(DEFAULT_INITIAL_AVAILABLE_OUTGOING_BITRATE, to_bitrate),
            max_incoming_bitrate: options
                .max_incoming_bitrate()?
                .map_or(ABSOLUTE_MAX_BITRATE, to_bitrate),
            send_supports_transport_cc: false,
            send_supports_remb: false,
            recv_supports_transport_cc: false,
            recv_supports_remb: false,
        };

        this.fix_limits();

        Ok(this)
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

        if self.recv_supports_remb {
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
        supports_transport_cc: bool,
        supports_remb: bool,
        state: TransportState,
        now_us: i64,
    ) {
        self.recv_supports_transport_cc |= supports_transport_cc;
        self.recv_supports_remb |= supports_remb;

        // It may be the one that brings REMB.
        if !self.may_create_receiver(state, now_us) && self.recv_supports_remb {
            self.apply_max_incoming_bitrate(false, now_us);
        }
    }

    pub(crate) fn consumer_added(&mut self, supports_transport_cc: bool, supports_remb: bool) {
        self.send_supports_transport_cc |= supports_transport_cc;
        self.send_supports_remb |= supports_remb;
    }

    pub(crate) fn may_create_receiver(&mut self, state: TransportState, now_us: i64) -> bool {
        if !self.enabled
            || self.receiver.is_some()
            || !state.connected
            || (!self.recv_supports_transport_cc && !self.recv_supports_remb)
        {
            return false;
        }

        ms_debug_tag!(
            Bwe,
            "MayCreateReceiver",
            "enabling ReceiverTransportCongestionController"
        );

        self.receiver = Some(ReceiverTransportCongestionController::new(
            OUTGOING_RTCP_PACKET_MAX_SIZE,
            state.rtcp_ssrc,
        ));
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
            }
        });
        let controller = &mut sender.controller;

        controller.set_packet_overhead(state.packet_overhead);
        controller.set_transport_cc_feedback_supported(self.send_supports_transport_cc);
        // Probing only makes sense towards a peer that measures what reaches it.
        // NOTE: This goes before telling that the network is available, which starts the probing.
        controller.set_enable_probing(self.send_supports_transport_cc || self.send_supports_remb);
        controller.set_network_available(true, now_us);
    }

    pub(crate) fn disconnected(&mut self, now_us: i64) {
        if let Some(sender) = &mut self.sender {
            sender.controller.set_enable_probing(false);
            sender.controller.set_network_available(false, now_us);
        }
    }

    pub(crate) fn supports_transport_cc_feedback(&self) -> bool {
        self.send_supports_transport_cc
    }

    pub(crate) fn supports_remb_feedback(&self) -> bool {
        self.send_supports_remb
    }

    pub(crate) fn receive_rtp_packet(
        &mut self,
        packet: &Packet,
        kind: Option<MediaKind>,
        now_us: i64,
    ) {
        if let Some(receiver) = &mut self.receiver {
            receiver.receive_rtp_packet(
                &ReceivedRtpPacket {
                    ssrc: packet.ssrc(),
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

    /// Writes the header extensions of a packet that is about to be sent.
    pub(super) fn prepare_packet(
        &mut self,
        packet: &mut Packet,
        is_audio: bool,
        now_us: i64,
    ) -> Option<i64> {
        let sender = self.sender.as_mut()?;
        let values = sender.controller.on_packet_to_be_sent(
            packet.len(),
            is_audio,
            packet.transport_wide_cc01().is_some(),
            now_us,
        );

        if let Some(abs_send_time) = values.abs_send_time {
            // NOTE: It does nothing if the packet does not have it.
            packet.update_abs_send_time(abs_send_time);
        }

        if let Some(sequence_number) = values.sequence_number {
            packet.update_transport_wide_cc01(sequence_number as u16);
        }

        values.sequence_number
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

        sender.into_iter().chain(receiver).min()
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
    use RtpHeaderExtensionUriType as Uri;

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
            uri: Uri::TransportWideCc01,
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
        use crate::fbs::rtc::rtp::types as fbs;
        use crate::rtc::rtp::parameters::RtpHeaderExtensionParameters;
        use RtpHeaderExtensionUriType as Uri;

        // The ones of the Router, swapped, and without abs-send-time.
        let parameters = [
            (Uri::Mid, mapped_extension_id::TRANSPORT_WIDE_CC_01),
            (Uri::TransportWideCc01, mapped_extension_id::MID),
        ]
        .map(|(uri, id)| {
            RtpHeaderExtensionParameters::from_fbs(fbs::RtpHeaderExtensionParameters {
                uri,
                id,
                ..Default::default()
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
            },
            now_us,
        );
        let end_us = now_us + 500_000;
        let mut seqs = Vec::new();

        controller.set_transport_cc_feedback_supported(true);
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

    fn new_bwe(options: fbs::TransportOptions) -> Bwe {
        let data = planus::Builder::new().finish(options, None).to_vec();

        Bwe::new(
            planus::ReadAsRoot::read_as_root(&data[..]).unwrap(),
            /* congestion_control_supported */ true,
        )
        .unwrap()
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
            let bwe = new_bwe(fbs::TransportOptions {
                min_outgoing_bitrate: min,
                max_outgoing_bitrate: max,
                initial_available_outgoing_bitrate: initial,
                max_incoming_bitrate: max_incoming,
                ..Default::default()
            });

            assert_eq!(limits(&bwe), expected);
        }

        // Unlike above, 0 removes the limit.
        let mut bwe = new_bwe(fbs::TransportOptions::default());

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
            new_bwe(fbs::TransportOptions {
                enable_bwe: true,
                max_incoming_bitrate: Some(100_000),
                ..Default::default()
            })
        };
        let mut disabled = new_bwe(fbs::TransportOptions {
            enable_bwe: false,
            ..Default::default()
        });

        disabled.producer_added(true, true, connected, 0);
        disabled.may_create_or_update_sender(connected, 0);
        assert!(disabled.sender.is_none() && disabled.receiver.is_none());

        let mut bwe = enabled();

        bwe.producer_added(false, false, connected, 0);
        bwe.producer_added(true, false, disconnected, 0);
        bwe.may_create_or_update_sender(disconnected, 0);
        bwe.may_create_or_update_sender(without_consumers, 0);
        assert!(bwe.sender.is_none() && bwe.receiver.is_none());
        assert!(bwe.may_create_receiver(connected, 0));
        assert!(!bwe.may_create_receiver(connected, 0));
        bwe.may_create_or_update_sender(connected, 0);
        assert!(bwe.sender.is_some());

        // The limit is told by each Producer once there is REMB.
        let mut num_packets = |supports_remb, now_us| {
            bwe.producer_added(false, supports_remb, connected, now_us);
            let receiver = bwe.receiver.as_mut().unwrap();

            std::iter::from_fn(|| receiver.poll_event()).count()
        };

        assert_eq!(num_packets(false, 1_000_000), 0);
        assert_eq!(num_packets(true, 2_000_000), 1);
        assert_eq!(num_packets(false, 3_000_000), 1);
    }
}
