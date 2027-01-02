//! Benchmarks, which are ignored unless asked for. See the README.

use super::bwe::received_packet;
use super::media::{key_frame, RemoteKind};
use super::web_rtc::{individual, Client};
use super::*;
use crate::rtc::bwe::receiver_transport_congestion_controller::ReceiverTransportCongestionController;
use crate::rtc::dtls::DtlsRole;
use crate::rtc::ecn::Ecn;
use dimpl::{NamedGroup, ProtocolVersion};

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
    let options = || TransportOptions {
        enable_bwe,
        ..Default::default()
    };
    let feedback = if enable_bwe {
        "transport-cc"
    } else {
        "goog-remb"
    };
    let (mut tester, mut sender) =
        Tester::with_remote(RemoteKind::WebRtc(TransportProtocol::Udp), options());

    tester.produce("t", feedback);

    // They do not read what they receive, so that is dropped by the operating system.
    let receivers: Vec<_> = (0..consumers)
        .map(|index| {
            let id = format!("r{index}");
            let remote = tester.connect_web_rtc(&id, TransportProtocol::Udp, options());

            tester.consume(&id, "pt", ConsumerType::Simple, feedback);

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

        time += start.elapsed();
        tester.received.try_iter().for_each(drop);
    }

    // Otherwise the result would be meaningless.
    for (id, _) in &receivers {
        let sent = tester.transport_stats(id).rtp_bytes_sent as usize;

        assert!(sent >= PACKETS * payload_len, "packets were not forwarded");
    }

    time
}

/// Same as above but in real time and with receivers that send transport feedback, so packets are paced.
/// Otherwise they never are, even if the available bitrate is estimated.
#[test]
#[ignore = "benchmark"]
fn bench_forward_paced_rtp() {
    for consumers in [100, 300] {
        let time = forward_paced_rtp(consumers);

        println!("consumers:{consumers} => {} ns/packet", time.as_nanos());
    }
}

/// Returns the time per packet sent, including the probes.
fn forward_paced_rtp(consumers: usize) -> Duration {
    const PAYLOAD_LEN: usize = 1100;
    /// The bitrate is about 2 Mbps.
    const PACKETS_PER_FRAME: usize = 8;
    const FRAME_INTERVAL: Duration = Duration::from_micros(33_333);
    /// Time that the estimator needs to settle.
    const WARM_UP: Duration = Duration::from_secs(2);
    const DURATION: Duration = Duration::from_secs(8);
    const FEEDBACK: &str = "transport-cc";

    let options = || TransportOptions {
        enable_bwe: true,
        initial_available_outgoing_bitrate: Some(5_000_000),
        ..Default::default()
    };
    let (mut tester, mut sender) =
        Tester::with_remote(RemoteKind::WebRtc(TransportProtocol::Udp), options());

    tester.produce("t", FEEDBACK);

    let mut receivers: Vec<_> = (0..consumers)
        .map(|index| {
            let id = format!("r{index}");
            let remote = tester.connect_web_rtc(&id, TransportProtocol::Udp, options());

            tester.consume(&id, "pt", ConsumerType::Simple, FEEDBACK);

            (remote, ReceiverTransportCongestionController::new(1200, 1))
        })
        .collect();

    // Logs would be measured otherwise.
    settings::apply(settings::Settings::default()).unwrap();

    let mut events = Events::with_capacity(EVENTS_CAPACITY);
    let mut time = Duration::ZERO;
    let (mut frames, mut seq, mut received) = (0, 0, 0);
    let start = Instant::now();

    while start.elapsed() < WARM_UP + DURATION {
        let is_warm = start.elapsed() >= WARM_UP;

        if start.elapsed() >= FRAME_INTERVAL * frames {
            for _ in 0..PACKETS_PER_FRAME {
                let mut packet = key_frame(seq, PAYLOAD_LEN);

                packet.set_timestamp(frames * TIMESTAMPS_PER_FRAME as u32);
                sender.send_rtp(&packet);
                seq = seq.wrapping_add(1);
            }

            frames += 1;
        }

        for (remote, feedback) in &mut receivers {
            remote.process();

            let now_us = tester.worker.shared.clock.now_us();

            for packet in mem::take(&mut remote.srtp().rtp) {
                let packet = received_packet(&packet, Ecn::NotEct, true);

                feedback.receive_rtp_packet(&packet, now_us, now_us);
                received += usize::from(is_warm);
            }

            if feedback
                .next_timeout()
                .is_some_and(|timeout| timeout <= now_us)
            {
                feedback.handle_timeout(now_us);
            }

            while let Some(packet) = feedback.poll_event() {
                remote.send_rtcp(packet);
            }
        }

        let max_timeout = Duration::from_millis(1);
        let timeout = tester
            .worker
            .poll_timeout()
            .map_or(max_timeout, |timeout| timeout.min(max_timeout));

        tester.poll.poll(&mut events, Some(timeout)).unwrap();

        let start = Instant::now();

        tester.worker.handle_timeout();

        for event in &events {
            tester.worker.handle_net_event(event);
        }

        if is_warm {
            time += start.elapsed();
        }

        tester.received.try_iter().for_each(drop);
    }

    // Otherwise the result would be meaningless.
    let media =
        DURATION.as_micros() / FRAME_INTERVAL.as_micros() * (PACKETS_PER_FRAME * consumers) as u128;

    assert!(
        received as u128 >= media * 9 / 10,
        "packets were not forwarded"
    );

    time / received as u32
}

/// Time that the Worker is unable to do anything else, such as forwarding packets, when many
/// clients start or finish the DTLS handshake at the same time.
#[test]
#[ignore = "benchmark"]
fn bench_simultaneous_dtls_handshakes() {
    const ROUNDS: usize = 15;

    for clients in [1, 10, 50, 100] {
        for (name, groups) in [
            ("x25519", &[NamedGroup::X25519][..]),
            ("mlkem", &[NamedGroup::X25519MLKEM768, NamedGroup::X25519]),
        ] {
            let mut times: Vec<_> = (0..ROUNDS)
                .map(|_| connect_at_once(clients, groups))
                .collect();
            let [start, finish] = [0, 1].map(|index| {
                times.sort_unstable_by_key(|times| times[index]);
                times[ROUNDS / 2][index].as_micros()
            });

            println!("clients:{clients}, {name} => start: {start} us, finish: {finish} us");
        }
    }
}

/// Duration of the iterations of the event loop in which the ClientHello and the last flight of all
/// clients are processed.
fn connect_at_once(count: usize, groups: &[NamedGroup]) -> [Duration; 2] {
    let mut tester = Tester::with_dtls_context(DtlsContext::generate_with_groups(groups));
    let mut client_context = DtlsContext::generate_with_groups(groups);

    // As browsers do, send the key share of the first group.
    client_context.only_version = Some(ProtocolVersion::DTLS1_3);

    let client_context = Rc::new(client_context);
    let mut clients: Vec<_> = (0..count)
        .map(|index| {
            let id = format!("t{index}");
            let dump =
                tester.create_web_rtc(&id, individual(vec![listen_info(TransportProtocol::Udp)]));
            let mut client = Client::with_dtls_context(
                &dump,
                TransportProtocol::Udp,
                Rc::clone(&client_context),
            );
            let fingerprint = client.dtls.local_certificate().fingerprint.clone();

            tester
                .connect(&id, DtlsRole::Client, vec![fingerprint])
                .unwrap();
            client.bind();
            client
        })
        .collect();

    tester.run_for_a_while();
    // Logs would be measured otherwise.
    settings::apply(settings::Settings::default()).unwrap();

    for client in &mut clients {
        client.dtls.run(DtlsRole::Client, client.now_us);
    }

    let mut events = Events::with_capacity(EVENTS_CAPACITY);
    let times = [(); 2].map(|()| {
        clients.iter_mut().for_each(Client::process);

        let start = Instant::now();

        tester.poll.poll(&mut events, Some(Duration::ZERO)).unwrap();
        tester.worker.handle_timeout();

        for event in &events {
            tester.worker.handle_net_event(event);
        }

        start.elapsed()
    });

    // Otherwise the result would be meaningless.
    tester.read_channel();

    for index in 0..count {
        let dump = tester.web_rtc_dump(&format!("t{index}"));

        assert_eq!(dump.dtls_state, types::DtlsState::Connected);
    }

    times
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
