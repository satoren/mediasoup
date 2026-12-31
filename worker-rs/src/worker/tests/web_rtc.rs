use super::*;
use crate::rtc::dtls::{DtlsEvent, DtlsRole, DtlsState, DtlsTransport};
use crate::rtc::ice::{IceState, StunClass, StunPacket, StunPacketBuilder};
use crate::types::TransportStatsDtlsRole;
use rtc::dtls::types::{DtlsFingerprint, DtlsFingerprintAlgorithm, DtlsParameters};
use rtc::ice::types::IceParameters;
use rtc::rtp::types::{
    MediaKind, RtcpParameters, RtpCodecParameters, RtpEncodingParameters, RtpParameters,
};
use rtc::WebRtcTransportListen as Listen;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use ErrorKind::{Generic, Type};

const RTP: [u8; 14] = [0x80, 100, 0, 1, 0, 0, 0, 1, 0, 0, 0, 9, 1, 2];

pub(super) fn individual(listen_infos: Vec<ListenInfo>) -> Listen {
    Listen::WebRtcTransportListenIndividual(Box::new(rtc::WebRtcTransportListenIndividual {
        listen_infos,
    }))
}

fn server(id: &str) -> Listen {
    Listen::WebRtcTransportListenServer(Box::new(rtc::WebRtcTransportListenServer {
        web_rtc_server_id: id.to_owned(),
    }))
}

pub(super) fn options(listen: Listen) -> rtc::WebRtcTransportOptions {
    rtc::WebRtcTransportOptions {
        base: transport_options(),
        listen,
        enable_udp: true,
        enable_tcp: true,
        prefer_udp: false,
        prefer_tcp: false,
        ice_consent_timeout: 30,
    }
}

fn ice_state(ice_state: IceState) -> Notification {
    Notification::WebRtcTransportIceStateChange(Box::new(
        rtc::WebRtcTransportIceStateChangeNotification { ice_state },
    ))
}

fn dtls_state(dtls_state: DtlsState, remote_cert: Option<String>) -> Notification {
    Notification::WebRtcTransportDtlsStateChange(Box::new(
        rtc::WebRtcTransportDtlsStateChangeNotification {
            dtls_state,
            remote_cert,
        },
    ))
}

impl Tester {
    pub(super) fn try_web_rtc(
        &mut self,
        id: &str,
        options: rtc::WebRtcTransportOptions,
    ) -> Reply<types::WebRtcTransportDump> {
        let request = Request::RouterCreateWebRtcTransport(Box::new(
            rtc::RouterCreateWebRtcTransportRequest {
                transport_id: id.to_owned(),
                options: Box::new(options),
            },
        ));

        self.request("router", request)?;

        match self.last_data.take() {
            Some(ResponseData::WebRtcTransportDump(dump)) => Ok(*dump),
            other => panic!("not a dump: {other:?}"),
        }
    }

    pub(super) fn create_web_rtc(
        &mut self,
        id: &str,
        listen: Listen,
    ) -> types::WebRtcTransportDump {
        self.try_web_rtc(id, options(listen)).unwrap()
    }

    pub(super) fn web_rtc_dump(&mut self, id: &str) -> types::WebRtcTransportDump {
        match self.data(id, Request::TransportDump(Box::default())) {
            ResponseData::WebRtcTransportDump(dump) => *dump,
            other => panic!("not a dump: {other:?}"),
        }
    }

    fn create_server(&mut self, listen_infos: Vec<ListenInfo>) {
        self.ok(
            "",
            Request::WorkerCreateWebRtcServer(Box::new(fbs::WorkerCreateWebRtcServerRequest {
                web_rtc_server_id: "server".to_owned(),
                listen_infos,
            })),
        );
    }

    fn server_dump(&mut self) -> types::WebRtcServerDump {
        match self.data("server", Request::WebRtcServerDump(Box::default())) {
            ResponseData::WebRtcServerDump(dump) => *dump,
            other => panic!("not a dump: {other:?}"),
        }
    }

    pub(super) fn connect(
        &mut self,
        id: &str,
        role: DtlsRole,
        fingerprints: Vec<DtlsFingerprint>,
    ) -> Reply<DtlsRole> {
        let response = self.request(
            id,
            Request::WebRtcTransportConnect(Box::new(rtc::WebRtcTransportConnectRequest {
                dtls_parameters: Box::new(DtlsParameters { fingerprints, role }),
            })),
        )?;

        match response {
            Some(Response::WebRtcTransportConnectResponse(response)) => {
                Ok(response.dtls_local_role)
            }
            other => panic!("wrong response: {other:?}"),
        }
    }

    /// Producer for `RTP`.
    fn produce_audio(&mut self, id: &str) {
        self.ok(
            id,
            Request::TransportProduce(Box::new(rtc::TransportProduceRequest {
                producer_id: "p".to_owned(),
                kind: MediaKind::Audio,
                rtp_parameters: Box::new(RtpParameters {
                    codecs: vec![RtpCodecParameters {
                        mime_type: "audio/opus".to_owned(),
                        payload_type: 100,
                        clock_rate: 48000,
                        ..Default::default()
                    }],
                    encodings: vec![RtpEncodingParameters {
                        ssrc: Some(9),
                        ..Default::default()
                    }],
                    rtcp: Box::new(RtcpParameters {
                        cname: Some("cname".to_owned()),
                        reduced_size: true,
                    }),
                    ..Default::default()
                }),
                rtp_mapping: Box::new(rtc::ProducerRtpMapping {
                    codecs: vec![rtc::ProducerRtpCodecMapping {
                        payload_type: 100,
                        mapped_payload_type: 100,
                    }],
                    encodings: vec![rtc::ProducerRtpEncodingMapping {
                        ssrc: Some(9),
                        mapped_ssrc: 1009,
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            })),
        );
    }

    fn restart_ice(&mut self, id: &str) -> IceParameters {
        match self.ok(id, Request::WebRtcTransportRestartIce(Box::default())) {
            Some(Response::WebRtcTransportRestartIceResponse(response)) => *response.ice_parameters,
            other => panic!("wrong response: {other:?}"),
        }
    }

    /// Connects the given client to the Transport. The Worker is the DTLS server.
    pub(super) fn connect_client(&mut self, id: &str, client: &mut Client) {
        let fingerprint = client.dtls.local_certificate().fingerprint.clone();

        assert_eq!(
            self.connect(id, DtlsRole::Client, vec![fingerprint]),
            Ok(DtlsRole::Server)
        );
        client.bind();
        client.dtls.run(DtlsRole::Client, client.now_us);
        self.run_until(|_| {
            client.process();
            client.srtp.is_some().then_some(())
        });
        // In DTLS 1.3 the client is connected before the server.
        self.run_until(|this| {
            (this.web_rtc_dump(id).dtls_state == types::DtlsState::Connected).then_some(())
        });
    }
}

enum Socket {
    Udp(UdpSocket),
    /// With what was received and not processed yet.
    Tcp(TcpStream, Vec<u8>),
}

/// Remote ICE and DTLS endpoint.
pub(super) struct Client {
    socket: Socket,
    ice: IceParameters,
    pub(super) dtls: DtlsTransport,
    pub(super) now_us: i64,
    /// Class and error code of the received STUN packets.
    stun: Vec<(StunClass, Option<u16>)>,
    /// Set once DTLS is connected.
    pub(super) srtp: Option<SrtpPeer>,
    pub(super) application_data: Vec<Vec<u8>>,
    closed: bool,
    failed: bool,
}

impl Client {
    pub(super) fn new(dump: &types::WebRtcTransportDump, protocol: Protocol) -> Self {
        Self::with_dtls_context(dump, protocol, Rc::new(DtlsContext::generate().unwrap()))
    }

    pub(super) fn with_dtls_context(
        dump: &types::WebRtcTransportDump,
        protocol: Protocol,
        dtls_context: Rc<DtlsContext>,
    ) -> Self {
        let transport_protocol = match protocol {
            Protocol::Udp => types::TransportProtocol::Udp,
            Protocol::Tcp => types::TransportProtocol::Tcp,
        };
        let candidate = dump
            .ice_candidates
            .iter()
            .find(|candidate| candidate.protocol == transport_protocol)
            .unwrap();
        let address = SocketAddr::from(([127, 0, 0, 1], candidate.port));
        let socket = match protocol {
            Protocol::Udp => {
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();

                socket.connect(address).unwrap();
                socket.set_nonblocking(true).unwrap();
                Socket::Udp(socket)
            }
            Protocol::Tcp => {
                let stream = TcpStream::connect(address).unwrap();

                stream.set_nonblocking(true).unwrap();
                Socket::Tcp(stream, Vec::new())
            }
        };
        let now_us = 1_000_000;
        let mut dtls = DtlsTransport::new(dtls_context, now_us);

        let fingerprint = dump
            .dtls_parameters
            .fingerprints
            .iter()
            .find(|fingerprint| fingerprint.algorithm == types::DtlsFingerprintAlgorithm::Sha256)
            .unwrap();

        assert!(dtls.set_remote_fingerprint(DtlsFingerprint {
            algorithm: DtlsFingerprintAlgorithm::Sha256,
            value: fingerprint.value.clone(),
        }));

        Self {
            socket,
            ice: IceParameters {
                username_fragment: dump.ice_parameters.username_fragment.clone(),
                password: dump.ice_parameters.password.clone(),
                ice_lite: dump.ice_parameters.ice_lite,
            },
            dtls,
            now_us,
            stun: Vec::new(),
            srtp: None,
            application_data: Vec::new(),
            closed: false,
            failed: false,
        }
    }

    /// Leaves the current socket, which closes it.
    pub(super) fn change_socket(&mut self, dump: &types::WebRtcTransportDump, protocol: Protocol) {
        self.socket = Self::new(dump, protocol).socket;
    }

    fn port(&self) -> u16 {
        match &self.socket {
            Socket::Udp(socket) => socket.local_addr(),
            Socket::Tcp(stream, _) => stream.local_addr(),
        }
        .unwrap()
        .port()
    }

    pub(super) fn send(&mut self, data: &[u8]) {
        match &mut self.socket {
            Socket::Udp(socket) => {
                socket.send(data).unwrap();
            }
            Socket::Tcp(stream, _) => {
                stream
                    .write_all(&[&(data.len() as u16).to_be_bytes(), data].concat())
                    .unwrap();
            }
        }
    }

    fn binding_request(&self) -> StunPacketBuilder {
        StunPacketBuilder::request(1)
            .username(&format!("{}:client", self.ice.username_fragment))
            .priority(1)
            .ice_controlling(1)
    }

    /// Sends a Binding Request that nominates the address of the client.
    pub(super) fn bind(&mut self) {
        let packet = self
            .binding_request()
            .use_candidate()
            .protect(Some(&self.ice.password));

        self.send(&packet);
    }

    fn receive(&mut self) -> Vec<Vec<u8>> {
        let mut buffer = [0; 65536];
        let mut packets = Vec::new();

        match &mut self.socket {
            Socket::Udp(socket) => {
                while let Ok(len) = socket.recv(&mut buffer) {
                    packets.push(buffer[..len].to_vec());
                }
            }
            Socket::Tcp(stream, received) => {
                while let Ok(len @ 1..) = stream.read(&mut buffer) {
                    received.extend_from_slice(&buffer[..len]);
                }

                while let Some(prefix) = received.first_chunk::<2>() {
                    let end = 2 + usize::from(u16::from_be_bytes(*prefix));

                    if received.len() < end {
                        break;
                    }

                    packets.push(received.drain(..end).skip(2).collect());
                }
            }
        }

        packets
    }

    /// Handles everything received, and sends what DTLS has to send.
    pub(super) fn process(&mut self) {
        for packet in self.receive() {
            if let Some(stun) = StunPacket::parse(&packet) {
                self.stun
                    .push((stun.class(), stun.error_code().map(|(code, _)| code)));
            } else if !self.srtp.as_mut().is_some_and(|srtp| srtp.receive(&packet)) {
                self.dtls.process_dtls_data(&packet, self.now_us);
            }
        }

        while let Some(event) = self.dtls.poll_event() {
            match event {
                DtlsEvent::Connected(keys) => {
                    self.srtp = Some(SrtpPeer::new(
                        keys.crypto_suite,
                        &keys.local_key,
                        &keys.remote_key,
                    ));
                }
                DtlsEvent::SendData(data) => self.send(&data),
                DtlsEvent::ApplicationData(data) => self.application_data.push(data),
                DtlsEvent::Closed => self.closed = true,
                DtlsEvent::Connecting => {}
                DtlsEvent::Failed => self.failed = true,
            }
        }
    }
}

#[test]
fn server_candidates() {
    let mut tester = Tester::new();
    let info = |protocol, announced_address: Option<&str>, expose_internal_ip| ListenInfo {
        announced_address: announced_address.map(str::to_owned),
        expose_internal_ip,
        ..listen_info(protocol)
    };

    tester.create_server(vec![
        info(Protocol::Udp, None, true),
        info(Protocol::Tcp, Some("foo.bar"), false),
        info(Protocol::Udp, Some("9.9.9.1"), true),
        info(Protocol::Tcp, Some(""), true),
    ]);

    let server_dump = tester.server_dump();
    let priority = |local_preference: u32| (64 << 24) + (local_preference << 8) + 255;
    let (udp, tcp) = (types::TransportProtocol::Udp, types::TransportProtocol::Tcp);

    assert_eq!(server_dump.udp_sockets.len(), 2);
    assert_eq!(server_dump.tcp_servers.len(), 2);

    for (i, (enable_udp, enable_tcp, prefer_udp, prefer_tcp, expected)) in [
        (
            true,
            true,
            false,
            false,
            vec![
                (udp, "127.0.0.1", priority(10000)),
                (tcp, "foo.bar", priority(9900)),
                (udp, "9.9.9.1", priority(9800)),
                (udp, "127.0.0.1", priority(9800) - 1000),
                (tcp, "127.0.0.1", priority(9700)),
            ],
        ),
        (
            true,
            false,
            true,
            false,
            vec![
                (udp, "127.0.0.1", priority(11000)),
                (udp, "9.9.9.1", priority(10800)),
                (udp, "127.0.0.1", priority(10800) - 1000),
            ],
        ),
        (
            false,
            true,
            true,
            true,
            vec![
                (tcp, "foo.bar", priority(10900)),
                (tcp, "127.0.0.1", priority(10700)),
            ],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let dump = tester
            .try_web_rtc(
                &format!("t{i}"),
                rtc::WebRtcTransportOptions {
                    enable_udp,
                    enable_tcp,
                    prefer_udp,
                    prefer_tcp,
                    ..options(server("server"))
                },
            )
            .unwrap();
        let candidates: Vec<_> = dump
            .ice_candidates
            .iter()
            .map(|candidate| {
                (
                    candidate.protocol,
                    candidate.address.as_str(),
                    candidate.priority,
                )
            })
            .collect();

        assert_eq!(candidates, expected);
        assert_eq!(dump.ice_state, types::IceState::New);
        assert_eq!(dump.dtls_state, types::DtlsState::New);
        assert_eq!(dump.dtls_parameters.role, Some(types::DtlsRole::Auto));
    }

    for (options, kind, text) in [
        (
            rtc::WebRtcTransportOptions {
                enable_udp: false,
                enable_tcp: false,
                ..options(server("server"))
            },
            Type,
            "empty iceCandidates",
        ),
        (
            options(server("other")),
            Generic,
            "wrong webRtcServerId (no associated WebRtcServer found)",
        ),
        (
            options(individual(vec![listen_info(Protocol::Udp); 101])),
            Type,
            "too many listenInfos [max:100]",
        ),
    ] {
        assert_error(tester.try_web_rtc("t", options), kind, text);
    }

    let mut server_dump = tester.server_dump();

    server_dump.webrtc_transport_ids.sort();
    assert_eq!(server_dump.webrtc_transport_ids, ["t0", "t1", "t2"]);
    assert_eq!(server_dump.local_ice_username_fragments.len(), 3);

    // Closing the server closes its Transports.
    tester.ok(
        "",
        Request::WorkerCloseWebRtcServer(Box::new(fbs::WorkerCloseWebRtcServerRequest {
            web_rtc_server_id: "server".to_owned(),
        })),
    );
    assert_eq!(tester.router_dump().transport_ids, [""; 0]);
    assert_error(
        tester.request("t0", Request::TransportDump(Box::default())),
        ErrorKind::NotFound,
        "Channel request handler with ID t0 not found [method:transport.dump]",
    );
}

#[test]
fn whole_connection() {
    let mut tester = Tester::new();
    let dump = tester.create_web_rtc("t", individual(vec![listen_info(Protocol::Udp)]));
    let mut client = Client::new(&dump, Protocol::Udp);
    let fingerprint = client.dtls.local_certificate().fingerprint.clone();

    // It can be connected after a wrong attempt.
    assert_error(
        tester.connect("t", DtlsRole::Client, vec![]),
        Type,
        "empty dtlsParameters.fingerprints array",
    );
    tester.take_sent();

    // Nothing but STUN with a proper password is handled.
    let password = std::mem::replace(&mut client.ice.password, "wrong".to_owned());

    client.send(&RTP);
    client.send(&[22; 50]);
    client.bind();
    client.ice.password = password;
    tester.run_until(|_| {
        client.process();
        (client.stun.len() == 1).then_some(())
    });
    assert_eq!(client.stun, [(StunClass::ErrorResponse, Some(401))]);
    assert_eq!(tester.take_notifications("t"), []);

    tester.connect_client("t", &mut client);
    assert_eq!(client.stun[1..], [(StunClass::SuccessResponse, None)]);

    // Order of the notifications.
    let notifications = tester.run_until(|this| {
        this.has_sent(|body| {
            matches!(body, Notification::WebRtcTransportDtlsStateChange(notification)
                if notification.dtls_state == DtlsState::Connected)
        })
        .map(|()| this.take_notifications("t"))
    });
    let tuple = tester.web_rtc_dump("t").ice_selected_tuple.unwrap();

    assert_eq!(tuple.remote_port(), Some(client.port()));

    let tuple = Box::new(rtc::TransportTuple {
        local_address: tuple.local_address().clone(),
        local_port: tuple.local_port(),
        remote_ip: tuple.remote_ip().map(|ip| ip.to_string()),
        remote_port: tuple.remote_port(),
        protocol: Protocol::Udp,
    });

    assert_eq!(
        notifications[..4],
        [
            Notification::WebRtcTransportIceSelectedTupleChange(Box::new(
                rtc::WebRtcTransportIceSelectedTupleChangeNotification { tuple }
            )),
            ice_state(IceState::Completed),
            dtls_state(DtlsState::Connecting, None),
            dtls_state(
                DtlsState::Connected,
                Some(client.dtls.local_certificate().pem.clone())
            ),
        ]
    );
    // Everything after it is about SCTP, which starts once connected.
    assert!(notifications[4..]
        .iter()
        .all(|body| matches!(body, Notification::TransportSctpStateChange(_))));

    let dump = tester.web_rtc_dump("t");

    assert_eq!(dump.ice_state, types::IceState::Completed);
    assert_eq!(dump.dtls_state, types::DtlsState::Connected);
    assert_eq!(dump.dtls_parameters.role, Some(types::DtlsRole::Server));

    // Media, protected with the keys that the client got.
    let srtp = client.srtp.as_mut().unwrap().protect_rtp(&RTP);

    tester.produce_audio("t");
    client.send(&srtp);
    tester.run_until(|this| {
        (this.transport_stats("t").rtp_bytes_received == srtp.len() as u64).then_some(())
    });

    let stats = tester.transport_stats("t");

    assert_eq!(stats.dtls_role, Some(TransportStatsDtlsRole::Server));
    assert_eq!(stats.selected_tuple_changes, Some(1));
    assert!(stats.selected_tuple_id.is_some());
    assert!(stats.remote_certificate_id.is_some());
    assert!(stats.srtp_cipher.is_some());

    // Transport, tuple and both certificates. There is no SCTP one since it is not connected.
    let stats: Vec<_> = tester
        .stats("t")
        .iter()
        .map(std::mem::discriminant)
        .collect();

    assert_eq!(stats.len(), 4);
    assert_eq!(stats[2], stats[3]);

    assert_error(
        tester.connect("t", DtlsRole::Client, vec![fingerprint]),
        Generic,
        "connect() already called",
    );

    // Others cannot disturb it.
    let mut other = Client::new(&dump, Protocol::Udp);

    other.ice.password = "wrong".to_owned();
    other.bind();
    other.send(&srtp);
    tester.run_until(|_| {
        other.process();
        (!other.stun.is_empty()).then_some(())
    });

    let rtcp = client
        .srtp
        .as_mut()
        .unwrap()
        .protect_rtcp(&[0x80, 201, 0, 1, 0, 0, 0, 1]);

    for (packet, log) in [
        (&srtp, "ignoring RTP packet coming from an invalid tuple"),
        (&rtcp, "ignoring RTCP packet coming from an invalid tuple"),
        (
            &vec![22; 50],
            "ignoring DTLS data coming from an invalid tuple",
        ),
    ] {
        other.send(packet);
        tester.run_until_logged(log);
    }

    // The remote side is told about the closure.
    tester.take_sent();
    tester.close_transport("t");
    tester.run_until(|_| {
        client.process();
        client.closed.then_some(())
    });
    assert_eq!(tester.take_notifications("t"), []);
}

#[test]
fn reconnection_over_tcp() {
    let mut tester = Tester::new();

    tester.create_server(vec![listen_info(Protocol::Udp), listen_info(Protocol::Tcp)]);

    let dump = tester.create_web_rtc("t", server("server"));
    let mut client = Client::new(&dump, Protocol::Tcp);

    tester.connect_client("t", &mut client);
    tester.run_until(|this| {
        (this.web_rtc_dump("t").dtls_state == types::DtlsState::Connected).then_some(())
    });
    tester.take_sent();

    // The closure of its connection disconnects ICE, but not DTLS.
    client.change_socket(&dump, Protocol::Udp);
    tester.run_until(|this| {
        (this.web_rtc_dump("t").ice_state == types::IceState::Disconnected).then_some(())
    });
    assert_eq!(
        tester.take_notifications("t"),
        [ice_state(IceState::Disconnected)]
    );
    assert_eq!(tester.web_rtc_dump("t").ice_selected_tuple, None);

    // The previous credentials are valid until the new ones are used.
    let ice_parameters = tester.restart_ice("t");

    assert_ne!(
        ice_parameters.username_fragment,
        dump.ice_parameters.username_fragment
    );
    assert_ne!(ice_parameters.password, dump.ice_parameters.password);
    assert_eq!(tester.server_dump().local_ice_username_fragments.len(), 2);

    let previous = std::mem::replace(&mut client.ice, ice_parameters);

    client.bind();
    tester.run_until(|this| {
        (this.web_rtc_dump("t").ice_state == types::IceState::Completed).then_some(())
    });

    let notifications = tester.take_notifications("t");

    assert!(matches!(
        &notifications[..],
        [Notification::WebRtcTransportIceSelectedTupleChange(change), state]
            if change.tuple.remote_port == Some(client.port())
                && *state == ice_state(IceState::Completed)
    ));

    let server_dump = tester.server_dump();

    assert_eq!(server_dump.local_ice_username_fragments.len(), 1);
    assert_eq!(
        server_dump.local_ice_username_fragments[0].local_ice_username_fragment,
        client.ice.username_fragment
    );

    let mut late = Client::new(&dump, Protocol::Udp);

    late.ice = previous;
    late.bind();
    tester.run_for_a_while();
    late.process();
    assert_eq!(late.stun, []);

    // DTLS goes on working, and tells the closure of the WebRtcServer.
    assert!(!client.closed);
    tester.ok(
        "",
        Request::WorkerCloseWebRtcServer(Box::new(fbs::WorkerCloseWebRtcServerRequest {
            web_rtc_server_id: "server".to_owned(),
        })),
    );
    tester.run_until(|_| {
        client.process();
        client.closed.then_some(())
    });
}

#[test]
fn closed_by_the_remote_side() {
    let mut tester = Tester::new();
    let dump = tester.create_web_rtc("t", individual(vec![listen_info(Protocol::Udp)]));
    let mut client = Client::new(&dump, Protocol::Udp);

    tester.connect_client("t", &mut client);
    tester.run_until(|this| {
        (this.web_rtc_dump("t").dtls_state == types::DtlsState::Connected).then_some(())
    });
    client.dtls.close();
    client.process();
    tester.run_until(|this| {
        (this.web_rtc_dump("t").dtls_state == types::DtlsState::Closed).then_some(())
    });
    assert!(tester
        .take_notifications("t")
        .contains(&dtls_state(DtlsState::Closed, None)));

    // It still handles ICE, but no DTLS.
    client.stun.clear();
    client.bind();
    client.send(&[22; 50]);
    tester.run_until(|_| {
        client.process();
        (!client.stun.is_empty()).then_some(())
    });
    assert_eq!(client.stun, [(StunClass::SuccessResponse, None)]);
}

#[test]
fn dtls_starts_as_soon_as_possible() {
    let mut tester = Tester::new();
    let dump = tester.create_web_rtc("t", individual(vec![listen_info(Protocol::Udp)]));
    let mut client = Client::new(&dump, Protocol::Udp);

    // Without nominating its address.
    let request = client.binding_request().protect(Some(&client.ice.password));

    client.send(&request);
    tester.run_until(|this| {
        (this.web_rtc_dump("t").ice_state == types::IceState::Connected).then_some(())
    });

    // The remote role is not known yet, so it waits for the ClientHello.
    let dump = tester.web_rtc_dump("t");

    assert_eq!(dump.dtls_state, types::DtlsState::Connecting);
    assert_eq!(dump.dtls_parameters.role, Some(types::DtlsRole::Server));
    client.dtls.run(DtlsRole::Client, client.now_us);
    client.process();
    tester.run_for_a_while();
    // The handshake cannot end until the remote fingerprint is given.
    assert_eq!(
        tester.web_rtc_dump("t").dtls_state,
        types::DtlsState::Connecting
    );
    tester.connect_client("t", &mut client);
    assert!(tester
        .take_notifications("t")
        .contains(&ice_state(IceState::Connected)));
}

#[test]
fn dtls_client_role_and_failure() {
    // Whether the fingerprint given to the Worker is the one of the client.
    for is_right in [true, false] {
        let mut tester = Tester::new();
        let dump = tester.create_web_rtc("t", individual(vec![listen_info(Protocol::Udp)]));
        let mut client = Client::new(&dump, Protocol::Udp);
        let other = Client::new(&dump, Protocol::Udp);
        let certificate = if is_right { &client } else { &other }
            .dtls
            .local_certificate()
            .clone();

        // 'auto' would be the same.
        assert_eq!(
            tester.connect("t", DtlsRole::Server, vec![certificate.fingerprint]),
            Ok(DtlsRole::Client)
        );
        client.dtls.run(DtlsRole::Server, client.now_us);
        client.bind();

        let expected = if is_right {
            dtls_state(DtlsState::Connected, Some(certificate.pem))
        } else {
            dtls_state(DtlsState::Failed, None)
        };

        tester.run_until(|this| {
            client.process();
            this.has_sent(|body| *body == expected)
        });
        assert_eq!(
            tester.transport_stats("t").dtls_role,
            // It has none once failed.
            Some(if is_right {
                TransportStatsDtlsRole::Client
            } else {
                TransportStatsDtlsRole::Unknown
            })
        );

        if !is_right {
            // Nothing else can be done with it.
            client.send(&[22; 50]);
            tester.run_until_logged("Transport is not 'connecting' or 'connected'");
            assert_eq!(
                tester.web_rtc_dump("t").dtls_state,
                types::DtlsState::Failed
            );
        }
    }
}

#[test]
fn packets_that_are_ignored() {
    let mut tester = Tester::new();

    tester.create_server(vec![listen_info(Protocol::Udp)]);

    let dump = tester.create_web_rtc("t", server("server"));
    let mut client = Client::new(&dump, Protocol::Udp);
    let rtcp = [&[0x80, 201, 0, 1][..], &[0; 4]].concat();

    for (packet, log) in [
        (
            vec![9; 20],
            "ignoring received non STUN data from unknown tuple",
        ),
        (
            [&[0, 1, 0, 9, 0x21, 0x12, 0xA4, 0x42][..], &[0; 12]].concat(),
            "ignoring wrong STUN packet received",
        ),
        (
            StunPacketBuilder::request(1)
                .username("foo:bar")
                .protect(None),
            "ignoring received STUN packet with unknown remote ICE usernameFragment",
        ),
    ] {
        client.send(&packet);
        tester.run_until_logged(log);
    }

    client.bind();
    tester.run_until(|this| {
        (this.web_rtc_dump("t").ice_state == types::IceState::Completed).then_some(())
    });

    for (packet, log) in [
        (RTP.to_vec(), "ignoring RTP packet while DTLS not connected"),
        (
            rtcp.clone(),
            "ignoring RTCP packet while DTLS not connected",
        ),
        (
            [&RTP[..], &[0; 2048]].concat(),
            "ignoring RTP packet exceeding maximum size",
        ),
        (
            [&rtcp[..], &[0; 2048]].concat(),
            "ignoring RTCP packet exceeding maximum size",
        ),
    ] {
        client.send(&packet);
        tester.run_until_logged(log);
    }

    // All but the STUN ones and those of unknown origin are counted.
    assert_eq!(tester.transport_stats("t").packets_received, 4);
}
