//! Workers with several threads. Any other test can also be run with them, see the README.
//!
//! Here each Transport is handled by the thread that follows the one of the previous Transport, being
//! the first one the main thread.

use super::data::{consume_data, produce_data, send_message};
use super::gso::{media, thread_cpu, Pattern, FPS};
use super::media::{
    key_frame, rtp_parameters, CONSUMER_SSRC, MAPPED_SSRC, PAYLOAD_TYPE, PRODUCER_SSRC,
};
use super::requests::create_plain;
use super::rooms::start_worker;
use super::web_rtc::{options, server, Client};
use super::*;
use crate::rtc::router::Router;
use rtc::rtp::types::{MediaKind, RtpCodecParameters, RtpEncodingParameters, RtpParametersType};
use rtc::transport_types::{PortRange, SocketFlags};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering::Relaxed};
use std::sync::Barrier;
use std::time::{SystemTime, UNIX_EPOCH};

impl Tester {
    fn connect_to_server(&mut self, id: &str) -> Client {
        let dump = self.create_web_rtc(id, server("server"));
        let mut client = Client::new(&dump, Protocol::Udp);

        self.connect_client(id, &mut client);
        client
    }

    /// Transports of the first Router in each thread, including the ones of the links.
    fn transports_by_thread(&self) -> Vec<usize> {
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
            Request::TransportConsume(Box::new(rtc::TransportConsumeRequest {
                consumer_id: consumer.to_owned(),
                producer_id: producer.to_owned(),
                kind: MediaKind::Video,
                rtp_parameters: rtp_parameters(CONSUMER_SSRC, "goog-remb"),
                consumable_rtp_encodings: vec![RtpEncodingParameters {
                    ssrc: Some(MAPPED_SSRC),
                    ..Default::default()
                }],
                ..Default::default()
            })),
        )
        .map(drop)
    }

    fn close_producer(&mut self, transport: &str, producer: &str) {
        self.ok(
            transport,
            Request::TransportCloseProducer(Box::new(rtc::TransportCloseProducerRequest {
                producer_id: producer.to_owned(),
            })),
        );
    }

    fn close_consumer(&mut self, transport: &str, consumer: &str) {
        self.ok(
            transport,
            Request::TransportCloseConsumer(Box::new(rtc::TransportCloseConsumerRequest {
                consumer_id: consumer.to_owned(),
            })),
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
        .find(|port| (0..len).all(|i| UdpSocket::bind(("127.0.0.1", port + i)).is_ok()))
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

#[test]
fn media_and_key_frame_requests() {
    let mut tester = Tester::with_threads(3);

    tester.create_server(vec![listen_info(Protocol::Udp)]);

    let mut sender = tester.connect_to_server("s");
    let mut receivers = ["r1", "r2", "r3"].map(|id| tester.connect_to_server(id));

    tester.produce("s", "goog-remb");

    for id in ["r1", "r2", "r3"] {
        tester.consume(id, "ps", RtpParametersType::Simple, "goog-remb");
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
        dump.map_producer_id_consumer_ids[0].consumer_ids,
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
        [Notification::ConsumerProducerClose(Box::default())]
    );
    assert_eq!(tester.transports_by_thread(), [2, 1]);

    // RtpObservers need it too. They are in the main thread.
    let speaker = || rtc::RtpObserverAddProducerRequest {
        producer_id: "pb".to_owned(),
    };

    tester.produce("b", "goog-remb");
    tester.ok(
        "router",
        Request::RouterCreateActiveSpeakerObserver(Box::new(
            rtc::RouterCreateActiveSpeakerObserverRequest {
                rtp_observer_id: "o".to_owned(),
                options: Box::new(rtc::ActiveSpeakerObserverOptions { interval: 300 }),
            },
        )),
    );
    // It is a video.
    tester
        .request("o", Request::RtpObserverAddProducer(Box::new(speaker())))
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
                matches!(sent, Sent::Notification(_, Notification::DataConsumerMessage(message))
                    if message.data == data)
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
    tester.ok("dp", Request::DataProducerPause(Box::default()));

    assert_eq!(
        notified(&mut tester),
        vec![Notification::DataConsumerDataProducerPause(Box::default()); 3]
    );
    assert_eq!(received(&mut tester, b"lost"), 0);
    tester.ok("dp", Request::DataProducerResume(Box::default()));
    assert_eq!(received(&mut tester, b"bye"), 3);

    tester.close_transport("a");

    assert_eq!(
        notified(&mut tester),
        vec![Notification::DataConsumerDataProducerClose(Box::default()); 3]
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
        tester.send(ChannelSocketMessageBody::ChannelNotification(Box::new(
            ChannelNotification {
                handler_id: "dp".to_owned(),
                body: Notification::DataProducerSend(Box::new(send_message(&data))),
            },
        )));
    }

    tester.settle_threads();

    let notifications = tester.take_notifications("dc");
    let count = |is: fn(&Notification) -> bool| notifications.iter().filter(|it| is(it)).count();
    let num_received = count(|it| matches!(it, Notification::DataConsumerMessage(_)));
    let num_full = count(|it| matches!(it, Notification::DataConsumerSctpSendBufferFull(_)));
    let num_low = count(|it| matches!(it, Notification::DataConsumerBufferedAmountLow(_)));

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
            Request::RouterCreateActiveSpeakerObserver(Box::new(
                rtc::RouterCreateActiveSpeakerObserverRequest {
                    rtp_observer_id: "o".to_owned(),
                    options: Box::new(rtc::ActiveSpeakerObserverOptions { interval: 300 }),
                },
            )),
        );

        let add = || {
            Request::RtpObserverAddProducer(Box::new(rtc::RtpObserverAddProducerRequest {
                producer_id: "p".to_owned(),
            }))
        };
        let remove = |id: &str| {
            Request::RtpObserverRemoveProducer(Box::new(rtc::RtpObserverRemoveProducerRequest {
                producer_id: id.to_owned(),
            }))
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
                    Notification::ConsumerScore(body) => {
                        Some((body.score.producer_score, body.score.producer_scores))
                    }
                    _ => None,
                })
                .collect()
        };

        tester.produce("direct", "goog-remb");
        tester.consume("r", "pdirect", RtpParametersType::Simple, "goog-remb");
        tester.send_through_direct(&key_frame(1, 500));
        // Just once, although the copy of the stream is created later.
        assert_eq!(
            scores(&mut tester, "cr"),
            [(10, vec![10])],
            "{num_threads} threads"
        );

        // Now the copy of the Producer is new, and there are no more packets.
        tester.close_consumer("r", "cr");
        tester.consume("r", "pdirect", RtpParametersType::Simple, "goog-remb");
        tester.take_sent();

        let mut bye = rtcp::CompoundPacket::default();

        bye.push(rtcp::Packet::Bye(rtcp::Bye {
            ssrcs: vec![PRODUCER_SSRC],
            reason: None,
        }));
        tester.notify(
            "direct",
            Notification::TransportSendRtcp(Box::new(rtc::TransportSendRtcpNotification {
                data: bye.to_vec(),
            })),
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
        tester.ok(
            "router2",
            Request::RouterCreateDirectTransport(Box::new(
                rtc::RouterCreateDirectTransportRequest {
                    transport_id: id.to_owned(),
                    options: Box::default(),
                },
            )),
        );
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
        ..listen_info(Protocol::Udp)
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
            Request::WorkerCreateWebRtcServer(Box::new(fbs::WorkerCreateWebRtcServerRequest {
                web_rtc_server_id: id.to_owned(),
                listen_infos: vec![info(port)],
            })),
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

    tester.send(ChannelSocketMessageBody::ChannelRequest(Box::new(
        OwnedRequest {
            id: 1,
            handler_id: String::new(),
            body: Request::WorkerCreateWebRtcServer(Box::new(
                fbs::WorkerCreateWebRtcServerRequest {
                    web_rtc_server_id: "server".to_owned(),
                    listen_infos: vec![ListenInfo {
                        port: first_port,
                        ..listen_info(Protocol::Udp)
                    }],
                },
            )),
        },
    )));

    // The last one fails.
    for (worker, _) in &mut tester.others {
        worker.handle_thread_messages();
    }

    // Thread 1 is busy, so it still has the port.
    tester.worker.handle_thread_messages();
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
                ..listen_info(Protocol::Udp)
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
                Request::RouterCloseTransport(Box::new(rtc::RouterCloseTransportRequest {
                    transport_id: (index - 1).to_string(),
                })),
            );
            create(&mut tester, &index.to_string()).unwrap();
        }

        tester.send_request(
            "",
            Request::WorkerCloseRouter(Box::new(fbs::WorkerCloseRouterRequest {
                router_id: "router".to_owned(),
            })),
        );
        tester.send_request(
            "",
            Request::WorkerCreateRouter(Box::new(fbs::WorkerCreateRouterRequest {
                router_id: "router".to_owned(),
            })),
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

            tester.create_server(vec![listen_info(Protocol::Udp)]);

            for index in 0..num_transports {
                tester.create_direct(&index.to_string());
            }

            tester.send_request(
                "",
                Request::WorkerCloseWebRtcServer(Box::new(fbs::WorkerCloseWebRtcServerRequest {
                    web_rtc_server_id: "server".to_owned(),
                })),
            );
            tester
                .try_web_rtc("t", options(server("server")))
                .unwrap_err();

            // Also with something that existed.
            tester.create_direct("last");
            tester.send_request(
                "",
                Request::WorkerCloseRouter(Box::new(fbs::WorkerCloseRouterRequest {
                    router_id: "router".to_owned(),
                })),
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
                Request::TransportCloseProducer(Box::new(rtc::TransportCloseProducerRequest {
                    producer_id: "p".to_owned(),
                })),
            );
            tester.send_request(
                from,
                Request::TransportCloseDataProducer(Box::new(
                    rtc::TransportCloseDataProducerRequest {
                        data_producer_id: "dp".to_owned(),
                    },
                )),
            );
            produce(&mut tester, to);
        }

        // Also if they are closed along with their Transport.
        tester.send_request(
            "router",
            Request::RouterCloseTransport(Box::new(rtc::RouterCloseTransportRequest {
                transport_id: "b".to_owned(),
            })),
        );
        produce(&mut tester, "a");
    }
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
    tester.others[0].0.handle_thread_messages();

    // Thread 2 has not answered yet.
    let mut messages = tester.others[1].0.shared.threads.take();
    let Some(Message::OpenLink { producer, .. }) = messages.pop() else {
        panic!("link not requested");
    };

    assert!(messages.is_empty());
    tester.ok(
        "c",
        Request::TransportCloseDataProducer(Box::new(rtc::TransportCloseDataProducerRequest {
            data_producer_id: "dp".to_owned(),
        })),
    );
    tester.produce_data("a", produce_data("dp", None));
    tester.take_sent();

    tester.send_request(
        "b",
        Request::TransportConsumeData(Box::new(consume_data("new", "dp", None))),
    );
    tester.others[0].0.handle_thread_messages();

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
    tester.ok("new", Request::DataConsumerDump(Box::default()));
}

/// Same with threads that run at the same time, so what each one knows may be old.
#[test]
fn ids_are_used_again_and_again() {
    const NUM_TRANSPORTS: usize = 6;

    let (mut tester, handle) = start_worker(0, 3, None);
    let create_router = Request::WorkerCreateRouter(Box::new(fbs::WorkerCreateRouterRequest {
        router_id: "router".to_owned(),
    }));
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
            Sent::Notification(id, Notification::DataConsumerDataProducerClose(_))
                if consumers.contains(id)
        )));

        if round % 2 == 0 {
            tester.send_request(
                &producer,
                Request::TransportCloseDataProducer(Box::new(
                    rtc::TransportCloseDataProducerRequest {
                        data_producer_id: "dp".to_owned(),
                    },
                )),
            );
        } else {
            tester.send_request(
                "router",
                Request::RouterCloseTransport(Box::new(rtc::RouterCloseTransportRequest {
                    transport_id: producer,
                })),
            );
            transports[index] = format!("t{index}-{round}");
            tester.create_direct(&transports[index].clone());
        }
    }

    tester.notify("", Notification::WorkerClose(Box::default()));
    handle.join().unwrap();
}

/// The sender must not be asked for key frames of layers that nobody needs.
#[test]
fn key_frame_requests_of_a_layer() {
    for num_threads in [1, 2] {
        let mut tester = Tester::with_threads(num_threads);

        for id in ["direct", "r"] {
            tester.create_direct(id);
        }

        let ssrcs = [PRODUCER_SSRC, PRODUCER_SSRC + 50];
        let mut parameters = rtp_parameters(PRODUCER_SSRC, "goog-remb");

        parameters.encodings = ssrcs
            .iter()
            .map(|ssrc| RtpEncodingParameters {
                ssrc: Some(*ssrc),
                ..Default::default()
            })
            .collect();

        tester.ok(
            "direct",
            Request::TransportProduce(Box::new(rtc::TransportProduceRequest {
                producer_id: "pdirect".to_owned(),
                kind: MediaKind::Video,
                rtp_parameters: parameters,
                rtp_mapping: Box::new(rtc::ProducerRtpMapping {
                    codecs: [PAYLOAD_TYPE, PAYLOAD_TYPE + 1]
                        .map(|payload_type| rtc::ProducerRtpCodecMapping {
                            payload_type,
                            mapped_payload_type: payload_type,
                        })
                        .to_vec(),
                    encodings: (MAPPED_SSRC..)
                        .zip(ssrcs)
                        .map(|(mapped_ssrc, ssrc)| rtc::ProducerRtpEncodingMapping {
                            ssrc: Some(ssrc),
                            mapped_ssrc,
                            ..Default::default()
                        })
                        .collect(),
                }),
                ..Default::default()
            })),
        );

        let mut parameters = rtp_parameters(CONSUMER_SSRC, "goog-remb");

        parameters.encodings[0].scalability_mode = Some("L2T1".to_owned());
        // It just uses the first layer.
        tester.ok(
            "r",
            Request::TransportConsume(Box::new(rtc::TransportConsumeRequest {
                consumer_id: "cr".to_owned(),
                producer_id: "pdirect".to_owned(),
                kind: MediaKind::Video,
                rtp_parameters: parameters,
                type_: RtpParametersType::Simulcast,
                consumable_rtp_encodings: (MAPPED_SSRC..MAPPED_SSRC + 2)
                    .map(|ssrc| RtpEncodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    })
                    .collect(),
                preferred_layers: Some(Box::new(rtc::ConsumerLayers {
                    spatial_layer: 0,
                    temporal_layer: Some(0),
                })),
                ..Default::default()
            })),
        );

        // So previous requests are fulfilled.
        for ssrc in ssrcs {
            let mut packet = key_frame(1, 500);

            packet.set_ssrc(ssrc);
            tester.send_through_direct(&packet);
        }

        tester.take_sent();
        tester.ok("cr", Request::ConsumerRequestKeyFrame(Box::default()));

        let requested: Vec<_> = tester
            .take_direct_rtcp()
            .iter()
            .filter_map(|packet| match packet {
                rtcp::Packet::Pli(pli) => Some(pli.media_ssrc),
                _ => None,
            })
            .collect();

        assert_eq!(requested, [PRODUCER_SSRC], "{num_threads} threads");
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

        let mut parameters = rtp_parameters(PRODUCER_SSRC, "goog-remb");
        let other_type = PAYLOAD_TYPE + 10;
        let other = RtpCodecParameters {
            payload_type: other_type,
            ..parameters.codecs[0].clone()
        };

        parameters.codecs.insert(0, other);
        parameters.encodings[0].codec_payload_type = Some(PAYLOAD_TYPE);

        let mapping = |payload_type, mapped_payload_type| rtc::ProducerRtpCodecMapping {
            payload_type,
            mapped_payload_type,
        };

        tester.ok(
            "direct",
            Request::TransportProduce(Box::new(rtc::TransportProduceRequest {
                producer_id: "pdirect".to_owned(),
                kind: MediaKind::Video,
                rtp_parameters: parameters,
                rtp_mapping: Box::new(rtc::ProducerRtpMapping {
                    codecs: vec![
                        mapping(other_type, PAYLOAD_TYPE),
                        mapping(PAYLOAD_TYPE, PAYLOAD_TYPE),
                        mapping(PAYLOAD_TYPE + 1, PAYLOAD_TYPE + 1),
                    ],
                    encodings: vec![rtc::ProducerRtpEncodingMapping {
                        ssrc: Some(PRODUCER_SSRC),
                        mapped_ssrc: MAPPED_SSRC,
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            })),
        );
        tester.consume("r", "pdirect", RtpParametersType::Simple, "goog-remb");
        tester.take_sent();
        tester.send_through_direct(&key_frame(1, 500));
        assert!(tester
            .take_notifications("cr")
            .iter()
            .any(|it| matches!(it, Notification::ConsumerRtp(_))));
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
                Request::WorkerCreateWebRtcServer(Box::new(fbs::WorkerCreateWebRtcServerRequest {
                    web_rtc_server_id: id.to_owned(),
                    listen_infos: vec![ListenInfo {
                        port,
                        flags: Box::new(SocketFlags {
                            ipv6_only: false,
                            udp_reuse_port: true,
                        }),
                        ..listen_info(Protocol::Udp)
                    }],
                })),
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
                Request::WorkerCloseWebRtcServer(Box::new(fbs::WorkerCloseWebRtcServerRequest {
                    web_rtc_server_id: id.to_owned(),
                })),
            );
        }

        create(&mut tester, "b", ports[1]).unwrap();
    }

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
            port_range: Box::new(PortRange {
                min: first_port,
                max: first_port + 2,
            }),
            flags: Box::new(SocketFlags {
                ipv6_only: false,
                udp_reuse_port: true,
            }),
            ..listen_info(Protocol::Udp)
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
        Request::WorkerCloseRouter(Box::new(fbs::WorkerCloseRouterRequest {
            router_id: "router".to_owned(),
        })),
    );

    for id in ["a", "b", "dpa", "dpb", "dca"] {
        tester
            .request(id, Request::TransportDump(Box::default()))
            .unwrap_err();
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

    // So the owner of the Worker is not told that it is running.
    let error = other_threads
        .spawn(
            &["".to_owned(), "--rtcMinPort=0".to_owned()],
            &threads,
            [poll],
        )
        .unwrap_err();

    assert!(error.to_string().contains("rtcMinPort"), "{error}");
    assert!(matches!(
        main_thread.take().last(),
        Some(crate::threads::Message::Failed)
    ));
}

fn epoch_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

/// Socket of a remote receiver.
struct Sink {
    socket: UdpSocket,
    producer: usize,
    /// When the kernel received each media packet.
    received_ns: Vec<u64>,
}

impl Sink {
    fn new(socket: UdpSocket, producer: usize) -> Self {
        let enabled: libc::c_int = 1;

        // SAFETY: The option takes an `int`.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_TIMESTAMPNS,
                (&raw const enabled).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };

        assert_eq!(result, 0);

        Self {
            socket,
            producer,
            received_ns: Vec::new(),
        }
    }

    fn drain(&mut self) {
        let mut buffer = [MaybeUninit::new(0); 2048];
        // `cmsghdr` followed by a `timespec`, aligned as they need.
        let mut control = [MaybeUninit::new(0); 32];

        loop {
            let received = socket2::SockRef::from(&self.socket).recvmsg(
                &mut socket2::MsgHdrMut::new()
                    .with_buffers(&mut [socket2::MaybeUninitSlice::new(&mut buffer)])
                    .with_control(&mut control),
                0,
            );
            let Ok(len) = received else {
                break;
            };

            // Neither RTCP nor STUN.
            if len > 1000 {
                // SAFETY: They were initialized above.
                let control = control.map(|byte| unsafe { byte.assume_init() });
                let field = |at: usize| u64::from_ne_bytes(control[at..at + 8].try_into().unwrap());

                self.received_ns.push(field(16) * 1_000_000_000 + field(24));
            }
        }
    }
}

struct Sender {
    producer: usize,
    socket: UdpSocket,
    packets: Vec<(Duration, Vec<u8>)>,
}

#[derive(Clone, Copy)]
struct Config {
    threads: usize,
    producers: usize,
    /// Of each Producer.
    consumers: usize,
    pattern: Pattern,
    udp_gso: bool,
    duration: Duration,
}

/// The one of a thread, which is given to it once everything is connected.
struct Movable(EventLoop);

// SAFETY: What a thread has is never shared with others, except `Threads`, which is `Sync`. The thread
// that creates it does not use it anymore.
unsafe impl Send for Movable {}

impl Movable {
    /// Returns the CPU time used until the Worker is closed.
    fn run(mut self, start: &Barrier) -> Duration {
        settings::set_configuration(&[]).unwrap();
        start.wait();

        let cpu = thread_cpu();

        self.0.run(None).unwrap();

        let [user, system] = thread_cpu();

        user + system - cpu[0] - cpu[1]
    }
}

fn run(config: Config) {
    let mut tester = Tester::with_options(config.udp_gso, config.threads, true);
    let frames = (config.duration.as_secs_f64() * f64::from(FPS)) as usize;
    let (mut senders, mut sinks) = (Vec::new(), Vec::new());

    tester.create_server(vec![listen_info(Protocol::Udp)]);

    // Producers, and the Consumers of each one, are evenly distributed among the threads.
    for producer in 0..config.producers {
        let id = format!("s{producer}");
        let mut client = tester.connect_to_server(&id);
        // Those of different senders are not synchronized.
        let start = Duration::from_secs(1) / FPS / config.producers as u32 * producer as u32;

        tester.produce(&id, "goog-remb");
        senders.push(Sender {
            producer,
            socket: client.udp_socket(),
            packets: media(&mut client, start, frames, config.pattern),
        });
    }

    for producer in 0..config.producers {
        for consumer in 0..config.consumers {
            let id = format!("r{producer}-{consumer}");
            let client = tester.connect_to_server(&id);

            tester.consume(
                &id,
                &format!("ps{producer}"),
                RtpParametersType::Simple,
                "goog-remb",
            );
            sinks.push(Sink::new(client.udp_socket(), producer));
        }
    }

    let Tester {
        worker,
        poll,
        others,
        channel,
        ..
    } = tester;
    let threads = worker.shared.threads.threads().map(Arc::clone).unwrap();
    let event_loops: Vec<_> = iter::once((worker, poll))
        .chain(others)
        .map(|(worker, poll)| Movable(EventLoop { poll, worker }))
        .collect();
    let start = Barrier::new(event_loops.len() + 1);
    let is_done = AtomicBool::new(false);

    thread::scope(|scope| {
        let start = &start;
        let workers: Vec<_> = event_loops
            .into_iter()
            .map(|event_loop| scope.spawn(move || event_loop.run(start)))
            .collect();
        let sent_ns: Vec<Vec<_>> = senders
            .iter()
            .map(|sender| sender.packets.iter().map(|_| AtomicU64::new(0)).collect())
            .collect();
        let mut packets: Vec<_> = senders
            .iter()
            .flat_map(|sender| {
                sender
                    .packets
                    .iter()
                    .zip(&sent_ns[sender.producer])
                    .map(|((at, data), sent_ns)| (*at, &sender.socket, data, sent_ns))
            })
            .collect();

        packets.sort_by_key(|(at, ..)| *at);

        let is_done = &is_done;
        let receiver = scope.spawn(move || {
            while !is_done.load(Relaxed) {
                sinks.iter_mut().for_each(Sink::drain);
                thread::sleep(Duration::from_millis(5));
            }

            sinks
        });

        start.wait();

        let start = Instant::now();

        for (at, socket, data, sent_ns) in &packets {
            if let Some(remaining) = at.checked_sub(start.elapsed()) {
                thread::sleep(remaining);
            }

            sent_ns.store(epoch_ns(), Relaxed);
            socket.send(data).unwrap();
        }

        let loads: Vec<_> = (0..config.threads)
            .map(|thread| threads.current_load(thread))
            .collect();

        thread::sleep(Duration::from_millis(300));

        for thread in 0..config.threads {
            threads.send_now(thread, iter::once(Message::Close));
        }

        is_done.store(true, Relaxed);

        let cpu: Vec<_> = workers
            .into_iter()
            .map(|thread| {
                thread.join().unwrap().as_secs_f64() / config.duration.as_secs_f64() * 100.0
            })
            .collect();
        let sinks = receiver.join().unwrap();
        let expected = packets.len() * config.consumers;
        let received: usize = sinks.iter().map(|sink| sink.received_ns.len()).sum();
        // NOTE: Packets are identified by their position, so it is only possible if none is lost.
        let mut latencies_us: Vec<_> = sinks
            .iter()
            .filter(|sink| sink.received_ns.len() == sent_ns[sink.producer].len())
            .flat_map(|sink| {
                sink.received_ns
                    .iter()
                    .zip(&sent_ns[sink.producer])
                    .map(|(received, sent)| received.saturating_sub(sent.load(Relaxed)) / 1000)
            })
            .collect();

        latencies_us.sort_unstable();

        let latency = |percent| latencies_us.get(latencies_us.len() * percent / 100);

        // NOTE: The load is higher than the CPU time if the system has no free CPUs.
        println!(
            "threads:{} {:?} gso:{} cpu total:{:.0}% loads:{loads:?} lost:{:.1}% \
             latency p50:{:?}us p99:{:?}us",
            config.threads,
            config.pattern,
            config.udp_gso,
            cpu.iter().sum::<f64>(),
            (expected - received) as f64 / expected as f64 * 100.0,
            latency(50),
            latency(99),
        );
    });

    drop(channel);
}

#[test]
#[ignore = "benchmark"]
fn threads_benchmark() {
    let env = |name, default: usize| {
        std::env::var(name).map_or(default, |value: String| value.parse().unwrap())
    };
    let (producers, consumers) = (env("PRODUCERS", 4), env("CONSUMERS", 50));

    println!("producers:{producers}, consumers of each:{consumers}");

    for _ in 0..env("ROUNDS", 2) {
        for threads in 1..=env("THREADS", 4) {
            run(Config {
                threads,
                producers,
                consumers,
                pattern: Pattern::Paced,
                udp_gso: env("GSO", 0) != 0,
                duration: Duration::from_secs(2),
            });
        }
    }
}
