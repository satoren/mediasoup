//! Received streams that are not perfect, and what Consumers make of them.

use super::*;
use crate::rtc::rtp::codecs::test_utils::{L1T2_KEY_FRAME, L3T3_KEY_KEY_FRAME};
use std::net::UdpSocket;
use std::time::Duration;

impl Tester {
    /// Sends a packet of the owner of the channel through the Producer.
    fn send_through_producer(&mut self, data: &[u8]) {
        let Some(RouterEntity::Producer(key)) = self.entity("producer") else {
            panic!("no Producer");
        };

        self.router.send_through_producer(key, data, self.now_us);
        self.router.settle(self.now_us);
    }

    /// Texts of the warnings and errors.
    fn warnings(&mut self) -> Vec<String> {
        self.take()
            .logs
            .iter()
            .filter(|log| !log.starts_with('D'))
            .map(|log| log.split_once(" | ").unwrap().1.to_owned())
            .collect()
    }
}

#[test]
fn packets_given_by_the_owner() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.send_through_producer(packet(SSRC, 1, &vp8(true)).data());
    assert_eq!(tester.sent_seqs().len(), 1);
    // It counts as received by the Transport.
    match &tester.stats("send")[0] {
        Stats::Transport(stats) => {
            assert_eq!((stats.packets_received, stats.bytes_received), (1, 16));
            assert_eq!(stats.rtp_bytes_received, 16);
        }
        stats => panic!("{stats:?}"),
    }

    tester.send_through_producer(&[0x80; 2049]);
    assert_eq!(
        tester.warning(),
        "ignoring RTP packet exceeding maximum size [len:2049, max len:2048]"
    );

    let with_header = |first: u8, rest: &[u8]| {
        let mut data = vec![0; 12];

        data[0] = first;
        data.extend_from_slice(rest);
        data
    };

    for (data, reason) in [
        (vec![], "not a RTP packet"),
        (
            with_header(0x82, &[0; 7]),
            "invalid packet, not enough space for the announced CSRC list",
        ),
        (
            with_header(0x90, &[0xBE, 0xDE, 0]),
            "invalid packet, not enough space for the announced header extension",
        ),
        (
            with_header(0x90, &[0xBE, 0xDE, 0, 2, 0, 0, 0, 0]),
            "invalid packet, not enough space for the announced header extension value",
        ),
        (
            with_header(0xA0, &[1, 2, 4]),
            "invalid packet, not enough space for announced padding",
        ),
        (
            with_header(0xA0, &[1, 2, 0]),
            "invalid packet, padding byte cannot be 0",
        ),
    ] {
        tester.send_through_producer(&data);
        assert_eq!(
            tester.warnings(),
            [reason, "received data is not a valid RTP packet"]
        );
    }

    tester.send_through_producer(&with_header(0x90, &[0xBE, 0xDE, 0, 1, 0, 0, 0x31, 1]));
    assert_eq!(
        tester.warnings(),
        [
            "not enough space for the announced value of the extension with id 3",
            "invalid packet, invalid extensions",
            "received data is not a valid RTP packet",
        ]
    );
}

#[test]
fn packets_of_nobody() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(5, 1, &vp8(true)));
    assert_eq!(
        tester.warning(),
        "no suitable Producer for received RTP packet [ssrc:5, payloadType:100]"
    );
}

/// The RTX stream of an encoding is learnt from the RID, but just the first one.
#[test]
fn rtx_streams_are_found_by_rid() {
    let mut tester = Tester::new();
    let encodings = ["r0", "r1"].into_iter().map(|rid| RtpEncodingParameters {
        rid: Some(rid.to_owned()),
        ..Default::default()
    });
    let received = |ssrc, seq, rtx_seq: Option<u16>| {
        let mut packet = with_extensions(
            packet(5, seq, &vp8(seq == 1)),
            &[(Uri::Mid, b"mid"), (Uri::RtpStreamId, b"r1")],
        );

        if let Some(rtx_seq) = rtx_seq {
            assert!(packet.rtx_encode(RTX_PAYLOAD_TYPE, ssrc, rtx_seq));
        }

        packet
    };

    tester.produce(produce_request("video/VP8", encodings.collect()));

    for seq in [1, 4] {
        tester.receive(&received(5, seq, None));
    }

    tester.receive(&received(6, 2, Some(1)));
    // Other stream for the same encoding.
    tester.receive(&received(7, 3, Some(1)));

    match &tester.stats("producer")[0] {
        Stats::InboundRtp(stats) => {
            assert_eq!(stats.rid.as_deref(), Some("r1"));
            assert_eq!(stats.rtx_ssrc, Some(6));
            assert_eq!(stats.packets_repaired, 1);
        }
        stats => panic!("{stats:?}"),
    }
}

#[test]
fn rtx_packets_that_are_discarded() {
    let mut tester = Tester::with_consumer("video/VP8");

    for seq in [100, 103] {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 100)));
    }

    tester.take();

    let lost = packet(SSRC, 101, &vp8(false));

    for (packet, warning) in [
        (
            // It repairs a packet far ahead of the others.
            rtx(&packet(SSRC, 5000, &vp8(false)), 1),
            "invalid packet [ssrc:1000, seq:5000]",
        ),
        (
            with_payload_type(rtx(&lost, 2), PAYLOAD_TYPE),
            "ignoring RTX packet with invalid payload type [ssrc:1001, seq:2, pt:100]",
        ),
        (
            rtx(&lost, 30_000),
            "bad sequence number, ignoring packet [ssrc:1001, seq:30000]",
        ),
    ] {
        tester.receive(&packet);

        let output = tester.take();

        assert_eq!(output.packets.len(), 0);
        assert!(
            output.logs.iter().any(|log| log.ends_with(warning)),
            "{:?}",
            output.logs
        );
    }

    // The RTX stream restarted.
    tester.receive(&rtx(&lost, 30_001));

    let output = tester.take();

    assert_eq!(output.packets.len(), 1);
    assert!(output.logs.iter().any(|log| {
        log.ends_with("too bad sequence number, re-syncing RTP [ssrc:1001, seq:30001]")
    }));

    // Nothing is requested if NACK is not supported.
    let mut tester = Tester::new();
    let mut request = produce_request("video/VP8", encodings(1));

    request.rtp_parameters.codecs[0].rtcp_feedback = Vec::new();
    tester.produce(request);

    for seq in [100, 103] {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 100)));
    }

    tester.advance(1000);
    assert_eq!(tester.media_events(), ["producer score 0:1000:10"]);
    tester.receive(&rtx(&lost, 1));
    assert_eq!(tester.warning(), "NACK not supported");
}

/// The score only tells what is lost in each interval.
#[test]
fn producer_score() {
    let mut tester = Tester::with_consumer("video/VP8");
    let report = |tester: &mut Tester| {
        tester.receive_rtcp("send", sender_report(SSRC, 5000, 90_000));
        tester.events()
    };

    for seq in [1, 3] {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    tester.events();
    // round((2 / 3) ^ 4 * 10).
    assert_eq!(
        report(&mut tester),
        ["producer score 0:1000:2", "consumer score 10/2 [2]"]
    );
    // It is repaired in the next interval, in which there is no loss.
    tester.receive(&rtx(&packet(SSRC, 2, &vp8(false)), 1));
    tester.receive(&packet(SSRC, 4, &vp8(false)));
    // round((1 * 2 + 2 * 10) / 3).
    assert_eq!(
        report(&mut tester),
        ["producer score 0:1000:7", "consumer score 10/7 [7]"]
    );
    // Nothing is received at all.
    tester.receive(&packet(SSRC, 5, &vp8(false)));

    let mut events = Vec::new();

    // Only the last 24 ones matter.
    for seq in 6..=40 {
        tester.receive(&packet(SSRC, seq, &vp8(false)));
        events.extend(report(&mut tester));
    }

    assert_eq!(events.last().unwrap(), "consumer score 10/10 [10]");
}

/// They are sent in order once it arrives.
#[test]
fn packets_that_wait_for_the_key_frame() {
    let mut tester = Tester::with_consumer("video/VP8");

    // NOTE: Repeated ones do not count.
    for seq in (2..=36).chain([36]) {
        tester.receive(&packet(SSRC, seq, &vp8(false)));
    }

    assert_eq!(tester.sent_seqs(), []);
    tester.receive(&packet(SSRC, 1, &vp8(true)));

    // Just the last 30 ones are kept.
    let seqs = tester.sent_seqs();

    assert_eq!(seqs.len(), 31);

    for (index, seq) in seqs[1..].iter().enumerate() {
        assert_eq!(*seq, seqs[0] + 6 + index as u16);
    }
}

/// Only its key frames can be told, since its layers are unknown without a Dependency Descriptor.
#[test]
fn h264() {
    check_key_frames(
        "video/H264",
        [0x07, 0x80, 0x11, 0x00],
        [0x01, 0x80, 0x11, 0x00],
    );
}

/// As in H264.
#[test]
fn h265() {
    // VPS and a slice.
    check_key_frames(
        "video/H265",
        [0x40, 0x01, 0x0C, 0x01],
        [0x02, 0x01, 0xD0, 0x00],
    );
}

fn check_key_frames(mime_type: &str, key: [u8; 4], delta: [u8; 4]) {
    let mut tester = Tester::new();
    let mut request = consume_request(mime_type, 1);

    request.consumable_rtp_encodings[0].scalability_mode = Some("L1T3".to_owned());
    tester.produce(produce_request(mime_type, encodings(1)));
    tester.consume(request);
    // It waits for a key frame.
    tester.receive(&packet(SSRC, 1, &delta));
    assert_eq!(tester.sent_seqs(), []);

    for (seq, payload) in [(2, key), (3, delta)] {
        tester.receive(&packet(SSRC, seq, &payload));
        tester.advance(100);
        assert_eq!(tester.take().packets[0].payload(), payload);
    }

    let Stats::InboundRtp(stats) = &tester.stats("producer")[0] else {
        panic!("no stats");
    };

    assert!(stats.recv_bitrate > 0);
}

/// The capture clock offset is relative to the clock of whoever sends the packet.
#[test]
fn capture_clock_offset() {
    const SECOND: i64 = 1 << 32;

    let mut tester = Tester::with_consumer("video/VP8");
    let extension = |offset: Option<i64>| {
        let mut value = 0x1234_5678_0000_0000_u64.to_be_bytes().to_vec();

        value.extend(offset.into_iter().flat_map(i64::to_be_bytes));
        value
    };
    let send = |tester: &mut Tester, seq, offset| {
        tester.receive(&with_extensions(
            packet(SSRC, seq, &vp8(seq == 1)),
            &[(Uri::AbsCaptureTime, &extension(offset))],
        ));

        let packet = tester.take().packets.pop().unwrap();
        let value = packet.extension(mapped_extension_id::ABS_CAPTURE_TIME);

        assert_eq!(value.unwrap()[..8], extension(None));
        i64::from_be_bytes(value.unwrap()[8..].try_into().unwrap())
    };

    // Until it is known, the clock of the sender is taken as ours.
    assert_eq!(send(&mut tester, 1, None), 0);
    assert_eq!(send(&mut tester, 2, Some(3 * SECOND)), 3 * SECOND);

    // It goes 10 seconds ahead.
    for _ in 0..5 {
        let mut report = sender_report(SSRC, 0, 90_000);
        let ntp_offset_us = tester.shared.clock.ntp_offset_us();

        report.ntp = Ntp::from_time_us(tester.now_us + ntp_offset_us + 10_000_000);
        tester.receive_rtcp("send", report);
        tester.advance(1000);
    }

    for (seq, offset, expected) in [(3, None, 10 * SECOND), (4, Some(3 * SECOND), 13 * SECOND)] {
        let sent = send(&mut tester, seq, offset);

        // 1 ms.
        assert!(sent.abs_diff(expected) < SECOND as u64 / 1000, "{sent}");
    }
}

/// The bitrate of the stream is not known yet when its first packet arrives.
#[test]
fn consumers_that_wait_for_the_first_packet() {
    let mut tester = Tester::new();
    let mut request = consume_request("video/VP8", 1);

    request.consumable_rtp_encodings[0].scalability_mode = Some("L1T3".to_owned());
    tester.produce(produce_request("video/VP8", encodings(1)));
    tester.consume(request);

    for seq in 1..=100 {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
        tester.advance(20);
    }

    assert_eq!(tester.sent_seqs().len(), 100);

    // The Producer has nothing to send for a while.
    tester.advance(10_000);
    tester.set_consumer_paused(true);
    tester.set_consumer_paused(false);
    tester.receive(&packet(SSRC, 101, &vp8(true)));
    assert_eq!(tester.sent_seqs().len(), 1);
}

#[test]
fn dependency_descriptors_are_rewritten() {
    let mut tester = Tester::new();
    let mut request = consume_request("video/AV1", 1);
    let mode = Some("L1T2".to_owned());

    request.rtp_parameters.encodings[0]
        .scalability_mode
        .clone_from(&mode);
    request.consumable_rtp_encodings[0].scalability_mode = mode;
    request.preferred_layers = Some(ConsumerLayers {
        spatial_layer: 0,
        temporal_layer: Some(0),
    });
    tester.produce(produce_request("video/AV1", encodings(1)));
    tester.consume(request);

    for (seq, descriptor, expected) in [
        (1, &L1T2_KEY_FRAME[..], None),
        // Temporal layer 0, with the bitmask of the active decode targets.
        (2, &[0xC1, 0x00, 0xE9], Some([0xC1, 0x00, 0xE9, 0x42])),
    ] {
        tester.receive(&with_extensions(
            packet(SSRC, seq, &[0x18, 1, 2, 3]),
            &[(Uri::DependencyDescriptor, descriptor)],
        ));

        let packets = tester.take().packets;
        let sent = packets[0]
            .extension(mapped_extension_id::DEPENDENCY_DESCRIPTOR)
            .unwrap();

        match expected {
            Some(expected) => assert_eq!(sent, expected),
            // The bitmask fits in the bits that were unused.
            None => {
                assert_eq!(sent.len(), descriptor.len());
                assert_eq!(sent[3], descriptor[3] | 0x40);
            }
        }
    }

    // Temporal layer 1.
    tester.receive(&with_extensions(
        packet(SSRC, 3, &[0x10, 1, 2, 3]),
        &[(Uri::DependencyDescriptor, &[0xC2, 0x00, 0xEA])],
    ));
    assert_eq!(tester.sent_seqs(), []);
}

#[test]
fn extensions_of_a_packet_do_not_remain_in_the_next_one() {
    let mut tester = Tester::with_consumer("video/AV1");
    // All those that a packet may have, and then none.
    let all: [(Uri, &[u8]); 5] = [
        (Uri::AbsCaptureTime, &[0xFF; 16]),
        (Uri::PlayoutDelay, &[0xFF; 3]),
        (Uri::MediasoupPacketId, &[0xFF; 4]),
        (Uri::DependencyDescriptor, &L1T2_KEY_FRAME),
        (Uri::VideoOrientation, &[0b1101]),
    ];

    for (seq, extensions) in [(10, &all[..]), (11, &[]), (12, &all)] {
        tester.receive(&with_extensions(
            packet(SSRC, seq, &[0x18, 1, 2, 3]),
            extensions,
        ));

        let output = tester.take();
        let sent = &output.packets[0];

        for (uri, id) in EXTENSIONS {
            let expected = match uri {
                Uri::Mid => Some(&b"7"[..]),
                Uri::AbsSendTime => Some(&[0; 3][..]),
                Uri::TransportWideCcDraft01 => Some(&[0; 2][..]),
                _ => extensions
                    .iter()
                    .find(|(received, _)| *received == uri)
                    .map(|(_, value)| *value),
            };

            assert_eq!(sent.extension(id), expected, "{seq} {uri:?}");
        }
    }
}

/// The temporal layer changes in a frame of a spatial layer that is not being sent.
#[test]
fn temporal_layers_that_change_in_dropped_packets() {
    let mode = Some("L3T3_KEY".to_owned());
    let mut tester = Tester::new();
    let mut request = produce_request("video/AV1", encodings(1));

    request.rtp_parameters.encodings[0]
        .scalability_mode
        .clone_from(&mode);
    tester.produce(request);

    let mut frame_number = 78;
    let mut key_frame = L3T3_KEY_KEY_FRAME;
    // Templates of the frames of temporal layer 0 of each spatial layer.
    let mut send = |tester: &mut Tester, template: Option<u8>| {
        frame_number += 1;

        let [high, low] = u16::to_be_bytes(frame_number);
        let delta_frame = [template.unwrap_or_default() | 0xC0, high, low];

        key_frame[1..3].copy_from_slice(&[high, low]);
        tester.receive(&with_extensions(
            packet(SSRC, frame_number, &[0x10, 1, 2, 3]),
            &[(
                Uri::DependencyDescriptor,
                if template.is_some() {
                    &delta_frame
                } else {
                    &key_frame
                },
            )],
        ));
        tester.advance(10);
    };

    send(&mut tester, None);

    for _ in 0..20 {
        for template in [1, 6, 11] {
            send(&mut tester, Some(template));
        }
    }

    let mut request = consume_request("video/AV1", 1);

    request.rtp_parameters.encodings[0]
        .scalability_mode
        .clone_from(&mode);
    request.consumable_rtp_encodings[0].scalability_mode = mode;
    request.preferred_layers = Some(ConsumerLayers {
        spatial_layer: 2,
        temporal_layer: Some(0),
    });
    tester.consume(request);
    send(&mut tester, None);
    assert!(tester.events().contains(&"consumer layers 2:0".to_owned()));
    tester
        .request(
            "consumer",
            Body::ConsumerSetPreferredLayers(ConsumerLayers {
                spatial_layer: 2,
                temporal_layer: None,
            }),
        )
        .unwrap();
    tester.take();
    send(&mut tester, Some(1));

    let output = tester.take();

    assert_eq!(output.packets.len(), 0);
    assert_eq!(output.events, ["consumer layers 2:2"]);
    send(&mut tester, Some(11));
    assert_eq!(tester.sent_seqs().len(), 1);
}

/// The sender must not send more than what its Transport is told to receive, and is told how packets
/// arrive.
#[test]
fn feedback_about_received_bitrate() {
    for (type_, max_incoming_bitrate) in [("transport-cc", None), ("goog-remb", Some(300_000))] {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut tester = Tester::new();
        let mut request = produce_request("video/VP8", encodings(1));

        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        tester.create_plain_transport(
            ("127.0.0.1", socket.local_addr().unwrap().port()),
            TransportOptions {
                max_incoming_bitrate,
                ..Default::default()
            },
        );
        request.rtp_parameters.codecs[0]
            .rtcp_feedback
            .push(RtcpFeedback {
                r#type: type_.to_owned(),
                parameter: None,
            });
        // Only one of them can be used.
        request
            .rtp_parameters
            .header_extensions
            .retain(|it| it.uri != Uri::TransportWideCcDraft01 || type_ == "transport-cc");
        tester
            .request("plain", Body::TransportProduce(Box::new(request)))
            .unwrap();

        let transport = tester.transport("plain");

        for seq in 1..=100_u16 {
            let packet = with_extensions(
                packet(SSRC, seq, &vp8(seq == 1)),
                &[
                    (Uri::AbsSendTime, &[0, 0, 0]),
                    (Uri::TransportWideCcDraft01, &(seq + 500).to_be_bytes()),
                ],
            );
            let packet = Packet::parse(packet.data().to_vec()).unwrap();

            tester
                .router
                .receive_rtp_packet(transport, packet, Ecn::NotEct, tester.now_us);
            tester.router.settle(tester.now_us);
            tester.advance(20);
        }

        let mut buffer = [0; 1500];
        let found = std::iter::from_fn(|| {
            let len = socket.recv(&mut buffer).ok()?;

            rtcp::CompoundPacket::parse(&buffer[..len])
        })
        .flat_map(|compound| compound.packets)
        .find_map(|packet| match packet {
            rtcp::Packet::TransportWideCc(packet) => {
                assert_eq!(packet.base_sequence_number(), 501);
                Some("transport-cc")
            }
            rtcp::Packet::Remb(remb) => {
                assert_eq!(remb.bitrate, 300_000);
                Some("goog-remb")
            }
            _ => None,
        });

        assert_eq!(found, Some(type_));

        // What is known about the stream is forgotten with its Producer.
        tester
            .request(
                "plain",
                Body::TransportCloseProducer(ProducerIdRequest {
                    producer_id: "producer".to_owned(),
                }),
            )
            .unwrap();
        assert_eq!(tester.entity("producer"), None);
    }
}

/// Streams of 2 encodings, whose Consumer sends the lowest one.
struct Simulcast {
    tester: Tester,
}

impl Simulcast {
    fn new() -> Self {
        let mut tester = Tester::new();
        let mut request = produce_request("video/VP8", encodings(2));

        // To see every request.
        request.key_frame_request_delay = Some(0);
        tester.produce(request);
        tester.consume(consume_request("video/VP8", 2));
        tester.receive(&packet(SSRC, 1, &vp8(true)));
        tester.receive(&packet(SSRC + 10, 1, &vp8(true)));
        assert!(tester
            .take()
            .events
            .contains(&"consumer layers 0:0".to_owned()));

        Self { tester }
    }

    /// Both timelines are the same one.
    fn receive_sender_reports(&mut self) {
        for ssrc in [SSRC, SSRC + 10] {
            self.tester
                .receive_rtcp("send", sender_report(ssrc, 1_000_000, 90_000));
        }
    }

    /// Returns the RTP timestamp of the sent packet, if any, along with the rest.
    fn receive(
        &mut self,
        ssrc: u32,
        seq: u16,
        ts: u32,
        is_key_frame: bool,
    ) -> (Option<u32>, Output) {
        let mut packet = packet(ssrc, seq, &vp8(is_key_frame));

        packet.set_timestamp(ts);
        self.tester.receive(&packet);

        let output = self.tester.take();

        (output.packets.first().map(Packet::timestamp), output)
    }
}

fn has_log(output: &Output, text: &str) -> bool {
    output.logs.iter().any(|log| log.contains(text))
}

/// The capture time of the current stream is too old to align the other one with it.
#[test]
fn streams_that_cannot_be_aligned_anymore() {
    let mut simulcast = Simulcast::new();

    simulcast.receive_sender_reports();
    simulcast.tester.take();

    // 11 seconds later, but just in the timeline of the current stream.
    let (sent, _) = simulcast.receive(SSRC, 2, 90_000 * 12, false);

    assert_eq!(sent, Some(90_000 * 12));

    let (sent, output) = simulcast.receive(SSRC + 10, 2, 90_000 * 2, true);

    assert_eq!(sent, None);
    assert!(has_log(&output, "cannot tell yet the capture instant"));
    assert!(output.events.contains(&"send rtcp PLI 1010".to_owned()));
    // Meanwhile the current one goes on.
    assert_eq!(
        simulcast.receive(SSRC, 3, 90_000 * 12 + 1, false).0,
        Some(90_000 * 12 + 1)
    );
}

/// A key frame captured before what was already sent.
#[test]
fn late_key_frames() {
    let mut simulcast = Simulcast::new();

    simulcast.receive_sender_reports();
    // 200 ms ahead.
    simulcast.receive(SSRC, 2, 108_000, false);

    let (sent, output) = simulcast.receive(SSRC + 10, 2, 90_000, true);

    assert_eq!(sent, None);
    assert!(has_log(
        &output,
        "cannot switch stream due to too high RTP timestamp extra offset needed (18001), requesting \
         keyframe"
    ));
    assert_eq!(output.events, ["send rtcp PLI 1010"]);

    // It is not better, so it goes right after the last one sent.
    let (sent, output) = simulcast.receive(SSRC + 10, 3, 90_000, true);

    assert_eq!(sent, Some(108_001));
    assert!(has_log(&output, "giving up on proper stream switching"));
    assert_eq!(output.events[0], "consumer layers 1:0");
}

/// Without Sender Reports the other stream can only be used once the current one is dead.
#[test]
fn dead_streams_that_nobody_can_be_aligned_with() {
    let mut simulcast = Simulcast::new();

    for seq in 2..=16 {
        simulcast.tester.advance(100);
        simulcast.receive(SSRC + 10, seq, 0, false);
    }

    // The current one was inactive for 1.5 seconds.
    let (sent, output) = simulcast.receive(SSRC + 10, 17, 5_000_000, true);

    assert!(has_log(&output, "cannot be aligned to it"));
    // The timeline goes on as much as the elapsed time.
    assert_eq!(sent, Some(90_000 + 135_000));
    assert_eq!(output.events[0], "consumer layers 1:0");
}
