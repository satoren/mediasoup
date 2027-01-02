//! Data channels whose remote side is an association that is not in a Transport.

use super::data::{consume_data, produce_data, sctp_options, send_message};
use super::web_rtc::{individual, options, Client};
use super::*;
use crate::rtc::data_message::MessageFilter;
use crate::rtc::sctp::{
    Association, AssociationEvent, Message, SctpOptions, SendMessageOptions, SendMessageStatus,
};
use crate::utils::crypto::crc32c;

enum Path {
    Plain(UdpSocket),
    WebRtc(Box<Client>),
}

struct Peer {
    path: Path,
    association: Association,
    events: Vec<AssociationEvent>,
}

fn new_association() -> Association {
    Association::new(SctpOptions::default(), /*is_data_channel*/ true)
}

impl Peer {
    fn new(path: Path) -> Self {
        Self {
            path,
            association: new_association(),
            events: Vec::new(),
        }
    }

    fn receive(&mut self) -> Vec<Vec<u8>> {
        match &mut self.path {
            Path::Plain(socket) => {
                let mut buffer = [0; 65536];

                std::iter::from_fn(|| {
                    let len = socket.recv(&mut buffer).ok()?;

                    Some(buffer[..len].to_vec())
                })
                .collect()
            }
            Path::WebRtc(client) => {
                client.process();

                std::mem::take(&mut client.application_data)
            }
        }
    }

    fn send(&mut self, data: &[u8]) {
        match &mut self.path {
            Path::Plain(socket) => {
                socket.send(data).unwrap();
            }
            Path::WebRtc(client) => {
                assert!(client.dtls.send_application_data(data));
                client.process();
            }
        }
    }

    fn process(&mut self, now_us: i64) {
        for data in self.receive() {
            self.association.receive(&data, now_us);
        }

        self.association.handle_timeout(now_us);

        while let Some(data) = self.association.poll_transmit() {
            self.send(&data);
        }

        self.events
            .extend(std::iter::from_fn(|| self.association.poll_event()));
    }

    fn send_message(&mut self, tester: &Tester, stream_id: u16, payload: Vec<u8>) {
        self.send_message_with_ppid(tester, stream_id, 51, payload);
    }

    fn send_message_with_ppid(
        &mut self,
        tester: &Tester,
        stream_id: u16,
        ppid: u32,
        payload: Vec<u8>,
    ) {
        let status = self.association.send_message(
            Message::new(stream_id, ppid, payload),
            &SendMessageOptions::default(),
            tester.worker.shared.clock.now_us(),
        );

        assert_eq!(status, SendMessageStatus::Success);
    }

    /// Payloads of the messages received since the last call.
    fn take_messages(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.events)
            .into_iter()
            .filter_map(|event| match event {
                AssociationEvent::MessageReceived(message) => Some(message.payload),
                _ => None,
            })
            .collect()
    }

    /// Whether the Worker reset the given stream.
    fn is_reset(&self, stream_id: u16) -> bool {
        self.events.iter().any(|event| {
            matches!(event, AssociationEvent::InboundStreamsReset(streams)
                if *streams == [stream_id])
        })
    }

    /// Requests of the Worker to reset streams.
    fn num_resets(&self) -> usize {
        self.events
            .iter()
            .filter(|event| matches!(event, AssociationEvent::InboundStreamsReset(_)))
            .count()
    }

    fn is_connected(&self) -> bool {
        self.events
            .iter()
            .any(|event| matches!(event, AssociationEvent::Connected))
    }
}

fn sctp_state(sctp_state: SctpState) -> Notification {
    Notification::TransportSctpStateChange { sctp_state }
}

impl Tester {
    /// Runs both sides until the closure returns something.
    fn run_with_peer<R>(
        &mut self,
        peer: &mut Peer,
        mut f: impl FnMut(&mut Self, &mut Peer) -> Option<R>,
    ) -> R {
        self.run_until(|this| {
            peer.process(this.worker.shared.clock.now_us());
            f(this, peer)
        })
    }

    /// Gives some time to things that must not happen.
    fn run_for_a_while_with_peer(&mut self, peer: &mut Peer) {
        for _ in 0..20 {
            self.step();
            peer.process(self.worker.shared.clock.now_us());
        }
    }

    fn direct_messages(&mut self) -> Vec<Vec<u8>> {
        self.take_notifications("dcdirect")
            .into_iter()
            .map(|body| match body {
                Notification::DataConsumerMessage { data, .. } => data,
                body => panic!("unexpected notification: {body:?}"),
            })
            .collect()
    }

    /// Those of the Transport 't' go to and come from a DirectTransport.
    fn create_data_entities(&mut self) {
        self.create_direct("direct");
        self.produce_data("direct", produce_data("dpdirect", None));
        self.produce_data("t", produce_data("dpt", Some(1)));
        self.consume_data("direct", consume_data("dcdirect", "dpt", None));
        self.consume_data("t", consume_data("dct", "dpdirect", Some(1)));
    }

    fn connect_plain_peer(&mut self, options: TransportOptions, is_pipe: bool) -> Peer {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let ip = "127.0.0.1".to_owned();
        let (create, connect) = if is_pipe {
            (
                Request::RouterCreatePipeTransport(Box::new(pipe_request("t", options))),
                Request::PipeTransportConnect(PipeTransportConnectRequest {
                    ip,
                    port,
                    srtp_parameters: None,
                }),
            )
        } else {
            (
                Request::RouterCreatePlainTransport(Box::new(plain_request("t", options))),
                Request::PlainTransportConnect(PlainTransportConnectRequest {
                    ip: Some(ip),
                    port: Some(port),
                    ..Default::default()
                }),
            )
        };
        let local_port = match self.ok("router", create) {
            ResponseData::PlainTransportDump(dump) => dump.tuple.local_port(),
            ResponseData::PipeTransportDump(dump) => dump.tuple.local_port(),
            other => panic!("not a dump: {other:?}"),
        };

        socket.connect(("127.0.0.1", local_port)).unwrap();
        socket.set_nonblocking(true).unwrap();
        self.ok("t", connect);

        Peer::new(Path::Plain(socket))
    }
}

fn data_channel_options() -> TransportOptions {
    let mut options = sctp_options();

    options.is_data_channel = true;
    options
}

#[test]
fn data_channels_over_web_rtc() {
    let mut tester = Tester::new();
    let dump = tester
        .try_web_rtc(RouterCreateWebRtcTransportRequest {
            base: data_channel_options(),
            ..options("t", individual(vec![listen_info(TransportProtocol::Tcp)]))
        })
        .unwrap();
    let mut client = Client::new(&dump, TransportProtocol::Tcp);

    tester.create_data_entities();
    // It must wait for DTLS.
    tester.send_data("dpdirect", send_message(b"early"));
    tester.connect_client("t", &mut client);

    let mut peer = Peer::new(Path::WebRtc(Box::new(client)));

    peer.association
        .connect(tester.worker.shared.clock.now_us());

    let early = tester.run_with_peer(&mut peer, |_, peer| {
        Some(peer.take_messages()).filter(|messages| !messages.is_empty())
    });

    assert_eq!(early, [b"early"]);
    peer.send_message(&tester, 1, b"hello".to_vec());
    // Nobody handles it.
    peer.send_message(&tester, 2, b"lost".to_vec());

    let messages = tester.run_with_peer(&mut peer, |tester, _| {
        Some(tester.direct_messages()).filter(|messages| !messages.is_empty())
    });

    assert_eq!(messages, [b"hello"]);
    tester.run_with_peer(&mut peer, |tester, _| {
        tester
            .has_logged("no suitable DataProducer for received SCTP message [streamId:2]")
            .then_some(())
    });

    // Unlike media, what is sent while ICE is disconnected is not lost.
    let Path::WebRtc(client) = &mut peer.path else {
        unreachable!()
    };

    client.change_socket(&dump, TransportProtocol::Tcp);
    tester.run_until(|tester| {
        (tester.web_rtc_dump("t").ice_state == types::IceState::Disconnected).then_some(())
    });
    assert_eq!(tester.consumer_send("dct", 10), Ok(0));
    assert!(tester.has_logged("not connected, cannot send SCTP data"));
    client.bind();
    assert_eq!(
        tester.run_with_peer(&mut peer, |_, peer| {
            Some(peer.take_messages()).filter(|messages| !messages.is_empty())
        }),
        [[1; 10]]
    );

    // What is known about them.
    let ResponseData::DataProducerDump(dump) = tester.ok("dpt", Request::DataProducerDump) else {
        panic!("not a dump");
    };

    assert_eq!((dump.id.as_str(), dump.paused), ("dpt", false));
    assert_eq!(dump.sctp_stream_parameters.unwrap().stream_id, 1);

    let ResponseData::DataConsumerDump(dump) = tester.ok("dct", Request::DataConsumerDump) else {
        panic!("not a dump");
    };

    assert_eq!(
        (dump.id.as_str(), dump.data_producer_id.as_str()),
        ("dct", "dpdirect")
    );
    assert_eq!(dump.sctp_stream_parameters.unwrap().stream_id, 1);

    for id in ["dpt", "dct"] {
        assert_error(
            tester.request(id, Request::RouterDump),
            ErrorKind::Generic,
            "unknown method 'router.dump'",
        );
    }

    // Both sides are told to close the data channel.
    let now_us = tester.worker.shared.clock.now_us();

    // Closing just one DataConsumer tells it to the remote side.
    tester.consume_data("t", consume_data("dcother", "dpdirect", Some(3)));
    tester.ok(
        "t",
        Request::TransportCloseDataConsumer(DataConsumerIdRequest {
            data_consumer_id: "dcother".to_owned(),
        }),
    );
    tester.run_with_peer(&mut peer, |_, peer| peer.is_reset(3).then_some(()));

    // Closing both directions of a data channel needs just one reset.
    tester.take_sent();
    peer.events.clear();
    peer.send_message(&tester, 1, b"last".to_vec());
    peer.association.reset_streams(&[1], now_us);
    tester.run_with_peer(&mut peer, |_, peer| peer.is_reset(1).then_some(()));
    tester.run_for_a_while_with_peer(&mut peer);
    assert_eq!(peer.num_resets(), 1);

    let notifications: Vec<_> = tester
        .take_sent()
        .into_iter()
        .filter_map(|sent| match sent {
            Sent::Notification(id, body) => Some((id, body)),
            Sent::Reply(_) => None,
        })
        .collect();
    // NOTE: There is no order between both groups if the Transports are in different threads.
    let (direct, others): (Vec<_>, Vec<_>) = notifications
        .into_iter()
        .partition(|(id, _)| id == "dcdirect");

    assert_eq!(
        direct.into_iter().map(|(_, body)| body).collect::<Vec<_>>(),
        [
            Notification::DataConsumerMessage {
                ppid: 51,
                data: b"last".to_vec()
            },
            Notification::DataConsumerDataProducerClose,
        ]
    );
    assert_eq!(
        others,
        [
            ("dct".to_owned(), Notification::DataConsumerRemoteClose),
            ("dpt".to_owned(), Notification::DataProducerRemoteClose),
        ]
    );

    let dump = tester.transport_base_dump("t");

    assert!(dump.data_producer_ids.is_empty());
    assert!(dump.data_consumer_ids.is_empty());
    assert!(dump.sctp_listener.unwrap().stream_id_table.is_empty());

    // The stream can be used again.
    tester.produce_data("t", produce_data("dpt", Some(1)));
    tester.consume_data("direct", consume_data("dcdirect", "dpt", None));
    peer.send_message(&tester, 1, b"again".to_vec());
    assert_eq!(
        tester.run_with_peer(&mut peer, |tester, _| {
            Some(tester.direct_messages()).filter(|messages| !messages.is_empty())
        }),
        [b"again"]
    );
}

#[test]
fn data_channels_opened_in_band() {
    const DCEP_PPID: u32 = 50;
    /// Reliable and ordered, without label nor protocol.
    const OPEN: [u8; 12] = [3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    let mut tester = Tester::new();
    let mut peer = tester.connect_plain_peer(data_channel_options(), /*is_pipe*/ false);

    tester.create_data_entities();
    tester.run_with_peer(&mut peer, |_, peer| peer.is_connected().then_some(()));
    peer.events.clear();

    tester.produce_data("t", produce_data("dpother", Some(3)));

    // There is no DataProducer for the last one.
    for stream_id in [1, 3, 5] {
        peer.send_message_with_ppid(&tester, stream_id, DCEP_PPID, OPEN.to_vec());
    }

    // What is not known is not answered.
    peer.send_message_with_ppid(&tester, 1, DCEP_PPID, vec![9]);
    peer.send_message(&tester, 1, b"hello".to_vec());

    // The DataConsumers just get the last message.
    assert_eq!(
        tester.run_with_peer(&mut peer, |tester, _| {
            Some(tester.direct_messages()).filter(|messages| !messages.is_empty())
        }),
        [b"hello"]
    );

    let mut answers = Vec::new();

    tester.run_with_peer(&mut peer, |_, peer| {
        answers.extend(peer.events.drain(..).filter_map(|event| match event {
            AssociationEvent::MessageReceived(message) => {
                Some((message.stream_id, message.ppid, message.payload))
            }
            _ => None,
        }));
        (answers.len() >= 3).then_some(())
    });
    assert_eq!(answers, [1, 3, 5].map(|id| (id, DCEP_PPID, vec![2])));

    // Nobody else would reset it, so the remote side could not use the stream again.
    let now_us = tester.worker.shared.clock.now_us();

    peer.association.reset_streams(&[5], now_us);
    tester.run_with_peer(&mut peer, |_, peer| peer.is_reset(5).then_some(()));

    // The remote side answers to the closure by resetting its own side. Resetting ours again could close
    // a newer data channel that uses the same stream.
    peer.events.clear();
    tester.close_data_producer("t", "dpother");
    tester.run_with_peer(&mut peer, |_, peer| peer.is_reset(3).then_some(()));
    peer.association
        .reset_streams(&[3], tester.worker.shared.clock.now_us());
    tester.run_for_a_while_with_peer(&mut peer);
    assert_eq!(peer.num_resets(), 1);
}

/// Once the application knows that it is closed it can use its id again, and nobody must take the copy of
/// the closed one for the new one.
#[test]
fn copies_are_closed_before_telling_that_the_remote_side_did_it() {
    use crate::threads::{LinkMessage, Message};

    let mut tester = Tester::with_threads(2);

    tester.create_direct("direct");

    let mut peer = tester.connect_plain_peer(data_channel_options(), /*is_pipe*/ false);

    tester.produce_data("t", produce_data("dp", Some(1)));
    tester.consume_data("direct", consume_data("dcdirect", "dp", None));
    // The ends of the link besides them.
    assert_eq!(tester.transports_by_thread(), [2, 2]);
    tester.run_with_peer(&mut peer, |_, peer| peer.is_connected().then_some(()));
    tester.take_sent();

    let clock = &tester.worker.shared.clock;
    let (worker, poll) = &mut tester.others[0];
    let mut events = Events::with_capacity(16);
    let mut messages = Vec::new();
    let is_notification = |message: &Message| {
        matches!(
            message,
            Message::Output(WorkerMessage::Notification {
                body: Notification::DataProducerRemoteClose,
                ..
            })
        )
    };
    let start = Instant::now();

    peer.association.reset_streams(&[1], clock.now_us());

    // The main thread does nothing in the meantime.
    while !messages.iter().any(is_notification) {
        assert!(start.elapsed() < TIMEOUT);
        peer.process(clock.now_us());
        poll.poll(&mut events, Some(Duration::from_millis(1)))
            .unwrap();
        events
            .iter()
            .for_each(|event| worker.handle_net_event(event));
        messages.extend(tester.worker.shared.threads.take());
    }

    messages.retain(|message| {
        is_notification(message) || matches!(message, Message::Link(_, LinkMessage::Closed))
    });
    assert_eq!(messages.len(), 2);
    assert!(is_notification(&messages[1]));

    let threads = Arc::clone(tester.worker.shared.threads.threads().unwrap());

    threads.send_now(MAIN_THREAD, messages.into_iter());
    tester.settle_threads();
    assert_eq!(
        tester.take_notifications("dcdirect"),
        [Notification::DataConsumerDataProducerClose]
    );
    assert_eq!(tester.transports_by_thread(), [1, 1]);
}

#[test]
fn restart_and_closure_by_the_remote_side() {
    let mut tester = Tester::new();
    let mut peer = tester.connect_plain_peer(sctp_options(), /*is_pipe*/ false);

    tester.create_data_entities();
    tester.run_with_peer(&mut peer, |_, peer| peer.is_connected().then_some(()));

    // It crashes and starts again from the same address.
    peer.association = new_association();
    peer.events.clear();
    peer.association
        .connect(tester.worker.shared.clock.now_us());
    tester.run_with_peer(&mut peer, |tester, peer| {
        (peer.is_connected() && tester.has_logged("SCTP association restarted")).then_some(())
    });
    peer.send_message(&tester, 1, b"again".to_vec());
    assert_eq!(
        tester.run_with_peer(&mut peer, |tester, _| {
            Some(tester.direct_messages()).filter(|messages| !messages.is_empty())
        }),
        [b"again"]
    );

    tester.take_sent();
    peer.association.close();
    tester.run_with_peer(&mut peer, |tester, _| {
        tester.has_sent(|body| *body == sctp_state(SctpState::Closed))
    });
    // The DataConsumer cannot be used anymore.
    assert_error(
        tester.consumer_send("dct", 1),
        ErrorKind::Generic,
        "message send failed",
    );
    assert_eq!(
        tester.transport_stats("t").sctp_state,
        Some(crate::types::SctpState::Closed)
    );
}

#[test]
fn failure_before_being_connected() {
    let mut tester = Tester::new();
    let mut peer = tester.connect_plain_peer(sctp_options(), /*is_pipe*/ false);

    tester.create_data_entities();

    let init = tester.run_until(|_| peer.receive().into_iter().next());
    // Common header, with the ports swapped and the tag of the INIT, and an ABORT chunk.
    let mut abort = [
        &init[2..4],
        &init[..2],
        &init[16..20],
        &[0; 4],
        &[6, 0, 0, 4],
    ]
    .concat();
    let checksum = crc32c(&abort).to_be_bytes();

    abort[8..12].copy_from_slice(&checksum);

    // As in C++, it is ignored until something else is known about the remote side.
    peer.send(&abort);
    tester.run_until_logged("invalid verification tag");

    // Answer to the INIT, and abort once the COOKIE ECHO chunk is received.
    peer.association
        .receive(&init, tester.worker.shared.clock.now_us());

    while let Some(packet) = peer.association.poll_transmit() {
        // It also starts by its own, which would not be noticed.
        if packet[12] == 2 {
            peer.send(&packet);
        }
    }

    tester.run_until(|_| {
        peer.receive()
            .iter()
            .any(|packet| packet[12] == 10)
            .then_some(())
    });
    peer.send(&abort);
    tester.run_until(|this| this.has_sent(|body| *body == sctp_state(SctpState::Failed)));
}

#[test]
fn sctp_that_is_not_expected() {
    let mut tester = Tester::new();
    let mut peer = tester.connect_plain_peer(TransportOptions::default(), /*is_pipe*/ false);

    peer.association.connect(0);
    tester.logs.clear();
    tester.run_with_peer(&mut peer, |tester, _| {
        tester
            .has_logged("ignoring SCTP packet (SCTP not enabled)")
            .then_some(())
    });
    tester.close_transport("t");

    // The room for what a PipeTransport adds to the messages cannot be used by others.
    let mut peer = tester.connect_plain_peer(sctp_options(), /*is_pipe*/ true);

    tester.create_data_entities();
    peer.send_message(&tester, 1, vec![1; 1001]);
    peer.send_message(&tester, 1, vec![1; 1000]);
    assert_eq!(
        tester.run_with_peer(&mut peer, |tester, _| {
            Some(tester.direct_messages()).filter(|messages| !messages.is_empty())
        }),
        [vec![1; 1000]]
    );
    assert!(tester.has_logged(
        "dropping too large received message [messageByteLength:1001, maxReceiveMessageSize:1000]"
    ));

    // Subchannels that its DataConsumer does not carry are not told to the other side.
    tester.ok(
        "dct",
        Request::DataConsumerSetSubchannels(DataConsumerSetSubchannelsRequest {
            subchannels: vec![4, 5],
        }),
    );
    peer.take_messages();
    tester.send_data(
        "dpdirect",
        DataProducerSendNotification {
            subchannels: vec![5, 6],
            ..send_message(b"hi")
        },
    );

    let mut messages = tester.run_with_peer(&mut peer, |_, peer| {
        Some(peer.take_messages()).filter(|messages| !messages.is_empty())
    });
    let filter = MessageFilter::decode(&mut messages[0]).unwrap();

    assert_eq!(
        (filter.subchannels, messages),
        (vec![5], vec![b"hi".to_vec()])
    );
    // What is too long is not sent.
    tester.logs.clear();
    tester.send_data("dpdirect", send_message(&[1; 1001]));
    assert!(
        tester.has_logged("message exceeds maxMessageSize value [maxMessageSize:1000, len:1001]")
    );
}

#[test]
fn buffered_amount() {
    let mut options = sctp_options();

    options.sctp_send_buffer_size = 10_000;

    let mut tester = Tester::new();
    let mut peer = tester.connect_plain_peer(options, /*is_pipe*/ false);
    let get = |tester: &mut Tester, id| match tester.ok(id, Request::DataConsumerGetBufferedAmount)
    {
        ResponseData::DataConsumerBufferedAmount(amount) => amount,
        other => panic!("wrong response: {other:?}"),
    };
    let low = |buffered_amount| Notification::DataConsumerBufferedAmountLow { buffered_amount };

    tester.create_data_entities();
    tester.consume_data("t", consume_data("dcother", "dpdirect", Some(2)));
    tester.set_threshold("dct", 3000).unwrap();
    assert_eq!(get(&mut tester, "dct"), 0);

    // The buffer is filled by one of them, so the other one cannot send either.
    while tester.consumer_send("dct", 1000).is_ok() {}

    let filled = get(&mut tester, "dct");

    assert!(filled >= 10_000);
    assert_eq!(
        tester.consumer_send("dcother", 1000),
        Err((ErrorKind::Generic, "sctpsendbufferfull".to_owned()))
    );
    tester.take_sent();

    let mut notifications = Vec::new();

    tester.run_with_peer(&mut peer, |tester, _| {
        for sent in tester.take_sent() {
            if let Sent::Notification(id, body) = sent {
                if id.starts_with("dc") {
                    notifications.push((id, body));
                }
            }
        }

        (notifications.len() == 2).then_some(())
    });

    // The one that has nothing buffered is told that it can send again.
    assert_eq!(notifications[0], ("dcother".to_owned(), low(0)));

    let (id, body) = &notifications[1];

    assert_eq!(id, "dct");
    assert!(
        matches!(body, Notification::DataConsumerBufferedAmountLow { buffered_amount }
            if *buffered_amount <= 3000),
        "{body:?}"
    );
    assert!(tester.consumer_send("dcother", 1000).is_ok());
}

#[test]
fn messages_expire() {
    let mut tester = Tester::new();
    let mut peer = tester.connect_plain_peer(sctp_options(), /*is_pipe*/ false);
    let with_life_time = |id: &str, stream_id, life_time_ms| {
        let mut request = consume_data(id, "dpdirect", Some(stream_id));

        request.sctp_stream_parameters = Some(SctpStreamParameters {
            stream_id,
            ordered: Some(false),
            max_packet_life_time: Some(life_time_ms),
            ..Default::default()
        });
        request
    };

    tester.create_data_entities();
    tester.consume_data("t", with_life_time("dcshort", 2, 20));
    tester.consume_data("t", with_life_time("dclong", 3, 20_000));
    // The remote side does not answer yet.
    tester.consumer_send("dcshort", 10).unwrap();
    tester.consumer_send("dclong", 20).unwrap();
    tester.consumer_send("dct", 30).unwrap();

    let start = Instant::now();

    tester.run_until(|_| (start.elapsed() > Duration::from_millis(100)).then_some(()));

    let mut messages = Vec::new();

    tester.run_with_peer(&mut peer, |_, peer| {
        messages.extend(peer.take_messages());
        (messages.len() == 2).then_some(())
    });
    tester.consumer_send("dcshort", 40).unwrap();
    tester.run_with_peer(&mut peer, |_, peer| {
        messages.extend(peer.take_messages());
        (messages.len() == 3).then_some(())
    });

    let mut lens: Vec<_> = messages.iter().map(Vec::len).collect();

    lens.sort_unstable();
    assert_eq!(lens, [20, 30, 40]);
}
