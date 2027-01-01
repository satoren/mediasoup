//! Messages exchanged between a Worker and its owner.
//!
//! They are given as they are to owners written in Rust. Those that cannot take them, such as the Node
//! library, can turn them into JSON and back. Payloads (RTP, RTCP and data messages) are not part of
//! that JSON, see [`OwnerMessageBody::set_payload()`] and [`WorkerNotification::payload()`].

use crate::types::{
    ConsumerDump, ConsumerLayers, ConsumerScore, ConsumerTraceEventData, ConsumerTraceEventType,
    ConsumerType, DataConsumerDump, DataConsumerType, DataProducerDump, DataProducerType,
    DirectTransportDump, DtlsParameters, DtlsRole, DtlsState, IceParameters, IceState, MediaKind,
    PipeTransportDump, PlainTransportDump, ProducerDump, ProducerLayers, ProducerScore,
    ProducerTraceEventData, ProducerTraceEventType, ProducerType, ProducerVideoOrientation,
    RouterDump, RtcpParameters, RtpCodecParametersParametersValue, RtpCodecsEncodingsMapping,
    RtpCodecsEncodingsMappingCodec, RtpEncodingParameters, RtpHeaderExtensionParameters,
    SctpNegotiatedCapabilities, SctpState, SctpZeroChecksum, SrtpCryptoSuite, SrtpParameters,
    Stats, TransportProtocol, TransportTraceEventData, TransportTraceEventType, TransportTuple,
    WebRtcServerDump, WebRtcTransportDump, WorkerDump,
};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

#[cfg(test)]
mod typescript;

pub use crate::error::{Error, ErrorKind};

/// What the owner sends to a Worker.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnerMessage {
    /// Id of the entity it is for. It does not matter if it is for the Worker itself.
    pub handler_id: String,
    pub body: OwnerMessageBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OwnerMessageBody {
    /// It gets a [`WorkerMessage::Response`] with the same id.
    Request {
        id: u32,
        body: RequestBody,
    },
    Notification(OwnerNotification),
}

impl OwnerMessageBody {
    /// Sets the payload, which has no effect if the message has none.
    pub fn set_payload(&mut self, payload: Vec<u8>) {
        if let Self::Request {
            body: RequestBody::DataConsumerSend(DataConsumerSendRequest { data, .. }),
            ..
        }
        | Self::Notification(
            OwnerNotification::TransportSendRtcp { data }
            | OwnerNotification::ProducerSend { data }
            | OwnerNotification::DataProducerSend(DataProducerSendNotification { data, .. }),
        ) = self
        {
            *data = payload;
        }
    }
}

/// What a Worker sends to its owner.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkerMessage {
    Response {
        /// That of the request.
        id: u32,
        result: Result<ResponseData, Error>,
    },
    Notification {
        /// Id of the entity that sends it, or the PID if it is the Worker itself.
        handler_id: String,
        body: WorkerNotification,
    },
    /// Its first character tells the level: 'D' (debug), 'W' (warning), 'E' (error) or 'X' (dump).
    Log(String),
}

/// Requests are given along with their names, which are used in JSON and in error messages.
macro_rules! define_requests {
    ($($name:literal => $variant:ident $(($body:ty))?),+ $(,)?) => {
        /// Request sent to a Worker or to one of its entities.
        #[derive(Debug, Clone, PartialEq, Deserialize)]
        #[cfg_attr(test, derive(ts_rs::TS))]
        #[serde(tag = "method", content = "data")]
        pub enum RequestBody {
            $(
                #[serde(rename = $name)]
                $variant $(($body))?,
            )+
        }

        impl RequestBody {
            /// Name of the request, for logs and error messages.
            #[must_use]
            pub fn method(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $name,)+
                }
            }
        }
    };
}

define_requests! {
    "worker.dump" => WorkerDump,
    "worker.getResourceUsage" => WorkerGetResourceUsage,
    "worker.updateSettings" => WorkerUpdateSettings(WorkerUpdateSettingsRequest),
    "worker.createRouter" => WorkerCreateRouter(RouterIdRequest),
    "worker.closeRouter" => WorkerCloseRouter(RouterIdRequest),
    "worker.createWebRtcServer" => WorkerCreateWebRtcServer(WorkerCreateWebRtcServerRequest),
    "worker.closeWebRtcServer" => WorkerCloseWebRtcServer(WebRtcServerIdRequest),
    "webRtcServer.dump" => WebRtcServerDump,
    "router.dump" => RouterDump,
    "router.createWebRtcTransport" =>
        RouterCreateWebRtcTransport(Box<RouterCreateWebRtcTransportRequest>),
    "router.createPlainTransport" =>
        RouterCreatePlainTransport(Box<RouterCreatePlainTransportRequest>),
    "router.createPipeTransport" =>
        RouterCreatePipeTransport(Box<RouterCreatePipeTransportRequest>),
    "router.createDirectTransport" =>
        RouterCreateDirectTransport(Box<RouterCreateDirectTransportRequest>),
    "router.closeTransport" => RouterCloseTransport(TransportIdRequest),
    "router.createActiveSpeakerObserver" =>
        RouterCreateActiveSpeakerObserver(RouterCreateActiveSpeakerObserverRequest),
    "router.createAudioLevelObserver" =>
        RouterCreateAudioLevelObserver(RouterCreateAudioLevelObserverRequest),
    "router.closeRtpObserver" => RouterCloseRtpObserver(RtpObserverIdRequest),
    "transport.dump" => TransportDump,
    "transport.getStats" => TransportGetStats,
    "transport.setMaxIncomingBitrate" => TransportSetMaxIncomingBitrate(BitrateRequest),
    "transport.setMaxOutgoingBitrate" => TransportSetMaxOutgoingBitrate(BitrateRequest),
    "transport.setMinOutgoingBitrate" => TransportSetMinOutgoingBitrate(BitrateRequest),
    "transport.enableTraceEvent" =>
        TransportEnableTraceEvent(EnableTraceEventRequest<TransportTraceEventType>),
    "transport.produce" => TransportProduce(Box<TransportProduceRequest>),
    "transport.consume" => TransportConsume(Box<TransportConsumeRequest>),
    "transport.produceData" => TransportProduceData(Box<TransportProduceDataRequest>),
    "transport.consumeData" => TransportConsumeData(Box<TransportConsumeDataRequest>),
    "transport.closeProducer" => TransportCloseProducer(ProducerIdRequest),
    "transport.closeConsumer" => TransportCloseConsumer(ConsumerIdRequest),
    "transport.closeDataProducer" => TransportCloseDataProducer(DataProducerIdRequest),
    "transport.closeDataConsumer" => TransportCloseDataConsumer(DataConsumerIdRequest),
    "webRtcTransport.connect" => WebRtcTransportConnect(WebRtcTransportConnectRequest),
    "webRtcTransport.restartIce" => WebRtcTransportRestartIce,
    "plainTransport.connect" => PlainTransportConnect(PlainTransportConnectRequest),
    "pipeTransport.connect" => PipeTransportConnect(PipeTransportConnectRequest),
    "producer.dump" => ProducerDump,
    "producer.getStats" => ProducerGetStats,
    "producer.pause" => ProducerPause,
    "producer.resume" => ProducerResume,
    "producer.enableTraceEvent" =>
        ProducerEnableTraceEvent(EnableTraceEventRequest<ProducerTraceEventType>),
    "consumer.dump" => ConsumerDump,
    "consumer.getStats" => ConsumerGetStats,
    "consumer.pause" => ConsumerPause,
    "consumer.resume" => ConsumerResume,
    "consumer.setPreferredLayers" => ConsumerSetPreferredLayers(ConsumerLayers),
    "consumer.setPriority" => ConsumerSetPriority(ConsumerSetPriorityRequest),
    "consumer.requestKeyFrame" => ConsumerRequestKeyFrame,
    "consumer.enableTraceEvent" =>
        ConsumerEnableTraceEvent(EnableTraceEventRequest<ConsumerTraceEventType>),
    "dataProducer.dump" => DataProducerDump,
    "dataProducer.getStats" => DataProducerGetStats,
    "dataProducer.pause" => DataProducerPause,
    "dataProducer.resume" => DataProducerResume,
    "dataConsumer.dump" => DataConsumerDump,
    "dataConsumer.getStats" => DataConsumerGetStats,
    "dataConsumer.pause" => DataConsumerPause,
    "dataConsumer.resume" => DataConsumerResume,
    "dataConsumer.getBufferedAmount" => DataConsumerGetBufferedAmount,
    "dataConsumer.setBufferedAmountLowThreshold" =>
        DataConsumerSetBufferedAmountLowThreshold(DataConsumerSetBufferedAmountLowThresholdRequest),
    "dataConsumer.send" => DataConsumerSend(DataConsumerSendRequest),
    "dataConsumer.setSubchannels" => DataConsumerSetSubchannels(DataConsumerSetSubchannelsRequest),
    "dataConsumer.addSubchannel" => DataConsumerAddSubchannel(SubchannelRequest),
    "dataConsumer.removeSubchannel" => DataConsumerRemoveSubchannel(SubchannelRequest),
    "rtpObserver.pause" => RtpObserverPause,
    "rtpObserver.resume" => RtpObserverResume,
    "rtpObserver.addProducer" => RtpObserverAddProducer(ProducerIdRequest),
    "rtpObserver.removeProducer" => RtpObserverRemoveProducer(ProducerIdRequest),
}

/// Requests whose only argument is the id of an entity.
macro_rules! define_id_requests {
    ($($request:ident { $id:ident }),+ $(,)?) => {
        $(
            #[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
            #[cfg_attr(test, derive(ts_rs::TS))]
            #[serde(rename_all = "camelCase")]
            pub struct $request {
                pub $id: String,
            }
        )+
    };
}

define_id_requests! {
    RouterIdRequest { router_id },
    WebRtcServerIdRequest { web_rtc_server_id },
    TransportIdRequest { transport_id },
    RtpObserverIdRequest { rtp_observer_id },
    ProducerIdRequest { producer_id },
    ConsumerIdRequest { consumer_id },
    DataProducerIdRequest { data_producer_id },
    DataConsumerIdRequest { data_consumer_id },
}

/// Those that are not given do not change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct WorkerUpdateSettingsRequest {
    pub log_level: Option<String>,
    pub log_tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct WorkerCreateWebRtcServerRequest {
    pub web_rtc_server_id: String,
    pub listen_infos: Vec<ListenInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct ListenInfo {
    pub protocol: TransportProtocol,
    pub ip: String,
    pub announced_address: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub expose_internal_ip: bool,
    /// 0 means a random one of the port range.
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub port: u16,
    /// 0 in both of them means that of the settings of the Worker.
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub port_range: PortRange,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<typescript::Partial<SocketFlags>>", optional))]
    pub flags: SocketFlags,
    /// 0 means the default one of the system, as in the other size.
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub send_buffer_size: u32,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub recv_buffer_size: u32,
    #[serde(default = "ListenInfo::default_tcp_validation_timeout_ms")]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub tcp_validation_timeout_ms: u32,
}

impl ListenInfo {
    #[must_use]
    pub fn default_tcp_validation_timeout_ms() -> u32 {
        10_000
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PortRange {
    pub min: u16,
    pub max: u16,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase", default)]
pub struct SocketFlags {
    pub ipv6_only: bool,
    pub udp_reuse_port: bool,
}

/// What all kinds of Transports have in common.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase", default)]
pub struct TransportOptions {
    pub enable_bwe: bool,
    pub initial_available_outgoing_bitrate: Option<u64>,
    pub max_incoming_bitrate: Option<u64>,
    pub max_outgoing_bitrate: Option<u64>,
    pub min_outgoing_bitrate: Option<u64>,
    /// Send RTP packets marked as ECT(1), for L4S.
    pub enable_l4s: bool,
    pub enable_sctp: bool,
    pub max_send_message_size: u32,
    pub max_receive_message_size: u32,
    pub sctp_send_buffer_size: u32,
    pub sctp_per_stream_send_queue_limit: u32,
    pub sctp_max_receiver_window_buffer_size: u32,
    pub sctp_default_stream_buffered_amount_low_threshold: u32,
    pub sctp_zero_checksum: SctpZeroChecksum,
    pub is_data_channel: bool,
}

impl Default for TransportOptions {
    fn default() -> Self {
        Self {
            enable_bwe: true,
            initial_available_outgoing_bitrate: None,
            max_incoming_bitrate: None,
            max_outgoing_bitrate: None,
            min_outgoing_bitrate: None,
            enable_l4s: false,
            enable_sctp: false,
            max_send_message_size: 0,
            max_receive_message_size: 0,
            sctp_send_buffer_size: 0,
            sctp_per_stream_send_queue_limit: 0,
            sctp_max_receiver_window_buffer_size: 0,
            sctp_default_stream_buffered_amount_low_threshold: 0,
            sctp_zero_checksum: SctpZeroChecksum::None,
            is_data_channel: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RouterCreateWebRtcTransportRequest {
    pub transport_id: String,
    #[cfg_attr(test, ts(as = "typescript::Partial<TransportOptions>"))]
    pub base: TransportOptions,
    pub listen: WebRtcTransportListen,
    /// The following ones only apply if it listens in a WebRtcServer.
    pub enable_udp: bool,
    pub enable_tcp: bool,
    pub prefer_udp: bool,
    pub prefer_tcp: bool,
    /// In seconds. 0 disables it.
    pub ice_consent_timeout: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum WebRtcTransportListen {
    Individual { listen_infos: Vec<ListenInfo> },
    Server { web_rtc_server_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct RouterCreatePlainTransportRequest {
    pub transport_id: String,
    #[cfg_attr(test, ts(as = "typescript::Partial<TransportOptions>"))]
    pub base: TransportOptions,
    pub listen_info: ListenInfo,
    pub rtcp_listen_info: Option<ListenInfo>,
    pub comedia: bool,
    pub enable_srtp: bool,
    /// It must be given if SRTP is enabled.
    pub srtp_crypto_suite: Option<SrtpCryptoSuite>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RouterCreatePipeTransportRequest {
    pub transport_id: String,
    #[cfg_attr(test, ts(as = "typescript::Partial<TransportOptions>"))]
    pub base: TransportOptions,
    pub listen_info: ListenInfo,
    pub enable_rtx: bool,
    pub enable_srtp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RouterCreateDirectTransportRequest {
    pub transport_id: String,
    #[cfg_attr(test, ts(as = "typescript::Partial<TransportOptions>"))]
    pub base: TransportOptions,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RouterCreateActiveSpeakerObserverRequest {
    pub rtp_observer_id: String,
    /// In milliseconds.
    pub interval: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RouterCreateAudioLevelObserverRequest {
    pub rtp_observer_id: String,
    pub max_entries: u16,
    pub threshold: i8,
    /// In milliseconds.
    pub interval: u16,
}

/// In bits per second. 0 removes the limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BitrateRequest {
    pub bitrate: u64,
}

/// The given types replace the enabled ones.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EnableTraceEventRequest<T> {
    pub events: Vec<T>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct TransportProduceRequest {
    pub producer_id: String,
    pub kind: MediaKind,
    pub rtp_parameters: RtpParameters,
    pub rtp_mapping: RtpCodecsEncodingsMapping,
    pub paused: bool,
    /// In milliseconds. Its default value depends on the type of the Producer.
    pub key_frame_request_delay: Option<u32>,
    pub enable_mediasoup_packet_id_header_extension: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct TransportConsumeRequest {
    pub consumer_id: String,
    pub producer_id: String,
    pub kind: MediaKind,
    pub rtp_parameters: RtpParameters,
    pub r#type: ConsumerType,
    pub consumable_rtp_encodings: Vec<RtpEncodingParameters>,
    pub paused: bool,
    pub preferred_layers: Option<ConsumerLayers>,
    pub ignore_dtx: bool,
    /// Payload types of the Router that are not the ones of the RTP parameters.
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub codecs_mapping: Vec<RtpCodecsEncodingsMappingCodec>,
}

/// NOTE: Unlike [`crate::types::RtpParameters`] it can have codecs that are not supported, which the
/// Worker rejects, and it keeps the order of the parameters of the codecs.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct RtpParameters {
    pub mid: Option<String>,
    pub codecs: Vec<RtpCodecParameters>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub header_extensions: Vec<RtpHeaderExtensionParameters>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub encodings: Vec<RtpEncodingParameters>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub rtcp: RtcpParameters,
    pub msid: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct RtpCodecParameters {
    pub mime_type: String,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub channels: Option<u8>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub parameters: KeyValueParameters,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub rtcp_feedback: Vec<RtcpFeedback>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
pub struct RtcpFeedback {
    pub r#type: String,
    pub parameter: Option<String>,
}

/// Parameters of a codec in the order in which they were given, which is the one that they have in the
/// `sdpFmtpLine` stat.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(type = "Record<string, RtpCodecParametersParametersValue>"))]
pub struct KeyValueParameters(pub Vec<(String, RtpCodecParametersParametersValue)>);

impl<'de> Deserialize<'de> for KeyValueParameters {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;

        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = KeyValueParameters;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();

                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }

                Ok(KeyValueParameters(entries))
            }
        }

        deserializer.deserialize_map(EntriesVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct TransportProduceDataRequest {
    pub data_producer_id: String,
    pub r#type: DataProducerType,
    /// It must be given if the type is SCTP.
    pub sctp_stream_parameters: Option<SctpStreamParameters>,
    pub label: String,
    pub protocol: String,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct TransportConsumeDataRequest {
    pub data_consumer_id: String,
    pub data_producer_id: String,
    pub r#type: DataConsumerType,
    /// It must be given if the type is SCTP.
    pub sctp_stream_parameters: Option<SctpStreamParameters>,
    pub label: String,
    pub protocol: String,
    pub paused: bool,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub subchannels: Vec<u16>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable, rename = "SctpStreamParametersRequest"))]
#[serde(rename_all = "camelCase")]
pub struct SctpStreamParameters {
    pub stream_id: u16,
    /// It depends on the other ones if it is not given.
    pub ordered: Option<bool>,
    /// In milliseconds.
    pub max_packet_life_time: Option<u16>,
    pub max_retransmits: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct WebRtcTransportConnectRequest {
    pub dtls_parameters: DtlsParameters,
}

/// Which ones must be given depends on how the PlainTransport was created.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct PlainTransportConnectRequest {
    pub ip: Option<String>,
    pub port: Option<u16>,
    pub rtcp_port: Option<u16>,
    pub srtp_parameters: Option<SrtpParameters>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct PipeTransportConnectRequest {
    pub ip: String,
    pub port: u16,
    /// It must be given if SRTP is enabled.
    pub srtp_parameters: Option<SrtpParameters>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ConsumerSetPriorityRequest {
    pub priority: u8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DataConsumerSetBufferedAmountLowThresholdRequest {
    pub threshold: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DataConsumerSendRequest {
    pub ppid: u32,
    #[serde(skip)]
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DataConsumerSetSubchannelsRequest {
    pub subchannels: Vec<u16>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SubchannelRequest {
    pub subchannel: u16,
}

/// Notification sent to a Worker or to one of its entities.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "event", content = "data")]
pub enum OwnerNotification {
    #[serde(rename = "worker.close")]
    WorkerClose,
    #[serde(rename = "transport.sendRtcp")]
    TransportSendRtcp {
        #[serde(skip)]
        data: Vec<u8>,
    },
    #[serde(rename = "producer.send")]
    ProducerSend {
        #[serde(skip)]
        data: Vec<u8>,
    },
    #[serde(rename = "dataProducer.send")]
    DataProducerSend(DataProducerSendNotification),
}

impl OwnerNotification {
    /// Name of the notification, for logs.
    #[must_use]
    pub fn event(&self) -> &'static str {
        match self {
            Self::WorkerClose => "worker.close",
            Self::TransportSendRtcp { .. } => "transport.sendRtcp",
            Self::ProducerSend { .. } => "producer.send",
            Self::DataProducerSend(_) => "dataProducer.send",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields = nullable))]
#[serde(rename_all = "camelCase")]
pub struct DataProducerSendNotification {
    pub ppid: u32,
    #[serde(skip)]
    pub data: Vec<u8>,
    /// If given, only DataConsumers with any of them receive the message.
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<_>", optional))]
    pub subchannels: Vec<u16>,
    /// If given, only DataConsumers with it receive the message.
    pub required_subchannel: Option<u16>,
    /// If given, DataConsumers with it do not receive the message.
    pub ignored_subchannel: Option<u16>,
}

/// What a successful request gets.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(untagged, rename_all_fields = "camelCase")]
pub enum ResponseData {
    Empty,
    WorkerDump(Box<WorkerDump>),
    WorkerResourceUsage(Box<WorkerResourceUsage>),
    WebRtcServerDump(Box<WebRtcServerDump>),
    RouterDump(Box<RouterDump>),
    WebRtcTransportDump(Box<WebRtcTransportDump>),
    PlainTransportDump(Box<PlainTransportDump>),
    PipeTransportDump(Box<PipeTransportDump>),
    DirectTransportDump(Box<DirectTransportDump>),
    ProducerDump(Box<ProducerDump>),
    ConsumerDump(Box<ConsumerDump>),
    DataProducerDump(Box<DataProducerDump>),
    DataConsumerDump(Box<DataConsumerDump>),
    Stats(Vec<Stats>),
    TransportProduce {
        r#type: ProducerType,
        /// `None` if it is audio.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        wanted_layers: Option<ProducerLayers>,
    },
    TransportConsume(TransportConsumeResponse),
    WebRtcTransportConnect {
        dtls_local_role: DtlsRole,
    },
    WebRtcTransportRestartIce(IceParameters),
    PlainTransportConnect(Box<PlainTransportConnectResponse>),
    PipeTransportConnect {
        tuple: TransportTuple,
    },
    /// Those in use, if it has layers.
    ConsumerPreferredLayers(Option<ConsumerLayers>),
    ConsumerPriority(u8),
    DataConsumerBufferedAmount(u32),
    DataConsumerSubchannels(Vec<u16>),
}

/// Same fields as `rusage` in Unix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct WorkerResourceUsage {
    pub ru_utime: u64,
    pub ru_stime: u64,
    pub ru_maxrss: u64,
    pub ru_ixrss: u64,
    pub ru_idrss: u64,
    pub ru_isrss: u64,
    pub ru_minflt: u64,
    pub ru_majflt: u64,
    pub ru_nswap: u64,
    pub ru_inblock: u64,
    pub ru_oublock: u64,
    pub ru_msgsnd: u64,
    pub ru_msgrcv: u64,
    pub ru_nsignals: u64,
    pub ru_nvcsw: u64,
    pub ru_nivcsw: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "camelCase")]
pub struct TransportConsumeResponse {
    pub paused: bool,
    pub producer_paused: bool,
    pub score: ConsumerScore,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_layers: Option<ConsumerLayers>,
}

/// The tuples are only given if they are already known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "camelCase")]
pub struct PlainTransportConnectResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tuple: Option<TransportTuple>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtcp_tuple: Option<TransportTuple>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub srtp_parameters: Option<SrtpParameters>,
}

/// Notification sent by a Worker or by one of its entities.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "event", content = "data", rename_all_fields = "camelCase")]
pub enum WorkerNotification {
    #[serde(rename = "worker.running")]
    WorkerRunning,
    #[serde(rename = "transport.sctpStateChange")]
    TransportSctpStateChange { sctp_state: SctpState },
    #[serde(rename = "transport.sctpNegotiatedCapabilities")]
    TransportSctpNegotiatedCapabilities {
        negotiated_capabilities: SctpNegotiatedCapabilities,
    },
    #[serde(rename = "transport.trace")]
    TransportTrace(Box<TransportTraceEventData>),
    #[serde(rename = "webRtcTransport.iceSelectedTupleChange")]
    WebRtcTransportIceSelectedTupleChange { tuple: TransportTuple },
    #[serde(rename = "webRtcTransport.iceStateChange")]
    WebRtcTransportIceStateChange { ice_state: IceState },
    #[serde(rename = "webRtcTransport.dtlsStateChange")]
    WebRtcTransportDtlsStateChange {
        dtls_state: DtlsState,
        /// In PEM format, once connected.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        remote_cert: Option<String>,
    },
    #[serde(rename = "plainTransport.tuple")]
    PlainTransportTuple { tuple: TransportTuple },
    #[serde(rename = "plainTransport.rtcpTuple")]
    PlainTransportRtcpTuple { tuple: TransportTuple },
    #[serde(rename = "directTransport.rtcp")]
    DirectTransportRtcp {
        #[serde(skip)]
        data: Vec<u8>,
    },
    #[serde(rename = "activeSpeakerObserver.dominantSpeaker")]
    ActiveSpeakerObserverDominantSpeaker { producer_id: String },
    /// Sorted by volume.
    #[serde(rename = "audioLevelObserver.volumes")]
    AudioLevelObserverVolumes { volumes: Vec<AudioLevelVolume> },
    #[serde(rename = "audioLevelObserver.silence")]
    AudioLevelObserverSilence,
    #[serde(rename = "producer.score")]
    ProducerScore { scores: Vec<ProducerScore> },
    #[serde(rename = "producer.videoOrientationChange")]
    ProducerVideoOrientationChange(ProducerVideoOrientation),
    #[serde(rename = "producer.wantedLayersChange")]
    ProducerWantedLayersChange {
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        layers: Option<ProducerLayers>,
    },
    #[serde(rename = "producer.trace")]
    ProducerTrace(Box<ProducerTraceEventData>),
    #[serde(rename = "consumer.producerPause")]
    ConsumerProducerPause,
    #[serde(rename = "consumer.producerResume")]
    ConsumerProducerResume,
    #[serde(rename = "consumer.producerClose")]
    ConsumerProducerClose,
    #[serde(rename = "consumer.layersChange")]
    ConsumerLayersChange {
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        layers: Option<ConsumerLayers>,
    },
    #[serde(rename = "consumer.score")]
    ConsumerScore(ConsumerScore),
    #[serde(rename = "consumer.trace")]
    ConsumerTrace(Box<ConsumerTraceEventData>),
    #[serde(rename = "consumer.rtp")]
    ConsumerRtp {
        #[serde(skip)]
        data: Vec<u8>,
    },
    /// The remote endpoint closed the data channel.
    #[serde(rename = "dataProducer.remoteClose")]
    DataProducerRemoteClose,
    #[serde(rename = "dataConsumer.bufferedAmountLow")]
    DataConsumerBufferedAmountLow { buffered_amount: u32 },
    #[serde(rename = "dataConsumer.sctpSendBufferFull")]
    DataConsumerSctpSendBufferFull,
    #[serde(rename = "dataConsumer.dataProducerPause")]
    DataConsumerDataProducerPause,
    #[serde(rename = "dataConsumer.dataProducerResume")]
    DataConsumerDataProducerResume,
    #[serde(rename = "dataConsumer.dataProducerClose")]
    DataConsumerDataProducerClose,
    /// The remote endpoint closed the data channel.
    #[serde(rename = "dataConsumer.remoteClose")]
    DataConsumerRemoteClose,
    #[serde(rename = "dataConsumer.message")]
    DataConsumerMessage {
        ppid: u32,
        #[serde(skip)]
        data: Vec<u8>,
    },
}

impl WorkerNotification {
    /// Only for those that carry RTP, RTCP or a data message.
    #[must_use]
    pub fn payload(&self) -> Option<&[u8]> {
        match self {
            Self::DirectTransportRtcp { data }
            | Self::ConsumerRtp { data }
            | Self::DataConsumerMessage { data, .. } => Some(data),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AudioLevelVolume {
    pub producer_id: String,
    pub volume: i8,
}
