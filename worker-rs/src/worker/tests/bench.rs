//! Benchmarks, which are ignored unless asked for. See the README.

use super::media::{key_frame, RemoteKind};
use super::*;
use rtc::rtp::types::RtpParametersType;

const PACKETS: usize = 20_000;
/// Packets waiting in the socket each time that the Worker reads it.
const BURST: usize = 8;
const PACKETS_PER_FRAME: usize = 10;
const TIMESTAMPS_PER_FRAME: usize = 3000;

/// Time taken by the Worker to forward the video of a WebRtcTransport to others, per packet sent.
#[test]
#[ignore = "benchmark"]
fn bench_forward_rtp() {
    for (consumers, payload_len, enable_bwe) in [
        (50, 1100, false),
        (50, 1100, true),
        (50, 100, false),
        (1, 1100, false),
    ] {
        let time = forward_rtp(consumers, payload_len, enable_bwe);

        println!(
            "consumers:{consumers}, payload:{payload_len}, bwe:{enable_bwe} => {} ns/packet",
            time.as_nanos() / (PACKETS * consumers) as u128
        );
    }
}

fn forward_rtp(consumers: usize, payload_len: usize, enable_bwe: bool) -> Duration {
    let options = || rtc::TransportOptions {
        enable_bwe,
        ..Default::default()
    };
    let feedback = if enable_bwe {
        "transport-cc"
    } else {
        "goog-remb"
    };
    let (mut tester, mut sender) =
        Tester::with_remote(RemoteKind::WebRtc(Protocol::Udp), options());

    tester.produce("t", feedback);

    // They do not read what they receive, so that is dropped by the operating system.
    let receivers: Vec<_> = (0..consumers)
        .map(|index| {
            let id = format!("r{index}");
            let remote = tester.connect_web_rtc(&id, Protocol::Udp, Box::new(options()));

            tester.consume(&id, "pt", RtpParametersType::Simple, feedback);

            (id, remote)
        })
        .collect();

    // Logs would be measured otherwise.
    settings::apply(settings::Settings::default()).unwrap();

    let packets: Vec<_> = (0..PACKETS)
        .map(|index| {
            let mut packet = key_frame(index as u16, payload_len);

            packet.set_timestamp((index / PACKETS_PER_FRAME * TIMESTAMPS_PER_FRAME) as u32);
            sender.srtp().protect_rtp(packet.data())
        })
        .collect();
    let mut events = Events::with_capacity(EVENTS_CAPACITY);
    let mut time = Duration::ZERO;

    for burst in packets.chunks(BURST) {
        for packet in burst {
            sender.send(packet);
        }

        let start = Instant::now();

        tester.poll.poll(&mut events, Some(Duration::ZERO)).unwrap();
        tester.worker.handle_timeout();

        for event in &events {
            tester.worker.handle_net_event(event);
        }

        tester.worker.shared.net.flush();
        time += start.elapsed();
        tester.received.borrow_mut().clear();
    }

    // Otherwise the result would be meaningless.
    for (id, _) in &receivers {
        let sent = tester.transport_stats(id).rtp_bytes_sent as usize;

        assert!(sent >= PACKETS * payload_len, "packets were not forwarded");
    }

    time
}

/// Time taken to encrypt a RTP packet.
#[test]
#[ignore = "benchmark"]
fn bench_encrypt_rtp() {
    const COUNT: u32 = 300_000;

    for suite in [
        SrtpCryptoSuite::AeadAes256Gcm,
        SrtpCryptoSuite::AeadAes128Gcm,
        SrtpCryptoSuite::AesCm128HmacSha180,
        SrtpCryptoSuite::AesCm128HmacSha132,
    ] {
        let (key_len, salt_len) = suite.master_lens();
        let mut session = SrtpSession::new(suite, &vec![7; key_len + salt_len]).unwrap();

        for payload_len in [100, 1100] {
            let mut packet = key_frame(0, payload_len);
            let len = packet.len();
            let mut buffer = vec![0; len + session.rtp_trailer_len()];
            let start = Instant::now();

            for index in 0..COUNT {
                packet.set_sequence_number(index as u16);
                buffer[..len].copy_from_slice(packet.data());
                session.encrypt_rtp(&mut buffer, len).unwrap();
            }

            println!(
                "{suite:?}, payload:{payload_len} => {} ns/packet",
                (start.elapsed() / COUNT).as_nanos()
            );
        }
    }
}
