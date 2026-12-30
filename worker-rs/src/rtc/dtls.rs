//! DTLS transport.

// NOTE: Remove it once WebRtcTransport uses all of them.
#![allow(unused_imports)]

mod certificate;
mod negotiation;
mod transport;

pub(crate) use crate::fbs::rtc::dtls::types::{
    DtlsFingerprint, DtlsFingerprintAlgorithm, DtlsRole, DtlsState,
};
pub(crate) use certificate::{DtlsCertificate, DtlsContext};
pub(crate) use transport::{DtlsEvent, DtlsTransport, SrtpKeys};

/// Whether the given packet could be a DTLS one. See RFC 7983.
pub(crate) fn is_dtls(data: &[u8]) -> bool {
    // The minimum length is that of the header of a record.
    data.len() >= 13 && (20..64).contains(&data[0])
}

impl DtlsRole {
    /// As the `dtlsRole` stat of W3C.
    pub(crate) fn stats_name(self) -> &'static str {
        match self {
            Self::Auto => "unknown",
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_dtls() {
        for (len, first_byte, expected) in [
            (13, 20, true),
            (13, 63, true),
            (12, 20, false),
            (13, 19, false),
            (13, 64, false),
            (0, 0, false),
        ] {
            assert_eq!(is_dtls(&vec![first_byte; len]), expected);
        }
    }
}
