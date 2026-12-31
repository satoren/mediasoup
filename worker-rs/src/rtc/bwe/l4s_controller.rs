//! Response to the congestion marks of the routers that support L4S.
//!
//! They mark packets as soon as a queue starts building up, long before the delay is noticed. So
//! marks are frequent, and the response must be proportional to how many they are (RFC 9331, section
//! 4.3), as in DCTCP (RFC 8257) and TCP Prague.

use super::types::PacketResult;
use crate::rtc::ecn::Ecn;

/// Weight of each round in the average fraction of marked packets.
const GAIN: f64 = 1.0 / 16.0;
/// Shortest round, so that flows with a low RTT do not react more often than the others.
const MIN_ROUND_US: i64 = 25_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum L4sResponse {
    /// The bitrate must be multiplied by this factor.
    Reduce(f64),
    /// There were marks in the previous round but not in this one.
    Recovered,
}

/// It works in rounds of about one RTT, and it asks for one reduction at most in each.
#[derive(Debug, Clone, Default)]
pub(crate) struct L4sController {
    /// Average fraction of marked packets. `None` until some is marked.
    alpha: Option<f64>,
    round_start_us: Option<i64>,
    marked_bytes: usize,
    received_bytes: usize,
    /// Whether there were marks in the previous round.
    was_marked: bool,
}

impl L4sController {
    pub(crate) fn feedback_received(
        &mut self,
        packets: &[PacketResult],
        rtt_us: i64,
        now_us: i64,
    ) -> Option<L4sResponse> {
        for packet in packets {
            // NOTE: Those that were not sent as ECT(1) are not marked by L4S routers.
            if packet.received && packet.sent_packet.ecn == Ecn::Ect1 {
                self.received_bytes += packet.sent_packet.size;

                if packet.ecn == Ecn::Ce {
                    self.marked_bytes += packet.sent_packet.size;
                }
            }
        }

        let round_start_us = *self.round_start_us.get_or_insert(now_us);

        if now_us - round_start_us < rtt_us.max(MIN_ROUND_US) {
            return None;
        }

        if self.received_bytes == 0 {
            // Packets may be no longer sent as ECT(1), so nothing else would be known about it.
            self.round_start_us = Some(now_us);
            self.was_marked = false;

            return None;
        }

        let fraction = self.marked_bytes as f64 / self.received_bytes as f64;
        let is_marked = self.marked_bytes > 0;

        self.round_start_us = Some(now_us);
        self.received_bytes = 0;
        self.marked_bytes = 0;

        // The rounds before the first mark tell nothing about how congested the link is, and taking
        // them into account would make the first response too weak.
        let alpha = match self.alpha {
            Some(alpha) => alpha + GAIN * (fraction - alpha),
            None if is_marked => fraction,
            None => return None,
        };
        let was_marked = std::mem::replace(&mut self.was_marked, is_marked);

        self.alpha = Some(alpha);

        if is_marked {
            Some(L4sResponse::Reduce(1.0 - alpha / 2.0))
        } else {
            was_marked.then_some(L4sResponse::Recovered)
        }
    }

    /// Whether the link is congested according to the last packets.
    pub(crate) fn is_congested(&self) -> bool {
        self.was_marked || self.marked_bytes > 0
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::SentPacket;
    use super::*;
    use L4sResponse::{Recovered, Reduce};

    const START_US: i64 = 100_000_000;
    const RTT_US: i64 = 50_000;

    /// 10 packets, being marked the given number of them.
    fn packets(num_marked: usize) -> Vec<PacketResult> {
        (0..10)
            .map(|index| PacketResult {
                sent_packet: SentPacket {
                    size: 1000,
                    ecn: Ecn::Ect1,
                    ..Default::default()
                },
                received: true,
                receive_time_us: Some(START_US),
                ecn: if index < num_marked {
                    Ecn::Ce
                } else {
                    Ecn::Ect1
                },
            })
            .collect()
    }

    /// Gives a whole round in each step.
    fn run(controller: &mut L4sController, marks: &[usize]) -> Vec<Option<L4sResponse>> {
        controller.feedback_received(&[], RTT_US, START_US);

        marks
            .iter()
            .enumerate()
            .map(|(index, num_marked)| {
                controller.feedback_received(
                    &packets(*num_marked),
                    RTT_US,
                    START_US + (index as i64 + 1) * RTT_US,
                )
            })
            .collect()
    }

    #[test]
    fn the_response_depends_on_the_marks() {
        let mut controller = L4sController::default();

        assert_eq!(
            run(&mut controller, &[0, 0, 5, 0, 0, 5]),
            [
                None,
                None,
                Some(Reduce(0.75)),
                Some(Recovered),
                None,
                Some(Reduce(
                    1.0 - (0.5 * (15.0f64 / 16.0).powi(3) + 0.5 / 16.0) / 2.0
                )),
            ]
        );
        // Everything is marked.
        assert_eq!(
            run(&mut L4sController::default(), &[10, 10]),
            [Some(Reduce(0.5)), Some(Reduce(0.5))]
        );
    }

    #[test]
    fn one_response_per_round() {
        let mut controller = L4sController::default();
        let mut responses = Vec::new();

        for step in 0..=20 {
            let now_us = START_US + step * 10_000;

            if controller
                .feedback_received(&packets(1), RTT_US, now_us)
                .is_some()
            {
                responses.push(now_us - START_US);
            }

            assert!(controller.is_congested());
        }

        assert_eq!(responses, [50_000, 100_000, 150_000, 200_000]);

        // The RTT may be unknown.
        let mut controller = L4sController::default();

        controller.feedback_received(&packets(1), 0, START_US);
        assert_eq!(
            controller.feedback_received(&packets(1), 0, START_US + MIN_ROUND_US - 1),
            None
        );
        assert!(controller
            .feedback_received(&packets(1), 0, START_US + MIN_ROUND_US)
            .is_some());
    }

    #[test]
    fn congestion_ends_if_packets_are_not_marked_anymore() {
        let mut controller = L4sController::default();
        let mut not_ect = packets(0);

        for packet in &mut not_ect {
            packet.sent_packet.ecn = Ecn::NotEct;
            packet.ecn = Ecn::NotEct;
        }

        assert_eq!(run(&mut controller, &[10]), [Some(Reduce(0.5))]);
        assert!(controller.is_congested());

        for (now_us, is_congested) in [(2 * RTT_US - 1, true), (2 * RTT_US, false)] {
            assert_eq!(
                controller.feedback_received(&not_ect, RTT_US, START_US + now_us),
                None
            );
            assert_eq!(controller.is_congested(), is_congested);
        }
    }

    #[test]
    fn other_packets_are_ignored() {
        let mut controller = L4sController::default();
        let mut packets = packets(10);

        for (index, packet) in packets.iter_mut().enumerate() {
            if index % 2 == 0 {
                packet.sent_packet.ecn = Ecn::NotEct;
            } else {
                packet.received = false;
            }
        }

        for step in 0..10 {
            assert_eq!(
                controller.feedback_received(&packets, RTT_US, START_US + step * RTT_US),
                None
            );
        }

        assert!(!controller.is_congested());
    }
}
