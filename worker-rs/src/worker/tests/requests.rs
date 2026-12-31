//! Requests that are not about what goes through the network.

use super::data::{consume_data, produce_data};
use super::web_rtc::individual;
use super::*;
use crate::error::ErrorKind::{Generic, NotFound, Type};
use crate::flatbuffers;
use rtc::rtp::types::RtpParametersType;
use rtc::transport_types::SocketFlags;

#[test]
fn unknown_handlers() {
    use Request::*;

    let mut tester = Tester::new();

    // NOTE: The method is known even if nobody handles the request.
    for (request, method) in [
        (
            RouterCreateWebRtcTransport(Box::new(rtc::RouterCreateWebRtcTransportRequest {
                transport_id: String::new(),
                options: Box::new(super::web_rtc::options(individual(vec![]))),
            })),
            "router.createWebRtcTransport",
        ),
        (
            RouterCreateActiveSpeakerObserver(Box::default()),
            "router.createActiveSpeakerObserver",
        ),
        (
            RouterCreateAudioLevelObserver(Box::default()),
            "router.createAudioLevelObserver",
        ),
        (
            RouterCloseRtpObserver(Box::default()),
            "router.closeRtpObserver",
        ),
        (
            TransportSetMaxIncomingBitrate(Box::default()),
            "transport.setMaxIncomingBitrate",
        ),
        (
            TransportSetMaxOutgoingBitrate(Box::default()),
            "transport.setMaxOutgoingBitrate",
        ),
        (
            TransportSetMinOutgoingBitrate(Box::default()),
            "transport.setMinOutgoingBitrate",
        ),
        (
            TransportEnableTraceEvent(Box::default()),
            "transport.enableTraceEvent",
        ),
        (
            TransportCloseConsumer(Box::default()),
            "transport.closeConsumer",
        ),
        (ProducerDump(Box::default()), "producer.dump"),
        (ProducerGetStats(Box::default()), "producer.getStats"),
        (ConsumerDump(Box::default()), "consumer.dump"),
        (ConsumerGetStats(Box::default()), "consumer.getStats"),
        (DataProducerDump(Box::default()), "dataProducer.dump"),
        (DataConsumerDump(Box::default()), "dataConsumer.dump"),
        (WebRtcServerDump(Box::default()), "webRtcServer.dump"),
        (RtpObserverPause(Box::default()), "rtpObserver.pause"),
        (RtpObserverResume(Box::default()), "rtpObserver.resume"),
        (
            RtpObserverAddProducer(Box::default()),
            "rtpObserver.addProducer",
        ),
        (
            RtpObserverRemoveProducer(Box::default()),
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
        Request::WorkerCreateWebRtcServer(Box::new(fbs::WorkerCreateWebRtcServerRequest {
            web_rtc_server_id: "server".to_owned(),
            listen_infos: vec![listen_info(Protocol::Udp)],
        })),
    );
    tester.create_direct("direct");
    tester.produce("direct", "goog-remb");
    tester.consume("direct", "pdirect", RtpParametersType::Simple, "goog-remb");

    for (id, request, method) in [
        (
            "router",
            Request::WebRtcServerDump(Box::default()),
            "webRtcServer.dump",
        ),
        ("server", Request::RouterDump(Box::default()), "router.dump"),
        (
            "direct",
            Request::ProducerDump(Box::default()),
            "producer.dump",
        ),
        (
            "pdirect",
            Request::ConsumerDump(Box::default()),
            "consumer.dump",
        ),
        (
            "cdirect",
            Request::ProducerDump(Box::default()),
            "producer.dump",
        ),
    ] {
        assert_error(
            tester.request(id, request),
            Generic,
            &format!("unknown method '{method}'"),
        );
    }

    let (kind, _) = tester
        .request("direct", Request::PlainTransportConnect(Box::default()))
        .unwrap_err();

    assert_eq!(kind, Generic);
}

#[test]
fn update_settings() {
    let mut tester = Tester::new();
    let update = |level: Option<&str>, tags: Option<&[&str]>| {
        Request::WorkerUpdateSettings(Box::new(fbs::WorkerUpdateSettingsRequest {
            log_level: level.map(str::to_owned),
            log_tags: tags.map(|tags| tags.iter().map(|tag| (*tag).to_owned()).collect()),
        }))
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
            (Ok(None), expected),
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
        Request::RouterCreateActiveSpeakerObserver(Box::new(
            rtc::RouterCreateActiveSpeakerObserverRequest {
                rtp_observer_id: "speaker".to_owned(),
                options: Box::new(rtc::ActiveSpeakerObserverOptions { interval: 300 }),
            },
        ))
    };
    let create_level_observer = |threshold| {
        Request::RouterCreateAudioLevelObserver(Box::new(
            rtc::RouterCreateAudioLevelObserverRequest {
                rtp_observer_id: "level".to_owned(),
                options: Box::new(rtc::AudioLevelObserverOptions {
                    max_entries: 1,
                    threshold,
                    interval: 1000,
                }),
            },
        ))
    };
    let close_observer = |id: &str| {
        Request::RouterCloseRtpObserver(Box::new(rtc::RouterCloseRtpObserverRequest {
            rtp_observer_id: id.to_owned(),
        }))
    };

    tester.create_direct("direct");
    tester.produce("direct", "goog-remb");
    tester.consume("direct", "pdirect", RtpParametersType::Simple, "goog-remb");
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
    tester.consume("other", "pdirect", RtpParametersType::Simple, "goog-remb");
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
    assert!(tester
        .request("pdirect", Request::ProducerDump(Box::default()))
        .is_err());
}

fn create_plain(listen_info: ListenInfo) -> Request {
    Request::RouterCreatePlainTransport(Box::new(rtc::RouterCreatePlainTransportRequest {
        transport_id: "t".to_owned(),
        options: Box::new(rtc::PlainTransportOptions {
            listen_info: Box::new(listen_info),
            comedia: true,
            ..Default::default()
        }),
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
    let port = |tester: &mut Tester, info| match tester.data("router", create_plain(info)) {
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
            flags: Box::new(SocketFlags {
                ipv6_only: true,
                udp_reuse_port: true,
            }),
            ..listen_info(Protocol::Udp)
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
                ..listen_info(Protocol::Udp)
            },
            Type,
        ),
        (
            ListenInfo {
                recv_buffer_size: u32::MAX,
                ..listen_info(Protocol::Udp)
            },
            Type,
        ),
        (
            ListenInfo {
                port: used_port,
                ..listen_info(Protocol::Udp)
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
                    ..listen_info(Protocol::Udp)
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
        flags: Box::new(SocketFlags {
            ipv6_only: true,
            udp_reuse_port: false,
        }),
        ..listen_info(Protocol::Udp)
    };
    let ResponseData::PlainTransportDump(dump) = tester.data("router", create_plain(info)) else {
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
                Notification::PlainTransportTuple(body) => Some(body.tuple),
                _ => None,
            })
    });

    assert_eq!(tuple.remote_ip.as_deref(), Some("::1"));
    assert_eq!(tuple.remote_port, Some(peer.local_addr().unwrap().port()));
}

/// Messages of the channel with any wrong byte must be handled in some way, but never stop the
/// Worker nor be left without a reply.
#[test]
fn malformed_messages() {
    let mut tester = Tester::new();

    tester.create_direct("direct");

    let serialize = |data| {
        use fbs::channel::ChannelSocketMessage;

        planus::Builder::new()
            .finish(ChannelSocketMessage { data }, None)
            .to_vec()
    };
    let request = |handler_id: &str, body| {
        serialize(fbs::channel::ChannelSocketMessageBody::ChannelRequest(
            Box::new(OwnedRequest {
                id: 1,
                handler_id: handler_id.to_owned(),
                body,
            }),
        ))
    };
    let messages = [
        request("", Request::WorkerCreateRouter(Box::default())),
        request("direct", Request::TransportProduce(Box::default())),
        request("direct", Request::TransportConsume(Box::default())),
        request("direct", Request::TransportProduceData(Box::default())),
        request("router", create_plain(listen_info(Protocol::Udp))),
        serialize(fbs::channel::ChannelSocketMessageBody::ChannelNotification(
            Box::new(ChannelNotification {
                handler_id: "direct".to_owned(),
                body: Notification::TransportSendRtcp(Box::default()),
            }),
        )),
    ];
    let mut num_invalid = 0;

    for message in messages {
        for index in 0..message.len() {
            let byte = message[index];

            for wrong_byte in [0, byte ^ 1, byte ^ 0x80, !byte] {
                let mut wrong = message.clone();

                wrong[index] = wrong_byte;
                tester.last_reply = None;
                tester.logs.clear();
                tester.sent.clear();

                match flatbuffers::parse(&wrong) {
                    Ok(message) => tester.send(message),
                    Err(WorkerMessage::Response { result, .. }) => {
                        assert!(result.unwrap_err().reason.starts_with("invalid message"));
                        num_invalid += 1;
                    }
                    Err(WorkerMessage::Log(_)) => {}
                    Err(message) => panic!("unexpected message: {message:?}"),
                }

                assert!(!tester.worker.closed);
            }
        }
    }

    assert!(num_invalid > 0);
    tester.last_reply = None;
    // It still works.
    assert_eq!(tester.router_dump().id, "router");
}
