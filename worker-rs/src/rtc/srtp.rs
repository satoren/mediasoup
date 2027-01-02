//! SRTP sessions.

mod cipher;
mod replay_window;
mod session;

pub(crate) use crate::types::SrtpCryptoSuite;
use crate::types::TransportStatsSrtpCipher;
pub(crate) use cipher::GCM_TAG_LEN;
pub(crate) use session::SrtpSession;

impl SrtpCryptoSuite {
    /// Length of the master key and of the master salt.
    pub(crate) fn master_lens(self) -> (usize, usize) {
        match self {
            Self::AeadAes256Gcm => (32, 12),
            Self::AeadAes128Gcm => (16, 12),
            Self::AesCm128HmacSha180 | Self::AesCm128HmacSha132 => (16, 14),
        }
    }

    /// Name of the DTLS-SRTP protection profile, as the `srtpCipher` stat of W3C.
    ///
    /// See RFC 5764 section 4.1.2 and RFC 7714 section 14.2.
    pub(crate) fn protection_profile(self) -> &'static str {
        match self {
            Self::AeadAes256Gcm => "SRTP_AEAD_AES_256_GCM",
            Self::AeadAes128Gcm => "SRTP_AEAD_AES_128_GCM",
            Self::AesCm128HmacSha180 => "SRTP_AES128_CM_HMAC_SHA1_80",
            Self::AesCm128HmacSha132 => "SRTP_AES128_CM_HMAC_SHA1_32",
        }
    }
}

impl From<SrtpCryptoSuite> for TransportStatsSrtpCipher {
    fn from(crypto_suite: SrtpCryptoSuite) -> Self {
        match crypto_suite {
            SrtpCryptoSuite::AeadAes256Gcm => Self::SrtpAeadAes256Gcm,
            SrtpCryptoSuite::AeadAes128Gcm => Self::SrtpAeadAes128Gcm,
            SrtpCryptoSuite::AesCm128HmacSha180 => Self::SrtpAes128CmHmacSha180,
            SrtpCryptoSuite::AesCm128HmacSha132 => Self::SrtpAes128CmHmacSha132,
        }
    }
}
