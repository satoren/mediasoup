//! Conversion of transport-cc feedback into results of the sent packets.

use super::send_packet_history::SendPacketHistory;
use super::types::{PacketResult, TransportPacketsFeedback};
use crate::logger::ms_debug_tag;
use crate::rtc::rtcp::TransportWideCc;

const MS_CLASS: &str = "RTC::BWE::FeedbackAdapter";

/// Arrival times come from the remote clock and their base time wraps. The first feedback is anchored
/// to the time at which it was received, and the others advance that anchor.
#[derive(Debug, Clone, Default)]
pub(crate) struct FeedbackAdapter {
    current_offset_us: i64,
    last_base_time_us: Option<i64>,
}

impl FeedbackAdapter {
    /// `None` if none of its packets is in the history or if it has no receive deltas.
    pub(crate) fn process(
        &mut self,
        feedback: &TransportWideCc,
        history: &mut SendPacketHistory,
        received_at_us: i64,
    ) -> Option<TransportPacketsFeedback> {
        if feedback.packet_status_count() == 0 || !feedback.has_deltas() {
            ms_debug_tag!(
                Bwe,
                "ProcessTransportWideCcFeedback",
                "feedback without packets or receive deltas"
            );

            return None;
        }

        self.current_offset_us = match self.last_base_time_us {
            None => received_at_us,
            Some(last_base_time_us) => {
                let base_delta_us = feedback.base_delta_us(last_base_time_us);

                if base_delta_us < -self.current_offset_us {
                    ms_debug_tag!(
                        Bwe,
                        "ProcessTransportWideCcFeedback",
                        "base time of the feedback moved too far back, anchoring it again [baseDelta:{base_delta_us} us]"
                    );

                    received_at_us
                } else {
                    self.current_offset_us + base_delta_us
                }
            }
        };
        self.last_base_time_us = Some(feedback.base_time_us());

        let base_sequence_number = history.unwrap_sequence_number(feedback.base_sequence_number());
        let mut packets = Vec::new();

        for run in feedback.packet_runs() {
            let first = base_sequence_number + run.offsets.start as i64;
            let end = base_sequence_number + run.offsets.end as i64;

            match run.received_us {
                Some(since_base_us) => {
                    packets.extend(history.retrieve_packet(first).map(|sent_packet| {
                        PacketResult {
                            sent_packet,
                            received: true,
                            receive_time_us: Some(self.current_offset_us + since_base_us),
                            ..Default::default()
                        }
                    }));
                }
                None => {
                    packets.extend(history.report_lost(first..end).into_iter().map(
                        |sent_packet| PacketResult {
                            sent_packet,
                            ..Default::default()
                        },
                    ));
                }
            }
        }

        if packets.len() < usize::from(feedback.packet_status_count()) {
            ms_debug_tag!(
                Bwe,
                "ProcessTransportWideCcFeedback",
                "ignoring {} of the {} reported packets, which are unknown or were already reported",
                usize::from(feedback.packet_status_count()) - packets.len(),
                feedback.packet_status_count()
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
    use crate::rtc::rtcp::transport_wide_cc::{BASE_TIME_TICK_US, TIME_WRAP_PERIOD_US};
    use crate::rtc::rtcp::{Packet, TransportWideCcBuilder};

    const START_US: i64 = 100_000_000;
    const REMOTE_US: i64 = 1_000_000_000_000;

    /// History with packets sent at the given times after the start.
    fn history(sent_us: &[i64]) -> SendPacketHistory {
        let mut history = SendPacketHistory::default();

        for sent_us in sent_us {
            let sequence_number = history.add_packet(1000, None, START_US + sent_us);

            history.process_sent_packet(sequence_number, START_US + sent_us);
        }

        history
    }

    fn feedback(base_us: i64, received: &[(u16, i64)], include_deltas: bool) -> TransportWideCc {
        let mut builder = TransportWideCcBuilder::new(1200, include_deltas);

        builder.set_base(received.first().map_or(0, |(seq, _)| *seq), base_us);

        for (sequence_number, time_us) in received {
            assert!(builder.add_received_packet(*sequence_number, *time_us));
        }

        builder.build()
    }

    /// Sequence numbers and receive times after the start.
    fn process(
        adapter: &mut FeedbackAdapter,
        history: &mut SendPacketHistory,
        base_us: i64,
        received: &[(u16, i64)],
        received_at_us: i64,
    ) -> Option<Vec<(i64, Option<i64>)>> {
        let result = adapter.process(
            &feedback(base_us, received, true),
            history,
            START_US + received_at_us,
        )?;

        assert_eq!(result.feedback_time_us, START_US + received_at_us);

        Some(
            result
                .packets
                .iter()
                .map(|packet| {
                    (
                        packet.sent_packet.sequence_number,
                        packet.receive_time_us.map(|time_us| time_us - START_US),
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn single_feedback() {
        const SENT_US: &[i64] = &[0, 10_000, 20_000];

        for (sent_us, received, expected) in [
            (
                SENT_US,
                &[(0, 0), (1, 10_000), (2, 20_000)][..],
                Some(vec![
                    (0, Some(50_000)),
                    (1, Some(60_000)),
                    (2, Some(70_000)),
                ]),
            ),
            (
                SENT_US,
                &[(0, 0), (2, 20_000)],
                Some(vec![(0, Some(50_000)), (1, None), (2, Some(70_000))]),
            ),
            // In the order of the feedback.
            (
                SENT_US,
                &[(0, 20_000), (1, 10_000), (2, 0)],
                Some(vec![
                    (0, Some(70_000)),
                    (1, Some(60_000)),
                    (2, Some(50_000)),
                ]),
            ),
            // Those of a missing feedback are not lost.
            (SENT_US, &[(2, 0)], Some(vec![(2, Some(50_000))])),
            // Too old.
            (
                &[0, 60_010_000],
                &[(0, 0), (1, 10_000)],
                Some(vec![(1, Some(60_000))]),
            ),
            (SENT_US, &[], None),
            (SENT_US, &[(1000, 0)], None),
            (&[], &[(0, 0)], None),
        ] {
            let received: Vec<_> = received
                .iter()
                .map(|(seq, time_us)| (*seq, REMOTE_US + time_us))
                .collect();

            assert_eq!(
                process(
                    &mut FeedbackAdapter::default(),
                    &mut history(sent_us),
                    REMOTE_US,
                    &received,
                    50_000
                ),
                expected,
                "{received:?}"
            );
        }

        assert_eq!(
            FeedbackAdapter::default().process(
                &feedback(REMOTE_US, &[(0, REMOTE_US)], false),
                &mut history(&[0]),
                START_US
            ),
            None
        );
    }

    #[test]
    fn consecutive_feedbacks_share_the_timeline() {
        // Base times, being the last case the one in which it wraps around.
        for (first_us, second_us) in [
            (REMOTE_US, REMOTE_US + 128_000),
            (REMOTE_US + 128_000, REMOTE_US),
            (TIME_WRAP_PERIOD_US - BASE_TIME_TICK_US, TIME_WRAP_PERIOD_US),
        ] {
            let elapsed_us = second_us - first_us;
            let mut history = history(&[1_000_000, 1_000_000 + elapsed_us]);
            let mut adapter = FeedbackAdapter::default();

            for (seq, base_us, received_us) in [
                (0, first_us, 1_050_000),
                (1, second_us, 1_050_000 + elapsed_us),
            ] {
                assert_eq!(
                    process(
                        &mut adapter,
                        &mut history,
                        base_us,
                        &[(seq, base_us)],
                        // It does not matter.
                        1_050_000 + i64::from(seq) * 777_777
                    ),
                    Some(vec![(i64::from(seq), Some(received_us))])
                );
            }
        }
    }

    #[test]
    fn many_packets_ahead_of_the_feedback() {
        let mut history = history(&[0, 0]);
        let mut adapter = FeedbackAdapter::default();
        let mut process = |history: &mut _, seq| {
            process(&mut adapter, history, REMOTE_US, &[(seq, REMOTE_US)], 0)
        };

        assert!(process(&mut history, 1).is_some());

        for _ in 2..30_000 {
            let sequence_number = history.add_packet(1000, None, START_US);

            history.process_sent_packet(sequence_number, START_US);
        }

        assert_eq!(process(&mut history, 2), Some(vec![(2, Some(0))]));
    }

    /// A few bytes can announce thousands of lost packets, so the time taken by them must not depend on how
    /// many they are but on how many were sent.
    #[test]
    fn many_packets_never_sent() {
        const MAX_RUN: u16 = 0x1FFF;
        const NUM_RUNS: u16 = 8;

        let mut data = vec![0x80 | 15, 205, 0, 8];

        data.extend_from_slice(&[0; 8]);
        data.extend_from_slice(&0u16.to_be_bytes());
        data.extend_from_slice(&(MAX_RUN * NUM_RUNS).to_be_bytes());
        data.extend_from_slice(&[0, 0, 1, 0]);

        for _ in 0..NUM_RUNS {
            data.extend_from_slice(&MAX_RUN.to_be_bytes());
        }

        let Some((Packet::TransportWideCc(feedback), _)) = Packet::parse(&data) else {
            panic!("invalid feedback");
        };

        assert!(feedback.has_deltas());
        assert_eq!(feedback.packet_runs().count(), usize::from(NUM_RUNS));

        let mut history = history(&[0, 10_000, 20_000]);
        let mut adapter = FeedbackAdapter::default();
        let result = adapter.process(&feedback, &mut history, START_US).unwrap();

        assert_eq!(result.packets.len(), 3);
        assert!(result.packets.iter().all(|packet| !packet.received));
        // They are only told once.
        assert_eq!(adapter.process(&feedback, &mut history, START_US), None);

        // It did not change how the next ones are numbered.
        assert_eq!(history.add_packet(1000, None, START_US), 3);
        assert_eq!(
            process(&mut adapter, &mut history, REMOTE_US, &[(1, REMOTE_US)], 0).map(|it| it.len()),
            Some(1)
        );
    }
}
