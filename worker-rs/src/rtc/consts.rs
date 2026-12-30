//! Constants shared by several modules.

pub(crate) const IPV4_HEADER_SIZE: usize = 20;
pub(crate) const IPV6_HEADER_SIZE: usize = 40;
pub(crate) const UDP_HEADER_SIZE: usize = 8;
pub(crate) const TCP_HEADER_SIZE: usize = 20;
/// Length that prefixes every packet sent over TCP, as in RFC 4571.
pub(crate) const TCP_FRAMING_SIZE: usize = 2;
pub(crate) const INCOMING_RTP_PACKET_MAX_SIZE: usize = 2048;
pub(crate) const OUTGOING_RTP_PACKET_MAX_SIZE: usize = 2048;
/// Original sequence number that a RTX packet carries.
pub(crate) const RTX_OVERHEAD: usize = 2;
/// Maximum length of the authentication tag of a SRTP packet.
pub(crate) const SRTP_MAX_OVERHEAD: usize = 16;
pub(crate) const INCOMING_RTCP_PACKET_MAX_SIZE: usize = 2048;
pub(crate) const OUTGOING_RTCP_PACKET_MAX_SIZE: usize = 1200;
pub(crate) const OUTGOING_DTLS_PACKET_MAX_SIZE: usize = 1200;
pub(crate) const MID_RTP_EXTENSION_MAX_LENGTH: usize = 8;
pub(crate) const MAX_AUDIO_RTCP_INTERVAL_US: i64 = 1_000_000;
pub(crate) const MAX_VIDEO_RTCP_INTERVAL_US: i64 = 1_000_000;
pub(crate) const RTCP_REPORT_BLOCK_TIMEOUT_US: i64 = 8_000_000;
pub(crate) const MAX_NUMBER_OF_RTCP_RECEIVER_REFERENCE_TIMES: usize = 300;
pub(crate) const MAX_RTCP_DELAY_SINCE_LAST_RECEIVER_REPORT_SUB_BLOCKS: usize = 50;
pub(crate) const BWE_PROBE_RTP_SSRC: u32 = 1234;
pub(crate) const BWE_PROBE_RTP_PAYLOAD_TYPE: u8 = 127;
pub(crate) const BWE_PROBE_RTP_MID: &str = "probator";
pub(crate) const BWE_PROBE_RTP_CNAME: &str = "probator";
pub(crate) const BWE_PROBE_RTP_CLOCK_RATE: u32 = 90000;
pub(crate) const BWE_MIN_BITRATE: i64 = 5000;
pub(crate) const BWE_MAX_BITRATE: i64 = 1_000_000_000;
pub(crate) const OUTGOING_SCTP_PACKET_MAX_SIZE: usize = 1191;
pub(crate) const SCTP_RECEIVER_WINDOW_BUFFER_MIN_SIZE: usize = 65536;
