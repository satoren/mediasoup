//! Workers with several threads. Any other test can also be run with them, see the README.
//!
//! Here each Transport is handled by the thread that follows the one of the previous Transport, being
//! the first one the main thread.

use super::data::{consume_data, produce_data, send_message};
use super::media::{
    consume_request, key_frame, produce_request, CONSUMER_SSRC, MAPPED_SSRC, PAYLOAD_TYPE,
    PRODUCER_SSRC,
};
use super::requests::create_plain;
use super::web_rtc::{options, server, Client};
use super::*;
use crate::rtc::router::Router;
use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, Ordering::Relaxed};

impl Tester {
    fn connect_to_server(&mut self, id: &str) -> Client {
        let dump = self.create_web_rtc(id, server("server"));
        let mut client = Client::new(&dump, TransportProtocol::Udp);

        self.connect_client(id, &mut client);
        client
    }

    /// SSRCs of the key frames requested to the Producer of the DirectTransport.
    fn take_requested_ssrcs(&mut self) -> Vec<u32> {
        self.take_direct_rtcp()
            .iter()
            .filter_map(|packet| match packet {
                rtcp::Packet::Pli(pli) => Some(pli.media_ssrc),
                _ => None,
            })
            .collect()
    }

    fn run_for(&mut self, duration: Duration) {
        let start = Instant::now();

        self.run_until(|_| (start.elapsed() >= duration).then_some(()));
    }

    /// Transports of the first Router in each thread, including the ones of the links.
    pub(super) fn transports_by_thread(&self) -> Vec<usize> {
        iter::once(&self.worker)
            .chain(self.others.iter().map(|(worker, _)| worker))
            .map(|worker| {
                let router = worker.routers.values().find(|it| it.id() == "router");

                router.map_or(0, Router::num_transports)
            })
            .collect()
    }

    fn try_consume(&mut self, transport: &str, consumer: &str, producer: &str) -> Reply<()> {
        self.request(
            transport,
            Request::TransportConsume(Box::new(consume_request(consumer, producer, "goog-remb"))),
        )
        .map(drop)
    }

    fn close_producer(&mut self, transport: &str, producer: &str) {
        self.ok(
            transport,
            Request::TransportCloseProducer(ProducerIdRequest {
                producer_id: producer.to_owned(),
            }),
        );
    }

    fn close_consumer(&mut self, transport: &str, consumer: &str) {
        self.ok(
            transport,
            Request::TransportCloseConsumer(ConsumerIdRequest {
                consumer_id: consumer.to_owned(),
            }),
        );
    }
}

/// The first one of several in a row that nobody uses.
fn free_ports(len: u16) -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);

    // So that neither other tests nor other processes running them choose the same ones meanwhile.
    let offset = (std::process::id() % 600) as u16 * 60 + NEXT.fetch_add(10, Relaxed);

    (20_000 + offset..60_000)
        .step_by(10)
        .find(|port| {
            (*port..port + len).all(|port| {
                // NOTE: They may be used just by one of the protocols.
                UdpSocket::bind(("127.0.0.1", port)).is_ok()
                    && TcpListener::bind(("127.0.0.1", port)).is_ok()
            })
        })
        .unwrap()
}

/// Those of the Consumer, since there are also the ones that probe the bandwidth.
fn received_media(client: &Client) -> Vec<&Packet> {
    let packets = &client.srtp.as_ref().unwrap().rtp;

    packets
        .iter()
        .filter(|packet| packet.ssrc() == CONSUMER_SSRC)
        .collect()
}

/// Runs a Worker by itself. `index` is the one of its first thread.
pub(super) fn start_worker(
    index: usize,
    num_threads: usize,
    limits: Option<Limits>,
) -> (Tester, thread::JoinHandle<()>) {
    let mut tester = Tester::with_threads(1);
    let input = RemoteInput::default();
    let (sender, received) = mpsc::channel();

    tester.remote = Some(input.clone());
    tester.received = received;

    let worker = thread::Builder::new()
        .name(format!("mediasoup-{index}"))
        .spawn(move || {
            let channel = Rc::new(ChannelSocket::new(move |message| {
                // NOTE: The Tester may be gone when the Worker terminates.
                let _ = sender.send(message);
            }));
            let placement = limits.map_or_else(
                || Placement::RoundRobin(AtomicUsize::new(0)),
                Placement::Load,
            );

            logger::set_channel(Some(Rc::clone(&channel)));
            settings::apply(Settings::default()).unwrap();
            run_threads(&channel, input, num_threads, placement).unwrap();
        })
        .unwrap();

    (tester, worker)
}

#[test]
fn media_and_key_frame_requests() {
    let mut tester = Tester::with_threads(3);

    tester.create_server(vec![listen_info(TransportProtocol::Udp)]);

    let mut sender = tester.connect_to_server("s");
    let mut receivers = ["r1", "r2", "r3"].map(|id| tester.connect_to_server(id));

    tester.produce("s", "goog-remb");

    for id in ["r1", "r2", "r3"] {
        tester.consume(id, "ps", ConsumerType::Simple, "goog-remb");
    }

    // There is a link with each of the other threads.
    assert_eq!(tester.transports_by_thread(), [4, 2, 2]);

    let sent: Vec<_> = (1..=3).map(|seq| key_frame(seq, 500)).collect();

    for packet in &sent {
        let data = sender.srtp.as_mut().unwrap().protect_rtp(packet.data());

        sender.send(&data);
    }

    tester.run_until(|_| {
        sender.process();
        receivers.iter_mut().for_each(Client::process);
        receivers
            .iter()
            .all(|receiver| received_media(receiver).len() == sent.len())
            .then_some(())
    });

    for receiver in &receivers {
        for (received, sent) in received_media(receiver).iter().zip(&sent) {
            assert_eq!(received.payload(), sent.payload());
        }
    }

    // It goes through both threads. Those sent because of the new streams do not count.
    sender.srtp.as_mut().unwrap().rtcp.clear();

    let mut pli = rtcp::CompoundPacket::default();

    pli.push(rtcp::Packet::Pli(rtcp::Pli {
        sender_ssrc: 1,
        media_ssrc: CONSUMER_SSRC,
    }));

    let data = receivers[0]
        .srtp
        .as_mut()
        .unwrap()
        .protect_rtcp(&pli.to_vec());

    receivers[0].send(&data);
    tester.run_until(|_| {
        sender.process();
        sender
            .srtp
            .as_ref()
            .unwrap()
            .rtcp
            .iter()
            .any(|packet| {
                matches!(packet, rtcp::Packet::Pli(pli) if pli.media_ssrc == PRODUCER_SSRC)
            })
            .then_some(())
    });
}

/// Links are created when needed and closed when they are not.
#[test]
fn links_are_closed() {
    let mut tester = Tester::with_threads(2);

    // In the first thread, in the second one, and so on.
    for id in ["a", "b", "c", "d"] {
        tester.create_direct(id);
    }

    assert_eq!(tester.transports_by_thread(), [2, 2]);
    tester.produce("a", "goog-remb");
    assert_eq!(tester.transports_by_thread(), [2, 2]);

    // Consumers of the same thread share it, and the ones in the thread of the Producer do not need it.
    tester.try_consume("b", "cb", "pa").unwrap();
    assert_eq!(tester.transports_by_thread(), [3, 3]);
    tester.try_consume("d", "cd", "pa").unwrap();
    tester.try_consume("c", "cc", "pa").unwrap();
    assert_eq!(tester.transports_by_thread(), [3, 3]);

    // Nothing of them is visible.
    let dump = tester.router_dump();

    assert_eq!(dump.transport_ids, ["a", "c", "b", "d"]);
    assert_eq!(dump.map_producer_id_consumer_ids.len(), 1);
    assert_eq!(
        dump.map_producer_id_consumer_ids[0].values,
        ["cc", "cb", "cd"]
    );

    // Until its last Consumer is closed.
    tester.close_consumer("b", "cb");
    assert_eq!(tester.transports_by_thread(), [3, 3]);
    tester.close_transport("d");
    assert_eq!(tester.transports_by_thread(), [2, 1]);

    // If the request fails it is not left behind.
    tester.try_consume("c", "cc", "pa").unwrap_err();
    tester.try_consume("b", "cc", "pa").unwrap_err();
    assert_eq!(tester.transports_by_thread(), [2, 1]);

    // It is closed along with the Producer, whose id can be used again in any thread.
    tester.try_consume("b", "cb", "pa").unwrap();
    assert_eq!(tester.transports_by_thread(), [3, 2]);
    tester.take_sent();
    tester.close_producer("a", "pa");
    assert_eq!(
        tester.take_notifications("cb"),
        [Notification::ConsumerProducerClose]
    );
    assert_eq!(tester.transports_by_thread(), [2, 1]);

    // RtpObservers need it too. They are in the main thread.
    let speaker = || ProducerIdRequest {
        producer_id: "pb".to_owned(),
    };

    tester.produce("b", "goog-remb");
    tester.ok(
        "router",
        Request::RouterCreateActiveSpeakerObserver(RouterCreateActiveSpeakerObserverRequest {
            rtp_observer_id: "o".to_owned(),
            interval: 300,
        }),
    );
    // It is a video.
    tester
        .request("o", Request::RtpObserverAddProducer(speaker()))
        .unwrap_err();
    assert_eq!(tester.transports_by_thread(), [2, 1]);
}

#[test]
fn data_goes_through_links() {
    let mut tester = Tester::with_threads(2);

    for id in ["a", "b", "c", "d"] {
        tester.create_direct(id);
    }

    tester.produce_data("a", produce_data("dp", None));

    for id in ["b", "c", "d"] {
        tester.consume_data(id, consume_data(&format!("dc{id}"), "dp", None));
    }

    assert_eq!(tester.transports_by_thread(), [3, 3]);
    tester.take_sent();

    let received = |tester: &mut Tester, data: &[u8]| {
        tester.send_data("dp", send_message(data));
        tester
            .take_sent()
            .iter()
            .filter(|sent| {
                matches!(sent, Sent::Notification(_, Notification::DataConsumerMessage { data: received, .. })
                    if received == data)
            })
            .count()
    };

    let notified = |tester: &mut Tester| -> Vec<_> {
        tester
            .take_sent()
            .into_iter()
            .filter_map(|sent| match sent {
                Sent::Notification(_, body) => Some(body),
                Sent::Reply(_) => None,
            })
            .collect()
    };

    assert_eq!(received(&mut tester, b"hi"), 3);
    tester.ok("dp", Request::DataProducerPause);

    assert_eq!(
        notified(&mut tester),
        vec![Notification::DataConsumerDataProducerPause; 3]
    );
    assert_eq!(received(&mut tester, b"lost"), 0);
    tester.ok("dp", Request::DataProducerResume);
    assert_eq!(received(&mut tester, b"bye"), 3);

    tester.close_transport("a");

    assert_eq!(
        notified(&mut tester),
        vec![Notification::DataConsumerDataProducerClose; 3]
    );
    assert_eq!(tester.transports_by_thread(), [1, 2]);
}

/// As when the SCTP buffer is full, but it is the queue of a thread what is.
#[test]
fn lost_data_is_notified() {
    let mut tester = Tester::with_threads(2);

    for id in ["a", "b"] {
        tester.create_direct(id);
    }

    tester.produce_data("a", produce_data("dp", None));
    tester.consume_data("b", consume_data("dc", "dp", None));
    tester.take_sent();

    let data = vec![0; 200_000];
    let num_sent = 90;

    // The other thread does not handle anything meanwhile.
    for _ in 0..num_sent {
        tester.send(
            "dp",
            OwnerMessageBody::Notification(OwnerNotification::DataProducerSend(send_message(
                &data,
            ))),
        );
    }

    tester.settle_threads();

    let notifications = tester.take_notifications("dc");
    let count = |is: fn(&Notification) -> bool| notifications.iter().filter(|it| is(it)).count();
    let num_received = count(|it| matches!(it, Notification::DataConsumerMessage { .. }));
    let num_full = count(|it| matches!(it, Notification::DataConsumerSctpSendBufferFull));
    let num_low = count(|it| matches!(it, Notification::DataConsumerBufferedAmountLow { .. }));

    assert!(num_received < num_sent);
    // It can send again.
    assert_eq!((num_full, num_low), (1, 1));
}

/// The Producer is in other thread than the RtpObserver.
#[test]
fn producers_are_removed_from_observers() {
    for num_threads in [1, 2] {
        let mut tester = Tester::with_threads(num_threads);

        for id in ["a", "b"] {
            tester.create_direct(id);
        }

        tester.produce_audio("b");
        tester.ok(
            "router",
            Request::RouterCreateActiveSpeakerObserver(RouterCreateActiveSpeakerObserverRequest {
                rtp_observer_id: "o".to_owned(),
                interval: 300,
            }),
        );

        let add = || {
            Request::RtpObserverAddProducer(ProducerIdRequest {
                producer_id: "p".to_owned(),
            })
        };
        let remove = |id: &str| {
            Request::RtpObserverRemoveProducer(ProducerIdRequest {
                producer_id: id.to_owned(),
            })
        };
        let transports = tester.transports_by_thread();

        // It does not matter whether it was added.
        tester.ok("o", remove("p"));
        tester.ok("o", add());
        tester.ok("o", remove("p"));
        tester.ok("o", remove("p"));
        tester.request("o", remove("other")).unwrap_err();
        assert_eq!(tester.transports_by_thread(), transports);

        // Without waiting for the replies. The last one wins.
        for bodies in [
            vec![add(), remove("p")],
            vec![add(), remove("p"), add()],
            vec![remove("p")],
        ] {
            let is_added = bodies.len() == 3;
            let num_requests = bodies.len();

            tester.take_sent();

            for body in bodies {
                tester.send_request("o", body);
            }

            tester.settle_threads();

            let replies: Vec<_> = tester
                .take_sent()
                .into_iter()
                .filter_map(|sent| match sent {
                    Sent::Reply(error) => Some(error),
                    Sent::Notification(..) => None,
                })
                .collect();

            assert_eq!(replies.len(), num_requests);
            assert!(replies.iter().all(Option::is_none));

            // There is just a link if the RtpObserver uses the Producer.
            let num_links = usize::from(is_added && num_threads > 1);
            let expected: Vec<_> = transports.iter().map(|count| count + num_links).collect();

            assert_eq!(tester.transports_by_thread(), expected);
        }
    }
}

/// Although nothing has gone through the link yet.
#[test]
fn scores_of_an_idle_producer() {
    for num_threads in [1, 2] {
        let mut tester = Tester::with_threads(num_threads);

        for id in ["direct", "r"] {
            tester.create_direct(id);
        }

        let scores = |tester: &mut Tester, consumer: &str| -> Vec<_> {
            tester
                .take_notifications(consumer)
                .into_iter()
                .filter_map(|notification| match notification {
                    Notification::ConsumerScore(score) => {
                        Some((score.producer_score, score.producer_scores))
                    }
                    _ => None,
                })
                .collect()
        };

        tester.produce("direct", "goog-remb");
        tester.consume("r", "pdirect", ConsumerType::Simple, "goog-remb");
        tester.send_through_direct(&key_frame(1, 500));
        // Just once, although the copy of the stream is created later.
        assert_eq!(
            scores(&mut tester, "cr"),
            [(10, vec![10])],
            "{num_threads} threads"
        );

        // Now the copy of the Producer is new, and there are no more packets.
        tester.close_consumer("r", "cr");
        tester.consume("r", "pdirect", ConsumerType::Simple, "goog-remb");
        tester.take_sent();

        let mut bye = rtcp::CompoundPacket::default();

        bye.push(rtcp::Packet::Bye(rtcp::Bye {
            ssrcs: vec![PRODUCER_SSRC],
            reason: None,
        }));
        tester.notify(
            "direct",
            OwnerNotification::TransportSendRtcp { data: bye.to_vec() },
        );

        assert_eq!(
            scores(&mut tester, "cr"),
            [(0, vec![0])],
            "{num_threads} threads"
        );
    }
}

/// Knowing the id of a Producer is not enough to consume it from other Router, wherever it is.
#[test]
fn routers_are_isolated() {
    let mut tester = Tester::with_threads(2);

    tester.create_direct("s");
    tester.create_direct("allowed");
    tester.produce("s", "goog-remb");
    // Now there is a copy of it in the other thread.
    tester.try_consume("allowed", "c", "ps").unwrap();
    tester.create_router("router2");

    for id in ["stranger1", "stranger2"] {
        tester.ok("router2", direct_request(id, TransportOptions::default()));
        assert_error(
            tester.try_consume(id, "stolen", "ps"),
            ErrorKind::NotFound,
            "Producer not found [producerId:ps]",
        );
    }
}

#[test]
fn server_ports() {
    let mut tester = Tester::with_threads(3);
    let port = free_ports(3);
    let info = |port| ListenInfo {
        port,
        ..listen_info(TransportProtocol::Udp)
    };

    tester.create_server(vec![info(port)]);

    let ports: Vec<_> = tester
        .server_dump()
        .udp_sockets
        .iter()
        .map(|socket| socket.port)
        .collect();

    assert_eq!(ports, [port, port + 1, port + 2]);

    // Each Transport tells the one of its thread.
    for thread in 0..3 {
        let dump = tester.create_web_rtc(&format!("t{thread}"), server("server"));

        assert_eq!(dump.ice_candidates[0].port, port + thread);
    }

    // If a thread cannot listen, nothing is left in the others.
    let mut create = |id: &str, port| {
        tester.request(
            "",
            Request::WorkerCreateWebRtcServer(WorkerCreateWebRtcServerRequest {
                web_rtc_server_id: id.to_owned(),
                listen_infos: vec![info(port)],
            }),
        )
    };

    assert_error(
        create("late", 65_534),
        ErrorKind::Type,
        "no port for all threads [port:65534, thread:2]",
    );
    create("late", 0).unwrap();
}

/// Once rejected, the owner of the Worker may try again with any of the ports.
#[test]
fn ports_are_released_before_rejecting() {
    let first_port = free_ports(3);
    let _other = UdpSocket::bind(("127.0.0.1", first_port + 2)).unwrap();
    let mut tester = Tester::with_threads(3);

    tester.send(
        "",
        OwnerMessageBody::Request {
            id: 1,
            body: Request::WorkerCreateWebRtcServer(WorkerCreateWebRtcServerRequest {
                web_rtc_server_id: "server".to_owned(),
                listen_infos: vec![ListenInfo {
                    port: first_port,
                    ..listen_info(TransportProtocol::Udp)
                }],
            }),
        },
    );

    // The last one fails.
    for (worker, _) in &mut tester.others {
        while worker.handle_thread_messages() {}
    }

    // Thread 1 is busy, so it still has the port.
    while tester.worker.handle_thread_messages() {}
    tester.read_channel();
    assert!(tester.last_reply.is_none());
    UdpSocket::bind(("127.0.0.1", first_port + 1)).unwrap_err();

    tester.settle_threads();
    tester.last_reply.take().unwrap().unwrap_err();

    for port in [first_port, first_port + 1] {
        UdpSocket::bind(("127.0.0.1", port)).unwrap();
    }
}

/// The owner of the Worker does not wait for the reply when it closes something, but its ports can be
/// used at once.
#[test]
fn ports_can_be_used_once_closed() {
    for num_threads in [1, 2, 3] {
        let mut tester = Tester::with_threads(num_threads);
        let port = free_ports(1);
        let create = |tester: &mut Tester, id: &str| {
            let mut request = create_plain(ListenInfo {
                port,
                ..listen_info(TransportProtocol::Udp)
            });

            if let Request::RouterCreatePlainTransport(request) = &mut request {
                request.transport_id = id.to_owned();
            }

            tester.request("router", request).map(drop)
        };

        create(&mut tester, "0").unwrap();

        // Each one is in the next thread.
        for index in 1..6 {
            create(&mut tester, "other").unwrap_err();
            tester.send_request(
                "router",
                Request::RouterCloseTransport(TransportIdRequest {
                    transport_id: (index - 1).to_string(),
                }),
            );
            create(&mut tester, &index.to_string()).unwrap();
        }

        tester.send_request(
            "",
            Request::WorkerCloseRouter(RouterIdRequest {
                router_id: "router".to_owned(),
            }),
        );
        tester.send_request(
            "",
            Request::WorkerCreateRouter(RouterIdRequest {
                router_id: "router".to_owned(),
            }),
        );
        create(&mut tester, "last").unwrap();
    }
}

/// Nothing can be created in what is being closed in all threads, one after another.
#[test]
fn nothing_overtakes_what_is_closed() {
    for num_threads in [1, 2, 3, 4] {
        // So that it is in each one of the threads.
        for num_transports in 0..num_threads {
            let mut tester = Tester::with_threads(num_threads);

            tester.create_server(vec![listen_info(TransportProtocol::Udp)]);

            for index in 0..num_transports {
                tester.create_direct(&index.to_string());
            }

            tester.send_request(
                "",
                Request::WorkerCloseWebRtcServer(WebRtcServerIdRequest {
                    web_rtc_server_id: "server".to_owned(),
                }),
            );
            tester
                .try_web_rtc(options("t", server("server")))
                .unwrap_err();

            // Also with something that existed.
            tester.create_direct("last");
            tester.send_request(
                "",
                Request::WorkerCloseRouter(RouterIdRequest {
                    router_id: "router".to_owned(),
                }),
            );
            tester
                .request(
                    "last",
                    Request::TransportProduceData(Box::new(produce_data("dp", None))),
                )
                .unwrap_err();
        }
    }
}

/// Closing a Router must not delay the others, since any thread may be busy.
#[test]
fn unrelated_messages_do_not_wait() {
    let mut tester = Tester::with_threads(3);

    tester.create_router("other");

    // In all threads.
    for id in ["a", "b", "c"] {
        tester.create_direct_in("other", id);
    }

    tester.create_server(vec![listen_info(TransportProtocol::Udp)]);

    tester.create_direct("closed");
    // It waits for the previous one, as the following ones do.
    tester.send_request("", close_router("router"));
    tester.send_request("router", Request::RouterDump);
    tester.send_request("", create_router("router"));
    tester.take_sent();

    let is_handled = |tester: &mut Tester, thread: usize, id: &str| {
        tester.send_request(
            id,
            Request::TransportSetMaxIncomingBitrate(Default::default()),
        );

        // The last thread is busy, so it does not handle anything.
        if thread == 1 {
            while tester.others[0].0.handle_thread_messages() {}
        }

        while tester.worker.handle_thread_messages() {}

        tester
            .take_sent()
            .iter()
            .any(|sent| matches!(sent, Sent::Reply(_)))
    };

    for (thread, id) in ["a", "b"].into_iter().enumerate() {
        assert!(is_handled(&mut tester, thread, id));
    }

    // Everything is requested in order.
    tester.settle_threads();
    assert!(matches!(
        tester.take_sent().as_slice(),
        [Sent::Reply(None), Sent::Reply(Some(_)), Sent::Reply(None)]
    ));
    assert!(tester.worker.waiting.is_none() && tester.worker.closing.is_empty());

    // Nothing else matters if the Worker is closed.
    tester.send_request(
        "",
        Request::WorkerCloseWebRtcServer(WebRtcServerIdRequest {
            web_rtc_server_id: "server".to_owned(),
        }),
    );
    tester.send_request("other", Request::RouterDump);
    tester.send_request(
        "",
        Request::WorkerCreateWebRtcServer(WorkerCreateWebRtcServerRequest {
            web_rtc_server_id: "server".to_owned(),
            listen_infos: Vec::new(),
        }),
    );
    assert_eq!(tester.worker.waiting.as_ref().unwrap().len(), 2);
    tester.send(
        "",
        OwnerMessageBody::Notification(OwnerNotification::WorkerClose),
    );
    assert!(tester.worker.closed);
}

/// A message may wait for something that was closed once others were already waiting.
#[test]
fn several_waits() {
    let mut tester = Tester::with_threads(2);

    tester.create_router("other");

    for id in ["a", "b"] {
        tester.create_direct_in("other", id);
    }

    tester.produce_data("b", produce_data("dp", None));
    tester.take_sent();
    tester.send_request("", close_router("router"));

    // So it does not tell anything about what is closed later.
    while tester.others[0].0.handle_thread_messages() {}

    // It does not wait, but the following one waits for it.
    tester.send_request(
        "b",
        Request::TransportCloseDataProducer(DataProducerIdRequest {
            data_producer_id: "dp".to_owned(),
        }),
    );
    tester.send_request(
        "a",
        Request::TransportProduceData(Box::new(produce_data("dp", None))),
    );

    // The other thread has yet to close it.
    while tester.worker.handle_thread_messages() {}

    // Same but it must wait for the last one.
    tester.send_request("", create_router("router"));
    tester.send_request("", close_router("router"));
    tester.send_request("", create_router("router"));
    tester.settle_threads();
    tester.settle_threads();

    let replies: Vec<_> = tester
        .take_sent()
        .into_iter()
        .filter(|sent| matches!(sent, Sent::Reply(_)))
        .collect();

    assert_eq!(replies.len(), 6);
    assert!(replies.iter().all(|it| matches!(it, Sent::Reply(None))));
    assert!(tester.worker.waiting.is_none());
}

fn close_router(id: &str) -> Request {
    Request::WorkerCloseRouter(RouterIdRequest {
        router_id: id.to_owned(),
    })
}

fn create_router(id: &str) -> Request {
    Request::WorkerCreateRouter(RouterIdRequest {
        router_id: id.to_owned(),
    })
}

/// The Consumers of what was closed are in other thread.
#[test]
fn closed_entities_are_not_dumped() {
    for num_threads in [1, 2, 3] {
        // So that the Producer is in each one of the threads.
        for num_transports in 0..num_threads {
            let mut tester = Tester::with_threads(num_threads);

            for index in 0..num_transports {
                tester.create_direct(&index.to_string());
            }

            for id in ["direct", "a", "b", "c"] {
                tester.create_direct(id);
            }

            let dump = |tester: &mut Tester| {
                let ResponseData::RouterDump(router) = tester.ok("router", Request::RouterDump)
                else {
                    panic!("not a dump");
                };
                let ResponseData::WorkerDump(worker) = tester.ok("", Request::WorkerDump) else {
                    panic!("not a dump");
                };

                (
                    router.map_consumer_id_producer_id.len(),
                    worker
                        .channel_message_handlers
                        .channel_request_handlers
                        .len(),
                    tester.transport_base_dump("b").consumer_ids.len(),
                )
            };
            let (_, num_handlers, _) = dump(&mut tester);

            for request in [
                Request::RouterDump,
                Request::WorkerDump,
                Request::TransportDump,
            ] {
                tester.produce("direct", "goog-remb");

                for id in ["a", "b", "c"] {
                    tester.consume(id, "pdirect", ConsumerType::Simple, "goog-remb");
                }

                assert_eq!(dump(&mut tester), (3, num_handlers + 4, 1));
                tester.send_request(
                    "direct",
                    Request::TransportCloseProducer(ProducerIdRequest {
                        producer_id: "pdirect".to_owned(),
                    }),
                );

                // The first request after closing it.
                match request {
                    Request::TransportDump => {
                        assert!(tester.transport_base_dump("b").consumer_ids.is_empty());
                    }
                    Request::WorkerDump => {
                        let ResponseData::WorkerDump(worker) = tester.ok("", request) else {
                            panic!("not a dump");
                        };

                        assert_eq!(
                            worker
                                .channel_message_handlers
                                .channel_request_handlers
                                .len(),
                            num_handlers
                        );
                    }
                    _ => {}
                }

                assert_eq!(dump(&mut tester), (0, num_handlers, 0));
            }
        }
    }
}

/// The thread of the Producer has closed it, but the main one does not know it yet.
#[test]
fn copies_of_closed_producers_are_not_used() {
    let mut tester = Tester::with_threads(2);

    // The second one is in the other thread.
    for id in ["a", "b", "c"] {
        tester.create_direct(id);
    }

    tester.produce_data("b", produce_data("dp", None));
    tester.consume_data("a", consume_data("dc", "dp", None));
    tester.send_request(
        "b",
        Request::TransportCloseDataProducer(DataProducerIdRequest {
            data_producer_id: "dp".to_owned(),
        }),
    );

    while tester.others[0].0.handle_thread_messages() {}

    tester.send_request(
        "c",
        Request::TransportProduceData(Box::new(produce_data("dp", None))),
    );
    tester.send_request(
        "c",
        Request::TransportConsumeData(Box::new(consume_data("dc2", "dp", None))),
    );
    tester.settle_threads();
    tester.take_sent();
    tester.send_data("dp", send_message(&[1]));
    tester.settle_threads();
    assert!(matches!(
        tester.take_notifications("dc2").as_slice(),
        [Notification::DataConsumerMessage { .. }]
    ));
}

/// Otherwise its sockets and timers would have to wait for all of them.
#[test]
fn messages_of_other_threads_are_handled_little_by_little() {
    let mut tester = Tester::with_threads(2);
    let num_messages = MAX_MESSAGES_AT_ONCE * 2 + 1;

    for id in ["a", "b"] {
        tester.create_direct(id);
    }

    tester.produce_data("a", produce_data("dp", None));
    tester.consume_data("b", consume_data("dc", "dp", None));
    tester.take_sent();

    for _ in 0..num_messages {
        tester.send(
            "dp",
            OwnerMessageBody::Notification(OwnerNotification::DataProducerSend(send_message(&[1]))),
        );
    }

    let mut received = Vec::new();

    for has_more in [true, true, false] {
        assert_eq!(tester.others[0].0.handle_thread_messages(), has_more);

        while tester.worker.handle_thread_messages() {}

        tester.read_channel();
        received.push(tester.take_notifications("dc").len());
    }

    assert_eq!(received, [MAX_MESSAGES_AT_ONCE, MAX_MESSAGES_AT_ONCE, 1]);
}

/// Same with the ids, which the application can choose.
#[test]
fn ids_can_be_used_once_closed() {
    for num_threads in [1, 2, 3] {
        let mut tester = Tester::with_threads(num_threads);

        for id in ["a", "b", "c"] {
            tester.create_direct(id);
        }

        let produce = |tester: &mut Tester, transport: &str| {
            tester.produce_audio(transport);
            tester.produce_data(transport, produce_data("dp", None));
        };

        produce(&mut tester, "b");

        // To other thread, and to the main one.
        for [from, to] in [["b", "c"], ["c", "a"], ["a", "b"]] {
            // It is still used.
            tester
                .request(
                    to,
                    Request::TransportProduceData(Box::new(produce_data("dp", None))),
                )
                .unwrap_err();

            tester.send_request(
                from,
                Request::TransportCloseProducer(ProducerIdRequest {
                    producer_id: "p".to_owned(),
                }),
            );
            tester.send_request(
                from,
                Request::TransportCloseDataProducer(DataProducerIdRequest {
                    data_producer_id: "dp".to_owned(),
                }),
            );
            produce(&mut tester, to);
        }

        // Also if they are closed along with their Transport.
        tester.send_request(
            "router",
            Request::RouterCloseTransport(TransportIdRequest {
                transport_id: "b".to_owned(),
            }),
        );
        produce(&mut tester, "a");
    }
}

/// Otherwise there would be two copies of the new one.
#[test]
fn late_request_of_a_closed_producer() {
    use crate::threads::Message;

    let mut tester = Tester::with_threads(2);

    for id in ["a", "b"] {
        tester.create_direct(id);
    }

    tester.produce_data("a", produce_data("dp", None));
    tester.send_request(
        "b",
        Request::TransportConsumeData(Box::new(consume_data("old", "dp", None))),
    );
    while tester.others[0].0.handle_thread_messages() {}

    // The main thread has not handled it yet.
    let mut messages = tester.worker.shared.threads.take();

    assert!(matches!(messages.as_slice(), [Message::OpenLink { .. }]));
    tester.ok(
        "a",
        Request::TransportCloseDataProducer(DataProducerIdRequest {
            data_producer_id: "dp".to_owned(),
        }),
    );
    tester.produce_data("a", produce_data("dp", None));
    tester.consume_data("b", consume_data("new", "dp", None));

    let threads = Arc::clone(tester.worker.shared.threads.threads().unwrap());

    threads.send_now(MAIN_THREAD, messages.drain(..));
    tester.settle_threads();
    // The one of each thread and the ends of a single link.
    assert_eq!(tester.transports_by_thread(), [2, 2]);
}

/// Otherwise the audio and the video of a sender could have different ones.
#[test]
fn capture_time_source_of_copies() {
    use crate::rtc::remote_capture_time_estimator::CaptureTimeSource::{
        AbsCaptureTime, SenderReport,
    };

    let mut tester = Tester::with_threads(2);

    for id in ["direct", "r"] {
        tester.create_direct(id);
    }

    let mut request = produce_request("pdirect", "goog-remb");

    request
        .rtp_parameters
        .header_extensions
        .push(RtpHeaderExtensionParameters {
            uri: RtpHeaderExtensionUri::AbsCaptureTime,
            id: 13,
            encrypt: None,
            parameters: Default::default(),
        });
    tester.ok("direct", Request::TransportProduce(Box::new(request)));
    tester.consume("r", "pdirect", ConsumerType::Simple, "goog-remb");

    let sources = [&tester.worker, &tester.others[0].0].map(|worker| {
        worker
            .routers
            .values()
            .next()
            .unwrap()
            .capture_time_sources()
    });

    assert_eq!(
        sources,
        [vec![Some(AbsCaptureTime)], vec![Some(SenderReport)]]
    );
}

/// The answer about a closed Producer comes once there is other one with the same id.
#[test]
fn late_answer_about_a_closed_producer() {
    use crate::threads::Message;

    let mut tester = Tester::with_threads(3);

    for id in ["a", "b", "c"] {
        tester.create_direct(id);
    }

    tester.produce_data("c", produce_data("dp", None));
    tester.send_request(
        "b",
        Request::TransportConsumeData(Box::new(consume_data("old", "dp", None))),
    );
    while tester.others[0].0.handle_thread_messages() {}

    // Thread 2 has not answered yet.
    let mut messages = tester.others[1].0.shared.threads.take();
    let Some(Message::OpenLink { producer, .. }) = messages.pop() else {
        panic!("link not requested");
    };

    assert!(messages.is_empty());
    tester.ok(
        "c",
        Request::TransportCloseDataProducer(DataProducerIdRequest {
            data_producer_id: "dp".to_owned(),
        }),
    );
    tester.produce_data("a", produce_data("dp", None));
    tester.take_sent();

    tester.send_request(
        "b",
        Request::TransportConsumeData(Box::new(consume_data("new", "dp", None))),
    );
    while tester.others[0].0.handle_thread_messages() {}

    let threads = Arc::clone(tester.worker.shared.threads.threads().unwrap());

    threads.send_now(
        1,
        iter::once(Message::LinkOpened {
            thread: 2,
            producer,
            link: None,
        }),
    );
    tester.settle_threads();

    let errors: Vec<_> = tester
        .take_sent()
        .into_iter()
        .filter_map(|sent| match sent {
            Sent::Reply(error) => Some(error.is_some()),
            Sent::Notification(..) => None,
        })
        .collect();

    assert_eq!(errors, [true, false]);
    tester.ok("new", Request::DataConsumerDump);
}

/// Same with threads that run at the same time, so what each one knows may be old.
#[test]
fn ids_are_used_again_and_again() {
    const NUM_TRANSPORTS: usize = 6;

    let (mut tester, handle) = start_worker(0, 3, None);

    tester.create_server(vec![listen_info(TransportProtocol::Udp)]);
    let create_router = Request::WorkerCreateRouter(RouterIdRequest {
        router_id: "router".to_owned(),
    });
    let mut transports: Vec<_> = (0..NUM_TRANSPORTS).map(|i| format!("t{i}")).collect();

    tester.ok("", create_router);

    for id in &transports {
        tester.create_direct(id);
    }

    for round in 0..60 {
        let index = round % NUM_TRANSPORTS;
        let producer = transports[index].clone();

        tester.produce_data(&producer, produce_data("dp", None));

        let consumers: Vec<_> = (0..NUM_TRANSPORTS * 3)
            .filter(|i| i % NUM_TRANSPORTS != index)
            .map(|i| {
                let id = format!("dc{round}-{i}");

                tester.consume_data(
                    &transports[i % NUM_TRANSPORTS],
                    consume_data(&id, "dp", None),
                );
                id
            })
            .collect();

        // They do not use the previous one.
        assert!(!tester.take_sent().iter().any(|sent| matches!(
            sent,
            Sent::Notification(id, Notification::DataConsumerDataProducerClose)
                if consumers.contains(id)
        )));

        if round % 2 == 0 {
            tester.send_request(
                &producer,
                Request::TransportCloseDataProducer(DataProducerIdRequest {
                    data_producer_id: "dp".to_owned(),
                }),
            );
        } else {
            tester.send_request(
                "router",
                Request::RouterCloseTransport(TransportIdRequest {
                    transport_id: producer,
                }),
            );
            transports[index] = format!("t{index}-{round}");
            tester.create_direct(&transports[index].clone());
        }
    }

    tester.notify("", OwnerNotification::WorkerClose);
    handle.join().unwrap();
}

/// Streams of a Producer with two layers.
const LAYER_SSRCS: [u32; 2] = [PRODUCER_SSRC, PRODUCER_SSRC + 50];

fn interframe(seq: u16) -> Packet {
    let mut packet = key_frame(seq, 500);
    let mut payload = packet.payload().to_vec();

    payload[3] = 1;
    assert!(packet.set_payload(&payload));
    packet
}

/// The Consumer, which just uses the first layer, is in the other DirectTransport.
fn produce_and_consume_layers(tester: &mut Tester, r#type: ConsumerType) {
    produce_layers(tester, r#type);
    consume_layers(tester, r#type, false);
}

fn produce_layers(tester: &mut Tester, r#type: ConsumerType) {
    let ssrcs = if r#type == ConsumerType::Simulcast {
        &LAYER_SSRCS[..]
    } else {
        &LAYER_SSRCS[..1]
    };
    let mut request = produce_request("pdirect", "goog-remb");

    request.rtp_parameters.encodings = ssrcs
        .iter()
        .map(|ssrc| RtpEncodingParameters {
            ssrc: Some(*ssrc),
            ..Default::default()
        })
        .collect();
    request.rtp_mapping.encodings = (MAPPED_SSRC..)
        .zip(ssrcs)
        .map(|(mapped_ssrc, ssrc)| RtpCodecsEncodingsMappingEncoding {
            ssrc: Some(*ssrc),
            mapped_ssrc,
            ..Default::default()
        })
        .collect();
    tester.ok("direct", Request::TransportProduce(Box::new(request)));
}

fn consume_layers(tester: &mut Tester, r#type: ConsumerType, paused: bool) {
    let num_layers = if r#type == ConsumerType::Simulcast {
        LAYER_SSRCS.len()
    } else {
        1
    };
    let mut request = TransportConsumeRequest {
        r#type,
        paused,
        consumable_rtp_encodings: (MAPPED_SSRC..)
            .take(num_layers)
            .map(|ssrc| RtpEncodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            })
            .collect(),
        // It just uses the first layer.
        preferred_layers: Some(ConsumerLayers {
            spatial_layer: 0,
            temporal_layer: Some(0),
        }),
        ..consume_request("cr", "pdirect", "goog-remb")
    };

    if r#type == ConsumerType::Simulcast {
        request.rtp_parameters.encodings[0].scalability_mode = Some("L2T1".to_owned());
    }
    tester.ok("r", Request::TransportConsume(Box::new(request)));
}

/// The sender must know the layers that Consumers of other threads want, and just those.
#[test]
fn wanted_layers_of_other_threads() {
    for num_threads in [1, 2] {
        let mut tester = Tester::with_threads(num_threads);
        let wanted = |tester: &mut Tester| -> Vec<Option<u8>> {
            tester.settle_threads();
            tester
                .take_notifications("pdirect")
                .into_iter()
                .filter_map(|it| match it {
                    Notification::ProducerWantedLayersChange { layers } => {
                        Some(layers.map(|it| it.spatial_layer))
                    }
                    _ => None,
                })
                .collect()
        };
        let set_layer = |tester: &mut Tester, spatial_layer| {
            tester.ok(
                "cr",
                Request::ConsumerSetPreferredLayers(ConsumerLayers {
                    spatial_layer,
                    temporal_layer: None,
                }),
            );
        };

        for id in ["direct", "r"] {
            tester.create_direct(id);
        }

        produce_and_consume_layers(&mut tester, ConsumerType::Simulcast);
        // All of them, as at first.
        assert_eq!(wanted(&mut tester), []);

        for (spatial_layer, expected) in [(0, Some(0)), (1, Some(1))] {
            set_layer(&mut tester, spatial_layer);
            tester.run_for(Duration::from_millis(2100));
            assert_eq!(wanted(&mut tester), [expected], "{num_threads} threads");
        }

        tester.ok("cr", Request::ConsumerPause);
        tester.run_for(Duration::from_millis(2100));
        assert_eq!(wanted(&mut tester), [None]);
        tester.ok("cr", Request::ConsumerResume);
        assert_eq!(wanted(&mut tester), [Some(1)]);
        tester.ok(
            "r",
            Request::TransportCloseConsumer(ConsumerIdRequest {
                consumer_id: "cr".to_owned(),
            }),
        );
        tester.run_for(Duration::from_millis(2100));
        assert_eq!(wanted(&mut tester), [None]);
    }
}

/// The sender must not be asked for key frames of layers that nobody needs.
#[test]
fn key_frame_requests_of_a_layer() {
    for num_threads in [1, 2] {
        let mut tester = Tester::with_threads(num_threads);

        for id in ["direct", "r"] {
            tester.create_direct(id);
        }

        produce_and_consume_layers(&mut tester, ConsumerType::Simulcast);

        // So previous requests are fulfilled.
        for ssrc in LAYER_SSRCS {
            let mut packet = key_frame(1, 500);

            packet.set_ssrc(ssrc);
            tester.send_through_direct(&packet);
        }

        tester.take_sent();
        tester.ok("cr", Request::ConsumerRequestKeyFrame);

        assert_eq!(
            tester.take_requested_ssrcs(),
            [PRODUCER_SSRC],
            "{num_threads} threads"
        );
    }
}

/// The sender must not be asked for those that nobody needs because of how threads are linked.
#[test]
fn key_frames_requested_when_consuming() {
    for (r#type, paused, expected) in [
        (ConsumerType::Simple, false, vec![PRODUCER_SSRC]),
        (ConsumerType::Simple, true, vec![]),
        (ConsumerType::Simulcast, false, vec![PRODUCER_SSRC]),
        (ConsumerType::Simulcast, true, vec![]),
    ] {
        for num_threads in [1, 2] {
            let mut tester = Tester::with_threads(num_threads);

            for id in ["direct", "r"] {
                tester.create_direct(id);
            }

            produce_layers(&mut tester, r#type);

            let ssrcs = &LAYER_SSRCS[..if r#type == ConsumerType::Simulcast {
                2
            } else {
                1
            }];

            // So there are no pending requests.
            for ssrc in ssrcs {
                let mut packet = key_frame(1, 500);

                packet.set_ssrc(*ssrc);
                tester.send_through_direct(&packet);
            }

            tester.take_sent();
            consume_layers(&mut tester, r#type, paused);

            // Right now, since the sender may be silent.
            assert_eq!(
                tester.take_requested_ssrcs(),
                expected,
                "{type:?}, paused: {paused}, {num_threads} threads"
            );

            for seq in 2..=4 {
                for ssrc in ssrcs {
                    let mut packet = interframe(seq);

                    packet.set_ssrc(*ssrc);
                    tester.send_through_direct(&packet);
                }

                assert_eq!(tester.take_requested_ssrcs(), []);
            }
        }
    }
}

/// Even if the one requested when the link was created never came.
#[test]
fn key_frame_requests_before_any_key_frame() {
    let mut testers = [ConsumerType::Simple, ConsumerType::Simulcast].map(|r#type| {
        let mut tester = Tester::with_threads(2);

        for id in ["direct", "r"] {
            tester.create_direct(id);
        }

        produce_and_consume_layers(&mut tester, r#type);
        tester
    });

    // Until the request made by the link is given up, which is also retried once.
    for seq in 1..=23 {
        for tester in &mut testers {
            for ssrc in LAYER_SSRCS {
                // The second one is ignored if there is a single layer.
                let mut packet = interframe(seq);

                packet.set_ssrc(ssrc);
                tester.send_through_direct(&packet);
            }

            tester.run_for(Duration::from_millis(50));
        }
    }

    for tester in &mut testers {
        tester.take_sent();
        tester.ok("cr", Request::ConsumerRequestKeyFrame);
        // It may have to wait for the previous one to be given up.
        tester.run_until(|tester| {
            tester
                .take_requested_ssrcs()
                .contains(&PRODUCER_SSRC)
                .then_some(())
        });
    }
}

/// Codecs of the endpoint that are the same one for the Router.
#[test]
fn repeated_codecs_go_through_links() {
    for num_threads in [1, 2] {
        let mut tester = Tester::with_threads(num_threads);

        for id in ["direct", "r"] {
            tester.create_direct(id);
        }

        let mut request = produce_request("pdirect", "goog-remb");
        let parameters = &mut request.rtp_parameters;
        let other_type = PAYLOAD_TYPE + 10;
        let other = RtpCodecParameters {
            payload_type: other_type,
            ..parameters.codecs[0].clone()
        };

        parameters.codecs.insert(0, other);
        parameters.encodings[0].codec_payload_type = Some(PAYLOAD_TYPE);
        request
            .rtp_mapping
            .codecs
            .push(RtpCodecsEncodingsMappingCodec {
                payload_type: other_type,
                mapped_payload_type: PAYLOAD_TYPE,
            });
        tester.ok("direct", Request::TransportProduce(Box::new(request)));
        tester.consume("r", "pdirect", ConsumerType::Simple, "goog-remb");
        tester.take_sent();
        tester.send_through_direct(&key_frame(1, 500));
        assert!(tester
            .take_notifications("cr")
            .iter()
            .any(|it| matches!(it, Notification::ConsumerRtp { .. })));
    }
}

/// The sender may have changed it before the link is created. In video it would have no effect, since
/// key frames of other codec than the one of the encoding are not detected.
#[test]
fn any_audio_codec_goes_through_links() {
    for num_threads in [1, 2] {
        let mut tester = Tester::with_threads(num_threads);

        for id in ["direct", "r"] {
            tester.create_direct(id);
        }

        let other_type = PAYLOAD_TYPE + 10;
        let codecs: Vec<_> = [
            (PAYLOAD_TYPE, "audio/opus", 48_000),
            (other_type, "audio/PCMU", 8000),
        ]
        .into_iter()
        .map(|(payload_type, mime_type, clock_rate)| RtpCodecParameters {
            payload_type,
            mime_type: mime_type.to_owned(),
            clock_rate,
            ..Default::default()
        })
        .collect();
        let mut request = TransportProduceRequest {
            kind: MediaKind::Audio,
            ..produce_request("pdirect", "goog-remb")
        };

        request.rtp_parameters.codecs.clone_from(&codecs);
        request.rtp_parameters.encodings[0].rtx = None;
        request.rtp_mapping.codecs = [PAYLOAD_TYPE, other_type]
            .map(|payload_type| RtpCodecsEncodingsMappingCodec {
                payload_type,
                mapped_payload_type: payload_type,
            })
            .to_vec();
        tester.ok("direct", Request::TransportProduce(Box::new(request)));
        tester.send_through_direct(&key_frame(1, 100));

        let mut request = TransportConsumeRequest {
            kind: MediaKind::Audio,
            ..consume_request("cr", "pdirect", "goog-remb")
        };

        request.rtp_parameters.codecs = codecs;
        request.rtp_parameters.encodings[0].rtx = None;
        tester.ok("r", Request::TransportConsume(Box::new(request)));
        tester.take_sent();

        let mut packet = key_frame(2, 100);

        packet.set_payload_type(other_type);
        tester.send_through_direct(&packet);
        assert!(
            tester
                .take_notifications("cr")
                .iter()
                .any(|it| matches!(it, Notification::ConsumerRtp { .. })),
            "{num_threads} threads"
        );
    }
}

/// A port given to a thread may be the one requested for other WebRtcServer.
#[test]
fn ports_of_several_servers() {
    let first_port = free_ports(3);
    let create = |tester: &mut Tester, id: &str, port| {
        tester
            .request(
                "",
                Request::WorkerCreateWebRtcServer(WorkerCreateWebRtcServerRequest {
                    web_rtc_server_id: id.to_owned(),
                    listen_infos: vec![ListenInfo {
                        port,
                        flags: SocketFlags {
                            ipv6_only: false,
                            udp_reuse_port: true,
                        },
                        ..listen_info(TransportProtocol::Udp)
                    }],
                }),
            )
            .map(drop)
    };

    for ports in [[first_port, first_port + 1], [first_port + 1, first_port]] {
        let mut tester = Tester::with_threads(2);

        create(&mut tester, "a", ports[0]).unwrap();
        create(&mut tester, "b", ports[1]).unwrap_err();
        // It is what was requested.
        create(&mut tester, "c", ports[0]).unwrap();

        // The ports are released.
        for id in ["a", "c"] {
            tester.ok(
                "",
                Request::WorkerCloseWebRtcServer(WebRtcServerIdRequest {
                    web_rtc_server_id: id.to_owned(),
                }),
            );
        }

        create(&mut tester, "b", ports[1]).unwrap();
    }

    // Same with those of other Workers.
    let mut testers = [2, 1].map(Tester::with_threads);

    create(&mut testers[0], "a", first_port).unwrap();
    create(&mut testers[1], "b", first_port + 1).unwrap_err();
    create(&mut testers[1], "c", first_port).unwrap();
    drop(testers);

    // There is no problem with a single thread.
    let mut tester = Tester::with_threads(1);

    create(&mut tester, "a", first_port).unwrap();
    create(&mut tester, "b", first_port + 1).unwrap();
}

/// Even if the operating system would let several threads use the same one.
#[test]
fn ports_of_a_range() {
    let first_port = free_ports(3);

    // They are chosen at random.
    for _ in 0..10 {
        let mut tester = Tester::with_threads(3);

        tester.create_server(vec![ListenInfo {
            port_range: PortRange {
                min: first_port,
                max: first_port + 2,
            },
            flags: SocketFlags {
                ipv6_only: false,
                udp_reuse_port: true,
            },
            ..listen_info(TransportProtocol::Udp)
        }]);

        let mut ports: Vec<_> = tester
            .server_dump()
            .udp_sockets
            .iter()
            .map(|socket| socket.port)
            .collect();

        ports.sort_unstable();
        assert_eq!(ports, [first_port, first_port + 1, first_port + 2]);
    }
}

/// Otherwise it would fail just sometimes.
#[test]
fn ports_of_a_range_are_not_those_of_other_threads() {
    let first_port = free_ports(4);

    for protocol in [TransportProtocol::Udp, TransportProtocol::Tcp] {
        for _ in 0..10 {
            let mut tester = Tester::with_threads(2);
            let range = ListenInfo {
                port_range: PortRange {
                    min: first_port,
                    max: first_port + 3,
                },
                ..listen_info(protocol)
            };
            let fixed = ListenInfo {
                port: first_port + 1,
                ..listen_info(protocol)
            };

            tester.create_server(vec![range, fixed]);
        }
    }
}

#[test]
fn routers_are_in_all_threads() {
    let mut tester = Tester::with_threads(2);

    // Its thread does not matter.
    for id in ["a", "b"] {
        tester.create_direct(id);
        tester.produce_data(id, produce_data(&format!("dp{id}"), None));
    }

    tester.consume_data("a", consume_data("dca", "dpb", None));
    tester.consume_data("b", consume_data("dcb", "dpa", None));
    tester.ok(
        "",
        Request::WorkerCloseRouter(RouterIdRequest {
            router_id: "router".to_owned(),
        }),
    );

    for id in ["a", "b", "dpa", "dpb", "dca"] {
        tester.request(id, Request::TransportDump).unwrap_err();
    }

    assert!(tester.worker.routers.is_empty());
    assert!(tester.others[0].0.routers.is_empty());
}

/// If a thread fails, the main one is told and the error is known.
#[test]
fn a_thread_fails() {
    let polls = [Poll::new().unwrap(), Poll::new().unwrap()];
    let threads = Threads::new(
        &create_wakers(&polls).unwrap(),
        Placement::Load(Limits::DEFAULT),
    );
    let main_thread = ThreadLinks::new(Arc::clone(&threads), MAIN_THREAD);
    let [_, poll] = polls;
    let mut other_threads = OtherThreads::default();

    let settings = Settings {
        rtc_min_port: 0,
        ..Default::default()
    };

    // So the owner of the Worker is not told that it is running.
    let error = other_threads
        .spawn(&settings, &threads, [poll])
        .unwrap_err();

    assert!(error.to_string().contains("rtcMinPort"), "{error}");
    assert!(matches!(
        main_thread.take().last(),
        Some(crate::threads::Message::Failed)
    ));
}

#[test]
fn resource_usage_is_the_one_of_all_threads() {
    let cpu_ms = |tester: &mut Tester| match tester.ok("", Request::WorkerGetResourceUsage) {
        ResponseData::WorkerResourceUsage(usage) => usage.ru_utime + usage.ru_stime,
        other => panic!("not the usage: {other:?}"),
    };
    let mut tester = Tester::with_threads(3);
    let mut single = Tester::with_threads(1);
    let start = Instant::now();

    while cpu_ms(&mut single) < 100 {
        assert!(start.elapsed() < Duration::from_secs(10), "timeout");
    }

    let before = cpu_ms(&mut single);
    let usage = cpu_ms(&mut tester);

    // NOTE: All of them run in the current one here. In other platforms it is the one of the process.
    if cfg!(any(target_os = "linux", windows)) {
        assert!(usage >= before * 3, "{usage} {before}");
    } else {
        assert!(usage < before * 2, "{usage} {before}");
    }
}
