//! Benchmarks, which are ignored unless asked for. See the README.

use super::*;
use crate::settings;
use std::thread;

const CLASSICAL: &[NamedGroup] = &[NamedGroup::X25519];
const POST_QUANTUM: &[NamedGroup] = &POST_QUANTUM_GROUPS;
/// DTLS 1.3 clients send the key share of their first group, as browsers do. The others, as the
/// Worker is, start with a classical one and wait for the server to ask for the post-quantum one.
const DTLS13: Option<ProtocolVersion> = Some(ProtocolVersion::DTLS1_3);

/// Name, version and groups of the client, and groups of the server.
type Scenario = (
    &'static str,
    Option<ProtocolVersion>,
    &'static [NamedGroup],
    &'static [NamedGroup],
);

const SCENARIOS: [Scenario; 5] = [
    ("browser => worker, x25519", DTLS13, CLASSICAL, CLASSICAL),
    (
        "browser => worker, mlkem",
        DTLS13,
        POST_QUANTUM,
        POST_QUANTUM,
    ),
    ("worker => remote, x25519", None, CLASSICAL, CLASSICAL),
    ("worker => remote, mlkem", None, POST_QUANTUM, POST_QUANTUM),
    (
        "worker => remote, mlkem unsupported",
        None,
        POST_QUANTUM,
        CLASSICAL,
    ),
];

fn contexts((_, version, client, server): Scenario) -> [Rc<DtlsContext>; 2] {
    let mut client = DtlsContext::generate_with_groups(client);

    client.only_version = version;

    [client, DtlsContext::generate_with_groups(server)].map(Rc::new)
}

fn timed<R>(time: &mut Duration, f: impl FnOnce() -> R) -> R {
    let start = Instant::now();
    let result = f();

    *time += start.elapsed();

    result
}

/// CPU time that each peer needs for a handshake, and what it sends.
#[test]
#[ignore = "benchmark"]
fn bench_dtls_handshake() {
    const COUNT: usize = 2000;

    // Logs would be measured otherwise.
    settings::apply(settings::Settings::default()).unwrap();

    let contexts = SCENARIOS.map(contexts);
    let mut times: [[Vec<Duration>; 2]; SCENARIOS.len()] = Default::default();
    let mut sent = [[(0, 0); 2]; SCENARIOS.len()];

    // Interleave them so that all are affected by the noise of the machine in the same way.
    for _ in 0..COUNT {
        for (index, [client, server]) in contexts.iter().enumerate() {
            let mut client = Peer::new(Rc::clone(client));
            let mut server = Peer::new(Rc::clone(server));
            let [mut client_time, mut server_time] = [Duration::ZERO; 2];

            client
                .transport
                .set_remote_fingerprint(server.fingerprint());
            server
                .transport
                .set_remote_fingerprint(client.fingerprint());
            timed(&mut server_time, || server.run(DtlsRole::Server));
            timed(&mut client_time, || client.run(DtlsRole::Client));

            while !client.to_send.is_empty() || !server.to_send.is_empty() {
                while let Some(datagram) = client.to_send.pop_front() {
                    timed(&mut server_time, || server.receive(&datagram));
                }

                while let Some(datagram) = server.to_send.pop_front() {
                    timed(&mut client_time, || client.receive(&datagram));
                }
            }

            assert_eq!((client.connected, server.connected), (1, 1));
            times[index][0].push(client_time);
            times[index][1].push(server_time);
            sent[index] = [&client, &server].map(|peer| (peer.sent, peer.sent_len));
        }
    }

    let median = |times: &mut Vec<Duration>| {
        times.sort_unstable();
        times[times.len() / 2].as_micros()
    };

    for (index, (name, ..)) in SCENARIOS.iter().enumerate() {
        println!("{name}");
        for (role, peer) in ["client", "server"].iter().enumerate() {
            let time = median(&mut times[index][role]);
            let (datagrams, len) = sent[index][role];

            println!(
                "    {peer}: {time} us, {} handshakes/s, sends {len} bytes in {datagrams} datagrams",
                1_000_000 / time
            );
        }
    }
}

/// Time to connect depending on the lost datagrams, with a round trip of 40 ms.
#[test]
#[ignore = "benchmark"]
fn bench_dtls_handshake_with_losses() {
    const COUNT: usize = 1500;
    const DURATION_US: i64 = 36_000_000;
    const LOSSES: [u32; 6] = [0, 1, 5, 10, 20, 30];

    // The ClientHello of browsers takes two datagrams even if the post-quantum key share is not
    // used by the server.
    let run = |scenario: Scenario, loss: u32, is_client_hello_split: bool| {
        let [client, server] = contexts(scenario);
        let mut times: Vec<_> = (0..COUNT)
            .filter_map(|_| {
                let (mut client, mut server) =
                    (Peer::new(Rc::clone(&client)), Peer::new(Rc::clone(&server)));
                let mut halves = [false; 2];

                start(&mut client, &mut server);

                let time_us = simulate(&mut client, &mut server, DURATION_US, |datagram| {
                    if is_client_hello_split && (datagram[0], datagram[13]) == (22, 1) {
                        for half in &mut halves {
                            *half |= random_index(100) >= loss;
                        }

                        halves != [true; 2]
                    } else {
                        random_index(100) < loss
                    }
                });

                (client.state() == DtlsState::Connected && server.state() == DtlsState::Connected)
                    .then_some(time_us / 1000)
            })
            .collect();

        times.sort_unstable();

        let connected = times.len();
        let percentile = |percent| times[(connected - 1) * percent / 100];

        format!(
            "    loss:{loss}% => connected: {:.1}%, average: {} ms, p50: {} ms, p95: {} ms, p99: {} ms",
            connected as f64 * 100.0 / COUNT as f64,
            times.iter().sum::<i64>() / connected as i64,
            percentile(50),
            percentile(95),
            percentile(99),
        )
    };
    let run = &run;

    settings::apply(settings::Settings::default()).unwrap();

    for (index, scenario) in SCENARIOS.into_iter().enumerate() {
        println!("{}", scenario.0);

        // Time is simulated, so they do not affect each other.
        thread::scope(|scope| {
            for thread in LOSSES.map(|loss| scope.spawn(move || run(scenario, loss, index == 0))) {
                println!("{}", thread.join().unwrap());
            }
        });
    }
}
