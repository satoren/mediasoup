//! What happens as time goes by.

use super::*;

/// Consumer of 2 streams, sending the highest one.
fn simulcast_tester() -> Tester {
    let mut tester = Tester::new();

    tester.produce(produce_request("video/VP8", encodings(2)));
    tester.consume(consume_request("video/VP8", 2));

    for ssrc in [SSRC, SSRC + 10] {
        tester.receive(&packet(ssrc, 1, &vp8(true)));
        tester.receive_rtcp("send", sender_report(ssrc, 5000, 90_000));
    }

    tester.receive(&packet(SSRC + 10, 2, &vp8(true)));

    let events = tester.events();

    assert!(
        events.contains(&"consumer layers 1:0".to_owned()),
        "{events:?}"
    );
    tester
}

#[test]
fn streams_that_become_inactive_at_once() {
    let mut tester = simulcast_tester();

    tester.receive(&packet(SSRC, 2, &vp8(false)));
    tester.receive(&packet(SSRC + 10, 3, &vp8(false)));
    tester.advance(1499);
    assert_eq!(tester.media_events(), NOTHING);
    tester.advance(1);
    // The layers change just once.
    assert_eq!(
        tester.media_events(),
        [
            "producer score 0:1000:0 1:1010:10",
            "consumer score 10/10 [0, 10]",
            "producer score 0:1000:0 1:1010:0",
            "consumer score 10/0 [0, 0]",
            "consumer layers none",
        ]
    );
    tester.advance(10_000);
    assert_eq!(tester.media_events(), NOTHING);

    // A stream is back.
    tester.receive(&packet(SSRC, 3, &vp8(false)));
    assert_eq!(
        tester.media_events(),
        [
            "producer score 0:1000:10 1:1010:0",
            "consumer score 10/0 [10, 0]",
            "send rtcp PLI 1000",
        ]
    );
    tester.receive(&packet(SSRC, 4, &vp8(true)));
    assert_eq!(
        tester.media_events(),
        ["consumer layers 0:0", "consumer score 10/10 [10, 0]"]
    );
}

#[test]
fn the_other_stream_is_sent_if_the_current_one_becomes_inactive() {
    let mut tester = simulcast_tester();

    for seq in 2..=16 {
        tester.advance(100);
        tester.receive(&packet(SSRC, seq, &vp8(false)));
    }

    assert_eq!(
        tester.media_events(),
        [
            "producer score 0:1000:10 1:1010:0",
            "consumer score 10/0 [10, 0]",
            "send rtcp PLI 1000",
        ]
    );
    tester.receive(&packet(SSRC, 17, &vp8(true)));
    assert_eq!(
        tester.media_events(),
        ["consumer layers 0:0", "consumer score 10/10 [10, 0]"]
    );
}

/// Whoever is paused is not inactive.
#[test]
fn paused_producers_do_not_become_inactive() {
    let mut tester = simulcast_tester();

    tester.set_producer_paused(true);
    // Neither this does anything.
    tester.set_producer_paused(true);
    assert_eq!(
        tester.events(),
        ["consumer layers none", "consumer producer pause"]
    );
    tester.advance(10_000);
    assert_eq!(tester.media_events(), NOTHING);
    tester.set_producer_paused(false);
    tester.set_producer_paused(false);

    let events = tester.media_events();

    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "consumer producer resume")
            .count(),
        1
    );
    tester.advance(1500);
    assert!(tester
        .media_events()
        .contains(&"consumer layers none".to_owned()));
}

#[test]
fn unanswered_key_frame_requests_are_repeated_once() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 1, &vp8(false)));
    assert!(tester.events().contains(&"send rtcp PLI 1000".to_owned()));
    tester.advance(999);
    assert_eq!(tester.media_events(), NOTHING);
    tester.advance(1);
    assert_eq!(tester.media_events(), ["send rtcp PLI 1000"]);
    tester.advance(5000);
    assert_eq!(tester.media_events(), NOTHING);

    // Unless the key frame arrives.
    tester.request_key_frame();
    tester.receive(&packet(SSRC, 2, &vp8(true)));
    tester.events();
    tester.advance(5000);
    assert_eq!(tester.media_events(), NOTHING);
}

#[test]
fn key_frame_requests_are_delayed() {
    let mut tester = Tester::new();
    let mut request = produce_request("video/VP8", encodings(1));

    request.key_frame_request_delay = Some(500);
    tester.produce(request);
    tester.consume(consume_request("video/VP8", 1));
    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.events();
    tester.request_key_frame();
    assert_eq!(tester.events(), ["send rtcp PLI 1000"]);
    tester.advance(100);
    tester.receive(&packet(SSRC, 2, &vp8(true)));
    tester.request_key_frame();
    tester.advance(399);
    assert_eq!(tester.media_events(), NOTHING);
    tester.advance(1);
    assert_eq!(tester.media_events(), ["send rtcp PLI 1000"]);
}

#[test]
fn key_frame_requests_are_delayed_by_default_in_simulcast() {
    for (num_encodings, delay, expected) in [
        (1, None, true),
        (2, None, false),
        (2, Some(0), true),
        (1, Some(1000), false),
    ] {
        let mut tester = Tester::new();
        let mut request = produce_request("video/VP8", encodings(num_encodings));

        request.key_frame_request_delay = delay;
        tester.produce(request);
        tester.consume(consume_request("video/VP8", num_encodings));
        tester.receive(&packet(SSRC, 1, &vp8(true)));
        tester.request_key_frame();
        tester.receive(&packet(SSRC, 2, &vp8(true)));
        tester.events();
        tester.advance(999);
        tester.media_events();
        tester.request_key_frame();

        let is_requested = |events: Vec<String>| events.contains(&"send rtcp PLI 1000".to_owned());

        assert_eq!(
            is_requested(tester.events()),
            expected,
            "{num_encodings} {delay:?}"
        );
        tester.advance(1);
        assert_eq!(
            is_requested(tester.media_events()),
            !expected,
            "{num_encodings} {delay:?}"
        );
    }
}

/// A FIR is sent if PLI is not supported, and nothing if neither it is.
#[test]
fn key_frames_are_requested_with_what_is_supported() {
    for (removed, expected) in [(1, Some("send rtcp FIR 1000")), (2, None)] {
        let mut tester = Tester::new();
        let mut request = produce_request("video/VP8", encodings(1));
        let feedback = &mut request.rtp_parameters.codecs[0].rtcp_feedback;

        feedback.drain(1..=removed);
        tester.produce(request);
        tester
            .request(
                "producer",
                Body::ProducerEnableTraceEvent(EnableTraceEventRequest {
                    events: vec![ProducerTraceEventType::Fir],
                }),
            )
            .unwrap();
        tester.receive(&packet(SSRC, 1, &vp8(false)));

        let trace = expected.map(|_| "producer trace Fir Out 1000");

        assert_eq!(
            tester.events()[1..],
            trace.into_iter().chain(expected).collect::<Vec<_>>()
        );
    }
}

#[test]
fn lost_packets_are_requested_until_giving_up() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.receive(&packet(SSRC, 4, &vp8(false)));
    tester.take();

    let mut times = Vec::new();

    for ms in 1..=3000 {
        tester.advance(1);

        for event in tester.media_events() {
            assert_eq!(event, "send rtcp NACK 1000 2+1");
            times.push(ms);
        }
    }

    // The timer is run every 40 ms and the RTT is taken as 100 ms.
    assert_eq!(times, (0..10).map(|n| 40 + n * 120).collect::<Vec<_>>());

    // From then on only the packet itself is welcome.
    tester.receive(&rtx(&packet(SSRC, 2, &vp8(false)), 1));
    assert_eq!(tester.sent_seqs().len(), 0);
    tester.receive(&packet(SSRC, 3, &vp8(false)));
    assert_eq!(tester.sent_seqs().len(), 1);
}

#[test]
fn unrecoverable_losses_need_a_key_frame() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.take();
    // Too many lost packets.
    tester.receive(&packet(SSRC, 2000, &vp8(false)));
    assert_eq!(tester.events(), ["send rtcp PLI 1000"]);
    tester.receive(&packet(SSRC, 2001, &vp8(true)));
    tester.take();

    // The sender restarted, which is known with the second packet.
    tester.receive(&packet(SSRC, 20_000, &vp8(false)));
    assert_eq!(tester.media_events(), NOTHING);
    tester.receive(&packet(SSRC, 20_001, &vp8(false)));
    assert_eq!(tester.media_events(), ["send rtcp PLI 1000"]);
    tester.receive(&packet(SSRC, 20_002, &vp8(true)));

    // It needs none if it starts with one, and while paused it is requested once resumed.
    for seq in [40_000, 40_001] {
        tester.receive(&packet(SSRC, seq, &vp8(true)));
    }

    assert_eq!(tester.media_events(), NOTHING);
    tester.set_producer_paused(true);
    tester.events();
    tester.receive(&packet(SSRC, 42_000, &vp8(false)));
    assert_eq!(tester.media_events(), NOTHING);
}

#[test]
fn retransmissions_are_spread() {
    let mut tester = Tester::with_consumer("video/VP8");

    for seq in 1..=5 {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    let first = tester.sent_seqs()[0];
    let nack = || rtcp::Nack {
        sender_ssrc: 0,
        media_ssrc: CONSUMER_SSRC,
        items: vec![rtcp::NackItem {
            packet_id: first,
            lost_packet_bitmask: 0b1111,
        }],
    };

    tester.receive_rtcp("recv", nack());
    assert_eq!(tester.sent_seqs().len(), 2);
    // They are already pending.
    tester.receive_rtcp("recv", nack());
    tester.advance(9);
    assert_eq!(tester.sent_seqs().len(), 0);

    for num in [2, 1, 0] {
        tester.advance(if num == 2 { 1 } else { 10 });
        assert_eq!(tester.sent_seqs().len(), num);
    }

    // They may have been resent within the last RTT, taken as 100 ms.
    tester.receive_rtcp("recv", nack());
    tester.advance(60);
    assert_eq!(tester.sent_seqs().len(), 0);
    tester.advance(100);
    tester.receive_rtcp("recv", nack());
    assert_eq!(tester.sent_seqs().len(), 2);
    // Pausing forgets the remaining ones.
    tester.set_consumer_paused(true);
    tester.advance(100);
    tester.receive_rtcp("recv", nack());
    assert_eq!(tester.sent_seqs().len(), 0);
}

/// A spatial layer that stops is noticed since all of them have the same SSRC.
#[test]
fn spatial_layers_that_stop() {
    let mut tester = Tester::new();
    let mut request = produce_request("video/VP9", encodings(1));
    let mode = Some("L2T1".to_owned());

    request.rtp_parameters.encodings[0]
        .scalability_mode
        .clone_from(&mode);
    tester.produce(request);

    let mut request = consume_request("video/VP9", 1);

    request.rtp_parameters.encodings[0]
        .scalability_mode
        .clone_from(&mode);
    request.consumable_rtp_encodings[0].scalability_mode = mode;
    tester.consume(request);

    let mut seq = 0;
    let mut send = |tester: &mut Tester, spatial_layers: u8, frames: i64, key_frame: bool| {
        for frame in 0..frames {
            for layer in 0..spatial_layers {
                let mut payload = vp9(key_frame && frame == 0 && layer == 0, 0);

                payload[1] |= layer << 1;
                seq += 1;
                tester.receive(&packet(SSRC, seq, &payload));
            }

            tester.advance(50);
        }
    };

    send(&mut tester, 2, 40, true);
    send(&mut tester, 2, 40, true);

    let events = tester.media_events();

    assert!(
        events.contains(&"consumer layers 1:0".to_owned()),
        "{events:?}"
    );
    send(&mut tester, 1, 100, false);
    assert_eq!(tester.media_events(), ["consumer layers 0:0"]);
}
