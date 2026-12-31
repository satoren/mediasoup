//! Benchmark of UDP GSO in a whole Worker, see the README.
//!
//! The Worker runs in the thread of the test, whose CPU time is what is measured. Other threads send
//! media as a browser does and receive what is sent by the Worker.

use super::media::{key_frame, PRODUCER_SSRC};
use super::web_rtc::{individual, server, Client};
use super::*;
use rtc::rtp::types::RtpParametersType;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::thread;

pub(super) const FPS: u32 = 30;
/// 2.5 Mbps.
pub(super) const PACKETS_PER_FRAME: usize = 10;
const PAYLOAD_LEN: usize = 1030;

#[derive(Debug, Clone, Copy)]
pub(super) enum Pattern {
    /// Packets of a frame evenly distributed until the next one.
    Spread,
    /// 4 packets each 5 ms.
    Paced,
    /// The whole frame at once.
    Frame,
}

impl Pattern {
    fn offset(self, index: usize) -> Duration {
        match self {
            Self::Spread => Duration::from_secs(1) / FPS / PACKETS_PER_FRAME as u32 * index as u32,
            Self::Paced => Duration::from_millis(5) * (index / 4) as u32,
            Self::Frame => Duration::ZERO,
        }
    }
}

struct Outcome {
    /// User and system time.
    cpu_per_packet_us: [f64; 2],
    cpu_percent: f64,
    received: usize,
    expected: usize,
    /// Of the handling of each event, which is how much a datagram can be held.
    event_us: [u128; 2],
}

/// User and system time.
pub(super) fn thread_cpu() -> [Duration; 2] {
    // SAFETY: All zeros is a valid `rusage`.
    let mut usage = unsafe { mem::zeroed::<libc::rusage>() };

    // SAFETY: `usage` is valid to be written.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) },
        0
    );

    [usage.ru_utime, usage.ru_stime]
        .map(|time| Duration::new(time.tv_sec as u64, time.tv_usec as u32 * 1000))
}

/// Protected packets of a sender and when to send them.
pub(super) fn media(
    client: &mut Client,
    start: Duration,
    frames: usize,
    pattern: Pattern,
) -> Vec<(Duration, Vec<u8>)> {
    let srtp = client.srtp.as_mut().unwrap();
    let mut packets = Vec::new();

    for frame in 0..frames {
        for index in 0..PACKETS_PER_FRAME {
            let seq = (frame * PACKETS_PER_FRAME + index + 1) as u16;
            // As libwebrtc does, the last ones have the remainder of the division.
            let len = PAYLOAD_LEN + usize::from(index >= PACKETS_PER_FRAME / 2);
            let mut packet = key_frame(seq, len);

            assert_eq!(packet.ssrc(), PRODUCER_SSRC);
            packet.set_timestamp(frame as u32 * 90_000 / FPS);
            packet.set_marker(index == PACKETS_PER_FRAME - 1);
            packets.push((
                start + Duration::from_secs(1) / FPS * frame as u32 + pattern.offset(index),
                srtp.protect_rtp(packet.data()),
            ));
        }
    }

    packets
}

fn run(
    udp_gso: bool,
    use_server: bool,
    producers: usize,
    consumers: usize,
    pattern: Pattern,
    duration: Duration,
) -> Outcome {
    let mut tester = Tester::with_udp_gso(udp_gso);

    if use_server {
        tester.create_server(vec![listen_info(Protocol::Udp)]);
    }

    let connect = |id: &str, tester: &mut Tester| {
        let dump = tester.create_web_rtc(
            id,
            if use_server {
                server("server")
            } else {
                individual(vec![listen_info(Protocol::Udp)])
            },
        );
        let mut client = Client::new(&dump, Protocol::Udp);

        tester.connect_client(id, &mut client);
        client
    };
    let frames = (duration.as_secs_f64() * f64::from(FPS)) as usize;
    let mut packets = Vec::new();
    let mut sinks = Vec::new();

    for producer in 0..producers {
        let id = format!("s{producer}");
        let mut client = connect(&id, &mut tester);

        // Those of different senders are not synchronized.
        let start = Duration::from_secs(1) / FPS / producers as u32 * producer as u32;

        tester.produce(&id, "goog-remb");

        for consumer in 0..consumers {
            let consumer_id = format!("r{producer}-{consumer}");
            let client = connect(&consumer_id, &mut tester);

            tester.consume(
                &consumer_id,
                &format!("p{id}"),
                RtpParametersType::Simple,
                "goog-remb",
            );
            sinks.push(client.udp_socket());
        }

        let socket = Arc::new(client.udp_socket());

        packets.extend(
            media(&mut client, start, frames, pattern)
                .into_iter()
                .map(|(at, data)| (at, Arc::clone(&socket), data)),
        );
    }

    packets.sort_by_key(|(at, ..)| *at);
    // Those of the tests are expensive.
    settings::set_configuration(&[]).unwrap();

    let expected = packets.len() * consumers;
    let is_done = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let receiver = {
        let (is_done, received) = (Arc::clone(&is_done), Arc::clone(&received));

        thread::spawn(move || {
            let mut buffer = [0; 2048];

            while !is_done.load(Relaxed) {
                for sink in &sinks {
                    while let Ok(len) = sink.recv(&mut buffer) {
                        // Neither RTCP nor STUN.
                        received.fetch_add(usize::from(len > 1000), Relaxed);
                    }
                }

                thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let sender = {
        let is_done = Arc::clone(&is_done);

        thread::spawn(move || {
            let start = Instant::now();

            for (at, socket, data) in packets {
                if let Some(remaining) = at.checked_sub(start.elapsed()) {
                    thread::sleep(remaining);
                }

                socket.send(&data).unwrap();
            }

            thread::sleep(Duration::from_millis(300));
            is_done.store(true, Relaxed);
        })
    };
    let mut events = Events::with_capacity(EVENTS_CAPACITY);
    let mut event_times = Vec::new();
    let cpu = thread_cpu();

    while !is_done.load(Relaxed) {
        let timeout = tester
            .worker
            .poll_timeout()
            .map_or(Duration::from_millis(50), |timeout| {
                timeout.min(Duration::from_millis(50))
            });

        let _ = tester.poll.poll(&mut events, Some(timeout));

        tester.worker.handle_timeout();

        for event in &events {
            let start = Instant::now();

            tester.worker.handle_net_event(event);
            event_times.push(start.elapsed().as_micros());
        }
    }

    let [user, system] = thread_cpu();
    let cpu = [user - cpu[0], system - cpu[1]];

    sender.join().unwrap();
    receiver.join().unwrap();
    // The ones with just a STUN packet and so on do not matter.
    event_times.sort_unstable();

    let received = received.load(Relaxed);

    Outcome {
        cpu_per_packet_us: cpu.map(|time| time.as_secs_f64() * 1e6 / received as f64),
        cpu_percent: (cpu[0] + cpu[1]).as_secs_f64() / duration.as_secs_f64() * 100.0,
        received,
        expected,
        event_us: [50, 99].map(|percent| event_times[event_times.len() * percent / 100]),
    }
}

#[test]
#[ignore = "benchmark"]
fn udp_gso_benchmark() {
    let env = |name, default: usize| {
        std::env::var(name).map_or(default, |value: String| value.parse().unwrap())
    };
    let (producers, consumers) = (env("PRODUCERS", 4), env("CONSUMERS", 50));
    let use_server = env("SERVER", 1) != 0;

    println!("producers:{producers}, consumers of each:{consumers}, WebRtcServer:{use_server}");

    for pattern in [Pattern::Spread, Pattern::Paced, Pattern::Frame] {
        if std::env::var("PATTERN").is_ok_and(|name| name != format!("{pattern:?}")) {
            continue;
        }

        for _ in 0..env("ROUNDS", 2) {
            for udp_gso in [false, true] {
                let outcome = run(
                    udp_gso,
                    use_server,
                    producers,
                    consumers,
                    pattern,
                    Duration::from_secs(2),
                );

                println!(
                    "{pattern:?} gso:{udp_gso} cpu/packet:{:.2}us (user:{:.2}us system:{:.2}us) cpu:{:.0}% received:{}/{} event p50:{}us p99:{}us",
                    outcome.cpu_per_packet_us.iter().sum::<f64>(),
                    outcome.cpu_per_packet_us[0],
                    outcome.cpu_per_packet_us[1],
                    outcome.cpu_percent,
                    outcome.received,
                    outcome.expected,
                    outcome.event_us[0],
                    outcome.event_us[1],
                );
            }
        }
    }
}
