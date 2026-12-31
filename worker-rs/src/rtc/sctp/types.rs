//! Types exposed by the association.

use crate::error::{ms_new_type_error, Result};
use crate::protocol;
use crate::types::{SctpState, SctpZeroChecksum};
use std::borrow::Cow;

const MS_CLASS: &str = "RTC::SCTP::Types";

/// Publicly exposed state of the association.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssociationState {
    /// Once it changes it never becomes `New` again.
    New,
    Closed,
    Connecting,
    Connected,
    ShuttingDown,
}

impl AssociationState {
    pub(crate) fn dump(self) -> SctpState {
        // NOTE: There is never a permanent `Failed` state.
        match self {
            Self::New => SctpState::New,
            Self::Connecting => SctpState::Connecting,
            Self::Connected => SctpState::Connected,
            Self::ShuttingDown | Self::Closed => SctpState::Closed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    /// No error, used when the association is closed on purpose.
    Success,
    TooManyRetries,
    /// Something that needs an association was received without having it.
    NotConnected,
    ParseFailed,
    WrongSequence,
    /// The peer sent an ERROR or ABORT chunk.
    PeerReported,
    ProtocolViolation,
    ResourceExhaustion,
}

/// SCTP implementation of the peer, told by the first bytes of its State Cookie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SctpImplementation {
    #[default]
    Unknown,
    Mediasoup,
    Dcsctp,
    Usrsctp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResetStreamsStatus {
    NotConnected,
    Performed,
    /// The peer does not support it.
    NotSupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendMessageStatus {
    /// The message was queued.
    Success,
    ErrorMessageEmpty,
    ErrorMessageTooLarge,
    /// The send queue is full.
    ErrorResourceExhaustion,
    ErrorShuttingDown,
}

/// Alternate Error Detection Method for Zero Checksum (RFC 9653).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub(crate) enum ZeroChecksumMethod {
    #[default]
    None = 0,
    SctpOverDtls = 1,
    TrustedNetwork = 0xFFFF_FFFE,
}

impl ZeroChecksumMethod {
    /// Unknown methods are the same as none.
    pub(crate) fn from_u32(value: u32) -> Self {
        [Self::SctpOverDtls, Self::TrustedNetwork]
            .into_iter()
            .find(|method| *method as u32 == value)
            .unwrap_or_default()
    }
}

impl From<SctpZeroChecksum> for ZeroChecksumMethod {
    fn from(method: SctpZeroChecksum) -> Self {
        match method {
            SctpZeroChecksum::None => Self::None,
            SctpZeroChecksum::SctpOverDtls => Self::SctpOverDtls,
            SctpZeroChecksum::TrustedNetwork => Self::TrustedNetwork,
        }
    }
}

/// Group of bytes sent or received as a whole in a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) stream_id: u16,
    /// Payload protocol identifier.
    pub(crate) ppid: u32,
    pub(crate) payload: Vec<u8>,
}

impl Message {
    #[cfg(test)]
    pub(crate) fn new(stream_id: u16, ppid: u32, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            stream_id,
            ppid,
            payload: payload.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssociationMetrics {
    pub(crate) tx_packets_count: u64,
    pub(crate) tx_messages_count: u64,
    pub(crate) rx_packets_count: u64,
    pub(crate) rx_messages_count: u64,
    /// Packets sent with some retransmitted data.
    pub(crate) rtx_packets_count: u64,
    /// Bytes retransmitted, including the headers of the chunks but not those of the packets.
    pub(crate) rtx_bytes_count: u64,
    pub(crate) cwnd_bytes: usize,
    /// `None` until a RTT is measured.
    pub(crate) srtt_ms: Option<i64>,
    /// Approximate number of chunks sent but not acked, plus those needed to send the queued data.
    pub(crate) unack_data_count: usize,
    pub(crate) peer_rwnd_bytes: u32,
    /// Only known if the peer sent an INIT-ACK.
    pub(crate) peer_implementation: SctpImplementation,
    pub(crate) negotiated_max_outbound_streams: u16,
    pub(crate) negotiated_max_inbound_streams: u16,
    pub(crate) uses_partial_reliability: bool,
    pub(crate) uses_message_interleaving: bool,
    pub(crate) uses_re_config: bool,
    pub(crate) uses_zero_checksum: bool,
}

/// Things reported by the association.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AssociationEvent {
    Connecting,
    Connected,
    /// The association could not be established.
    Failed {
        kind: ErrorKind,
        message: Cow<'static, str>,
    },
    /// The association was closed or aborted, by us or by the peer.
    Closed {
        kind: ErrorKind,
        message: Cow<'static, str>,
    },
    /// The peer restarted the association. It still works but there may be lost messages.
    Restarted,
    /// Non fatal error, just to be logged.
    Error {
        kind: ErrorKind,
        message: Cow<'static, str>,
    },
    MessageReceived(Message),
    /// The given outbound streams were reset.
    StreamsResetPerformed(Vec<u16>),
    StreamsResetFailed {
        stream_ids: Vec<u16>,
        message: &'static str,
    },
    /// The peer reset its outbound streams. All of them if empty.
    InboundStreamsReset(Vec<u16>),
    /// The data queued in the stream fell to or below its threshold.
    StreamBufferedAmountLow(u16),
    TotalBufferedAmountLow,
    /// The last fragment of the message was sent for first time.
    LifecycleMessageFullySent(u64),
    /// The message expired. If `maybe_delivered` is `false` the peer did not receive it for sure.
    LifecycleMessageExpired {
        lifecycle_id: u64,
        maybe_delivered: bool,
    },
    /// The peer acknowledged the message.
    LifecycleMessageDelivered(u64),
    /// Last event of the message, no matter how it ended.
    LifecycleMessageEnd(u64),
}

/// How the messages of a stream are delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SctpStreamParameters {
    pub(crate) stream_id: u16,
    pub(crate) ordered: bool,
    /// In milliseconds.
    pub(crate) max_packet_life_time: Option<u16>,
    pub(crate) max_retransmits: Option<u16>,
}

impl SctpStreamParameters {
    pub(crate) fn new(data: protocol::SctpStreamParameters) -> Result<Self> {
        const FUNC: &str = "SctpStreamParameters";

        let protocol::SctpStreamParameters {
            stream_id,
            ordered,
            max_packet_life_time,
            max_retransmits,
        } = data;
        let is_partially_reliable = max_packet_life_time.is_some() || max_retransmits.is_some();

        if stream_id > 65534 {
            return Err(ms_new_type_error!(
                FUNC,
                "streamId must not be greater than 65534"
            ));
        }

        if max_packet_life_time.is_some() && max_retransmits.is_some() {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot provide both maxPacketLifeTime and maxRetransmits"
            ));
        }

        if ordered == Some(true) && is_partially_reliable {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot be ordered with maxPacketLifeTime or maxRetransmits"
            ));
        }

        Ok(Self {
            stream_id,
            ordered: ordered.unwrap_or(!is_partially_reliable),
            max_packet_life_time,
            max_retransmits,
        })
    }

    pub(crate) fn dump(self) -> crate::types::SctpStreamParameters {
        crate::types::SctpStreamParameters {
            stream_id: self.stream_id,
            ordered: self.ordered,
            max_packet_life_time: self.max_packet_life_time,
            max_retransmits: self.max_retransmits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_parameters() {
        let is_ordered = |stream_id, ordered, life_time, retransmits| {
            SctpStreamParameters::new(protocol::SctpStreamParameters {
                stream_id,
                ordered,
                max_packet_life_time: life_time,
                max_retransmits: retransmits,
            })
            .ok()
            .map(|parameters| parameters.ordered)
        };

        assert_eq!(is_ordered(1, None, None, None), Some(true));
        assert_eq!(is_ordered(1, Some(false), None, None), Some(false));
        assert_eq!(is_ordered(1, None, Some(1), None), Some(false));
        assert_eq!(is_ordered(1, None, None, Some(0)), Some(false));
        assert_eq!(is_ordered(65535, None, None, None), None);
        assert_eq!(is_ordered(1, None, Some(1), Some(1)), None);
        assert_eq!(is_ordered(1, Some(true), None, Some(1)), None);
    }

    #[test]
    fn zero_checksum_methods() {
        for (value, method) in [
            (0, ZeroChecksumMethod::None),
            (1, ZeroChecksumMethod::SctpOverDtls),
            (2, ZeroChecksumMethod::None),
            (0xFFFF_FFFE, ZeroChecksumMethod::TrustedNetwork),
            (0xFFFF_FFFF, ZeroChecksumMethod::None),
        ] {
            assert_eq!(ZeroChecksumMethod::from_u32(value), method);
        }
        assert_eq!(
            ZeroChecksumMethod::from(SctpZeroChecksum::TrustedNetwork),
            ZeroChecksumMethod::TrustedNetwork
        );
    }
}
