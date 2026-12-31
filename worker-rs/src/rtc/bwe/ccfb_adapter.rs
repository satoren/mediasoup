//! Conversion of congestion control feedback (RFC 8888) into results of the sent packets.

use super::send_packet_history::{RtpPacketId, SendPacketHistory};
use super::types::{PacketResult, TransportPacketsFeedback};
use crate::logger::ms_debug_tag;
use crate::rtc::rtcp::Ccfb;
use crate::utils::time;

const MS_CLASS: &str = "RTC::BWE::CcfbAdapter";

/// A report older than the previous one by more than this comes from another timeline.
const MAX_REORDERING_US: i64 = 5_000_000;
/// Packets that arrived before the previous report was generated but that are reported later.
const MAX_REPORT_LAG_US: i64 = 10_000;

/// Report timestamps come from the remote clock and they wrap. The first one is anchored to the time
/// at which the feedback was received, and the others advance that anchor.
#[derive(Debug, Clone, Default)]
pub(crate) struct CcfbAdapter {
    current_offset_us: i64,
    last_report_timestamp: Option<u32>,
}

impl CcfbAdapter {
    /// `None` if there is nothing new about the packets in the history.
    pub(crate) fn process(
        &mut self,
        feedback: &Ccfb,
        history: &mut SendPacketHistory,
        received_at_us: i64,
    ) -> Option<TransportPacketsFeedback> {
        let report_delta_us = self
            .last_report_timestamp
            .replace(feedback.report_timestamp)
            .map(|last| {
                time::compact_ntp_interval_to_us(feedback.report_timestamp.wrapping_sub(last))
            })
            .filter(|delta_us| *delta_us >= -MAX_REORDERING_US);

        self.current_offset_us = match report_delta_us {
            Some(delta_us) => self.current_offset_us + delta_us,
            None => received_at_us,
        };

        // Since every packet is reported once received, it cannot have arrived long before the
        // previous report.
        let max_offset_us = report_delta_us
            .filter(|delta_us| *delta_us > 0)
            .map_or(i64::MAX, |delta_us| delta_us + MAX_REPORT_LAG_US);
        let mut num_unknown_packets = 0;
        let mut packets = Vec::new();

        for stream in &feedback.streams {
            for (sequence_number, arrival) in stream.packets() {
                let id = RtpPacketId {
                    ssrc: stream.ssrc,
                    sequence_number,
                };
                // NOTE: Packets are reported again if they are in the range of a later report, so it is
                // usual that they are not in the history anymore.
                let Some((sent_packet, is_ambiguous)) =
                    history.retrieve_rtp_packet(id, arrival.is_some())
                else {
                    num_unknown_packets += 1;

                    continue;
                };

                packets.push(PacketResult {
                    sent_packet,
                    received: arrival.is_some(),
                    receive_time_us: arrival
                        .and_then(|arrival| arrival.offset_us)
                        .filter(|_| !is_ambiguous)
                        .map(|offset_us| {
                            // Neither before it was sent.
                            let max_offset_us = max_offset_us
                                .min((received_at_us - sent_packet.send_time_us).max(0));

                            self.current_offset_us - offset_us.min(max_offset_us)
                        }),
                    ecn: arrival.map(|arrival| arrival.ecn).unwrap_or_default(),
                });
            }
        }

        if num_unknown_packets > 0 {
            ms_debug_tag!(
                Bwe,
                "Process",
                "{num_unknown_packets} reported packets are unknown or were already reported"
            );
        }

        (!packets.is_empty()).then_some(TransportPacketsFeedback {
            feedback_time_us: received_at_us,
            packets,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::ecn::Ecn;
    use crate::rtc::rtcp::{CcfbArrival, CcfbStream};

    const START_US: i64 = 100_000_000;
    const SSRC: u32 = 1111;
    const SECOND: i64 = 1_000_000;
    /// Just before the timestamps wrap.
    const REMOTE_TIMESTAMP: u32 = u32::MAX - 0x7FFF;

    fn id(sequence_number: u16) -> RtpPacketId {
        RtpPacketId {
            ssrc: SSRC,
            sequence_number,
        }
    }

    fn send(history: &mut SendPacketHistory, id: RtpPacketId, is_retransmission: bool, at_us: i64) {
        let sequence_number =
            history.add_rtp_packet(id, is_retransmission, Ecn::Ect1, 1000, None, at_us);

        history.process_sent_packet(sequence_number, at_us);
    }

    /// Packets sent every 10 milliseconds, starting with 65534.
    fn history(count: u16) -> SendPacketHistory {
        let mut history = SendPacketHistory::default();

        for index in 0..count {
            send(
                &mut history,
                id(65534u16.wrapping_add(index)),
                false,
                START_US + i64::from(index) * 10_000,
            );
        }

        history
    }

    /// `at_us` is the time of the remote clock. Arrivals are the offsets, or a negative one if the
    /// packet was lost.
    fn feedback(at_us: i64, begin: u16, offsets_us: &[i64]) -> Ccfb {
        let mut stream = CcfbStream::new(SSRC, begin);

        for offset_us in offsets_us {
            stream.push((*offset_us >= 0).then_some(CcfbArrival {
                ecn: Ecn::Ce,
                offset_us: Some(*offset_us),
            }));
        }

        Ccfb {
            sender_ssrc: 1,
            streams: vec![stream],
            report_timestamp: REMOTE_TIMESTAMP.wrapping_add((at_us * 65536 / SECOND) as u32),
        }
    }

    /// Wide sequence numbers and receive times after the start.
    fn process(
        adapter: &mut CcfbAdapter,
        history: &mut SendPacketHistory,
        feedback: &Ccfb,
        received_at_us: i64,
    ) -> Vec<(i64, Option<i64>)> {
        adapter
            .process(feedback, history, START_US + received_at_us)
            .map_or(Vec::new(), |feedback| {
                feedback
                    .packets
                    .iter()
                    .map(|packet| {
                        assert_eq!(packet.received, packet.receive_time_us.is_some());
                        assert_eq!(packet.sent_packet.ecn, Ecn::Ect1);
                        assert_eq!(
                            packet.ecn,
                            if packet.received {
                                Ecn::Ce
                            } else {
                                Ecn::NotEct
                            }
                        );

                        (
                            packet.sent_packet.sequence_number,
                            packet.receive_time_us.map(|time_us| time_us - START_US),
                        )
                    })
                    .collect()
            })
    }

    #[test]
    fn consecutive_reports_share_the_timeline() {
        let mut adapter = CcfbAdapter::default();
        let mut history = history(5);

        assert_eq!(
            process(
                &mut adapter,
                &mut history,
                &feedback(0, 65534, &[62_500, -1, 31_250]),
                SECOND
            ),
            [(0, Some(937_500)), (1, None), (2, Some(968_750))]
        );
        // When it is received does not matter. What was already reported is ignored, but if a lost
        // packet arrives later.
        assert_eq!(
            process(
                &mut adapter,
                &mut history,
                &feedback(SECOND, 65534, &[2_000_000, -1, 1_000_000, 0]),
                SECOND * 3
            ),
            [(3, Some(2_000_000))]
        );
        assert_eq!(
            process(
                &mut adapter,
                &mut history,
                &feedback(SECOND * 2, 65535, &[0]),
                SECOND * 3
            ),
            [(1, Some(3_000_000))]
        );
        assert_eq!(
            process(
                &mut adapter,
                &mut history,
                &feedback(SECOND * 2, 65535, &[0]),
                SECOND * 3
            ),
            []
        );
    }

    #[test]
    fn reordered_reports() {
        for (second_us, expected_us) in [
            // It goes back.
            (4 * SECOND, 9 * SECOND),
            // Too much, so it starts again.
            (-SECOND, 20 * SECOND),
        ] {
            let mut adapter = CcfbAdapter::default();
            let mut history = history(2);

            process(
                &mut adapter,
                &mut history,
                &feedback(5 * SECOND, 65534, &[0]),
                10 * SECOND,
            );
            assert_eq!(
                process(
                    &mut adapter,
                    &mut history,
                    &feedback(second_us, 65535, &[0]),
                    20 * SECOND
                ),
                [(1, Some(expected_us))]
            );
        }
    }

    #[test]
    fn wrong_offsets_are_limited() {
        let mut adapter = CcfbAdapter::default();
        let mut history = history(4);

        // It cannot arrive before it was sent.
        assert_eq!(
            process(
                &mut adapter,
                &mut history,
                &feedback(0, 65534, &[2 * SECOND]),
                100_000
            ),
            [(0, Some(0))]
        );
        // Neither too long before the previous report.
        assert_eq!(
            process(
                &mut adapter,
                &mut history,
                &feedback(SECOND, 65535, &[1_500_000]),
                2 * SECOND
            ),
            [(1, Some(90_000))]
        );
    }

    #[test]
    fn unknown_arrival_times() {
        let mut history = history(2);
        let mut feedback = feedback(0, 65534, &[]);

        feedback.streams[0].push(Some(CcfbArrival {
            ecn: Ecn::Ect1,
            offset_us: None,
        }));
        // Sent again without RTX.
        send(&mut history, id(65535), true, START_US);
        feedback.streams[0].push(Some(CcfbArrival {
            ecn: Ecn::Ect1,
            offset_us: Some(0),
        }));

        let result = CcfbAdapter::default()
            .process(&feedback, &mut history, START_US)
            .unwrap();

        assert_eq!(result.packets.len(), 2);
        assert!(result
            .packets
            .iter()
            .all(|packet| packet.received && packet.receive_time_us.is_none()));
        assert_eq!(result.received_packets(), []);
    }

    #[test]
    fn unknown_packets() {
        for feedback in [
            feedback(0, 0, &[]),
            feedback(0, 100, &[0, -1]),
            Ccfb {
                streams: Vec::new(),
                ..feedback(0, 0, &[])
            },
        ] {
            assert_eq!(
                CcfbAdapter::default().process(&feedback, &mut history(2), START_US),
                None
            );
        }
    }
}
