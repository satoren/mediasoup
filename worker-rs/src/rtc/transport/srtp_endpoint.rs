//! SRTP of the Transports whose keys are exchanged through the channel.

use crate::error::{ms_new_type_error, Result};
use crate::fbs::rtc::srtp::types as fbs;
use crate::rtc::srtp::{SrtpCryptoSuite, SrtpSession};
use crate::utils::crypto;
use base64ct::{Base64, Encoding};

const MS_CLASS: &str = "RTC::Transport";

struct Sessions {
    send: SrtpSession,
    recv: SrtpSession,
}

pub(crate) struct SrtpEndpoint {
    crypto_suite: SrtpCryptoSuite,
    local_key: String,
    /// `None` until the remote key is known.
    sessions: Option<Sessions>,
}

impl SrtpEndpoint {
    pub(crate) fn new(crypto_suite: SrtpCryptoSuite) -> Self {
        Self {
            crypto_suite,
            local_key: random_key(crypto_suite),
            sessions: None,
        }
    }

    pub(crate) fn crypto_suite(&self) -> SrtpCryptoSuite {
        self.crypto_suite
    }

    /// Uses the crypto suite of the remote side. It leaves things as they are if it fails.
    pub(crate) fn connect(&mut self, remote: fbs::SrtpParametersRef<'_>) -> Result<()> {
        const FUNC: &str = "Connect";

        let crypto_suite = remote.crypto_suite()?;
        let local_key = if crypto_suite == self.crypto_suite {
            self.local_key.clone()
        } else {
            random_key(crypto_suite)
        };
        let remote_key = Base64::decode_vec(remote.key_base64()?)
            .map_err(|_| ms_new_type_error!(FUNC, "invalid SRTP key encoding"))?;

        if remote_key.len() != key_len(crypto_suite) {
            return Err(ms_new_type_error!(FUNC, "invalid decoded SRTP key length"));
        }

        self.sessions = Some(Sessions {
            send: SrtpSession::new(crypto_suite, local_key.as_bytes())?,
            recv: SrtpSession::new(crypto_suite, &remote_key)?,
        });
        self.crypto_suite = crypto_suite;
        self.local_key = local_key;

        Ok(())
    }

    pub(crate) fn disconnect(&mut self) {
        self.sessions = None;
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.sessions.is_some()
    }

    pub(crate) fn to_fbs(&self) -> fbs::SrtpParameters {
        fbs::SrtpParameters {
            crypto_suite: self.crypto_suite,
            key_base64: Base64::encode_string(self.local_key.as_bytes()),
        }
    }

    pub(crate) fn send_session(&mut self) -> Option<&mut SrtpSession> {
        self.sessions.as_mut().map(|sessions| &mut sessions.send)
    }

    pub(crate) fn recv_session(&mut self) -> Option<&mut SrtpSession> {
        self.sessions.as_mut().map(|sessions| &mut sessions.recv)
    }

    /// Bytes that encrypting a RTP packet adds to it.
    pub(crate) fn rtp_trailer_len(&self) -> usize {
        self.sessions
            .as_ref()
            .map_or(0, |sessions| sessions.send.rtp_trailer_len())
    }
}

/// NOTE: As in C++, the key is made of printable characters.
fn random_key(crypto_suite: SrtpCryptoSuite) -> String {
    crypto::random_string(key_len(crypto_suite))
}

fn key_len(crypto_suite: SrtpCryptoSuite) -> usize {
    let (key_len, salt_len) = crypto_suite.master_lens();

    key_len + salt_len
}

/// Encrypts a RTP packet in place.
pub(crate) fn encrypt_rtp(session: &mut SrtpSession, data: &mut Vec<u8>) -> bool {
    let len = data.len();

    data.resize(len + session.rtp_trailer_len(), 0);

    match session.encrypt_rtp(data, len) {
        Some(len) => {
            data.truncate(len);

            true
        }
        None => false,
    }
}

/// Encrypts a RTCP packet in place.
pub(crate) fn encrypt_rtcp(session: &mut SrtpSession, data: &mut Vec<u8>) -> bool {
    let len = data.len();

    data.resize(len + session.rtcp_trailer_len(), 0);

    match session.encrypt_rtcp(data, len) {
        Some(len) => {
            data.truncate(len);

            true
        }
        None => false,
    }
}

/// Decrypts a SRTP packet in place.
pub(crate) fn decrypt_srtp(session: &mut SrtpSession, data: &mut Vec<u8>) -> bool {
    match session.decrypt_srtp(data).map(|packet| packet.len()) {
        Some(len) => {
            data.truncate(len);

            true
        }
        None => false,
    }
}

/// Decrypts a SRTCP packet in place.
pub(crate) fn decrypt_srtcp(session: &mut SrtpSession, data: &mut Vec<u8>) -> bool {
    match session.decrypt_srtcp(data).map(|packet| packet.len()) {
        Some(len) => {
            data.truncate(len);

            true
        }
        None => false,
    }
}
