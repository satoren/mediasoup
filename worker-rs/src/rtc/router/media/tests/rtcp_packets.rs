//! Received RTCP packets and the ones that answer them.

use super::*;

fn report_block(ssrc: u32, seq: u16, total_lost: i32) -> rtcp::ReportBlock {
    rtcp::ReportBlock {
        ssrc,
        fraction_lost: 0,
        total_lost,
        extended_highest_seq: seq.into(),
        jitter: 900,
        last_sender_report: 0,
        delay_since_last_sender_report: 0,
    }
}

fn receiver_report(report_blocks: Vec<rtcp::ReportBlock>) -> rtcp::ReceiverReport {
    rtcp::ReceiverReport {
        ssrc: 1,
        report_blocks,
    }
}

fn xr(ssrc: u32, report: rtcp::ExtendedReport) -> rtcp::Xr {
    rtcp::Xr {
        ssrc,
        reports: vec![report],
    }
}

fn inbound(stats: &[Stats]) -> &fbs::rtp::InboundRtpStats {
    match &stats[0] {
        Stats::InboundRtpStats(stats) => stats,
        stats => panic!("{stats:?}"),
    }
}

/// Seconds rounded to milliseconds.
fn to_ms(seconds: Option<f64>) -> Option<i64> {
    seconds.map(|seconds| (seconds * 1000.0).round() as i64)
}

impl Tester {
    /// Lets the time go by until something of the given kind is sent.
    fn wait_for<T>(&mut self, find: impl Fn(&rtcp::Packet) -> Option<T>) -> T {
        while self.run_next_timer(i64::MAX) {
            if let Some(value) = self.take().rtcp.iter().find_map(&find) {
                return value;
            }
        }

        panic!("nothing was sent");
    }

    /// Instant told by a Receiver Reference Time sent by the Transport of the Producer.
    fn wait_for_reference_time(&mut self) -> (u32, Ntp) {
        let own_ssrc = self.router.transports[self.transport("send")]
            .media
            .rtcp_ssrc;

        self.wait_for(|packet| match packet {
            rtcp::Packet::Xr(xr) if xr.ssrc == own_ssrc => {
                xr.reports.iter().find_map(|report| match report {
                    rtcp::ExtendedReport::ReceiverReferenceTime(ntp) => Some((xr.ssrc, *ntp)),
                    _ => None,
                })
            }
            _ => None,
        })
    }
}

#[test]
fn receiver_reports() {
    let mut tester = Tester::with_consumer("video/VP8");

    for seq in 1..=10 {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    let last_seq = *tester.sent_seqs().last().unwrap();
    let ntp = tester.wait_for(|packet| match packet {
        rtcp::Packet::SenderReport(report) => Some(report.ntp),
        _ => None,
    });

    tester.advance(150);
    tester.take();
    // Half of the packets were lost, and the SR was received 100 ms ago.
    tester.receive_rtcp(
        "recv",
        receiver_report(vec![
            // It belongs to nobody.
            report_block(4321, 0, 0),
            rtcp::ReportBlock {
                last_sender_report: ntp.to_compact(),
                delay_since_last_sender_report: 65_536 / 10,
                ..report_block(CONSUMER_SSRC, last_seq, 5)
            },
        ]),
    );

    let output = tester.take();

    // round((1 / 2) ^ 4 * 10).
    assert_eq!(output.events, ["consumer score 1/10 [10]"]);
    assert!(output
        .logs
        .iter()
        .any(|log| log.ends_with("no Consumer found for received report block [ssrc:4321]")));

    let stats = tester.stats("consumer");
    let Some(Stats::RemoteInboundRtpStats(stats)) = stats
        .iter()
        .find(|stats| matches!(stats, Stats::RemoteInboundRtpStats(_)))
    else {
        panic!("{stats:?}");
    };

    assert_eq!(stats.local_id, "outbound-rtp-7000");
    assert_eq!((stats.packets_received, stats.packets_lost), (5, 5));
    assert!((stats.fraction_lost - 0.5).abs() < 1e-6);
    assert!((stats.jitter - 0.01).abs() < 1e-6);
    assert_eq!(stats.reports_received, 1);
    assert_eq!(to_ms(stats.round_trip_time), Some(50));
    assert_eq!(to_ms(stats.total_round_trip_time), Some(50));
    assert_eq!(stats.round_trip_time_measurements, Some(1));

    // It is also the one of the Transport.
    match &tester.stats("recv")[0] {
        Stats::TransportStats(stats) => assert_eq!(to_ms(stats.round_trip_time), Some(50)),
        stats => panic!("{stats:?}"),
    }

    // The next report, carried by a SR, is about new packets.
    tester.receive(&packet(SSRC, 11, &vp8(false)));
    tester.take();

    let mut report = sender_report(1, 5000, 0);

    report.report_blocks = vec![report_block(CONSUMER_SSRC, last_seq.wrapping_add(1), 5)];
    tester.receive_rtcp("recv", report);

    // round((1 * 1 + 2 * 10) / 3).
    assert_eq!(tester.events(), ["consumer score 7/10 [10]"]);
}

/// The RTT tells how long to wait for a retransmission.
#[test]
fn extended_reports_tell_the_rtt() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 1, &vp8(true)));

    let (own_ssrc, ntp) = tester.wait_for_reference_time();
    let dlrr = |ssrc, last_receiver_report| {
        xr(
            ssrc,
            rtcp::ExtendedReport::Dlrr(vec![
                // An answer to someone else.
                rtcp::DlrrSubBlock {
                    ssrc: 4321,
                    last_receiver_report: 1,
                    delay_since_last_receiver_report: 0,
                },
                rtcp::DlrrSubBlock {
                    ssrc: own_ssrc,
                    last_receiver_report,
                    // 99.6 ms.
                    delay_since_last_receiver_report: 6525,
                },
            ]),
        )
    };
    let transport_rtt = |tester: &mut Tester| match &tester.stats("send")[0] {
        Stats::TransportStats(stats) => to_ms(stats.round_trip_time),
        stats => panic!("{stats:?}"),
    };

    tester.advance(130);
    // The remote side has received nothing yet.
    tester.receive_rtcp("send", dlrr(SSRC, 0));
    assert_eq!(transport_rtt(&mut tester), None);
    // A SSRC used just for RTCP.
    tester.receive_rtcp("send", dlrr(1, ntp.to_compact()));
    assert_eq!(transport_rtt(&mut tester), Some(30));
    tester.receive_rtcp("send", dlrr(SSRC, ntp.to_compact()));
    tester.receive_rtcp("send", sender_report(SSRC, 5000, 90_000));

    let stats = tester.stats("producer");
    let Some(Stats::RemoteOutboundRtpStats(stats)) = stats.get(1) else {
        panic!("{stats:?}");
    };

    assert_eq!(to_ms(stats.round_trip_time), Some(30));
    assert_eq!(stats.round_trip_time_measurements, Some(1));
    assert_eq!((stats.packets_sent, stats.bytes_sent), (1, 4));
    assert_eq!(stats.reports_sent, 1);

    // Requested in every iteration, instead of waiting for 100 ms.
    tester.receive(&packet(SSRC, 3, &vp8(false)));
    tester.advance(130);
    assert_eq!(tester.media_events(), ["send rtcp NACK 1000 2+0"; 3]);
    // The average does not change if there are no other measurements.
    tester.advance(3000);
    assert_eq!(transport_rtt(&mut tester), Some(30));
}

#[test]
fn received_reports_are_answered() {
    let mut tester = Tester::with_consumer("video/VP8");
    let ntp = Ntp {
        seconds: 0x0001_0002,
        fractions: 0x0003_0004,
    };

    for seq in [1, 2, 4] {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    tester.receive(&rtx(&packet(SSRC, 3, &vp8(false)), 77));

    for ssrc in [SSRC, RTX_SSRC] {
        let mut report = sender_report(ssrc, 0, 90_000);

        report.ntp = ntp;
        tester.receive_rtcp("send", report);
    }

    tester.receive_rtcp(
        "send",
        xr(9, rtcp::ExtendedReport::ReceiverReferenceTime(ntp)),
    );

    let started_at_us = tester.now_us;
    let (blocks, sub_block) = tester.wait_for(|packet| match packet {
        rtcp::Packet::ReceiverReport(report) if !report.report_blocks.is_empty() => {
            Some((report.report_blocks.clone(), None))
        }
        rtcp::Packet::Xr(xr) => xr.reports.iter().find_map(|report| match report {
            rtcp::ExtendedReport::Dlrr(sub_blocks) => Some((Vec::new(), Some(sub_blocks[0]))),
            _ => None,
        }),
        _ => None,
    });
    let delay = ((tester.now_us - started_at_us) * 65_536 / 1_000_000) as u32;

    assert_eq!(sub_block, None);
    assert_eq!(
        blocks
            .iter()
            .map(|block| (
                block.ssrc,
                block.extended_highest_seq,
                block.last_sender_report
            ))
            .collect::<Vec<_>>(),
        // RTX does not repair the loss of the media stream.
        [(SSRC, 4, 0x0002_0003), (RTX_SSRC, 77, 0x0002_0003)]
    );
    assert_eq!((blocks[0].total_lost, blocks[0].fraction_lost), (1, 64));
    assert!(blocks[0].delay_since_last_sender_report.abs_diff(delay) <= 1);
}

#[test]
fn reference_times_are_answered_once() {
    let mut tester = Tester::with_consumer("video/VP8");
    let ntp = Ntp {
        seconds: 0x0001_0002,
        fractions: 0x0003_0004,
    };
    let answer = |packet: &rtcp::Packet| match packet {
        rtcp::Packet::Xr(xr) => xr.reports.iter().find_map(|report| match report {
            rtcp::ExtendedReport::Dlrr(sub_blocks) => Some(sub_blocks.clone()),
            _ => None,
        }),
        _ => None,
    };

    for ssrc in [8, 9] {
        tester.receive(&packet(SSRC, 1, &vp8(true)));
        tester.receive_rtcp(
            "send",
            xr(ssrc, rtcp::ExtendedReport::ReceiverReferenceTime(ntp)),
        );
    }

    // It left, so it expects nothing.
    tester.receive_rtcp(
        "send",
        rtcp::Bye {
            ssrcs: vec![8],
            reason: None,
        },
    );

    let sub_blocks = tester.wait_for(answer);

    assert_eq!(sub_blocks.len(), 1);
    assert_eq!(sub_blocks[0].ssrc, 9);
    assert_eq!(sub_blocks[0].last_receiver_report, 0x0002_0003);
    tester.receive(&packet(SSRC, 2, &vp8(false)));
    tester.advance(3000);
    assert_eq!(tester.take().rtcp.iter().find_map(answer), None);
}

#[test]
fn too_many_reference_times() {
    let mut tester = Tester::new();

    tester.take();

    for ssrc in 1..=301 {
        tester.receive_rtcp(
            "send",
            xr(
                ssrc,
                rtcp::ExtendedReport::ReceiverReferenceTime(Ntp::from_time_us(1)),
            ),
        );
    }

    assert_eq!(
        tester.warning(),
        "discarding received Receiver Reference Time, too many stored [ssrc:301]"
    );
}

#[test]
fn senders_that_leave() {
    let mut tester = Tester::with_consumer("video/VP8");
    let bye = |ssrc| rtcp::Bye {
        // Nobody knows the other one.
        ssrcs: vec![4321, ssrc],
        reason: None,
    };

    for seq in [1, 3] {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    tester.receive(&rtx(&packet(SSRC, 2, &vp8(false)), 1));
    tester.take();
    // Only the media stream matters.
    tester.receive_rtcp("send", bye(RTX_SSRC));
    assert_eq!(tester.events(), NOTHING);
    tester.receive_rtcp("send", bye(SSRC));
    assert_eq!(
        tester.events(),
        ["producer score 0:1000:0", "consumer score 10/0 [0]"]
    );

    // There is nothing to report about it.
    let blocks = tester.wait_for(|packet| match packet {
        rtcp::Packet::ReceiverReport(report) => Some(report.report_blocks.len()),
        _ => None,
    });

    assert_eq!(blocks, 0);
    tester.take();
    // It was not true.
    tester.receive(&packet(SSRC, 4, &vp8(false)));
    assert_eq!(
        tester.events(),
        ["producer score 0:1000:10", "consumer score 10/10 [10]"]
    );
}

/// The sender must know what the worst receiver loses, since it is who adds the redundancy.
#[test]
fn worst_loss_is_reported_with_in_band_fec() {
    use crate::fbs::rtc::rtp::types::{
        KeyValueParametersEntry, KeyValueParametersInteger, KeyValueParametersValue,
    };

    for (use_in_band_fec, expected) in [(0, 0), (1, 128)] {
        let mut tester = Tester::new();
        let mut request = produce_request("audio/opus", encodings(1));

        request.rtp_parameters.codecs[0].parameters = Some(vec![KeyValueParametersEntry {
            key: "useinbandfec".to_owned(),
            value: KeyValueParametersValue::KeyValueParametersInteger(Box::new(
                KeyValueParametersInteger {
                    value: use_in_band_fec,
                },
            )),
        }]);
        tester.produce(request);
        tester.consume(consume_request("audio/opus", 1));

        for seq in 1..=10 {
            tester.receive(&packet(SSRC, seq, &[1; 4]));
        }

        let last_seq = *tester.sent_seqs().last().unwrap();

        tester.receive_rtcp(
            "recv",
            receiver_report(vec![report_block(CONSUMER_SSRC, last_seq, 5)]),
        );

        let fraction_lost = tester.wait_for(|packet| match packet {
            rtcp::Packet::ReceiverReport(report) => {
                report.report_blocks.first().map(|it| it.fraction_lost)
            }
            _ => None,
        });

        assert_eq!(fraction_lost, expected);
    }
}

#[test]
fn packets_about_unknown_streams_are_ignored() {
    let mut tester = Tester::with_consumer("audio/opus");
    let nack = |media_ssrc| rtcp::Nack {
        sender_ssrc: 0,
        media_ssrc,
        items: vec![rtcp::NackItem {
            packet_id: 1,
            lost_packet_bitmask: 0,
        }],
    };
    let cases: [(rtcp::Packet, &str); 5] = [
        (
            nack(4321).into(),
            "no Consumer found for received feedback packet [media ssrc:4321]",
        ),
        (
            sender_report(4321, 0, 0).into(),
            "no Producer found for received Sender Report [ssrc:4321]",
        ),
        (
            rtcp::UnknownPacket {
                packet_type: 210,
                count: 0,
                content: vec![0; 4],
            }
            .into(),
            "ignoring unsupported RTCP packet",
        ),
        (
            rtcp::Sdes {
                chunks: vec![rtcp::SdesChunk::with_cname(1, "cname")],
            }
            .into(),
            "",
        ),
        (
            xr(
                1,
                rtcp::ExtendedReport::Unknown {
                    block_type: 200,
                    type_specific: 0,
                    content: vec![0; 4],
                },
            )
            .into(),
            "",
        ),
    ];

    for (packet, log) in cases {
        tester.receive_rtcp("recv", packet);

        let output = tester.take();

        assert_eq!(output.events, NOTHING);
        assert_eq!(output.logs.is_empty(), log.is_empty(), "{:?}", output.logs);
        assert!(output.logs.iter().all(|it| it.ends_with(log)));
    }

    // Key frames are only for video.
    tester.receive_rtcp(
        "recv",
        rtcp::Pli {
            sender_ssrc: 0,
            media_ssrc: CONSUMER_SSRC,
        },
    );
    assert_eq!(tester.events(), NOTHING);
}

#[test]
fn packets_that_fail_to_be_decrypted() {
    let mut tester = Tester::with_consumer("video/VP8");
    let transport = tester.transport("send");

    for seq in [1, 3] {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    tester.receive(&rtx(&packet(SSRC, 2, &vp8(false)), 1));

    for ssrc in [SSRC, RTX_SSRC, 4321] {
        tester
            .router
            .receive_rtp_packet_failed_decryption(transport, ssrc);
    }

    let stats = tester.stats("producer");

    assert_eq!(inbound(&stats).packets_failed_decryption, 2);
    assert_eq!(inbound(&stats).packets_repaired, 1);
}

#[test]
fn malformed_packets() {
    let mut tester = Tester::new();
    let transport = tester.transport("send");
    let mut validate = |data: &[u8], reason: &str| {
        tester
            .router
            .send_rtcp_through_transport(transport, data, tester.now_us);

        let warnings: Vec<_> = tester
            .take()
            .logs
            .iter()
            .map(|log| log.split_once(" | ").unwrap().1.to_owned())
            .collect();

        assert_eq!(
            warnings,
            [
                reason,
                "received data is not a valid RTCP compound or single packet"
            ]
        );
    };

    for (packet_type, name) in [
        (200, "SR"),
        (201, "RR"),
        (202, "SDES"),
        (203, "BYE"),
        (205, "RTPFB"),
        (206, "PSFB"),
        (207, "XR"),
    ] {
        validate(
            &[0x81, packet_type, 0, 0],
            &format!("malformed packet [packetType:{packet_type} ({name}), packetLength:4, bufferLength:4]"),
        );
    }

    validate(
        &[0x80, 210, 0, 2, 0, 0, 0, 0],
        "no space for announced packet length [packetType:210 (UNKNOWN), packetLength:12, \
         bufferLength:8]",
    );
    validate(
        &[0xA0, 210, 0, 1, 0, 0, 0, 5],
        "invalid padding length [packetType:210 (UNKNOWN), packetLength:8, bufferLength:8]",
    );
}

/// It does not report more often than it should, even if the connection is lost in the meantime.
#[test]
fn reports_after_a_reconnection() {
    let mut tester = Tester::with_consumer("video/VP8");
    let transport = tester.transport("send");
    let is_report =
        |packet: &rtcp::Packet| matches!(packet, rtcp::Packet::ReceiverReport(_)).then_some(());

    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.wait_for(is_report);

    let reported_at_us = tester.now_us;

    for connected in [false, true] {
        tester
            .router
            .transport_connected_changed(transport, connected, tester.now_us);
        tester.router.settle(tester.now_us);
        tester.router.schedule_transport(transport);
    }

    tester.wait_for(is_report);
    // The first one would be after 500 ms.
    assert!(tester.now_us - reported_at_us >= 1_000_000 * 100 / 115);
}
