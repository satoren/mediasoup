//! Conversions from the types of the channel protocol into the ones that the owner receives.

use crate::fbs::rtc as fbs;
use mediasoup_types as types;

/// Variants are just given once if they have the same name in both sides.
macro_rules! convert_enum {
    (@to $variant:ident) => { Self::$variant };
    (@to $variant:ident $to_variant:ident) => { Self::$to_variant };
    ($($from:path => $to:path { $($variant:ident $(=> $to_variant:ident)?),+ $(,)? })+) => {
        $(
            impl From<$from> for $to {
                fn from(value: $from) -> Self {
                    match value {
                        $(<$from>::$variant => convert_enum!(@to $variant $($to_variant)?)),+
                    }
                }
            }
        )+
    };
}

convert_enum! {
    fbs::rtp::types::MediaKind => types::MediaKind { Audio, Video }
    fbs::ice::types::IceState => types::IceState { New, Connected, Completed, Disconnected }
    fbs::dtls::types::DtlsState => types::DtlsState { New, Connecting, Connected, Failed, Closed }
    fbs::dtls::types::DtlsFingerprintAlgorithm => types::DtlsFingerprintAlgorithm {
        Sha1, Sha224, Sha256, Sha384, Sha512
    }
    fbs::dtls::types::DtlsRole => types::DtlsRole { Auto, Client, Server }
    fbs::srtp::types::SrtpCryptoSuite => types::SrtpCryptoSuite {
        AeadAes256Gcm, AeadAes128Gcm, AesCm128HmacSha180, AesCm128HmacSha132
    }
    fbs::transport_types::TraceEventType => types::TransportTraceEventType { Probation, Bwe }
    fbs::producer_types::TraceEventType => types::ProducerTraceEventType {
        Keyframe => KeyFrame, Fir, Nack, Pli, Rtp, Sr => SR
    }
    fbs::consumer_types::TraceEventType => types::ConsumerTraceEventType {
        Keyframe => KeyFrame, Fir, Nack, Pli, Rtp
    }
    fbs::rtp::types::RtpParametersType => types::ConsumerType { Simple, Simulcast, Svc, Pipe }
    fbs::rtp::types::RtpHeaderExtensionUriType => types::RtpHeaderExtensionUri {
        Mid, RtpStreamId, RepairedRtpStreamId => RepairRtpStreamId, AbsSendTime,
        TransportWideCc01 => TransportWideCcDraft01, SsrcAudioLevel, DependencyDescriptor,
        VideoOrientation, AbsCaptureTime, PlayoutDelay, MediasoupPacketId
    }
    fbs::sctp::types::SctpState => types::SctpState { New, Connecting, Connected, Failed, Closed }
}
