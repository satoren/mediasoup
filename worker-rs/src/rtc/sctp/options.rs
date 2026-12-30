//! Options of the association and of the messages to be sent.

use crate::rtc::consts::OUTGOING_SCTP_PACKET_MAX_SIZE;
use crate::rtc::sctp::types::ZeroChecksumMethod;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SctpOptions {
    pub(crate) source_port: u16,
    pub(crate) destination_port: u16,
    pub(crate) announced_max_outbound_streams: u16,
    pub(crate) announced_max_inbound_streams: u16,
    /// Maximum size of a SCTP packet, without any overhead of DTLS, TURN, UDP or IP headers.
    pub(crate) mtu: usize,
    /// Messages with a payload bigger than this plus `max_message_overhead` cannot be sent.
    pub(crate) max_send_message_size: usize,
    /// No more messages can be queued once this amount of data is waiting to be sent.
    pub(crate) max_send_buffer_size: usize,
    /// Same as `max_send_buffer_size` but for each stream.
    pub(crate) per_stream_send_queue_limit: usize,
    /// Messages received with a payload bigger than this plus `max_message_overhead` are dropped.
    pub(crate) max_receive_message_size: usize,
    /// Bytes that the layer above SCTP prepends to the messages, which do not count against the
    /// announced maximum message sizes.
    pub(crate) max_message_overhead: usize,
    /// Maximum amount of received data that is buffered. It is raised if it cannot hold a message
    /// of the maximum size.
    pub(crate) max_receiver_window_buffer_size: usize,
    pub(crate) default_stream_buffered_amount_low_threshold: usize,
    pub(crate) total_buffered_amount_low_threshold: usize,
    /// See <https://www.w3.org/TR/webrtc-priority/> sections 4.2 and 4.3.
    pub(crate) default_stream_priority: u16,
    /// Bigger measured RTTs are discarded.
    pub(crate) max_rtt_us: i64,
    pub(crate) initial_rto_us: i64,
    pub(crate) min_rto_us: i64,
    pub(crate) max_rto_us: i64,
    pub(crate) t1_init_timeout_us: i64,
    pub(crate) t1_cookie_timeout_us: i64,
    pub(crate) t2_shutdown_timeout_us: i64,
    /// Maximum duration of the timers with exponential backoff, if any.
    pub(crate) timer_max_backoff_timeout_us: Option<i64>,
    /// Heartbeats are sent on idle associations. Zero disables them.
    pub(crate) heartbeat_interval_us: i64,
    /// Received data is acknowledged after the smallest of RTO / 2 and this.
    pub(crate) delayed_ack_max_timeout_us: i64,
    /// Minimum RTT variance. If smaller than the delayed ack timeout of the peer there may be
    /// unnecessary retransmissions.
    pub(crate) min_rtt_variance_us: i64,
    pub(crate) initial_cwnd_mtus: usize,
    /// Minimum congestion window when packet loss is detected by SACK.
    pub(crate) min_cwnd_mtus: usize,
    /// If the congestion window is below this, data is sent with the I (immediate SACK) bit set.
    pub(crate) immediate_sack_under_cwnd_mtus: usize,
    /// Number of packets that may be sent at once.
    pub(crate) max_burst: usize,
    /// `None` means no limit.
    pub(crate) max_retransmissions: Option<u16>,
    /// `None` means no limit.
    pub(crate) max_init_retransmissions: Option<u16>,
    /// RFC 3758.
    pub(crate) enable_partial_reliability: bool,
    /// Stream schedulers and I-DATA chunks, RFC 8260.
    pub(crate) enable_message_interleaving: bool,
    /// Whether the RTO is added to the heartbeat interval.
    pub(crate) heartbeat_interval_include_rtt: bool,
    /// RFC 9653. It is only used if both peers announce the same method.
    pub(crate) zero_checksum_method: ZeroChecksumMethod,
    /// Whether received State Cookies must carry a valid MAC and not be stale. It must be enabled
    /// unless DTLS protects the SCTP traffic, see RFC 9260 sections 5.1.3 and 5.1.4.
    pub(crate) require_authenticated_cookie: bool,
}

impl Default for SctpOptions {
    fn default() -> Self {
        Self {
            source_port: 5000,
            destination_port: 5000,
            announced_max_outbound_streams: u16::MAX,
            announced_max_inbound_streams: u16::MAX,
            mtu: OUTGOING_SCTP_PACKET_MAX_SIZE,
            max_send_message_size: 256 * 1024,
            max_send_buffer_size: 2_000_000,
            per_stream_send_queue_limit: 2_000_000,
            max_receive_message_size: 256 * 1024,
            max_message_overhead: 0,
            max_receiver_window_buffer_size: 5 * 1024 * 1024,
            default_stream_buffered_amount_low_threshold: 0,
            total_buffered_amount_low_threshold: 1_800_000,
            default_stream_priority: 256,
            max_rtt_us: 60_000_000,
            initial_rto_us: 500_000,
            min_rto_us: 400_000,
            max_rto_us: 60_000_000,
            t1_init_timeout_us: 1_000_000,
            t1_cookie_timeout_us: 1_000_000,
            t2_shutdown_timeout_us: 1_000_000,
            timer_max_backoff_timeout_us: None,
            heartbeat_interval_us: 30_000_000,
            delayed_ack_max_timeout_us: 200_000,
            min_rtt_variance_us: 220_000,
            initial_cwnd_mtus: 10,
            min_cwnd_mtus: 4,
            immediate_sack_under_cwnd_mtus: 10,
            max_burst: 4,
            max_retransmissions: Some(10),
            max_init_retransmissions: Some(8),
            enable_partial_reliability: true,
            enable_message_interleaving: true,
            heartbeat_interval_include_rtt: true,
            zero_checksum_method: ZeroChecksumMethod::None,
            require_authenticated_cookie: false,
        }
    }
}

impl SctpOptions {
    /// Chunks are padded, so the length of the packets is always multiple of 4.
    pub(crate) fn max_packet_len(&self) -> usize {
        self.mtu / 4 * 4
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SendMessageOptions {
    pub(crate) unordered: bool,
    /// The message is discarded if not delivered in this time. It needs that the peer supports
    /// partial reliability.
    pub(crate) lifetime_us: Option<i64>,
    /// It needs that the peer supports partial reliability.
    pub(crate) max_retransmissions: Option<u16>,
    /// If given, the association reports the lifecycle events of the message with this id.
    pub(crate) lifecycle_id: Option<u64>,
}
