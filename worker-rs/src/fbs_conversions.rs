//! Conversions from the types of the channel protocol into the ones that the owner receives.

use crate::fbs::rtc as fbs;
use mediasoup_types as types;

macro_rules! convert_enum {
    ($($from:path => $to:path { $($variant:ident),+ $(,)? })+) => {
        $(
            impl From<$from> for $to {
                fn from(value: $from) -> Self {
                    match value {
                        $(<$from>::$variant => Self::$variant),+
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
    fbs::sctp::types::SctpState => types::SctpState { New, Connecting, Connected, Failed, Closed }
}
