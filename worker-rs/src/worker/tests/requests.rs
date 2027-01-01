//! Requests that are not about what goes through the network.

use super::data::{consume_data, produce_data};
use super::web_rtc::individual;
use super::*;
use crate::error::ErrorKind::{Generic, NotFound, Type};

#[test]
fn unknown_handlers() {
    use Request::*;

    let mut tester = Tester::new();

    // NOTE: The method is known even if nobody handles the request.
    for (request, method) in [
        (
            RouterCreateWebRtcTransport(Box::new(super::web_rtc::options("", individual(vec![])))),
            "router.createWebRtcTransport",
        ),
        (
            RouterCreateActiveSpeakerObserver(Default::default()),
            "router.createActiveSpeakerObserver",
        ),
        (
            RouterCreateAudioLevelObserver(Default::default()),
            "router.createAudioLevelObserver",
        ),
        (
            RouterCloseRtpObserver(Default::default()),
            "router.closeRtpObserver",
        ),
        (
            TransportSetMaxIncomingBitrate(Default::default()),
            "transport.setMaxIncomingBitrate",
        ),
        (
            TransportSetMaxOutgoingBitrate(Default::default()),
            "transport.setMaxOutgoingBitrate",
        ),
        (
            TransportSetMinOutgoingBitrate(Default::default()),
            "transport.setMinOutgoingBitrate",
        ),
        (
            TransportEnableTraceEvent(EnableTraceEventRequest { events: vec![] }),
            "transport.enableTraceEvent",
        ),
        (
            TransportCloseConsumer(Default::default()),
            "transport.closeConsumer",
        ),
        (ProducerDump, "producer.dump"),
        (ProducerGetStats, "producer.getStats"),
        (ConsumerDump, "consumer.dump"),
        (ConsumerGetStats, "consumer.getStats"),
        (DataProducerDump, "dataProducer.dump"),
        (DataConsumerDump, "dataConsumer.dump"),
        (WebRtcServerDump, "webRtcServer.dump"),
        (RtpObserverPause, "rtpObserver.pause"),
        (RtpObserverResume, "rtpObserver.resume"),
        (
            RtpObserverAddProducer(Default::default()),
            "rtpObserver.addProducer",
        ),
        (
            RtpObserverRemoveProducer(Default::default()),
            "rtpObserver.removeProducer",
        ),
    ] {
        assert_error(
            tester.request("foo", request),
            NotFound,
            &format!("Channel request handler with ID foo not found [method:{method}]"),
        );
    }
}

#[test]
fn requests_for_other_entities() {
    let mut tester = Tester::new();

    tester.ok(
        "",
        Request::WorkerCreateWebRtcServer(WorkerCreateWebRtcServerRequest {
            web_rtc_server_id: "server".to_owned(),
            listen_infos: vec![listen_info(TransportProtocol::Udp)],
        }),
    );
    tester.create_direct("direct");
    tester.produce("direct", "goog-remb");
    tester.consume("direct", "pdirect", ConsumerType::Simple, "goog-remb");

    for (id, request, method) in [
        ("router", Request::WebRtcServerDump, "webRtcServer.dump"),
        ("server", Request::RouterDump, "router.dump"),
        ("direct", Request::ProducerDump, "producer.dump"),
        ("pdirect", Request::ConsumerDump, "consumer.dump"),
        ("cdirect", Request::ProducerDump, "producer.dump"),
    ] {
        assert_error(
            tester.request(id, request),
            Generic,
            &format!("unknown method '{method}'"),
        );
    }

    let (kind, _) = tester
        .request(
            "direct",
            Request::PlainTransportConnect(PlainTransportConnectRequest::default()),
        )
        .unwrap_err();

    assert_eq!(kind, Generic);
}

#[test]
fn update_settings() {
    let mut tester = Tester::new();
    let update = |level: Option<&str>, tags: Option<&[&str]>| {
        Request::WorkerUpdateSettings(WorkerUpdateSettingsRequest {
            log_level: level.map(str::to_owned),
            log_tags: tags.map(|tags| tags.iter().map(|tag| (*tag).to_owned()).collect()),
        })
    };
    let mut has_logged_settings = |request| {
        tester.logs.clear();

        let reply = tester.request("", request);

        (reply, tester.has_logged("<configuration>"))
    };

    // Whatever is not given does not change.
    for (level, tags, expected) in [
        (None, None, true),
        (Some("warn"), None, false),
        (Some("debug"), None, true),
        (None, Some(&["ice", "foo"][..]), false),
        (None, Some(&["info"]), true),
        (None, Some(&[]), false),
    ] {
        assert_eq!(
            has_logged_settings(update(level, tags)),
            (Ok(ResponseData::Empty), expected),
            "{level:?} {tags:?}"
        );
    }

    let (reply, _) = has_logged_settings(update(Some("chicken"), None));

    assert_error(reply, Type, "invalid value 'chicken' for logLevel");
}

#[test]
fn router_dump() {
    let mut tester = Tester::new();
    let create_speaker_observer = || {
        Request::RouterCreateActiveSpeakerObserver(RouterCreateActiveSpeakerObserverRequest {
            rtp_observer_id: "speaker".to_owned(),
            interval: 300,
        })
    };
    let create_level_observer = |threshold| {
        Request::RouterCreateAudioLevelObserver(RouterCreateAudioLevelObserverRequest {
            rtp_observer_id: "level".to_owned(),
            max_entries: 1,
            threshold,
            interval: 1000,
        })
    };
    let close_observer = |id: &str| {
        Request::RouterCloseRtpObserver(RtpObserverIdRequest {
            rtp_observer_id: id.to_owned(),
        })
    };

    tester.create_direct("direct");
    tester.produce("direct", "goog-remb");
    tester.consume("direct", "pdirect", ConsumerType::Simple, "goog-remb");
    tester.ok("router", create_speaker_observer());
    assert_error(
        tester.request("router", create_speaker_observer()),
        Generic,
        "an entity with ID speaker already exists",
    );
    assert_error(
        tester.request("router", create_level_observer(1)),
        Type,
        "invalid threshold value 1",
    );
    tester.ok("router", create_level_observer(-80));

    assert_eq!(
        tester.router_dump(),
        types::RouterDump {
            id: "router".to_owned(),
            transport_ids: vec!["direct".to_owned()],
            rtp_observer_ids: vec!["speaker".to_owned(), "level".to_owned()],
            map_producer_id_consumer_ids: vec![types::DumpEntries {
                key: "pdirect".to_owned(),
                values: vec!["cdirect".to_owned()],
            }],
            map_consumer_id_producer_id: vec![types::DumpEntry {
                key: "cdirect".to_owned(),
                value: "pdirect".to_owned(),
            }],
            map_producer_id_observer_ids: vec![types::DumpEntries {
                key: "pdirect".to_owned(),
                values: vec![],
            }],
            map_data_producer_id_data_consumer_ids: vec![],
            map_data_consumer_id_data_producer_id: vec![],
        }
    );

    tester.ok("router", close_observer("speaker"));
    assert_error(
        tester.request("router", close_observer("speaker")),
        NotFound,
        "RtpObserver not found [method:router.closeRtpObserver]",
    );
    assert_eq!(tester.router_dump().rtp_observer_ids, ["level"]);

    // Those that consume from other Transports are closed without affecting them.
    let dump = tester.router_dump();

    tester.create_direct("other");
    tester.produce_data("direct", produce_data("dp", None));
    tester.consume("other", "pdirect", ConsumerType::Simple, "goog-remb");
    tester.consume_data("other", consume_data("dc", "dp", None));
    assert_eq!(
        tester.router_dump().map_producer_id_consumer_ids[0].values,
        ["cdirect", "cother"]
    );
    assert_eq!(
        tester.router_dump().map_data_consumer_id_data_producer_id,
        [types::DumpEntry {
            key: "dc".to_owned(),
            value: "dp".to_owned(),
        }]
    );
    tester.close_transport("other");
    assert_eq!(
        tester.router_dump(),
        types::RouterDump {
            map_data_producer_id_data_consumer_ids: vec![types::DumpEntries {
                key: "dp".to_owned(),
                values: vec![],
            }],
            ..dump
        }
    );

    // Everything of the Transport is closed along with it.
    tester.close_transport("direct");
    assert_eq!(
        tester.router_dump(),
        types::RouterDump {
            id: "router".to_owned(),
            transport_ids: vec![],
            rtp_observer_ids: vec!["level".to_owned()],
            map_producer_id_consumer_ids: vec![],
            map_consumer_id_producer_id: vec![],
            map_producer_id_observer_ids: vec![],
            map_data_producer_id_data_consumer_ids: vec![],
            map_data_consumer_id_data_producer_id: vec![],
        }
    );
    assert!(tester.request("pdirect", Request::ProducerDump).is_err());
}

pub(super) fn create_plain(listen_info: ListenInfo) -> Request {
    Request::RouterCreatePlainTransport(Box::new(RouterCreatePlainTransportRequest {
        listen_info,
        comedia: true,
        ..plain_request("t", TransportOptions::default())
    }))
}

#[test]
fn listen_options() {
    let mut tester = Tester::new();
    let used = UdpSocket::bind("127.0.0.1:0").unwrap();
    let used_port = used.local_addr().unwrap().port();
    let free_port = {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();

        socket.local_addr().unwrap().port()
    };
    let port = |tester: &mut Tester, info| match tester.ok("router", create_plain(info)) {
        ResponseData::PlainTransportDump(dump) => dump.tuple.local_port(),
        other => panic!("not a dump: {other:?}"),
    };

    // Buffer sizes. The operating system may give more than wanted.
    tester.logs.clear();
    port(
        &mut tester,
        ListenInfo {
            send_buffer_size: 20_000,
            recv_buffer_size: 30_000,
            flags: SocketFlags {
                ipv6_only: true,
                udp_reuse_port: true,
            },
            ..listen_info(TransportProtocol::Udp)
        },
    );

    let log = tester
        .logs
        .iter()
        .find_map(|log| log.split_once("udp socket buffer sizes [send:"))
        .unwrap()
        .1;
    let (send, recv) = log.trim_end_matches(']').split_once(", recv:").unwrap();
    let doubled = |len: usize| [len, len * 2];

    assert!(doubled(20_000).contains(&send.parse().unwrap()), "{log}");
    assert!(doubled(30_000).contains(&recv.parse().unwrap()), "{log}");
    tester.close_transport("t");

    for (info, kind) in [
        (
            ListenInfo {
                send_buffer_size: u32::MAX,
                ..listen_info(TransportProtocol::Udp)
            },
            Type,
        ),
        (
            ListenInfo {
                recv_buffer_size: u32::MAX,
                ..listen_info(TransportProtocol::Udp)
            },
            Type,
        ),
        (
            ListenInfo {
                port: used_port,
                ..listen_info(TransportProtocol::Udp)
            },
            Generic,
        ),
    ] {
        let (error_kind, _) = tester.request("router", create_plain(info)).unwrap_err();

        assert_eq!(error_kind, kind);
    }

    // The port is released.
    for _ in 0..2 {
        assert_eq!(
            port(
                &mut tester,
                ListenInfo {
                    port: free_port,
                    ..listen_info(TransportProtocol::Udp)
                }
            ),
            free_port
        );
        tester.close_transport("t");
    }
}

#[test]
fn ipv6() {
    let Ok(peer) = UdpSocket::bind("[::1]:0") else {
        // Not available in this host.
        return;
    };
    let mut tester = Tester::new();
    let info = ListenInfo {
        ip: "0:0:0:0:0:0:0:1".to_owned(),
        flags: SocketFlags {
            ipv6_only: true,
            udp_reuse_port: false,
        },
        ..listen_info(TransportProtocol::Udp)
    };
    let ResponseData::PlainTransportDump(dump) = tester.ok("router", create_plain(info)) else {
        panic!("not a dump");
    };

    assert_eq!(dump.tuple.local_address(), "::1");
    // Empty Receiver Report.
    peer.send_to(
        &[0x80, 201, 0, 1, 0, 0, 0, 5],
        ("::1", dump.tuple.local_port()),
    )
    .unwrap();

    let tuple = tester.run_until(|this| {
        this.take_notifications("t")
            .into_iter()
            .find_map(|body| match body {
                Notification::PlainTransportTuple { tuple } => Some(tuple),
                _ => None,
            })
    });

    assert_eq!(tuple.remote_ip(), Some("::1".parse().unwrap()));
    assert_eq!(tuple.remote_port(), Some(peer.local_addr().unwrap().port()));
}

/// Gives messages without end until the Worker receives a packet through the network.
struct EndlessInput {
    messages: Vec<OwnerMessage>,
    received: Rc<RefCell<bool>>,
    start: Instant,
}

impl WorkerInput for EndlessInput {
    fn next(&mut self, _waker: &Waker) -> Option<OwnerMessage> {
        if let Some(message) = self.messages.pop() {
            return Some(message);
        }

        let (handler_id, body) = if *self.received.borrow() || self.start.elapsed() > TIMEOUT {
            (
                "",
                OwnerMessageBody::Notification(OwnerNotification::WorkerClose),
            )
        } else {
            (
                "t",
                OwnerMessageBody::Request {
                    id: 1,
                    body: Request::TransportGetStats,
                },
            )
        };

        Some(OwnerMessage {
            handler_id: handler_id.to_owned(),
            body,
        })
    }
}

#[test]
fn sockets_are_read_even_if_there_are_always_messages() {
    let received = Rc::new(RefCell::new(false));
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let channel = Rc::new(ChannelSocket::new({
        let received = Rc::clone(&received);

        move |message| {
            match message {
            WorkerMessage::Response { result, .. } => match result.unwrap() {
                ResponseData::PlainTransportDump(dump) => {
                    let port = dump.tuple.local_port();

                    peer.send_to(&[0x80; 20], ("127.0.0.1", port)).unwrap();
                }
                ResponseData::Stats(stats)
                    if stats.iter().any(|stats| {
                        matches!(stats, Stats::Transport(stats) if stats.bytes_received > 0)
                    }) =>
                {
                    *received.borrow_mut() = true;
                }
                _ => {}
            },
            WorkerMessage::Notification { .. } | WorkerMessage::Log(_) => {}
        }
        }
    }));
    let request = |handler_id: &str, body| OwnerMessage {
        handler_id: handler_id.to_owned(),
        body: OwnerMessageBody::Request { id: 1, body },
    };
    let input = EndlessInput {
        // The last one is the first one to be sent.
        messages: vec![
            request("router", create_plain(listen_info(TransportProtocol::Udp))),
            request(
                "",
                Request::WorkerCreateRouter(RouterIdRequest {
                    router_id: "router".to_owned(),
                }),
            ),
        ],
        received: Rc::clone(&received),
        start: Instant::now(),
    };

    run(&channel, input).unwrap();

    assert!(*received.borrow());
}
