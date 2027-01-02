//! RTP stream received by a Producer.

use super::rtp_rate_calculator::{self, RtpRateCalculator};
use super::rtp_stream::{
    compute_score, discount_repaired, ReceptionLoss, RtpStream, RtpStreamParams, ScoreChange,
    SenderReportMapping, SenderReportTiming, MAX_SCORE,
};
use super::rtx_stream_recv::RtxStreamRecv;
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::consts::{OUTGOING_RTCP_PACKET_MAX_SIZE, RTCP_REPORT_BLOCK_TIMEOUT_US};
use crate::rtc::nack_generator::{NackGenerator, NackGeneratorEvent};
use crate::rtc::producer_stream_manager::ProducerStream;
use crate::rtc::rtcp::{self, DlrrSubBlock, Fir, FirItem, Nack, Pli, ReportBlock, SenderReport};
use crate::rtc::rtp::codecs::{CodecKind, ParsingContext};
use crate::rtc::rtp::packet::Packet;
use crate::rtc::stats::Stats;
use crate::types::{InboundRtpStats, RemoteOutboundRtpStats};
use crate::utils::time::{self, Ntp};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::ops::{Deref, RangeInclusive};

const MS_CLASS: &str = "RTC::RTP::RtpStreamRecv";

const INACTIVITY_CHECK_INTERVAL_US: i64 = 1_500_000;
const INACTIVITY_CHECK_INTERVAL_WITH_DTX_US: i64 = 5_000_000;
/// NOTE: A layer that stops still has bitrate until its whole window elapses, so this interval just
/// adds to that delay.
const SPATIAL_LAYERS_ACTIVITY_CHECK_INTERVAL_US: i64 = 1_500_000;
pub(crate) const LAYERS_WINDOW_WITH_DTX_US: i64 = 6_000_000;
/// How often the bitrate of the layers is told to have changed since the stream starts until their whole
/// window elapses. If it were shorter, some temporal layers may have no packets yet the first time.
const LAYERS_MEASUREMENT_INTERVAL_US: i64 = 250_000;
/// Difference between the transit times of two packets, in RTP timestamp units, from which it is left
/// out of the jitter. It is 5 seconds at 90 kHz.
const MIN_IGNORED_JITTER_TRANSIT_DIFFERENCE: u32 = 5 * 90000;
/// How far a packet may be from the last 'abs-capture-time' for its capture time to be interpolated
/// from it. Same value as in libwebrtc, whose senders write it at least once per second.
const MAX_ABS_CAPTURE_TIME_INTERPOLATION_US: i64 = 5_000_000;
/// Same for the last Sender Report.
const MAX_SENDER_REPORT_INTERPOLATION_US: i64 = 10_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RtpStreamRecvEvent {
    /// NACK, PLI or FIR.
    SendRtcpPacket(rtcp::Packet),
    ScoreChanged(ScoreChange),
    /// A spatial layer started or stopped carrying traffic. Only in streams with several ones.
    SpatialLayerActivityChanged {
        spatial_layer: u8,
        is_active: bool,
    },
    /// The bitrate of the layers, which was unknown when the stream started, is now known or known better.
    LayersMeasured,
    /// The sender restarted the stream, whose first packet was discarded, so a key frame may be needed
    /// unless the packet being processed is one.
    Restarted {
        is_key_frame: bool,
    },
    /// More packets than NACK can request were lost.
    KeyFrameRequired,
}

/// Shortest time for which what is received is extrapolated in [`LayerTransmission::known_bitrate()`].
const MIN_KNOWN_PERIOD_US: i64 = 1_000_000;

/// Packets of a layer.
#[derive(Debug, Clone)]
struct LayerTransmission {
    all: RtpRateCalculator,
    key_frames: RtpRateCalculator,
    window_us: i64,
}

impl LayerTransmission {
    fn new(window_us: i64) -> Self {
        let calculator = RtpRateCalculator::new(true, window_us);

        Self {
            all: calculator.clone(),
            key_frames: calculator,
            window_us,
        }
    }

    fn update(&mut self, packet: &Packet, is_key_frame: bool, now_us: i64) {
        self.all.update(packet.len(), packet.payload_len(), now_us);

        if is_key_frame {
            self.key_frames
                .update(packet.len(), packet.payload_len(), now_us);
        }
    }

    /// NOTE: The first key frame is much bigger than what follows. If it was measured just over the time
    /// elapsed since then, layers that fit in the link would seem not to.
    fn sustained_bitrate(&mut self, overhead: i64, now_us: i64) -> i64 {
        let bitrate = self.bitrate_with_key_frames(overhead, f64::INFINITY, now_us);

        // There is nothing yet that tells how much follows the key frame.
        if bitrate == self.key_frames.bitrate_over_window(overhead, now_us) {
            return self.elapsed_bitrate(overhead, now_us);
        }

        bitrate
    }

    /// Same but if nothing follows the key frame yet, just what the latter takes.
    ///
    /// NOTE: What was received during an instant, such as when a shared screen starts moving, is not taken as if it was
    /// going on.
    fn known_bitrate(&mut self, overhead: i64, now_us: i64) -> i64 {
        let max_factor = self.window_us as f64 / MIN_KNOWN_PERIOD_US as f64;

        self.bitrate_with_key_frames(overhead, max_factor, now_us)
    }

    /// `max_factor` limits how much is extrapolated what was received since the stream started.
    fn bitrate_with_key_frames(&mut self, overhead: i64, max_factor: f64, now_us: i64) -> i64 {
        let key_frames = self.key_frames.bitrate_over_window(overhead, now_us);
        let all = self.all.bitrate_over_window(overhead, now_us);

        if key_frames == 0 {
            return self
                .elapsed_bitrate(overhead, now_us)
                .min((all as f64 * max_factor) as i64);
        }

        let others = (all - key_frames).max(0);

        key_frames + (others as f64 * self.all.window_factor(now_us).min(max_factor)) as i64
    }

    fn elapsed_bitrate(&mut self, overhead: i64, now_us: i64) -> i64 {
        self.all
            .bitrate_with_overhead(overhead, now_us)
            .unwrap_or(0)
    }
}

/// What a key frame takes.
#[derive(Debug, Clone, Copy, Default)]
struct KeyFrameSize {
    bytes: i64,
    packets: i64,
}

/// Bitrate of every layer.
#[derive(Debug)]
struct LayersTransmission {
    /// By spatial and temporal layer.
    ///
    /// NOTE: Reading a rate expires old data, which must be possible with a shared reference since every
    /// Consumer reads the ones of the Producer.
    layers: Vec<Vec<RefCell<LayerTransmission>>>,
    /// RTP timestamp of the last key frame.
    key_frame_ts: Option<u32>,
    /// The previous key frame and the last one, which may not be complete yet.
    key_frame_sizes: [KeyFrameSize; 2],
    window_us: i64,
}

impl LayersTransmission {
    fn new(spatial_layers: u8, temporal_layers: u8, window_us: i64) -> Self {
        let temporal = vec![
            RefCell::new(LayerTransmission::new(window_us));
            usize::from(temporal_layers.max(1))
        ];

        Self {
            layers: vec![temporal; usize::from(spatial_layers.max(1))],
            key_frame_ts: None,
            key_frame_sizes: Default::default(),
            window_us,
        }
    }

    /// Layers higher than the known ones are taken as the highest known one.
    fn update(&mut self, packet: &Packet, now_us: i64) {
        // NOTE: Just the first packet of a key frame tells that it is one.
        if packet.is_key_frame() && self.key_frame_ts != Some(packet.timestamp()) {
            self.key_frame_ts = Some(packet.timestamp());
            self.key_frame_sizes = [self.key_frame_sizes[1], KeyFrameSize::default()];
        }

        let is_key_frame = self.key_frame_ts == Some(packet.timestamp());

        if is_key_frame {
            self.key_frame_sizes[1].bytes += packet.len() as i64;
            self.key_frame_sizes[1].packets += 1;
        }

        let spatial = usize::from(packet.spatial_layer()).min(self.layers.len() - 1);
        let temporal_layers = &mut self.layers[spatial];
        let temporal = usize::from(packet.temporal_layer()).min(temporal_layers.len() - 1);

        temporal_layers[temporal]
            .get_mut()
            .update(packet, is_key_frame, now_us);
    }

    fn bitrate(
        &self,
        spatial_layers: RangeInclusive<u8>,
        temporal_layers: RangeInclusive<u8>,
        now_us: i64,
    ) -> i64 {
        self.sum(spatial_layers, temporal_layers, |layer| {
            layer.all.bitrate(now_us).unwrap_or(0)
        })
    }

    /// Bitrate that it takes to send the given layers, including an overhead per packet.
    fn sustained_bitrate(
        &self,
        spatial_layers: RangeInclusive<u8>,
        temporal_layers: RangeInclusive<u8>,
        overhead: i64,
        now_us: i64,
    ) -> i64 {
        self.sum(spatial_layers, temporal_layers, |layer| {
            layer.sustained_bitrate(overhead, now_us)
        })
    }

    /// See [`LayerTransmission::known_bitrate()`].
    fn known_bitrate(&self, overhead: i64, now_us: i64) -> i64 {
        self.sum(0..=u8::MAX, 0..=u8::MAX, |layer| {
            layer.known_bitrate(overhead, now_us)
        })
    }

    /// Bitrate that a key frame takes by itself during the window, no matter when it was received. 0 if there has been
    /// none.
    fn key_frame_bitrate(&self, overhead: i64) -> i64 {
        self.key_frame_sizes
            .iter()
            .map(|size| (size.bytes + size.packets * overhead) * 8_000_000 / self.window_us)
            .max()
            .unwrap_or(0)
    }

    fn sum(
        &self,
        spatial_layers: RangeInclusive<u8>,
        temporal_layers: RangeInclusive<u8>,
        bitrate: impl Fn(&mut LayerTransmission) -> i64,
    ) -> i64 {
        (0..=u8::MAX)
            .zip(&self.layers)
            .filter(|(layer, _)| spatial_layers.contains(layer))
            .flat_map(|(_, layers)| (0..=u8::MAX).zip(layers))
            .filter(|(layer, _)| temporal_layers.contains(layer))
            .map(|(_, layer)| bitrate(&mut layer.borrow_mut()))
            .sum()
    }
}

/// The bitrate of the layers is being measured from scratch.
#[derive(Debug)]
struct LayersMeasurement {
    next_event_at_us: i64,
    finishes_at_us: i64,
}

/// Capture time carried by an 'abs-capture-time' RTP header extension, in the clock of the sender.
#[derive(Debug, Clone, Copy)]
struct AbsCaptureTime {
    ts: u32,
    ntp_us: i64,
}

/// It must be polled after calling any method that changes it.
///
/// Packets are supposed to be processed as soon as they arrive, so the current time is also the one at
/// which they arrived.
#[derive(Debug)]
pub(crate) struct RtpStreamRecv {
    stream: RtpStream,
    rtx_stream: Option<RtxStreamRecv>,
    nack_generator: Option<NackGenerator>,
    events: VecDeque<RtpStreamRecvEvent>,
    use_rtp_inactivity_check: bool,
    inactivity_timer_us: Option<i64>,
    inactive: bool,
    /// `None` if there is just one spatial layer.
    spatial_layers_timer_us: Option<i64>,
    /// Whether each spatial layer was carrying traffic at the last check. Empty if there is just one.
    spatial_layers_activity: Vec<bool>,
    /// Whether the stream restarted and it was not notified yet.
    restarted: bool,
    parsing_context: ParsingContext,
    /// Packets that are forwarded, each one counted once whether it arrives in the media stream or
    /// recovered by RTX.
    layers_transmission: LayersTransmission,
    layers_measurement: Option<LayersMeasurement>,
    last_media_forwarded_at_us: Option<i64>,
    /// Bytes that the last forwarded packet gained once the Producer replaced its header extensions.
    header_growth: i64,
    /// Valid packets of the media stream, forwarded or not.
    packets_received: u64,
    /// Those of such packets without headers and padding.
    payload_bytes: u64,
    /// Those of their headers and padding.
    header_bytes: u64,
    packets_failed_decryption: u64,
    /// Received retransmissions that can be forwarded. Without RTX, just the ones requested.
    packets_retransmitted: u64,
    /// Those that recovered a packet not received before.
    packets_repaired: u64,
    last_packet_at_us: Option<i64>,
    /// Transit time of the previous packet, in RTP timestamp units.
    transit: Option<i32>,
    loss: ReceptionLoss,
    reported_packets_lost: i64,
    prior_score: PriorScoreCounters,
    /// Whether the score is given by the thread that receives the stream from the remote side.
    has_remote_score: bool,
    fir_sequence_number: u8,
    last_abs_capture_time: Option<AbsCaptureTime>,
    sender_report_timing: Option<SenderReportTiming>,
    last_sender_report: Option<LastSenderReport>,
    sender_reports_count: u64,
}

/// Counters in the last computation of the score.
#[derive(Debug, Default)]
struct PriorScoreCounters {
    expected: u32,
    received: u64,
    retransmitted: u64,
    repaired: u64,
}

/// Counters of the last Sender Report.
#[derive(Debug, Clone, Copy)]
struct LastSenderReport {
    packet_count: u32,
    octet_count: u32,
}

/// Read access to what it has in common with the sent streams.
impl Deref for RtpStreamRecv {
    type Target = RtpStream;

    fn deref(&self) -> &RtpStream {
        &self.stream
    }
}

/// Time along which the bitrate of the layers is measured.
fn layers_window_us(params: &RtpStreamParams) -> i64 {
    if params.use_dtx {
        LAYERS_WINDOW_WITH_DTX_US
    } else {
        rtp_rate_calculator::DEFAULT_WINDOW_US
    }
}

impl RtpStreamRecv {
    pub(crate) fn new(
        params: RtpStreamParams,
        send_nack_delay_us: i64,
        use_rtp_inactivity_check: bool,
        now_us: i64,
    ) -> Self {
        let (spatial_layers, temporal_layers) = (params.spatial_layers, params.temporal_layers);
        // All spatial layers have the same SSRC, so the inactivity check cannot tell that just one of
        // them stopped.
        let has_spatial_layers = spatial_layers > 1;
        let layers_window_us = layers_window_us(&params);
        let mut stream = Self {
            nack_generator: params
                .use_nack
                .then(|| NackGenerator::new(send_nack_delay_us)),
            stream: RtpStream::new(params),
            rtx_stream: None,
            events: VecDeque::new(),
            use_rtp_inactivity_check,
            inactivity_timer_us: None,
            inactive: false,
            spatial_layers_timer_us: has_spatial_layers
                .then_some(now_us + SPATIAL_LAYERS_ACTIVITY_CHECK_INTERVAL_US),
            spatial_layers_activity: if has_spatial_layers {
                vec![false; usize::from(spatial_layers)]
            } else {
                Vec::new()
            },
            restarted: false,
            parsing_context: ParsingContext::default(),
            layers_transmission: LayersTransmission::new(
                spatial_layers,
                temporal_layers,
                layers_window_us,
            ),
            layers_measurement: None,
            last_media_forwarded_at_us: None,
            header_growth: 0,
            packets_received: 0,
            payload_bytes: 0,
            header_bytes: 0,
            packets_failed_decryption: 0,
            packets_retransmitted: 0,
            packets_repaired: 0,
            last_packet_at_us: None,
            transit: None,
            loss: ReceptionLoss::default(),
            reported_packets_lost: 0,
            prior_score: PriorScoreCounters::default(),
            has_remote_score: false,
            fir_sequence_number: 0,
            last_abs_capture_time: None,
            sender_report_timing: None,
            last_sender_report: None,
            sender_reports_count: 0,
        };

        stream.restart_inactivity_timer(now_us);

        stream
    }

    pub(crate) fn poll_event(&mut self) -> Option<RtpStreamRecvEvent> {
        self.events.pop_front()
    }

    /// To be called with every packet to be forwarded, given its length before and after being mangled.
    pub(crate) fn packet_mangled(&mut self, received_len: usize, len: usize) {
        self.header_growth = len as i64 - received_len as i64;
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        [
            self.inactivity_timer_us,
            self.spatial_layers_timer_us,
            self.layers_measurement
                .as_ref()
                .map(|measurement| measurement.next_event_at_us),
            self.nack_generator
                .as_ref()
                .and_then(NackGenerator::next_timeout),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        let is_due = |timer_us: Option<i64>| timer_us.is_some_and(|timer_us| timer_us <= now_us);

        if is_due(self.inactivity_timer_us) {
            self.inactivity_timer_us = None;
            self.inactive = true;

            if self.score() != 0 {
                ms_warn_tag!(
                    Rtp,
                    "OnTimer",
                    "RTP inactivity detected, resetting score to 0 [ssrc:{}]",
                    self.ssrc()
                );
            }

            self.reset_score(0);
        }

        if is_due(self.spatial_layers_timer_us) {
            self.spatial_layers_timer_us = Some(now_us + SPATIAL_LAYERS_ACTIVITY_CHECK_INTERVAL_US);
            self.check_spatial_layers_activity(now_us);
        }

        if let Some(measurement) = self
            .layers_measurement
            .take_if(|measurement| measurement.next_event_at_us <= now_us)
        {
            self.events.push_back(RtpStreamRecvEvent::LayersMeasured);
            self.layers_measurement =
                (now_us < measurement.finishes_at_us).then(|| LayersMeasurement {
                    next_event_at_us: now_us + LAYERS_MEASUREMENT_INTERVAL_US,
                    ..measurement
                });
        }

        if let Some(nack_generator) = &mut self.nack_generator {
            nack_generator.handle_timeout(now_us);
            self.process_nack_generator_events();
        }
    }

    /// It must be called once at most.
    pub(crate) fn set_rtx(&mut self, payload_type: u8, ssrc: u32) {
        self.stream.set_rtx(payload_type, ssrc);
        self.rtx_stream = Some(RtxStreamRecv::new(ssrc));
    }

    /// Processes a packet of the media stream. Returns `false` if it must not be forwarded.
    #[must_use]
    pub(crate) fn receive_packet(&mut self, packet: &mut Packet, now_us: i64) -> bool {
        let seq = packet.sequence_number();
        let is_requested_retransmission = self
            .nack_generator
            .as_ref()
            .is_some_and(|nack_generator| nack_generator.is_nacked(seq));
        let Some(accepted) =
            self.stream
                .receive_packet(packet, is_requested_retransmission, now_us)
        else {
            return false;
        };

        if accepted.restarted {
            // Neither the sequence numbers nor the timestamps are related with the previous ones.
            self.transit = None;

            if let Some(nack_generator) = &mut self.nack_generator {
                nack_generator.reset();
            }

            // NOTE: Not notified until it is known whether the packet starts a key frame.
            self.restarted = true;
        }

        // It is counted as received whether it is forwarded or not.
        self.payload_bytes += packet.payload_len() as u64;
        self.header_bytes += (packet.len() - packet.payload_len()) as u64;
        self.last_packet_at_us = Some(now_us);
        self.packets_received += 1;

        if self.discard_too_old(packet, false, now_us) {
            return false;
        }

        // The sender may be numbering pictures with other encoder.
        if self.restarted && packet.payload_type() == self.payload_type() {
            self.parsing_context.picture_id_unwrapper.reset();
        }

        if !self.parse_payload(packet) {
            // It did arrive, so do not request it again.
            self.receive_in_nack_generator(packet, false, now_us);

            return false;
        }

        if std::mem::take(&mut self.restarted) {
            self.events.push_back(RtpStreamRecvEvent::Restarted {
                is_key_frame: packet.is_key_frame(),
            });
        }

        // Without RTX, those that were requested are retransmissions.
        if self.receive_in_nack_generator(packet, false, now_us) && !self.has_rtx() {
            self.packets_retransmitted += 1;
            self.packets_repaired += 1;
        }

        if accepted.moves_stream_forward {
            self.update_jitter(packet.timestamp(), now_us);
            self.update_abs_capture_time(packet);
        }

        self.packet_forwarded(packet, now_us);

        true
    }

    /// Processes a packet of the RTX stream, turning it into the retransmitted one. Returns `false` if
    /// it must not be forwarded.
    #[must_use]
    pub(crate) fn receive_rtx_packet(&mut self, packet: &mut Packet, now_us: i64) -> bool {
        const FUNC: &str = "ReceiveRtxPacket";

        if self.nack_generator.is_none() {
            ms_warn_tag!(Rtx, FUNC, "NACK not supported");

            return false;
        }

        let (Some(rtx), Some(rtx_stream)) = (self.stream.rtx, &mut self.rtx_stream) else {
            ms_warn_tag!(Rtx, FUNC, "RTX not enabled");

            return false;
        };

        debug_assert_eq!(packet.ssrc(), rtx.ssrc);

        if packet.payload_type() != rtx.payload_type {
            ms_warn_tag!(
                Rtx,
                FUNC,
                "ignoring RTX packet with invalid payload type [ssrc:{}, seq:{}, pt:{}]",
                packet.ssrc(),
                packet.sequence_number(),
                packet.payload_type()
            );

            return false;
        }

        if !rtx_stream.receive_packet(packet, now_us) {
            return false;
        }

        // NOTE: Those without payload are not retransmissions.
        if !packet.rtx_decode(self.payload_type(), self.ssrc())
            || !self.stream.validate_recovered_packet(packet)
            || self.discard_too_old(packet, true, now_us)
        {
            return false;
        }

        if !self.parse_payload(packet) {
            self.receive_in_nack_generator(packet, true, now_us);

            return false;
        }

        self.packets_retransmitted += 1;

        // Ignore it if the packet was already received.
        if !self.receive_in_nack_generator(packet, true, now_us) {
            return false;
        }

        self.packets_repaired += 1;
        self.packet_forwarded(packet, now_us);

        true
    }

    /// A SRTP packet of this stream, or of its RTX stream, failed to be decrypted.
    pub(crate) fn receive_packet_failed_decryption(&mut self) {
        self.packets_failed_decryption += 1;
    }

    /// Discards requested retransmissions that arrive too late, since the streams of the Consumers
    /// would take them as invalid. Returns whether it was discarded.
    fn discard_too_old(&mut self, packet: &Packet, is_recovered: bool, now_us: i64) -> bool {
        let seq = packet.sequence_number();

        if !self.stream.seqs.is_too_old(seq) {
            return false;
        }

        let is_duplicate = self
            .nack_generator
            .as_ref()
            .is_some_and(|nack_generator| nack_generator.is_requested_and_received(seq));

        // It did arrive, so do not request it again.
        self.receive_in_nack_generator(packet, is_recovered, now_us);

        if !is_duplicate {
            self.stream.packets_discarded += 1;
        }

        true
    }

    fn parse_payload(&mut self, packet: &mut Packet) -> bool {
        match CodecKind::new(self.mime_type()) {
            Some(codec) if packet.payload_type() == self.payload_type() => {
                packet.parse_payload(codec, &mut self.parsing_context)
            }
            _ => true,
        }
    }

    /// See [`NackGenerator::receive_packet()`]. It returns `false` if NACK is not used.
    fn receive_in_nack_generator(
        &mut self,
        packet: &Packet,
        is_recovered: bool,
        now_us: i64,
    ) -> bool {
        let Some(nack_generator) = &mut self.nack_generator else {
            return false;
        };
        let result = nack_generator.receive_packet(
            packet.sequence_number(),
            packet.is_key_frame(),
            is_recovered,
            now_us,
        );

        self.process_nack_generator_events();

        result
    }

    fn process_nack_generator_events(&mut self) {
        while let Some(event) = self
            .nack_generator
            .as_mut()
            .and_then(NackGenerator::poll_event)
        {
            match event {
                NackGeneratorEvent::NackRequired(seqs) => self.send_nack(&seqs),
                NackGeneratorEvent::KeyFrameRequired => {
                    ms_debug_tag!(
                        Rtx,
                        "OnNackGeneratorKeyFrameRequired",
                        "requesting key frame [ssrc:{}]",
                        self.ssrc()
                    );
                    self.events.push_back(RtpStreamRecvEvent::KeyFrameRequired);
                }
            }
        }
    }

    fn send_nack(&mut self, seqs: &[u16]) {
        ms_debug_tag!(
            Rtx,
            "OnNackGeneratorNackRequired",
            "triggering NACK [ssrc:{}, first seq:{}, num packets:{}]",
            self.ssrc(),
            seqs.first().copied().unwrap_or_default(),
            seqs.len()
        );

        for packet in Nack::from_sequence_numbers(
            self.params().rtcp_sender_ssrc,
            self.ssrc(),
            seqs,
            OUTGOING_RTCP_PACKET_MAX_SIZE,
        ) {
            self.stream.nack_count += 1;
            self.send_rtcp_packet(packet);
        }
    }

    fn send_rtcp_packet(&mut self, packet: impl Into<rtcp::Packet>) {
        self.events
            .push_back(RtpStreamRecvEvent::SendRtcpPacket(packet.into()));
    }

    /// The packet is about to be forwarded.
    fn packet_forwarded(&mut self, packet: &Packet, now_us: i64) {
        self.layers_transmission.update(packet, now_us);

        // Those with just padding do not activate the stream.
        if !packet.has_payload() {
            return;
        }

        if self.inactive {
            self.inactive = false;
            self.reset_score(MAX_SCORE);
        }

        self.restart_inactivity_timer(now_us);

        // NOTE: Do not rely on being inactive, which neither happens if the Producer is paused nor lasts
        // until the bitrate is unknown.
        let window_us = layers_window_us(self.params());

        if self
            .last_media_forwarded_at_us
            .replace(now_us)
            .is_none_or(|last_us| now_us - last_us >= window_us)
        {
            self.layers_measurement = Some(LayersMeasurement {
                next_event_at_us: now_us + LAYERS_MEASUREMENT_INTERVAL_US,
                finishes_at_us: now_us + window_us,
            });
        }
    }

    fn restart_inactivity_timer(&mut self, now_us: i64) {
        self.inactivity_timer_us = self.use_rtp_inactivity_check.then(|| {
            now_us
                + if self.params().use_dtx {
                    INACTIVITY_CHECK_INTERVAL_WITH_DTX_US
                } else {
                    INACTIVITY_CHECK_INTERVAL_US
                }
        });
    }

    fn check_spatial_layers_activity(&mut self, now_us: i64) {
        for spatial_layer in 0..self.spatial_layers() {
            let is_active = self.spatial_layer_bitrate(now_us, spatial_layer) > 0;
            let Some(was_active) = self
                .spatial_layers_activity
                .get_mut(usize::from(spatial_layer))
            else {
                return;
            };

            if std::mem::replace(was_active, is_active) == is_active {
                continue;
            }

            ms_debug_tag!(
                Rtp,
                "OnTimer",
                "spatial layer activity changed [ssrc:{}, spatialLayer:{spatial_layer}, isActive:{is_active}]",
                self.ssrc()
            );
            self.events
                .push_back(RtpStreamRecvEvent::SpatialLayerActivityChanged {
                    spatial_layer,
                    is_active,
                });
        }
    }

    /// See RFC 3550 section 6.4.1.
    fn update_jitter(&mut self, timestamp: u32, now_us: i64) {
        let clock_rate = i64::from(self.clock_rate());
        // NOTE: Multiplying the whole time could overflow.
        let arrival_ts = ((now_us / 1_000_000).wrapping_mul(clock_rate) as u32)
            .wrapping_add(((now_us % 1_000_000) * clock_rate / 1_000_000) as u32);
        // NOTE: Based on https://github.com/versatica/mediasoup/issues/1018.
        let transit = arrival_ts.wrapping_sub(timestamp) as i32;
        let Some(previous_transit) = self.transit.replace(transit) else {
            return;
        };
        let difference = transit.abs_diff(previous_transit);

        // A jump of the timestamp says nothing about the network.
        if difference < MIN_IGNORED_JITTER_TRANSIT_DIFFERENCE {
            self.stream.jitter += (difference as f32 - self.stream.jitter) / 16.0;
        }
    }

    fn update_abs_capture_time(&mut self, packet: &Packet) {
        let Some(value) = packet
            .abs_capture_time()
            .filter(|value| value.timestamp != 0)
        else {
            return;
        };
        let ntp = Ntp {
            seconds: (value.timestamp >> 32) as u32,
            fractions: value.timestamp as u32,
        };
        // The offset turns the clock of the capture system, which is not the one of the sender if the
        // media comes from somewhere else, into the one of the sender.
        let ntp_us = ntp.to_time_us() - time::q32x32_to_us(value.estimated_capture_clock_offset);

        // Otherwise the offset cannot be true.
        if ntp_us > 0 {
            self.last_abs_capture_time = Some(AbsCaptureTime {
                ts: packet.timestamp(),
                ntp_us,
            });
        }
    }

    /// Whether there is something to report, that is, whether any packet was received recently.
    pub(crate) fn has_report_block(&self, now_us: i64) -> bool {
        self.last_packet_at_us
            .is_some_and(|at_us| now_us - at_us < RTCP_REPORT_BLOCK_TIMEOUT_US)
    }

    /// Closes the current interval, so whatever it returns must be sent. `None` if there is nothing to
    /// report.
    ///
    /// `worst_remote_fraction_lost` is the highest fraction lost among the sent streams that consume
    /// this one. It is ignored unless in-band FEC is used, in which case the sender must know it.
    pub(crate) fn report_block(
        &mut self,
        worst_remote_fraction_lost: u8,
        now_us: i64,
    ) -> Option<ReportBlock> {
        if !self.has_report_block(now_us) {
            return None;
        }

        let worst_remote_fraction_lost = if self.params().use_in_band_fec {
            worst_remote_fraction_lost
        } else {
            0
        };
        let previous_packets_lost = self.loss.packets_lost;
        let expected_interval = self
            .loss
            .update(self.stream.seqs.expected_packets(), self.packets_received);
        let fraction_lost = if worst_remote_fraction_lost > self.loss.fraction_lost {
            ms_debug_tag!(
                Rtcp,
                "AddRtcpReportBlock",
                "using worst remote fraction lost:{worst_remote_fraction_lost}"
            );
            self.reported_packets_lost +=
                (i64::from(worst_remote_fraction_lost) * expected_interval.max(0)) >> 8;

            worst_remote_fraction_lost
        } else {
            self.reported_packets_lost +=
                i64::from(self.loss.packets_lost) - i64::from(previous_packets_lost);

            self.loss.fraction_lost
        };
        let (last_sender_report, delay_since_last_sender_report) =
            SenderReportTiming::answer(self.sender_report_timing, now_us);

        Some(ReportBlock {
            ssrc: self.ssrc(),
            fraction_lost,
            total_lost: self
                .reported_packets_lost
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            extended_highest_seq: self.stream.seqs.extended_highest(),
            jitter: self.stream.jitter as u32,
            last_sender_report,
            delay_since_last_sender_report,
        })
    }

    /// Same as [`Self::has_report_block()`] for the RTX stream.
    pub(crate) fn has_rtx_report_block(&self, now_us: i64) -> bool {
        self.rtx_stream
            .as_ref()
            .is_some_and(|rtx_stream| rtx_stream.has_report_block(now_us))
    }

    /// Same as [`Self::report_block()`] for the RTX stream.
    pub(crate) fn rtx_report_block(&mut self, now_us: i64) -> Option<ReportBlock> {
        self.rtx_stream.as_mut()?.report_block(now_us)
    }

    /// Returns whether it is the first one that tells how timestamps map into the clock of the sender
    /// (or the first one after a BYE), or would be if it told so.
    pub(crate) fn receive_sender_report(&mut self, report: &SenderReport, now_us: i64) -> bool {
        let is_first = self.sender_report_mapping().is_none();

        self.sender_reports_count += 1;
        self.last_sender_report = Some(LastSenderReport {
            packet_count: report.packet_count,
            octet_count: report.octet_count,
        });

        if let Some(timing) = SenderReportTiming::new(report, now_us) {
            self.sender_report_timing = Some(timing);
            self.stream.sender_report_mapping = Some(SenderReportMapping {
                ntp_us: report.ntp.to_time_us(),
                ts: report.rtp_timestamp,
            });
        }

        self.update_score();

        is_first
    }

    pub(crate) fn receive_rtx_sender_report(&mut self, report: &SenderReport, now_us: i64) {
        if let Some(rtx_stream) = &mut self.rtx_stream {
            rtx_stream.receive_sender_report(report, now_us);
        }
    }

    /// The sender left, so the stream becomes inactive and nothing known about the sender is valid
    /// anymore. If it sends packets anyway it becomes active again.
    pub(crate) fn receive_bye(&mut self) {
        // Stop reporting about it (RFC 3550 section 6.3.7).
        self.last_packet_at_us = None;
        self.sender_report_timing = None;
        self.stream.sender_report_mapping = None;
        self.inactive = true;
        self.inactivity_timer_us = None;
        self.reset_score(0);
    }

    pub(crate) fn receive_rtx_bye(&mut self) {
        if let Some(rtx_stream) = &mut self.rtx_stream {
            rtx_stream.receive_bye();
        }
    }

    /// Returns the round trip time just measured, if any.
    pub(crate) fn receive_dlrr_sub_block(
        &mut self,
        sub_block: &DlrrSubBlock,
        now_us: i64,
        ntp_offset_us: i64,
    ) -> Option<i64> {
        let rtt_us = rtcp::round_trip_time_us(
            Ntp::from_time_us(now_us + ntp_offset_us),
            sub_block.last_receiver_report,
            sub_block.delay_since_last_receiver_report,
        )?;

        self.stream.rtt.add(rtt_us);

        Some(rtt_us)
    }

    /// Tells the round trip time of the Transport, which is the time that a requested retransmission is
    /// waited for.
    pub(crate) fn update_rtt(&mut self, rtt_us: i64) {
        if let Some(nack_generator) = &mut self.nack_generator {
            nack_generator.update_rtt(rtt_us);
        }
    }

    /// When the last Sender Report arrived.
    pub(crate) fn sender_report_received_at_us(&self) -> Option<i64> {
        self.sender_report_timing
            .map(|timing| timing.received_at_us)
    }

    /// Whether any packet ever had the 'abs-capture-time' extension.
    pub(crate) fn has_abs_capture_time(&self) -> bool {
        self.last_abs_capture_time.is_some()
    }

    fn interpolate_remote_capture_us(
        &self,
        reference_ntp_us: i64,
        reference_ts: u32,
        ts: u32,
        max_distance_us: i64,
    ) -> Option<i64> {
        let distance_ts = i64::from(ts.wrapping_sub(reference_ts) as i32);
        let distance_us = distance_ts * 1_000_000 / i64::from(self.clock_rate().max(1));

        if distance_us.abs() > max_distance_us {
            return None;
        }

        // It is negative if the sender reports nonsense.
        Some(reference_ntp_us + distance_us).filter(|capture_us| *capture_us >= 0)
    }

    /// Sends a PLI or FIR, if any of them can be used.
    pub(crate) fn request_key_frame(&mut self) {
        const FUNC: &str = "RequestKeyFrame";

        let (sender_ssrc, media_ssrc) = (self.params().rtcp_sender_ssrc, self.ssrc());

        if self.params().use_pli {
            ms_debug_tag!(Rtcp, FUNC, "sending PLI [ssrc:{media_ssrc}]");
            self.stream.pli_count += 1;
            self.send_rtcp_packet(Pli {
                sender_ssrc,
                media_ssrc,
            });
        } else if self.params().use_fir {
            ms_debug_tag!(Rtcp, FUNC, "sending FIR [ssrc:{media_ssrc}]");
            self.stream.fir_count += 1;
            self.fir_sequence_number = self.fir_sequence_number.wrapping_add(1);
            self.send_rtcp_packet(Fir {
                sender_ssrc,
                media_ssrc,
                items: vec![FirItem {
                    ssrc: media_ssrc,
                    sequence_number: self.fir_sequence_number,
                }],
            });
        }
    }

    pub(crate) fn pause(&mut self) {
        self.inactivity_timer_us = None;

        if let Some(nack_generator) = &mut self.nack_generator {
            nack_generator.pause();
        }

        self.transit = None;
        self.stream.jitter = 0.0;
    }

    pub(crate) fn resume(&mut self, now_us: i64) {
        if !self.inactive {
            self.restart_inactivity_timer(now_us);
        }
    }

    /// In the last reported interval, in units of 1/256.
    pub(crate) fn fraction_lost(&self) -> u8 {
        self.loss.fraction_lost
    }

    pub(crate) fn packets_lost(&self) -> i32 {
        self.loss.packets_lost
    }

    /// From now on its score is just the given one.
    pub(crate) fn set_remote_score(&mut self, score: u8) {
        self.has_remote_score = false;
        self.reset_score(score);
        self.has_remote_score = true;
    }

    fn reset_score(&mut self, score: u8) {
        if self.has_remote_score {
            return;
        }

        let change = self.stream.reset_score(score);

        self.events
            .extend(change.map(RtpStreamRecvEvent::ScoreChanged));
    }

    fn update_score(&mut self) {
        let counters = PriorScoreCounters {
            expected: self.stream.seqs.expected_packets(),
            received: self.packets_received,
            retransmitted: self.packets_retransmitted,
            repaired: self.packets_repaired,
        };
        let prior = &self.prior_score;
        let expected = u64::from(counters.expected.wrapping_sub(prior.expected));
        let received = counters.received - prior.received;
        let mut retransmitted = counters.retransmitted - prior.retransmitted;
        let mut repaired = counters.repaired - prior.repaired;

        self.prior_score = counters;

        if self.inactive || self.has_remote_score {
            return;
        }

        let score = if expected == 0 {
            MAX_SCORE
        } else if received == 0 {
            0
        } else {
            let mut lost = expected.saturating_sub(received);

            // Without RTX repaired packets are counted as received. Add them back so that the packets
            // lost are all those that did not arrive in time, as with RTX.
            if !self.has_rtx() {
                lost += repaired;
            }

            lost = lost.min(expected);

            if repaired > lost {
                retransmitted = retransmitted.saturating_sub(repaired - lost);
                repaired = lost;
            }

            compute_score(
                discount_repaired(lost, repaired, retransmitted, expected),
                expected,
            )
        };
        let change = self.stream.update_score(score);

        self.events
            .extend(change.map(RtpStreamRecvEvent::ScoreChanged));
    }

    /// Returns the inbound-rtp stats and, once a Sender Report has been received, the
    /// remote-outbound-rtp ones.
    ///
    /// `timestamp` are milliseconds since the Unix epoch, and `mid` the one of the Producer.
    pub(crate) fn stats(
        &self,
        now_us: i64,
        timestamp: i64,
        transport_stats_id: &str,
        codec_stats_id: &str,
        mid: Option<&str>,
    ) -> Vec<Stats> {
        let ssrc = self.ssrc();
        let kind = self.mime_type().kind();
        let inbound_id = format!("inbound-rtp-{ssrc}");
        let remote_outbound_id = format!("remote-outbound-rtp-{ssrc}");
        let remote_outbound = self
            .last_sender_report
            .map(|report| RemoteOutboundRtpStats {
                id: remote_outbound_id.clone(),
                timestamp,
                transport_id: transport_stats_id.to_owned(),
                codec_id: codec_stats_id.to_owned(),
                ssrc,
                kind,
                local_id: inbound_id.clone(),
                packets_sent: report.packet_count.into(),
                bytes_sent: report.octet_count.into(),
                remote_timestamp: self
                    .sender_report_mapping()
                    .map(|mapping| time::us_to_ms(time::ntp_to_epoch_us(mapping.ntp_us))),
                reports_sent: self.sender_reports_count,
                round_trip_time: self.stream.rtt.last_secs(),
                total_round_trip_time: self.stream.rtt.total_secs(),
                round_trip_time_measurements: self.stream.rtt.measurements(),
            });
        let recv_bitrate = self.bitrate(now_us).unsigned_abs();
        let recv_bitrate_by_layer = self.bitrate_by_layer(now_us);
        let rtx_stream = self.rtx_stream.as_ref();
        // Retransmissions received over RTX are also part of the stream.
        let with_rtx = |value: u64, rtx_value: fn(&RtxStreamRecv) -> u64| {
            value + rtx_stream.map_or(0, rtx_value)
        };
        let inbound = InboundRtpStats {
            id: inbound_id,
            timestamp,
            transport_id: transport_stats_id.to_owned(),
            codec_id: codec_stats_id.to_owned(),
            ssrc,
            kind,
            remote_id: remote_outbound.is_some().then_some(remote_outbound_id),
            mid: mid.filter(|mid| !mid.is_empty()).map(str::to_owned),
            rid: self.rid_to_expose(),
            rtx_ssrc: self.rtx_ssrc(),
            packets_received: with_rtx(self.packets_received, RtxStreamRecv::packets),
            bytes_received: with_rtx(self.payload_bytes, RtxStreamRecv::payload_bytes),
            header_bytes_received: with_rtx(self.header_bytes, RtxStreamRecv::header_bytes),
            packets_lost: self.packets_lost().into(),
            fraction_lost: f64::from(self.fraction_lost()) / 256.0,
            jitter: self.jitter_secs(),
            packets_discarded: with_rtx(self.packets_discarded(), RtxStreamRecv::packets_discarded),
            packets_failed_decryption: self.packets_failed_decryption,
            retransmitted_packets_received: rtx_stream.map(RtxStreamRecv::packets),
            retransmitted_bytes_received: rtx_stream.map(RtxStreamRecv::payload_bytes),
            packets_repaired: self.packets_repaired,
            nack_count: self.stream.nack_count,
            pli_count: self.pli_count(),
            fir_count: self.fir_count(),
            last_packet_received_timestamp: self
                .last_packet_at_us
                .map(|at_us| timestamp - time::us_to_ms(now_us - at_us)),
            voice_activity_flag: self.stream.voice_activity,
            score: self.score(),
            recv_bitrate,
            recv_bitrate_by_layer,
        };

        std::iter::once(Stats::InboundRtp(inbound))
            .chain(remote_outbound.map(Stats::RemoteOutboundRtp))
            .collect()
    }

    /// Total received bitrate in bps.
    fn bitrate(&self, now_us: i64) -> i64 {
        self.layers_transmission
            .bitrate(0..=u8::MAX, 0..=u8::MAX, now_us)
    }

    /// It is what a receiver gets in K-SVC or simulcast, where a single spatial layer is forwarded.
    fn cumulative_temporal_layer_bitrate(
        &self,
        now_us: i64,
        spatial_layer: u8,
        temporal_layer: u8,
    ) -> i64 {
        self.layers_transmission
            .bitrate(spatial_layer..=spatial_layer, 0..=temporal_layer, now_us)
    }

    /// It is 0 if the given layers are not being received.
    ///
    /// It is what a receiver gets when told to decode the given layers in full SVC, where all the frames
    /// of a picture share its temporal layer and hence are dropped together.
    fn cumulative_bitrate(&self, now_us: i64, spatial_layer: u8, temporal_layer: u8) -> i64 {
        if self.temporal_layer_bitrate(now_us, spatial_layer, temporal_layer) <= 0 {
            return 0;
        }

        self.layers_transmission
            .bitrate(0..=spatial_layer, 0..=temporal_layer, now_us)
    }

    /// What it takes to receive up to each layer. `None` if there is just one.
    fn bitrate_by_layer(&self, now_us: i64) -> Option<BTreeMap<String, u64>> {
        let (spatial_layers, temporal_layers) = (self.spatial_layers(), self.temporal_layers());

        if spatial_layers <= 1 && temporal_layers <= 1 {
            return None;
        }

        let mut bitrates = BTreeMap::new();

        for spatial in 0..spatial_layers {
            for temporal in 0..temporal_layers {
                let bitrate = if self.params().ksvc {
                    self.cumulative_temporal_layer_bitrate(now_us, spatial, temporal)
                } else {
                    self.cumulative_bitrate(now_us, spatial, temporal)
                };

                bitrates.insert(format!("{spatial}.{temporal}"), bitrate.unsigned_abs());
            }
        }

        Some(bitrates)
    }
}

impl ProducerStream for RtpStreamRecv {
    fn score(&self) -> u8 {
        self.stream.score()
    }

    fn has_rtp_inactivity_check(&self) -> bool {
        self.use_rtp_inactivity_check
    }

    fn clock_rate(&self) -> u32 {
        self.stream.clock_rate()
    }

    fn spatial_layers(&self) -> u8 {
        self.stream.spatial_layers()
    }

    fn temporal_layers(&self) -> u8 {
        self.stream.temporal_layers()
    }

    fn max_packet_ts(&self) -> u32 {
        self.stream.max_packet_ts()
    }

    fn remote_capture_at_us_from_abs_capture_time(&self, timestamp: u32) -> Option<i64> {
        let reference = self.last_abs_capture_time?;

        self.interpolate_remote_capture_us(
            reference.ntp_us,
            reference.ts,
            timestamp,
            MAX_ABS_CAPTURE_TIME_INTERPOLATION_US,
        )
    }

    fn remote_capture_at_us_from_sender_report(&self, timestamp: u32) -> Option<i64> {
        let reference = self.sender_report_mapping()?;

        self.interpolate_remote_capture_us(
            reference.ntp_us,
            reference.ts,
            timestamp,
            MAX_SENDER_REPORT_INTERPOLATION_US,
        )
    }

    fn spatial_layer_bitrate(&self, now_us: i64, spatial_layer: u8) -> i64 {
        self.layers_transmission
            .bitrate(spatial_layer..=spatial_layer, 0..=u8::MAX, now_us)
    }

    fn temporal_layer_bitrate(&self, now_us: i64, spatial_layer: u8, temporal_layer: u8) -> i64 {
        self.layers_transmission.bitrate(
            spatial_layer..=spatial_layer,
            temporal_layer..=temporal_layer,
            now_us,
        )
    }

    fn sent_bitrate(
        &self,
        now_us: i64,
        spatial_layers: RangeInclusive<u8>,
        temporal_layers: RangeInclusive<u8>,
        packet_overhead: usize,
    ) -> i64 {
        self.layers_transmission.sustained_bitrate(
            spatial_layers,
            temporal_layers,
            packet_overhead as i64 + self.header_growth,
            now_us,
        )
    }

    fn known_sent_bitrate(&self, now_us: i64, packet_overhead: usize) -> i64 {
        self.layers_transmission
            .known_bitrate(packet_overhead as i64 + self.header_growth, now_us)
    }

    fn key_frame_bitrate(&self, packet_overhead: usize) -> i64 {
        self.layers_transmission
            .key_frame_bitrate(packet_overhead as i64 + self.header_growth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::rtp::packet::Extension;
    use crate::rtc::rtp::parameters::RtpHeaderExtensionUri;

    const NOW_US: i64 = 1_000_000;
    const SSRC: u32 = 5;
    const PAYLOAD_TYPE: u8 = 1;
    const RTX_SSRC: u32 = 1234;
    const RTX_PAYLOAD_TYPE: u8 = 96;
    const VALID_VP8_PAYLOAD: &[u8] = &[0, 1, 2, 3];
    /// It says that an extension byte follows.
    const INVALID_VP8_PAYLOAD: &[u8] = &[0x80];

    fn params() -> RtpStreamParams {
        RtpStreamParams {
            use_nack: true,
            use_pli: true,
            ..RtpStreamParams::new(SSRC, PAYLOAD_TYPE, "video/VP8".parse().unwrap(), 90000)
        }
    }

    fn packet(seq: u16) -> Packet {
        let mut packet = Packet::new();

        packet.set_payload_type(PAYLOAD_TYPE);
        packet.set_sequence_number(seq);
        packet.set_timestamp(4);
        packet.set_ssrc(SSRC);
        assert!(packet.set_payload(VALID_VP8_PAYLOAD));
        packet
    }

    fn sender_report(ntp_seconds: u32, ntp_fractions: u32) -> SenderReport {
        SenderReport {
            ssrc: SSRC,
            ntp: Ntp {
                seconds: ntp_seconds,
                fractions: ntp_fractions,
            },
            rtp_timestamp: 1000,
            packet_count: 10,
            octet_count: 200,
            ..Default::default()
        }
    }

    struct TestStream {
        stream: RtpStreamRecv,
        now_us: i64,
    }

    impl TestStream {
        fn new(params: RtpStreamParams) -> Self {
            Self::with_inactivity_check(params, false)
        }

        fn with_inactivity_check(params: RtpStreamParams, inactivity_check: bool) -> Self {
            Self {
                stream: RtpStreamRecv::new(params, 0, inactivity_check, NOW_US),
                now_us: NOW_US,
            }
        }

        fn with_rtx() -> Self {
            let mut stream = Self::new(params());

            stream.stream.set_rtx(RTX_PAYLOAD_TYPE, RTX_SSRC);
            stream
        }

        fn receive(&mut self, seq: u16) -> bool {
            self.stream.receive_packet(&mut packet(seq), self.now_us)
        }

        fn receive_all(&mut self, seqs: impl IntoIterator<Item = u16>) {
            for seq in seqs {
                self.receive(seq);
            }
        }

        fn receive_payload(&mut self, seq: u16, payload: &[u8]) -> bool {
            let mut packet = packet(seq);

            assert!(packet.set_payload(payload));
            self.stream.receive_packet(&mut packet, self.now_us)
        }

        fn receive_rtx(&mut self, seq: u16, rtx_seq: u16) -> bool {
            self.receive_rtx_payload(seq, rtx_seq, VALID_VP8_PAYLOAD)
        }

        fn receive_rtx_payload(&mut self, seq: u16, rtx_seq: u16, payload: &[u8]) -> bool {
            let mut packet = packet(seq);

            assert!(packet.set_payload(payload));
            assert!(packet.rtx_encode(RTX_PAYLOAD_TYPE, RTX_SSRC, rtx_seq));
            self.stream.receive_rtx_packet(&mut packet, self.now_us)
        }

        fn events(&mut self) -> Vec<RtpStreamRecvEvent> {
            std::iter::from_fn(|| self.stream.poll_event()).collect()
        }

        /// Sequence numbers requested since the last call.
        fn nacked(&mut self) -> Vec<u16> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    RtpStreamRecvEvent::SendRtcpPacket(rtcp::Packet::Nack(nack)) => Some(nack),
                    _ => None,
                })
                .flat_map(|nack| nack.items)
                .flat_map(|item| item.sequence_numbers())
                .collect()
        }

        fn restarts(&mut self) -> usize {
            self.events()
                .iter()
                .filter(|event| matches!(event, RtpStreamRecvEvent::Restarted { .. }))
                .count()
        }

        fn report_block(&mut self) -> ReportBlock {
            self.stream.report_block(0, self.now_us).unwrap()
        }

        /// Score once a Sender Report is received.
        fn score(&mut self) -> u8 {
            let now_us = self.now_us;

            self.stream
                .receive_sender_report(&sender_report(1000, 0), now_us);
            self.stream.stream.score()
        }
    }

    fn score_changed(score: u8, previous_score: u8) -> RtpStreamRecvEvent {
        RtpStreamRecvEvent::ScoreChanged(ScoreChange {
            score,
            previous_score,
        })
    }

    #[test]
    fn nacks() {
        let mut stream = TestStream::new(params());

        stream.receive_all([1, 3]);
        assert_eq!(stream.nacked(), [2]);
        stream.receive_all([2, 4]);
        assert!(stream.nacked().is_empty());
        assert_eq!(stream.stream.next_timeout(), Some(NOW_US + 40_000));

        // Sequence numbers wrap.
        let mut stream = TestStream::new(params());

        stream.receive_all([0xFFFE, 1]);
        assert_eq!(stream.nacked(), [0xFFFF, 0]);
        // It is requested again.
        stream.stream.handle_timeout(NOW_US + 100_000);
        assert_eq!(stream.nacked(), [0xFFFF, 0]);

        // More lost packets than the maximum.
        let mut stream = TestStream::new(params());

        stream.receive_all([1, 1003]);
        assert_eq!(stream.events(), [RtpStreamRecvEvent::KeyFrameRequired]);
    }

    #[test]
    fn long_nacks_are_split() {
        let mut stream = TestStream::new(params());
        let seqs = (0..400).map(|i| i * 17).collect::<Vec<_>>();

        stream.stream.send_nack(&seqs);

        let lengths = stream
            .events()
            .into_iter()
            .map(|event| match event {
                RtpStreamRecvEvent::SendRtcpPacket(rtcp::Packet::Nack(nack)) => nack.items.len(),
                event => panic!("{event:?}"),
            })
            .collect::<Vec<_>>();

        assert_eq!(lengths, [297, 103]);
        assert_eq!(stream.stream.stream.nack_count, 2);
    }

    #[test]
    fn key_frame_requests() {
        let mut stream = TestStream::new(params());

        stream.stream.request_key_frame();
        assert_eq!(
            stream.events(),
            [RtpStreamRecvEvent::SendRtcpPacket(
                Pli {
                    sender_ssrc: 0,
                    media_ssrc: SSRC
                }
                .into()
            )]
        );

        let mut stream = TestStream::new(RtpStreamParams {
            use_pli: false,
            use_fir: true,
            rtcp_sender_ssrc: 9,
            ..params()
        });

        stream.stream.request_key_frame();
        stream.stream.request_key_frame();
        assert_eq!(
            stream.events()[1],
            RtpStreamRecvEvent::SendRtcpPacket(
                Fir {
                    sender_ssrc: 9,
                    media_ssrc: SSRC,
                    items: vec![FirItem {
                        ssrc: SSRC,
                        sequence_number: 2
                    }]
                }
                .into()
            )
        );
        assert_eq!(
            (stream.stream.pli_count(), stream.stream.fir_count()),
            (0, 2)
        );
    }

    /// It does not change what is reported about the media stream.
    #[test]
    fn rtx_packet_ahead_of_the_media_stream() {
        let mut stream = TestStream::with_rtx();

        stream.receive_all(1..=100);
        assert!(stream.receive_rtx(101, 1000));
        assert_eq!(stream.report_block().extended_highest_seq, 100);
        assert_eq!(stream.report_block().total_lost, 0);
    }

    #[test]
    fn rtt() {
        let mut stream = TestStream::new(params()).stream;
        let mut receive = |now_us, last_receiver_report, delay_since_last_receiver_report| {
            let result = stream.receive_dlrr_sub_block(
                &DlrrSubBlock {
                    ssrc: SSRC,
                    last_receiver_report,
                    delay_since_last_receiver_report,
                },
                now_us,
                0,
            );

            (result, stream.rtt_us())
        };

        // Compact NTP timestamps wrap.
        let wrap_us = 65536 * 1_000_000;

        assert_eq!(receive(wrap_us, 0, 0), (None, None));
        assert_eq!(
            receive(wrap_us, 0xFFFF_0000, 0x8000),
            (Some(500_000), Some(500_000))
        );
        assert_eq!(receive(wrap_us, 0, 0), (None, Some(500_000)));
        // Negative.
        assert_eq!(
            receive(20_000_000, 0x0014_0000, 0x8000),
            (Some(1000), Some(1000))
        );
    }

    #[test]
    fn sender_reports() {
        let mut stream = TestStream::new(params()).stream;

        // There is no NTP timestamp.
        assert!(stream.receive_sender_report(&sender_report(0, 0), NOW_US));
        assert_eq!(stream.sender_report_received_at_us(), None);
        assert_eq!(stream.sender_report_mapping(), None);
        assert!(stream.receive_sender_report(&sender_report(1000, 0), NOW_US));
        assert!(!stream.receive_sender_report(&sender_report(1000, 0), NOW_US));
        assert_eq!(stream.sender_report_received_at_us(), Some(NOW_US));
        assert_eq!(
            stream.sender_report_mapping(),
            Some(SenderReportMapping {
                ntp_us: 1_000_000_000,
                ts: 1000
            })
        );
    }

    #[test]
    fn report_blocks() {
        let mut stream = TestStream::with_rtx();
        let report = sender_report(0x0001_0002, 0x0003_0000);

        assert_eq!(stream.stream.report_block(0, NOW_US), None);
        assert_eq!(stream.stream.rtx_report_block(NOW_US), None);
        stream.receive_all([1, 2, 4]);
        stream
            .stream
            .receive_sender_report(&report, NOW_US - 500_000);

        let expected = ReportBlock {
            ssrc: SSRC,
            fraction_lost: 64,
            total_lost: 1,
            extended_highest_seq: 4,
            jitter: 0,
            last_sender_report: 0x0002_0003,
            delay_since_last_sender_report: 0x8000,
        };

        assert_eq!(stream.report_block(), expected);
        // Nothing was lost since the previous one.
        assert_eq!(
            stream.report_block(),
            ReportBlock {
                fraction_lost: 0,
                ..expected
            }
        );

        assert!(!stream.receive_rtx(1, 1000));

        let expected = ReportBlock {
            ssrc: RTX_SSRC,
            extended_highest_seq: 1000,
            ..Default::default()
        };

        stream
            .stream
            .receive_rtx_sender_report(&sender_report(0, 0), NOW_US);
        assert_eq!(stream.stream.rtx_report_block(NOW_US), Some(expected));
        stream
            .stream
            .receive_rtx_sender_report(&report, NOW_US - 500_000);
        assert_eq!(
            stream.stream.rtx_report_block(NOW_US),
            Some(ReportBlock {
                last_sender_report: 0x0002_0003,
                delay_since_last_sender_report: 0x8000,
                ..expected
            })
        );
    }

    #[test]
    fn worst_remote_fraction_lost() {
        for (use_in_band_fec, remote, fraction_lost, total_lost) in [
            (true, 128, 128, 50),
            (true, 1, 25, 10),
            (false, 128, 25, 10),
        ] {
            let mut stream = TestStream::new(RtpStreamParams {
                use_in_band_fec,
                use_nack: false,
                ..params()
            });

            stream.receive_all((1..=100).filter(|seq| !(11..=20).contains(seq)));

            let report_block = stream.stream.report_block(remote, NOW_US).unwrap();

            assert_eq!(report_block.fraction_lost, fraction_lost);
            assert_eq!(report_block.total_lost, total_lost);
            // The local ones are not affected.
            assert_eq!(stream.stream.fraction_lost(), 25);
            assert_eq!(stream.stream.packets_lost(), 10);
        }
    }

    #[test]
    fn streams_that_receive_nothing_are_not_reported() {
        let mut stream = TestStream::with_rtx();
        let has_report_blocks = |stream: &TestStream| {
            (
                stream.stream.has_report_block(stream.now_us),
                stream.stream.has_rtx_report_block(stream.now_us),
            )
        };

        assert_eq!(has_report_blocks(&stream), (false, false));
        stream.receive(1);
        stream.receive_rtx(2, 1000);
        stream.now_us += RTCP_REPORT_BLOCK_TIMEOUT_US - 1;
        assert_eq!(has_report_blocks(&stream), (true, true));
        stream.now_us += 1;
        assert_eq!(has_report_blocks(&stream), (false, false));
        assert_eq!(stream.stream.report_block(0, stream.now_us), None);
        stream.receive(3);
        assert_eq!(has_report_blocks(&stream), (true, false));

        // Even if the packets are not valid for the codec.
        let mut stream = TestStream::new(params());

        assert!(!stream.receive_payload(1, INVALID_VP8_PAYLOAD));
        assert_eq!(has_report_blocks(&stream), (true, false));
    }

    #[test]
    fn bye() {
        let mut stream = TestStream::with_inactivity_check(params(), true);

        stream.receive(1);
        stream.score();
        assert_eq!(stream.stream.inactivity_timer_us, Some(NOW_US + 1_500_000));
        stream.stream.receive_bye();
        assert_eq!(stream.events(), [score_changed(0, 10)]);
        assert_eq!(stream.stream.inactivity_timer_us, None);
        assert!(!stream.stream.has_report_block(NOW_US));
        assert_eq!(stream.stream.sender_report_received_at_us(), None);
        assert_eq!(stream.stream.sender_report_mapping(), None);

        // A packet activates it again.
        stream.receive(2);
        assert_eq!(stream.events(), [score_changed(10, 0)]);
        assert_eq!(stream.stream.inactivity_timer_us, Some(NOW_US + 1_500_000));
        assert_eq!(stream.report_block().last_sender_report, 0);
    }

    #[test]
    fn rtx_bye() {
        let mut stream = TestStream::with_rtx();

        stream.receive_rtx(1, 1000);
        stream
            .stream
            .receive_rtx_sender_report(&sender_report(1000, 0), NOW_US);
        stream.events();
        stream.stream.receive_rtx_bye();
        assert!(!stream.stream.has_rtx_report_block(NOW_US));
        assert!(stream.events().is_empty());
        stream.receive_rtx(2, 1001);
        assert_eq!(
            stream
                .stream
                .rtx_report_block(NOW_US)
                .unwrap()
                .last_sender_report,
            0
        );
    }

    #[test]
    fn inactivity() {
        for (use_dtx, interval_us) in [(false, 1_500_000), (true, 5_000_000)] {
            let mut stream = TestStream::with_inactivity_check(
                RtpStreamParams {
                    use_dtx,
                    ..params()
                },
                true,
            );
            let timeout_us = NOW_US + interval_us;

            assert_eq!(stream.stream.next_timeout(), Some(timeout_us));
            stream.stream.handle_timeout(timeout_us - 1);
            assert!(stream.events().is_empty());
            stream.stream.handle_timeout(timeout_us);
            assert_eq!(stream.events(), [score_changed(0, 10)]);
            assert_eq!(stream.stream.inactivity_timer_us, None);
            // It does not run until packets arrive.
            stream.stream.resume(timeout_us);
            assert_eq!(stream.stream.inactivity_timer_us, None);
            // Not even with just padding.
            assert!(stream.receive_payload(1, &[]));
            assert_eq!(stream.stream.inactivity_timer_us, None);
            stream.now_us = timeout_us;
            stream.receive(2);
            assert_eq!(stream.events(), [score_changed(10, 0)]);
            assert_eq!(
                stream.stream.inactivity_timer_us,
                Some(timeout_us + interval_us)
            );
            stream.stream.pause();
            assert_eq!(stream.stream.inactivity_timer_us, None);
            stream.stream.resume(timeout_us + 1);
            assert_eq!(
                stream.stream.inactivity_timer_us,
                Some(timeout_us + 1 + interval_us)
            );
        }
    }

    #[test]
    fn first_sequence_number_is_zero() {
        let mut stream = TestStream::with_rtx();

        stream.receive_all(0..=2);

        for seq in 0..=2 {
            assert!(!stream.receive_rtx(seq, seq));
        }

        for report_block in [
            stream.report_block(),
            stream.stream.rtx_report_block(NOW_US).unwrap(),
        ] {
            assert_eq!(
                (report_block.fraction_lost, report_block.total_lost),
                (0, 0)
            );
            assert_eq!(report_block.extended_highest_seq, 2);
        }

        assert_eq!(stream.score(), 10);
    }

    #[test]
    fn losses_across_a_restart() {
        for (seqs, fraction_lost, total_lost) in [
            (&[1, 2, 3, 4, 6, 30000, 30001, 30002, 30004][..], 51, 2),
            // The cycle is forgotten.
            (&[65534, 65535, 0, 1, 30000, 30001, 30002], 0, 0),
        ] {
            let mut stream = TestStream::new(RtpStreamParams {
                use_nack: false,
                ..params()
            });

            stream.receive_all(seqs.iter().copied());

            let report_block = stream.report_block();

            assert_eq!(report_block.fraction_lost, fraction_lost);
            assert_eq!(report_block.total_lost, total_lost);
            assert_eq!(
                report_block.extended_highest_seq,
                u32::from(*seqs.last().unwrap())
            );
        }

        let mut stream = TestStream::new(params());

        stream.receive_all([1, 2, 3]);
        assert_eq!(stream.score(), 10);
        stream.receive_all([30000, 30001, 30002]);
        assert_eq!(stream.score(), 10);
    }

    #[test]
    fn restarts_are_notified_once() {
        let mut stream = TestStream::new(params());

        stream.receive_all([1, 2, 3, 30000]);
        assert_eq!(stream.restarts(), 0);
        stream.receive(30001);
        assert_eq!(
            stream.events(),
            [RtpStreamRecvEvent::Restarted {
                is_key_frame: false
            }]
        );
        stream.receive(30002);
        assert_eq!(stream.restarts(), 0);

        // Backwards. Packets lost after it are requested.
        stream.receive_all([1000, 1001, 1002]);
        assert!(stream.nacked().is_empty());
        stream.receive(1004);
        assert_eq!(stream.nacked(), [1003]);
    }

    #[test]
    fn scores() {
        // Without RTX.
        let mut stream = TestStream::new(params());

        stream.receive_all((1..=22).filter(|seq| !(5..=7).contains(seq)));
        assert_eq!(stream.nacked(), [5, 6, 7]);
        stream.receive_all([5, 6]);
        // round((21 / 22)^4 * 10)
        assert_eq!(stream.score(), 8);

        // With RTX, being each packet retransmitted twice.
        let mut stream = TestStream::with_rtx();

        stream.receive_all((1..=22).filter(|seq| !(5..=6).contains(seq)));

        for (rtx_seq, (seq, repairs)) in (0..).zip([(5, true), (6, true), (5, false), (6, false)]) {
            assert_eq!(stream.receive_rtx(seq, rtx_seq), repairs);
        }

        assert_eq!(stream.score(), 8);

        // Nothing is received.
        let mut stream = TestStream::new(params());

        stream.receive(1);
        assert_eq!(stream.score(), 10);
        // Average of the last scores.
        assert_eq!(stream.stream.stream.update_score(0).unwrap().score, 3);
        assert_eq!(stream.stream.stream.update_score(0).unwrap().score, 2);
    }

    /// Retransmissions older than the allowed misorder are neither forwarded nor restart the stream.
    #[test]
    fn late_retransmissions() {
        for with_rtx in [true, false] {
            let mut stream = if with_rtx {
                TestStream::with_rtx()
            } else {
                TestStream::new(params())
            };

            stream.receive_all([1, 4]);
            assert_eq!(stream.nacked(), [2, 3]);
            stream.receive_all(5..=2004);
            // Later than the timeout of the report blocks.
            stream.now_us += RTCP_REPORT_BLOCK_TIMEOUT_US;

            // The second copies are duplicates.
            for (rtx_seq, seq) in (0..).zip([2, 3, 2, 3]) {
                assert!(!if with_rtx {
                    stream.receive_rtx(seq, rtx_seq)
                } else {
                    stream.receive(seq)
                });
            }

            assert_eq!(stream.stream.packets_discarded(), 2);
            assert_eq!(stream.stream.has_report_block(stream.now_us), !with_rtx);
            stream.receive(2005);
            assert_eq!(stream.restarts(), 0);

            let report_block = stream.report_block();

            assert_eq!(report_block.extended_highest_seq, 2005);
            assert_eq!(report_block.total_lost, if with_rtx { 2 } else { 0 });
        }

        // Not requested.
        let mut stream = TestStream::with_rtx();

        stream.receive_all(1..=2004);
        assert!(!stream.receive_rtx(3, 0));
        assert!(!stream.receive_rtx(4, 1));
        assert_eq!(stream.restarts(), 0);
    }

    #[test]
    fn invalid_payloads() {
        for (mime_type, valid, invalid) in [
            ("video/VP8", VALID_VP8_PAYLOAD, INVALID_VP8_PAYLOAD),
            ("video/VP9", VALID_VP8_PAYLOAD, &[0x80]),
        ] {
            let mut stream = TestStream::new(RtpStreamParams {
                mime_type: mime_type.parse().unwrap(),
                ..params()
            });

            assert!(stream.receive_payload(1, valid));
            assert!(!stream.receive_payload(2, invalid));
            assert!(stream.receive_payload(3, valid));
            assert!(stream.nacked().is_empty());
            assert_eq!(stream.report_block().total_lost, 0);
        }

        // It is not requested again.
        let mut stream = TestStream::with_rtx();

        stream.receive_all([1, 3]);
        assert_eq!(stream.nacked(), [2]);
        assert!(!stream.receive_rtx_payload(2, 0, INVALID_VP8_PAYLOAD));
        assert!(!stream.receive_rtx(2, 1));
    }

    #[test]
    fn invalid_rtx_packets() {
        let mut stream = TestStream::new(params());

        stream.receive(1);
        assert!(!stream.receive_rtx(2, 0));
        stream.stream.set_rtx(97, RTX_SSRC);
        assert!(!stream.receive_rtx(2, 0));

        let mut stream = TestStream::with_rtx();
        let mut packet = packet(1);

        packet.set_payload_type(RTX_PAYLOAD_TYPE);
        packet.set_ssrc(RTX_SSRC);
        assert!(packet.set_payload(&[]));
        assert!(!stream.stream.receive_rtx_packet(&mut packet, NOW_US));
        // Too far ahead.
        stream.receive(1);
        assert!(!stream.receive_rtx(5000, 1));
        assert_eq!(stream.stream.packets_discarded(), 1);
    }

    #[test]
    fn jitter() {
        let mut stream = TestStream::new(params());
        let mut receive = |seq, timestamp, now_us| {
            let mut packet = packet(seq);

            packet.set_timestamp(timestamp);
            assert!(stream.stream.receive_packet(&mut packet, now_us));
            stream.now_us = now_us;
            stream.report_block().jitter
        };

        assert_eq!(receive(1, 4, NOW_US), 0);
        assert_eq!(receive(2, 4, NOW_US), 0);
        assert_eq!(receive(4, 4, NOW_US), 0);
        // Late packets are left out.
        assert_eq!(receive(3, 4, NOW_US + 1_000_000), 0);
        // So are timestamp jumps.
        assert_eq!(receive(5, 1_000_000_004, NOW_US), 0);
        // 1600 / 16
        assert_eq!(receive(6, 1_000_001_604, NOW_US), 100);
    }

    #[test]
    fn fraction_lost_is_truncated() {
        let mut stream = TestStream::new(params());

        stream.receive_all([1, 2, 3, 4, 6]);
        // 42.67
        assert_eq!(stream.report_block().fraction_lost, 42);
    }

    #[test]
    fn packets_lost_are_saturated() {
        let mut stream = TestStream::new(RtpStreamParams {
            use_nack: false,
            ..params()
        });

        // As many as possible are lost between each two of them.
        for i in 0..720_000u32 {
            assert!(stream.receive((i * 2999) as u16));
        }

        assert_eq!(stream.report_block().total_lost, i32::MAX);
        assert_eq!(stream.stream.packets_lost(), i32::MAX);
    }

    #[test]
    fn layers() {
        let mut stream = TestStream::new(RtpStreamParams {
            mime_type: "video/VP9".parse().unwrap(),
            spatial_layers: 2,
            temporal_layers: 2,
            ..params()
        });
        let activity_changed =
            |spatial_layer, is_active| RtpStreamRecvEvent::SpatialLayerActivityChanged {
                spatial_layer,
                is_active,
            };
        // Packets per layer of 1000 bits every 10 milliseconds.
        let send = |stream: &mut TestStream, first_seq: u16, layers: &[(u8, u8)]| {
            let mut seq = first_seq;

            for _ in 0..100 {
                stream.now_us += 10_000;

                for (spatial, temporal) in layers {
                    let mut payload = vec![0; 113];

                    // Not a key frame nor flexible mode, with layer indices.
                    payload[..3].copy_from_slice(&[0x6C, temporal << 5 | spatial << 1, 0]);
                    assert!(stream.receive_payload(seq, &payload));
                    seq += 1;
                }
            }
        };

        send(&mut stream, 1, &[(0, 0), (0, 1), (1, 0)]);

        let now_us = stream.now_us;
        let recv = &stream.stream;
        let layer = recv.temporal_layer_bitrate(now_us, 0, 0);

        assert!((95_000..105_000).contains(&layer), "{layer}");
        assert_eq!(recv.temporal_layer_bitrate(now_us, 1, 0), layer);
        assert_eq!(recv.temporal_layer_bitrate(now_us, 1, 1), 0);
        assert_eq!(recv.bitrate(now_us), layer * 3);
        assert_eq!(recv.spatial_layer_bitrate(now_us, 0), layer * 2);
        assert_eq!(
            recv.cumulative_temporal_layer_bitrate(now_us, 0, 1),
            layer * 2
        );
        assert_eq!(recv.cumulative_temporal_layer_bitrate(now_us, 1, 1), layer);
        assert_eq!(recv.cumulative_bitrate(now_us, 0, 1), layer * 2);
        assert_eq!(recv.cumulative_bitrate(now_us, 1, 0), layer * 2);
        assert_eq!(recv.cumulative_bitrate(now_us, 1, 1), 0);
        assert_eq!(recv.cumulative_bitrate(now_us, 7, 7), 0);

        // There are 100 packets per second of 125 bytes in each layer.
        let received = recv.bitrate(now_us);

        stream.stream.packet_mangled(100, 115);

        let recv = &stream.stream;

        assert_eq!(recv.bitrate(now_us), received);

        for (spatial, temporal, layers) in [(0..=0, 0..=0, 1), (0..=1, 0..=0, 2), (0..=1, 0..=1, 3)]
        {
            let sent = recv.sent_bitrate(now_us, spatial, temporal, 35);
            let expected = layer * layers * (125 + 35 + 15) / 125;

            assert!((sent - expected).abs() <= 3, "{sent} {expected}");
        }

        let by_layer = recv.bitrate_by_layer(now_us).unwrap();

        assert_eq!(by_layer.len(), 4);
        assert_eq!(by_layer["1.0"], layer.unsigned_abs() * 2);

        let handle_timeout = |stream: &mut TestStream| {
            stream.stream.handle_timeout(stream.now_us);

            let mut events = stream.events();

            events.retain(|event| *event != RtpStreamRecvEvent::LayersMeasured);
            events
        };

        stream.now_us = NOW_US + 1_500_000 - 1;
        assert_eq!(handle_timeout(&mut stream), []);
        stream.now_us += 1;
        assert_eq!(
            handle_timeout(&mut stream),
            [activity_changed(0, true), activity_changed(1, true)]
        );

        // The highest one stops.
        for i in 0..3 {
            send(&mut stream, 301 + i * 100, &[(0, 0)]);
        }

        assert_eq!(handle_timeout(&mut stream), [activity_changed(1, false)]);
    }

    /// A layer that fits in the link must not seem bigger because of the key frame that it starts with.
    #[test]
    fn key_frames_are_spread_over_the_window() {
        let mut stream = TestStream::new(params());
        let receive_frame =
            |stream: &mut TestStream, seqs: RangeInclusive<u16>, is_key_frame: bool| {
                let first_seq = *seqs.start();

                for seq in seqs {
                    let mut packet = packet(seq);
                    let mut payload = [1; 113];

                    // Just the first packet has the header that tells whether it is a key frame.
                    payload[0] = if seq == first_seq { 0x10 } else { 0 };
                    payload[1] = u8::from(!is_key_frame);
                    packet.set_timestamp(first_seq.into());
                    assert!(packet.set_payload(&payload));
                    assert!(stream.stream.receive_packet(&mut packet, stream.now_us));
                }
            };

        // In kbps, both the received one and what it takes to send it without and with overhead.
        let assert_bitrates = |stream: &TestStream, expected: [i64; 3]| {
            let (recv, now_us) = (&stream.stream, stream.now_us);
            let bitrates = [
                recv.bitrate(now_us),
                recv.sent_bitrate(now_us, 0..=0, 0..=0, 0),
                recv.sent_bitrate(now_us, 0..=0, 0..=0, 125),
            ];

            for (bitrate, expected) in bitrates.into_iter().zip(expected) {
                assert!(
                    (bitrate / 1000 - expected).abs() <= 3,
                    "{bitrates:?} {expected}"
                );
            }
        };

        // 100 kbits, and 1 kbit every 10 milliseconds.
        receive_frame(&mut stream, 1..=100, true);
        stream.now_us += 49_000;
        // Nothing tells yet what it will take.
        assert_bitrates(&stream, [1980, 1980, 3960]);

        // The time that the packets of a frame take to arrive does not matter.
        for seq in 101..=105 {
            receive_frame(&mut stream, seq..=seq, false);
            stream.now_us += 1000;
        }

        assert_bitrates(&stream, [1891, 40 + 90, 80 + 180]);

        for seq in 106..=150 {
            stream.now_us += 10_000;
            receive_frame(&mut stream, seq..=seq, false);
        }

        assert_bitrates(&stream, [295, 40 + 98, 80 + 196]);

        for seq in 151..=400 {
            stream.now_us += 10_000;
            receive_frame(&mut stream, seq..=seq, false);
        }

        assert_bitrates(&stream, [100, 100, 200]);

        // Once the window is filled it makes no difference.
        receive_frame(&mut stream, 401..=500, true);
        assert_bitrates(&stream, [140, 140, 280]);
    }

    /// The size of the key frame does not change what the rest takes.
    #[test]
    fn small_key_frames() {
        for key_frame_len in [100, 1200] {
            let mut stream = TestStream::new(params());

            // 32 kbps.
            for seq in 1..=10 {
                let mut packet = packet(seq);
                let mut payload = vec![1; if seq == 1 { key_frame_len } else { 200 - 12 }];

                payload[0] = 0x10;
                payload[1] = u8::from(seq != 1);
                packet.set_timestamp(seq.into());
                assert!(packet.set_payload(&payload));
                assert!(stream.stream.receive_packet(&mut packet, stream.now_us));
                stream.now_us += 50_000;
            }

            let bitrate = stream
                .stream
                .sent_bitrate(stream.now_us - 1000, 0..=0, 0..=0, 0);
            let key_frame_bitrate = (key_frame_len as i64 + 12) * 8 * 2 / 5;
            // There is a packet less than intervals.
            let expected = 32_000 * 9 / 10 + key_frame_bitrate;

            assert!(
                (bitrate - expected).abs() < 100,
                "{key_frame_len}: {bitrate} {expected}"
            );
        }
    }

    #[test]
    fn layers_are_measured_from_scratch_after_a_window_without_media() {
        for (use_dtx, window_us) in [(false, 2_500_000), (true, 6_000_000)] {
            let mut stream = TestStream::new(RtpStreamParams {
                use_dtx,
                ..params()
            });
            let measured_after_us = |stream: &mut TestStream| -> Vec<_> {
                std::iter::from_fn(|| {
                    let timeout_us = stream.stream.next_timeout()?;

                    stream.stream.handle_timeout(timeout_us);
                    assert_eq!(stream.events(), [RtpStreamRecvEvent::LayersMeasured]);

                    Some(timeout_us - stream.now_us)
                })
                .collect()
            };
            let expected: Vec<_> = (1..=window_us / 250_000).map(|n| n * 250_000).collect();

            stream.receive(1);
            assert_eq!(measured_after_us(&mut stream), expected);
            stream.now_us += window_us - 1;
            stream.receive(2);
            assert_eq!(measured_after_us(&mut stream), []);
            // Padding is not measured.
            stream.now_us += window_us - 1;
            assert!(stream.receive_payload(3, &[]));
            assert_eq!(measured_after_us(&mut stream), []);
            stream.now_us += 1;
            stream.receive(4);
            assert_eq!(measured_after_us(&mut stream), expected);
        }
    }

    #[test]
    fn capture_times() {
        let mut stream = TestStream::new(params()).stream;
        let mut value = [0; 16];

        // Sender 1 second behind the capture system.
        value[..8].copy_from_slice(&(100u64 << 32).to_be_bytes());
        value[8..].copy_from_slice(&(1u64 << 32).to_be_bytes());

        let mut packet = packet(1);

        assert!(packet.set_extensions(&[Extension {
            uri: RtpHeaderExtensionUri::AbsCaptureTime,
            id: 1,
            value: &value,
        }]));
        assert!(!stream.has_abs_capture_time());
        assert_eq!(stream.remote_capture_at_us_from_abs_capture_time(4), None);
        assert_eq!(stream.remote_capture_at_us_from_sender_report(4), None);
        assert!(stream.receive_packet(&mut packet, NOW_US));
        assert!(stream.has_abs_capture_time());
        stream.receive_sender_report(&sender_report(5, 0), NOW_US);

        for (seconds, expected) in [
            (0, Some(99_000_000)),
            (5, Some(104_000_000)),
            (-5, Some(94_000_000)),
            (6, None),
        ] {
            assert_eq!(
                stream.remote_capture_at_us_from_abs_capture_time(
                    4u32.wrapping_add_signed(seconds * 90000)
                ),
                expected
            );
        }

        for (seconds, expected) in [
            (10, Some(15_000_000)),
            (-5, Some(0)),
            // Negative.
            (-6, None),
            (11, None),
        ] {
            assert_eq!(
                stream.remote_capture_at_us_from_sender_report(
                    1000u32.wrapping_add_signed(seconds * 90000)
                ),
                expected
            );
        }
    }

    #[test]
    fn stats() {
        let mut stream = TestStream::with_rtx();

        stream.receive_all([1, 3]);
        assert!(stream.receive_rtx(2, 0));
        stream.stream.receive_packet_failed_decryption();

        let stats = |stream: &TestStream| {
            stream
                .stream
                .stats(NOW_US + 100_000, 5000, "transport", "codec", Some("mid"))
        };

        assert_eq!(stats(&stream).len(), 1);
        stream.report_block();
        stream.score();

        let [Stats::InboundRtp(inbound), Stats::RemoteOutboundRtp(remote)] = &stats(&stream)[..]
        else {
            panic!("wrong stats");
        };

        assert_eq!(inbound.id, "inbound-rtp-5");
        assert_eq!(inbound.remote_id.as_ref(), Some(&remote.id));
        assert_eq!(remote.local_id, inbound.id);
        assert_eq!(inbound.mid.as_deref(), Some("mid"));
        assert_eq!(
            (inbound.rid.as_ref(), inbound.rtx_ssrc),
            (None, Some(RTX_SSRC))
        );
        assert_eq!(inbound.packets_received, 3);
        // The RTX one also has the original sequence number.
        assert_eq!(inbound.bytes_received, 4 + 4 + 6);
        assert_eq!(inbound.header_bytes_received, 12 * 3);
        assert_eq!(inbound.retransmitted_packets_received, Some(1));
        assert_eq!(inbound.retransmitted_bytes_received, Some(6));
        assert_eq!(inbound.packets_repaired, 1);
        assert_eq!((inbound.packets_lost, inbound.nack_count), (1, 1));
        assert_eq!(inbound.packets_failed_decryption, 1);
        assert_eq!(inbound.last_packet_received_timestamp, Some(4900));
        assert_eq!(inbound.recv_bitrate_by_layer, None);
        assert_eq!((remote.packets_sent, remote.bytes_sent), (10, 200));
        assert_eq!(remote.reports_sent, 1);
        assert_eq!(remote.round_trip_time, None);

        let dump = stream.stream.dump();

        assert_eq!(dump.params.mime_type.as_str(), "video/VP8");
        assert_eq!(dump.params.rtx_payload_type, Some(RTX_PAYLOAD_TYPE));
        assert_eq!(dump.score, stream.stream.stream.score());
    }
}
