//! Prototype of a Router whose Transports are handled by several threads, see [`crate::links`].
//!
//! Each thread runs its own Worker. The one that has the Transport of a Producer sends its media once
//! to each of the others, which have a copy of the Producer for their Consumers.

use super::gso::{media, thread_cpu, Pattern, FPS};
use super::media::{key_frame, rtp_parameters, CONSUMER_SSRC, MAPPED_SSRC, PRODUCER_SSRC};
use super::web_rtc::{server, Client};
use super::*;
use crate::links::{Inbox, LinkId};
use rtc::rtp::types::{MediaKind, RtpEncodingParameters, RtpParameters, RtpParametersType};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const LINKS_TOKEN: Token = Token(3);

/// As the Node library does with PipeTransports, there is neither RTX nor NACK.
fn link_rtp_parameters() -> Box<RtpParameters> {
    let mut parameters = rtp_parameters(CONSUMER_SSRC, "goog-remb");

    parameters.codecs.truncate(1);
    parameters.codecs[0]
        .rtcp_feedback
        .as_mut()
        .unwrap()
        .retain(|feedback| {
            feedback.type_ != "goog-remb" && feedback.parameter.as_deref() != Some("")
        });
    parameters.header_extensions.clear();
    parameters.encodings[0].rtx = None;
    parameters
}

impl Tester {
    fn open_links(&mut self) -> Arc<Inbox> {
        self.worker
            .shared
            .links
            .open(self.poll.registry(), LINKS_TOKEN)
            .unwrap()
    }

    fn create_link(&mut self, id: &str, link_id: LinkId, remote: &Arc<Inbox>) {
        let router = self.worker.routers.values_mut().next().unwrap();

        router
            .create_link_transport(id, link_id, Arc::clone(remote))
            .unwrap();
    }

    /// Sends a Producer through a link.
    fn consume_for_link(&mut self, link: &str, producer: &str) {
        self.ok(
            link,
            Request::TransportConsume(Box::new(rtc::TransportConsumeRequest {
                consumer_id: format!("c{link}"),
                producer_id: producer.to_owned(),
                kind: MediaKind::Video,
                rtp_parameters: link_rtp_parameters(),
                type_: RtpParametersType::Pipe,
                consumable_rtp_encodings: vec![RtpEncodingParameters {
                    ssrc: Some(MAPPED_SSRC),
                    ..Default::default()
                }],
                ..Default::default()
            })),
        );
    }

    /// Creates the copy of a Producer that comes through a link. Its id is the one of the link
    /// preceded by 'p'.
    fn produce_from_link(&mut self, link: &str) {
        let rtp_parameters = link_rtp_parameters();
        let payload_type = rtp_parameters.codecs[0].payload_type;

        self.ok(
            link,
            Request::TransportProduce(Box::new(rtc::TransportProduceRequest {
                producer_id: format!("p{link}"),
                kind: MediaKind::Video,
                rtp_parameters,
                rtp_mapping: Box::new(rtc::ProducerRtpMapping {
                    codecs: vec![rtc::ProducerRtpCodecMapping {
                        payload_type,
                        mapped_payload_type: payload_type,
                    }],
                    encodings: vec![rtc::ProducerRtpEncodingMapping {
                        ssrc: Some(CONSUMER_SSRC),
                        mapped_ssrc: MAPPED_SSRC,
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            })),
        );
    }

    fn connect_to_server(&mut self, id: &str) -> Client {
        let dump = self.create_web_rtc(id, server("server"));
        let mut client = Client::new(&dump, Protocol::Udp);

        self.connect_client(id, &mut client);
        client
    }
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
    let create = || {
        let mut tester = Tester::with_udp_gso(false);
        let inbox = tester.open_links();

        tester.create_server(vec![listen_info(Protocol::Udp)]);
        (tester, inbox)
    };
    let ((mut home, home_inbox), (mut other, other_inbox)) = (create(), create());
    let mut sender = home.connect_to_server("s");
    let mut receiver = other.connect_to_server("r");

    home.produce("s", "goog-remb");
    home.create_link("link", LinkId(1), &other_inbox);
    home.consume_for_link("link", "ps");
    other.create_link("link", LinkId(1), &home_inbox);
    other.produce_from_link("link");
    other.consume("r", "plink", RtpParametersType::Simple, "goog-remb");

    let mut run_until = |home: &mut Tester,
                         sender: &mut Client,
                         receiver: &mut Client,
                         condition: &dyn Fn(&Client, &Client) -> bool| {
        home.run_until(|_| {
            other.step();
            sender.process();
            receiver.process();
            condition(sender, receiver).then_some(())
        });
    };

    let sent: Vec<_> = (1..=3).map(|seq| key_frame(seq, 500)).collect();

    for packet in &sent {
        let data = sender.srtp.as_mut().unwrap().protect_rtp(packet.data());

        sender.send(&data);
    }

    run_until(&mut home, &mut sender, &mut receiver, &|_, receiver| {
        received_media(receiver).len() == sent.len()
    });

    for (received, sent) in received_media(&receiver).iter().zip(&sent) {
        assert_eq!(received.payload(), sent.payload());
    }

    // It goes through both threads. Those sent because of the new streams do not count.
    sender.srtp.as_mut().unwrap().rtcp.clear();

    let mut pli = rtcp::CompoundPacket::default();

    pli.push(rtcp::Packet::Pli(rtcp::Pli {
        sender_ssrc: 1,
        media_ssrc: CONSUMER_SSRC,
    }));

    let data = receiver.srtp.as_mut().unwrap().protect_rtcp(&pli.to_vec());

    receiver.send(&data);
    run_until(&mut home, &mut sender, &mut receiver, &|sender, _| {
        sender.srtp.as_ref().unwrap().rtcp.iter().any(
            |packet| matches!(packet, rtcp::Packet::Pli(pli) if pli.media_ssrc == PRODUCER_SSRC),
        )
    });

    // What is sent to a link already closed is ignored.
    home.close_transport("link");
    receiver.srtp.as_mut().unwrap().rtp.clear();

    let data = sender
        .srtp
        .as_mut()
        .unwrap()
        .protect_rtp(key_frame(4, 500).data());

    sender.send(&data);
    home.run_for_a_while();
    receiver.process();
    assert!(received_media(&receiver).is_empty());
}

/// Knowing the id of a Producer is not enough to consume it from other Router, wherever it is.
#[test]
fn routers_are_isolated() {
    let mut home = Tester::with_udp_gso(false);
    let mut other = Tester::with_udp_gso(false);
    let (home_inbox, other_inbox) = (home.open_links(), other.open_links());

    home.create_direct("s");
    home.produce("s", "goog-remb");
    home.create_link("link", LinkId(1), &other_inbox);
    home.consume_for_link("link", "ps");
    other.create_link("link", LinkId(1), &home_inbox);
    other.produce_from_link("link");
    // The one of the link can consume it.
    other.create_direct("allowed");
    other.consume("allowed", "plink", RtpParametersType::Simple, "goog-remb");

    for tester in [&mut home, &mut other] {
        tester.create_router("router2");
        tester.ok(
            "router2",
            Request::RouterCreateDirectTransport(Box::new(
                rtc::RouterCreateDirectTransportRequest {
                    transport_id: "stranger".to_owned(),
                    options: Box::default(),
                },
            )),
        );

        // The Producer and its copy in the other thread.
        for producer in ["ps", "plink"] {
            let reply = tester.request(
                "stranger",
                Request::TransportConsume(Box::new(rtc::TransportConsumeRequest {
                    consumer_id: "stolen".to_owned(),
                    producer_id: producer.to_owned(),
                    kind: MediaKind::Video,
                    rtp_parameters: rtp_parameters(CONSUMER_SSRC, "goog-remb"),
                    consumable_rtp_encodings: vec![RtpEncodingParameters {
                        ssrc: Some(MAPPED_SSRC),
                        ..Default::default()
                    }],
                    ..Default::default()
                })),
            );

            assert_error(
                reply,
                ErrorKind::NotFound,
                &format!("Producer not found [producerId:{producer}]"),
            );
        }
    }

    // Neither can a Router take the link of other one.
    let mut routers = other.worker.routers.values_mut();
    let stranger = routers.find(|router| router.id() == "router2").unwrap();

    assert!(stranger
        .create_link_transport("link2", LinkId(1), home_inbox)
        .is_err());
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

/// What a thread has to tell once everything is connected.
struct Ready {
    senders: Vec<Sender>,
    sinks: Vec<Sink>,
}

struct ThreadOutcome {
    cpu: Duration,
    /// Time not waiting for events. It is higher than the CPU time if the system had no free CPUs.
    busy: Duration,
    /// Packets received from the senders.
    received: usize,
}

fn run_thread(
    index: usize,
    config: Config,
    inboxes: &mpsc::Sender<(usize, Arc<Inbox>)>,
    all_inboxes: &mpsc::Receiver<Vec<Arc<Inbox>>>,
    ready: &mpsc::Sender<Ready>,
    start: &Barrier,
    is_done: &AtomicBool,
) -> ThreadOutcome {
    let mut tester = Tester::with_udp_gso(config.udp_gso);

    inboxes.send((index, tester.open_links())).unwrap();

    let all_inboxes = all_inboxes.recv().unwrap();
    let frames = (config.duration.as_secs_f64() * f64::from(FPS)) as usize;
    let (mut senders, mut sinks) = (Vec::new(), Vec::new());

    tester.create_server(vec![listen_info(Protocol::Udp)]);

    for producer in 0..config.producers {
        let home = producer % config.threads;
        let link_id = |other: usize| LinkId((producer * config.threads + other) as u64);
        // Consumers are evenly distributed among the threads.
        let consumers: Vec<_> = (0..config.consumers)
            .filter(|consumer| (consumer + producer) % config.threads == index)
            .collect();
        let producer_id = if home == index {
            let id = format!("s{producer}");
            let mut client = tester.connect_to_server(&id);
            // Those of different senders are not synchronized.
            let start = Duration::from_secs(1) / FPS / config.producers as u32 * producer as u32;

            tester.produce(&id, "goog-remb");

            for (other, inbox) in all_inboxes.iter().enumerate() {
                if other != index {
                    let link = format!("l{producer}-{other}");

                    tester.create_link(&link, link_id(other), inbox);
                    tester.consume_for_link(&link, &format!("p{id}"));
                }
            }

            senders.push(Sender {
                producer,
                socket: client.udp_socket(),
                packets: media(&mut client, start, frames, config.pattern),
            });

            format!("p{id}")
        } else {
            let link = format!("l{producer}");

            tester.create_link(&link, link_id(index), &all_inboxes[home]);
            tester.produce_from_link(&link);

            format!("p{link}")
        };

        for consumer in consumers {
            let id = format!("r{producer}-{consumer}");
            let client = tester.connect_to_server(&id);

            tester.consume(&id, &producer_id, RtpParametersType::Simple, "goog-remb");
            sinks.push(Sink::new(client.udp_socket(), producer));
        }
    }

    let packets_received = |tester: &mut Tester| {
        (0..config.producers)
            .filter(|producer| producer % config.threads == index)
            .map(|producer| {
                let stats = tester.transport_stats(&format!("s{producer}"));

                stats.packets_received as usize
            })
            .sum::<usize>()
    };
    // The ones needed to connect do not count.
    let received = packets_received(&mut tester);

    // Those of the tests are expensive.
    settings::set_configuration(&[]).unwrap();
    ready.send(Ready { senders, sinks }).unwrap();
    start.wait();

    let mut events = Events::with_capacity(EVENTS_CAPACITY);
    let cpu = thread_cpu();
    let mut busy = Duration::ZERO;

    while !is_done.load(Relaxed) {
        const MAX_TIMEOUT: Duration = Duration::from_millis(50);

        let timeout = tester
            .worker
            .poll_timeout()
            .map_or(MAX_TIMEOUT, |timeout| timeout.min(MAX_TIMEOUT));
        let _ = tester.poll.poll(&mut events, Some(timeout));
        let start = Instant::now();

        tester.worker.handle_timeout();

        for event in &events {
            if event.token() == LINKS_TOKEN {
                tester.worker.handle_links();
            } else {
                tester.worker.handle_net_event(event);
            }
        }

        busy += start.elapsed();
    }

    let [user, system] = thread_cpu();

    assert_eq!(tester.worker.shared.links.dropped(), 0);

    let received = packets_received(&mut tester) - received;

    ThreadOutcome {
        cpu: user + system - cpu[0] - cpu[1],
        busy,
        received,
    }
}

fn run(config: Config) {
    let start = Barrier::new(config.threads + 1);
    let is_done = AtomicBool::new(false);
    let (inbox_sender, inbox_receiver) = mpsc::channel();
    let (ready_sender, ready_receiver) = mpsc::channel();

    thread::scope(|scope| {
        let (threads, all_inboxes): (Vec<_>, Vec<_>) = (0..config.threads)
            .map(|index| {
                let (sender, receiver) = mpsc::channel();
                let (inbox_sender, ready_sender) = (inbox_sender.clone(), ready_sender.clone());
                let (start, is_done) = (&start, &is_done);
                let thread = scope.spawn(move || {
                    run_thread(
                        index,
                        config,
                        &inbox_sender,
                        &receiver,
                        &ready_sender,
                        start,
                        is_done,
                    )
                });

                (thread, sender)
            })
            .unzip();
        let mut inboxes: Vec<_> = (0..config.threads)
            .map(|_| inbox_receiver.recv().unwrap())
            .collect();

        inboxes.sort_by_key(|(index, _)| *index);

        for sender in all_inboxes {
            let inboxes = inboxes.iter().map(|(_, inbox)| Arc::clone(inbox)).collect();

            sender.send(inboxes).unwrap();
        }

        let (mut senders, mut sinks) = (Vec::new(), Vec::new());

        for _ in 0..config.threads {
            let ready = ready_receiver.recv().unwrap();

            senders.extend(ready.senders);
            sinks.extend(ready.sinks);
        }

        senders.sort_by_key(|sender| sender.producer);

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

        thread::sleep(Duration::from_millis(300));
        is_done.store(true, Relaxed);

        let outcomes: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        let percent = |time: Duration| time.as_secs_f64() / config.duration.as_secs_f64() * 100.0;
        let cpu: Vec<_> = outcomes.iter().map(|it| percent(it.cpu)).collect();
        let busy = outcomes
            .iter()
            .map(|it| percent(it.busy))
            .fold(0.0, f64::max);
        let received_by_worker: usize = outcomes.iter().map(|it| it.received).sum();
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
        let total: f64 = cpu.iter().sum();

        println!(
            "threads:{} {:?} gso:{} cpu total:{total:.0}% busiest:{:.0}% (wall:{busy:.0}%) cpu/packet:{:.2}us \
             lost:{:.1}% (before the Worker:{:.1}%) latency p50:{:?}us p99:{:?}us",
            config.threads,
            config.pattern,
            config.udp_gso,
            cpu.iter().copied().fold(0.0, f64::max),
            total / 100.0 * config.duration.as_secs_f64() * 1e6 / received as f64,
            (expected - received) as f64 / expected as f64 * 100.0,
            (packets.len() - received_by_worker) as f64 / packets.len() as f64 * 100.0,
            latency(50),
            latency(99),
        );
    });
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
