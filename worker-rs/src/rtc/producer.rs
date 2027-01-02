use crate::channel::Registration;
use crate::error::{ms_new_type_error, Result};
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::protocol::{self, TransportConsumeRequest, TransportProduceRequest, WorkerNotification};
use crate::rtc::consts::{
    MAX_AUDIO_RTCP_INTERVAL_US, MAX_VIDEO_RTCP_INTERVAL_US, MID_RTP_EXTENSION_MAX_LENGTH,
    OUTGOING_RTP_PACKET_MAX_SIZE, RTX_OVERHEAD, SRTP_MAX_OVERHEAD,
};
use crate::rtc::key_frame_request_manager::KeyFrameRequestManager;
use crate::rtc::keys::{ConsumerKey, RtpObserverKey, TransportKey};
use crate::rtc::producer_stream_manager::{ProducerStream, ProducerStreams};
use crate::rtc::remote_capture_time_estimator::{CaptureTimeSource, RemoteCaptureTimeEstimator};
use crate::rtc::rtcp;
use crate::rtc::rtp::codecs::{CodecKind, PayloadDescriptorHandlers};
use crate::rtc::rtp::packet::{Extension, Packet};
use crate::rtc::rtp::parameters::{
    ExtensionMapping, MediaKind, RtpCodecParameters, RtpHeaderExtensionUri, RtpParameters,
    RtpParametersType,
};
use crate::rtc::rtp::red;
use crate::rtc::rtp::rtp_stream::RtpStreamParams;
use crate::rtc::rtp::rtp_stream_recv::{RtpStreamRecv, RtpStreamRecvEvent};
use crate::rtc::stats::Stats;
use crate::rtc::transport::BweSupport;
use crate::rtc::wanted_layers::WantedLayers;
use crate::shared::Shared;
use crate::types::{
    ProducerDump, ProducerFirTraceInfo, ProducerKeyFrameTraceInfo, ProducerLayers,
    ProducerPliTraceInfo, ProducerRtpTraceInfo, ProducerScore, ProducerSrTraceInfo,
    ProducerTraceEventData, ProducerTraceEventDirection, ProducerTraceEventType, ProducerType,
    ProducerVideoOrientation, RtcpParameters, RtpCodecsEncodingsMapping,
    RtpCodecsEncodingsMappingCodec, RtpCodecsEncodingsMappingEncoding, RtpEncodingParameters,
    RtpHeaderExtensionParameters,
};
use crate::utils::bytes::get_u64;
use crate::utils::time::us_to_q32x32;
use std::collections::{HashMap, HashSet, VecDeque};
use std::mem;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Producer";

const SEND_NACK_DELAY_US: i64 = 10_000;
/// The Consumers of a congested link switch layers often, and each time they need a key frame. If Chromium
/// has to send them more often than about once per second, its rate control drops most of the frames of
/// some streams, which every Consumer suffers and lasts for about 10 seconds more.
const DEFAULT_SIMULCAST_KEY_FRAME_REQUEST_DELAY_MS: u32 = 1000;

/// What the Router must do on behalf of a Producer.
#[derive(Debug)]
pub(crate) enum ProducerEvent {
    NewRtpStream {
        mapped_ssrc: u32,
    },
    RtpStreamScore {
        mapped_ssrc: u32,
        score: u8,
        previous_score: u8,
    },
    /// The Consumers may have to choose their layers again.
    LayerBitratesChanged,
    SendRtcpPacket(rtcp::Packet),
}

/// Kind of a received packet, or whether it belongs to no stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiveResult {
    Media,
    Retransmission,
    StreamNotFound,
}

#[derive(Debug)]
struct EncodingMapping {
    rid: String,
    ssrc: Option<u32>,
    mapped_ssrc: u32,
}

/// Streams by the index of their encodings.
struct Streams {
    encodings: Vec<EncodingMapping>,
    streams: Vec<Option<RtpStreamRecv>>,
}

impl ProducerStreams for Streams {
    type Stream = RtpStreamRecv;

    fn stream(&self, mapped_ssrc: u32) -> Option<&RtpStreamRecv> {
        self.encodings
            .iter()
            .position(|encoding| encoding.mapped_ssrc == mapped_ssrc)
            .and_then(|index| self.streams[index].as_ref())
    }
}

/// Header extensions that the packets given to the Consumers may have, which are all those of video.
const MAX_MAPPED_EXTENSIONS: usize = 8;

/// It must be polled after calling any method that takes the current time.
pub(crate) struct Producer {
    pub(crate) transport: TransportKey,
    pub(crate) consumers: Vec<ConsumerKey>,
    pub(crate) observers: Vec<RtpObserverKey>,
    pub(crate) kind: MediaKind,
    type_: RtpParametersType,
    pub(crate) rtp_parameters: RtpParameters,
    /// Ids given by the remote side, not the mapped ones.
    pub(crate) extension_mapping: ExtensionMapping,
    pub(crate) paused: bool,
    registration: Registration,
    shared: Rc<Shared>,
    transport_stats_id: String,
    /// Mapped payload types.
    codecs_mapping: HashMap<u8, u8>,
    /// Those of audio RED, as received.
    red_payload_types: Vec<u8>,
    streams: Streams,
    /// Index of the stream of each media SSRC.
    ssrcs: HashMap<u32, usize>,
    rtx_ssrcs: HashMap<u32, usize>,
    /// By encoding, being 0 for those without stream.
    scores: Vec<u8>,
    /// Whether it is a copy of one in other thread, which tells the scores.
    has_remote_scores: bool,
    key_frame_request_manager: Option<KeyFrameRequestManager>,
    enable_mediasoup_packet_id: bool,
    /// Sender SSRC of the RTCP packets of its Transport.
    rtcp_ssrc: u32,
    last_rtcp_sent_at_us: i64,
    trace_events: Vec<ProducerTraceEventType>,
    video_orientation: Option<ProducerVideoOrientation>,
    /// `None` if it is audio.
    wanted_layers: Option<WantedLayers>,
    /// SSRC of the key frame that is about to be delivered to the Consumers, if any.
    current_key_frame_ssrc: Option<u32>,
    /// See [`Self::mangle_packet()`]. It is kept to not allocate memory for each packet.
    extension_values: Vec<u8>,
    events: VecDeque<ProducerEvent>,
}

impl Producer {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        registration: Registration,
        transport: TransportKey,
        transport_stats_id: String,
        rtcp_ssrc: u32,
        data: TransportProduceRequest,
        now_us: i64,
    ) -> Result<Self> {
        const FUNC: &str = "Producer";

        let kind = data.kind;
        let rtp_parameters = RtpParameters::new(data.rtp_parameters)?;
        let type_ = rtp_parameters
            .type_()
            .ok_or_else(|| ms_new_type_error!(FUNC, "invalid RTP parameters"))?;
        let mime_type = rtp_parameters
            .codec_for_encoding(&rtp_parameters.encodings[0])
            .mime_type;

        if !mime_type.is_valid_type(type_) {
            return Err(ms_new_type_error!(
                FUNC,
                "{mime_type} codec not supported for {}",
                type_name(type_)
            ));
        }

        let encodings = data.rtp_mapping.encodings;
        let num_encodings = encodings.len();
        let encodings = encodings
            .into_iter()
            .map(|encoding| {
                if encoding.ssrc.is_none() && encoding.rid.is_none() {
                    if num_encodings > 1 {
                        return Err(ms_new_type_error!(
                            FUNC,
                            "wrong entry in rtpMapping.encodings (missing ssrc or rid)"
                        ));
                    }

                    if rtp_parameters.mid.is_empty() {
                        return Err(ms_new_type_error!(
                            FUNC,
                            "wrong entry in rtpMapping.encodings (missing ssrc or rid, or \
                             rtpParameters.mid)"
                        ));
                    }
                }

                if encoding.mapped_ssrc == 0 {
                    return Err(ms_new_type_error!(
                        FUNC,
                        "wrong entry in rtpMapping.encodings (missing mappedSsrc)"
                    ));
                }

                Ok(EncodingMapping {
                    rid: encoding.rid.unwrap_or_default(),
                    ssrc: encoding.ssrc,
                    mapped_ssrc: encoding.mapped_ssrc,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        if rtp_parameters.encodings.len() != num_encodings {
            return Err(ms_new_type_error!(
                FUNC,
                "rtpParameters.encodings size does not match rtpMapping.encodings size"
            ));
        }

        let codecs_mapping = data
            .rtp_mapping
            .codecs
            .iter()
            .map(|codec| (codec.payload_type, codec.mapped_payload_type))
            .collect();
        let red_payload_types = rtp_parameters
            .codecs
            .iter()
            .filter(|codec| codec.mime_type.is_audio_red())
            .map(|codec| codec.payload_type)
            .collect();
        let key_frame_request_manager = if kind == MediaKind::Video {
            let delay_ms = data.key_frame_request_delay.unwrap_or({
                if type_ == RtpParametersType::Simulcast {
                    DEFAULT_SIMULCAST_KEY_FRAME_REQUEST_DELAY_MS
                } else {
                    0
                }
            });

            Some(KeyFrameRequestManager::new(i64::from(delay_ms) * 1000))
        } else {
            None
        };

        let wanted_layers = (kind == MediaKind::Video).then(|| {
            let spatial_layers = if type_ == RtpParametersType::Simulcast {
                num_encodings
            } else {
                rtp_parameters.encodings[0]
                    .scalability_mode
                    .spatial_layers
                    .into()
            };
            let max_spatial_layer = spatial_layers.saturating_sub(1);

            WantedLayers::new(u8::try_from(max_spatial_layer).unwrap_or(u8::MAX), now_us)
        });

        Ok(Self {
            transport,
            consumers: Vec::new(),
            observers: Vec::new(),
            kind,
            type_,
            extension_mapping: ExtensionMapping::new(&rtp_parameters.header_extensions),
            rtp_parameters,
            paused: data.paused,
            registration,
            shared: Rc::clone(shared),
            transport_stats_id,
            codecs_mapping,
            red_payload_types,
            streams: Streams {
                encodings,
                streams: (0..num_encodings).map(|_| None).collect(),
            },
            ssrcs: HashMap::new(),
            rtx_ssrcs: HashMap::new(),
            scores: vec![0; num_encodings],
            has_remote_scores: false,
            key_frame_request_manager,
            enable_mediasoup_packet_id: data.enable_mediasoup_packet_id_header_extension,
            rtcp_ssrc,
            last_rtcp_sent_at_us: 0,
            trace_events: Vec::new(),
            video_orientation: None,
            wanted_layers,
            current_key_frame_ssrc: None,
            extension_values: Vec::new(),
            events: VecDeque::new(),
        })
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn poll_event(&mut self) -> Option<ProducerEvent> {
        self.events.pop_front()
    }

    /// Clock rate of the stream with the given mapped SSRC.
    pub(crate) fn clock_rate(&self, mapped_ssrc: u32) -> Option<u32> {
        self.streams
            .stream(mapped_ssrc)
            .map(ProducerStream::clock_rate)
    }

    pub(crate) fn streams(&self) -> &impl ProducerStreams<Stream = RtpStreamRecv> {
        &self.streams
    }

    /// Whether packets with the given mapped payload type carry audio RED.
    pub(crate) fn is_mapped_red(&self, mapped_payload_type: u8) -> bool {
        self.red_payload_types
            .iter()
            .any(|payload_type| self.codecs_mapping.get(payload_type) == Some(&mapped_payload_type))
    }

    pub(crate) fn mapped_ssrcs(&self) -> impl Iterator<Item = u32> + '_ {
        self.streams
            .encodings
            .iter()
            .map(|encoding| encoding.mapped_ssrc)
    }

    /// By encoding.
    pub(crate) fn scores(&self) -> &[u8] {
        &self.scores
    }

    /// Same but of a single encoding, or 0 if there is no such.
    pub(crate) fn score(&self, mapped_ssrc: u32) -> u8 {
        self.mapped_ssrcs()
            .position(|other| other == mapped_ssrc)
            .map_or(0, |index| self.scores[index])
    }

    /// Whether it is a copy of a Producer of other thread.
    pub(crate) fn has_remote_scores(&self) -> bool {
        self.has_remote_scores
    }

    /// From now on the scores are just the given ones, by encoding.
    pub(crate) fn set_remote_scores(&mut self, scores: Vec<u8>, now_us: i64) {
        self.has_remote_scores = true;

        let previous_scores = mem::replace(&mut self.scores, scores);

        self.scores.resize(self.streams.streams.len(), 0);

        for (index, previous_score) in previous_scores.into_iter().enumerate() {
            let score = self.scores[index];

            if let Some(stream) = &mut self.streams.streams[index] {
                stream.set_remote_score(score);
            } else if score != previous_score {
                // Nothing has come through the link yet, so there is no stream that tells it.
                self.events.push_back(ProducerEvent::RtpStreamScore {
                    mapped_ssrc: self.streams.encodings[index].mapped_ssrc,
                    score,
                    previous_score,
                });
            }
        }

        self.process_events(now_us);
    }

    /// Whether each encoding has a stream.
    pub(crate) fn active_encodings(&self) -> Vec<bool> {
        self.streams.streams.iter().map(Option::is_some).collect()
    }

    /// Turns it into the copy of a Producer of other thread, which has the given scores and streams. Until
    /// there is a stream the Consumers cannot request its key frame, and if it is silent nothing would
    /// create it here.
    pub(crate) fn become_copy(&mut self, scores: Vec<u8>, active_encodings: &[bool], now_us: i64) {
        self.set_remote_scores(scores, now_us);

        let mapped_ssrcs: Vec<_> = self.mapped_ssrcs().collect();

        for (index, mapped_ssrc) in mapped_ssrcs.into_iter().enumerate() {
            if active_encodings.get(index) == Some(&true) && self.streams.streams[index].is_none() {
                // NOTE: In a copy they are also the ones of the packets.
                self.create_stream(index, mapped_ssrc, now_us);
            }
        }
    }

    /// Codecs of the packets given to Consumers. There is no RTX nor NACK since nothing is lost between
    /// threads.
    fn mapped_rtp_parameters(&self) -> protocol::RtpParameters {
        use mapped_extension_id::*;
        use RtpHeaderExtensionUri as Uri;

        /// The rest are written by Transports.
        const EXTENSIONS: [(Uri, u8); 6] = [
            (Uri::SsrcAudioLevel, SSRC_AUDIO_LEVEL),
            (Uri::DependencyDescriptor, DEPENDENCY_DESCRIPTOR),
            (Uri::VideoOrientation, VIDEO_ORIENTATION),
            (Uri::AbsCaptureTime, ABS_CAPTURE_TIME),
            (Uri::PlayoutDelay, PLAYOUT_DELAY),
            (Uri::MediasoupPacketId, MEDIASOUP_PACKET_ID),
        ];

        let map = |payload_type| self.codecs_mapping.get(&payload_type).copied();
        let is_used = |codec: &RtpCodecParameters| {
            self.rtp_parameters
                .encodings
                .iter()
                .any(|encoding| encoding.codec_payload_type == codec.payload_type)
        };
        let codecs = &self.rtp_parameters.codecs;
        let (used, unused): (Vec<_>, Vec<_>) = codecs.iter().partition(|codec| is_used(codec));
        // Several codecs of the endpoint may be the same one of the Router.
        let mut payload_types = HashSet::new();

        protocol::RtpParameters {
            mid: None,
            codecs: used
                .into_iter()
                .chain(unused)
                .filter(|codec| !codec.mime_type.is_rtx())
                .filter_map(|codec| {
                    let payload_type = map(codec.payload_type)?;

                    payload_types
                        .insert(payload_type)
                        .then(|| protocol::RtpCodecParameters {
                            mime_type: codec.mime_type.to_string(),
                            payload_type,
                            clock_rate: codec.clock_rate,
                            channels: Some(codec.channels),
                            parameters: codec.parameters.clone(),
                            rtcp_feedback: codec
                                .rtcp_feedback
                                .iter()
                                .filter(|feedback| {
                                    matches!(
                                        (feedback.r#type.as_str(), feedback.parameter.as_deref()),
                                        ("nack", Some("pli")) | ("ccm", Some("fir"))
                                    )
                                })
                                .cloned()
                                .collect(),
                        })
                })
                .collect(),
            encodings: self
                .rtp_parameters
                .encodings
                .iter()
                .zip(self.mapped_ssrcs())
                .map(|(encoding, mapped_ssrc)| RtpEncodingParameters {
                    ssrc: Some(mapped_ssrc),
                    rid: None,
                    codec_payload_type: Some(
                        map(encoding.codec_payload_type).unwrap_or(encoding.codec_payload_type),
                    ),
                    rtx: None,
                    ..encoding.dump()
                })
                .collect(),
            header_extensions: EXTENSIONS
                .into_iter()
                .filter(|(uri, _)| {
                    self.extension_mapping.id(*uri) != 0
                        || (*uri == Uri::MediasoupPacketId && self.enable_mediasoup_packet_id)
                })
                .map(|(uri, id)| RtpHeaderExtensionParameters {
                    uri,
                    id,
                    encrypt: None,
                    parameters: Default::default(),
                })
                .collect(),
            rtcp: RtcpParameters {
                cname: Some(self.rtp_parameters.rtcp.cname.clone()),
                reduced_size: Some(self.rtp_parameters.rtcp.reduced_size),
            },
            msid: None,
        }
    }

    /// Request that creates a Consumer whose packets are the ones that its copy in other thread must
    /// receive.
    pub(crate) fn consume_request_for_copy(&self, consumer_id: &str) -> TransportConsumeRequest {
        let rtp_parameters = self.mapped_rtp_parameters();

        TransportConsumeRequest {
            consumer_id: consumer_id.to_owned(),
            producer_id: self.id().to_owned(),
            kind: self.kind,
            r#type: RtpParametersType::Pipe,
            consumable_rtp_encodings: rtp_parameters.encodings.clone(),
            rtp_parameters,
            paused: false,
            preferred_layers: None,
            ignore_dtx: false,
            codecs_mapping: Vec::new(),
        }
    }

    /// Request that creates a copy of it in other thread. It takes the packets of the Consumer created
    /// with [`Self::consume_request_for_copy()`], whose payload types and SSRCs are already mapped.
    pub(crate) fn copy_request(&self) -> TransportProduceRequest {
        let rtp_parameters = self.mapped_rtp_parameters();

        TransportProduceRequest {
            producer_id: self.id().to_owned(),
            kind: self.kind,
            rtp_mapping: RtpCodecsEncodingsMapping {
                codecs: rtp_parameters
                    .codecs
                    .iter()
                    .map(|codec| RtpCodecsEncodingsMappingCodec {
                        payload_type: codec.payload_type,
                        mapped_payload_type: codec.payload_type,
                    })
                    .collect(),
                encodings: self
                    .mapped_ssrcs()
                    .map(|mapped_ssrc| RtpCodecsEncodingsMappingEncoding {
                        ssrc: Some(mapped_ssrc),
                        rid: None,
                        mapped_ssrc,
                    })
                    .collect(),
            },
            rtp_parameters,
            paused: self.paused,
            // The original one already limits them.
            key_frame_request_delay: Some(0),
            enable_mediasoup_packet_id_header_extension: false,
        }
    }

    fn active_streams(&self) -> impl Iterator<Item = &RtpStreamRecv> {
        self.streams.streams.iter().flatten()
    }

    fn active_streams_mut(&mut self) -> impl Iterator<Item = &mut RtpStreamRecv> {
        self.streams.streams.iter_mut().flatten()
    }

    /// Those being received, including the RTX ones.
    pub(crate) fn received_ssrcs(&self) -> impl Iterator<Item = u32> + '_ {
        self.ssrcs.keys().chain(self.rtx_ssrcs.keys()).copied()
    }

    pub(crate) fn bwe_support(&self) -> BweSupport {
        bwe_support(&self.rtp_parameters, &self.extension_mapping)
    }

    pub(crate) fn r#type(&self) -> ProducerType {
        match self.type_ {
            // NOTE: There are no Producers of type pipe.
            RtpParametersType::Simple | RtpParametersType::Pipe => ProducerType::Simple,
            RtpParametersType::Simulcast => ProducerType::Simulcast,
            RtpParametersType::Svc => ProducerType::Svc,
        }
    }

    pub(crate) fn dump(&self) -> ProducerDump {
        ProducerDump {
            id: self.id().to_owned(),
            kind: self.kind,
            r#type: self.r#type(),
            rtp_parameters: self.rtp_parameters.dump(),
            rtp_mapping: RtpCodecsEncodingsMapping {
                codecs: self
                    .codecs_mapping
                    .iter()
                    .map(
                        |(payload_type, mapped_payload_type)| RtpCodecsEncodingsMappingCodec {
                            payload_type: *payload_type,
                            mapped_payload_type: *mapped_payload_type,
                        },
                    )
                    .collect(),
                encodings: self
                    .streams
                    .encodings
                    .iter()
                    .map(|encoding| RtpCodecsEncodingsMappingEncoding {
                        rid: Some(encoding.rid.clone()).filter(|rid| !rid.is_empty()),
                        ssrc: encoding.ssrc,
                        mapped_ssrc: encoding.mapped_ssrc,
                    })
                    .collect(),
            },
            rtp_streams: self.active_streams().map(|stream| stream.dump()).collect(),
            trace_event_types: self.trace_events.clone(),
            paused: self.paused,
        }
    }

    pub(crate) fn stats(&mut self, now_us: i64) -> Vec<Stats> {
        let timestamp = self.shared.clock.epoch_ms();
        let mid = Some(self.rtp_parameters.mid.as_str()).filter(|mid| !mid.is_empty());
        let mut codec_stats_ids = HashMap::new();
        let mut stats = Vec::new();

        for (encoding, stream) in self
            .rtp_parameters
            .encodings
            .iter()
            .zip(&mut self.streams.streams)
        {
            let Some(stream) = stream else {
                continue;
            };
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

            stats.extend(stream.stats(
                now_us,
                timestamp,
                &self.transport_stats_id,
                codec_stats_id,
                mid,
            ));
        }

        stats
    }

    pub(crate) fn set_trace_events(&mut self, events: Vec<ProducerTraceEventType>) {
        self.trace_events = events;
    }

    /// Returns whether it was not paused yet.
    pub(crate) fn pause(&mut self) -> bool {
        if self.paused {
            return false;
        }

        self.paused = true;

        for stream in self.active_streams_mut() {
            stream.pause();
        }

        true
    }

    /// Returns whether it was paused. If so, [`Self::request_key_frames_after_resumed()`] must be
    /// called once Consumers know it.
    pub(crate) fn resume(&mut self, now_us: i64) -> bool {
        if !self.paused {
            return false;
        }

        self.paused = false;

        for stream in self.active_streams_mut() {
            stream.resume(now_us);
        }

        true
    }

    pub(crate) fn request_key_frames_after_resumed(&mut self, now_us: i64) {
        if let Some(manager) = &mut self.key_frame_request_manager {
            for ssrc in self.ssrcs.keys() {
                manager.force_key_frame_needed(*ssrc, now_us);
            }
        }

        self.process_events(now_us);
    }

    /// `None` if nobody wants any layer, or if it is audio.
    pub(crate) fn wanted_layers(&self) -> Option<ProducerLayers> {
        self.wanted_layers
            .as_ref()?
            .spatial_layer()
            .map(|spatial_layer| ProducerLayers { spatial_layer })
    }

    /// The highest one wanted by its Consumers, if any.
    pub(crate) fn set_wanted_spatial_layer(&mut self, spatial_layer: Option<u8>, now_us: i64) {
        if let Some(layers) = &mut self.wanted_layers {
            if layers.set_wanted(spatial_layer, now_us) {
                self.notify_wanted_layers();
            }
        }
    }

    fn notify_wanted_layers(&self) {
        self.notify(WorkerNotification::ProducerWantedLayersChange {
            layers: self.wanted_layers(),
        });
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.active_streams()
            .filter_map(RtpStreamRecv::next_timeout)
            .chain(
                self.key_frame_request_manager
                    .as_ref()
                    .and_then(KeyFrameRequestManager::next_timeout),
            )
            .chain(
                self.wanted_layers
                    .as_ref()
                    .and_then(WantedLayers::next_timeout),
            )
            .min()
    }

    /// Handles a single timer of those with events, so that they reach the Consumers before the next
    /// one expires.
    /// Otherwise, if all the streams become inactive at once, Consumers would find them all inactive
    /// in the first event and would notify the same change once per stream.
    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        if self
            .wanted_layers
            .as_mut()
            .is_some_and(|layers| layers.handle_timeout(now_us))
        {
            self.notify_wanted_layers();
        }

        let stream = self
            .active_streams_mut()
            .filter_map(|stream| Some((stream.next_timeout()?, stream)))
            .filter(|(timeout_us, _)| *timeout_us <= now_us)
            .min_by_key(|(timeout_us, _)| *timeout_us);

        if let Some((_, stream)) = stream {
            stream.handle_timeout(now_us);
        } else if let Some(manager) = &mut self.key_frame_request_manager {
            manager.handle_timeout(now_us);
        }

        self.process_events(now_us);
    }

    /// Returns also the packet to be given to the Consumers, if any. Events must be handled before
    /// giving it.
    pub(crate) fn receive_rtp_packet(
        &mut self,
        mut packet: Packet,
        estimator: Option<&mut RemoteCaptureTimeEstimator>,
        now_us: i64,
    ) -> (ReceiveResult, Option<Packet>) {
        const FUNC: &str = "ReceiveRtpPacket";

        let ssrc = packet.ssrc();
        let num_streams = self.ssrcs.len();

        self.current_key_frame_ssrc = None;

        let Some(index) = self.stream_index_for_packet(&packet, now_us) else {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "no stream found for received packet [ssrc:{ssrc}]"
            );

            return (ReceiveResult::StreamNotFound, None);
        };
        let is_new_stream = self.ssrcs.len() > num_streams;
        let mapped_ssrc = self.streams.encodings[index].mapped_ssrc;
        let Some(stream) = self.streams.streams[index].as_mut() else {
            return (ReceiveResult::StreamNotFound, None);
        };
        let result = if ssrc == stream.ssrc() {
            ReceiveResult::Media
        } else {
            ReceiveResult::Retransmission
        };
        let previous_max_packet_ts = stream.max_packet_ts();
        let accepted = match result {
            ReceiveResult::Media => stream.receive_packet(&mut packet, now_us),
            _ => stream.receive_rtx_packet(&mut packet, now_us),
        };
        let max_packet_ts_changed = stream.max_packet_ts() != previous_max_packet_ts;
        // NOTE: A RTX packet is already decoded.
        let ssrc = packet.ssrc();
        let is_key_frame = accepted && packet.is_key_frame();

        self.process_events(now_us);

        if let Some(manager) = &mut self.key_frame_request_manager {
            if is_key_frame {
                ms_debug_tag!(
                    Rtp,
                    FUNC,
                    "key frame received [ssrc:{ssrc}, seq:{}]",
                    packet.sequence_number()
                );
                manager.key_frame_received(ssrc);
            }
            // The first packets of the stream may have been lost. In a copy nothing is lost, and just the
            // Consumers know which streams they need.
            else if is_new_stream && !self.paused && !self.has_remote_scores {
                manager.force_key_frame_needed(ssrc, now_us);
            }
        }

        self.process_events(now_us);

        if is_new_stream {
            // Consumers are about to get the key frame that they request because of the new stream.
            self.current_key_frame_ssrc = is_key_frame.then_some(ssrc);
            self.events
                .push_back(ProducerEvent::NewRtpStream { mapped_ssrc });
        }

        if !accepted || self.paused {
            return (result, None);
        }

        self.trace_packet(&packet, result == ReceiveResult::Retransmission);

        let received_len = packet.len();

        let mut values = mem::take(&mut self.extension_values);
        let mangled =
            self.mangle_packet(&mut packet, mapped_ssrc, estimator.as_deref(), &mut values);

        self.extension_values = values;

        if !mangled {
            return (result, None);
        }

        if let Some(stream) = &mut self.streams.streams[index] {
            stream.packet_mangled(received_len, packet.len());
        }

        // Once RTX encoded and protected with SRTP it could be larger than what receivers accept.
        let max_len = packet.len() + RTX_OVERHEAD + SRTP_MAX_OVERHEAD;

        if max_len > OUTGOING_RTP_PACKET_MAX_SIZE {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "discarding RTP packet that would exceed maximum size once sent [ssrc:{}, \
                 seq:{}, len:{max_len}, max len:{OUTGOING_RTP_PACKET_MAX_SIZE}]",
                packet.ssrc(),
                packet.sequence_number()
            );

            return (result, None);
        }

        // The Sender Reports sent by Consumers are built upon the capture time of the packet with the
        // highest RTP timestamp.
        if max_packet_ts_changed {
            if let (Some(estimator), Some(stream)) =
                (estimator, self.streams.streams[index].as_ref())
            {
                if let Some(capture_at_us) =
                    local_capture_us(estimator, stream, packet.timestamp(), now_us)
                {
                    packet.set_capture_at_us(capture_at_us);
                }
            }
        }

        self.check_video_orientation(&packet);

        (result, Some(packet))
    }

    /// It must be called once the events of a received packet have been handled.
    pub(crate) fn clear_current_packet(&mut self) {
        self.current_key_frame_ssrc = None;
    }

    pub(crate) fn receive_rtp_packet_failed_decryption(&mut self, ssrc: u32) {
        let index = self.ssrcs.get(&ssrc).or_else(|| self.rtx_ssrcs.get(&ssrc));

        if let Some(stream) = index.and_then(|index| self.streams.streams[*index].as_mut()) {
            stream.receive_packet_failed_decryption();
        }
    }

    /// Returns whether it is the first one, or `None` if it is not about a media stream.
    pub(crate) fn receive_sender_report(
        &mut self,
        report: &rtcp::SenderReport,
        estimator: Option<&mut RemoteCaptureTimeEstimator>,
        now_us: i64,
    ) -> Option<bool> {
        if let Some(stream) = self
            .rtx_ssrcs
            .get(&report.ssrc)
            .and_then(|index| self.streams.streams[*index].as_mut())
        {
            stream.receive_rtx_sender_report(report, now_us);

            return None;
        }

        let index = *self.ssrcs.get(&report.ssrc)?;
        let stream = self.streams.streams[index].as_mut()?;
        let first = stream.receive_sender_report(report, now_us);

        if let (Some(estimator), Some(mapping), Some(received_at_us)) = (
            estimator,
            stream.sender_report_mapping(),
            stream.sender_report_received_at_us(),
        ) {
            estimator.sender_report_received(mapping.ntp_us, received_at_us, stream.rtt_us());
        }

        self.process_events(now_us);
        self.trace(ProducerTraceEventType::SR, |timestamp| {
            ProducerTraceEventData::Sr {
                timestamp,
                direction: ProducerTraceEventDirection::In,
                info: ProducerSrTraceInfo {
                    ssrc: report.ssrc,
                    ntp_sec: report.ntp.seconds,
                    ntp_frac: report.ntp.fractions,
                    rtp_ts: report.rtp_timestamp,
                    packet_count: report.packet_count,
                    octet_count: report.octet_count,
                },
            }
        });

        Some(first)
    }

    pub(crate) fn receive_bye(&mut self, ssrc: u32, now_us: i64) {
        if let Some(stream) = self
            .ssrcs
            .get(&ssrc)
            .and_then(|index| self.streams.streams[*index].as_mut())
        {
            stream.receive_bye();
        } else if let Some(stream) = self
            .rtx_ssrcs
            .get(&ssrc)
            .and_then(|index| self.streams.streams[*index].as_mut())
        {
            stream.receive_rtx_bye();
        }

        self.process_events(now_us);
    }

    /// Returns the round trip time, if it can be computed.
    pub(crate) fn receive_dlrr_sub_block(
        &mut self,
        ssrc: u32,
        sub_block: &rtcp::DlrrSubBlock,
        now_us: i64,
    ) -> Option<i64> {
        let index = *self.ssrcs.get(&ssrc)?;

        self.streams.streams[index]
            .as_mut()?
            .receive_dlrr_sub_block(sub_block, now_us, self.shared.clock.ntp_offset_us())
    }

    pub(crate) fn update_rtt(&mut self, rtt_us: i64) {
        for stream in self.active_streams_mut() {
            stream.update_rtt(rtt_us);
        }
    }

    pub(crate) fn is_rtcp_due(&self, now_us: i64) -> bool {
        is_rtcp_due(self.kind, self.last_rtcp_sent_at_us, now_us)
    }

    /// Report blocks about its streams. `remote_fraction_lost` gives the fraction lost of a Consumer in
    /// the stream with the given mapped SSRC.
    pub(crate) fn report_blocks(
        &mut self,
        now_us: i64,
        remote_fraction_lost: impl Fn(ConsumerKey, u32) -> u8,
    ) -> Vec<rtcp::ReportBlock> {
        self.last_rtcp_sent_at_us = now_us;

        let mut blocks = Vec::new();

        let Streams { encodings, streams } = &mut self.streams;

        for (encoding, stream) in encodings.iter().zip(streams) {
            let Some(stream) = stream else {
                continue;
            };

            if stream.has_report_block(now_us) {
                let worst_remote_fraction_lost = self
                    .consumers
                    .iter()
                    .map(|key| remote_fraction_lost(*key, encoding.mapped_ssrc))
                    .max()
                    .unwrap_or(0);

                blocks.extend(stream.report_block(worst_remote_fraction_lost, now_us));
            }

            if stream.has_rtx_report_block(now_us) {
                blocks.extend(stream.rtx_report_block(now_us));
            }
        }

        blocks
    }

    pub(crate) fn request_key_frame(&mut self, mapped_ssrc: u32, now_us: i64) {
        if self.paused {
            return;
        }

        let ssrc = self.streams.stream(mapped_ssrc).map(|stream| stream.ssrc());
        let (Some(manager), Some(ssrc)) = (&mut self.key_frame_request_manager, ssrc) else {
            return;
        };

        if self.current_key_frame_ssrc != Some(ssrc) {
            manager.key_frame_needed(ssrc, now_us);
            self.process_events(now_us);
        }
    }

    /// Turns the events of its streams and of the key frame manager into its own ones.
    fn process_events(&mut self, now_us: i64) {
        loop {
            let mut idle = true;

            for index in 0..self.streams.streams.len() {
                while let Some(event) = self.streams.streams[index]
                    .as_mut()
                    .and_then(RtpStreamRecv::poll_event)
                {
                    idle = false;
                    self.handle_stream_event(index, event, now_us);
                }
            }

            while let Some(ssrc) = self
                .key_frame_request_manager
                .as_mut()
                .and_then(KeyFrameRequestManager::poll_event)
            {
                idle = false;

                if let Some(stream) = self
                    .ssrcs
                    .get(&ssrc)
                    .and_then(|index| self.streams.streams[*index].as_mut())
                {
                    stream.request_key_frame();
                }
            }

            if idle {
                break;
            }
        }
    }

    fn handle_stream_event(&mut self, index: usize, event: RtpStreamRecvEvent, now_us: i64) {
        let ssrc = self.streams.streams[index]
            .as_ref()
            .map(|stream| stream.ssrc());

        match event {
            RtpStreamRecvEvent::SendRtcpPacket(packet) => {
                match &packet {
                    rtcp::Packet::Pli(pli) => {
                        self.trace(ProducerTraceEventType::Pli, |timestamp| {
                            ProducerTraceEventData::Pli {
                                timestamp,
                                direction: ProducerTraceEventDirection::Out,
                                info: ProducerPliTraceInfo {
                                    ssrc: pli.media_ssrc,
                                },
                            }
                        })
                    }
                    rtcp::Packet::Fir(fir) => {
                        self.trace(ProducerTraceEventType::Fir, |timestamp| {
                            ProducerTraceEventData::Fir {
                                timestamp,
                                direction: ProducerTraceEventDirection::Out,
                                info: ProducerFirTraceInfo {
                                    ssrc: fir.media_ssrc,
                                },
                            }
                        })
                    }
                    rtcp::Packet::Nack(_) => {
                        self.trace(ProducerTraceEventType::Nack, |timestamp| {
                            ProducerTraceEventData::Nack {
                                timestamp,
                                direction: ProducerTraceEventDirection::Out,
                            }
                        });
                    }
                    _ => {}
                }

                self.events.push_back(ProducerEvent::SendRtcpPacket(packet));
            }
            RtpStreamRecvEvent::ScoreChanged(change) => {
                self.scores[index] = change.score;
                self.events.push_back(ProducerEvent::RtpStreamScore {
                    mapped_ssrc: self.streams.encodings[index].mapped_ssrc,
                    score: change.score,
                    previous_score: change.previous_score,
                });
                self.notify_score();
            }
            RtpStreamRecvEvent::SpatialLayerActivityChanged { .. }
            | RtpStreamRecvEvent::LayersMeasured => {
                // Audio is always sent.
                if self.kind == MediaKind::Video {
                    self.events.push_back(ProducerEvent::LayerBitratesChanged);
                }
            }
            RtpStreamRecvEvent::Restarted { is_key_frame } => {
                if !is_key_frame {
                    self.may_request_key_frame(ssrc, now_us);
                }
            }
            RtpStreamRecvEvent::KeyFrameRequired => self.may_request_key_frame(ssrc, now_us),
        }
    }

    fn may_request_key_frame(&mut self, ssrc: Option<u32>, now_us: i64) {
        if let (Some(manager), Some(ssrc), false) =
            (&mut self.key_frame_request_manager, ssrc, self.paused)
        {
            manager.key_frame_needed(ssrc, now_us);
        }
    }

    /// Index of the stream of a packet, which is created if needed.
    fn stream_index_for_packet(&mut self, packet: &Packet, now_us: i64) -> Option<usize> {
        const FUNC: &str = "GetRtpStream";

        let ssrc = packet.ssrc();

        if let Some(index) = self.ssrcs.get(&ssrc).or_else(|| self.rtx_ssrcs.get(&ssrc)) {
            return Some(*index);
        }

        let encodings = &self.rtp_parameters.encodings;
        // NOTE: The codec of an encoding is never RED, but the stream carries it too.
        let is_red = self.red_payload_types.contains(&packet.payload_type());
        // In a copy every packet is a media one that the Producer accepted. The codec of its stream may have
        // changed before the link was created.
        let is_media = |index: usize| {
            is_red
                || self.has_remote_scores
                || self
                    .rtp_parameters
                    .codec_for_encoding(&encodings[index])
                    .payload_type
                    == packet.payload_type()
        };
        let is_rtx = |index: usize| {
            self.rtp_parameters
                .rtx_codec_for_encoding(&encodings[index])
                .is_some_and(|codec| codec.payload_type == packet.payload_type())
        };
        // First by SSRC, then by RID and, if there is a single encoding with none of them, it must be
        // the one. The same if just the SSRC of RTX is unknown, since otherwise what is retransmitted
        // would be lost.
        let found = encodings
            .iter()
            .enumerate()
            .find(|(index, encoding)| {
                (encoding.ssrc == Some(ssrc) && is_media(*index))
                    || (encoding.rtx_ssrc.filter(|ssrc| *ssrc != 0) == Some(ssrc) && is_rtx(*index))
            })
            .map(|(index, _)| index);
        let index = match (found, packet.rid()) {
            (Some(index), _) => index,
            (None, Some(rid)) => {
                let index = encodings.iter().enumerate().position(|(index, encoding)| {
                    encoding.rid == rid && (is_media(index) || is_rtx(index))
                });

                index.or_else(|| {
                    ms_warn_tag!(Rtp, FUNC, "ignoring packet with unknown RID (RID lookup)");

                    None
                })?
            }
            (None, None) => match encodings.as_slice() {
                [encoding]
                    if encoding.rid.is_empty()
                        && ((encoding.ssrc.is_none() && (is_media(0) || is_rtx(0)))
                            || (encoding.rtx_ssrc.is_none_or(|ssrc| ssrc == 0) && is_rtx(0))) =>
                {
                    0
                }
                _ => return None,
            },
        };

        if is_media(index) {
            if self.streams.streams[index].is_some() {
                ms_warn_tag!(
                    Rtp,
                    FUNC,
                    "ignoring packet with unknown ssrc of an encoding that already has a stream"
                );

                return None;
            }

            self.create_stream(index, ssrc, now_us);

            return Some(index);
        }

        // RTX packets are ignored until the media stream exists.
        let stream = self.streams.streams[index].as_mut()?;

        if stream.has_rtx() {
            ms_debug_tag!(Rtx, FUNC, "ignoring RTX packet with new ssrc");

            return None;
        }

        stream.set_rtx(packet.payload_type(), ssrc);
        self.rtx_ssrcs.insert(ssrc, index);

        Some(index)
    }

    fn create_stream(&mut self, index: usize, ssrc: u32, now_us: i64) {
        let encoding = &self.rtp_parameters.encodings[index];
        let codec = self.rtp_parameters.codec_for_encoding(encoding);
        let mode = &encoding.scalability_mode;

        ms_debug_tag!(
            Rtp,
            "CreateRtpStream",
            "[encodingIdx:{index}, ssrc:{ssrc}, rid:{}, payloadType:{}]",
            encoding.rid,
            codec.payload_type
        );

        let mut params = stream_params(codec, ssrc, encoding.dtx);

        params.encoding_idx = index;
        params.rid.clone_from(&encoding.rid);
        params.cname.clone_from(&self.rtp_parameters.rtcp.cname);
        params.rtcp_sender_ssrc = self.rtcp_ssrc;
        params.spatial_layers = mode.spatial_layers;
        params.temporal_layers = mode.temporal_layers;
        params.ksvc = mode.ksvc;

        let use_inactivity_check =
            self.type_ == RtpParametersType::Simulcast && self.rtp_parameters.encodings.len() > 1;
        let mut stream =
            RtpStreamRecv::new(params, SEND_NACK_DELAY_US, use_inactivity_check, now_us);

        if self.paused {
            stream.pause();
        }

        if self.has_remote_scores {
            stream.set_remote_score(self.scores[index]);
        } else {
            self.scores[index] = stream.score();
        }

        self.streams.streams[index] = Some(stream);
        self.ssrcs.insert(ssrc, index);
        self.notify_score();
    }

    /// Maps the payload types of the blocks of a RED packet, and parses the primary one. Returns `false`
    /// if the packet must be discarded.
    fn mangle_red_payload(&self, packet: &mut Packet) -> bool {
        // It just has padding.
        if !packet.has_payload() {
            return true;
        }

        let is_opus = red::primary_block(packet.payload()).is_some_and(|(payload_type, _)| {
            self.rtp_parameters.codecs.iter().any(|codec| {
                codec.payload_type == payload_type
                    && CodecKind::new(codec.mime_type) == Some(CodecKind::Opus)
            })
        });

        if !red::map_payload_types(packet.payload_mut(), |payload_type| {
            self.codecs_mapping
                .get(&payload_type)
                .copied()
                .filter(|_| !self.red_payload_types.contains(&payload_type))
        }) {
            return false;
        }

        if let Some((_, primary)) = red::primary_block(packet.payload()).filter(|_| is_opus) {
            let handlers = PayloadDescriptorHandlers::opus(primary);

            packet.set_payload_descriptors(handlers);
        }

        true
    }

    /// Makes the packet the one that Consumers expect: with mapped payload type and SSRC, and with the
    /// RTP header extensions of the Router. Returns `false` if it must be discarded.
    ///
    /// The content of `values` is meaningless. It is just memory for the values of the extensions.
    fn mangle_packet(
        &self,
        packet: &mut Packet,
        mapped_ssrc: u32,
        estimator: Option<&RemoteCaptureTimeEstimator>,
        values: &mut Vec<u8>,
    ) -> bool {
        const FUNC: &str = "MangleRtpPacket";

        use mapped_extension_id::*;
        use RtpHeaderExtensionUri as Uri;

        let Some(payload_type) = self.codecs_mapping.get(&packet.payload_type()) else {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "unknown payload type [payloadType:{}]",
                packet.payload_type()
            );

            return false;
        };

        if self.red_payload_types.contains(&packet.payload_type())
            && !self.mangle_red_payload(packet)
        {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "invalid RED payload, discarding packet [ssrc:{}, seq:{}]",
                packet.ssrc(),
                packet.sequence_number()
            );

            return false;
        }

        let received = |uri| {
            packet
                .extension(self.extension_mapping.id(uri))
                .filter(|value| !value.is_empty())
        };
        values.clear();

        let mut extensions = [(Uri::Mid, 0, 0); MAX_MAPPED_EXTENSIONS];
        let mut num_extensions = 0;
        // Adds an extension with the given length, being zeroed what follows the value. Returns where the
        // latter is.
        let mut add = |uri, id, value: &[u8], len: usize| {
            let start = values.len();

            values.extend_from_slice(value);
            values.resize(start + len, 0);
            extensions[num_extensions] = (uri, id, len);
            num_extensions += 1;

            start..start + value.len()
        };

        // NOTE: Some of them have no value since it is given by Consumers or their Transports.
        add(Uri::Mid, MID, &[], MID_RTP_EXTENSION_MAX_LENGTH);
        add(Uri::TransportWideCcDraft01, TRANSPORT_WIDE_CC_01, &[], 2);

        if let Some(value) = received(Uri::AbsCaptureTime)
            .and_then(|value| self.forwarded_abs_capture_time(value, estimator))
        {
            add(Uri::AbsCaptureTime, ABS_CAPTURE_TIME, &value, value.len());
        }

        if let Some(value) = received(Uri::PlayoutDelay) {
            add(Uri::PlayoutDelay, PLAYOUT_DELAY, value, value.len());
        }

        if let Some(value) = received(Uri::MediasoupPacketId) {
            add(
                Uri::MediasoupPacketId,
                MEDIASOUP_PACKET_ID,
                value,
                value.len(),
            );
        } else if self.enable_mediasoup_packet_id {
            let value = Packet::next_mediasoup_packet_id().to_be_bytes();

            add(
                Uri::MediasoupPacketId,
                MEDIASOUP_PACKET_ID,
                &value,
                value.len(),
            );
        }

        let mut dependency_descriptor = None;

        match self.kind {
            MediaKind::Audio => {
                if let Some(value) = received(Uri::SsrcAudioLevel) {
                    add(Uri::SsrcAudioLevel, SSRC_AUDIO_LEVEL, value, value.len());
                }
            }
            MediaKind::Video => {
                add(Uri::AbsSendTime, ABS_SEND_TIME, &[], 3);

                if let Some(value) = received(Uri::DependencyDescriptor) {
                    // Room for the longest one that a Consumer that filters layers may write.
                    let len = value.len().max(packet.dependency_descriptor_max_length());

                    dependency_descriptor = Some(add(
                        Uri::DependencyDescriptor,
                        DEPENDENCY_DESCRIPTOR,
                        value,
                        len,
                    ));
                }

                if let Some(value) = received(Uri::VideoOrientation) {
                    add(Uri::VideoOrientation, VIDEO_ORIENTATION, value, value.len());
                }
            }
        }

        let mut remaining = values.as_slice();
        let extensions = extensions.map(|(uri, id, len)| {
            let (value, next) = remaining.split_at(len);

            remaining = next;

            Extension { uri, id, value }
        });

        packet.set_payload_type(*payload_type);
        packet.set_ssrc(mapped_ssrc);

        if !packet.set_extensions(&extensions[..num_extensions]) {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "no room in the packet for its header extensions, discarding it [ssrc:{}, seq:{}, \
                 len:{}]",
                packet.ssrc(),
                packet.sequence_number(),
                packet.len()
            );

            return false;
        }

        // Leave the room as padding after the received one.
        if let Some(range) = dependency_descriptor {
            packet.update_dependency_descriptor(&values[range]);
        }

        true
    }

    /// The capture timestamp is not modified since it belongs to the clock of the capture system, but
    /// the offset is, since it tells the difference between it and the clock of whoever sends the
    /// stream, which now is us.
    ///
    /// `None` if the offset does not fit, which means that the clock of the sender is decades away from
    /// ours.
    fn forwarded_abs_capture_time(
        &self,
        value: &[u8],
        estimator: Option<&RemoteCaptureTimeEstimator>,
    ) -> Option<[u8; 16]> {
        if !matches!(value.len(), 8 | 16) {
            return None;
        }

        // While it cannot be told, take for granted that both clocks are real NTP ones.
        let remote_clock_offset_us = estimator
            .and_then(RemoteCaptureTimeEstimator::clock_offset_us)
            .map_or(0, |offset_us| {
                offset_us.saturating_add(self.shared.clock.ntp_offset_us())
            });
        let remote_clock_offset = us_to_q32x32(remote_clock_offset_us)?;
        let capture_clock_offset = if value.len() == 16 {
            get_u64(value, 8) as i64
        } else {
            0
        };

        let offset = capture_clock_offset.wrapping_sub(remote_clock_offset);
        let mut forwarded = [0; 16];

        forwarded[..8].copy_from_slice(&value[..8]);
        forwarded[8..].copy_from_slice(&offset.to_be_bytes());

        Some(forwarded)
    }

    fn check_video_orientation(&mut self, packet: &Packet) {
        if self.kind != MediaKind::Video {
            return;
        }

        let Some(orientation) = packet.video_orientation() else {
            return;
        };

        if self.video_orientation.replace(orientation) != Some(orientation) {
            self.notify(WorkerNotification::ProducerVideoOrientationChange(
                orientation,
            ));
        }
    }

    fn notify_score(&self) {
        self.notify(WorkerNotification::ProducerScore {
            scores: self
                .active_streams()
                .map(|stream| ProducerScore {
                    encoding_idx: stream.encoding_idx() as u32,
                    ssrc: stream.ssrc(),
                    rid: Some(stream.rid().to_owned()).filter(|rid| !rid.is_empty()),
                    score: stream.score(),
                })
                .collect(),
        });
    }

    fn trace_packet(&self, packet: &Packet, is_rtx: bool) {
        if self
            .trace_events
            .contains(&ProducerTraceEventType::KeyFrame)
            && packet.is_key_frame()
        {
            self.trace(ProducerTraceEventType::KeyFrame, |timestamp| {
                ProducerTraceEventData::KeyFrame {
                    timestamp,
                    direction: ProducerTraceEventDirection::In,
                    info: ProducerKeyFrameTraceInfo {
                        rtp_packet: packet.dump(),
                        is_rtx,
                    },
                }
            });
        } else if self.trace_events.contains(&ProducerTraceEventType::Rtp) {
            self.trace(ProducerTraceEventType::Rtp, |timestamp| {
                ProducerTraceEventData::Rtp {
                    timestamp,
                    direction: ProducerTraceEventDirection::In,
                    info: ProducerRtpTraceInfo {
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
        r#type: ProducerTraceEventType,
        data: impl FnOnce(u64) -> ProducerTraceEventData,
    ) {
        if self.trace_events.contains(&r#type) {
            let timestamp = self.shared.clock.epoch_ms().unsigned_abs();

            self.notify(WorkerNotification::ProducerTrace(Box::new(data(timestamp))));
        }
    }

    fn notify(&self, body: WorkerNotification) {
        self.registration.notify(body);
    }
}

/// Capture time of a packet in our clock, if it can be told.
fn local_capture_us(
    estimator: &mut RemoteCaptureTimeEstimator,
    stream: &RtpStreamRecv,
    timestamp: u32,
    now_us: i64,
) -> Option<i64> {
    estimator.local_capture_us(
        stream.has_abs_capture_time(),
        now_us,
        |source| match source {
            CaptureTimeSource::AbsCaptureTime => {
                stream.remote_capture_at_us_from_abs_capture_time(timestamp)
            }
            CaptureTimeSource::SenderReport => {
                stream.remote_capture_at_us_from_sender_report(timestamp)
            }
        },
    )
}

/// Ids that RTP header extensions have within a Router.
///
/// They match the ones that Node and Rust libraries give to Consumers.
pub(crate) mod mapped_extension_id {
    use crate::rtc::rtp::parameters::RtpHeaderExtensionUri as Uri;

    /// Same as the C++ worker, in which they are the values of the enum.
    pub(crate) const fn id(uri: Uri) -> u8 {
        uri as u8 + 1
    }

    pub(crate) const MID: u8 = id(Uri::Mid);
    pub(crate) const ABS_SEND_TIME: u8 = id(Uri::AbsSendTime);
    pub(crate) const TRANSPORT_WIDE_CC_01: u8 = id(Uri::TransportWideCcDraft01);
    pub(crate) const SSRC_AUDIO_LEVEL: u8 = id(Uri::SsrcAudioLevel);
    pub(crate) const DEPENDENCY_DESCRIPTOR: u8 = id(Uri::DependencyDescriptor);
    pub(crate) const VIDEO_ORIENTATION: u8 = id(Uri::VideoOrientation);
    pub(crate) const ABS_CAPTURE_TIME: u8 = id(Uri::AbsCaptureTime);
    pub(crate) const PLAYOUT_DELAY: u8 = id(Uri::PlayoutDelay);
    pub(crate) const MEDIASOUP_PACKET_ID: u8 = id(Uri::MediasoupPacketId);
}

/// Name given to users.
pub(crate) fn type_name(type_: RtpParametersType) -> &'static str {
    match type_ {
        RtpParametersType::Simple => "simple",
        RtpParametersType::Simulcast => "simulcast",
        RtpParametersType::Svc => "svc",
        RtpParametersType::Pipe => "pipe",
    }
}

/// Parameters of a stream that depend on its codec.
pub(crate) fn stream_params(codec: &RtpCodecParameters, ssrc: u32, dtx: bool) -> RtpStreamParams {
    let mut params =
        RtpStreamParams::new(ssrc, codec.payload_type, codec.mime_type, codec.clock_rate);

    params.use_in_band_fec = codec.parameters.integer("useinbandfec") == Some(1);
    params.use_dtx = dtx || codec.parameters.integer("usedtx") == Some(1);
    params.use_nack = codec.has_rtcp_feedback("nack", Some(""));
    params.use_pli = codec.has_rtcp_feedback("nack", Some("pli"));
    params.use_fir = codec.has_rtcp_feedback("ccm", Some("fir"));
    params
}

/// Mechanisms for the bandwidth estimation that were negotiated.
pub(crate) fn bwe_support(parameters: &RtpParameters, mapping: &ExtensionMapping) -> BweSupport {
    use RtpHeaderExtensionUri as Uri;

    let has_feedback = |type_, parameter| {
        parameters
            .codecs
            .iter()
            .any(|codec| codec.has_rtcp_feedback(type_, parameter))
    };

    BweSupport {
        transport_cc: mapping.id(Uri::TransportWideCcDraft01) != 0
            && has_feedback("transport-cc", None),
        remb: mapping.id(Uri::AbsSendTime) != 0 && has_feedback("goog-remb", None),
        // NOTE: It does not need any header extension, but browsers ignore it unless all the codecs have
        // it, including RTX.
        ccfb: !parameters.codecs.is_empty()
            && parameters
                .codecs
                .iter()
                .all(|codec| codec.has_rtcp_feedback("ack", Some("ccfb"))),
    }
}

/// Whether it is time to report about the streams of a Producer or Consumer.
pub(crate) fn is_rtcp_due(kind: MediaKind, last_sent_at_us: i64, now_us: i64) -> bool {
    let max_interval_us = match kind {
        MediaKind::Audio => MAX_AUDIO_RTCP_INTERVAL_US,
        MediaKind::Video => MAX_VIDEO_RTCP_INTERVAL_US,
    };

    (now_us - last_sent_at_us) * 115 / 100 >= max_interval_us
}
