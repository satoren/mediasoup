use super::*;
use rtc::sctp::types::{SctpState, SctpStreamParameters};
use rtc::StatsCollectorStatsData as Stats;

fn stream(stream_id: u16) -> Option<Box<SctpStreamParameters>> {
    Some(Box::new(SctpStreamParameters {
        stream_id,
        ordered: Some(true),
        ..Default::default()
    }))
}

/// They are direct without a stream.
pub(super) fn produce_data(id: &str, stream_id: Option<u16>) -> rtc::TransportProduceDataRequest {
    rtc::TransportProduceDataRequest {
        data_producer_id: id.to_owned(),
        type_: match stream_id {
            Some(_) => rtc::data_producer_types::Type::Sctp,
            None => rtc::data_producer_types::Type::Direct,
        },
        sctp_stream_parameters: stream_id.and_then(stream),
        ..Default::default()
    }
}

pub(super) fn consume_data(
    id: &str,
    producer: &str,
    stream_id: Option<u16>,
) -> rtc::TransportConsumeDataRequest {
    rtc::TransportConsumeDataRequest {
        data_consumer_id: id.to_owned(),
        data_producer_id: producer.to_owned(),
        type_: match stream_id {
            Some(_) => rtc::data_consumer_types::Type::Sctp,
            None => rtc::data_consumer_types::Type::Direct,
        },
        sctp_stream_parameters: stream_id.and_then(stream),
        ..Default::default()
    }
}

fn create_direct(id: &str) -> Request {
    Request::RouterCreateDirectTransport(Box::new(rtc::RouterCreateDirectTransportRequest {
        transport_id: id.to_owned(),
        options: Box::new(rtc::DirectTransportOptions {
            base: Box::new(rtc::TransportOptions {
                direct: true,
                max_send_message_size: 100,
                max_receive_message_size: 100,
                ..Default::default()
            }),
        }),
    }))
}

pub(super) fn sctp_options() -> Box<rtc::TransportOptions> {
    let mut options = transport_options();

    options.max_send_message_size = 1000;
    options.max_receive_message_size = 1000;
    options
}

fn create_plain(id: &str, is_data_channel: bool) -> Request {
    let mut base = sctp_options();

    base.is_data_channel = is_data_channel;

    Request::RouterCreatePlainTransport(Box::new(rtc::RouterCreatePlainTransportRequest {
        transport_id: id.to_owned(),
        options: Box::new(rtc::PlainTransportOptions {
            base,
            listen_info: Box::new(listen_info(Protocol::Udp)),
            ..Default::default()
        }),
    }))
}

fn create_pipe(id: &str) -> Request {
    Request::RouterCreatePipeTransport(Box::new(rtc::RouterCreatePipeTransportRequest {
        transport_id: id.to_owned(),
        options: Box::new(rtc::PipeTransportOptions {
            base: sctp_options(),
            listen_info: Box::new(listen_info(Protocol::Udp)),
            ..Default::default()
        }),
    }))
}

/// Message received by a direct DataConsumer.
fn message(payload: &[u8]) -> Notification {
    Notification::DataConsumerMessage(Box::new(rtc::DataConsumerMessageNotification {
        ppid: 51,
        data: payload.to_vec(),
    }))
}

pub(super) fn send_message(data: &[u8]) -> rtc::DataProducerSendNotification {
    rtc::DataProducerSendNotification {
        ppid: 51,
        data: data.to_vec(),
        ..Default::default()
    }
}

fn notification(id: &str, body: Notification) -> Sent {
    Sent::Notification(id.to_owned(), body)
}

impl Tester {
    pub(super) fn produce_data(&mut self, transport: &str, data: rtc::TransportProduceDataRequest) {
        self.ok(transport, Request::TransportProduceData(Box::new(data)));
    }

    pub(super) fn consume_data(&mut self, transport: &str, data: rtc::TransportConsumeDataRequest) {
        self.ok(transport, Request::TransportConsumeData(Box::new(data)));
    }

    pub(super) fn send_data(&mut self, producer: &str, data: rtc::DataProducerSendNotification) {
        self.notify(producer, Notification::DataProducerSend(Box::new(data)));
    }

    /// Sends a message by means of a SCTP DataConsumer. Returns the buffered amount.
    pub(super) fn consumer_send(&mut self, consumer: &str, len: usize) -> Reply<u32> {
        let response = self.request(
            consumer,
            Request::DataConsumerSend(Box::new(rtc::DataConsumerSendRequest {
                ppid: 51,
                data: vec![1; len],
            })),
        )?;

        match response {
            Some(Response::DataConsumerSendResponse(response)) => Ok(response.buffered_amount),
            other => panic!("wrong response: {other:?}"),
        }
    }

    pub(super) fn set_threshold(
        &mut self,
        consumer: &str,
        threshold: u32,
    ) -> Reply<Option<Response>> {
        self.request(
            consumer,
            Request::DataConsumerSetBufferedAmountLowThreshold(Box::new(
                rtc::DataConsumerSetBufferedAmountLowThresholdRequest { threshold },
            )),
        )
    }

    fn data_consumer_stats(&mut self, id: &str) -> rtc::DataConsumerStats {
        match self.stats(id).remove(0) {
            Stats::DataConsumerStats(stats) => *stats,
            other => panic!("not DataConsumer stats: {other:?}"),
        }
    }

    /// Creates two transports, 'a' and 'b', connected with each other.
    fn create_connected_pair(&mut self, create: impl Fn(&str) -> Request) {
        let ports = ["a", "b"].map(|id| match self.ok("router", create(id)) {
            Some(Response::PlainTransportDump(dump)) => dump.tuple.local_port,
            Some(Response::PipeTransportDump(dump)) => dump.tuple.local_port,
            other => panic!("not a dump: {other:?}"),
        });

        for (id, port) in [("a", ports[1]), ("b", ports[0])] {
            let ip = "127.0.0.1".to_owned();
            let request = if matches!(create(id), Request::RouterCreatePipeTransport(_)) {
                Request::PipeTransportConnect(Box::new(rtc::PipeTransportConnectRequest {
                    ip,
                    port: Some(port),
                    ..Default::default()
                }))
            } else {
                Request::PlainTransportConnect(Box::new(rtc::PlainTransportConnectRequest {
                    ip: Some(ip),
                    port: Some(port),
                    ..Default::default()
                }))
            };

            self.ok(id, request);
        }
    }

    fn wait_for_sctp(&mut self, transport: &str, sctp_state: SctpState) {
        let expected = notification(
            transport,
            Notification::TransportSctpStateChange(Box::new(
                rtc::TransportSctpStateChangeNotification { sctp_state },
            )),
        );

        self.run_until(|this| this.sent.contains(&expected).then_some(()));
    }
}

#[test]
fn direct_messages() {
    let mut tester = Tester::new();

    tester.ok("router", create_direct("t"));
    tester.produce_data("t", produce_data("dp", None));

    for (id, subchannels) in [("dc0", vec![]), ("dc1", vec![1, 3]), ("dc2", vec![2])] {
        tester.consume_data(
            "t",
            rtc::TransportConsumeDataRequest {
                subchannels: Some(subchannels),
                ..consume_data(id, "dp", None)
            },
        );
    }

    tester.take_sent();

    // Subchannels, required one, ignored one and who receives it.
    for (subchannels, required_subchannel, ignored_subchannel, receivers) in [
        (vec![], None, None, &["dc0", "dc1", "dc2"][..]),
        (vec![1, 2], None, None, &["dc1", "dc2"]),
        (vec![1, 2], Some(3), None, &["dc1"]),
        (vec![], None, Some(2), &["dc0", "dc1"]),
        (vec![1], None, Some(3), &[]),
        (vec![9], None, None, &[]),
    ] {
        tester.send_data(
            "dp",
            rtc::DataProducerSendNotification {
                subchannels: Some(subchannels),
                required_subchannel,
                ignored_subchannel,
                ..send_message(b"hi")
            },
        );

        let expected: Vec<_> = receivers
            .iter()
            .map(|id| notification(id, message(b"hi")))
            .collect();

        assert_eq!(tester.take_sent(), expected);
    }

    let Stats::DataProducerStats(stats) = tester.stats("dp").remove(0) else {
        panic!("not DataProducer stats");
    };

    assert_eq!(stats.id, "data-producer-dp");
    assert_eq!((stats.messages_received, stats.bytes_received), (6, 12));
    assert_eq!((stats.sctp_stream_id, stats.sctp_state), (None, None));

    let stats = tester.data_consumer_stats("dc1");

    assert_eq!(stats.id, "data-consumer-dc1");
    assert_eq!((stats.messages_sent, stats.bytes_sent), (4, 8));

    let stats = tester.transport_stats("t");

    assert_eq!((stats.packets_received, stats.bytes_received), (6, 12));
    assert_eq!((stats.packets_sent, stats.bytes_sent), (8, 16));

    // Too big ones and those that nobody handles are just logged.
    tester.take_sent();
    tester.send_data("dp", send_message(&[1; 101]));
    tester.send_data("nobody", send_message(b"hi"));

    for id in ["dc0", "router", "t"] {
        tester.send_data(id, send_message(b"hi"));
    }

    tester.notify("dp", Notification::ProducerSend(Box::default()));
    assert_eq!(tester.take_sent(), []);
}

#[test]
fn pause_and_close() {
    use Notification::{
        DataConsumerDataProducerClose as Close, DataConsumerDataProducerPause as Pause,
        DataConsumerDataProducerResume as Resume,
    };

    // NOTE: With more threads the notifications may come after the reply.
    let mut tester = Tester::with_threads(1);

    for id in ["t1", "t2"] {
        tester.ok("router", create_direct(id));
    }

    tester.produce_data("t1", produce_data("dp", None));
    tester.consume_data("t2", consume_data("dc1", "dp", None));
    tester.consume_data("t2", consume_data("dc2", "dp", None));
    tester.take_sent();

    // Notified just once, before the reply.
    tester.ok("dp", Request::DataProducerPause(Box::default()));
    tester.ok("dp", Request::DataProducerPause(Box::default()));
    assert_eq!(
        tester.take_sent(),
        [
            notification("dc1", Pause(Box::default())),
            notification("dc2", Pause(Box::default())),
            Sent::Reply(None),
            Sent::Reply(None),
        ]
    );
    tester.send_data("dp", send_message(b"lost"));
    assert_eq!(tester.take_sent(), []);

    // Those created while it is paused know it.
    let response = tester.ok(
        "t2",
        Request::TransportConsumeData(Box::new(consume_data("dc3", "dp", None))),
    );

    let Some(Response::DataConsumerDump(dump)) = response else {
        panic!("not a dump");
    };

    assert!(dump.data_producer_paused && !dump.paused);
    tester.ok("dp", Request::DataProducerResume(Box::default()));
    assert_eq!(tester.take_notifications("dc3"), [Resume(Box::default())]);

    tester.ok("dc1", Request::DataConsumerPause(Box::default()));
    tester.send_data("dp", send_message(b"hi"));
    assert_eq!(tester.take_notifications("dc1"), []);
    tester.ok("dc1", Request::DataConsumerResume(Box::default()));
    tester.send_data("dp", send_message(b"hi"));
    assert_eq!(tester.take_notifications("dc1"), [message(b"hi")]);

    let close_consumer = |id: &str| {
        Request::TransportCloseDataConsumer(Box::new(rtc::TransportCloseDataConsumerRequest {
            data_consumer_id: id.to_owned(),
        }))
    };

    tester.ok("t2", close_consumer("dc3"));
    assert_eq!(tester.take_notifications("dc3"), []);
    // It belongs to the other transport.
    assert_error(
        tester.request("t1", close_consumer("dc1")),
        ErrorKind::NotFound,
        "DataConsumer not found [method:transport.closeDataConsumer]",
    );

    // Closed along with their DataProducer.
    let close_producer = || {
        Request::TransportCloseDataProducer(Box::new(rtc::TransportCloseDataProducerRequest {
            data_producer_id: "dp".to_owned(),
        }))
    };

    tester.take_sent();
    tester.ok("t1", close_producer());
    assert_eq!(
        tester.take_sent(),
        [
            notification("dc1", Close(Box::default())),
            notification("dc2", Close(Box::default())),
            Sent::Reply(None),
        ]
    );
    assert_error(
        tester.request("t1", close_producer()),
        ErrorKind::NotFound,
        "DataProducer not found [method:transport.closeDataProducer]",
    );
    assert_error(
        tester.request("dc1", Request::DataConsumerDump(Box::default())),
        ErrorKind::NotFound,
        "Channel request handler with ID dc1 not found [method:dataConsumer.dump]",
    );
    // Sent before knowing that it was closed.
    tester.send_data("dp", send_message(b"late"));

    // Closed along with the transport of their DataProducer. Ids can be used again.
    tester.produce_data("t1", produce_data("dp", None));
    tester.consume_data("t2", consume_data("dc1", "dp", None));
    tester.take_sent();
    tester.close_transport("t1");
    assert_eq!(tester.take_notifications("dc1"), [Close(Box::default())]);

    let dump = tester.router_dump();

    assert_eq!(dump.transport_ids, ["t2"]);
    assert_eq!(dump.map_data_producer_id_data_consumer_ids, []);
    assert_eq!(dump.map_data_consumer_id_data_producer_id, []);
}

#[test]
fn wrong_requests() {
    use ErrorKind::{Generic, NotFound, Type};

    let mut tester = Tester::new();
    let mut without_sctp = create_plain("nosctp", false);

    if let Request::RouterCreatePlainTransport(request) = &mut without_sctp {
        request.options.base.enable_sctp = false;
    }

    tester.ok("router", create_direct("direct"));
    tester.ok("router", create_plain("sctp", false));
    tester.ok("router", without_sctp);
    tester.produce_data("direct", produce_data("dp", None));
    tester.produce_data("sctp", produce_data("dp1", Some(1)));
    tester.consume_data("sctp", consume_data("dc1", "dp", Some(1)));

    let without_stream = rtc::TransportProduceDataRequest {
        sctp_stream_parameters: None,
        ..produce_data("x", Some(2))
    };

    for (transport, data, kind, text) in [
        (
            "nosctp",
            produce_data("x", Some(2)),
            Generic,
            "SCTP not enabled and not a direct Transport",
        ),
        (
            "direct",
            produce_data("dp", None),
            Generic,
            "a DataProducer with same dataProducerId already exists [method:transport.produceData]",
        ),
        (
            "direct",
            produce_data("x", Some(2)),
            Type,
            "cannot create a DataProducer of type 'sctp', SCTP not enabled in this Transport",
        ),
        (
            "sctp",
            produce_data("x", None),
            Type,
            "cannot create a DataProducer of type 'direct', not a direct Transport",
        ),
        ("sctp", without_stream, Type, "missing sctpStreamParameters"),
        (
            "sctp",
            produce_data("x", Some(1)),
            Generic,
            "streamId already exists in SCTP listener [streamId:1]",
        ),
        (
            "sctp",
            produce_data("x", Some(65535)),
            Type,
            "streamId must not be greater than 65534",
        ),
    ] {
        assert_error(
            tester.request(transport, Request::TransportProduceData(Box::new(data))),
            kind,
            text,
        );
    }

    for (transport, data, kind, text) in [
        (
            "nosctp",
            consume_data("x", "dp", Some(2)),
            Generic,
            "SCTP not enabled and not a direct Transport",
        ),
        (
            "sctp",
            consume_data("dc1", "dp", Some(2)),
            Generic,
            "a DataConsumer with same dataConsumerId already exists [method:transport.consumeData]",
        ),
        (
            "direct",
            consume_data("x", "dp", Some(2)),
            Type,
            "cannot create a DataConsumer of type 'sctp', SCTP not enabled in this Transport",
        ),
        (
            "sctp",
            consume_data("x", "dp", None),
            Type,
            "cannot create a DataConsumer of type 'direct', not a direct Transport",
        ),
        (
            "sctp",
            consume_data("x", "dp", Some(1)),
            Generic,
            "an SCTP DataConsumer with same streamId 1 already exists \
             [method:transport.consumeData]",
        ),
        (
            "sctp",
            consume_data("x", "nobody", Some(2)),
            NotFound,
            "DataProducer not found [dataProducerId:nobody]",
        ),
    ] {
        assert_error(
            tester.request(transport, Request::TransportConsumeData(Box::new(data))),
            kind,
            text,
        );
    }

    assert_error(
        tester.request(
            "sctp",
            Request::TransportConsumeData(Box::new(rtc::TransportConsumeDataRequest {
                sctp_stream_parameters: None,
                ..consume_data("x", "dp", Some(2))
            })),
        ),
        Type,
        "missing sctpStreamParameters",
    );

    // None of them left anything behind.
    tester.produce_data("sctp", produce_data("x", Some(2)));
    tester.consume_data("sctp", consume_data("y", "x", Some(2)));
    tester.consume_data("direct", consume_data("dcdirect", "dp", None));

    for request in [
        Request::DataConsumerGetBufferedAmount(Box::default()),
        Request::DataConsumerSetBufferedAmountLowThreshold(Box::default()),
        Request::DataConsumerSend(Box::default()),
    ] {
        assert_error(
            tester.request("dcdirect", request),
            Type,
            "invalid DataConsumer type",
        );
    }

    assert_error(
        tester.set_threshold("dc1", 262_144),
        Type,
        "threshold (262144) must be lower than sctpPerStreamSendQueueLimit (262144)",
    );
    assert_error(
        tester.consumer_send("dc1", 1001),
        Type,
        "given message exceeds maxMessageSize value [maxMessageSize:1000, len:1001]",
    );
    assert_error(
        tester.request("dc1", Request::TransportDump(Box::default())),
        Generic,
        "unknown method 'transport.dump'",
    );
}

#[test]
fn subchannels_can_be_changed() {
    let mut tester = Tester::new();

    tester.ok("router", create_direct("t"));
    tester.produce_data("t", produce_data("dp", None));
    tester.consume_data("t", consume_data("dc", "dp", None));

    for (request, expected) in [
        (
            Request::DataConsumerSetSubchannels(Box::new(rtc::DataConsumerSetSubchannelsRequest {
                subchannels: vec![3, 1, 3],
            })),
            vec![1, 3],
        ),
        (
            Request::DataConsumerAddSubchannel(Box::new(rtc::DataConsumerAddSubchannelRequest {
                subchannel: 2,
            })),
            vec![1, 2, 3],
        ),
        (
            Request::DataConsumerRemoveSubchannel(Box::new(
                rtc::DataConsumerRemoveSubchannelRequest { subchannel: 1 },
            )),
            vec![2, 3],
        ),
    ] {
        let subchannels = match tester.ok("dc", request) {
            Some(Response::DataConsumerSetSubchannelsResponse(response)) => response.subchannels,
            Some(Response::DataConsumerAddSubchannelResponse(response)) => response.subchannels,
            Some(Response::DataConsumerRemoveSubchannelResponse(response)) => response.subchannels,
            other => panic!("wrong response: {other:?}"),
        };

        assert_eq!(subchannels, expected);
    }
}

/// Messages go from a direct DataProducer to a direct DataConsumer through a pair of transports.
#[test]
fn messages_over_sctp() {
    for is_pipe in [false, true] {
        let mut tester = Tester::new();

        tester.create_connected_pair(|id| {
            if is_pipe {
                create_pipe(id)
            } else {
                create_plain(id, false)
            }
        });
        tester.ok("router", create_direct("direct"));
        tester.produce_data("direct", produce_data("dp", None));
        tester.consume_data("b", consume_data("dcb", "dp", Some(1)));
        tester.produce_data("a", produce_data("dpa", Some(1)));
        tester.consume_data(
            "direct",
            rtc::TransportConsumeDataRequest {
                subchannels: Some(vec![7]),
                ..consume_data("dc", "dpa", None)
            },
        );
        tester.wait_for_sctp("b", SctpState::Connected);
        tester.wait_for_sctp("a", SctpState::Connected);

        // The states in order, along with what was negotiated.
        let notifications = tester.take_notifications("a");

        assert!(matches!(
            &notifications[..],
            [
                Notification::TransportSctpStateChange(connecting),
                Notification::TransportSctpNegotiatedCapabilities(_),
                Notification::TransportSctpStateChange(connected),
            ] if connecting.sctp_state == SctpState::Connecting
                && connected.sctp_state == SctpState::Connected
        ));

        for (payload, subchannels) in [
            (&[1; 10][..], vec![8]),
            (b"hi", vec![7, 8]),
            // As long as allowed. What a PipeTransport adds does not count.
            (&[2; 100], vec![7]),
        ] {
            tester.send_data(
                "dp",
                rtc::DataProducerSendNotification {
                    // Just PipeTransports carry them.
                    subchannels: is_pipe.then_some(subchannels),
                    ..send_message(payload)
                },
            );
        }

        let expected = if is_pipe {
            vec![message(b"hi"), message(&[2; 100])]
        } else {
            vec![message(&[1; 10]), message(b"hi"), message(&[2; 100])]
        };

        let mut received = Vec::new();

        tester.run_until(|this| {
            received.extend(this.take_notifications("dc"));
            (received.len() >= expected.len()).then_some(())
        });
        assert_eq!(received, expected);
        assert_eq!(tester.data_consumer_stats("dcb").messages_sent, 3);

        // Order of the stats objects.
        let stats = tester.stats("a");

        assert!(matches!(
            &stats[..],
            [
                Stats::TransportStats(_),
                Stats::TransportTupleStats(_),
                Stats::SctpTransportStats(sctp),
            ] if sctp.id == "sctp-transport-a" && sctp.transport_id == "transport-a"
        ));

        // The DataConsumer itself can also send messages.
        assert!(tester.consumer_send("dcb", 1000).is_ok());

        // The other side is told that the transport is closed.
        tester.take_sent();
        tester.close_transport("a");
        tester.wait_for_sctp("b", SctpState::Closed);
        assert_error(
            tester.consumer_send("dcb", 10),
            ErrorKind::Generic,
            "message send failed",
        );
    }
}

#[test]
fn data_channels_are_closed_by_the_remote_side() {
    let mut tester = Tester::new();

    tester.create_connected_pair(|id| create_plain(id, true));
    tester.ok("router", create_direct("direct"));
    tester.produce_data("direct", produce_data("dp", None));

    for id in 1..=3 {
        tester.produce_data("b", produce_data(&format!("dpb{id}"), Some(id)));
        tester.consume_data("a", consume_data(&format!("dca{id}"), "dp", Some(id)));
    }

    tester.wait_for_sctp("a", SctpState::Connected);
    tester.wait_for_sctp("b", SctpState::Connected);

    for id in ["dpb1", "dpb3"] {
        tester.ok(
            "b",
            Request::TransportCloseDataProducer(Box::new(rtc::TransportCloseDataProducerRequest {
                data_producer_id: id.to_owned(),
            })),
        );
    }

    tester.run_until(|this| {
        let dump = this.router_dump();

        (dump.map_data_consumer_id_data_producer_id.len() == 1).then_some(())
    });

    // The other one still works, and the streams can be used again.
    tester.consumer_send("dca2", 10).unwrap();
    tester.consume_data("a", consume_data("dca1", "dp", Some(1)));
    tester.consumer_send("dca1", 10).unwrap();

    let dump = tester.router_dump();
    let consumers = dump
        .map_data_producer_id_data_consumer_ids
        .into_iter()
        .find(|entry| entry.data_producer_id == "dp")
        .unwrap()
        .data_consumer_ids;

    assert_eq!(consumers, ["dca2", "dca1"]);
}

#[test]
fn send_buffer_full() {
    let buffer_full = || {
        notification(
            "dc",
            Notification::DataConsumerSctpSendBufferFull(Box::default()),
        )
    };
    let mut tester = Tester::new();

    // Not connected yet, so messages are just queued.
    tester.ok("router", create_plain("a", false));
    tester.ok("router", create_direct("direct"));
    tester.produce_data("direct", produce_data("dp", None));
    tester.consume_data("a", consume_data("dc", "dp", Some(1)));
    assert_eq!(tester.consumer_send("dc", 1000), Ok(1000));
    assert_eq!(tester.consumer_send("dc", 1000), Ok(2000));

    let mut num_sent = 2;
    let error = loop {
        tester.take_sent();

        if let Err(error) = tester.consumer_send("dc", 1000) {
            break error;
        }

        num_sent += 1;
    };

    assert_eq!(error, (ErrorKind::Generic, "sctpsendbufferfull".to_owned()));
    // It is notified after the reply.
    assert_eq!(
        tester.take_sent(),
        [
            Sent::Reply(Some("sctpsendbufferfull".to_owned())),
            buffer_full()
        ]
    );

    // Same with a message of its DataProducer.
    tester.send_data("dp", send_message(&[1; 100]));
    assert_eq!(tester.take_sent(), [buffer_full()]);

    // Those that were rejected do not count.
    let stats = tester.data_consumer_stats("dc");

    assert_eq!(
        (stats.messages_sent, stats.bytes_sent),
        (num_sent, num_sent * 1000)
    );
}
