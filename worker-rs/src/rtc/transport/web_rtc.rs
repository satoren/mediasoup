//! WebRtcTransport, which talks with an ICE and DTLS endpoint.

use super::srtp_endpoint::{encrypt_rtcp, encrypt_rtp, receive_rtcp, receive_rtp};
use super::{SendOutcome, TransportEvent};
use crate::channel::ResponseData;
use crate::error::{ms_new_error, ms_new_type_error, Result};
use crate::fbs::channel::{ChannelNotificationBody, ChannelRequestResponseBody};
use crate::fbs::rtc as fbs;
use crate::logger::{ms_debug_tag, ms_error, ms_warn_tag};
use crate::net::{PacketSource, SocketId};
use crate::rtc::consts::{INCOMING_RTCP_PACKET_MAX_SIZE, INCOMING_RTP_PACKET_MAX_SIZE};
use crate::rtc::dtls::{is_dtls, DtlsEvent, DtlsRole, DtlsState, DtlsTransport, SrtpKeys};
use crate::rtc::ecn::Ecn;
use crate::rtc::ice::{IceServer, IceServerEvent, IceState, StunPacket};
use crate::rtc::keys::{RouterKey, TransportKey};
use crate::rtc::port_manager::Protocol;
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::srtp::SrtpSession;
use crate::rtc::stats::Stats;
use crate::rtc::transport_tuple::TransportTuple;
use crate::rtc::web_rtc_listener::{CandidateOptions, WebRtcListener};
use crate::shared::{Shared, SocketOwner};
use crate::types::{
    DtlsFingerprint, DtlsParameters, IceCandidate, IceParameters, IceRole, TransportBaseDump,
    TransportStats, WebRtcTransportDump,
};
use crate::utils::crypto::random_string;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::WebRtcTransport";

const ICE_CREDENTIAL_LEN: usize = 32;

struct SrtpSessions {
    send: SrtpSession,
    recv: SrtpSession,
}

pub(crate) struct WebRtcTransport {
    id: String,
    key: (RouterKey, TransportKey),
    shared: Rc<Shared>,
    /// It is shared with others if it belongs to a WebRtcServer.
    listener: Rc<WebRtcListener>,
    candidates: Vec<IceCandidate>,
    ice: IceServer,
    dtls: DtlsTransport,
    /// The one that must be used, or 'auto' while the remote one is not known.
    dtls_role: DtlsRole,
    connect_called: bool,
    srtp: Option<SrtpSessions>,
    /// Those that happened while sending.
    pending_events: Vec<TransportEvent>,
    closed: bool,
}

impl WebRtcTransport {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        id: &str,
        key: (RouterKey, TransportKey),
        options: fbs::WebRtcTransportOptionsRef<'_>,
        now_us: i64,
    ) -> Result<Self> {
        const FUNC: &str = "WebRtcTransport";

        let (listener, candidate_options) = match options.listen()? {
            fbs::WebRtcTransportListenRef::WebRtcTransportListenIndividual(listen) => (
                Rc::new(WebRtcListener::new(
                    shared,
                    listen.listen_infos()?,
                    SocketOwner::Transport(key.0, key.1),
                )?),
                CandidateOptions::default(),
            ),
            fbs::WebRtcTransportListenRef::WebRtcTransportListenServer(listen) => {
                let listener = shared
                    .web_rtc_listeners
                    .borrow()
                    .get(listen.web_rtc_server_id()?)
                    .cloned()
                    .ok_or_else(|| {
                        ms_new_error!(
                            FUNC,
                            "wrong webRtcServerId (no associated WebRtcServer found)"
                        )
                    })?;

                (
                    listener,
                    CandidateOptions {
                        enable_udp: options.enable_udp()?,
                        enable_tcp: options.enable_tcp()?,
                        prefer_udp: options.prefer_udp()?,
                        prefer_tcp: options.prefer_tcp()?,
                    },
                )
            }
        };
        let candidates = listener.candidates(candidate_options);

        if candidates.is_empty() {
            return Err(ms_new_type_error!(FUNC, "empty iceCandidates"));
        }

        let mut this = Self {
            id: id.to_owned(),
            key,
            shared: Rc::clone(shared),
            listener,
            candidates,
            ice: IceServer::new(
                random_string(ICE_CREDENTIAL_LEN),
                random_string(ICE_CREDENTIAL_LEN),
                options.ice_consent_timeout()?,
            ),
            dtls: DtlsTransport::new(Rc::clone(&shared.dtls_context), now_us),
            dtls_role: DtlsRole::Auto,
            connect_called: false,
            srtp: None,
            pending_events: Vec::new(),
            closed: false,
        };

        this.listener.add_transport(key, id);
        this.process(now_us);

        Ok(this)
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.is_ice_connected() && self.dtls.state() == DtlsState::Connected
    }

    fn is_ice_connected(&self) -> bool {
        matches!(self.ice.state(), IceState::Connected | IceState::Completed)
    }

    /// Bytes added to each RTP packet by SRTP.
    pub(crate) fn rtp_trailer_len(&self) -> usize {
        self.srtp
            .as_ref()
            .map_or(0, |srtp| srtp.send.rtp_trailer_len())
    }

    /// Bytes added to each RTP packet by SRTP and by the network layers.
    pub(crate) fn packet_overhead(&self) -> usize {
        self.ice
            .selected_tuple()
            .map_or(0, |tuple| tuple.packet_overhead() + self.rtp_trailer_len())
    }

    pub(crate) fn dump(&self, base: TransportBaseDump) -> ResponseData {
        ResponseData::WebRtcTransportDump(Box::new(WebRtcTransportDump {
            base,
            ice_role: IceRole::Controlled,
            ice_parameters: IceParameters {
                username_fragment: self.ice.username_fragment().to_owned(),
                password: self.ice.password().to_owned(),
                ice_lite: true,
            },
            ice_candidates: self.candidates.clone(),
            ice_state: self.ice.state().into(),
            ice_selected_tuple: self.ice.selected_tuple().map(TransportTuple::dump),
            dtls_parameters: DtlsParameters {
                role: Some(self.dtls_role.into()),
                fingerprints: self
                    .shared
                    .dtls_context
                    .fingerprints()
                    .iter()
                    .map(|fingerprint| DtlsFingerprint {
                        algorithm: fingerprint.algorithm.into(),
                        value: fingerprint.value.clone(),
                    })
                    .collect(),
            },
            dtls_state: self.dtls.state().into(),
        }))
    }

    fn ice_parameters(&self) -> fbs::ice::types::IceParameters {
        fbs::ice::types::IceParameters {
            username_fragment: self.ice.username_fragment().to_owned(),
            password: self.ice.password().to_owned(),
            ice_lite: true,
        }
    }

    pub(crate) fn fill_stats(&self, stats: &mut TransportStats) {
        stats.ice_role = Some(IceRole::Controlled);
        stats.ice_local_username_fragment = Some(self.ice.username_fragment().to_owned());
        stats.ice_state = Some(self.ice.state().into());
        stats.selected_tuple_id = self.ice.selected_tuple().and_then(|selected| {
            self.ice
                .tuples()
                .iter()
                .find(|stored| stored.tuple == *selected)
                .map(|stored| stored.stats_id().to_owned())
        });
        stats.selected_tuple_changes = Some(self.ice.selected_tuple_changes());
        stats.dtls_state = Some(self.dtls.state().into());
        stats.dtls_role = Some(self.dtls.local_role().unwrap_or(DtlsRole::Auto).into());
        stats.tls_version = self.dtls.negotiated_version();
        stats.dtls_cipher = self.dtls.negotiated_cipher().map(str::to_owned);
        stats.tls_group = self.dtls.negotiated_group().map(str::to_owned);
        stats.local_certificate_id = Some(self.dtls.local_certificate().stats_id.clone());
        stats.remote_certificate_id = self
            .dtls
            .remote_certificate()
            .map(|certificate| certificate.stats_id.clone());
        stats.srtp_cipher = self
            .srtp
            .as_ref()
            .map(|srtp| srtp.send.crypto_suite().into());
    }

    /// Stats objects other than the one of the Transport.
    pub(crate) fn stats(&self, timestamp: i64, transport_stats_id: &str) -> Vec<Stats> {
        let local = self.dtls.local_certificate();
        let mut stats: Vec<_> = self
            .ice
            .tuples()
            .iter()
            .map(|stored| Stats::Tuple(stored.stats(timestamp, transport_stats_id, None)))
            .collect();
        // NOTE: A remote certificate equal to the local one is the same stats object.
        let remote = self
            .dtls
            .remote_certificate()
            .filter(|remote| remote.fingerprint.value != local.fingerprint.value);

        stats.extend(
            [Some(local), remote]
                .into_iter()
                .flatten()
                .map(|certificate| Stats::Certificate(certificate.stats(timestamp))),
        );
        stats
    }

    pub(crate) fn connect(
        &mut self,
        body: fbs::WebRtcTransportConnectRequestRef<'_>,
        now_us: i64,
    ) -> Result<ChannelRequestResponseBody> {
        const FUNC: &str = "HandleRequest";

        if self.connect_called {
            return Err(ms_new_error!(FUNC, "connect() already called"));
        }

        let parameters = body.dtls_parameters()?;
        // NOTE: Just take the first fingerprint.
        let fingerprint = parameters
            .fingerprints()?
            .get(0)
            .ok_or_else(|| ms_new_type_error!(FUNC, "empty dtlsParameters.fingerprints array"))??
            .try_into()?;

        self.dtls_role = match parameters.role()? {
            DtlsRole::Client => DtlsRole::Server,
            // If the remote one is 'auto' we become client since we are ICE controlled.
            DtlsRole::Server | DtlsRole::Auto => DtlsRole::Client,
        };
        self.connect_called = true;

        if self.dtls.set_remote_fingerprint(fingerprint) {
            self.may_run_dtls(now_us);
        }

        self.process(now_us);

        Ok(ChannelRequestResponseBody::WebRtcTransportConnectResponse(
            Box::new(fbs::WebRtcTransportConnectResponse {
                dtls_local_role: self.dtls_role,
            }),
        ))
    }

    pub(crate) fn restart_ice(&mut self, now_us: i64) -> ChannelRequestResponseBody {
        self.ice.restart_ice(
            random_string(ICE_CREDENTIAL_LEN),
            random_string(ICE_CREDENTIAL_LEN),
            now_us,
        );
        self.process(now_us);

        ChannelRequestResponseBody::WebRtcTransportRestartIceResponse(Box::new(
            fbs::WebRtcTransportRestartIceResponse {
                ice_parameters: Box::new(self.ice_parameters()),
            },
        ))
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.ice
            .next_timeout()
            .into_iter()
            .chain(self.dtls.next_timeout())
            .min()
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        self.ice.handle_timeout(now_us);
        self.dtls.handle_timeout(now_us);
        self.process(now_us);
    }

    /// What happened since the last call.
    pub(crate) fn take_events(&mut self) -> Vec<TransportEvent> {
        std::mem::take(&mut self.pending_events)
    }

    pub(crate) fn handle_packet(
        &mut self,
        source: &PacketSource,
        ecn: Ecn,
        data: &[u8],
        now_us: i64,
    ) {
        let tuple = self.listener.tuple(source);

        // NOTE: STUN packets do not count in the statistics.
        if StunPacket::is_stun(data) {
            if let Some(packet) = StunPacket::parse(data) {
                self.ice.process_stun_packet(&packet, &tuple, now_us);
            }
        } else if rtcp::is_rtcp(data) {
            self.data_received(data);
            self.handle_rtcp(&tuple, data);
        } else if Packet::is_rtp(data) {
            self.data_received(data);
            self.handle_rtp(&tuple, ecn, data);
        } else if is_dtls(data) {
            self.data_received(data);
            self.handle_dtls(&tuple, data, now_us);
        }

        self.process(now_us);
    }

    pub(crate) fn handle_connection_closed(&mut self, socket_id: SocketId, now_us: i64) {
        let tuple = self
            .ice
            .tuples()
            .iter()
            .find(|stored| stored.tuple.socket_id() == socket_id)
            .map(|stored| stored.tuple.clone());

        if let Some(tuple) = tuple {
            self.ice.remove_tuple(&tuple, now_us);
            self.process(now_us);
        }
    }

    fn data_received(&mut self, data: &[u8]) {
        self.pending_events
            .push(TransportEvent::PacketReceived(data.len()));
    }

    fn handle_dtls(&mut self, tuple: &TransportTuple, data: &[u8], now_us: i64) {
        const FUNC: &str = "OnDtlsDataReceived";

        if !self.ice.is_valid_tuple(tuple) {
            ms_warn_tag!(
                Dtls,
                FUNC,
                "ignoring DTLS data coming from an invalid tuple"
            );
        } else if matches!(
            self.dtls.state(),
            DtlsState::Connecting | DtlsState::Connected
        ) {
            // Trick for clients performing aggressive ICE regardless we are ICE-Lite. Only done if the
            // data is authenticated, since the source address of a valid tuple can be spoofed.
            if self.dtls.process_dtls_data(data, now_us) {
                self.ice.may_force_selected_tuple(tuple);
            }
        } else {
            ms_warn_tag!(
                Dtls,
                FUNC,
                "Transport is not 'connecting' or 'connected', ignoring received DTLS data"
            );
        }
    }

    fn handle_rtp(&mut self, tuple: &TransportTuple, ecn: Ecn, data: &[u8]) {
        const FUNC: &str = "OnRtpDataReceived";

        if data.len() > INCOMING_RTP_PACKET_MAX_SIZE {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "ignoring RTP packet exceeding maximum size [len:{}, max \
                 len:{INCOMING_RTP_PACKET_MAX_SIZE}]",
                data.len()
            );

            return;
        }

        let Some(srtp) = self
            .srtp
            .as_mut()
            .filter(|_| self.dtls.state() == DtlsState::Connected)
        else {
            ms_debug_tag!(Dtls, FUNC, "ignoring RTP packet while DTLS not connected");

            return;
        };

        if !self.ice.is_valid_tuple(tuple) {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "ignoring RTP packet coming from an invalid tuple"
            );

            return;
        }

        if let Some(packet) = receive_rtp(Some(&mut srtp.recv), data, &mut self.pending_events) {
            // Trick for clients performing aggressive ICE regardless we are ICE-Lite.
            self.ice.may_force_selected_tuple(tuple);
            self.pending_events
                .push(TransportEvent::Rtp { packet, ecn });
        }
    }

    fn handle_rtcp(&mut self, tuple: &TransportTuple, data: &[u8]) {
        const FUNC: &str = "OnRtcpDataReceived";

        if data.len() > INCOMING_RTCP_PACKET_MAX_SIZE {
            ms_warn_tag!(
                Rtcp,
                FUNC,
                "ignoring RTCP packet exceeding maximum size [len:{}, max \
                 len:{INCOMING_RTCP_PACKET_MAX_SIZE}]",
                data.len()
            );

            return;
        }

        let Some(srtp) = self
            .srtp
            .as_mut()
            .filter(|_| self.dtls.state() == DtlsState::Connected)
        else {
            ms_debug_tag!(Dtls, FUNC, "ignoring RTCP packet while DTLS not connected");

            return;
        };

        if !self.ice.is_valid_tuple(tuple) {
            ms_warn_tag!(
                Rtcp,
                FUNC,
                "ignoring RTCP packet coming from an invalid tuple"
            );

            return;
        }

        if let Some(packet) = receive_rtcp(Some(&mut srtp.recv), data) {
            // Trick for clients performing aggressive ICE regardless we are ICE-Lite.
            self.ice.may_force_selected_tuple(tuple);
            self.pending_events.push(TransportEvent::Rtcp(packet));
        }
    }

    /// Runs DTLS if ICE is ready and it is not running yet in the wanted role.
    fn may_run_dtls(&mut self, now_us: i64) {
        if self.ice.selected_tuple().is_none()
            || !self.is_ice_connected()
            || self.dtls.local_role() == Some(self.dtls_role)
        {
            return;
        }

        if self.dtls_role == DtlsRole::Auto {
            ms_debug_tag!(
                Dtls,
                "MayRunDtlsTransport",
                "transition from DTLS local role 'auto' to 'server' and running DTLS transport"
            );
            self.dtls_role = DtlsRole::Server;
        }

        self.dtls.run(self.dtls_role, now_us);
    }

    /// Handles everything that ICE and DTLS have to tell.
    fn process(&mut self, now_us: i64) {
        loop {
            if let Some(event) = self.ice.poll_event() {
                self.handle_ice_event(event, now_us);
            } else if let Some(event) = self.dtls.poll_event() {
                self.handle_dtls_event(event);
            } else {
                break;
            }
        }
    }

    fn handle_ice_event(&mut self, event: IceServerEvent, now_us: i64) {
        let net = &self.shared.net;

        match event {
            // NOTE: STUN packets do not count in the statistics.
            IceServerEvent::SendStunPacket { packet, tuple } => {
                net.send(
                    tuple.socket_id(),
                    tuple.remote_address(),
                    Ecn::NotEct,
                    &packet,
                );
            }
            IceServerEvent::LocalUsernameFragmentAdded(fragment) => {
                self.listener.add_username_fragment(fragment, self.key);
            }
            IceServerEvent::LocalUsernameFragmentRemoved(fragment) => {
                self.listener.remove_username_fragment(&fragment);
            }
            IceServerEvent::TupleAdded(tuple) => {
                if tuple.protocol() == Protocol::Tcp {
                    net.validate_tcp_connection(tuple.socket_id());
                }

                self.listener.add_tuple(tuple, self.key);
            }
            IceServerEvent::TupleRemoved(tuple) => {
                self.listener.remove_tuple(&tuple, self.key);

                if tuple.protocol() == Protocol::Tcp {
                    net.close(tuple.socket_id(), now_us);
                }
            }
            IceServerEvent::SelectedTuple(tuple) => {
                self.notify(
                    ChannelNotificationBody::WebRtcTransportIceSelectedTupleChange(Box::new(
                        fbs::WebRtcTransportIceSelectedTupleChangeNotification {
                            tuple: Box::new(tuple.to_fbs()),
                        },
                    )),
                );
                // The new path may differ in IP version or in protocol.
                self.pending_events.push(TransportEvent::PathChanged);
            }
            IceServerEvent::Connected => {
                self.notify_ice_state(IceState::Connected);
                self.ice_connected(now_us);
            }
            IceServerEvent::Completed => {
                self.notify_ice_state(IceState::Completed);
                self.ice_connected(now_us);
            }
            IceServerEvent::Disconnected => {
                self.notify_ice_state(IceState::Disconnected);

                if self.dtls.state() == DtlsState::Connected {
                    self.pending_events.push(TransportEvent::Disconnected);
                }
            }
        }
    }

    fn ice_connected(&mut self, now_us: i64) {
        self.may_run_dtls(now_us);

        // It may be connected since before ICE was disconnected.
        if self.dtls.state() == DtlsState::Connected {
            self.pending_events.push(TransportEvent::Connected);
        }
    }

    fn handle_dtls_event(&mut self, event: DtlsEvent) {
        const FUNC: &str = "OnDtlsTransportEvent";

        match event {
            DtlsEvent::Connecting => self.notify_dtls_state(DtlsState::Connecting, None),
            DtlsEvent::Connected(keys) => {
                self.srtp = match create_srtp_sessions(&keys) {
                    Ok(sessions) => Some(sessions),
                    Err(error) => {
                        ms_error!(FUNC, "error creating SRTP sessions: {error}");

                        None
                    }
                };

                if self.srtp.is_some() {
                    let certificate = self
                        .dtls
                        .remote_certificate()
                        .map(|certificate| certificate.pem.clone());

                    self.notify_dtls_state(DtlsState::Connected, certificate);
                    self.pending_events.push(TransportEvent::Connected);
                }
            }
            DtlsEvent::Failed => {
                ms_warn_tag!(Dtls, FUNC, "DTLS failed");
                self.notify_dtls_state(DtlsState::Failed, None);
            }
            DtlsEvent::Closed => {
                ms_warn_tag!(Dtls, FUNC, "DTLS remotely closed");
                self.notify_dtls_state(DtlsState::Closed, None);
                self.pending_events.push(TransportEvent::Disconnected);
            }
            DtlsEvent::SendData(data) => match self.ice.selected_tuple() {
                Some(tuple) => {
                    self.shared.net.send(
                        tuple.socket_id(),
                        tuple.remote_address(),
                        Ecn::NotEct,
                        &data,
                    );
                    self.pending_events
                        .push(TransportEvent::PacketSent(data.len()));
                }
                None => ms_warn_tag!(Dtls, FUNC, "no selected tuple set, cannot send DTLS packet"),
            },
            DtlsEvent::ApplicationData(data) => {
                self.pending_events.push(TransportEvent::Sctp(data));
            }
        }
    }

    pub(crate) fn send_rtp(&mut self, ecn: Ecn, data: &mut Vec<u8>) -> SendOutcome {
        let Some((srtp, tuple)) = self.sending_path() else {
            return SendOutcome::NotConnected;
        };

        if !encrypt_rtp(srtp, data) {
            return SendOutcome::EncryptionFailed;
        }

        super::send(&self.shared, &tuple, ecn, data)
    }

    pub(crate) fn send_rtcp(&mut self, mut data: Vec<u8>) -> SendOutcome {
        let Some((srtp, tuple)) = self.sending_path() else {
            return SendOutcome::NotConnected;
        };

        if !encrypt_rtcp(srtp, &mut data) {
            return SendOutcome::EncryptionFailed;
        }

        super::send(&self.shared, &tuple, Ecn::NotEct, &data)
    }

    fn sending_path(&mut self) -> Option<(&mut SrtpSession, TransportTuple)> {
        if !self.is_connected() {
            return None;
        }

        let tuple = self.ice.selected_tuple()?.clone();

        Some((&mut self.srtp.as_mut()?.send, tuple))
    }

    pub(crate) fn send_sctp(&mut self, data: &[u8], now_us: i64) {
        if !self.is_connected() {
            ms_warn_tag!(Sctp, "SendData", "not connected, cannot send SCTP data");

            return;
        }

        self.dtls.send_application_data(data);
        self.process(now_us);
    }

    pub(crate) fn recv_stream_closed(&mut self, ssrc: u32) {
        if let Some(srtp) = &mut self.srtp {
            srtp.recv.remove_stream(ssrc);
        }
    }

    pub(crate) fn send_stream_closed(&mut self, ssrc: u32) {
        if let Some(srtp) = &mut self.srtp {
            srtp.send.remove_stream(ssrc);
        }
    }

    /// Tells the remote side that it is being closed.
    pub(crate) fn close(&mut self, now_us: i64) {
        if self.closed {
            return;
        }

        self.closed = true;
        // NOTE: DTLS must go first since it needs the selected tuple to send its alert.
        self.dtls.close();
        self.process(now_us);
        self.ice.close();
        self.process(now_us);
        self.listener.remove_transport(self.key);
    }

    fn notify_ice_state(&self, ice_state: IceState) {
        self.notify(ChannelNotificationBody::WebRtcTransportIceStateChange(
            Box::new(fbs::WebRtcTransportIceStateChangeNotification { ice_state }),
        ));
    }

    fn notify_dtls_state(&self, dtls_state: DtlsState, remote_cert: Option<String>) {
        self.notify(ChannelNotificationBody::WebRtcTransportDtlsStateChange(
            Box::new(fbs::WebRtcTransportDtlsStateChangeNotification {
                dtls_state,
                remote_cert,
            }),
        ));
    }

    fn notify(&self, body: ChannelNotificationBody) {
        if !self.closed {
            self.shared.channel.notify(self.id.clone(), body);
        }
    }
}

impl Drop for WebRtcTransport {
    fn drop(&mut self) {
        // NOTE: Needed if it could not be fully created. Otherwise it is already closed.
        self.close(self.shared.clock.now_us());
    }
}

fn create_srtp_sessions(keys: &SrtpKeys) -> Result<SrtpSessions> {
    Ok(SrtpSessions {
        send: SrtpSession::new(keys.crypto_suite, &keys.local_key)?,
        recv: SrtpSession::new(keys.crypto_suite, &keys.remote_key)?,
    })
}
