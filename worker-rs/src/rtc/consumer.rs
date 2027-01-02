use crate::channel::Registration;
use crate::error::{ms_new_type_error, Result};
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::protocol::{TransportConsumeRequest, TransportConsumeResponse, WorkerNotification};
use crate::rtc::bwe::retransmission_limiter::RetransmissionLimiter;
use crate::rtc::consts::MID_RTP_EXTENSION_MAX_LENGTH;
use crate::rtc::consumer_types::VideoLayers;
use crate::rtc::keys::{ProducerKey, TransportKey};
use crate::rtc::producer::{bwe_support, is_rtcp_due, stream_params, type_name, Producer};
use crate::rtc::producer_stream_manager::{
    BitrateOption, BitrateOptions, ConsumerState, ProcessResult, ProducerStreamManager,
    ProducerStreamManagerEvent, ProducerStreamManagerParams, ProducerStreams, SentState,
};
use crate::rtc::rtcp;
use crate::rtc::rtp::codecs::{CodecKind, EncodingContext, EncodingContextParams};
use crate::rtc::rtp::consumer_mapping::ConsumerMapping;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::rtp::packet_pool::PacketPool;
use crate::rtc::rtp::parameters::{
    ExtensionMapping, MediaKind, RtpEncodingParameters, RtpHeaderExtensionUri, RtpParameters,
    RtpParametersType,
};
use crate::rtc::rtp::red;
use crate::rtc::rtp::rtp_stream_send::{Loss, ReceiverReportResult, RtpStreamSend};
use crate::rtc::seq_manager::SeqManager;
use crate::rtc::stats::Stats;
use crate::rtc::transport::BweSupport;
use crate::shared::Shared;
use crate::types::{
    ConsumerDump, ConsumerFirTraceInfo, ConsumerKeyFrameTraceInfo, ConsumerLayers,
    ConsumerPliTraceInfo, ConsumerRtpTraceInfo, ConsumerScore, ConsumerTraceEventData,
    ConsumerTraceEventDirection, ConsumerTraceEventType,
};
use crate::utils::crypto::random_index;
use std::collections::{HashMap, VecDeque};
use std::mem;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Consumer";

const TARGET_LAYER_RETRANSMISSION_BUFFER_SIZE: usize = 30;

/// What the Router must do on behalf of a Consumer.
#[derive(Debug)]
pub(crate) enum ConsumerEvent {
    SendRtpPacket {
        packet: Box<Packet>,
        /// Index of the stream to be told if it could not be sent.
        stream_index: usize,
        is_retransmission: bool,
    },
    KeyFrameRequested {
        mapped_ssrc: u32,
    },
    /// The bitrate must be distributed again among the Consumers of the Transport.
    NeedBitrateChange,
}

/// Stream sent to the remote side.
struct SendStream {
    stream: RtpStreamSend,
    /// SSRC that packets of the Producer have.
    mapped_ssrc: u32,
    seq_manager: SeqManager,
    /// Packets of the target layer that arrived before the first one of the key frame, sorted by
    /// sequence number.
    pending_packets: Vec<Rc<Packet>>,
}

impl SendStream {
    fn store_pending_packet(&mut self, packet: &Rc<Packet>) {
        let seq = packet.sequence_number();
        let index = self
            .pending_packets
            .partition_point(|other| SeqManager::<16>::is_lower(other.sequence_number(), seq));

        match self.pending_packets.get(index) {
            Some(other) if other.sequence_number() == seq => {
                self.pending_packets[index] = Rc::clone(packet);
            }
            _ => self.pending_packets.insert(index, Rc::clone(packet)),
        }

        if self.pending_packets.len() > TARGET_LAYER_RETRANSMISSION_BUFFER_SIZE {
            self.pending_packets.remove(0);
        }
    }
}

/// Its methods take the Producer it consumes from, since it needs the state of its streams. It must be
/// polled after calling any of them.
pub(crate) struct Consumer {
    pub(crate) transport: TransportKey,
    pub(crate) producer: ProducerKey,
    pub(crate) kind: MediaKind,
    /// Whether the Router may have a timer for it, which is the case if it had something to wait for when
    /// it was flushed.
    pub(crate) is_scheduled: bool,
    registration: Registration,
    shared: Rc<Shared>,
    transport_stats_id: String,
    producer_id: String,
    type_: RtpParametersType,
    rtp_parameters: RtpParameters,
    consumable_encodings: Vec<RtpEncodingParameters>,
    extension_mapping: ExtensionMapping,
    /// `None` if the packets sent have the payload types and header extension ids of the Router.
    mapping: Option<Rc<ConsumerMapping>>,
    /// Payload types that the media codecs and audio RED have in the Router.
    supported_payload_types: Vec<u8>,
    /// Just one unless it is a pipe.
    streams: Vec<SendStream>,
    manager: ProducerStreamManager,
    paused: bool,
    producer_paused: bool,
    transport_connected: bool,
    bwe_managed: bool,
    priority: u8,
    last_sent_packet_has_marker: bool,
    last_rtcp_sent_at_us: i64,
    trace_events: Vec<ConsumerTraceEventType>,
    events: VecDeque<ConsumerEvent>,
}

/// Payload types of the media codecs and of audio RED.
fn sent_payload_types(parameters: &RtpParameters) -> impl Iterator<Item = u8> + '_ {
    parameters
        .codecs
        .iter()
        .filter(|codec| codec.mime_type.is_media_codec() || codec.mime_type.is_audio_red())
        .map(|codec| codec.payload_type)
}

impl Consumer {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        shared: &Rc<Shared>,
        registration: Registration,
        transport: TransportKey,
        transport_stats_id: String,
        producer_key: ProducerKey,
        producer: &Producer,
        data: TransportConsumeRequest,
    ) -> Result<Self> {
        const FUNC: &str = "Consumer";

        let kind = data.kind;
        let pipe = data.r#type == RtpParametersType::Pipe;
        let rtp_parameters = RtpParameters::new(data.rtp_parameters)?;

        if rtp_parameters.mid.len() > MID_RTP_EXTENSION_MAX_LENGTH {
            return Err(ms_new_type_error!(
                FUNC,
                "rtpParameters.mid too long [len:{}, max len:{MID_RTP_EXTENSION_MAX_LENGTH}]",
                rtp_parameters.mid.len()
            ));
        }

        for encoding in &rtp_parameters.encodings {
            if encoding.ssrc.is_none() {
                return Err(ms_new_type_error!(
                    FUNC,
                    "invalid encoding in rtpParameters (missing ssrc)"
                ));
            }

            if encoding.rtx_ssrc == Some(0) {
                return Err(ms_new_type_error!(
                    FUNC,
                    "invalid encoding in rtpParameters (missing rtx.ssrc)"
                ));
            }
        }

        if !pipe && rtp_parameters.encodings.len() != 1 {
            return Err(ms_new_type_error!(
                FUNC,
                "rtpParameters.encodings must have a single encoding in non pipe Consumer"
            ));
        }

        let encoding = &rtp_parameters.encodings[0];
        let consumable_encodings = data
            .consumable_rtp_encodings
            .into_iter()
            .map(|consumable| RtpEncodingParameters::new(consumable, encoding.codec_payload_type))
            .collect::<Result<Vec<_>>>()?;
        let mapped_ssrcs = consumable_encodings
            .iter()
            .map(|encoding| encoding.ssrc)
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                ms_new_type_error!(
                    FUNC,
                    "wrong encoding in consumableRtpEncodings (missing ssrc)"
                )
            })?;

        validate_consumable_encodings(&mapped_ssrcs, producer)?;

        if pipe && rtp_parameters.encodings.len() != mapped_ssrcs.len() {
            return Err(ms_new_type_error!(
                FUNC,
                "number of rtpParameters.encodings and consumableRtpEncodings do not match"
            ));
        }

        let extension_mapping = ExtensionMapping::new(&rtp_parameters.header_extensions);
        let first_mode = &consumable_encodings[0].scalability_mode;
        let type_ = if pipe {
            RtpParametersType::Pipe
        } else if consumable_encodings.len() > 1 {
            RtpParametersType::Simulcast
        } else if first_mode.spatial_layers > 1 || first_mode.temporal_layers > 1 {
            RtpParametersType::Svc
        } else {
            RtpParametersType::Simple
        };
        let manager = create_manager(
            type_,
            kind,
            &rtp_parameters,
            mapped_ssrcs,
            &extension_mapping,
            data.preferred_layers,
            data.ignore_dtx,
        )?;
        let payload_types = data
            .codecs_mapping
            .iter()
            .map(|codec| (codec.payload_type, codec.mapped_payload_type))
            .collect::<Vec<_>>();
        let supported_payload_types = sent_payload_types(&rtp_parameters)
            .map(|sent| {
                payload_types
                    .iter()
                    .find(|(_, mapped)| *mapped == sent)
                    .map_or(sent, |(payload_type, _)| *payload_type)
            })
            .collect();
        let mapping = ConsumerMapping::new(&rtp_parameters, &payload_types).map(Rc::new);
        let mut consumer = Self {
            transport,
            producer: producer_key,
            kind,
            is_scheduled: false,
            registration,
            shared: Rc::clone(shared),
            transport_stats_id,
            producer_id: data.producer_id,
            type_,
            rtp_parameters,
            consumable_encodings,
            extension_mapping,
            mapping,
            supported_payload_types,
            streams: Vec::new(),
            manager,
            paused: data.paused,
            producer_paused: producer.paused,
            transport_connected: false,
            bwe_managed: false,
            priority: 1,
            last_sent_packet_has_marker: false,
            last_rtcp_sent_at_us: 0,
            trace_events: Vec::new(),
            events: VecDeque::new(),
        };

        consumer.create_streams();

        Ok(consumer)
    }

    /// NOTE: All layers are sent in the same stream unless it is a pipe, in which each stream of the
    /// Producer has its own one.
    fn create_streams(&mut self) {
        /// It avoids some bugs of libsrtp when the first sequence numbers wrap, see mediasoup#1437.
        const MIN_INITIAL_SEQ: u16 = 1000;

        for (encoding, consumable) in self
            .rtp_parameters
            .encodings
            .iter()
            .zip(&self.consumable_encodings)
        {
            let (Some(ssrc), Some(mapped_ssrc)) = (encoding.ssrc, consumable.ssrc) else {
                continue;
            };
            let codec = self.rtp_parameters.codec_for_encoding(encoding);
            let mut params = stream_params(codec, ssrc, encoding.dtx);

            ms_debug_tag!(
                Rtp,
                "CreateRtpStreams",
                "[ssrc:{ssrc}, payloadType:{}]",
                codec.payload_type
            );

            params.encoding_idx = self.streams.len();
            params.cname.clone_from(&self.rtp_parameters.rtcp.cname);
            params.spatial_layers = encoding.scalability_mode.spatial_layers;
            params.temporal_layers = encoding.scalability_mode.temporal_layers;

            let mid = Some(self.rtp_parameters.mid.as_str()).filter(|mid| !mid.is_empty());
            let mut stream = RtpStreamSend::new(params, mid, self.mapping.clone());

            if self.paused || self.producer_paused {
                stream.pause();
            }

            if let (Some(rtx_codec), Some(rtx_ssrc)) = (
                self.rtp_parameters.rtx_codec_for_encoding(encoding),
                encoding.rtx_ssrc,
            ) {
                stream.set_rtx(rtx_codec.payload_type, rtx_ssrc);
            }

            let range = u32::from(u16::MAX / 2 - MIN_INITIAL_SEQ) + 1;

            self.streams.push(SendStream {
                stream,
                mapped_ssrc,
                seq_manager: SeqManager::new(MIN_INITIAL_SEQ + random_index(range) as u16),
                pending_packets: Vec::new(),
            });
        }
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn poll_event(&mut self) -> Option<ConsumerEvent> {
        self.events.pop_front()
    }

    fn is_pipe(&self) -> bool {
        self.type_ == RtpParametersType::Pipe
    }

    /// NOTE: It also depends on the streams of the Producer, which only its manager checks.
    pub(crate) fn is_active(&self) -> bool {
        self.transport_connected && !self.paused && !self.producer_paused
    }

    pub(crate) fn media_ssrcs(&self) -> impl Iterator<Item = u32> + '_ {
        self.streams.iter().map(|stream| stream.stream.ssrc())
    }

    pub(crate) fn rtx_ssrcs(&self) -> impl Iterator<Item = u32> + '_ {
        self.rtp_parameters
            .encodings
            .iter()
            .filter_map(|encoding| encoding.rtx_ssrc)
    }

    pub(crate) fn bwe_support(&self) -> BweSupport {
        bwe_support(&self.rtp_parameters, &self.extension_mapping)
    }

    /// Ids of the header extensions, if they are not the ones of the Router.
    pub(crate) fn replaced_extension_mapping(&self) -> Option<ExtensionMapping> {
        self.mapping.as_ref()?.extensions()
    }

    /// Calls the manager and handles what it asks for.
    fn with_manager<R>(
        &mut self,
        producer: &Producer,
        now_us: i64,
        f: impl FnOnce(&mut ProducerStreamManager, ConsumerState<'_, ProducerRef<'_>>) -> R,
    ) -> R {
        let streams = ProducerRef(producer);
        let state = ConsumerState {
            streams: &streams,
            is_active: self.is_active(),
            now_us,
        };
        let result = f(&mut self.manager, state);

        while let Some(event) = self.manager.poll_event() {
            match event {
                ProducerStreamManagerEvent::KeyFrameRequested(mapped_ssrc) => {
                    self.events
                        .push_back(ConsumerEvent::KeyFrameRequested { mapped_ssrc });
                }
                ProducerStreamManagerEvent::NeedBitrateChange => {
                    self.events.push_back(ConsumerEvent::NeedBitrateChange);
                }
                ProducerStreamManagerEvent::LayersChanged => self.notify_layers_change(),
                ProducerStreamManagerEvent::ClearRetransmissionBuffer => {
                    self.clear_pending_packets();
                }
                // The ones of other threads are told when they change, which is before their packets come.
                ProducerStreamManagerEvent::Score if producer.has_remote_scores() => {}
                ProducerStreamManagerEvent::Score => self.notify_score(producer),
            }
        }

        result
    }

    fn clear_pending_packets(&mut self) {
        for stream in &mut self.streams {
            stream.pending_packets.clear();
        }
    }

    pub(crate) fn dump(&self) -> ConsumerDump {
        let preferred = self.manager.preferred_layers();
        let target = self.manager.target_layers();
        let current = self.manager.current_layers();
        let dump_layer = |layer: Option<u8>| layer.map_or(-1, i16::from);

        ConsumerDump {
            id: self.id().to_owned(),
            r#type: self.type_,
            producer_id: self.producer_id.clone(),
            kind: self.kind,
            rtp_parameters: self.rtp_parameters.dump(),
            consumable_rtp_encodings: self
                .consumable_encodings
                .iter()
                .map(RtpEncodingParameters::dump)
                .collect(),
            supported_codec_payload_types: sent_payload_types(&self.rtp_parameters).collect(),
            trace_event_types: self.trace_events.clone(),
            paused: self.paused,
            producer_paused: self.producer_paused,
            priority: self.priority,
            rtp_streams: self
                .streams
                .iter()
                .map(|stream| stream.stream.dump())
                .collect(),
            preferred_spatial_layer: dump_layer(preferred.spatial),
            target_spatial_layer: dump_layer(target.spatial),
            current_spatial_layer: dump_layer(current.spatial),
            preferred_temporal_layer: dump_layer(preferred.temporal),
            target_temporal_layer: dump_layer(target.temporal),
            current_temporal_layer: dump_layer(current.temporal),
        }
    }

    pub(crate) fn consume_response(&self, producer: &Producer) -> TransportConsumeResponse {
        TransportConsumeResponse {
            paused: self.paused,
            producer_paused: self.producer_paused,
            score: self.score(producer),
            preferred_layers: self.manager.preferred_layers().dump(),
        }
    }

    pub(crate) fn stats(&mut self, now_us: i64) -> Vec<Stats> {
        let timestamp = self.shared.clock.epoch_ms();
        let active = self.is_active();
        let mut codec_stats_ids = HashMap::new();
        let mut stats = Vec::new();

        for (encoding, stream) in self.rtp_parameters.encodings.iter().zip(&mut self.streams) {
            let codec = self.rtp_parameters.codec_for_encoding(encoding);
            let codec_stats_id = codec_stats_ids
                .entry(codec.payload_type)
                .or_insert_with(|| {
                    let codec_stats =
                        codec.stats(timestamp, &self.transport_stats_id, self.registration.id());
                    let id = codec_stats.id.clone();

                    stats.push(Stats::Codec(codec_stats));

                    id
                });

            stats.extend(stream.stream.stats(
                now_us,
                timestamp,
                &self.transport_stats_id,
                codec_stats_id,
                active,
                encoding.scalability_mode.name(),
            ));
        }

        stats
    }

    fn score(&self, producer: &Producer) -> ConsumerScore {
        // NOTE: Hardcoded values in pipes.
        let (score, producer_score) = if self.is_pipe() {
            (10, 10)
        } else {
            (
                self.streams[0].stream.score(),
                self.manager
                    .current_mapped_ssrc()
                    .map_or(0, |ssrc| producer.score(ssrc)),
            )
        };

        ConsumerScore {
            score,
            producer_score,
            producer_scores: producer.scores().to_vec(),
        }
    }

    pub(crate) fn set_trace_events(&mut self, events: Vec<ConsumerTraceEventType>) {
        self.trace_events = events;
    }

    pub(crate) fn pause(&mut self, producer: &Producer, now_us: i64) {
        let was_active = self.is_active();

        self.paused = true;

        if was_active {
            self.handle_paused(producer, now_us);
        }
    }

    pub(crate) fn resume(&mut self, producer: &Producer, now_us: i64) {
        if mem::replace(&mut self.paused, false) && self.is_active() {
            self.with_manager(producer, now_us, |manager, state| manager.resumed(state));
        }
    }

    fn handle_paused(&mut self, producer: &Producer, now_us: i64) {
        self.pause_streams();
        self.with_manager(producer, now_us, |manager, state| manager.paused(state));
    }

    fn pause_streams(&mut self) {
        for stream in &mut self.streams {
            stream.stream.pause();
        }

        self.clear_pending_packets();
    }

    /// Returns the ones in use, which are `None` if it has no layers.
    pub(crate) fn set_preferred_layers(
        &mut self,
        producer: &Producer,
        layers: ConsumerLayers,
        now_us: i64,
    ) -> Result<Option<ConsumerLayers>> {
        if matches!(
            self.type_,
            RtpParametersType::Simple | RtpParametersType::Pipe
        ) {
            return Ok(None);
        }

        let mode = &self.rtp_parameters.encodings[0].scalability_mode;
        let layers = preferred_layers(Some(layers), mode.spatial_layers, mode.temporal_layers);
        let changed = layers != self.manager.preferred_layers();

        self.manager.set_preferred_layers(layers);

        if changed && self.is_active() {
            self.with_manager(producer, now_us, |manager, state| {
                manager.may_change_layers(state);
            });
        }

        Ok(layers.dump())
    }

    /// The highest spatial layer that it wants to get, if any.
    ///
    /// NOTE: It may not be getting it because of the available bitrate or because it is not being
    /// received. If that were taken into account, a layer that the remote side of the Producer stopped
    /// sending would never be wanted again.
    pub(crate) fn wanted_spatial_layer(&self) -> Option<u8> {
        if self.paused {
            return None;
        }

        Some(match self.type_ {
            RtpParametersType::Simple => 0,
            RtpParametersType::Simulcast | RtpParametersType::Svc => {
                self.manager.preferred_layers().spatial.unwrap_or(0)
            }
            // It sends everything, and nobody knows what is wanted at the other side.
            RtpParametersType::Pipe => u8::MAX,
        })
    }

    pub(crate) fn set_priority(&mut self, priority: u8) -> Result<()> {
        if priority < 1 {
            return Err(ms_new_type_error!(
                "HandleRequest",
                "wrong priority (must be higher than 0)"
            ));
        }

        let changed = mem::replace(&mut self.priority, priority) != priority;

        if changed && self.bwe_managed && self.is_active() {
            self.events.push_back(ConsumerEvent::NeedBitrateChange);
        }

        Ok(())
    }

    /// See [`ProducerStreamManager::ignore_key_frames()`].
    pub(crate) fn ignore_key_frames(&mut self) {
        self.manager.ignore_key_frames();
    }

    pub(crate) fn request_key_frame(&mut self, producer: &Producer, now_us: i64) {
        if self.is_active() && (!self.is_pipe() || self.kind == MediaKind::Video) {
            self.with_manager(producer, now_us, |manager, state| {
                manager.request_key_frame(state);
            });
        }
    }

    pub(crate) fn set_transport_connected(
        &mut self,
        producer: &Producer,
        connected: bool,
        now_us: i64,
    ) {
        if mem::replace(&mut self.transport_connected, connected) == connected {
            return;
        }

        if connected {
            self.with_manager(producer, now_us, |manager, state| {
                manager.transport_connected(state);
            });
        } else {
            self.pause_streams();
            self.with_manager(producer, now_us, |manager, state| {
                manager.transport_disconnected(state);
            });
        }
    }

    pub(crate) fn set_producer_paused(&mut self, producer: &Producer, paused: bool, now_us: i64) {
        if self.producer_paused == paused {
            return;
        }

        let was_active = self.is_active();

        self.producer_paused = paused;

        if paused {
            if was_active {
                self.handle_paused(producer, now_us);
            }

            self.notify(WorkerNotification::ConsumerProducerPause);
        } else {
            if self.is_active() {
                self.with_manager(producer, now_us, |manager, state| manager.resumed(state));
            }

            self.notify(WorkerNotification::ConsumerProducerResume);
        }
    }

    pub(crate) fn producer_new_rtp_stream(
        &mut self,
        producer: &Producer,
        mapped_ssrc: u32,
        now_us: i64,
    ) {
        self.with_manager(producer, now_us, |manager, state| {
            manager.producer_new_rtp_stream(state, mapped_ssrc);
        });
    }

    pub(crate) fn producer_rtp_stream_score(
        &mut self,
        producer: &Producer,
        mapped_ssrc: u32,
        score: u8,
        previous_score: u8,
        now_us: i64,
    ) {
        self.notify_score(producer);
        self.with_manager(producer, now_us, |manager, state| {
            manager.producer_rtp_stream_score(state, mapped_ssrc, score, previous_score);
        });
    }

    pub(crate) fn producer_sender_report(&mut self, producer: &Producer, first: bool, now_us: i64) {
        self.with_manager(producer, now_us, |manager, state| {
            manager.producer_rtcp_sender_report(state, first);
        });
    }

    pub(crate) fn producer_layer_bitrates_changed(&mut self, producer: &Producer, now_us: i64) {
        self.with_manager(producer, now_us, |manager, state| {
            manager.producer_layer_bitrates_changed(state);
        });
    }

    /// It must be closed after calling this.
    pub(crate) fn producer_closed(&self) {
        self.notify(WorkerNotification::ConsumerProducerClose);
    }

    pub(crate) fn set_bwe_managed(&mut self) {
        self.bwe_managed = true;
        self.manager.set_bwe_managed(true);
    }

    pub(crate) fn is_bitrate_measured(&self) -> bool {
        self.manager.is_bitrate_measured()
    }

    /// See [`ProducerStreamManager::set_bitrate_measured()`].
    pub(crate) fn set_bitrate_measured(
        &mut self,
        producer: &Producer,
        measured: bool,
        now_us: i64,
    ) {
        self.with_manager(producer, now_us, |manager, _| {
            manager.set_bitrate_measured(measured);
        });
    }

    /// Weight in the distribution of the bitrate, being 0 if it needs none.
    pub(crate) fn bitrate_weight(&self) -> u8 {
        if self.is_active() {
            self.priority
        } else {
            0
        }
    }

    /// `packet_overhead` are the bytes that the Transport adds to every packet.
    pub(crate) fn bitrate_options(
        &self,
        producer: &Producer,
        packet_overhead: usize,
        now_us: i64,
    ) -> BitrateOptions {
        if !self.is_active() {
            return BitrateOptions {
                options: vec![BitrateOption::default()],
                current_option: Some(0),
                is_sending: false,
                can_keep_sending: false,
                is_all_or_nothing: false,
                is_stopped: false,
            };
        }

        let state = ConsumerState {
            streams: &ProducerRef(producer),
            is_active: true,
            now_us,
        };

        self.manager.bitrate_options(state, packet_overhead)
    }

    pub(crate) fn set_bitrate_option(
        &mut self,
        producer: &Producer,
        option: BitrateOption,
        now_us: i64,
    ) {
        self.with_manager(producer, now_us, |manager, state| {
            manager.set_bitrate_option(state, option);
        });
    }

    /// See [`ProducerStreamManager::bitrate_until_switch()`], and [`Self::bitrate_options()`] about
    /// `packet_overhead`.
    pub(crate) fn bitrate_until_switch(
        &self,
        producer: &Producer,
        packet_overhead: usize,
        now_us: i64,
    ) -> Option<i64> {
        let state = ConsumerState {
            streams: &ProducerRef(producer),
            is_active: self.is_active(),
            now_us,
        };

        self.manager
            .bitrate_until_switch(state, packet_overhead)
            .filter(|_| self.is_active())
    }

    pub(crate) fn stop_until_switch(&mut self) {
        self.manager.stop_until_switch();
    }

    /// See [`Self::bitrate_options()`] about `packet_overhead`.
    pub(crate) fn desired_bitrate(
        &self,
        producer: &Producer,
        packet_overhead: usize,
        now_us: i64,
    ) -> i64 {
        if !self.is_active() {
            return 0;
        }

        let state = ConsumerState {
            streams: &ProducerRef(producer),
            is_active: true,
            now_us,
        };
        let desired_bitrate = self.manager.desired_bitrate(state, packet_overhead);

        desired_bitrate.max(self.rtp_parameters.encodings[0].max_bitrate.unwrap_or(0))
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.streams
            .iter()
            .filter_map(|stream| stream.stream.next_timeout())
            .min()
    }

    /// `limiter` is the one of the Transport, if any.
    pub(crate) fn handle_timeout(
        &mut self,
        mut limiter: Option<&mut RetransmissionLimiter>,
        now_us: i64,
    ) {
        for index in 0..self.streams.len() {
            let packets = self.streams[index]
                .stream
                .handle_timeout(limiter.as_deref_mut(), now_us);

            self.retransmit_packets(index, packets);
        }
    }

    /// Packet with just the primary block of the given RED one, if this Consumer supports the former but
    /// not the latter.
    fn without_red(&self, producer: &Producer, packet: &Packet) -> Option<Rc<Packet>> {
        if self
            .supported_payload_types
            .contains(&packet.payload_type())
            || !producer.is_mapped_red(packet.payload_type())
        {
            return None;
        }

        let (payload_type, primary) = red::primary_block(packet.payload())?;

        if !self.supported_payload_types.contains(&payload_type) {
            return None;
        }

        let mut stripped = packet.clone();

        stripped.set_payload_type(payload_type);

        stripped.set_payload(primary).then(|| Rc::new(stripped))
    }

    /// Takes a packet of the Producer.
    pub(crate) fn send_rtp_packet(
        &mut self,
        producer: &Producer,
        original: &Rc<Packet>,
        pool: &mut PacketPool,
        now_us: i64,
    ) {
        const FUNC: &str = "SendRtpPacket";

        // NOTE: It is also the one to be retransmitted.
        let stripped = self
            .is_active()
            .then(|| self.without_red(producer, original))
            .flatten();
        let original = stripped.as_ref().unwrap_or(original);
        let index = if self.is_pipe() {
            match self
                .streams
                .iter()
                .position(|stream| stream.mapped_ssrc == original.ssrc())
            {
                Some(index) => index,
                None => return,
            }
        } else {
            0
        };
        let original_seq = original.sequence_number();

        // NOTE: The payload type may belong to a codec of the Producer that this Consumer does not
        // support.
        if !self.is_active()
            || !self
                .supported_payload_types
                .contains(&original.payload_type())
        {
            if self.manager.is_packet_for_current_stream(original.ssrc()) {
                self.streams[index].seq_manager.drop(original_seq);
            }

            return;
        }

        // Do not copy it in vain, which happens to most of the packets of simulcast.
        if self.manager.ignores_stream(original.ssrc()) {
            return;
        }

        let sent = SentState {
            last_packet_has_marker: self.last_sent_packet_has_marker,
            clock_rate: self.streams[index].stream.clock_rate(),
            max_packet_ts: self.streams[index].stream.max_packet_ts(),
        };
        let mut packet = pool.copy(original);
        let result = self.with_manager(producer, now_us, |manager, state| {
            manager.process_rtp_packet(state, &mut packet, original.payload_descriptors(), sent)
        });
        let send_stream = &mut self.streams[index];
        let forward = match result {
            ProcessResult::Forward(forward) => forward,
            ProcessResult::Drop {
                sync_seq,
                temporal_layer_changed,
            } => {
                if let Some(seq) = sync_seq {
                    send_stream.seq_manager.sync(seq);
                }

                send_stream.seq_manager.drop(original_seq);

                if temporal_layer_changed {
                    self.notify_layers_change();
                }

                pool.recycle(packet);

                return;
            }
            ProcessResult::SilentDrop => {
                pool.recycle(packet);

                return;
            }
            ProcessResult::Buffer => {
                send_stream.store_pending_packet(original);
                pool.recycle(packet);

                return;
            }
        };

        if let Some(seq) = forward.sync_seq {
            send_stream.seq_manager.sync(seq);
        }

        if forward.spatial_layer_switched {
            send_stream.stream.reset_score(10);
            self.notify_layers_change();
            self.notify_score(producer);
        }

        if forward.temporal_layer_changed {
            self.notify_layers_change();
        }

        let send_stream = &mut self.streams[index];

        // It was already dropped, so it is a duplicate or a retransmission of a dropped one.
        let Some(seq) = send_stream.seq_manager.input(original_seq) else {
            pool.recycle(packet);

            return;
        };

        packet.set_ssrc(send_stream.stream.ssrc());
        packet.set_sequence_number(seq);
        packet.set_timestamp(original.timestamp().wrapping_sub(forward.ts_offset));
        packet.set_marker(forward.marker);

        if let Some(mapping) = &self.mapping {
            mapping.apply(&mut packet);
        }

        if !self.rtp_parameters.mid.is_empty() {
            packet.update_mid(&self.rtp_parameters.mid);
        }

        if forward.sync_seq.is_some() {
            ms_debug_tag!(
                Rtp,
                FUNC,
                "sending sync packet [ssrc:{}, seq:{}, ts:{}] from original [ssrc:{}, \
                 seq:{original_seq}, ts:{}]",
                packet.ssrc(),
                packet.sequence_number(),
                packet.timestamp(),
                original.ssrc(),
                original.timestamp()
            );
        }

        if !send_stream
            .stream
            .receive_packet(&packet, original, forward.encoder, now_us)
        {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "failed to send packet [ssrc:{}, seq:{}, ts:{}] from original [ssrc:{}, \
                 seq:{original_seq}, ts:{}]",
                packet.ssrc(),
                packet.sequence_number(),
                packet.timestamp(),
                original.ssrc(),
                original.timestamp()
            );
            pool.recycle(packet);

            // They cannot be sent without the first one.
            if forward.send_buffered_packets {
                send_stream.pending_packets.clear();
            }

            return;
        }

        if send_stream.seq_manager.max_output() == seq {
            self.last_sent_packet_has_marker = packet.has_marker();
        }

        self.events.push_back(ConsumerEvent::SendRtpPacket {
            packet,
            stream_index: index,
            is_retransmission: false,
        });

        // It was the first packet of a key frame, and others of it arrived earlier.
        if forward.send_buffered_packets {
            for pending in self.streams[index].pending_packets.clone() {
                if SeqManager::<16>::is_higher(pending.sequence_number(), original_seq) {
                    self.send_rtp_packet(producer, &pending, pool, now_us);
                }

                // Sending it made the others useless.
                if self.streams[index].pending_packets.is_empty() {
                    break;
                }
            }

            self.streams[index].pending_packets.clear();
        }
    }

    fn retransmit_packets(&mut self, stream_index: usize, packets: Vec<Packet>) {
        for packet in packets {
            self.events.push_back(ConsumerEvent::SendRtpPacket {
                packet: Box::new(packet),
                stream_index,
                is_retransmission: true,
            });
        }
    }

    pub(crate) fn packet_discarded_on_send(&mut self, stream_index: usize, payload_len: usize) {
        self.streams[stream_index]
            .stream
            .packet_discarded_on_send(payload_len);
    }

    /// Fraction lost reported by the remote side about the given stream of the Producer. 0 if it is
    /// not being sent.
    pub(crate) fn remote_fraction_lost(&self, mapped_ssrc: u32) -> u8 {
        if !self.is_active() {
            return 0;
        }

        let stream = if self.type_ == RtpParametersType::Simulcast {
            // The only stream carries the current one of the Producer.
            self.streams
                .first()
                .filter(|_| self.manager.current_mapped_ssrc() == Some(mapped_ssrc))
        } else {
            self.streams
                .iter()
                .find(|stream| stream.mapped_ssrc == mapped_ssrc)
        };

        stream.map_or(0, |stream| stream.stream.fraction_lost())
    }

    fn stream_index(&self, ssrc: u32) -> Option<usize> {
        self.streams
            .iter()
            .position(|stream| stream.stream.ssrc() == ssrc)
    }

    /// See [`Self::handle_timeout()`] about `limiter`.
    pub(crate) fn receive_nack(
        &mut self,
        nack: &rtcp::Nack,
        limiter: Option<&mut RetransmissionLimiter>,
        now_us: i64,
    ) {
        if !self.is_active() {
            return;
        }

        self.trace(ConsumerTraceEventType::Nack, |timestamp| {
            ConsumerTraceEventData::Nack {
                timestamp,
                direction: ConsumerTraceEventDirection::In,
            }
        });

        if let Some(index) = self.stream_index(nack.media_ssrc) {
            let packets = self.streams[index]
                .stream
                .receive_nack(nack, limiter, now_us);

            self.retransmit_packets(index, packets);
        }
    }

    /// `is_pli` is `false` if it is a FIR. `is_link` tells whether it comes from other thread.
    pub(crate) fn receive_key_frame_request(
        &mut self,
        producer: &Producer,
        ssrc: u32,
        is_pli: bool,
        is_link: bool,
        now_us: i64,
    ) {
        if self.kind != MediaKind::Video {
            return;
        }

        if is_pli {
            self.trace(ConsumerTraceEventType::Pli, |timestamp| {
                ConsumerTraceEventData::Pli {
                    timestamp,
                    direction: ConsumerTraceEventDirection::In,
                    info: ConsumerPliTraceInfo { ssrc },
                }
            });
        } else {
            self.trace(ConsumerTraceEventType::Fir, |timestamp| {
                ConsumerTraceEventData::Fir {
                    timestamp,
                    direction: ConsumerTraceEventDirection::In,
                    info: ConsumerFirTraceInfo { ssrc },
                }
            });
        }

        if let Some(index) = self.stream_index(ssrc) {
            let stream = &mut self.streams[index].stream;

            if is_pli {
                stream.receive_pli();
            } else {
                stream.receive_fir();
            }
        }

        if !self.is_active() {
            return;
        }

        if is_link {
            // The Consumers of that thread have already chosen the layer. Its SSRC is the mapped one.
            self.events
                .push_back(ConsumerEvent::KeyFrameRequested { mapped_ssrc: ssrc });
        } else {
            self.with_manager(producer, now_us, |manager, state| {
                manager.request_key_frame_for_current_spatial_layer(state);
            });
        }
    }

    pub(crate) fn receive_report_block(
        &mut self,
        producer: &Producer,
        block: &rtcp::ReportBlock,
        now_us: i64,
    ) -> ReceiverReportResult {
        let ntp_offset_us = self.shared.clock.ntp_offset_us();
        let Some(index) = self.stream_index(block.ssrc) else {
            return ReceiverReportResult::default();
        };
        let result = self.streams[index]
            .stream
            .receive_report_block(block, now_us, ntp_offset_us);

        if result.score_change.is_some() {
            self.notify_score(producer);
        }

        result
    }

    pub(crate) fn receive_rtx_report_block(&mut self, block: &rtcp::ReportBlock) -> Option<Loss> {
        self.streams
            .iter_mut()
            .find(|stream| stream.stream.rtx_ssrc() == Some(block.ssrc))?
            .stream
            .receive_rtx_report_block(block)
    }

    pub(crate) fn is_rtcp_due(&self, now_us: i64) -> bool {
        is_rtcp_due(self.kind, self.last_rtcp_sent_at_us, now_us)
    }

    /// Adds the Sender Reports about its streams. Returns whether there was any.
    pub(crate) fn add_sender_reports(
        &mut self,
        builder: &mut rtcp::CompoundReportBuilder,
        now_us: i64,
    ) -> bool {
        let mut added = false;
        let ntp_offset_us = self.shared.clock.ntp_offset_us();

        self.last_rtcp_sent_at_us = now_us;

        for stream in &mut self.streams {
            if stream.stream.has_sender_report(now_us) {
                if let Some(report) = stream.stream.sender_report(now_us, ntp_offset_us) {
                    builder.add_sender_report(report, stream.stream.cname());
                    added = true;
                }
            }
        }

        added
    }

    fn notify_score(&self, producer: &Producer) {
        // NOTE: It never changes in pipes.
        if !self.is_pipe() {
            self.notify(WorkerNotification::ConsumerScore(self.score(producer)));
        }
    }

    fn notify_layers_change(&self) {
        self.notify(WorkerNotification::ConsumerLayersChange {
            layers: self.manager.current_layers().dump(),
        });
    }

    /// It must be called with the packet as it is sent, once its Transport has written its own header
    /// extensions.
    pub(crate) fn trace_packet(&self, packet: &Packet) {
        let is_rtx = self
            .streams
            .iter()
            .any(|stream| stream.stream.rtx_ssrc() == Some(packet.ssrc()));

        if self
            .trace_events
            .contains(&ConsumerTraceEventType::KeyFrame)
            && packet.is_key_frame()
        {
            self.trace(ConsumerTraceEventType::KeyFrame, |timestamp| {
                ConsumerTraceEventData::KeyFrame {
                    timestamp,
                    direction: ConsumerTraceEventDirection::Out,
                    info: ConsumerKeyFrameTraceInfo {
                        rtp_packet: packet.dump(),
                        is_rtx,
                    },
                }
            });
        } else if self.trace_events.contains(&ConsumerTraceEventType::Rtp) {
            self.trace(ConsumerTraceEventType::Rtp, |timestamp| {
                ConsumerTraceEventData::Rtp {
                    timestamp,
                    direction: ConsumerTraceEventDirection::Out,
                    info: ConsumerRtpTraceInfo {
                        rtp_packet: packet.dump(),
                        is_rtx,
                    },
                }
            });
        }
    }

    /// It does nothing if that type is not enabled. `data` receives the timestamp.
    fn trace(
        &self,
        r#type: ConsumerTraceEventType,
        data: impl FnOnce(u64) -> ConsumerTraceEventData,
    ) {
        if self.trace_events.contains(&r#type) {
            let timestamp = self.shared.clock.epoch_ms().unsigned_abs();

            self.notify(WorkerNotification::ConsumerTrace(Box::new(data(timestamp))));
        }
    }

    fn notify(&self, body: WorkerNotification) {
        self.registration.notify(body);
    }
}

/// Streams of a Producer.
#[derive(Clone, Copy)]
struct ProducerRef<'a>(&'a Producer);

impl ProducerStreams for ProducerRef<'_> {
    type Stream = crate::rtc::rtp::rtp_stream_recv::RtpStreamRecv;

    fn stream(&self, mapped_ssrc: u32) -> Option<&Self::Stream> {
        self.0.streams().stream(mapped_ssrc)
    }
}

/// The Consumer must consume exactly the encodings of the Producer.
fn validate_consumable_encodings(mapped_ssrcs: &[u32], producer: &Producer) -> Result<()> {
    const FUNC: &str = "OnTransportNewConsumer";

    if mapped_ssrcs.is_empty() {
        return Err(ms_new_type_error!(FUNC, "empty consumableRtpEncodings"));
    }

    if mapped_ssrcs.len() != producer.mapped_ssrcs().count() {
        return Err(ms_new_type_error!(
            FUNC,
            "number of consumableRtpEncodings and Producer encodings do not match"
        ));
    }

    for ssrc in mapped_ssrcs {
        if !producer.mapped_ssrcs().any(|mapped| mapped == *ssrc) {
            return Err(ms_new_type_error!(
                FUNC,
                "SSRC in consumableRtpEncodings is not a mapped SSRC of the Producer [ssrc:{ssrc}]"
            ));
        }
    }

    Ok(())
}

fn create_manager(
    type_: RtpParametersType,
    kind: MediaKind,
    rtp_parameters: &RtpParameters,
    mapped_ssrcs: Vec<u32>,
    extension_mapping: &ExtensionMapping,
    layers: Option<ConsumerLayers>,
    ignore_dtx: bool,
) -> Result<ProducerStreamManager> {
    const FUNC: &str = "Consumer";

    let encoding = &rtp_parameters.encodings[0];
    let mode = &encoding.scalability_mode;
    let mime_type = rtp_parameters.codec_for_encoding(encoding).mime_type;
    let codec = CodecKind::new(mime_type);
    let has_layers = matches!(type_, RtpParametersType::Simulcast | RtpParametersType::Svc);

    if type_ == RtpParametersType::Simulcast
        && usize::from(mode.spatial_layers) != mapped_ssrcs.len()
    {
        return Err(ms_new_type_error!(
            FUNC,
            "encoding.spatialLayers does not match number of consumableRtpEncodings"
        ));
    }

    if type_ == RtpParametersType::Svc && mode.spatial_layers < 2 && mode.temporal_layers < 2 {
        return Err(ms_new_type_error!(FUNC, "invalid number of layers"));
    }

    let params = ProducerStreamManagerParams {
        mapped_ssrcs,
        kind,
        key_frame_supported: mime_type.can_be_key_frame(),
        preferred_layers: if has_layers {
            preferred_layers(layers, mode.spatial_layers, mode.temporal_layers)
        } else {
            VideoLayers::NONE
        },
    };
    let prefer_dependency_descriptor =
        extension_mapping.id(RtpHeaderExtensionUri::DependencyDescriptor) != 0;
    let layers_context = || {
        codec
            .filter(|_| mime_type.is_valid_type(type_))
            .map(|codec| {
                EncodingContext::new(
                    codec,
                    EncodingContextParams {
                        spatial_layers: mode.spatial_layers,
                        temporal_layers: mode.temporal_layers,
                        ksvc: type_ == RtpParametersType::Svc && mode.ksvc,
                        simulcast: type_ == RtpParametersType::Simulcast,
                        prefer_dependency_descriptor,
                    },
                )
            })
            .ok_or_else(|| {
                ms_new_type_error!(
                    FUNC,
                    "{mime_type} codec not supported for {}",
                    type_name(type_)
                )
            })
    };

    Ok(match type_ {
        RtpParametersType::Simple => {
            // It is only needed to ignore DTX packets.
            let context = codec
                .filter(|codec| *codec == CodecKind::Opus)
                .map(|codec| {
                    let mut context = EncodingContext::new(
                        codec,
                        EncodingContextParams {
                            prefer_dependency_descriptor,
                            ..Default::default()
                        },
                    );

                    context.set_ignore_dtx(ignore_dtx);
                    context
                });

            ProducerStreamManager::new_simple(params, context)
        }
        RtpParametersType::Simulcast => {
            ProducerStreamManager::new_simulcast(params, layers_context()?)
        }
        RtpParametersType::Svc => ProducerStreamManager::new_svc(params, layers_context()?),
        RtpParametersType::Pipe => ProducerStreamManager::new_pipe(params),
    })
}

/// Given layers limited to the existing ones, being the highest ones the default.
fn preferred_layers(
    layers: Option<ConsumerLayers>,
    spatial_layers: u8,
    temporal_layers: u8,
) -> VideoLayers {
    let (max_spatial, max_temporal) = (
        spatial_layers.saturating_sub(1),
        temporal_layers.saturating_sub(1),
    );

    match layers {
        Some(layers) => VideoLayers::new(
            layers.spatial_layer.min(max_spatial),
            layers
                .temporal_layer
                .unwrap_or(max_temporal)
                .min(max_temporal),
        ),
        None => VideoLayers::new(max_spatial, max_temporal),
    }
}
