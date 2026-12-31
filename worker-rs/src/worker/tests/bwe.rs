//! Bandwidth estimation of a whole WebRtcTransport.

use super::media::{key_frame, Remote, RemoteKind, CONSUMER_SSRC, EXTENSIONS, PRODUCER_SSRC};
use super::*;
use crate::rtc::bwe::receiver_transport_congestion_controller::{
    ReceivedRtpPacket, ReceiverTransportCongestionController,
};
use crate::rtc::consts::BWE_PROBE_RTP_SSRC;
use crate::rtc::ecn::Ecn;
use crate::rtc::producer::mapped_extension_id;
use crate::rtc::rtcp::{DlrrSubBlock, ExtendedReport};
use crate::rtc::rtp::packet::Extension;
use rtc::rtp::types::{RtpHeaderExtensionUriType as Uri, RtpParametersType};
use rtc::transport_types::TraceEventType;
use rtc::TransportTraceInfo as TraceInfo;

/// Bitrate of the sent media is about 1 Mbps.
const PACKET_LEN: usize = 1100;
const PACKET_INTERVAL: Duration = Duration::from_millis(8);

/// RFC 8888.
const CCFB: &str = "ack ccfb";

const WEB_RTC: RemoteKind = RemoteKind::WebRtc(Protocol::Udp);

fn set_max_outgoing(bitrate: u64) -> Request {
    Request::TransportSetMaxOutgoingBitrate(Box::new(rtc::TransportSetMaxOutgoingBitrateRequest {
        max_outgoing_bitrate: bitrate,
    }))
}

fn set_min_outgoing(bitrate: u64) -> Request {
    Request::TransportSetMinOutgoingBitrate(Box::new(rtc::TransportSetMinOutgoingBitrateRequest {
        min_outgoing_bitrate: bitrate,
    }))
}

fn set_max_incoming(bitrate: u64) -> Request {
    Request::TransportSetMaxIncomingBitrate(Box::new(rtc::TransportSetMaxIncomingBitrateRequest {
        max_incoming_bitrate: bitrate,
    }))
}

/// Media sent through a Consumer, whose feedback is generated as a browser does.
struct Sender {
    tester: Tester,
    remote: Remote,
    feedback: ReceiverTransportCongestionController,
    seq: u16,
    last_sent_at: Instant,
    probation_packets: usize,
    /// Whether that extension was negotiated. If not, it may be there but it means nothing.
    has_transport_cc: bool,
    /// Mark seen by the receiver, if it is not the one with which each packet arrives.
    mark: Option<Ecn>,
    /// Marks with which the last packets arrived.
    received_marks: Vec<Ecn>,
}

impl Sender {
    fn new(kind: RemoteKind, bwe_feedback: &str) -> Self {
        Self::with_l4s(kind, bwe_feedback, true)
    }

    fn with_l4s(kind: RemoteKind, bwe_feedback: &str, enable_l4s: bool) -> Self {
        let (mut tester, remote) = Tester::with_remote(
            kind,
            rtc::TransportOptions {
                initial_available_outgoing_bitrate: Some(300_000),
                enable_l4s,
                ..Default::default()
            },
        );

        for events in [
            vec![],
            vec![
                TraceEventType::Bwe,
                TraceEventType::Probation,
                TraceEventType::Bwe,
            ],
        ] {
            tester.ok(
                "t",
                Request::TransportEnableTraceEvent(Box::new(
                    rtc::TransportEnableTraceEventRequest { events },
                )),
            );
        }

        assert_eq!(
            tester.transport_base_dump("t").trace_event_types,
            [
                types::TransportTraceEventType::Bwe,
                types::TransportTraceEventType::Probation
            ]
        );
        // There is no need of it until something is sent.
        assert_eq!(tester.transport_stats("t").available_outgoing_bitrate, None);
        tester.produce("direct", bwe_feedback);
        tester.consume("t", "pdirect", RtpParametersType::Simple, bwe_feedback);
        assert_eq!(
            tester.transport_stats("t").available_outgoing_bitrate,
            Some(300_000)
        );

        let mut feedback = ReceiverTransportCongestionController::new(1200, 1);

        if bwe_feedback == CCFB {
            feedback.set_ccfb(true, 0);
        }

        Self {
            tester,
            remote,
            feedback,
            has_transport_cc: bwe_feedback == "transport-cc",
            mark: None,
            received_marks: Vec::new(),
            seq: 0,
            last_sent_at: Instant::now(),
            probation_packets: 0,
        }
    }

    /// Closes the connection of the remote side.
    fn disconnect(&mut self) {
        let Remote::WebRtc(client) = &mut self.remote else {
            panic!("not a WebRtcTransport");
        };
        let dump = self.tester.web_rtc_dump("t");

        client.change_socket(&dump, Protocol::Tcp);
        self.tester.run_until(|tester| {
            (tester.web_rtc_dump("t").ice_state == types::IceState::Disconnected).then_some(())
        });
    }

    fn reconnect(&mut self) {
        let Remote::WebRtc(client) = &mut self.remote else {
            panic!("not a WebRtcTransport");
        };

        client.bind();
        self.tester.run_until(|tester| {
            (tester.web_rtc_dump("t").ice_state == types::IceState::Completed).then_some(())
        });
    }

    /// Goes on sending until the closure, called after each iteration, returns `true`.
    fn run_until(&mut self, mut condition: impl FnMut(&mut Tester) -> bool) {
        let mapping = {
            let id = |uri| {
                EXTENSIONS
                    .iter()
                    .find(|(other, _)| *other == uri)
                    .unwrap()
                    .1
            };

            (id(Uri::AbsSendTime), id(Uri::TransportWideCc01))
        };
        let Self {
            tester,
            remote,
            feedback,
            seq,
            last_sent_at,
            probation_packets,
            has_transport_cc,
            mark,
            received_marks,
        } = self;

        tester.run_until(|tester| {
            if last_sent_at.elapsed() >= PACKET_INTERVAL {
                *last_sent_at = Instant::now();
                *seq += 1;
                tester.send_through_direct(&key_frame(*seq, PACKET_LEN));
            }

            remote.process();

            let now_us = tester.worker.shared.clock.now_us();
            // They are unknown in a WebRtcTransport, as if the path removed them.
            let mut marks = match remote {
                Remote::Plain { marks, .. } => std::mem::take(marks),
                Remote::WebRtc(_) => Vec::new(),
            }
            .into_iter();

            for packet in std::mem::take(&mut remote.srtp().rtp) {
                let received_mark = marks.next().unwrap_or_default();
                let ecn = mark.unwrap_or(received_mark);

                received_marks.push(received_mark);

                if packet.ssrc() == BWE_PROBE_RTP_SSRC {
                    assert_eq!(packet.payload_type(), 127);
                    *probation_packets += 1;
                } else {
                    assert_eq!(packet.ssrc(), CONSUMER_SSRC);
                }

                feedback.receive_rtp_packet(
                    &ReceivedRtpPacket {
                        ssrc: packet.ssrc(),
                        sequence_number: packet.sequence_number(),
                        marker: packet.has_marker(),
                        ecn,
                        is_video: true,
                        len: packet.len(),
                        payload_len: packet.payload_len(),
                        wide_sequence_number: packet
                            .extension(mapping.1)
                            .filter(|_| *has_transport_cc)
                            .map(|value| u16::from_be_bytes(value.try_into().unwrap())),
                        abs_send_time: packet
                            .extension(mapping.0)
                            .map(|value| u32::from_be_bytes([0, value[0], value[1], value[2]])),
                    },
                    now_us,
                    now_us,
                );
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

            condition(tester).then_some(())
        });
    }
}

#[test]
fn outgoing_bitrate_of_a_web_rtc_transport() {
    check_outgoing_bitrate(WEB_RTC, "transport-cc");
}

#[test]
fn outgoing_bitrate_of_a_web_rtc_transport_with_ccfb() {
    check_outgoing_bitrate(WEB_RTC, CCFB);
}

#[test]
fn outgoing_bitrate_of_a_plain_transport() {
    check_outgoing_bitrate(RemoteKind::Plain { rtcp_mux: false }, "transport-cc");
}

#[test]
fn outgoing_bitrate_of_a_plain_transport_with_ccfb() {
    check_outgoing_bitrate(RemoteKind::Plain { rtcp_mux: false }, CCFB);
}

fn check_outgoing_bitrate(kind: RemoteKind, bwe_feedback: &str) {
    let mut sender = Sender::new(kind, bwe_feedback);

    // The path is much better than the initial bitrate, which is found out by probing.
    sender.run_until(|tester| {
        tester
            .transport_stats("t")
            .available_outgoing_bitrate
            .unwrap()
            > 600_000
    });
    assert!(sender.probation_packets > 0);

    let stats = sender.tester.transport_stats("t");

    assert!(stats.probation_rtp_bytes_sent > 0);
    assert!(stats.rtp_bytes_sent > 0);
    assert_eq!(stats.ccfb_messages_received > 0, bwe_feedback == CCFB);
    assert_eq!(stats.ccfb_messages_sent, 0);

    let traces: Vec<_> = sender
        .tester
        .take_notifications("t")
        .into_iter()
        .filter_map(|body| match body {
            Notification::TransportTrace(trace) => Some(*trace),
            _ => None,
        })
        .collect();
    let mut num_probation = 0;
    let mut last_available = 0;

    for trace in traces {
        assert_eq!(
            trace.direction,
            rtc::transport_types::TraceDirection::DirectionOut
        );

        match trace.info.unwrap() {
            TraceInfo::TransportProbationTraceInfo(info) => {
                assert_eq!(trace.type_, TraceEventType::Probation);
                assert_eq!(info.rtp_packet.ssrc, BWE_PROBE_RTP_SSRC);
                assert_eq!(info.rtp_packet.mid.as_deref(), Some("probator"));
                num_probation += 1;
            }
            TraceInfo::TransportBweTraceInfo(info) => {
                assert_eq!(trace.type_, TraceEventType::Bwe);
                assert_eq!(
                    (info.min_bitrate, info.max_bitrate),
                    (30_000, 1_000_000_000)
                );
                last_available = info.available_bitrate;
            }
        }
    }

    // Some may have not arrived yet.
    assert!(num_probation >= sender.probation_packets);
    assert!(last_available > 300_000);

    // The limits are applied with the next estimate, and told in the trace events.
    for (request, expected) in [
        (set_max_outgoing(200_000), (30_000, 200_000)),
        (set_min_outgoing(100_000), (100_000, 200_000)),
        // The maximum is raised.
        (set_min_outgoing(250_000), (250_000, 250_000)),
        // There is no limit anymore.
        (set_min_outgoing(0), (30_000, 250_000)),
        (set_max_outgoing(0), (30_000, 1_000_000_000)),
    ] {
        sender.tester.ok("t", request);
        sender.tester.take_sent();

        let available = |tester: &mut Tester| {
            tester
                .transport_stats("t")
                .available_outgoing_bitrate
                .unwrap()
        };

        assert!(available(&mut sender.tester) >= expected.0);
        sender.run_until(|tester| available(tester) <= expected.1);

        for body in sender.tester.take_notifications("t") {
            if let Notification::TransportTrace(trace) = body {
                if let Some(TraceInfo::TransportBweTraceInfo(info)) = trace.info {
                    assert_eq!((info.min_bitrate, info.max_bitrate), expected);
                }
            }
        }
    }
}

/// The Worker marks its packets, and it reacts to what the path does with them.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
#[test]
fn marks_of_the_sent_packets() {
    let available = |tester: &mut Tester| {
        tester
            .transport_stats("t")
            .available_outgoing_bitrate
            .unwrap()
    };
    let mut sender = Sender::new(RemoteKind::Plain { rtcp_mux: true }, CCFB);

    sender.run_until(|tester| available(tester) > 600_000);
    assert!(sender.probation_packets > 0);
    assert!(sender.received_marks.iter().all(|mark| *mark == Ecn::Ect1));

    // There is congestion.
    sender.mark = Some(Ecn::Ce);
    sender.run_until(|tester| available(tester) < 200_000);
    // The path removes the marks.
    sender.mark = Some(Ecn::NotEct);

    let num_received = sender.tester.transport_stats("t").ccfb_messages_received;

    sender
        .run_until(|tester| tester.transport_stats("t").ccfb_messages_received > num_received + 5);
    sender.received_marks.clear();
    sender
        .run_until(|tester| tester.transport_stats("t").ccfb_messages_received > num_received + 10);
    assert!(!sender.received_marks.is_empty());
    assert!(sender
        .received_marks
        .iter()
        .all(|mark| *mark == Ecn::NotEct));

    // There is nothing to be done with the marks if they are not reported. Besides it must be enabled.
    for (bwe_feedback, enable_l4s) in [("transport-cc", true), (CCFB, false)] {
        let mut sender = Sender::with_l4s(
            RemoteKind::Plain { rtcp_mux: true },
            bwe_feedback,
            enable_l4s,
        );

        sender.run_until(|tester| tester.transport_stats("t").rtp_bytes_sent > 20_000);
        assert!(!sender.received_marks.is_empty());
        assert!(sender
            .received_marks
            .iter()
            .all(|mark| *mark == Ecn::NotEct));
    }
}

/// L4S routers would mark the bursts. If the marks do not arrive, there is no need of it.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
#[test]
fn bursts_are_paced() {
    const NUM_PACKETS: usize = 50;

    let mut sender = Sender::new(RemoteKind::Plain { rtcp_mux: true }, CCFB);
    let burst = |sender: &mut Sender| {
        sender.remote.srtp().rtp.clear();

        for _ in 0..NUM_PACKETS {
            sender.seq += 1;
            sender
                .tester
                .send_through_direct(&key_frame(sender.seq, PACKET_LEN));
        }

        sender.tester.take_sent();
    };

    sender.run_until(|tester| {
        tester
            .transport_stats("t")
            .available_outgoing_bitrate
            .unwrap()
            > 600_000
    });
    burst(&mut sender);

    let started_at = Instant::now();
    let mut sequence_numbers = Vec::new();
    let Sender { tester, remote, .. } = &mut sender;

    tester.run_until(|_| {
        remote.process();
        sequence_numbers.extend(
            std::mem::take(&mut remote.srtp().rtp)
                .iter()
                .filter(|packet| packet.ssrc() == CONSUMER_SSRC)
                .map(Packet::sequence_number),
        );

        (sequence_numbers.len() >= NUM_PACKETS).then_some(())
    });

    // They do not wait for longer than 250 ms or so, no matter the bitrate.
    assert!(started_at.elapsed() > Duration::from_millis(50));
    assert!(sequence_numbers.is_sorted());

    // Those of a Consumer that is closed in the meantime are forgotten.
    burst(&mut sender);
    sender.tester.ok(
        "t",
        Request::TransportCloseConsumer(Box::new(rtc::TransportCloseConsumerRequest {
            consumer_id: "ct".to_owned(),
        })),
    );
    sender.tester.run_for_a_while();
}

#[test]
fn outgoing_bitrate_with_remb() {
    let mut sender = Sender::new(WEB_RTC, "goog-remb");
    let remb = |bitrate| rtcp::Remb {
        sender_ssrc: 1,
        media_ssrc: 0,
        bitrate,
        ssrcs: vec![CONSUMER_SSRC],
    };

    // The receiver has the last word.
    sender.remote.send_rtcp(remb(150_000));
    sender.tester.run_until(|tester| {
        (tester.transport_stats("t").available_outgoing_bitrate == Some(150_000)).then_some(())
    });

    // Feedback that was not negotiated is ignored.
    let mut feedback = ReceiverTransportCongestionController::new(1200, 1);

    for seq in 0..10 {
        feedback.receive_rtp_packet(
            &ReceivedRtpPacket {
                ssrc: CONSUMER_SSRC,
                sequence_number: seq,
                marker: true,
                ecn: Ecn::NotEct,
                is_video: true,
                len: 1000,
                payload_len: 900,
                wide_sequence_number: Some(seq),
                abs_send_time: None,
            },
            1000 * i64::from(seq),
            0,
        );
    }

    feedback.handle_timeout(1_000_000);

    while let Some(packet) = feedback.poll_event() {
        sender.remote.send_rtcp(packet);
    }

    sender.tester.run_for_a_while();
    assert_eq!(
        sender
            .tester
            .transport_stats("t")
            .available_outgoing_bitrate,
        Some(150_000)
    );
}

#[test]
fn nothing_is_sent_while_disconnected() {
    let mut sender = Sender::new(RemoteKind::WebRtc(Protocol::Tcp), "transport-cc");

    sender.run_until(|tester| tester.transport_stats("t").rtp_bytes_sent > 20_000);
    sender.disconnect();

    let stats = sender.tester.transport_stats("t");

    for seq in 0..10 {
        sender
            .tester
            .send_through_direct(&key_frame(sender.seq + seq, PACKET_LEN));
    }

    sender.tester.run_for_a_while();

    let new_stats = sender.tester.transport_stats("t");

    assert_eq!(new_stats.rtp_bytes_sent, stats.rtp_bytes_sent);
    assert_eq!(
        new_stats.probation_rtp_bytes_sent,
        stats.probation_rtp_bytes_sent
    );
    // It remembers what it knew.
    assert_eq!(
        new_stats.available_outgoing_bitrate,
        stats.available_outgoing_bitrate
    );
    sender.seq += 10;

    // It goes on through the new path.
    sender.reconnect();
    sender.remote.srtp().rtp.clear();
    sender.run_until(|tester| {
        tester.transport_stats("t").rtp_bytes_sent > stats.rtp_bytes_sent + 20_000
    });
}

/// Sends packets of a Producer and returns the first packet of the wanted kind sent by the Worker.
fn receive_feedback<R>(
    tester: &mut Tester,
    remote: &mut Remote,
    seq: &mut u16,
    find: impl Fn(&rtcp::Packet) -> Option<R>,
) -> R {
    remote.srtp().rtcp.clear();

    tester.run_until(|tester| {
        let abs_send_time =
            crate::utils::time::us_to_abs_send_time(tester.worker.shared.clock.now_us())
                .to_be_bytes();
        let mut packet = key_frame(*seq, 1000);

        assert!(packet.set_extensions(&[
            Extension {
                uri: Uri::AbsSendTime,
                id: mapped_extension_id::ABS_SEND_TIME,
                value: &abs_send_time[1..],
            },
            Extension {
                uri: Uri::TransportWideCc01,
                id: mapped_extension_id::TRANSPORT_WIDE_CC_01,
                value: &seq.to_be_bytes(),
            },
        ]));
        *seq += 1;
        remote.send_rtp(&packet);
        remote.process();
        remote.srtp().rtcp.iter().find_map(&find)
    })
}

#[test]
fn incoming_bitrate_with_remb() {
    let (mut tester, mut remote) = Tester::with_remote(WEB_RTC, rtc::TransportOptions::default());
    let mut seq = 1;
    let remb = |packet: &rtcp::Packet| match packet {
        rtcp::Packet::Remb(remb) => Some(remb.clone()),
        _ => None,
    };

    tester.produce("t", "goog-remb");
    tester.ok("t", set_max_incoming(200_000));
    assert_eq!(
        receive_feedback(&mut tester, &mut remote, &mut seq, remb).bitrate,
        200_000
    );

    // Its own estimate, which has a limit as well.
    let available = tester.run_until(|tester| {
        receive_feedback(tester, &mut remote, &mut seq, remb);
        tester.transport_stats("t").available_incoming_bitrate
    });

    assert!(available > 0);

    // It asks for the round trip time.
    let (own_ssrc, reference_time) =
        receive_feedback(&mut tester, &mut remote, &mut seq, |packet| match packet {
            rtcp::Packet::Xr(xr) => xr.reports.iter().find_map(|report| match report {
                ExtendedReport::ReceiverReferenceTime(ntp) => Some((xr.ssrc, *ntp)),
                _ => None,
            }),
            _ => None,
        });
    let sub_block = |ssrc| DlrrSubBlock {
        ssrc,
        last_receiver_report: reference_time.to_compact(),
        delay_since_last_receiver_report: 0,
    };

    assert_eq!(tester.transport_stats("t").round_trip_time, None);

    // Answers to others are ignored.
    for (ssrc, is_known) in [(own_ssrc + 1, false), (own_ssrc, true)] {
        remote.send_rtcp(rtcp::Xr {
            ssrc: 1,
            reports: vec![ExtendedReport::Dlrr(vec![sub_block(ssrc)])],
        });

        let packets_received = tester.transport_stats("t").packets_received;

        tester.run_until(|tester| {
            (tester.transport_stats("t").packets_received > packets_received).then_some(())
        });
        assert_eq!(
            tester.transport_stats("t").round_trip_time.is_some(),
            is_known
        );
    }

    let packet = receive_feedback(&mut tester, &mut remote, &mut seq, |packet| {
        remb(packet).filter(|remb| !remb.ssrcs.is_empty())
    });

    assert_eq!(packet.ssrcs, [PRODUCER_SSRC]);
    assert!(packet.bitrate <= 200_000);
}

#[test]
fn incoming_media_with_transport_cc() {
    let (mut tester, mut remote) = Tester::with_remote(WEB_RTC, rtc::TransportOptions::default());
    let mut seq = 1;

    tester.produce("t", "transport-cc");
    // It cannot be told to the remote side.
    tester.logs.clear();
    tester.ok("t", set_max_incoming(200_000));
    assert!(tester.has_logged(
        "cannot apply maximum incoming bitrate since remote peer does not support REMB"
    ));

    let (base, count) =
        receive_feedback(&mut tester, &mut remote, &mut seq, |packet| match packet {
            rtcp::Packet::TransportWideCc(feedback) => Some((
                feedback.base_sequence_number(),
                feedback.packet_status_count(),
            )),
            _ => None,
        });

    assert_eq!(base, 1);
    assert!(count >= 1 && count < seq);
    // It is the remote side who knows it.
    assert_eq!(tester.transport_stats("t").available_incoming_bitrate, None);
}

#[test]
fn incoming_media_with_ccfb() {
    for kind in [WEB_RTC, RemoteKind::Plain { rtcp_mux: false }] {
        let (mut tester, mut remote) = Tester::with_remote(kind, rtc::TransportOptions::default());
        let mut seq = 1;
        let mut is_marked = false;

        if let Remote::Plain { socket, .. } = &remote {
            is_marked = cfg!(any(
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd"
            ));
            socket2::SockRef::from(socket)
                .set_tos_v4(Ecn::Ce.to_bits().into())
                .unwrap();
        }

        tester.produce("t", CCFB);

        let (ssrc, packets) =
            receive_feedback(&mut tester, &mut remote, &mut seq, |packet| match packet {
                rtcp::Packet::Ccfb(feedback) => Some((
                    feedback.streams[0].ssrc,
                    feedback.streams[0].packets().collect::<Vec<_>>(),
                )),
                _ => None,
            });

        assert_eq!(ssrc, PRODUCER_SSRC);
        assert_eq!(packets[0].0, 1);

        for (sequence_number, arrival) in packets {
            assert!(sequence_number < seq);
            assert_eq!(
                arrival.unwrap().ecn,
                if is_marked { Ecn::Ce } else { Ecn::NotEct }
            );
        }

        let stats = tester.transport_stats("t");

        assert!(stats.ccfb_messages_sent > 0);
        assert_eq!(stats.ccfb_messages_received, 0);
        // It is the remote side who knows it.
        assert_eq!(stats.available_incoming_bitrate, None);
    }
}
