//! SRTP of the Transports whose keys are exchanged through the channel.

use super::TransportEvent;
use crate::error::{ms_new_type_error, Result};
use crate::fbs::rtc::srtp::types as fbs;
use crate::logger::ms_warn_tag;
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::srtp::{SrtpCryptoSuite, SrtpSession};
use crate::utils::{base64, crypto};
use base64ct::{Base64, Encoding};
use mediasoup_types::SrtpParameters;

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
        let remote_key = base64::decode(remote.key_base64()?)?;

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

    pub(crate) fn is_ready(&self) -> bool {
        self.sessions.is_some()
    }

    pub(crate) fn dump_parameters(&self) -> SrtpParameters {
        SrtpParameters {
            crypto_suite: self.crypto_suite.into(),
            key_base64: Base64::encode_string(self.local_key.as_bytes()),
        }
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

/// Decrypts, if there is a session, and parses a received RTP packet.
pub(crate) fn receive_rtp(
    session: Option<&mut SrtpSession>,
    data: &[u8],
    events: &mut Vec<TransportEvent>,
) -> Option<Packet> {
    const FUNC: &str = "OnRtpDataReceived";

    let mut data = data.to_vec();

    if session.is_some_and(|session| !decrypt_srtp(session, &mut data)) {
        match Packet::parse(data) {
            Some(packet) => {
                ms_warn_tag!(
                    Srtp,
                    FUNC,
                    "DecryptSrtp() failed [ssrc:{}, payloadType:{}, seq:{}]",
                    packet.ssrc(),
                    packet.payload_type(),
                    packet.sequence_number()
                );
                events.push(TransportEvent::RtpDecryptionFailed {
                    ssrc: packet.ssrc(),
                });
            }
            None => ms_warn_tag!(
                Srtp,
                FUNC,
                "DecryptSrtp() failed due to an invalid RTP packet"
            ),
        }

        return None;
    }

    let packet = Packet::parse(data);

    if packet.is_none() {
        ms_warn_tag!(Rtp, FUNC, "received data is not a valid RTP packet");
    }

    packet
}

/// Same with a RTCP packet.
pub(crate) fn receive_rtcp(
    session: Option<&mut SrtpSession>,
    data: &[u8],
) -> Option<rtcp::CompoundPacket> {
    let mut data = data.to_vec();

    if session.is_some_and(|session| !decrypt_srtcp(session, &mut data)) {
        return None;
    }

    let packet = rtcp::CompoundPacket::parse(&data);

    if packet.is_none() {
        ms_warn_tag!(
            Rtcp,
            "OnRtcpDataReceived",
            "received data is not a valid RTCP compound or single packet"
        );
    }

    packet
}

/// Decrypts a SRTP packet in place.
fn decrypt_srtp(session: &mut SrtpSession, data: &mut Vec<u8>) -> bool {
    match session.decrypt_srtp(data).map(|packet| packet.len()) {
        Some(len) => {
            data.truncate(len);

            true
        }
        None => false,
    }
}

/// Decrypts a SRTCP packet in place.
fn decrypt_srtcp(session: &mut SrtpSession, data: &mut Vec<u8>) -> bool {
    match session.decrypt_srtcp(data).map(|packet| packet.len()) {
        Some(len) => {
            data.truncate(len);

            true
        }
        None => false,
    }
}
