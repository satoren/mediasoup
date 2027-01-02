//! Bitrate estimated by a Transport and how Consumers adapt to it.

use super::*;
use crate::rtc::bwe::sender_transport_congestion_controller::{
    OutgoingRtpPacket, SenderTransportCongestionController,
};
use std::collections::HashMap;

/// SSRC and payload length of streams of about 100 and 500 kbps.
const STREAMS: [(u32, usize); 2] = [(SSRC, 238), (SSRC + 10, 1238)];

/// Producer of 2 simulcast streams and a Transport called 'plain' that estimates the bitrate.
struct Simulcast {
    tester: Tester,
    /// Number of packets sent if no stream had ever stopped.
    sent: u16,
    /// Last one of each stream.
    seqs: HashMap<u32, u16>,
}

impl Simulcast {
    fn new(initial_bitrate: u64) -> Self {
        let mut tester = Tester::new();

        tester.produce(produce_request("video/VP8", encodings(2)));
        tester.create_plain_transport(
            ("127.0.0.1", 9),
            TransportOptions {
                initial_available_outgoing_bitrate: Some(initial_bitrate),
                ..Default::default()
            },
        );

        let mut this = Self {
            tester,
            sent: 0,
            seqs: HashMap::new(),
        };

        this.send(2500, true);
        this
    }

    fn send(&mut self, duration_ms: i64, is_key_frame: bool) {
        self.send_streams(&STREAMS, duration_ms, is_key_frame);
    }

    /// Time passes even if there are no streams.
    fn send_streams(&mut self, streams: &[(u32, usize)], duration_ms: i64, is_key_frame: bool) {
        for index in 0..duration_ms / 20 {
            self.sent += 1;

            for &(ssrc, len) in streams {
                let mut payload = vec![0; len];

                payload[..4].copy_from_slice(&vp8(is_key_frame && index == 0));

                let seq = self.seqs.entry(ssrc).or_default();

                *seq += 1;

                let mut packet = packet(ssrc, *seq, &payload);

                packet.set_timestamp(u32::from(self.sent) * 1800);

                if index == 0 {
                    self.tester.receive_rtcp(
                        "send",
                        sender_report(
                            ssrc,
                            1_000_000 + i64::from(self.sent) * 20,
                            packet.timestamp(),
                        ),
                    );
                }

                self.tester.receive(&packet);
            }

            self.tester.advance(20);
        }
    }

    fn consume(&mut self, id: &str, ssrc: u32) {
        self.consume_with_feedback(id, ssrc, "goog-remb");
    }

    fn consume_with_feedback(&mut self, id: &str, ssrc: u32, feedback: &str) {
        let mut request = consume_request("video/VP8", 2);

        request.consumer_id = id.to_owned();
        request.rtp_parameters.encodings[0].ssrc = Some(ssrc);
        request.rtp_parameters.encodings[0].rtx = Some(RtpEncodingParametersRtx { ssrc: ssrc + 1 });
        request.rtp_parameters.codecs[0]
            .rtcp_feedback
            .push(RtcpFeedback {
                r#type: feedback.to_owned(),
                parameter: None,
            });
        self.tester
            .request("plain", Body::TransportConsume(Box::new(request)))
            .unwrap();
    }

    fn receive_remb(&mut self, bitrate: i64) {
        self.tester.receive_rtcp(
            "plain",
            rtcp::Remb {
                sender_ssrc: 0,
                media_ssrc: 0,
                bitrate,
                ssrcs: vec![CONSUMER_SSRC],
            },
        );
    }

    /// As if the link could not deliver more than that.
    fn limit_estimate(&mut self, bitrate: i64) {
        let key = self.tester.transport("plain");

        self.tester.router.transports[key]
            .bwe
            .sender
            .as_mut()
            .unwrap()
            .controller
            .set_bitrate_limits(0, bitrate, self.tester.now_us);
    }

    /// Changes of layers while the streams are sent for a while.
    fn layers(&mut self) -> Vec<String> {
        for _ in 0..2 {
            self.send(500, true);
        }

        self.tester
            .events()
            .into_iter()
            .filter(|event| event.contains("layers"))
            .collect()
    }
}

#[test]
fn layers_depend_on_the_available_bitrate() {
    let mut simulcast = Simulcast::new(200_000);

    simulcast.consume("consumer", CONSUMER_SSRC);
    assert_eq!(simulcast.layers(), ["consumer layers 0:0"]);

    // More than enough.
    simulcast
        .tester
        .request(
            "plain",
            Body::TransportSetMinOutgoingBitrate(BitrateRequest { bitrate: 2_000_000 }),
        )
        .unwrap();
    assert_eq!(simulcast.layers(), ["consumer layers 1:0"]);

    // The remote side cannot receive that much.
    simulcast
        .tester
        .request(
            "plain",
            Body::TransportSetMinOutgoingBitrate(BitrateRequest { bitrate: 0 }),
        )
        .unwrap();
    simulcast.receive_remb(200_000);
    assert_eq!(simulcast.layers(), ["consumer layers 0:0"]);
    // Neither this.
    simulcast.receive_remb(50_000);
    assert_eq!(simulcast.layers(), ["consumer layers none"]);
}

#[test]
fn layers_that_almost_fit_are_sent_just_for_a_while() {
    let mut simulcast = Simulcast::new(200_000);

    simulcast.consume("consumer", CONSUMER_SSRC);
    assert_eq!(simulcast.layers(), ["consumer layers 0:0"]);
    simulcast.limit_estimate(80_000);

    for _ in 0..7 {
        assert!(simulcast.layers().is_empty());
    }

    assert_eq!(simulcast.layers(), ["consumer layers none"]);
}

/// They stop what is kept even if the available bitrate remains the same.
#[test]
fn limits_are_never_exceeded() {
    for is_remb in [true, false] {
        let mut simulcast = Simulcast::new(200_000);

        simulcast.consume("consumer", CONSUMER_SSRC);
        assert_eq!(simulcast.layers(), ["consumer layers 0:0"]);
        simulcast.limit_estimate(70_000);
        assert!(simulcast.layers().is_empty());

        if is_remb {
            simulcast.receive_remb(80_000);
        } else {
            simulcast
                .tester
                .request(
                    "plain",
                    Body::TransportSetMaxOutgoingBitrate(BitrateRequest { bitrate: 80_000 }),
                )
                .unwrap();
        }

        assert_eq!(
            simulcast.layers(),
            ["consumer layers none"],
            "REMB: {is_remb}"
        );
    }
}

/// Otherwise what one takes in excess would be taken from others.
#[test]
fn nobody_is_stopped_because_of_the_one_that_is_kept() {
    let mut simulcast = Simulcast::new(2_000_000);

    for (id, ssrc, spatial_layer) in [
        ("kept", CONSUMER_SSRC, 0),
        ("switching", CONSUMER_SSRC + 10, 1),
    ] {
        simulcast.consume(id, ssrc);
        simulcast
            .tester
            .request(
                id,
                Body::ConsumerSetPreferredLayers(ConsumerLayers {
                    spatial_layer,
                    temporal_layer: None,
                }),
            )
            .unwrap();
    }

    simulcast.layers();
    // There is no key frame to switch to the lowest layer.
    simulcast.limit_estimate(180_000);
    simulcast.send(500, false);

    let key = simulcast.tester.transport("plain");
    let Tester { router, now_us, .. } = &mut simulcast.tester;
    let transport = &router.transports[key];
    let overhead = transport.packet_overhead();
    let switching = *transport
        .consumers
        .iter()
        .find(|key| router.consumers[**key].id() == "switching")
        .unwrap();

    assert!(transport.bwe.allocator.is_kept("kept"));

    // They take about 100 and 500 kbps.
    for (link_bitrate, is_kept, is_switching) in [
        (700_000, true, true),
        (560_000, false, true),
        (400_000, false, false),
    ] {
        router.transports[key].bitrate_distribution_needed = false;
        router.stop_layers_that_do_not_fit(key, link_bitrate, *now_us);
        assert_eq!(
            router.transports[key].bitrate_distribution_needed, !is_kept,
            "{link_bitrate}"
        );

        let consumer = &router.consumers[switching];
        let bitrate =
            consumer.bitrate_until_switch(&router.producers[consumer.producer], overhead, *now_us);

        assert_eq!(bitrate.is_some(), is_switching, "{link_bitrate}");
    }

    assert!(simulcast.layers().contains(&"kept layers none".to_owned()));
}

/// NOTE: The available bitrate does not change, which would also make the Consumer choose its layers.
#[test]
fn streams_are_used_soon_after_they_start_again() {
    for remaining in [&STREAMS[..1], &[]] {
        // What was measured before is not known anymore after 2.5 seconds, and the Sender Reports are too
        // old after 10.
        for stopped_ms in [1000, 2000, 4000, 9000, 20_000] {
            let mut simulcast = Simulcast::new(2_000_000);

            simulcast.consume("consumer", CONSUMER_SSRC);

            let mut layers = simulcast.layers();

            simulcast.send_streams(remaining, stopped_ms, false);
            layers.extend(simulcast.layers());
            assert_eq!(
                layers.last().unwrap(),
                "consumer layers 1:0",
                "{} {stopped_ms}: {layers:?}",
                remaining.len()
            );
        }
    }
}

#[test]
fn consumers_share_the_available_bitrate() {
    // Enough for a stream of each kind, even with the margin that is needed to go up, but not for two
    // of the highest one.
    let mut simulcast = Simulcast::new(900_000);

    simulcast.consume("a", 7000);
    simulcast.consume("b", 7010);
    simulcast.layers();

    let set_priority = |simulcast: &mut Simulcast, id: &str, priority| {
        simulcast
            .tester
            .request(
                id,
                Body::ConsumerSetPriority(ConsumerSetPriorityRequest { priority }),
            )
            .unwrap();
    };

    set_priority(&mut simulcast, "a", 100);
    simulcast.layers();
    set_priority(&mut simulcast, "a", 1);
    set_priority(&mut simulcast, "b", 100);

    let layers = simulcast.layers();

    assert!(layers.contains(&"a layers 0:0".to_owned()), "{layers:?}");
    assert!(layers.contains(&"b layers 1:0".to_owned()), "{layers:?}");

    // What a paused Consumer does not need is for the others.
    simulcast.tester.request("b", Body::ConsumerPause).unwrap();
    assert_eq!(simulcast.layers(), ["b layers none", "a layers 1:0"]);

    // Same if it is closed.
    simulcast.tester.request("b", Body::ConsumerResume).unwrap();
    simulcast.layers();
    simulcast
        .tester
        .request(
            "plain",
            Body::TransportCloseConsumer(ConsumerIdRequest {
                consumer_id: "b".to_owned(),
            }),
        )
        .unwrap();
    assert_eq!(simulcast.layers(), ["a layers 1:0"]);
    assert_eq!(simulcast.tester.entity("b"), None);
    assert_eq!(
        simulcast.tester.request_error(
            "plain",
            Body::TransportCloseConsumer(ConsumerIdRequest {
                consumer_id: "b".to_owned(),
            }),
        ),
        "Consumer not found [method:transport.closeConsumer]"
    );
}

#[test]
fn transports_that_lose_the_connection() {
    let mut simulcast = Simulcast::new(2_000_000);

    simulcast.consume("consumer", CONSUMER_SSRC);
    assert_eq!(simulcast.layers(), ["consumer layers 1:0"]);

    let transport = simulcast.tester.transport("plain");
    let now_us = simulcast.tester.now_us;

    // NOTE: Only WebRtcTransports do it, but this is about their Consumers.
    simulcast
        .tester
        .router
        .transport_connected_changed(transport, false, now_us);
    assert_eq!(simulcast.tester.events(), ["consumer layers none"]);
    simulcast.tester.request_key_frame();
    simulcast.send(100, true);
    assert_eq!(simulcast.tester.media_events(), NOTHING);
    simulcast
        .tester
        .router
        .transport_connected_changed(transport, true, simulcast.tester.now_us);
    simulcast.tester.router.settle(simulcast.tester.now_us);

    let events = simulcast.tester.media_events();

    assert!(
        events.iter().any(|event| event.contains("rtcp PLI")),
        "{events:?}"
    );
    assert_eq!(simulcast.layers(), ["consumer layers 1:0"]);
}

/// Of the media streams and also of the RTX ones.
#[test]
fn losses_lower_the_available_bitrate() {
    let available_bitrate = |lossy_ssrc: Option<u32>| {
        let mut simulcast = Simulcast::new(2_000_000);
        let mut expected_packets = HashMap::<u32, i32>::new();

        simulcast.consume("consumer", CONSUMER_SSRC);
        simulcast
            .tester
            .request(
                "consumer",
                Body::ConsumerEnableTraceEvent(EnableTraceEventRequest {
                    events: vec![ConsumerTraceEventType::Rtp],
                }),
            )
            .unwrap();

        for _ in 0..10 {
            simulcast.send(500, true);

            let tester = &mut simulcast.tester;
            let mut traced = tester.take().traced_seqs;
            let (_, last_seq) = *traced.last().unwrap();

            tester.receive_rtcp(
                "plain",
                rtcp::Nack {
                    sender_ssrc: 0,
                    media_ssrc: CONSUMER_SSRC,
                    items: vec![rtcp::NackItem {
                        packet_id: last_seq - 16,
                        lost_packet_bitmask: u16::MAX,
                    }],
                },
            );
            tester.advance(100);
            traced.extend(tester.take().traced_seqs);

            for (ssrc, _) in &traced {
                *expected_packets.entry(*ssrc).or_default() += 1;
            }

            // Half of the packets are lost.
            if let Some((ssrc, seq)) = traced
                .into_iter()
                .rfind(|(ssrc, _)| Some(*ssrc) == lossy_ssrc)
            {
                tester.receive_rtcp(
                    "plain",
                    rtcp::ReceiverReport {
                        ssrc: 1,
                        report_blocks: vec![rtcp::ReportBlock {
                            ssrc,
                            fraction_lost: 0,
                            total_lost: expected_packets[&ssrc] / 2,
                            extended_highest_seq: seq.into(),
                            jitter: 0,
                            last_sender_report: 0,
                            delay_since_last_sender_report: 0,
                        }],
                    },
                );
            }
        }

        match &simulcast.tester.stats("plain")[0] {
            Stats::Transport(stats) => stats.available_outgoing_bitrate.unwrap(),
            stats => panic!("{stats:?}"),
        }
    };
    let without_loss = available_bitrate(None);

    for ssrc in [CONSUMER_SSRC, CONSUMER_RTX_SSRC] {
        let with_loss = available_bitrate(Some(ssrc));

        assert!(
            with_loss < without_loss * 9 / 10,
            "{ssrc}: {with_loss} {without_loss}"
        );
    }
}

/// Bitrate of the retransmissions if packets of the layer of 500 kbps are requested all the time, while
/// SCTP packets take `sctp_bitrate`.
fn retransmission_bitrate(available_bitrate: u64, feedback: &str, sctp_bitrate: i64) -> i64 {
    // Later the available bitrate goes down, since there is no transport feedback.
    const DURATION_MS: i64 = 2000;
    const INTERVAL_MS: i64 = 200;
    const SCTP_PACKET_LEN: usize = 1000;

    let mut simulcast = Simulcast::new(available_bitrate);

    simulcast.consume_with_feedback("consumer", CONSUMER_SSRC, feedback);
    simulcast.layers();
    simulcast
        .tester
        .request(
            "consumer",
            Body::ConsumerEnableTraceEvent(EnableTraceEventRequest {
                events: vec![ConsumerTraceEventType::Rtp],
            }),
        )
        .unwrap();
    // So that the last packets are known.
    simulcast.send(1000, false);

    let mut last_seq = simulcast.tester.take().traced_seqs.last().unwrap().1;
    let mut num_retransmitted = 0;

    for _ in 0..DURATION_MS / INTERVAL_MS {
        let tester = &mut simulcast.tester;
        let key = tester.transport("plain");

        for _ in 0..sctp_bitrate * INTERVAL_MS / 1000 / (SCTP_PACKET_LEN as i64 * 8) {
            tester.router.transports[key].send_sctp(&[0; SCTP_PACKET_LEN], tester.now_us);
        }

        tester.receive_rtcp(
            "plain",
            rtcp::Nack {
                sender_ssrc: 0,
                media_ssrc: CONSUMER_SSRC,
                items: (0..3)
                    .map(|index| rtcp::NackItem {
                        packet_id: last_seq - 16 - index * 17,
                        lost_packet_bitmask: u16::MAX,
                    })
                    .collect(),
            },
        );
        simulcast.send(INTERVAL_MS, false);

        for (ssrc, seq) in simulcast.tester.take().traced_seqs {
            if ssrc == CONSUMER_RTX_SSRC {
                num_retransmitted += 1;
            } else {
                last_seq = seq;
            }
        }
    }

    num_retransmitted * 1250 * 8 * 1000 / DURATION_MS
}

/// Otherwise they may keep a link full by themselves, since what is lost is requested again.
#[test]
fn retransmissions_fit_in_the_available_bitrate() {
    let bitrate = retransmission_bitrate(700_000, "transport-cc", 0);

    assert!((50_000..=400_000).contains(&bitrate), "{bitrate}");

    // Everything else is taken into account.
    let without_sctp = retransmission_bitrate(2_000_000, "transport-cc", 0);
    let with_sctp = retransmission_bitrate(2_000_000, "transport-cc", 1_000_000);

    assert!(without_sctp > 1_000_000, "{without_sctp}");
    assert!(
        (100_000..=600_000).contains(&with_sctp),
        "{without_sctp} {with_sctp}"
    );
}

/// The available bitrate may be well below the real one.
#[test]
fn retransmissions_are_not_limited_without_transport_feedback() {
    for feedback in ["goog-remb", "nack"] {
        let bitrate = retransmission_bitrate(700_000, feedback, 0);

        assert!(bitrate > 1_000_000, "{feedback}: {bitrate}");
    }
}

/// As the available bitrate does.
#[test]
fn headers_of_the_network_count_as_sent() {
    let mut simulcast = Simulcast::new(1_000_000);

    simulcast.consume_with_feedback("consumer", CONSUMER_SSRC, "transport-cc");

    let tester = &mut simulcast.tester;
    let key = tester.transport("plain");
    let before = tester.router.transports[key]
        .retransmission_limiter(MediaKind::Video, tester.now_us)
        .unwrap()
        .spare_bits();

    tester.router.transports[key].send_sctp(&[0; 100], tester.now_us);

    let transport = &mut tester.router.transports[key];
    let limiter = transport
        .retransmission_limiter(MediaKind::Video, tester.now_us)
        .unwrap();
    let after = limiter.spare_bits();

    // Those of IPv4 and UDP.
    assert_eq!(before - after, 128 * 8);
    assert!(limiter.try_retransmit(100));
    assert_eq!(after - limiter.spare_bits(), 128 * 8);
}

/// Whoever measures it, it is the one of the Transport.
#[test]
fn round_trip_time() {
    let mut simulcast = Simulcast::new(1_000_000);
    let mut request = produce_request("video/VP8", vec![encoding(3000)]);

    request.producer_id = "other".to_owned();
    request.rtp_parameters.codecs[0]
        .rtcp_feedback
        .push(RtcpFeedback {
            r#type: "transport-cc".to_owned(),
            parameter: None,
        });
    simulcast
        .tester
        .request("plain", Body::TransportProduce(Box::new(request)))
        .unwrap();
    simulcast.consume("consumer", CONSUMER_SSRC);

    let tester = &mut simulcast.tester;
    let own_ssrc = tester.router.transports[tester.transport("plain")]
        .media
        .rtcp_ssrc;
    let validate = |tester: &mut Tester, rtt_ms: i64, packet: &dyn Fn(u32) -> rtcp::Packet| {
        // Previous measurements are forgotten.
        tester.advance(3000);

        let sent_at_us = tester.now_us - rtt_ms * 1000;
        let ntp = Ntp::from_time_us(sent_at_us + tester.shared.clock.ntp_offset_us());

        tester.receive_rtcp("plain", packet(ntp.to_compact()));

        match &tester.stats("plain")[0] {
            Stats::Transport(stats) => {
                let rtt = stats.round_trip_time.unwrap() * 1000.0;

                assert!((rtt - rtt_ms as f64).abs() <= 1.0, "{rtt} {rtt_ms}");
            }
            stats => panic!("{stats:?}"),
        }
    };

    for (ssrc, rtt_ms) in [(CONSUMER_SSRC, 40), (BWE_PROBE_RTP_SSRC, 80)] {
        validate(tester, rtt_ms, &|last_sender_report| {
            rtcp::ReceiverReport {
                ssrc: 1,
                report_blocks: vec![rtcp::ReportBlock {
                    ssrc,
                    fraction_lost: 0,
                    total_lost: 0,
                    extended_highest_seq: 0,
                    jitter: 0,
                    last_sender_report,
                    delay_since_last_sender_report: 0,
                }],
            }
            .into()
        });
    }

    validate(tester, 120, &|last_receiver_report| {
        rtcp::Xr {
            ssrc: 1,
            reports: vec![rtcp::ExtendedReport::Dlrr(vec![rtcp::DlrrSubBlock {
                ssrc: own_ssrc,
                last_receiver_report,
                delay_since_last_receiver_report: 0,
            }])],
        }
        .into()
    });
}

/// If the media starts a while after the Consumer is created, the available bitrate may not change
/// between that and the first periodic probe.
#[test]
fn desired_bitrate_is_up_to_date_when_probing() {
    const BITRATE: u64 = 100_000_000;

    let mut tester = Tester::new();
    let mut request = consume_request("video/VP8", 1);

    tester.produce(produce_request("video/VP8", encodings(1)));
    tester.create_plain_transport(
        ("127.0.0.1", 9),
        TransportOptions {
            initial_available_outgoing_bitrate: Some(BITRATE),
            // So that the estimate does not change.
            max_outgoing_bitrate: Some(BITRATE),
            ..Default::default()
        },
    );
    request.rtp_parameters.codecs[0]
        .rtcp_feedback
        .push(RtcpFeedback {
            r#type: "transport-cc".to_owned(),
            parameter: None,
        });
    tester
        .request("plain", Body::TransportConsume(Box::new(request)))
        .unwrap();
    tester
        .request(
            "consumer",
            Body::ConsumerEnableTraceEvent(EnableTraceEventRequest {
                events: vec![ConsumerTraceEventType::Rtp],
            }),
        )
        .unwrap();

    let start_us = tester.now_us;
    let report = |tester: &mut Tester, wide_seq| {
        let mut builder = rtcp::TransportWideCcBuilder::new(1200, true);
        let received_at_us = tester.now_us - start_us + 1_000_000;

        builder.set_base(wide_seq, received_at_us);
        assert!(builder.add_received_packet(wide_seq, received_at_us));
        tester.receive_rtcp("plain", builder.build());
    };
    let bwe = |tester: &Tester| {
        let bwe = &tester.router.transports[tester.transport("plain")].bwe;

        (
            bwe.sender.as_ref().unwrap().controller.available_bitrate(),
            bwe.outgoing_desired_bitrate,
        )
    };
    let probation_bytes = |tester: &mut Tester| match &tester.stats("plain")[0] {
        Stats::Transport(stats) => stats.probation_rtp_bytes_sent,
        stats => panic!("{stats:?}"),
    };

    // The initial probes, and then nothing.
    tester.advance(100);
    report(&mut tester, 0);
    tester.advance(1500);
    assert_eq!(bwe(&tester), (BITRATE as i64, 0));

    let initial_bytes = probation_bytes(&mut tester);
    let mut burst_bytes = 0;

    // About 500 kbps.
    for seq in 1..300 {
        let mut payload = [0; 1238];

        payload[..4].copy_from_slice(&vp8(seq == 1));

        let mut packet = packet(SSRC, seq, &payload);

        packet.set_timestamp(u32::from(seq) * 1800);
        tester.receive(&packet);

        for wide_seq in tester.take().traced_wide_seqs {
            report(&mut tester, wide_seq);
        }

        tester.advance(20);
        burst_bytes = probation_bytes(&mut tester) - initial_bytes;

        if burst_bytes > 0 {
            break;
        }
    }

    // Otherwise this does not test anything.
    assert_eq!(bwe(&tester).0, BITRATE as i64);
    assert!((400_000..700_000).contains(&bwe(&tester).1));
    // It lasts 15 ms at twice the desired bitrate, rather than at the available one.
    assert!((1..10_000).contains(&burst_bytes), "{burst_bytes}");
}

/// Otherwise the available bitrate is not measured, so it may be well below the real one.
#[test]
fn video_is_paced_only_while_there_is_feedback() {
    const BURST: usize = 20;

    let mut tester = Tester::new();
    let mut request = consume_request("video/VP8", 1);
    let mut seq = 0;

    tester.produce(produce_request("video/VP8", encodings(1)));
    tester.create_plain_transport(
        ("127.0.0.1", 9),
        TransportOptions {
            // The bursts take about 2 Mbps, and the video would be stopped if they did not fit.
            initial_available_outgoing_bitrate: Some(3_000_000),
            max_outgoing_bitrate: Some(3_000_000),
            ..Default::default()
        },
    );
    request.rtp_parameters.codecs[0]
        .rtcp_feedback
        .push(RtcpFeedback {
            r#type: "transport-cc".to_owned(),
            parameter: None,
        });
    tester
        .request("plain", Body::TransportConsume(Box::new(request)))
        .unwrap();
    tester
        .request(
            "consumer",
            Body::ConsumerEnableTraceEvent(EnableTraceEventRequest {
                events: vec![ConsumerTraceEventType::Rtp],
            }),
        )
        .unwrap();

    // Returns the transport-wide sequence numbers of those sent right away.
    let mut burst = |tester: &mut Tester| {
        tester.take();

        for _ in 0..BURST {
            let mut payload = [0; 1238];

            seq += 1;
            payload[..4].copy_from_slice(&vp8(seq == 1));

            let mut packet = packet(SSRC, seq, &payload);

            packet.set_timestamp(u32::from(seq) * 1800);
            tester.receive(&packet);
        }

        tester.take().traced_wide_seqs
    };

    // It was negotiated, but there is none.
    let wide_seqs = burst(&mut tester);

    assert_eq!(wide_seqs.len(), BURST);
    tester.advance(100);

    let mut builder = rtcp::TransportWideCcBuilder::new(1200, true);

    builder.set_base(wide_seqs[0], 1_000_000);
    assert!(builder.add_received_packet(wide_seqs[0], 1_000_000));
    tester.receive_rtcp("plain", builder.build());

    let sent = burst(&mut tester).len();

    assert!(sent < BURST / 4, "{sent}");
    tester.advance(500);
    assert_eq!(tester.take().traced_wide_seqs.len(), BURST - sent);

    // It stops while packets are waiting, and more of them come all the time.
    for _ in 0..25 {
        burst(&mut tester);
        tester.advance(100);
    }

    assert_eq!(burst(&mut tester).len(), BURST);
}

/// Video without layers of about 500 kbps, and a Transport called 'plain' that estimates the bitrate.
struct SingleStream {
    tester: Tester,
    seq: u16,
    /// First one that the remote side has not reported.
    wide_seq: u16,
    payload_len: usize,
    /// Whether the remote side sends transport feedback.
    has_feedback: bool,
    /// How long packets wait in the link.
    queue_us: i64,
    /// How many packets are lost before each one that is received.
    num_lost: u16,
}

impl SingleStream {
    fn new(has_feedback: bool) -> Self {
        let mut tester = Tester::new();

        tester.produce(produce_request("video/VP8", encodings(1)));
        tester.create_plain_transport(
            ("127.0.0.1", 9),
            TransportOptions {
                initial_available_outgoing_bitrate: Some(1_000_000),
                max_outgoing_bitrate: Some(1_000_000),
                ..Default::default()
            },
        );

        let mut this = Self {
            tester,
            seq: 0,
            wide_seq: 0,
            payload_len: 1238,
            has_feedback,
            queue_us: 0,
            num_lost: 0,
        };

        this.consume("consumer", CONSUMER_SSRC);

        this.assert_sent();
        this
    }

    fn consume(&mut self, id: &str, ssrc: u32) {
        let mut request = consume_request("video/VP8", 1);

        request.consumer_id = id.to_owned();
        request.rtp_parameters.encodings[0].ssrc = Some(ssrc);
        request.rtp_parameters.encodings[0].rtx = Some(RtpEncodingParametersRtx { ssrc: ssrc + 1 });
        request.rtp_parameters.codecs[0]
            .rtcp_feedback
            .push(RtcpFeedback {
                r#type: "transport-cc".to_owned(),
                parameter: None,
            });
        self.request("plain", Body::TransportConsume(Box::new(request)));
        self.request(
            id,
            Body::ConsumerEnableTraceEvent(EnableTraceEventRequest {
                events: vec![ConsumerTraceEventType::Rtp],
            }),
        );
    }

    fn request(&mut self, id: &str, body: Body) {
        self.tester.request(id, body).unwrap();
    }

    fn set_max_bitrate(&mut self, bitrate: u64) {
        self.request(
            "plain",
            Body::TransportSetMaxOutgoingBitrate(BitrateRequest { bitrate }),
        );
    }

    fn controller(&mut self) -> &mut SenderTransportCongestionController {
        let key = self.tester.transport("plain");

        &mut self.tester.router.transports[key]
            .bwe
            .sender
            .as_mut()
            .unwrap()
            .controller
    }

    /// Whatever happens in the link.
    fn fix_estimate(&mut self, bitrate: i64) {
        let now_us = self.tester.now_us;

        self.controller()
            .set_bitrate_limits(bitrate, bitrate, now_us);
    }

    /// Of everything that was sent, including the probes.
    fn send_feedback(&mut self) {
        let end = self.controller().next_wire_sequence_number();

        while end.wrapping_sub(self.wide_seq) > self.num_lost {
            let received_at_us = self.tester.now_us + self.queue_us;
            let mut builder = rtcp::TransportWideCcBuilder::new(1200, true);

            let received_seq = self.wide_seq.wrapping_add(self.num_lost);

            builder.set_base(self.wide_seq, received_at_us);
            assert!(builder.add_received_packet(received_seq, received_at_us));
            self.tester.receive_rtcp("plain", builder.build());
            self.wide_seq = received_seq.wrapping_add(1);
        }
    }

    /// Returns how many packets were sent, which may wait for a while in the pacer, and the changes of layers.
    fn send(&mut self, duration_ms: i64) -> (usize, Vec<String>) {
        let mut num_sent = 0;
        let mut layers = Vec::new();

        for index in 0..duration_ms / 20 {
            let mut payload = vec![0; self.payload_len];

            self.seq += 1;
            payload[..4].copy_from_slice(&vp8(index % 25 == 0));

            let mut packet = packet(SSRC, self.seq, &payload);

            packet.set_timestamp(u32::from(self.seq) * 1800);
            self.tester.receive(&packet);
            self.tester.advance(20);

            let taken = self.tester.take();

            num_sent += taken.traced_wide_seqs.len();
            layers.extend(
                taken
                    .events
                    .into_iter()
                    .filter(|event| event.contains("layers")),
            );

            if self.has_feedback {
                self.send_feedback();
            }
        }

        (num_sent, layers)
    }

    /// All the packets are sent but those that may be in the pacer.
    fn assert_sent(&mut self) {
        let (num_sent, layers) = self.send(3000);

        assert!(num_sent >= 120, "{num_sent}");
        assert!(layers.is_empty(), "{layers:?}");
    }

    fn assert_stopped(&mut self) {
        let (num_sent, layers) = self.send(3000);

        assert!(num_sent < 100, "{num_sent}");
        assert_eq!(layers, ["consumer layers none"]);
        assert_eq!(self.send(500), (0, vec![]));
    }
}

/// Otherwise it would keep the link full, so audio would be lost as well. But without feedback nobody knows
/// what the link delivers.
#[test]
fn video_without_layers_stops_if_it_does_not_fit() {
    for has_feedback in [true, false] {
        let mut stream = SingleStream::new(has_feedback);

        stream.set_max_bitrate(200_000);

        if has_feedback {
            stream.assert_stopped();
        } else {
            stream.assert_sent();
        }

        // A bit more than what it takes.
        stream.set_max_bitrate(560_000);

        let (_, layers) = stream.send(5000);

        stream.assert_sent();

        if has_feedback {
            assert_eq!(layers, ["consumer layers 0:0"]);
        } else {
            assert!(layers.is_empty(), "{layers:?}");
        }
    }
}

/// The estimate may be low just because little was being sent.
#[test]
fn video_without_layers_starts_if_the_link_is_not_congested() {
    let mut stream = SingleStream::new(true);

    stream.fix_estimate(200_000);
    stream.assert_sent();

    stream.request("consumer", Body::ConsumerPause);
    stream.send(1000);
    assert_eq!(stream.send(1000).0, 0);
    stream.request("consumer", Body::ConsumerResume);
    stream.assert_sent();

    stream.consume("other", CONSUMER_SSRC + 10);

    let (num_sent, layers) = stream.send(3000);

    assert!(num_sent >= 240, "{num_sent}");
    assert!(layers.is_empty(), "{layers:?}");
}

/// If it takes many times what the link delivers almost everything is lost, as in an outage. But audio is lost as well
/// until it is stopped.
#[test]
fn video_without_layers_stops_if_it_floods_the_link() {
    let mut stream = SingleStream::new(true);

    stream.fix_estimate(200_000);
    stream.assert_sent();

    // What is lost during an outage is reported at once when it is over.
    stream.num_lost = 19;
    assert!(stream.send(500).1.is_empty());
    stream.num_lost = 0;
    stream.assert_sent();

    stream.num_lost = 19;
    assert_eq!(stream.send(2000).1, ["consumer layers none"]);
    assert_eq!(stream.send(5000).1, [""; 0]);
}

/// Nothing else tells about it if the estimate remains the same.
#[test]
fn video_without_layers_stops_once_the_link_is_congested() {
    let mut stream = SingleStream::new(true);

    stream.fix_estimate(200_000);
    stream.assert_sent();
    stream.queue_us = 300_000;
    stream.assert_stopped();

    // The congestion may be over, and what was decided then does not matter.
    stream.queue_us = 0;
    stream.request("consumer", Body::ConsumerPause);
    stream.send(5000);
    stream.request("consumer", Body::ConsumerResume);

    assert_eq!(stream.send(1000).1, ["consumer layers 0:0"]);
    stream.assert_sent();
}

#[test]
fn video_without_layers_is_resumed_if_its_bitrate_falls() {
    let mut stream = SingleStream::new(true);

    stream.set_max_bitrate(200_000);
    stream.assert_stopped();
    // About 100 kbps.
    stream.payload_len = 238;

    let (_, layers) = stream.send(5000);

    assert_eq!(layers, ["consumer layers 0:0"]);
    stream.assert_sent();
}

/// A bitrate that is about the maximum varies, so it would be stopped and resumed all the time.
#[test]
fn video_without_layers_may_exceed_the_maximum_a_bit() {
    let mut stream = SingleStream::new(true);

    stream.set_max_bitrate(480_000);
    stream.assert_sent();
    stream.set_max_bitrate(400_000);
    stream.assert_stopped();
    // It must really fit to be resumed.
    stream.set_max_bitrate(480_000);
    assert_eq!(stream.send(3000), (0, vec![]));
}

/// What was fine before the congestion is also fine after it.
#[test]
fn video_without_layers_that_exceeds_the_maximum_a_bit_is_resumed_after_congestion() {
    let mut stream = SingleStream::new(true);

    stream.set_max_bitrate(480_000);
    stream.assert_sent();
    stream.queue_us = 300_000;
    assert_eq!(stream.send(1000).1, ["consumer layers none"]);
    stream.queue_us = 0;
    assert_eq!(stream.send(10_000).1, ["consumer layers 0:0"]);
    stream.assert_sent();
}

/// Such as a shared screen. What the key frame takes during the first instants is not its bitrate.
#[test]
fn video_without_layers_is_not_stopped_by_its_first_key_frame() {
    let mut stream = SingleStream::new(true);
    let mut request = produce_request("video/VP8", vec![encoding(3000)]);

    request.producer_id = "screen".to_owned();
    request.rtp_parameters.mid = Some("screen".to_owned());
    stream.request("send", Body::TransportProduce(Box::new(request)));
    stream.request("consumer", Body::ConsumerPause);

    let mut request = consume_request("video/VP8", 1);

    request.consumer_id = "viewer".to_owned();
    request.producer_id = "screen".to_owned();
    request.rtp_parameters.encodings[0].ssrc = Some(CONSUMER_SSRC + 10);
    request.rtp_parameters.encodings[0].rtx = Some(RtpEncodingParametersRtx {
        ssrc: CONSUMER_SSRC + 11,
    });
    request.rtp_parameters.codecs[0]
        .rtcp_feedback
        .push(RtcpFeedback {
            r#type: "transport-cc".to_owned(),
            parameter: None,
        });
    stream.request("plain", Body::TransportConsume(Box::new(request)));
    stream.tester.take();

    let mut seq = 0;

    // 100 KB, and then a packet every 400 ms.
    for frame in 0..10 {
        for index in 0..if frame == 0 { 80 } else { 1 } {
            let mut payload = [0; 1238];

            seq += 1;
            payload[..4].copy_from_slice(&vp8(frame == 0 && index == 0));

            let mut packet = packet(3000, seq, &payload);

            packet.set_timestamp(frame * 36_000);
            stream.tester.receive(&packet);
        }

        for _ in 0..20 {
            stream.tester.advance(20);
            stream.send_feedback();
        }

        let events = stream.tester.events();

        assert!(
            !events.iter().any(|event| event.contains("layers")),
            "{frame}: {events:?}"
        );
    }
}

/// Such as a shared screen that stops moving during the congestion. Nobody knows when it will send anything else.
#[test]
fn video_without_layers_is_resumed_even_if_its_source_is_quiet() {
    let count_requests = |stream: &mut SingleStream, duration_ms: i64| {
        let mut count = 0;

        for _ in 0..duration_ms / 20 {
            stream.tester.advance(20);
            count += stream
                .tester
                .events()
                .iter()
                .filter(|event| event.contains("rtcp PLI"))
                .count();
            stream.send_feedback();
        }

        count
    };

    // So low that the bitrate of the video never seems to fit while it falls to nothing.
    for estimate in [20_000, 50_000, 100_000] {
        for duration_ms in [1500, 1700, 1900, 2100, 2300] {
            let mut stream = SingleStream::new(true);

            stream.fix_estimate(estimate);
            stream.queue_us = 300_000;
            assert_eq!(stream.send(duration_ms).1, ["consumer layers none"]);
            stream.queue_us = 0;
            assert!(count_requests(&mut stream, 5000) > 0);
            // It is being sent, so there is nothing else to do.
            count_requests(&mut stream, 2000);
            assert_eq!(count_requests(&mut stream, 20_000), 0);
            stream.fix_estimate(1_000_000);
            assert_eq!(stream.send(1000).1, ["consumer layers 0:0"]);
            stream.assert_sent();
        }
    }
}

/// A shared screen of a [`SingleStream`] that sends a big key frame each time that it is requested, and a small packet from
/// time to time.
struct SharedScreen {
    stream: SingleStream,
    /// How often the small ones are sent, if they are.
    interval_ms: Option<i64>,
    elapsed_ms: i64,
}

impl SharedScreen {
    /// 75 KB.
    const KEY_FRAME_PACKETS: usize = 60;

    fn send_frame(&mut self, num_packets: usize, payload_len: usize) {
        let stream = &mut self.stream;

        for index in 0..num_packets {
            let mut payload = vec![0; payload_len];

            stream.seq += 1;
            payload[..4].copy_from_slice(&vp8(num_packets > 1 && index == 0));

            let mut packet = packet(SSRC, stream.seq, &payload);

            packet.set_timestamp(self.elapsed_ms as u32 * 90);
            stream.tester.receive(&packet);
        }
    }

    /// Returns when it was stopped and when it was resumed. The link delivers `capacity`.
    fn run(&mut self, capacity: i64, duration_ms: i64) -> (Vec<i64>, Vec<i64>) {
        let mut stopped = Vec::new();
        let mut resumed = Vec::new();

        for elapsed_ms in (0..duration_ms).step_by(20) {
            self.elapsed_ms += 20;

            if self
                .interval_ms
                .is_some_and(|interval_ms| self.elapsed_ms % interval_ms == 0)
            {
                self.send_frame(1, 200);
            }

            let stream = &mut self.stream;

            stream.tester.advance(20);

            let events = stream.tester.events();
            let num_sent = events
                .iter()
                .filter(|event| event.contains("Rtp Out"))
                .count() as i64;
            let sent_us = num_sent * 1250 * 8_000_000 / capacity;

            stream.queue_us = (stream.queue_us + sent_us - 20_000).clamp(0, 400_000);
            stream.send_feedback();

            if events.iter().any(|event| event.contains("layers none")) {
                stopped.push(elapsed_ms);
            }

            if events.iter().any(|event| event.contains("rtcp PLI")) {
                resumed.push(elapsed_ms);
                self.send_frame(Self::KEY_FRAME_PACKETS, 1238);
            }
        }

        (stopped, resumed)
    }
}

/// Otherwise its key frame would congest the link every few seconds. But once it fits there is nothing to wait for.
#[test]
fn a_shared_screen_is_resumed_as_soon_as_its_key_frame_fits() {
    for interval_ms in [None, Some(200), Some(1500)] {
        let mut screen = SharedScreen {
            stream: SingleStream::new(true),
            interval_ms,
            elapsed_ms: 0,
        };

        screen.stream.fix_estimate(50_000);
        screen.stream.tester.take();
        screen.send_frame(SharedScreen::KEY_FRAME_PACKETS, 1238);

        let (stopped, resumed) = screen.run(100_000, 25_000);

        assert_eq!((stopped.len(), resumed.len()), (2, 1), "{interval_ms:?}");
        assert!((9000..12_000).contains(&resumed[0]), "{resumed:?}");

        // It would have to wait for 10 seconds more otherwise.
        screen.stream.fix_estimate(1_000_000);

        let (stopped, resumed) = screen.run(10_000_000, 5000);

        assert!(stopped.is_empty(), "{stopped:?}");
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0] < 1500, "{resumed:?}");
    }
}

/// What it sends at once does not go on.
#[test]
fn a_shared_screen_that_starts_moving_is_not_stopped() {
    for quiet_ms in [100, 200, 600, 4000] {
        let mut screen = SharedScreen {
            stream: SingleStream::new(true),
            interval_ms: None,
            elapsed_ms: 0,
        };

        screen.stream.tester.advance(6000);
        screen.stream.send_feedback();
        screen.stream.tester.take();
        screen.send_frame(10, 1238);
        assert_eq!(screen.run(10_000_000, quiet_ms).0, [0; 0]);

        // 50 KB without a key frame.
        for _ in 0..40 {
            screen.send_frame(1, 1238);
        }

        assert_eq!(screen.run(10_000_000, 3000).0, [0; 0], "{quiet_ms}");
    }
}

/// Such as a shared screen that starts moving.
#[test]
fn video_without_layers_stops_if_its_bitrate_exceeds_the_maximum() {
    let mut stream = SingleStream::new(true);

    // About 100 kbps.
    stream.payload_len = 238;
    stream.set_max_bitrate(300_000);
    stream.send(5000);
    stream.assert_sent();
    stream.payload_len = 1238;
    stream.send(3000);

    assert_eq!(stream.send(500), (0, vec![]));
}

/// Otherwise nothing would ever tell that it fits.
#[test]
fn video_without_layers_is_resumed_if_there_is_no_feedback_anymore() {
    let mut stream = SingleStream::new(true);

    stream.fix_estimate(200_000);
    stream.queue_us = 300_000;
    stream.assert_stopped();
    stream.has_feedback = false;

    let now_us = stream.tester.now_us;

    // As the packets of the audio do.
    stream.controller().on_packet_to_be_sent(
        &OutgoingRtpPacket {
            ssrc: 1,
            sequence_number: 1,
            len: 100,
            is_audio: true,
            is_retransmission: false,
            has_transport_wide_cc: true,
        },
        now_us,
    );

    assert_eq!(stream.send(9000), (0, vec![]));

    let (_, layers) = stream.send(3000);

    assert_eq!(layers, ["consumer layers 0:0"]);
    stream.assert_sent();
}
