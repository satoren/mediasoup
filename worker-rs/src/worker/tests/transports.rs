use super::*;
use crate::rtc::ecn::Ecn;
use crate::types::TransportStatsSrtpCipher as SrtpCipher;
use base64ct::{Base64, Encoding};
use rtc::srtp::types::{SrtpCryptoSuite, SrtpParameters};
use rtc::PlainTransportConnectRequest as PlainConnect;
use ErrorKind::{Generic, Type};

fn plain_options(comedia: bool) -> rtc::PlainTransportOptions {
    rtc::PlainTransportOptions {
        base: transport_options(),
        listen_info: Box::new(listen_info(Protocol::Udp)),
        comedia,
        ..Default::default()
    }
}

/// Receiver Report without blocks.
const RTCP: [u8; 8] = [0x80, 201, 0, 1, 0, 0, 0, 5];
/// COOKIE ACK chunk.
const SCTP: [u8; 16] = [0x13, 0x88, 0x13, 0x88, 0, 0, 0, 1, 0, 0, 0, 0, 11, 0, 0, 4];
const RTP: [u8; 14] = [0x80, 100, 0, 1, 0, 0, 0, 1, 0, 0, 0, 9, 1, 2];

impl Tester {
    fn try_plain(
        &mut self,
        id: &str,
        options: rtc::PlainTransportOptions,
    ) -> Reply<Option<Response>> {
        self.request(
            "router",
            Request::RouterCreatePlainTransport(Box::new(rtc::RouterCreatePlainTransportRequest {
                transport_id: id.to_owned(),
                options: Box::new(options),
            })),
        )
    }

    fn create_plain(&mut self, options: rtc::PlainTransportOptions) -> types::PlainTransportDump {
        self.try_plain("t", options).unwrap();

        match self.last_data.take() {
            Some(ResponseData::PlainTransportDump(dump)) => *dump,
            other => panic!("not a dump: {other:?}"),
        }
    }

    fn plain_dump(&mut self) -> types::PlainTransportDump {
        match self.data("t", Request::TransportDump(Box::default())) {
            ResponseData::PlainTransportDump(dump) => *dump,
            other => panic!("not a dump: {other:?}"),
        }
    }

    fn connect_plain(
        &mut self,
        connect: PlainConnect,
    ) -> Reply<Box<rtc::PlainTransportConnectResponse>> {
        match self.request("t", Request::PlainTransportConnect(Box::new(connect)))? {
            Some(Response::PlainTransportConnectResponse(response)) => Ok(response),
            other => panic!("wrong response: {other:?}"),
        }
    }
}

fn peer() -> (UdpSocket, SocketAddr) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();

    (socket, address)
}

#[test]
fn wrong_options() {
    let mut tester = Tester::new();
    let base = transport_options;

    for (options, text) in [
        (
            rtc::TransportOptions {
                sctp_max_receiver_window_buffer_size: 1,
                ..*base()
            },
            "sctpMaxReceiverWindowBufferSize must be at least 65536",
        ),
        (
            rtc::TransportOptions {
                sctp_send_buffer_size: 0,
                ..*base()
            },
            "sctpSendBufferSize must be greater than 0",
        ),
        (
            rtc::TransportOptions {
                sctp_per_stream_send_queue_limit: 0,
                ..*base()
            },
            "sctpPerStreamSendQueueLimit must be greater than 0",
        ),
        (
            rtc::TransportOptions {
                sctp_per_stream_send_queue_limit: 10,
                sctp_default_stream_buffered_amount_low_threshold: 10,
                ..*base()
            },
            "sctpDefaultStreamBufferedAmountLowThreshold (10) must be lower than \
             sctpPerStreamSendQueueLimit (10)",
        ),
    ] {
        let reply = tester.try_plain(
            "t",
            rtc::PlainTransportOptions {
                base: Box::new(options),
                ..plain_options(false)
            },
        );

        assert_error(reply, Type, text);
    }

    for (options, kind, text) in [
        (
            rtc::PlainTransportOptions {
                listen_info: Box::new(listen_info(Protocol::Tcp)),
                ..plain_options(false)
            },
            Type,
            "unsupported listen protocol",
        ),
        (
            rtc::PlainTransportOptions {
                rtcp_listen_info: Some(Box::new(listen_info(Protocol::Tcp))),
                ..plain_options(false)
            },
            Type,
            "unsupported RTCP listen protocol",
        ),
        (
            rtc::PlainTransportOptions {
                enable_srtp: true,
                ..plain_options(false)
            },
            Type,
            "missing srtpCryptoSuite",
        ),
        (
            rtc::PlainTransportOptions {
                listen_info: Box::new(ListenInfo {
                    ip: "chicken".to_owned(),
                    ..listen_info(Protocol::Udp)
                }),
                ..plain_options(false)
            },
            Type,
            "invalid IP 'chicken'",
        ),
    ] {
        assert_error(tester.try_plain("t", options), kind, text);
    }

    assert_error(
        tester.request(
            "router",
            Request::RouterCreateDirectTransport(Box::new(
                rtc::RouterCreateDirectTransportRequest {
                    transport_id: "t".to_owned(),
                    options: Box::new(rtc::DirectTransportOptions {
                        base: transport_options(),
                    }),
                },
            )),
        ),
        Type,
        "cannot enable SCTP in a direct Transport",
    );

    // None of them left anything behind.
    assert_eq!(tester.router_dump().transport_ids, [""; 0]);
    tester.create_plain(plain_options(false));
    assert_error(
        tester.try_plain("t", plain_options(false)),
        Generic,
        "a Transport with same id already exists [method:router.createPlainTransport]",
    );
    assert_error(
        tester.request("t", Request::RouterDump(Box::default())),
        Generic,
        "unknown method 'router.dump'",
    );
    tester.close_transport("t");
    assert_error(
        tester.request(
            "router",
            Request::RouterCloseTransport(Box::new(rtc::RouterCloseTransportRequest {
                transport_id: "t".to_owned(),
            })),
        ),
        ErrorKind::NotFound,
        "Transport not found [method:router.closeTransport]",
    );
}

#[test]
fn announced_address() {
    let mut tester = Tester::new();

    for (announced_address, expected) in [
        (None, "127.0.0.1"),
        // Same as none.
        (Some(""), "127.0.0.1"),
        (Some("foo.bar"), "foo.bar"),
    ] {
        let dump = tester.create_plain(rtc::PlainTransportOptions {
            listen_info: Box::new(ListenInfo {
                announced_address: announced_address.map(str::to_owned),
                ..listen_info(Protocol::Udp)
            }),
            ..plain_options(false)
        });

        assert_eq!(dump.tuple.local_address(), expected);
        assert_eq!(
            (dump.tuple.remote_ip(), dump.tuple.remote_port()),
            (None, None)
        );
        tester.close_transport("t");
    }
}

#[test]
fn plain_connect() {
    let mut tester = Tester::new();
    let connect = PlainConnect {
        ip: Some("127.0.0.1".to_owned()),
        port: Some(9),
        ..Default::default()
    };
    let srtp_parameters = |crypto_suite, key_base64: &str| {
        Some(Box::new(SrtpParameters {
            crypto_suite,
            key_base64: key_base64.to_owned(),
        }))
    };

    tester.create_plain(plain_options(false));

    for (connect, text) in [
        (PlainConnect::default(), "missing ip"),
        (
            PlainConnect {
                port: None,
                ..connect.clone()
            },
            "missing port",
        ),
        (
            PlainConnect {
                ip: Some("1.2.3".to_owned()),
                ..connect.clone()
            },
            "invalid IP '1.2.3'",
        ),
        (
            PlainConnect {
                rtcp_port: Some(10),
                ..connect.clone()
            },
            "cannot set rtcpPort if rtcpListenInfo was not given",
        ),
        (
            PlainConnect {
                srtp_parameters: srtp_parameters(SrtpCryptoSuite::AeadAes128Gcm, ""),
                ..connect.clone()
            },
            "invalid srtpParameters (SRTP not enabled)",
        ),
    ] {
        assert_error(tester.connect_plain(connect), Type, text);
    }

    // It can be connected after having failed, but just once.
    let response = tester.connect_plain(connect.clone()).unwrap();

    assert_eq!(response.tuple.unwrap().remote_port, Some(9));
    assert_eq!(response.rtcp_tuple, None);
    assert_error(
        tester.connect_plain(connect.clone()),
        Generic,
        "connect() already called",
    );
    tester.close_transport("t");

    // With SRTP and without RTCP-mux.
    let dump = tester.create_plain(rtc::PlainTransportOptions {
        enable_srtp: true,
        srtp_crypto_suite: Some(SrtpCryptoSuite::AesCm128HmacSha180),
        rtcp_listen_info: Some(Box::new(listen_info(Protocol::Udp))),
        ..plain_options(false)
    });

    assert!(!dump.rtcp_mux);

    for (srtp_parameters, rtcp_port, text) in [
        (None, Some(10), "missing srtpParameters (SRTP enabled)"),
        (
            srtp_parameters(SrtpCryptoSuite::AeadAes256Gcm, "YWJjZA=="),
            Some(10),
            "invalid decoded SRTP key length",
        ),
        (
            srtp_parameters(SrtpCryptoSuite::AeadAes256Gcm, "YWJ"),
            Some(10),
            "invalid data",
        ),
        (
            srtp_parameters(SrtpCryptoSuite::AeadAes256Gcm, "YWJjZA=="),
            None,
            "missing rtcpPort (required if rtcpListenInfo was given)",
        ),
    ] {
        assert_error(
            tester.connect_plain(PlainConnect {
                srtp_parameters,
                rtcp_port,
                ..connect.clone()
            }),
            Type,
            text,
        );
        // The local key is not changed.
        assert_eq!(tester.plain_dump(), dump);
    }

    // The crypto suite of the remote side is used, which needs another local key.
    let key = format!("{}==\n", "Ab1+".repeat(9) + "Ab");
    let response = tester
        .connect_plain(PlainConnect {
            srtp_parameters: srtp_parameters(SrtpCryptoSuite::AeadAes128Gcm, &key),
            rtcp_port: Some(10),
            ..connect
        })
        .unwrap();
    let local = response.srtp_parameters.unwrap();

    assert_eq!(local.crypto_suite, SrtpCryptoSuite::AeadAes128Gcm);
    assert_ne!(local.key_base64, dump.srtp_parameters.unwrap().key_base64);
    assert_eq!(response.rtcp_tuple.unwrap().remote_port, Some(10));

    let stats = tester.stats("t");
    let is_rtcp: Vec<_> = stats
        .iter()
        .filter_map(|stats| match stats {
            Stats::Tuple(tuple) => tuple.rtcp,
            _ => None,
        })
        .collect();

    assert_eq!(is_rtcp, [false, true]);
    assert_eq!(
        tester.transport_stats("t").srtp_cipher,
        Some(SrtpCipher::SrtpAeadAes128Gcm)
    );
}

#[test]
fn comedia() {
    let mut tester = Tester::new();
    let dump = tester.create_plain(rtc::PlainTransportOptions {
        rtcp_listen_info: Some(Box::new(listen_info(Protocol::Udp))),
        ..plain_options(true)
    });
    let address = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let rtp_address = address(dump.tuple.local_port());
    let rtcp_address = address(dump.rtcp_tuple.unwrap().local_port());
    let (rtp_peer, rtp_peer_address) = peer();
    let (rtcp_peer, rtcp_peer_address) = peer();
    let (other, _) = peer();

    tester.take_sent();

    // Not a valid packet, although it counts in the statistics.
    rtp_peer.send_to(&RTP[..11], rtp_address).unwrap();
    // RTCP does not connect it.
    rtcp_peer.send_to(&RTCP, rtcp_address).unwrap();
    tester.run_until(|this| {
        this.has_sent(|body| {
            matches!(body, Notification::PlainTransportRtcpTuple(notification)
                if notification.tuple.remote_port == Some(rtcp_peer_address.port()))
        })
    });
    assert_eq!(tester.plain_dump().tuple.remote_port(), None);

    rtp_peer.send_to(&RTP, rtp_address).unwrap();
    tester.run_until(|this| {
        this.has_sent(|body| {
            matches!(body, Notification::PlainTransportTuple(notification)
                if notification.tuple.remote_port == Some(rtp_peer_address.port())
                    && notification.tuple.remote_ip.as_deref() == Some("127.0.0.1"))
        })
    });
    tester.take_sent();

    // Others are ignored from now on.
    for _ in 0..3 {
        other.send_to(&RTP, rtp_address).unwrap();
        other.send_to(&RTCP, rtcp_address).unwrap();
        other.send_to(&SCTP, rtp_address).unwrap();
    }

    tester.run_until(|this| (this.transport_stats("t").packets_received == 11).then_some(()));
    assert!(tester.has_logged("ignoring SCTP packet from unknown IP:port"));
    assert_eq!(tester.take_notifications("t"), []);
    assert_eq!(
        tester.plain_dump().tuple.remote_port(),
        Some(rtp_peer_address.port())
    );

    // connect() does not need any address, and tells the current ones.
    let response = tester.connect_plain(PlainConnect::default()).unwrap();

    assert_eq!(
        response.tuple.unwrap().remote_port,
        Some(rtp_peer_address.port())
    );
    assert_eq!(
        response.rtcp_tuple.unwrap().remote_port,
        Some(rtcp_peer_address.port())
    );
}

#[test]
fn comedia_with_srtp_only_accepts_authenticated_packets() {
    use crate::rtc::srtp::SrtpSession;

    let mut tester = Tester::new();
    let suite = SrtpCryptoSuite::AeadAes256Gcm;
    let dump = tester.create_plain(rtc::PlainTransportOptions {
        enable_srtp: true,
        srtp_crypto_suite: Some(suite),
        ..plain_options(true)
    });
    let address = SocketAddr::from(([127, 0, 0, 1], dump.tuple.local_port()));
    let (peer, peer_address) = peer();
    let (attacker, _) = self::peer();
    let mut srtp = [&RTP[..], &[0; 16]].concat();

    SrtpSession::new(suite, &[0; 44])
        .unwrap()
        .encrypt_rtp(&mut srtp, RTP.len())
        .unwrap();

    // Not even authenticated ones until connect() is called.
    for packet in [&srtp[..], &RTCP, &SCTP] {
        peer.send_to(packet, address).unwrap();
    }

    tester.run_until(|this| (this.transport_stats("t").packets_received == 3).then_some(()));
    assert_eq!(tester.plain_dump().tuple.remote_port(), None);

    tester
        .connect_plain(PlainConnect {
            srtp_parameters: Some(Box::new(SrtpParameters {
                crypto_suite: suite,
                key_base64: "A".repeat(59) + "=",
            })),
            ..Default::default()
        })
        .unwrap();
    attacker.send_to(&RTP, address).unwrap();
    tester.run_until(|this| (this.transport_stats("t").packets_received == 4).then_some(()));
    assert_eq!(tester.plain_dump().tuple.remote_port(), None);

    peer.send_to(&srtp, address).unwrap();
    tester.run_until(|this| (this.transport_stats("t").packets_received == 5).then_some(()));
    assert_eq!(
        tester.plain_dump().tuple.remote_port(),
        Some(peer_address.port())
    );
}

#[test]
fn pipe_connect() {
    let mut tester = Tester::new();

    tester.ok(
        "router",
        Request::RouterCreatePipeTransport(Box::new(rtc::RouterCreatePipeTransportRequest {
            transport_id: "t".to_owned(),
            options: Box::new(rtc::PipeTransportOptions {
                base: transport_options(),
                listen_info: Box::new(listen_info(Protocol::Udp)),
                enable_srtp: true,
                ..Default::default()
            }),
        })),
    );

    let connect = |port, srtp: Option<(SrtpCryptoSuite, usize)>| {
        Request::PipeTransportConnect(Box::new(rtc::PipeTransportConnectRequest {
            ip: "127.0.0.1".to_owned(),
            port,
            srtp_parameters: srtp.map(|(crypto_suite, len)| {
                Box::new(SrtpParameters {
                    crypto_suite,
                    key_base64: "A".repeat(len) + "=",
                })
            }),
        }))
    };
    let (gcm_128, gcm_256) = (
        SrtpCryptoSuite::AeadAes128Gcm,
        SrtpCryptoSuite::AeadAes256Gcm,
    );

    for (request, text) in [
        (connect(None, Some((gcm_256, 59))), "missing port"),
        (
            connect(Some(9), None),
            "missing srtpParameters (SRTP enabled)",
        ),
        (
            connect(Some(9), Some((gcm_128, 59))),
            "invalid/unsupported srtpParameters.cryptoSuite",
        ),
        (
            connect(Some(9), Some((gcm_256, 55))),
            "invalid decoded SRTP key length",
        ),
    ] {
        assert_error(tester.request("t", request), Type, text);
    }

    tester.ok("t", connect(Some(9), Some((gcm_256, 59))));
    assert_error(
        tester.request("t", connect(Some(9), Some((gcm_256, 59)))),
        Generic,
        "connect() already called",
    );
}

#[test]
fn worker_requests() {
    use ErrorKind::NotFound;

    let mut tester = Tester::new();
    let server = |id: &str, infos| {
        Request::WorkerCreateWebRtcServer(Box::new(fbs::WorkerCreateWebRtcServerRequest {
            web_rtc_server_id: id.to_owned(),
            listen_infos: infos,
        }))
    };

    for (request, kind, text) in [
        (
            Request::WorkerCreateRouter(Box::new(fbs::WorkerCreateRouterRequest {
                router_id: "router".to_owned(),
            })),
            Generic,
            "a Router with same routerId already exists [method:worker.createRouter]",
        ),
        (
            Request::WorkerCloseRouter(Box::default()),
            NotFound,
            "Router not found [method:worker.closeRouter]",
        ),
        (
            Request::WorkerCloseWebRtcServer(Box::default()),
            NotFound,
            "WebRtcServer not found [method:worker.closeWebRtcServer]",
        ),
        (
            server("server", vec![]),
            Type,
            "wrong listenInfos (empty array)",
        ),
        (
            server("server", vec![listen_info(Protocol::Udp); 101]),
            Type,
            "too many listenInfos [max:100]",
        ),
        // Ids are shared by all handlers.
        (
            server("router", vec![listen_info(Protocol::Udp)]),
            Generic,
            "Channel request handler with ID router already exists",
        ),
    ] {
        assert_error(tester.request("", request), kind, text);
    }

    tester.ok("", server("server", vec![listen_info(Protocol::Udp)]));
    assert_error(
        tester.request("", server("server", vec![listen_info(Protocol::Udp)])),
        Generic,
        "a WebRtcServer with same webRtcServerId already exists [method:worker.createWebRtcServer]",
    );

    // Everything of a Router is closed along with it.
    tester.create_plain(plain_options(false));
    tester.ok(
        "",
        Request::WorkerCloseRouter(Box::new(fbs::WorkerCloseRouterRequest {
            router_id: "router".to_owned(),
        })),
    );

    let ResponseData::WorkerDump(dump) = tester.data("", Request::WorkerDump(Box::default()))
    else {
        panic!("not a dump");
    };

    assert_eq!(dump.router_ids, [""; 0]);
    assert_eq!(dump.webrtc_server_ids, ["server"]);
    assert_eq!(
        dump.channel_message_handlers.channel_request_handlers,
        ["server"]
    );

    // Garbage is ignored.
    tester.worker.handle_message(&[]);
    tester.worker.handle_message(&[1; 64]);
    tester.notify("", Notification::WorkerClose(Box::default()));
    assert!(tester.worker.closed);
}

#[test]
fn packets_do_not_wait_for_many_messages() {
    let mut tester = Tester::new();
    let (peer, address) = peer();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();

    socket.set_nonblocking(true).unwrap();
    peer.set_nonblocking(true).unwrap();

    let shared = Rc::clone(&tester.worker.shared);
    let id = shared
        .net
        .add_udp_socket(socket.into(), SocketOwner::WebRtcServer(Default::default()))
        .unwrap();
    let receive = || peer.recv(&mut [0; 10]).ok();

    // Just the first one for each address does not wait.
    assert!(shared.net.send(id, address, Ecn::NotEct, b"a"));

    let start = Instant::now();

    while receive().is_none() {
        assert!(start.elapsed() < TIMEOUT, "timeout");
    }

    assert!(shared.net.send(id, address, Ecn::NotEct, b"b"));
    // Packets were just sent.
    tester.worker.flushed_us = i64::MAX;
    tester.worker.handle_message(&[]);
    assert_eq!(receive(), None);
    // It was long ago.
    tester.worker.flushed_us = 0;
    tester.worker.handle_message(&[]);

    let start = Instant::now();

    while receive().is_none() {
        assert!(start.elapsed() < TIMEOUT, "timeout");
    }
}

#[test]
fn unreachable_address() {
    use rtc::rtp::types::RtpParametersType;

    let mut tester = Tester::new();

    tester.create_plain(plain_options(false));
    // An IPv4 socket cannot send to it.
    tester
        .connect_plain(PlainConnect {
            ip: Some("::1".to_owned()),
            port: Some(9),
            ..Default::default()
        })
        .unwrap();
    tester.create_direct("direct");
    tester.produce("direct", "goog-remb");
    tester.consume("t", "pdirect", RtpParametersType::Simple, "goog-remb");

    let packet = super::media::key_frame(1, 100);

    tester.send_through_direct(&packet);

    // Its bytes are only in the total, which includes what the socket fails to send.
    let stats = tester.transport_stats("t");

    assert_eq!(stats.packets_sent, 1);
    assert_ne!(stats.bytes_sent, 0);
    assert_eq!(stats.rtp_bytes_sent, 0);
}

#[test]
fn srtp_crypto_suites() {
    let mut tester = Tester::new();

    for (crypto_suite, key_len, name) in [
        (
            SrtpCryptoSuite::AeadAes256Gcm,
            44,
            SrtpCipher::SrtpAeadAes256Gcm,
        ),
        (
            SrtpCryptoSuite::AeadAes128Gcm,
            28,
            SrtpCipher::SrtpAeadAes128Gcm,
        ),
        (
            SrtpCryptoSuite::AesCm128HmacSha180,
            30,
            SrtpCipher::SrtpAes128CmHmacSha180,
        ),
        (
            SrtpCryptoSuite::AesCm128HmacSha132,
            30,
            SrtpCipher::SrtpAes128CmHmacSha132,
        ),
    ] {
        let dump = tester.create_plain(rtc::PlainTransportOptions {
            enable_srtp: true,
            srtp_crypto_suite: Some(crypto_suite),
            ..plain_options(true)
        });
        let parameters = dump.srtp_parameters.unwrap();

        assert_eq!(parameters.crypto_suite, crypto_suite.into());
        assert_eq!(
            Base64::decode_vec(&parameters.key_base64).unwrap().len(),
            key_len
        );
        // It is not in use yet.
        assert_eq!(tester.transport_stats("t").srtp_cipher, None);
        tester
            .connect_plain(PlainConnect {
                srtp_parameters: Some(Box::new(SrtpParameters {
                    crypto_suite,
                    key_base64: Base64::encode_string(&vec![1; key_len]),
                })),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(tester.transport_stats("t").srtp_cipher, Some(name));
        tester.close_transport("t");
    }
}

#[test]
fn rtcp_needs_its_own_address_without_rtcp_mux() {
    let mut tester = Tester::new();
    let dump = tester.create_plain(rtc::PlainTransportOptions {
        rtcp_listen_info: Some(Box::new(listen_info(Protocol::Udp))),
        ..plain_options(true)
    });
    let (rtp_peer, _) = peer();
    let (rtcp_peer, _) = peer();

    tester.produce("t", "goog-remb");
    rtp_peer
        .send_to(
            super::media::key_frame(1, 100).data(),
            ("127.0.0.1", dump.tuple.local_port()),
        )
        .unwrap();
    tester.run_until(|this| this.plain_dump().tuple.remote_port());

    // More than what is needed to send a Receiver Report.
    let start = Instant::now();

    tester.run_until(|_| (start.elapsed() > Duration::from_millis(1600)).then_some(()));
    assert_eq!(tester.transport_stats("t").packets_sent, 0);

    rtcp_peer
        .send_to(&RTCP, ("127.0.0.1", dump.rtcp_tuple.unwrap().local_port()))
        .unwrap();
    rtcp_peer.set_nonblocking(true).unwrap();

    let mut buffer = [0; 1500];
    let len = tester.run_until(|_| rtcp_peer.recv(&mut buffer).ok());

    assert!(matches!(
        &rtcp::CompoundPacket::parse(&buffer[..len]).unwrap().packets[0],
        rtcp::Packet::ReceiverReport(_)
    ));
}
