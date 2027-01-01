//! Benchmark of rooms whose participants join while there is media, with the whole Worker running by
//! itself. It tells how well Transports are distributed among threads.

use super::media::{feedback, key_frame, rtp_parameters, CONSUMER_SSRC, MAPPED_SSRC, PAYLOAD_TYPE};

use super::web_rtc::{options, server, Client};
use super::*;
use rtc::rtp::types::{
    MediaKind, RtpEncodingParameters, RtpHeaderExtensionUriType as Uri, RtpParametersType,
};
use std::collections::BTreeMap;
use std::fs;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::{SystemTime, UNIX_EPOCH};

const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 30);
/// 1 Mbps.
const PACKETS_PER_FRAME: u16 = 4;
const PAYLOAD_LEN: usize = 1030;
/// With all participants and cameras.
const HOLD: Duration = Duration::from_secs(5);

/// RTP timestamp of the current time. It is not modified by the Worker.
fn rtp_now(epoch: Duration) -> u32 {
    (epoch.as_nanos() * 90_000 / 1_000_000_000) as u32
}

fn epoch() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
}

struct Camera {
    socket: UdpSocket,
    srtp: SrtpPeer,
    seq: u16,
    next_frame_at: Instant,
}

// SAFETY: It is given to a single thread, and nothing of it is shared.
unsafe impl Send for Camera {}

impl Camera {
    fn send_frame(&mut self) {
        let timestamp = rtp_now(epoch());

        for index in 1..=PACKETS_PER_FRAME {
            self.seq += 1;

            let mut packet = key_frame(self.seq, PAYLOAD_LEN);

            packet.set_timestamp(timestamp);
            packet.set_marker(index == PACKETS_PER_FRAME);
            self.socket
                .send(&self.srtp.protect_rtp(packet.data()))
                .unwrap();
        }

        self.next_frame_at += FRAME_INTERVAL;
    }
}

fn run_cameras(new_cameras: &mpsc::Receiver<Camera>, is_done: &AtomicBool) {
    let mut cameras: Vec<Camera> = Vec::new();

    while !is_done.load(Relaxed) {
        cameras.extend(new_cameras.try_iter());

        let now = Instant::now();

        for camera in &mut cameras {
            if camera.next_frame_at <= now {
                camera.send_frame();
            }
        }

        thread::sleep(Duration::from_millis(1));
    }
}

/// What was received during a second.
#[derive(Default)]
struct Second {
    received: usize,
    lost: usize,
    latencies_ms: Vec<f32>,
}

struct Sink {
    socket: UdpSocket,
    /// Last sequence number of each stream.
    last_seqs: HashMap<u32, u16>,
}

impl Sink {
    fn new(socket: UdpSocket) -> Self {
        let enabled: libc::c_int = 1;

        socket2::SockRef::from(&socket)
            .set_recv_buffer_size(4 * 1024 * 1024)
            .unwrap();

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
            last_seqs: HashMap::new(),
        }
    }

    fn drain(&mut self, start: Duration, seconds: &mut BTreeMap<u64, Second>) {
        let mut buffer = [MaybeUninit::new(0_u8); 2048];
        // `cmsghdr` followed by a `timespec`, aligned as they need.
        let mut control = [MaybeUninit::new(0_u8); 32];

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

            // SAFETY: They were initialized above.
            let (header, control) = unsafe {
                (
                    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11].map(|i| buffer[i].assume_init()),
                    control.map(|byte| byte.assume_init()),
                )
            };
            let ssrc = u32::from_be_bytes(header[8..12].try_into().unwrap());

            // Neither RTCP, STUN nor the packets that probe the bandwidth.
            if len < 1000 || ssrc < CONSUMER_SSRC || !(ssrc - CONSUMER_SSRC).is_multiple_of(2) {
                continue;
            }

            let field = |at: usize| u64::from_ne_bytes(control[at..at + 8].try_into().unwrap());
            let received_at = Duration::new(field(16), field(24) as u32);
            let seq = u16::from_be_bytes(header[2..4].try_into().unwrap());
            let timestamp = u32::from_be_bytes(header[4..8].try_into().unwrap());
            let latency = rtp_now(received_at).wrapping_sub(timestamp) as i32;
            let second = seconds
                .entry(received_at.saturating_sub(start).as_secs())
                .or_default();

            second.received += 1;
            second.latencies_ms.push(latency as f32 / 90.0);

            if let Some(last_seq) = self.last_seqs.insert(ssrc, seq) {
                second.lost += usize::from(seq.wrapping_sub(last_seq).wrapping_sub(1));
            }
        }
    }
}

fn run_sinks(
    new_sinks: &mpsc::Receiver<Sink>,
    start: Duration,
    is_done: &AtomicBool,
) -> BTreeMap<u64, Second> {
    let mut sinks: Vec<Sink> = Vec::new();
    let mut seconds = BTreeMap::new();

    while !is_done.load(Relaxed) {
        sinks.extend(new_sinks.try_iter());

        for sink in &mut sinks {
            sink.drain(start, &mut seconds);
        }

        thread::sleep(Duration::from_millis(2));
    }

    seconds
}

/// Time used by each thread of the Worker, and the one in which it was waiting for a CPU.
fn thread_times() -> Vec<[Duration; 2]> {
    let mut times = BTreeMap::new();

    for task in fs::read_dir("/proc/self/task").unwrap() {
        let path = task.unwrap().path();
        let read = |name| fs::read_to_string(path.join(name)).unwrap_or_default();

        if let Some(index) = read("comm").trim().strip_prefix("mediasoup-") {
            let stat = read("schedstat");
            let mut fields = stat.split(' ').map(|it| it.parse().unwrap());

            times.insert(
                index.parse::<usize>().unwrap(),
                [(); 2].map(|()| Duration::from_nanos(fields.next().unwrap())),
            );
        }
    }

    times.into_values().collect()
}

/// Datagrams dropped by the kernel because nobody read them in time, by local port.
fn dropped(ports: &[u16]) -> Vec<usize> {
    let sockets = fs::read_to_string("/proc/net/udp").unwrap();

    ports
        .iter()
        .map(|port| {
            sockets
                .lines()
                .filter(|line| line.contains(&format!(":{port:04X} 00000000:0000")))
                .map(|line| line.rsplit(' ').find(|it| !it.is_empty()).unwrap())
                .map(|drops| drops.parse::<usize>().unwrap())
                .sum()
        })
        .collect()
}

/// Time of all CPUs since the machine started: total, idle and the one that the hypervisor gave to
/// others.
fn machine_times() -> [f64; 3] {
    let stat = fs::read_to_string("/proc/stat").unwrap();
    let times: Vec<f64> = stat
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .skip(1)
        .map(|it| it.parse().unwrap())
        .collect();

    // The other ones are included in the first ones.
    [times[..8].iter().sum(), times[3], times[7]]
}

fn percentile(values: &mut [f32], percent: usize) -> f32 {
    values.sort_unstable_by(f32::total_cmp);
    values
        .get(values.len() * percent / 100)
        .copied()
        .unwrap_or(f32::NAN)
}

/// A room and who joins it. It has a Router in each Worker, all of them with the same id and piped with
/// the others, unless it is in a single Worker.
struct Room {
    router: String,
    workers: Vec<usize>,
    participants: usize,
    /// Ids of the receiving Transports.
    receivers: Vec<String>,
    /// Ids of the Producers.
    producers: Vec<String>,
}

struct Bench {
    testers: Vec<Tester>,
    cameras: mpsc::Sender<Camera>,
    sinks: mpsc::Sender<Sink>,
    /// Those of the server in each thread, of all Workers.
    ports: Vec<u16>,
    transports: Vec<usize>,
    consumers: Vec<usize>,
    /// Connected cameras not sending yet.
    pending_cameras: HashMap<String, Client>,
    /// Worker and thread of each Transport.
    locations: HashMap<String, (usize, usize)>,
    num_pipe_consumers: u32,
    request_times: Vec<f32>,
}

impl Bench {
    fn request(&mut self, worker: usize, handler_id: &str, request: Request) -> Option<Response> {
        let start = Instant::now();
        let response = self.testers[worker].ok(handler_id, request);

        self.request_times
            .push(start.elapsed().as_secs_f32() * 1000.0);
        response
    }

    fn connect(&mut self, worker: usize, router: &str, id: &str) -> Client {
        let mut options = options(server("server"));

        // NOTE: Clients just send a Binding Request when they connect.
        options.ice_consent_timeout = 0;

        let response = self.request(
            worker,
            router,
            Request::RouterCreateWebRtcTransport(Box::new(
                rtc::RouterCreateWebRtcTransportRequest {
                    transport_id: id.to_owned(),
                    options: Box::new(options),
                },
            )),
        );
        let Some(Response::WebRtcTransportDump(dump)) = response else {
            panic!("not a dump");
        };
        let port = dump.ice_candidates[0].port;
        let thread = self.ports.iter().position(|it| *it == port).unwrap();
        let mut client = Client::new(&dump, Protocol::Udp);

        self.transports[thread] += 1;
        self.locations.insert(id.to_owned(), (worker, thread));
        self.testers[worker].connect_client(id, &mut client);
        client
    }

    fn consume(&mut self, transport: &str, producer: &str, index: usize) {
        let ssrc = CONSUMER_SSRC + index as u32 * 2;
        let mut rtp_parameters = rtp_parameters(ssrc, "goog-remb");

        // NOTE: Otherwise those of RTX would be the ones of other Consumers.
        rtp_parameters.encodings[0].rtx.as_mut().unwrap().ssrc = 1_000_000 + ssrc;

        let (worker, thread) = self.locations[transport];

        self.consumers[thread] += 1;
        self.request(
            worker,
            transport,
            Request::TransportConsume(Box::new(rtc::TransportConsumeRequest {
                consumer_id: format!("{transport}<{producer}"),
                producer_id: producer.to_owned(),
                kind: MediaKind::Video,
                rtp_parameters,
                consumable_rtp_encodings: vec![RtpEncodingParameters {
                    ssrc: Some(MAPPED_SSRC),
                    ..Default::default()
                }],
                ..Default::default()
            })),
        );
    }

    /// `name` is unique in the Worker. As clients do, there is a Transport to send and other to receive.
    fn join(&mut self, room: &mut Room, name: &str, can_send: bool) {
        let worker = room.workers[room.participants % room.workers.len()];

        room.participants += 1;

        if can_send {
            let id = format!("s{name}");
            let client = self.connect(worker, &room.router, &id);

            self.pending_cameras.insert(name.to_owned(), client);
        }

        let id = format!("r{name}");
        let client = self.connect(worker, &room.router, &id);

        self.sinks.send(Sink::new(client.udp_socket())).unwrap();

        for (index, producer) in room.producers.iter().enumerate() {
            self.consume(&id, producer, index);
        }

        room.receivers.push(id);
    }

    fn enable_camera(&mut self, room: &mut Room, name: &str) {
        let transport = format!("s{name}");
        let producer = format!("p{transport}");
        let own_receiver = format!("r{name}");
        let client = self.pending_cameras.remove(name).unwrap();

        let (worker, _) = self.locations[&transport];

        self.testers[worker].produce(&transport, "goog-remb");

        for other in room.workers.iter().filter(|it| **it != worker) {
            self.pipe(&room.router, &producer, worker, *other);
        }

        for receiver in &room.receivers {
            if *receiver != own_receiver {
                self.consume(receiver, &producer, room.producers.len());
            }
        }

        room.producers.push(producer);
        self.cameras
            .send(Camera {
                socket: client.udp_socket(),
                srtp: client.srtp.unwrap(),
                seq: 0,
                next_frame_at: Instant::now(),
            })
            .unwrap();
    }

    /// In all Workers.
    fn create_room(&mut self, router: &str) -> Room {
        self.create_room_in(router, (0..self.testers.len()).collect())
    }

    fn create_room_in(&mut self, router: &str, workers: Vec<usize>) -> Room {
        for worker in &workers {
            self.testers[*worker].create_router(router);
        }

        // As `router.pipeToRouter()` does, there is a pair for each two Routers.
        for (index, first) in workers.iter().enumerate() {
            for second in &workers[index + 1..] {
                let ends = [(*first, *second), (*second, *first)];
                let ports = ends.map(|(worker, other)| self.create_pipe(router, worker, other));

                for ((worker, other), port) in ends.into_iter().zip([ports[1], ports[0]]) {
                    self.request(
                        worker,
                        &pipe_id(router, other),
                        Request::PipeTransportConnect(Box::new(rtc::PipeTransportConnectRequest {
                            ip: "127.0.0.1".to_owned(),
                            port: Some(port),
                            srtp_parameters: None,
                        })),
                    );
                }
            }
        }

        Room {
            router: router.to_owned(),
            workers,
            participants: 0,
            receivers: Vec::new(),
            producers: Vec::new(),
        }
    }

    /// Returns its port.
    fn create_pipe(&mut self, router: &str, worker: usize, other: usize) -> u16 {
        let response = self.request(
            worker,
            router,
            Request::RouterCreatePipeTransport(Box::new(rtc::RouterCreatePipeTransportRequest {
                transport_id: pipe_id(router, other),
                options: Box::new(rtc::PipeTransportOptions {
                    base: Box::default(),
                    listen_info: Box::new(listen()),
                    enable_rtx: false,
                    enable_srtp: false,
                }),
            })),
        );
        let Some(Response::PipeTransportDump(dump)) = response else {
            panic!("not a dump");
        };

        dump.tuple.local_port
    }

    /// Creates a Producer with the same id in other Worker.
    fn pipe(&mut self, router: &str, producer: &str, worker: usize, other: usize) {
        self.num_pipe_consumers += 1;

        // As `ortc.getPipeConsumerRtpParameters()` does without RTX.
        let ssrc = 2_000_000 + self.num_pipe_consumers;
        let mut rtp_parameters = rtp_parameters(ssrc, "");

        rtp_parameters.codecs.truncate(1);
        rtp_parameters.codecs[0].rtcp_feedback =
            Some(vec![feedback("nack", "pli"), feedback("ccm", "fir")]);
        rtp_parameters.encodings[0].rtx = None;
        rtp_parameters
            .header_extensions
            .retain(|it| !matches!(it.uri, Uri::Mid | Uri::AbsSendTime | Uri::TransportWideCc01));

        let codec = rtc::ProducerRtpCodecMapping {
            payload_type: PAYLOAD_TYPE,
            mapped_payload_type: PAYLOAD_TYPE,
        };
        let encoding = rtc::ProducerRtpEncodingMapping {
            ssrc: Some(ssrc),
            mapped_ssrc: MAPPED_SSRC,
            ..Default::default()
        };

        self.request(
            worker,
            &pipe_id(router, other),
            Request::TransportConsume(Box::new(rtc::TransportConsumeRequest {
                consumer_id: format!("{router}|{other}<{producer}"),
                producer_id: producer.to_owned(),
                kind: MediaKind::Video,
                rtp_parameters: rtp_parameters.clone(),
                type_: RtpParametersType::Pipe,
                consumable_rtp_encodings: vec![RtpEncodingParameters {
                    ssrc: Some(MAPPED_SSRC),
                    ..Default::default()
                }],
                ..Default::default()
            })),
        );
        self.request(
            other,
            &pipe_id(router, worker),
            Request::TransportProduce(Box::new(rtc::TransportProduceRequest {
                producer_id: producer.to_owned(),
                kind: MediaKind::Video,
                rtp_parameters,
                rtp_mapping: Box::new(rtc::ProducerRtpMapping {
                    codecs: vec![codec],
                    encodings: vec![encoding],
                }),
                ..Default::default()
            })),
        );
    }
}

/// The one that goes to other Worker.
fn pipe_id(router: &str, other: usize) -> String {
    format!("{router}|{other}")
}

/// With `RECV_BUFFER`, or the one of the system.
fn listen() -> ListenInfo {
    let recv_buffer_size = std::env::var("RECV_BUFFER").map_or(0, |size| size.parse().unwrap());

    ListenInfo {
        recv_buffer_size,
        ..listen_info(Protocol::Udp)
    }
}

#[derive(Debug, Clone, Copy)]
enum Scenario {
    /// Participants join one by one with their cameras enabled.
    Gradual,
    /// All of them join at once with their cameras disabled, and then they enable them.
    Rush,
    /// A few speakers and many viewers.
    Webinar,
    /// Many small rooms.
    Small,
}

impl Scenario {
    fn run(self, bench: &mut Bench, participants: usize) {
        let mut next_at = Instant::now();
        let mut pace = |interval_ms| {
            next_at = (next_at + Duration::from_millis(interval_ms)).max(Instant::now());
            thread::sleep(next_at - Instant::now());
        };

        match self {
            Self::Gradual => {
                let mut room = bench.create_room("a");

                for name in (0..participants).map(|i| i.to_string()) {
                    bench.join(&mut room, &name, true);
                    bench.enable_camera(&mut room, &name);
                    pace(300);
                }
            }
            Self::Rush => {
                let mut room = bench.create_room("a");

                for name in (0..participants).map(|i| i.to_string()) {
                    bench.join(&mut room, &name, true);
                    pace(50);
                }

                for name in (0..participants).map(|i| i.to_string()) {
                    bench.enable_camera(&mut room, &name);
                    pace(100);
                }
            }
            Self::Webinar => {
                const SPEAKERS: usize = 6;

                let mut room = bench.create_room("a");

                for name in (0..SPEAKERS).map(|i| i.to_string()) {
                    bench.join(&mut room, &name, true);
                    bench.enable_camera(&mut room, &name);
                }

                for name in (SPEAKERS..participants * 6).map(|i| i.to_string()) {
                    bench.join(&mut room, &name, false);
                    pace(40);
                }
            }
            Self::Small => {
                const SIZE: usize = 5;

                let mut rooms: Vec<_> = (0..participants * 2 / SIZE)
                    .map(|i| bench.create_room_in(&format!("a{i}"), vec![i % bench.testers.len()]))
                    .collect();

                for i in 0..SIZE {
                    for (j, room) in rooms.iter_mut().enumerate() {
                        let name = format!("{j}-{i}");

                        bench.join(room, &name, true);
                        bench.enable_camera(room, &name);
                        pace(80);
                    }
                }
            }
        }
    }
}

/// Runs a Worker by itself. `index` is the one of its first thread.
pub(super) fn start_worker(
    index: usize,
    num_threads: usize,
    limits: Option<Limits>,
) -> (Tester, thread::JoinHandle<()>) {
    let mut tester = Tester::with_options(false, 1, false);
    let (ours, theirs) = StdUnixStream::pair().unwrap();

    ours.set_nonblocking(true).unwrap();
    theirs.set_nonblocking(true).unwrap();

    let worker = thread::Builder::new()
        .name(format!("mediasoup-{index}"))
        .spawn(move || {
            let args = [String::new()];
            let file = |stream| File::from(OwnedFd::from(stream));
            let consumer = ConsumerSocket::from_pipe(file(theirs.try_clone().unwrap()));
            let channel = Rc::new(ChannelSocket::from_pipe(file(theirs)));
            let placement = limits.map_or_else(
                || Placement::RoundRobin(AtomicUsize::new(0)),
                Placement::Load,
            );

            logger::set_channel(Some(Rc::clone(&channel)));
            settings::set_configuration(&args).unwrap();
            run_threads(&args, &channel, consumer, false, num_threads, placement).unwrap();
        })
        .unwrap();

    tester.channel = ours;
    tester.is_remote = true;
    tester.create_server(vec![listen()]);

    (tester, worker)
}

fn run(
    scenario: Scenario,
    participants: usize,
    num_workers: usize,
    num_threads: usize,
    limits: Option<Limits>,
) {
    // NOTE: Otherwise some of their threads would have the same name.
    assert!(num_workers == 1 || num_threads == 1);

    let (mut testers, workers): (Vec<_>, Vec<_>) = (0..num_workers)
        .map(|index| start_worker(index, num_threads, limits))
        .unzip();
    let ports: Vec<_> = testers
        .iter_mut()
        .flat_map(|tester| tester.server_dump().udp_sockets)
        .map(|socket| socket.port)
        .collect();
    let is_done = AtomicBool::new(false);
    let (cameras, new_cameras) = mpsc::channel();
    let (sinks, new_sinks) = mpsc::channel();
    let start = epoch();
    let mut bench = Bench {
        testers,
        cameras,
        sinks,
        transports: vec![0; num_workers * num_threads],
        consumers: vec![0; num_workers * num_threads],
        ports,
        pending_cameras: HashMap::new(),
        locations: HashMap::new(),
        num_pipe_consumers: 0,
        request_times: Vec::new(),
    };

    thread::scope(|scope| {
        let is_done = &is_done;

        scope.spawn(move || run_cameras(&new_cameras, is_done));

        let sinks = scope.spawn(move || run_sinks(&new_sinks, start, is_done));

        scenario.run(&mut bench, participants);

        let joined_at = (epoch() - start).as_secs() + 1;
        let times = thread_times();
        let machine_before = machine_times();

        thread::sleep(HOLD);

        let busy = |index: usize| -> Vec<_> {
            thread_times()
                .iter()
                .zip(&times)
                .map(|(after, before)| {
                    let time: Duration = (0..=index).map(|i| after[i] - before[i]).sum();

                    (time.as_secs_f64() / HOLD.as_secs_f64() * 100.0).round()
                })
                .collect()
        };
        let (cpu, busy) = (busy(0), busy(1));
        let machine_after = machine_times();
        let [total, idle, stolen] = [0, 1, 2].map(|i| machine_after[i] - machine_before[i]);
        let dropped = dropped(&bench.ports);

        is_done.store(true, Relaxed);

        let mut seconds = sinks.join().unwrap();
        let loss = |seconds: &[&Second]| {
            let lost: usize = seconds.iter().map(|it| it.lost).sum();
            let received: usize = seconds.iter().map(|it| it.received).sum();

            lost as f64 / (lost + received).max(1) as f64 * 100.0
        };
        let worst = seconds
            .values()
            .map(|second| loss(&[second]))
            .fold(0.0, f64::max);
        let (joining, holding): (Vec<_>, Vec<_>) =
            seconds.iter().partition(|(second, _)| **second < joined_at);
        let values = |it: Vec<(_, &'_ Second)>| -> f64 {
            loss(&it.into_iter().map(|(_, second)| second).collect::<Vec<_>>())
        };
        let (joining, holding) = (values(joining), values(holding));
        // Just the whole seconds. It tells whether media is really arriving.
        let whole_seconds = HOLD.as_secs() - 1;
        let received: usize = seconds
            .range(joined_at..joined_at + whole_seconds)
            .map(|(_, second)| second.received)
            .sum();
        let expected = bench.consumers.iter().sum::<usize>() as f64
            * f64::from(PACKETS_PER_FRAME)
            * whole_seconds as f64
            / FRAME_INTERVAL.as_secs_f64();
        let mut latencies: Vec<_> = seconds
            .range_mut(joined_at..)
            .flat_map(|(_, second)| mem::take(&mut second.latencies_ms))
            .collect();

        println!(
            "{scenario:?} participants:{participants} limits:{} workers:{num_workers} threads:{num_threads} joined:{joined_at}s | \
             transports:{:?} consumers:{:?} | cpu:{cpu:?}={:.0} busy:{busy:?} | \
             lost joining:{joining:.2}% holding:{holding:.2}% (received {:.0}%) worst second:{worst:.2}% \
             drops at server:{dropped:?} | \
             latency p50:{:.1} p99:{:.1}ms | request p50:{:.1} p99:{:.1} max:{:.1}ms | \
             machine idle:{:.0}% stolen:{:.0}%",
            limits.map_or("round robin".to_owned(), |it| {
                format!("{}%/{}", it.load_percent, it.router_transports)
            }),
            bench.transports,
            bench.consumers,
            cpu.iter().sum::<f64>(),
            received as f64 / expected * 100.0,
            percentile(&mut latencies, 50),
            percentile(&mut latencies, 99),
            percentile(&mut bench.request_times, 50),
            percentile(&mut bench.request_times, 99),
            bench.request_times.iter().copied().fold(0.0, f32::max),
            idle / total * 100.0,
            stolen / total * 100.0,
        );
    });

    for (tester, worker) in bench.testers.iter_mut().zip(workers) {
        tester.notify("", Notification::WorkerClose(Box::default()));
        worker.join().unwrap();
    }
}

/// `WORKERS` are those among which rooms are piped, which needs `THREADS=1`.
///
/// `LIMITS` are the load and the Transports, or `rr` to give each Transport to the next thread.
#[test]
#[ignore = "benchmark"]
fn rooms_benchmark() {
    let env = |name, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
    let participants = env("PARTICIPANTS", "40").parse().unwrap();

    for scenario in env("SCENARIOS", "gradual,rush,webinar,small").split(',') {
        let scenario = match scenario {
            "gradual" => Scenario::Gradual,
            "rush" => Scenario::Rush,
            "webinar" => Scenario::Webinar,
            "small" => Scenario::Small,
            _ => panic!("unknown scenario"),
        };

        for limits in env("LIMITS", "50/20").split(',') {
            let limits = limits.split_once('/').map(|(load, transports)| Limits {
                load_percent: load.parse().unwrap(),
                router_transports: transports.parse().unwrap(),
            });

            run(
                scenario,
                participants,
                env("WORKERS", "1").parse().unwrap(),
                env("THREADS", "4").parse().unwrap(),
                limits,
            );
        }
    }
}
