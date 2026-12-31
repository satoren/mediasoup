//! WebRtcTransport types.

use crate::types::dtls_types::{DtlsParameters, DtlsState};
use crate::types::ice_types::{IceCandidate, IceParameters, IceRole, IceState};
use crate::types::sctp_types::SctpZeroChecksum;
use crate::types::transport_types::{TransportBaseDump, TransportListenInfo, TransportTuple};
use crate::types::webrtc_server_types::WebRtcServerId;
use crate::types::AppData;
use serde::{Deserialize, Serialize};
use std::ops::Deref;
use thiserror::Error;

/// Struct that protects an invariant of having non-empty list of listen infos.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct WebRtcTransportListenInfos(Vec<TransportListenInfo>);

impl WebRtcTransportListenInfos {
    /// Create WebRtcTransport listen infos with given info populated initially.
    #[must_use]
    pub fn new(listen_info: TransportListenInfo) -> Self {
        Self(vec![listen_info])
    }

    /// Insert another listen info.
    #[must_use]
    pub fn insert(mut self, listen_info: TransportListenInfo) -> Self {
        self.0.push(listen_info);
        self
    }
}

impl Deref for WebRtcTransportListenInfos {
    type Target = Vec<TransportListenInfo>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Empty list of listen infos provided, should have at least one element.
#[derive(Error, Debug, Eq, PartialEq)]
#[error("Empty list of listen infos provided, should have at least one element")]
pub struct WebRtcTransportListenInfosEmptyError;

impl TryFrom<Vec<TransportListenInfo>> for WebRtcTransportListenInfos {
    type Error = WebRtcTransportListenInfosEmptyError;

    fn try_from(listen_infos: Vec<TransportListenInfo>) -> Result<Self, Self::Error> {
        if listen_infos.is_empty() {
            Err(WebRtcTransportListenInfosEmptyError)
        } else {
            Ok(Self(listen_infos))
        }
    }
}

/// WebRtcTransport options.
///
/// # Notes on usage
/// * `initial_available_outgoing_bitrate` is just applied when the consumer endpoint supports REMB,
///   Transport-CC or congestion control feedback (RFC 8888).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WebRtcTransportOptions {
    /// How WebRtcTransport should listen on interfaces.
    pub listen: WebRtcTransportListen,
    /// Listen in UDP.
    /// Default true.
    pub enable_udp: bool,
    /// Listen in TCP.
    /// Default true if a WebRtcServer is given, false otherwise.
    pub enable_tcp: bool,
    /// Prefer UDP.
    /// Default false.
    pub prefer_udp: bool,
    /// Prefer TCP.
    /// Default false.
    pub prefer_tcp: bool,
    /// ICE consent timeout (in seconds). If 0 it is disabled.
    /// Default 30.
    pub ice_consent_timeout: u8,
    /// Estimate the bandwidth of the transport link, as far as the negotiated RTP parameters allow
    /// it.
    /// Default true.
    pub enable_bwe: bool,
    /// Initial available outgoing bitrate (in bps).
    /// Default 600000.
    pub initial_available_outgoing_bitrate: Option<u64>,
    /// Maximum incoming bitrate (in bps). Unset by default, meaning no limit.
    pub max_incoming_bitrate: Option<u64>,
    /// Maximum outgoing bitrate (in bps). Unset by default, meaning no limit.
    pub max_outgoing_bitrate: Option<u64>,
    /// Minimum outgoing bitrate (in bps). Unset by default, meaning no limit.
    pub min_outgoing_bitrate: Option<u64>,
    /// Send RTP packets marked as ECT(1), so that the routers that support L4S (RFC 9330) tell about
    /// congestion before delay and losses appear. It is only used in UDP, with Consumers whose
    /// endpoint supports congestion control feedback (RFC 8888), and as long as the path preserves
    /// the marks.
    ///
    /// Packets of video are paced instead of being sent as they arrive, since otherwise such routers
    /// would mark each burst. So they may be delayed for some tens of milliseconds. It has no effect in
    /// macOS nor Windows.
    /// Default false.
    pub enable_l4s: bool,
    /// Create a SCTP association.
    /// Default false.
    pub enable_sctp: bool,
    /// Maximum allowed size for SCTP messages sent by DataConsumers (in bytes).
    /// Default 262_144.
    pub max_send_message_size: u32,
    /// Maximum allowed size for SCTP messages received by DataProducers (in bytes).
    /// Default 262_144.
    pub max_receive_message_size: u32,
    /// Maximum SCTP send buffer used by DataConsumers (in bytes).
    /// Default 2_000_000. It must be greater than 0.
    pub sctp_send_buffer_size: u32,
    /// Per stream send queue size limit. Similar to `sctp_send_buffer_size`, but
    /// limiting the size of individual streams.
    /// Default 2_000_000. It must be greater than 0.
    pub sctp_per_stream_send_queue_limit: u32,
    /// Maximum received window buffer size (in bytes). This should be a bit larger
    /// than the largest sized message you want to be able to receive.
    /// Default 5_242_880. Minimum 65_536.
    pub sctp_max_receiver_window_buffer_size: u32,
    /// SCTP default stream buffered amount low threshold (in bytes). When the
    /// buffered amount of a DataConsumer stream drops to or below this value, the
    /// buffered amount low event is emitted. It can be overridden per DataConsumer
    /// via RegularDataConsumer::set_buffered_amount_low_threshold().
    /// Default 1024. It must be lower than `sctp_per_stream_send_queue_limit`.
    pub sctp_default_stream_buffered_amount_low_threshold: u32,
    /// SCTP Zero Checksum (RFC 9653) alternate error detection method to announce.
    /// Default `SctpZeroChecksum::SctpOverDtls`.
    pub sctp_zero_checksum: SctpZeroChecksum,
    /// Custom application data.
    pub app_data: AppData,
}

impl WebRtcTransportOptions {
    /// Create WebRtcTransport options with given listen infos.
    #[must_use]
    pub fn new(listen_infos: WebRtcTransportListenInfos) -> Self {
        Self {
            listen: WebRtcTransportListen::Individual { listen_infos },
            enable_udp: true,
            enable_tcp: false,
            prefer_udp: false,
            prefer_tcp: false,
            ice_consent_timeout: 30,
            enable_bwe: true,
            initial_available_outgoing_bitrate: None,
            max_incoming_bitrate: None,
            max_outgoing_bitrate: None,
            min_outgoing_bitrate: None,
            enable_l4s: false,
            enable_sctp: false,
            max_send_message_size: 262_144,
            max_receive_message_size: 262_144,
            sctp_send_buffer_size: 2_000_000,
            sctp_per_stream_send_queue_limit: 2_000_000,
            sctp_max_receiver_window_buffer_size: 5_242_880,
            sctp_default_stream_buffered_amount_low_threshold: 1024,
            sctp_zero_checksum: SctpZeroChecksum::SctpOverDtls,
            app_data: AppData::default(),
        }
    }

    /// Create WebRtcTransport options with given WebRtcServer id.
    #[must_use]
    pub fn new_with_server(webrtc_server_id: WebRtcServerId) -> Self {
        Self {
            listen: WebRtcTransportListen::Server { webrtc_server_id },
            enable_udp: true,
            enable_tcp: true,
            prefer_udp: false,
            prefer_tcp: false,
            ice_consent_timeout: 30,
            enable_bwe: true,
            initial_available_outgoing_bitrate: None,
            max_incoming_bitrate: None,
            max_outgoing_bitrate: None,
            min_outgoing_bitrate: None,
            enable_l4s: false,
            enable_sctp: false,
            max_send_message_size: 262_144,
            max_receive_message_size: 262_144,
            sctp_send_buffer_size: 2_000_000,
            sctp_per_stream_send_queue_limit: 2_000_000,
            sctp_max_receiver_window_buffer_size: 5_242_880,
            sctp_default_stream_buffered_amount_low_threshold: 1024,
            sctp_zero_checksum: SctpZeroChecksum::SctpOverDtls,
            app_data: AppData::default(),
        }
    }
}

/// How WebRtcTransport should listen on interfaces.
///
/// # Notes on usage
/// * Do not use "0.0.0.0" into `listen_infos`. Values in `listen_infos` must be specific bindable IPs
///   on the host.
/// * If you use "0.0.0.0" or "::" into `listen_infos`, then you need to also provide
///   `announced_address` in the corresponding entry in `listen_infos`.
#[derive(Debug, Clone)]
pub enum WebRtcTransportListen {
    /// Listen on individual protocol/IP/port combinations specific to this transport.
    Individual {
        /// Listening infos in order of preference (first one is the preferred one).
        listen_infos: WebRtcTransportListenInfos,
    },
    /// Share a WebRtcServer with other transports within the same worker.
    Server {
        /// Id of the WebRtcServer to use. It must belong to the same worker as the router.
        webrtc_server_id: WebRtcServerId,
    },
}

/// Remote parameters for WebRtcTransport.
#[derive(Debug, Clone, PartialOrd, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebRtcTransportRemoteParameters {
    /// Remote DTLS parameters.
    pub dtls_parameters: DtlsParameters,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "camelCase")]
#[doc(hidden)]
pub struct WebRtcTransportDump {
    #[serde(flatten)]
    pub base: TransportBaseDump,
    pub ice_role: IceRole,
    pub ice_parameters: IceParameters,
    pub ice_candidates: Vec<IceCandidate>,
    pub ice_state: IceState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ice_selected_tuple: Option<TransportTuple>,
    pub dtls_parameters: DtlsParameters,
    pub dtls_state: DtlsState,
}
