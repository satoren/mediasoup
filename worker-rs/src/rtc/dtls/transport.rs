use crate::logger::{ms_debug_tag, ms_error, ms_warn_tag};
use crate::rtc::dtls::certificate::compute_fingerprint;
use crate::rtc::dtls::isolated::{IsolatedDtls, IsolatedError};
use crate::rtc::dtls::negotiation::{is_first_server_datagram, Negotiation};
use crate::rtc::dtls::{DtlsCertificate, DtlsContext, DtlsFingerprint, DtlsRole, DtlsState};
use crate::rtc::srtp::SrtpCryptoSuite;
use crate::types::TransportStatsTlsVersion;
use dimpl::{
    CertificateError, Dtls, Error, Output, ProtocolVersion, SecurityError, SrtpProfile,
    UnexpectedMessageError,
};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MS_CLASS: &str = "RTC::DTLS::DtlsTransport";

/// Longest plaintext that fits in a DTLS record.
const MAX_APPLICATION_DATA_LEN: usize = 1 << 14;
/// Without timers dimpl asks to be called in 10 years.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 365 * 24 * 60 * 60);
/// Fatal handshake_failure in a plaintext record, whose format is the same in DTLS 1.2 and 1.3. Its
/// sequence number is high enough to not be one already used.
///
/// NOTE: DTLS 1.3 peers ignore it once they got the ServerHello, since then alerts must be encrypted
/// and dimpl has no way to send them. Those peers give up due to their own handshake timeout.
const HANDSHAKE_FAILURE_ALERT: [u8; 15] = [
    21, 0xFE, 0xFD, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 2, 2, 40,
];

/// Each key is a master key followed by its master salt.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SrtpKeys {
    pub(crate) crypto_suite: SrtpCryptoSuite,
    /// To encrypt what is sent.
    pub(crate) local_key: Vec<u8>,
    /// To decrypt what is received.
    pub(crate) remote_key: Vec<u8>,
}

// NOTE: Keys must not end in the logs.
impl std::fmt::Debug for SrtpKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrtpKeys")
            .field("crypto_suite", &self.crypto_suite)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DtlsEvent {
    /// Received media can already be decrypted once connected.
    Connecting,
    /// The handshake is done and the remote fingerprint is valid.
    Connected(SrtpKeys),
    /// The connection could not be established.
    Failed,
    /// The connection was closed by the peer or due to an error.
    Closed,
    /// Datagram to be sent to the peer.
    SendData(Vec<u8>),
    ApplicationData(Vec<u8>),
}

/// DTLS connection, 1.3 or 1.2 depending on what the peer supports, whose certificates are validated by their fingerprints.
pub(crate) struct DtlsTransport {
    context: Rc<DtlsContext>,
    clock: Clock,
    state: DtlsState,
    /// `Some` if the state is 'connecting' or 'connected'.
    session: Option<Session>,
    /// It may be set once the handshake is done, whose validation waits until then.
    remote_fingerprint: Option<DtlsFingerprint>,
    remote_certificate: Option<DtlsCertificate>,
    events: VecDeque<DtlsEvent>,
}

struct Session {
    dtls: IsolatedDtls,
    role: DtlsRole,
    is_handshake_done: bool,
    peer_certificate: Vec<u8>,
    /// Profile and exported keying material.
    srtp: Option<(SrtpCryptoSuite, dimpl::KeyingMaterial)>,
    negotiation: Negotiation,
    next_timeout_us: Option<i64>,
    output_buffer: Vec<u8>,
}

impl DtlsTransport {
    pub(crate) fn new(context: Rc<DtlsContext>, now_us: i64) -> Self {
        Self {
            context,
            clock: Clock {
                instant: Instant::now(),
                now_us,
            },
            state: DtlsState::New,
            session: None,
            remote_fingerprint: None,
            remote_certificate: None,
            events: VecDeque::new(),
        }
    }

    pub(crate) fn state(&self) -> DtlsState {
        self.state
    }

    pub(crate) fn local_role(&self) -> Option<DtlsRole> {
        self.session.as_ref().map(|session| session.role)
    }

    pub(crate) fn local_certificate(&self) -> &DtlsCertificate {
        self.context.certificate()
    }

    /// `None` until it is validated.
    pub(crate) fn remote_certificate(&self) -> Option<&DtlsCertificate> {
        self.remote_certificate.as_ref()
    }

    /// Version in uppercase hexadecimal, as the `tlsVersion` stat of W3C. `None` until the
    /// handshake is done.
    pub(crate) fn negotiated_version(&self) -> Option<TransportStatsTlsVersion> {
        match self
            .session_with_handshake_done()?
            .dtls
            .protocol_version()?
        {
            ProtocolVersion::DTLS1_2 => Some(TransportStatsTlsVersion::Fefd),
            ProtocolVersion::DTLS1_3 => Some(TransportStatsTlsVersion::Fefc),
            _ => None,
        }
    }

    /// Standard (IANA) name of the cipher suite. `None` until the handshake is done.
    pub(crate) fn negotiated_cipher(&self) -> Option<&'static str> {
        self.session_with_handshake_done()?
            .negotiation
            .cipher_suite_name()
    }

    /// Standard (IANA) name of the group used to exchange keys. `None` until the handshake is done.
    pub(crate) fn negotiated_group(&self) -> Option<&'static str> {
        self.session_with_handshake_done()?.negotiation.group_name()
    }

    pub(crate) fn poll_event(&mut self) -> Option<DtlsEvent> {
        self.events.pop_front()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.session
            .as_ref()
            .filter(|session| !session.is_handshake_done)?
            .next_timeout_us
    }

    /// Retransmits the last flight of the handshake, or gives up.
    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        if self.next_timeout().is_none_or(|timeout| now_us < timeout) {
            return;
        }

        let now = self.clock.to_instant(now_us);
        let Some(session) = &mut self.session else {
            return;
        };
        let result = session.dtls.handle_timeout(now);

        self.process_output();
        self.check_result(result);
    }

    /// Starts the handshake with the given role, which must be 'client' or 'server'.
    ///
    /// If there is already a connection with the other role it is closed.
    pub(crate) fn run(&mut self, role: DtlsRole, now_us: i64) {
        const FUNC: &str = "Run";

        debug_assert_ne!(role, DtlsRole::Auto);

        match self.local_role() {
            Some(local_role) if local_role == role => {
                ms_error!(FUNC, "same local DTLS role provided, doing nothing");

                return;
            }
            Some(_) => {
                ms_debug_tag!(Dtls, FUNC, "resetting DTLS due to local role change");

                self.reset();
            }
            None => {}
        }

        ms_debug_tag!(Dtls, FUNC, "running [role:{}]", role.stats_name());

        self.state = DtlsState::Connecting;
        self.events.push_back(DtlsEvent::Connecting);

        let now = self.clock.to_instant(now_us);
        let new_dtls = Dtls::new_auto;
        #[cfg(test)]
        let new_dtls = match self.context.only_version {
            Some(ProtocolVersion::DTLS1_2) => Dtls::new_12,
            Some(ProtocolVersion::DTLS1_3) => Dtls::new_13,
            _ => new_dtls,
        };
        let mut dtls = IsolatedDtls::new(|| {
            let mut dtls = new_dtls(
                Arc::clone(&self.context.config),
                self.context.key_pair.clone(),
                now,
            );

            dtls.set_active(role == DtlsRole::Client);
            dtls
        });

        // It sends the ClientHello if the role is 'client'.
        let result = dtls.handle_timeout(now);

        self.session = Some(Session {
            dtls,
            role,
            is_handshake_done: false,
            peer_certificate: Vec::new(),
            srtp: None,
            negotiation: Negotiation::default(),
            next_timeout_us: None,
            output_buffer: vec![0; 2048],
        });
        self.process_output();
        self.check_result(result);
    }

    /// Returns false if the handshake was already done and the peer has other fingerprint.
    pub(crate) fn set_remote_fingerprint(&mut self, fingerprint: DtlsFingerprint) -> bool {
        self.remote_fingerprint = Some(fingerprint);
        self.may_process_handshake()
    }

    /// Returns whether there was authenticated application data in the given datagram.
    pub(crate) fn process_dtls_data(&mut self, data: &[u8], now_us: i64) -> bool {
        let now = self.clock.to_instant(now_us);
        let Some(session) = &mut self.session else {
            ms_error!("ProcessDtlsData", "cannot process data while not running");

            return false;
        };

        // What is lost will be retransmitted by the server.
        if session.role == DtlsRole::Client
            && session.dtls.protocol_version().is_none()
            && !is_first_server_datagram(data)
        {
            ms_debug_tag!(
                Dtls,
                "ProcessDtlsData",
                "ignoring data received before the ServerHello"
            );

            return false;
        }

        if !session.is_handshake_done {
            session.negotiation.inspect(data);
        }

        // NOTE: dimpl requires to be told about the current time before.
        let result = session
            .dtls
            .handle_timeout(now)
            .and_then(|()| session.dtls.handle_packet(data));
        let has_application_data = self.process_output();

        self.check_result(result);

        has_application_data
    }

    /// Returns whether it could be sent, which requires to be connected.
    pub(crate) fn send_application_data(&mut self, data: &[u8]) -> bool {
        const FUNC: &str = "SendApplicationData";

        let Some(session) = self
            .session
            .as_mut()
            .filter(|_| self.state == DtlsState::Connected)
        else {
            ms_warn_tag!(
                Dtls,
                FUNC,
                "cannot send application data while DTLS is not fully connected"
            );

            return false;
        };

        if data.is_empty() {
            ms_warn_tag!(Dtls, FUNC, "ignoring 0 length data");

            return false;
        }

        // As in C++, the connection is closed.
        if data.len() > MAX_APPLICATION_DATA_LEN {
            ms_warn_tag!(Dtls, FUNC, "data too long ({} bytes)", data.len());
            self.fail();

            return false;
        }

        let result = session.dtls.send_application_data(data);
        let is_sent = result.is_ok();

        self.process_output();
        self.check_result(result);

        is_sent
    }

    /// Tells the peer that the connection is closed, if it was established. It is not notified.
    pub(crate) fn close(&mut self) {
        self.reset();
        self.state = DtlsState::Closed;
    }

    fn session_with_handshake_done(&self) -> Option<&Session> {
        self.session
            .as_ref()
            .filter(|session| session.is_handshake_done)
    }

    /// Handles everything dimpl has to tell after any call to it. Returns whether there was
    /// application data.
    fn process_output(&mut self) -> bool {
        const FUNC: &str = "ProcessOutput";

        let mut has_application_data = false;

        while let Some(session) = &mut self.session {
            // If it panics `check_result()` ends the session.
            let Some(output) = session.dtls.poll_output(&mut session.output_buffer) else {
                break;
            };

            match output {
                Output::Packet(packet) => {
                    if !session.is_handshake_done {
                        session.negotiation.inspect(packet);
                    }

                    self.events.push_back(DtlsEvent::SendData(packet.to_vec()));
                }
                Output::BufferTooSmall { needed } => session.output_buffer.resize(needed, 0),
                Output::PeerCert(certificate) => session.peer_certificate = certificate.to_vec(),
                Output::Connected => {
                    ms_debug_tag!(Dtls, FUNC, "DTLS handshake done");

                    session.is_handshake_done = true;
                }
                Output::KeyingMaterial(keying_material, profile) => {
                    let crypto_suite = match profile {
                        SrtpProfile::AEAD_AES_256_GCM => SrtpCryptoSuite::AeadAes256Gcm,
                        SrtpProfile::AEAD_AES_128_GCM => SrtpCryptoSuite::AeadAes128Gcm,
                        SrtpProfile::AES128_CM_SHA1_80 => SrtpCryptoSuite::AesCm128HmacSha180,
                        // Never offered.
                        _ => continue,
                    };

                    ms_debug_tag!(
                        Dtls,
                        FUNC,
                        "chosen SRTP crypto suite: {}",
                        crypto_suite.protection_profile()
                    );

                    session.srtp = Some((crypto_suite, keying_material));
                }
                Output::ApplicationData(data) => {
                    let data = data.to_vec();

                    if !self.may_process_handshake() {
                        break;
                    }

                    // NOTE: It is notified even if the remote fingerprint is not known yet.
                    has_application_data = true;
                    self.events.push_back(DtlsEvent::ApplicationData(data));
                }
                Output::CloseNotify => {
                    self.fail();

                    break;
                }
                Output::Timeout(timeout) => {
                    session.next_timeout_us = self.clock.to_us(timeout);

                    // NOTE: Do it once everything else is processed, since the peer may have also
                    // closed the connection.
                    self.may_process_handshake();

                    break;
                }
                _ => {}
            }
        }

        has_application_data
    }

    /// It must be called after `process_output()`.
    fn check_result(&mut self, mut result: Result<(), IsolatedError>) {
        const FUNC: &str = "CheckStatus";

        // It may have been while processing the output.
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.dtls.has_panicked())
        {
            result = Err(IsolatedError::Panicked);
        }

        let Err(error) = result else {
            return;
        };

        ms_warn_tag!(Dtls, FUNC, "DTLS error: {error}");

        // Otherwise the peer would keep on trying it. dimpl does not send it by itself.
        if self
            .session
            .as_ref()
            .is_some_and(|session| !session.is_handshake_done)
            && !matches!(
                error,
                IsolatedError::Dtls(
                    Error::Timeout(_)
                        | Error::SecurityError(SecurityError::FatalAlert { .. })
                        | Error::CertificateError(CertificateError::NoClientCertificateReceived)
                        // It is an alert, see `is_first_server_datagram()`.
                        | Error::UnexpectedMessage(
                            UnexpectedMessageError::UnrecognizedAutoServerResponse
                        )
                )
            )
        {
            self.events
                .push_back(DtlsEvent::SendData(HANDSHAKE_FAILURE_ALERT.to_vec()));
        }

        self.fail();
    }

    /// Validates the peer if the handshake is done and its fingerprint is known. Returns false if
    /// it is not valid.
    fn may_process_handshake(&mut self) -> bool {
        const FUNC: &str = "ProcessHandshake";

        if self.state != DtlsState::Connecting {
            return true;
        }

        let (Some(fingerprint), Some(session)) = (
            &self.remote_fingerprint,
            self.session
                .as_ref()
                .filter(|session| session.is_handshake_done),
        ) else {
            return true;
        };
        let peer_fingerprint =
            compute_fingerprint(&session.peer_certificate, fingerprint.algorithm);

        if peer_fingerprint != *fingerprint {
            ms_warn_tag!(
                Dtls,
                FUNC,
                "fingerprint in the remote certificate ({}) does not match the announced one ({})",
                peer_fingerprint.value,
                fingerprint.value
            );
            self.fail();

            return false;
        }

        // NOTE: It is required even if there is no audio nor video.
        let Some((crypto_suite, keying_material)) = &session.srtp else {
            ms_warn_tag!(Dtls, FUNC, "SRTP crypto suite not negotiated");
            self.fail();

            return false;
        };

        let keys = extract_srtp_keys(*crypto_suite, keying_material, session.role);

        self.remote_certificate = Some(DtlsCertificate::from_der(&session.peer_certificate));
        self.state = DtlsState::Connected;
        self.events.push_back(DtlsEvent::Connected(keys));

        true
    }

    /// Ends the session and notifies about it.
    fn fail(&mut self) {
        let was_connected = self.state == DtlsState::Connected;

        self.reset();

        if was_connected {
            self.state = DtlsState::Closed;
            self.events.push_back(DtlsEvent::Closed);
        } else {
            self.state = DtlsState::Failed;
            self.events.push_back(DtlsEvent::Failed);
        }
    }

    fn reset(&mut self) {
        let Some(mut session) = self.session.take() else {
            return;
        };

        ms_warn_tag!(Dtls, "Reset", "resetting DTLS transport");

        self.state = DtlsState::New;
        self.remote_certificate = None;

        // Send a close alert to the peer.
        if session.is_handshake_done && session.dtls.close().is_ok() {
            while let Some(output) = session.dtls.poll_output(&mut session.output_buffer) {
                match output {
                    Output::Packet(packet) => {
                        self.events.push_back(DtlsEvent::SendData(packet.to_vec()))
                    }
                    Output::BufferTooSmall { needed } => session.output_buffer.resize(needed, 0),
                    Output::Timeout(_) => break,
                    _ => {}
                }
            }
        }
    }
}

/// See RFC 5764 section 4.2.
fn extract_srtp_keys(
    crypto_suite: SrtpCryptoSuite,
    keying_material: &[u8],
    role: DtlsRole,
) -> SrtpKeys {
    let (key_len, salt_len) = crypto_suite.master_lens();
    let (keys, salts) = keying_material.split_at(key_len * 2);
    let (client_key, server_key) = keys.split_at(key_len);
    let (client_salt, server_salt) = salts.split_at(salt_len);
    let client = [client_key, client_salt].concat();
    let server = [server_key, server_salt].concat();
    let (local_key, remote_key) = match role {
        DtlsRole::Client => (client, server),
        _ => (server, client),
    };

    SrtpKeys {
        crypto_suite,
        local_key,
        remote_key,
    }
}

/// Converts our time into the one used by dimpl, by means of a common point.
#[derive(Debug, Clone, Copy)]
struct Clock {
    instant: Instant,
    now_us: i64,
}

impl Clock {
    fn to_instant(self, now_us: i64) -> Instant {
        let elapsed_us = now_us.saturating_sub(self.now_us).max(0);

        self.instant + Duration::from_micros(elapsed_us as u64)
    }

    /// Returns `None` if there is no timeout. It is rounded up so that it is due when reached.
    fn to_us(self, instant: Instant) -> Option<i64> {
        let elapsed = instant.saturating_duration_since(self.instant);

        (elapsed < IDLE_TIMEOUT).then(|| self.now_us + elapsed.as_nanos().div_ceil(1000) as i64)
    }
}

#[cfg(test)]
mod tests {
    mod bench;

    use super::*;
    use crate::rtc::dtls::DtlsFingerprintAlgorithm;
    use crate::rtc::srtp::SrtpSession;
    use crate::utils::bytes::get_u16;
    use crate::utils::crypto::{random_bytes, random_index};
    use dimpl::NamedGroup;

    const START_US: i64 = 1_000_000;

    /// What the peers support.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Versions {
        /// Both DTLS 1.2 and 1.3.
        All,
        /// The client just supports DTLS 1.2.
        Dtls12Client,
        /// The server just supports DTLS 1.2.
        Dtls12Server,
    }

    const VERSIONS: [Versions; 3] = [
        Versions::All,
        Versions::Dtls12Client,
        Versions::Dtls12Server,
    ];

    /// A transport with what it has notified.
    struct Peer {
        transport: DtlsTransport,
        to_send: VecDeque<Vec<u8>>,
        application_data: Vec<Vec<u8>>,
        keys: Option<SrtpKeys>,
        connected: usize,
        failed: usize,
        closed: usize,
        sent: usize,
        sent_len: usize,
        /// Sent as soon as it gets connected.
        early_data: Option<Vec<u8>>,
    }

    impl Peer {
        fn new(context: impl Into<Rc<DtlsContext>>) -> Self {
            Self {
                transport: DtlsTransport::new(context.into(), START_US),
                to_send: VecDeque::new(),
                application_data: Vec::new(),
                keys: None,
                connected: 0,
                failed: 0,
                closed: 0,
                sent: 0,
                sent_len: 0,
                early_data: None,
            }
        }

        /// Client and server.
        fn pair(versions: Versions) -> (Self, Self) {
            let new = |is_dtls12_only: bool| {
                let mut context = DtlsContext::generate().unwrap();

                context.only_version = is_dtls12_only.then_some(ProtocolVersion::DTLS1_2);

                Self::new(context)
            };

            (
                new(versions == Versions::Dtls12Client),
                new(versions == Versions::Dtls12Server),
            )
        }

        fn poll(&mut self) {
            while let Some(event) = self.transport.poll_event() {
                match event {
                    DtlsEvent::Connecting => {}
                    DtlsEvent::Connected(keys) => {
                        self.keys = Some(keys);
                        self.connected += 1;

                        if let Some(data) = self.early_data.take() {
                            assert!(self.transport.send_application_data(&data));
                        }
                    }
                    DtlsEvent::Failed => self.failed += 1,
                    DtlsEvent::Closed => self.closed += 1,
                    DtlsEvent::SendData(datagram) => {
                        check_datagram(&datagram);
                        self.sent += 1;
                        self.sent_len += datagram.len();
                        self.to_send.push_back(datagram);
                    }
                    DtlsEvent::ApplicationData(data) => self.application_data.push(data),
                }
            }
        }

        fn run(&mut self, role: DtlsRole) {
            self.transport.run(role, START_US);
            self.poll();
        }

        fn receive(&mut self, datagram: &[u8]) -> bool {
            self.receive_at(datagram, START_US)
        }

        fn receive_at(&mut self, datagram: &[u8], now_us: i64) -> bool {
            let has_application_data = self.transport.process_dtls_data(datagram, now_us);

            self.poll();

            has_application_data
        }

        fn send(&mut self, data: &[u8]) -> bool {
            let is_sent = self.transport.send_application_data(data);

            self.poll();

            is_sent
        }

        fn close(&mut self) {
            self.transport.close();
            self.poll();
        }

        /// Everything it has to send in a single datagram, as a peer may do.
        fn take_sent_as_one(&mut self) -> Vec<u8> {
            Vec::from(std::mem::take(&mut self.to_send)).concat()
        }

        fn deliver_to(&mut self, other: &mut Self) {
            while let Some(datagram) = self.to_send.pop_front() {
                other.receive(&datagram);
            }
        }

        fn state(&self) -> DtlsState {
            self.transport.state()
        }

        fn fingerprint(&self) -> DtlsFingerprint {
            self.transport.local_certificate().fingerprint.clone()
        }
    }

    /// It must fit in the MTU and be made of whole records, unless it has application data.
    fn check_datagram(datagram: &[u8]) {
        let mut rest = datagram;

        while !rest.is_empty() {
            // Encrypted records of DTLS 1.3 have an unified header, see RFC 9147 section 4.
            let len_offset = if rest[0] & 0xE0 == 0x20 {
                assert_eq!(
                    rest[0] & 0x14,
                    0x04,
                    "it must have length and no connection id"
                );

                if rest[0] & 0x08 == 0 {
                    2
                } else {
                    3
                }
            } else {
                11
            };

            rest = &rest[len_offset + 2 + usize::from(get_u16(rest, len_offset))..];
        }

        // Application data has epoch 3 in DTLS 1.3.
        assert!(datagram.len() <= 1200 || datagram[0] == 23 || datagram[0] & 0xE3 == 0x23);
    }

    fn exchange(a: &mut Peer, b: &mut Peer) {
        while !a.to_send.is_empty() || !b.to_send.is_empty() {
            a.deliver_to(b);
            b.deliver_to(a);
        }
    }

    /// Sets the remote fingerprints and sends the ClientHello.
    fn start(client: &mut Peer, server: &mut Peer) {
        assert!(client
            .transport
            .set_remote_fingerprint(server.fingerprint()));
        assert!(server
            .transport
            .set_remote_fingerprint(client.fingerprint()));
        server.run(DtlsRole::Server);
        client.run(DtlsRole::Client);
    }

    fn connect(client: &mut Peer, server: &mut Peer) {
        start(client, server);
        exchange(client, server);
        check_connected(client, server);
    }

    /// Besides the states it checks that media can be exchanged with the SRTP keys.
    fn check_connected(client: &Peer, server: &Peer) {
        let mut rtp = [0; 30];

        rtp[0] = 0x80;

        for (local, remote) in [(client, server), (server, client)] {
            let (local_keys, remote_keys) =
                (local.keys.as_ref().unwrap(), remote.keys.as_ref().unwrap());

            assert_eq!(local.state(), DtlsState::Connected);
            assert_eq!((local.connected, local.failed, local.closed), (1, 0, 0));
            assert_eq!(local.transport.next_timeout(), None);
            assert_eq!(local_keys.crypto_suite, SrtpCryptoSuite::AeadAes256Gcm);
            assert_ne!(local_keys.local_key, local_keys.remote_key);

            let mut sender =
                SrtpSession::new(local_keys.crypto_suite, &local_keys.local_key).unwrap();
            let mut receiver =
                SrtpSession::new(remote_keys.crypto_suite, &remote_keys.remote_key).unwrap();
            let mut buffer = [0; 64];

            buffer[..30].copy_from_slice(&rtp);

            let len = sender.encrypt_rtp(&mut buffer, 30).unwrap();

            assert_eq!(receiver.decrypt_srtp(&mut buffer[..len]).unwrap(), rtp);
        }
    }

    #[test]
    fn handshake() {
        for versions in VERSIONS {
            let (version, cipher, group) = match versions {
                Versions::All => (
                    TransportStatsTlsVersion::Fefc,
                    "TLS_AES_128_GCM_SHA256",
                    "X25519MLKEM768",
                ),
                _ => (
                    TransportStatsTlsVersion::Fefd,
                    "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
                    "x25519",
                ),
            };
            let (mut client, mut server) = Peer::pair(versions);

            for peer in [&client, &server] {
                assert_eq!(peer.state(), DtlsState::New);
                assert_eq!(peer.transport.local_role(), None);
            }

            start(&mut client, &mut server);

            // As server it waits forever.
            assert_eq!(server.transport.next_timeout(), None);
            assert!(client.transport.next_timeout().is_some());

            for peer in [&client, &server] {
                assert_eq!(peer.state(), DtlsState::Connecting);
                assert_eq!(peer.transport.negotiated_version(), None);
                assert_eq!(peer.transport.negotiated_cipher(), None);
                assert_eq!(peer.transport.negotiated_group(), None);
                assert_eq!(peer.transport.remote_certificate(), None);
            }

            exchange(&mut client, &mut server);
            check_connected(&client, &server);

            assert_eq!(client.transport.local_role(), Some(DtlsRole::Client));
            assert_eq!(server.transport.local_role(), Some(DtlsRole::Server));

            for (local, remote) in [(&client, &server), (&server, &client)] {
                assert_eq!(
                    local.transport.remote_certificate(),
                    Some(remote.transport.local_certificate())
                );
                assert_eq!(local.transport.negotiated_version(), Some(version));
                assert_eq!(local.transport.negotiated_cipher(), Some(cipher));
                assert_eq!(local.transport.negotiated_group(), Some(group));
            }
        }
    }

    /// Groups of a peer with the post-quantum key exchange.
    const POST_QUANTUM_GROUPS: [NamedGroup; 2] = [NamedGroup::X25519MLKEM768, NamedGroup::X25519];

    #[test]
    fn post_quantum_key_exchange() {
        const GROUP: &str = "X25519MLKEM768";

        let new = |is_enabled: bool, only_version| {
            // The last one is classical.
            let groups = &POST_QUANTUM_GROUPS[usize::from(!is_enabled)..];
            let mut context = DtlsContext::generate_with_groups(groups);

            context.only_version = only_version;

            Peer::new(context)
        };

        // Browsers send the key share in the first ClientHello, as dimpl does if it just supports
        // DTLS 1.3. Otherwise the server has to ask for it, which takes another round trip.
        for (client_version, round_trips) in [(Some(ProtocolVersion::DTLS1_3), 2), (None, 3)] {
            let (mut client, mut server) = (new(true, client_version), new(true, None));

            start(&mut client, &mut server);

            let time_us = simulate(&mut client, &mut server, 1_000_000, |_| false);

            // The last flight just goes to the server.
            assert_eq!(time_us, 40_000 * round_trips - 20_000);
            check_connected(&client, &server);

            for peer in [&client, &server] {
                assert_eq!(peer.transport.negotiated_group(), Some(GROUP));
            }

            // Every datagram of the handshake can be lost.
            for lost_index in 0..client.sent + server.sent {
                let (mut client, mut server) = (new(true, client_version), new(true, None));
                let mut index = 0;

                start(&mut client, &mut server);
                simulate(&mut client, &mut server, 2_000_000, |_| {
                    index += 1;
                    index == lost_index + 1
                });
                check_connected(&client, &server);
            }
        }

        // Only one of them supports it.
        for (is_client, only_version) in [
            (true, None),
            (false, None),
            (true, Some(ProtocolVersion::DTLS1_2)),
            (false, Some(ProtocolVersion::DTLS1_2)),
        ] {
            let (mut client, mut server) = if is_client {
                (new(true, None), new(false, only_version))
            } else {
                (new(false, only_version), new(true, None))
            };

            connect(&mut client, &mut server);

            for peer in [&client, &server] {
                assert_eq!(peer.transport.negotiated_group(), Some("x25519"));
            }
        }
    }

    #[test]
    fn remote_fingerprint_set_once_the_handshake_is_done() {
        for versions in VERSIONS {
            for is_valid in [true, false] {
                let (mut client, mut server) = Peer::pair(versions);

                client
                    .transport
                    .set_remote_fingerprint(server.fingerprint());
                client.early_data = Some(vec![1, 2, 3]);
                server.run(DtlsRole::Server);
                client.run(DtlsRole::Client);
                exchange(&mut client, &mut server);

                assert_eq!(client.state(), DtlsState::Connected);
                assert_eq!(server.state(), DtlsState::Connecting);
                assert_eq!(server.transport.remote_certificate(), None);
                assert_eq!(server.application_data, [[1, 2, 3]]);
                assert!(!server.send(&[1]));

                let mut fingerprint = client.fingerprint();

                if !is_valid {
                    fingerprint.value = server.fingerprint().value;
                }

                assert_eq!(
                    server.transport.set_remote_fingerprint(fingerprint),
                    is_valid
                );
                server.poll();

                if is_valid {
                    check_connected(&client, &server);
                } else {
                    assert_eq!(server.state(), DtlsState::Failed);
                    server.deliver_to(&mut client);
                    assert_eq!(client.state(), DtlsState::Closed);
                }
            }
        }
    }

    #[test]
    fn fingerprints_with_any_algorithm() {
        for versions in VERSIONS {
            for i in 0..5 {
                let (mut client, mut server) = Peer::pair(versions);

                start(&mut client, &mut server);
                client
                    .transport
                    .set_remote_fingerprint(server.transport.context.fingerprints()[i].clone());
                exchange(&mut client, &mut server);
                check_connected(&client, &server);
            }
        }
    }

    #[test]
    fn wrong_remote_fingerprint() {
        for versions in VERSIONS {
            let (mut client, mut server) = Peer::pair(versions);
            let wrong = DtlsFingerprint {
                algorithm: DtlsFingerprintAlgorithm::Sha256,
                value: ["00"; 32].join(":"),
            };

            client.transport.set_remote_fingerprint(wrong.clone());
            server.transport.set_remote_fingerprint(wrong);
            server.run(DtlsRole::Server);
            client.run(DtlsRole::Client);
            exchange(&mut client, &mut server);

            for peer in [client, server] {
                assert_eq!(peer.state(), DtlsState::Failed);
                assert_eq!((peer.connected, peer.failed, peer.closed), (0, 1, 0));
                assert_eq!(peer.transport.remote_certificate(), None);
                assert_eq!(peer.transport.local_role(), None);
            }
        }
    }

    #[test]
    fn certificates_that_do_not_fit_in_a_datagram() {
        // The subject is written 4 times in each certificate.
        for subject_len in [600, 12_000] {
            let new =
                || Peer::new(DtlsContext::generate_with_subject(&"x".repeat(subject_len)).unwrap());
            let (mut client, mut server) = (new(), new());

            connect(&mut client, &mut server);
            assert!(client.sent_len.min(server.sent_len) > subject_len * 4);
            assert_eq!(
                client.transport.remote_certificate(),
                Some(server.transport.local_certificate())
            );
        }
    }

    /// Runs both peers with a one way delay of 20 ms until they are connected or time is over.
    /// Returns the time taken.
    fn simulate(
        client: &mut Peer,
        server: &mut Peer,
        duration_us: i64,
        mut is_lost: impl FnMut(&[u8]) -> bool,
    ) -> i64 {
        const DELAY_US: i64 = 20_000;

        let end_us = START_US + duration_us;
        let mut now_us = START_US;
        let mut in_flight = Vec::<(i64, bool, Vec<u8>)>::new();

        while now_us < end_us
            && (client.state() == DtlsState::Connecting || server.state() == DtlsState::Connecting)
        {
            for (is_to_server, peer) in [(true, &mut *client), (false, &mut *server)] {
                for datagram in peer.to_send.drain(..) {
                    if !is_lost(&datagram) {
                        in_flight.push((now_us + DELAY_US, is_to_server, datagram));
                    }
                }
            }

            now_us = in_flight
                .iter()
                .map(|(arrival_us, ..)| *arrival_us)
                .chain(client.transport.next_timeout())
                .chain(server.transport.next_timeout())
                .min()
                .unwrap_or(end_us);

            for (arrival_us, is_to_server, datagram) in std::mem::take(&mut in_flight) {
                if arrival_us > now_us {
                    in_flight.push((arrival_us, is_to_server, datagram));
                } else if is_to_server {
                    server.receive_at(&datagram, now_us);
                } else {
                    client.receive_at(&datagram, now_us);
                }
            }

            for peer in [&mut *client, &mut *server] {
                peer.transport.handle_timeout(now_us);
                peer.poll();
            }
        }

        now_us - START_US
    }

    /// Splits a datagram made of a whole ClientHello into several ones, along with its extensions
    /// if any.
    fn fragment_client_hello(
        datagram: &[u8],
        more_extensions: &[u8],
        max_fragment_len: usize,
    ) -> Vec<Vec<u8>> {
        const RECORD_HEADER_LEN: usize = 13;
        const HANDSHAKE_HEADER_LEN: usize = 12;

        let (record_header, handshake) = datagram.split_at(RECORD_HEADER_LEN);
        let (handshake_header, body) = handshake.split_at(HANDSHAKE_HEADER_LEN);
        let mut body = body.to_vec();
        // After version and random. All these fields are preceded by their length.
        let session_id = 34;
        let cookie = session_id + 1 + usize::from(body[session_id]);
        let cipher_suites = cookie + 1 + usize::from(body[cookie]);
        let compression = cipher_suites + 2 + usize::from(get_u16(&body, cipher_suites));
        let extensions = compression + 1 + usize::from(body[compression]);

        assert_eq!((record_header[0], handshake_header[0]), (22, 1));
        assert_eq!(
            extensions + 2 + usize::from(get_u16(&body, extensions)),
            body.len()
        );
        body.extend_from_slice(more_extensions);

        let extensions_len = (body.len() - extensions - 2) as u16;

        body[extensions..extensions + 2].copy_from_slice(&extensions_len.to_be_bytes());

        let u24 = |value: usize| (value as u32).to_be_bytes()[1..].to_vec();

        body.chunks(max_fragment_len)
            .enumerate()
            .map(|(i, fragment)| {
                let mut sequence_number = record_header[3..11].to_vec();

                // Each record needs its own one.
                sequence_number[6] = i as u8;

                [
                    &record_header[..3],
                    &sequence_number,
                    &((HANDSHAKE_HEADER_LEN + fragment.len()) as u16).to_be_bytes(),
                    &handshake_header[..1],
                    &u24(body.len()),
                    &handshake_header[4..6],
                    &u24(i * max_fragment_len),
                    &u24(fragment.len()),
                    fragment,
                ]
                .concat()
            })
            .collect()
    }

    /// As that of browsers when it has a post-quantum key share.
    #[test]
    fn client_hello_in_several_datagrams() {
        for versions in VERSIONS {
            for is_reordered in [false, true] {
                let (mut client, mut server) = Peer::pair(versions);

                start(&mut client, &mut server);

                while !client.to_send.is_empty() {
                    let datagram = client.to_send.pop_front().unwrap();

                    // It may be sent twice. The one with the post-quantum key share is already
                    // fragmented.
                    let is_whole = datagram[0] == 22 && datagram[14..17] == datagram[22..25];

                    if is_whole && datagram[13] == 1 {
                        let mut fragments = fragment_client_hello(&datagram, &[], 60);

                        assert!(fragments.len() >= 2);

                        if is_reordered {
                            fragments.reverse();
                        }

                        for fragment in fragments {
                            server.receive(&fragment);
                        }
                    } else {
                        server.receive(&datagram);
                    }

                    if client.to_send.is_empty() {
                        server.deliver_to(&mut client);
                    }
                }

                assert_eq!((client.connected, server.connected), (1, 1));
            }

            // Longer than the MTU due to an ALPN extension with 20 protocols.
            let (mut client, mut server) = Peer::pair(versions);
            let protocols = [&[100], &[b'a'; 100][..]].concat().repeat(20);
            let alpn = [
                &16u16.to_be_bytes()[..],
                &(protocols.len() as u16 + 2).to_be_bytes(),
                &(protocols.len() as u16).to_be_bytes(),
                &protocols,
            ]
            .concat();

            start(&mut client, &mut server);

            let fragments = fragment_client_hello(&client.take_sent_as_one(), &alpn, 1100);

            assert!(fragments.len() >= 2);

            for fragment in fragments {
                assert_eq!(server.sent_len, 0);
                server.receive(&fragment);
            }

            assert_eq!((server.state(), server.failed), (DtlsState::Connecting, 0));
            assert!(server.sent_len > 0);
        }
    }

    #[test]
    fn retransmissions() {
        for versions in VERSIONS {
            // Lose each one of the datagrams.
            for lost_index in 0..6 {
                let (mut client, mut server) = Peer::pair(versions);
                let mut index = 0;

                start(&mut client, &mut server);
                simulate(&mut client, &mut server, 2_000_000, |_| {
                    index += 1;
                    index == lost_index + 1
                });
                check_connected(&client, &server);
            }

            // Lose a third of them.
            let connected = (0..15)
                .filter(|_| {
                    let (mut client, mut server) = Peer::pair(versions);

                    start(&mut client, &mut server);
                    simulate(&mut client, &mut server, 36_000_000, |_| {
                        random_index(3) == 0
                    });

                    client.state() == DtlsState::Connected && server.state() == DtlsState::Connected
                })
                .count();

            // It may fail by chance, but hardly ever.
            assert!(connected >= 12, "{connected}");
        }
    }

    #[test]
    fn handshake_timeout() {
        for versions in VERSIONS {
            let (mut client, mut server) = Peer::pair(versions);

            start(&mut client, &mut server);

            let first_timeout_us = client.transport.next_timeout().unwrap();

            // It does nothing if called too early.
            client.to_send.clear();
            client.transport.handle_timeout(first_timeout_us - 1);
            client.poll();
            assert!(client.to_send.is_empty());

            let mut now_us = START_US;
            let mut sent = 0;

            while let Some(timeout_us) = client.transport.next_timeout() {
                now_us = timeout_us;
                client.transport.handle_timeout(now_us);
                client.poll();
                sent += client.to_send.drain(..).count();
            }

            assert_eq!(client.state(), DtlsState::Failed);
            assert_eq!(client.failed, 1);
            assert_eq!(sent, 8);
            assert!((30_000_000..=37_000_000).contains(&(now_us - START_US)));

            // It can be run again.
            client.run(DtlsRole::Client);
            assert_eq!(client.state(), DtlsState::Connecting);
            exchange(&mut client, &mut server);
            assert_eq!(client.state(), DtlsState::Connected);
        }
    }

    #[test]
    fn application_data() {
        for versions in VERSIONS {
            let (mut client, mut server) = Peer::pair(versions);

            assert!(!client.send(&[1]));
            client.early_data = Some(vec![1; 10]);
            server.early_data = Some(vec![2; 1191]);
            connect(&mut client, &mut server);
            assert_eq!(server.application_data, [[1; 10]]);
            assert_eq!(client.application_data, [[2; 1191]]);
            assert!(!client.send(&[]));

            // Several records in the same datagram.
            client.send(&[3; 4]);
            client.send(&[4; 5]);

            let datagram = client.take_sent_as_one();

            assert!(server.receive(&datagram));
            assert_eq!(server.application_data[1..], [vec![3; 4], vec![4; 5]]);

            // Repeated ones are ignored.
            assert!(!server.receive(&datagram));
            assert_eq!(server.application_data.len(), 3);

            for len in 1..=16 {
                assert!(server.send(&vec![5; len * 1024]));
            }

            exchange(&mut client, &mut server);
            assert_eq!(client.application_data.len(), 17);
            assert_eq!(client.application_data[16], [5; MAX_APPLICATION_DATA_LEN]);

            // Too long.
            assert!(!client.send(&vec![1; MAX_APPLICATION_DATA_LEN + 1]));
            client.deliver_to(&mut server);

            for peer in [client, server] {
                assert_eq!(peer.state(), DtlsState::Closed);
                assert_eq!((peer.closed, peer.failed), (1, 0));
            }
        }
    }

    #[test]
    fn close() {
        for versions in VERSIONS {
            let (mut client, mut server) = Peer::pair(versions);

            connect(&mut client, &mut server);
            client.send(&[1, 2, 3]);
            client.close();
            assert_eq!(client.state(), DtlsState::Closed);
            assert_eq!(client.closed, 0);
            assert_eq!(client.to_send.len(), 2);

            // Application data and close alert in the same datagram.
            let datagram = client.take_sent_as_one();

            assert!(server.receive(&datagram));
            assert_eq!(server.application_data, [[1, 2, 3]]);
            assert_eq!(server.state(), DtlsState::Closed);
            assert_eq!((server.closed, server.failed), (1, 0));
            assert!(!server.receive(&datagram));

            // It sends nothing if it was not established.
            let (mut client, _) = Peer::pair(versions);

            client.run(DtlsRole::Client);
            client.to_send.clear();
            client.close();
            assert!(client.to_send.is_empty());
        }
    }

    #[test]
    fn closed_along_with_the_last_handshake_message() {
        for versions in VERSIONS {
            let (mut client, mut server) = Peer::pair(versions);

            start(&mut client, &mut server);
            client.deliver_to(&mut server);

            while server.state() != DtlsState::Connected {
                server.deliver_to(&mut client);
                assert!(!client.to_send.is_empty());
                client.deliver_to(&mut server);
            }

            server.close();
            client.receive(&server.take_sent_as_one());

            // In DTLS 1.3 the last message is sent by the client, which is already connected.
            let (state, notified) = match versions {
                Versions::All => (DtlsState::Closed, (1, 0, 1)),
                _ => (DtlsState::Failed, (0, 1, 0)),
            };

            assert_eq!(client.state(), state);
            assert_eq!((client.connected, client.failed, client.closed), notified);
        }
    }

    #[test]
    fn change_of_role() {
        for versions in VERSIONS {
            let (mut client, mut server) = Peer::pair(versions);

            connect(&mut client, &mut server);

            // Nothing changes with the same role.
            client.run(DtlsRole::Client);
            assert_eq!(client.state(), DtlsState::Connected);

            client.run(DtlsRole::Server);
            assert_eq!(client.state(), DtlsState::Connecting);
            assert_eq!(client.to_send.len(), 1);
            assert_eq!(client.transport.remote_certificate(), None);
            client.deliver_to(&mut server);
            assert_eq!(server.state(), DtlsState::Closed);
            assert_eq!((server.closed, server.failed), (1, 0));
        }
    }

    #[test]
    fn failures_are_told_to_the_peer() {
        let (mut client, mut server) = Peer::pair(Versions::Dtls12Server);

        start(&mut client, &mut server);
        client.deliver_to(&mut server);

        // Change the random in the ServerHello, so the signature of the server is not valid.
        server.to_send[0][13 + 12 + 2 + 10] ^= 1;
        server.deliver_to(&mut client);
        assert_eq!(client.state(), DtlsState::Failed);
        client.deliver_to(&mut server);
        assert_eq!(server.state(), DtlsState::Failed);

        // The server rejects the ClientHello since they have no group in common.
        let with_group = |group| {
            let mut context = DtlsContext::generate().unwrap();

            context.config = Arc::new(
                dimpl::Config::builder()
                    .with_crypto_provider(dimpl::crypto::rust_crypto::default_provider())
                    .use_server_cookie(false)
                    .kx_groups(&[group])
                    .build()
                    .unwrap(),
            );

            Peer::new(context)
        };
        let mut client = with_group(dimpl::NamedGroup::X25519);
        let mut server = with_group(dimpl::NamedGroup::Secp384r1);

        start(&mut client, &mut server);
        exchange(&mut client, &mut server);

        for peer in [client, server] {
            assert_eq!((peer.state(), peer.failed), (DtlsState::Failed, 1));
        }
    }

    /// The ServerHello may be lost or arrive later than what follows it.
    #[test]
    fn server_datagrams_before_the_server_hello() {
        for versions in VERSIONS {
            let (mut client, mut server) = Peer::pair(versions);

            // So that it needs several datagrams.
            server = {
                let mut context = DtlsContext::generate_with_subject(&"x".repeat(600)).unwrap();

                context.only_version = server.transport.context.only_version;
                Peer::new(context)
            };
            start(&mut client, &mut server);
            client.deliver_to(&mut server);

            // It asks for the post-quantum key share first.
            if versions == Versions::All {
                assert_eq!(server.to_send.len(), 1);
                server.deliver_to(&mut client);
                client.deliver_to(&mut server);
            }

            assert!(server.to_send.len() >= 2);
            server.to_send.make_contiguous().reverse();
            simulate(&mut client, &mut server, 2_000_000, |_| false);
            check_connected(&client, &server);
        }
    }

    /// dimpl panics with it.
    #[test]
    fn malformed_server_hello() {
        let (mut client, mut server) = Peer::pair(Versions::All);
        let body = [
            &[0xFE, 0xFD][..],
            &[0; 32],
            // No session id, cipher suite, compression method and a 'supported_versions' extension
            // without its value.
            &[0, 0x13, 0x01, 0, 0, 4, 0, 43, 0, 2],
        ]
        .concat();
        let len = body.len() as u8;
        let datagram = [
            &[22, 0xFE, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0, 0, 12 + len][..],
            &[2, 0, 0, len, 0, 0, 0, 0, 0, 0, 0, len],
            &body,
        ]
        .concat();

        start(&mut client, &mut server);
        assert!(!client.receive(&datagram));
        assert_eq!(client.state(), DtlsState::Connecting);
        exchange(&mut client, &mut server);
        check_connected(&client, &server);
    }

    #[test]
    fn garbage_is_ignored() {
        for versions in VERSIONS {
            let garbage = [
                // Wrong version.
                vec![23, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 1, 2, 3, 4],
                // It cannot be decrypted.
                [
                    &[23, 0xFE, 0xFD, 0, 1, 0, 0, 0, 0, 0, 100, 0, 32][..],
                    &[0xAA; 32],
                ]
                .concat(),
                vec![],
            ];
            let (mut client, mut server) = Peer::pair(versions);

            start(&mut client, &mut server);

            for _ in 0..2 {
                for datagram in &garbage {
                    assert!(!client.receive(datagram));
                    assert!(!server.receive(datagram));
                }

                exchange(&mut client, &mut server);
                check_connected(&client, &server);
            }

            client.send(&[1]);
            client.deliver_to(&mut server);
            assert_eq!(server.application_data, [[1]]);
        }
    }

    #[test]
    fn random_changes_do_not_panic() {
        for versions in VERSIONS {
            for i in 0..40 {
                let (mut client, mut server) = Peer::pair(versions);

                start(&mut client, &mut server);

                for round in 0..24 {
                    let (from, to) = if round % 2 == 0 {
                        (&mut client, &mut server)
                    } else {
                        (&mut server, &mut client)
                    };

                    for mut datagram in std::mem::take(&mut from.to_send) {
                        let len = datagram.len() as u32;

                        match random_index(8) {
                            0 => datagram.truncate(random_index(len) as usize),
                            1 => {
                                for _ in 0..=i % 3 {
                                    let offset = random_index(len) as usize;

                                    datagram[offset] = random_bytes::<1>()[0];
                                }
                            }
                            // Most likely in the headers.
                            2 => {
                                let offset = random_index(len.min(40)) as usize;

                                datagram[offset] ^= 1 << random_index(8);
                            }
                            3 => {
                                let mut wrong = datagram.clone();
                                let offset = random_index(len) as usize;

                                wrong[offset..].fill(0xFF);
                                to.receive(&wrong);
                            }
                            4 => {
                                to.receive(&datagram);
                            }
                            _ => {}
                        }

                        to.receive(&datagram);
                    }

                    to.send(&[1, 2, 3]);
                }
            }
        }
    }

    #[test]
    fn panics_are_isolated() {
        use crate::rtc::dtls::isolated::tests::{cancel_panic, panic_after};

        for versions in [Versions::All, Versions::Dtls12Client] {
            let (client, server) = Peer::pair(versions);
            let contexts = [client, server].map(|peer| peer.transport.context);
            let new_pair = || {
                let [client, server] = contexts
                    .each_ref()
                    .map(|context| Peer::new(Rc::clone(context)));

                (client, server)
            };

            // In each one of the calls to dimpl, until there are no more.
            for calls in 0.. {
                let (mut client, mut server) = new_pair();

                panic_after(calls);
                start(&mut client, &mut server);
                exchange(&mut client, &mut server);

                if client.state() == DtlsState::Connected {
                    client.send(b"data");
                    exchange(&mut client, &mut server);
                }

                let is_pending = cancel_panic();
                let ended = [&client, &server].map(|peer| peer.failed + peer.closed);

                // It is notified just once.
                assert!(ended.iter().all(|ended| *ended <= 1), "{calls}: {ended:?}");

                if is_pending {
                    assert_eq!(ended, [0, 0]);
                    assert_eq!(server.application_data, [b"data"]);

                    // Neither it happens when closing.
                    for calls in 0..3 {
                        let (mut client, mut server) = new_pair();

                        start(&mut client, &mut server);
                        exchange(&mut client, &mut server);
                        check_connected(&client, &server);
                        panic_after(calls);
                        client.close();
                        cancel_panic();
                        assert_eq!(client.state(), DtlsState::Closed);
                        assert_eq!((client.failed, client.closed), (0, 0));
                    }

                    assert!(calls > 10);

                    break;
                }

                assert_ne!(ended, [0, 0], "{calls}");
            }

            // Other connections still work.
            let (mut client, mut server) = new_pair();

            start(&mut client, &mut server);
            exchange(&mut client, &mut server);
            check_connected(&client, &server);
        }
    }

    #[test]
    fn negotiation() {
        use dimpl::crypto::{Dtls12CipherSuite as Suite, Dtls13CipherSuite as Suite13};
        use dimpl::{NamedGroup, SrtpProfile as Profile};

        // What the client offers, along with what is chosen.
        for (profiles, suite, suite13, group, expected) in [
            (
                &[Profile::AES128_CM_SHA1_80, Profile::AEAD_AES_128_GCM][..],
                Suite::ECDHE_ECDSA_AES128_GCM_SHA256,
                Suite13::AES_128_GCM_SHA256,
                NamedGroup::X25519,
                Some((
                    SrtpCryptoSuite::AeadAes128Gcm,
                    [
                        "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
                        "TLS_AES_128_GCM_SHA256",
                    ],
                    "x25519",
                )),
            ),
            (
                &[Profile::AES128_CM_SHA1_80],
                Suite::ECDHE_ECDSA_AES256_GCM_SHA384,
                Suite13::AES_256_GCM_SHA384,
                NamedGroup::Secp256r1,
                Some((
                    SrtpCryptoSuite::AesCm128HmacSha180,
                    [
                        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
                        "TLS_AES_256_GCM_SHA384",
                    ],
                    "secp256r1",
                )),
            ),
            (
                &[Profile::AEAD_AES_256_GCM],
                Suite::ECDHE_ECDSA_CHACHA20_POLY1305_SHA256,
                Suite13::CHACHA20_POLY1305_SHA256,
                NamedGroup::Secp384r1,
                Some((
                    SrtpCryptoSuite::AeadAes256Gcm,
                    [
                        "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
                        "TLS_CHACHA20_POLY1305_SHA256",
                    ],
                    "secp384r1",
                )),
            ),
            // SRTP is required.
            (
                &[],
                Suite::ECDHE_ECDSA_AES128_GCM_SHA256,
                Suite13::AES_128_GCM_SHA256,
                NamedGroup::X25519,
                None,
            ),
        ] {
            for is_dtls13 in [false, true] {
                let mut context = DtlsContext::generate().unwrap();

                context.config = std::sync::Arc::new(
                    dimpl::Config::builder()
                        .with_crypto_provider(dimpl::crypto::rust_crypto::default_provider())
                        .require_client_certificate(true)
                        .use_server_cookie(false)
                        .srtp_profiles(profiles)
                        .dtls12_cipher_suites(&[suite])
                        .dtls13_cipher_suites(&[suite13])
                        .kx_groups(&[group])
                        .build()
                        .unwrap(),
                );

                context.only_version = (!is_dtls13).then_some(ProtocolVersion::DTLS1_2);
                let mut client = Peer::new(context);
                let mut server = Peer::new(DtlsContext::generate().unwrap());
                let logs = crate::logger::capture_logs(|| {
                    start(&mut client, &mut server);
                    exchange(&mut client, &mut server);
                });

                // Not available, see `DTLS13_CIPHER_SUITES`.
                if is_dtls13 && suite13 == Suite13::CHACHA20_POLY1305_SHA256 {
                    assert_eq!((server.state(), server.failed), (DtlsState::Failed, 1));
                    assert_eq!((client.connected, server.connected), (0, 0));

                    continue;
                }

                let Some((crypto_suite, ciphers, group)) = expected else {
                    assert_eq!((server.state(), server.failed), (DtlsState::Failed, 1));
                    assert!(logs
                        .iter()
                        .any(|log| log.contains("SRTP crypto suite not negotiated")));

                    continue;
                };

                assert_eq!((client.connected, server.connected), (1, 1));

                for peer in [&client, &server] {
                    let keys = peer.keys.as_ref().unwrap();

                    assert_eq!(keys.crypto_suite, crypto_suite);
                    assert_eq!(
                        peer.transport.negotiated_version(),
                        Some(if is_dtls13 {
                            TransportStatsTlsVersion::Fefc
                        } else {
                            TransportStatsTlsVersion::Fefd
                        })
                    );
                    assert_eq!(
                        peer.transport.negotiated_cipher(),
                        Some(ciphers[usize::from(is_dtls13)])
                    );
                    assert_eq!(peer.transport.negotiated_group(), Some(group));
                    // They must not be revealed by accident.
                    assert_eq!(
                        format!("{keys:?}"),
                        format!("SrtpKeys {{ crypto_suite: {crypto_suite:?}, .. }}")
                    );
                }
            }
        }
    }
}
