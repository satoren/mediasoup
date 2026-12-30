//! Generation of transport-cc feedback, so that the remote sender can estimate the bandwidth.

use crate::rtc::rate_calculator::RateCalculator;
use crate::rtc::rtcp::{TransportWideCc, TransportWideCcBuilder};
use std::collections::BTreeMap;

const MIN_SEND_INTERVAL_US: i64 = 50_000;
const MAX_SEND_INTERVAL_US: i64 = 250_000;
const DEFAULT_SEND_INTERVAL_US: i64 = 100_000;
/// IPv4, UDP, SRTP and an average report of 30 bytes.
const FEEDBACK_PACKET_OVERHEAD: i64 = 20 + 8 + 10 + 30;
/// Fraction of the incoming bitrate that may be used by the feedback.
const FEEDBACK_BITRATE_FRACTION: f64 = 0.05;
const INCOMING_BITRATE_WINDOW_US: i64 = 2_500_000;
/// How long arrival times are kept.
const PACKET_ARRIVAL_TIME_WINDOW_US: i64 = 500_000;
/// Maximum number of lost packets before the first received one in a feedback.
const MAX_MISSING_PACKETS: i64 = 0x7FFE;
/// Half of the sequence number space.
const MAX_SEQUENCE_NUMBER_DISTANCE: i64 = 0x8000;

fn compute_send_interval_us(incoming_bitrate: i64) -> i64 {
    let feedback_bitrate = incoming_bitrate as f64 * FEEDBACK_BITRATE_FRACTION;
    let bits = (FEEDBACK_PACKET_OVERHEAD * 8 * 1000) as f64;

    if feedback_bitrate <= bits / (MAX_SEND_INTERVAL_US / 1000) as f64 {
        return MAX_SEND_INTERVAL_US;
    }

    // In whole milliseconds.
    ((bits / feedback_bitrate) as i64 * 1000).max(MIN_SEND_INTERVAL_US)
}

/// It keeps the arrival time of each packet and generates as many feedback packets as needed
/// periodically, depending on the incoming bitrate.
#[derive(Debug)]
pub(crate) struct TransportWideCcFeedbackGenerator {
    max_rtcp_packet_len: usize,
    rtcp_sender_ssrc: u32,
    incoming_rate: RateCalculator,
    send_interval_us: i64,
    /// `None` until the first packet is received.
    next_send_us: Option<i64>,
    feedback_packet_count: u8,
    /// SSRC of the last received packet.
    media_ssrc: u32,
    highest_sequence_number: Option<i64>,
    /// First unwrapped sequence number of the next feedback.
    next_sequence_number: Option<i64>,
    /// By unwrapped sequence number.
    arrival_times: BTreeMap<i64, i64>,
}

impl TransportWideCcFeedbackGenerator {
    pub(crate) fn new(max_rtcp_packet_len: usize, rtcp_sender_ssrc: u32) -> Self {
        Self {
            max_rtcp_packet_len,
            rtcp_sender_ssrc,
            incoming_rate: RateCalculator::with_window(INCOMING_BITRATE_WINDOW_US),
            send_interval_us: DEFAULT_SEND_INTERVAL_US,
            next_send_us: None,
            feedback_packet_count: 0,
            media_ssrc: 0,
            highest_sequence_number: None,
            next_sequence_number: None,
            arrival_times: BTreeMap::new(),
        }
    }

    /// `len` is the length of the RTP packet.
    pub(crate) fn receive_packet(
        &mut self,
        wide_sequence_number: u16,
        ssrc: u32,
        len: usize,
        arrival_time_us: i64,
        now_us: i64,
    ) {
        self.next_send_us
            .get_or_insert(now_us + self.send_interval_us);

        // NOTE: Unwrap it against the highest one, so that they never differ by more than half of the
        // sequence number space.
        let sequence_number = match self.highest_sequence_number {
            Some(highest) => {
                highest + i64::from(wide_sequence_number.wrapping_sub(highest as u16) as i16)
            }
            None => i64::from(wide_sequence_number),
        };

        self.may_drop_old_arrival_times(sequence_number, arrival_time_us);
        self.highest_sequence_number = self.highest_sequence_number.max(Some(sequence_number));

        // Only the first time that it is received matters.
        if self.arrival_times.contains_key(&sequence_number) {
            return;
        }

        self.arrival_times.insert(sequence_number, arrival_time_us);

        // It could be reported as lost, so report it again.
        let next = self
            .next_sequence_number
            .map_or(sequence_number, |next| next.min(sequence_number));

        // Forgotten packets must not be reported as lost.
        self.next_sequence_number = self
            .arrival_times
            .first_key_value()
            .map(|(oldest, _)| next.max(*oldest));
        self.media_ssrc = ssrc;
        self.incoming_rate.update(len, now_us);
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.next_send_us
    }

    /// Returns the feedback packets to be sent.
    pub(crate) fn handle_timeout(&mut self, now_us: i64) -> Vec<TransportWideCc> {
        if self.next_send_us.is_none_or(|next_us| next_us > now_us) {
            return Vec::new();
        }

        let packets = self.generate_feedback();

        if let Some(bitrate) = self.incoming_rate.rate(now_us) {
            self.send_interval_us = compute_send_interval_us(bitrate);
        }

        self.next_send_us = Some(now_us + self.send_interval_us);

        packets
    }

    fn new_builder(&self) -> TransportWideCcBuilder {
        TransportWideCcBuilder::new(self.max_rtcp_packet_len, /*include_deltas*/ true)
    }

    fn generate_feedback(&mut self) -> Vec<TransportWideCc> {
        let mut packets = Vec::new();
        let Some(mut first) = self.next_sequence_number else {
            return packets;
        };
        let mut next = first;
        let mut builder = self.new_builder();

        for (sequence_number, arrival_time_us) in self.arrival_times.range(first..) {
            // It is tried twice, since it may not fit in the current packet.
            loop {
                let is_empty = builder.packet().packet_status_count() == 0;

                if is_empty {
                    // Too many lost packets cannot be reported.
                    let base = first.max(sequence_number - MAX_MISSING_PACKETS);

                    builder.set_base(base as u16, *arrival_time_us);
                }

                if builder.add_received_packet(*sequence_number as u16, *arrival_time_us) {
                    next = sequence_number + 1;

                    break;
                }

                if !is_empty {
                    packets.push(std::mem::replace(&mut builder, self.new_builder()).build());
                    first = next;

                    continue;
                }

                builder = self.new_builder();

                break;
            }
        }

        if builder.packet().packet_status_count() > 0 {
            packets.push(builder.build());
            first = next;
        }

        self.next_sequence_number = Some(first);

        for packet in &mut packets {
            packet.sender_ssrc = self.rtcp_sender_ssrc;
            packet.media_ssrc = self.media_ssrc;
            packet.feedback_packet_count = self.feedback_packet_count;
            self.feedback_packet_count = self.feedback_packet_count.wrapping_add(1);
        }

        packets
    }

    fn may_drop_old_arrival_times(&mut self, sequence_number: i64, arrival_time_us: i64) {
        // Bound them, no matter how wrong the sequence numbers are.
        while self
            .arrival_times
            .first_key_value()
            .is_some_and(|(oldest, _)| *oldest < sequence_number - MAX_SEQUENCE_NUMBER_DISTANCE)
        {
            self.arrival_times.pop_first();
        }

        let (Some(next), Some((last, _))) = (
            self.next_sequence_number,
            self.arrival_times.last_key_value(),
        ) else {
            return;
        };

        // Do not forget packets not reported yet, otherwise they would be reported as lost.
        if next <= *last {
            return;
        }

        while let Some(oldest) = self.arrival_times.first_entry() {
            if *oldest.key() >= sequence_number
                || *oldest.get() > arrival_time_us - PACKET_ARRIVAL_TIME_WINDOW_US
            {
                break;
            }

            oldest.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::rtcp::transport_wide_cc::TIME_WRAP_PERIOD_US;

    const SSRC: u32 = 1111;

    /// Sequence number and arrival time (ms) if it was received.
    type Statuses = Vec<(u16, Option<i64>)>;

    fn generator() -> TransportWideCcFeedbackGenerator {
        TransportWideCcFeedbackGenerator::new(1200, 1234)
    }

    fn receive(generator: &mut TransportWideCcFeedbackGenerator, sequence_number: u16, ms: i64) {
        generator.receive_packet(sequence_number, SSRC, 1000, ms * 1000, ms * 1000);
    }

    fn feedback(generator: &mut TransportWideCcFeedbackGenerator) -> Vec<Statuses> {
        generator
            .generate_feedback()
            .iter()
            .map(|packet| {
                assert_eq!((packet.sender_ssrc, packet.media_ssrc), (1234, SSRC));

                packet
                    .packets()
                    .map(|(sequence_number, since_base_us)| {
                        (
                            sequence_number,
                            since_base_us.map(|since_base_us| {
                                (packet.base_time_us() + since_base_us - TIME_WRAP_PERIOD_US) / 1000
                            }),
                        )
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn feedbacks() {
        // The packets received before each feedback, and what it has.
        for (idx, steps) in [
            (vec![
                (
                    vec![(1, 1000), (2, 1050)],
                    vec![(1, Some(1000)), (2, Some(1050))],
                ),
                (
                    vec![(3, 1100), (4, 1150)],
                    vec![(3, Some(1100)), (4, Some(1150))],
                ),
                (vec![], vec![]),
                (vec![(5, 1200)], vec![(5, Some(1200))]),
            ]),
            // Lost packets.
            (vec![
                (
                    vec![(1, 1000), (3, 1050)],
                    vec![(1, Some(1000)), (2, None), (3, Some(1050))],
                ),
                (
                    vec![(5, 1100), (6, 1150)],
                    vec![(4, None), (5, Some(1100)), (6, Some(1150))],
                ),
            ]),
            // Duplicates.
            (vec![
                (vec![(1, 1000), (1, 1050)], vec![(1, Some(1000))]),
                (
                    vec![(2, 1100), (3, 1150), (3, 1200)],
                    vec![(2, Some(1100)), (3, Some(1150))],
                ),
            ]),
            // A reordered one makes the others to be reported again.
            (vec![
                (
                    vec![(1, 1000), (2, 1050)],
                    vec![(1, Some(1000)), (2, Some(1050))],
                ),
                (
                    vec![(4, 1100), (5, 1150)],
                    vec![(3, None), (4, Some(1100)), (5, Some(1150))],
                ),
                (
                    vec![(3, 1200), (6, 1250)],
                    vec![
                        (3, Some(1200)),
                        (4, Some(1100)),
                        (5, Some(1150)),
                        (6, Some(1250)),
                    ],
                ),
            ]),
            // Too old to be reported again.
            (vec![
                (vec![(12, 1000)], vec![(12, Some(1000))]),
                (vec![(13, 1500)], vec![(13, Some(1500))]),
                (
                    vec![(10, 1499), (11, 1499)],
                    vec![
                        (10, Some(1499)),
                        (11, Some(1499)),
                        (12, None),
                        (13, Some(1500)),
                    ],
                ),
            ]),
            // What was forgotten is not reported as lost.
            (vec![
                (vec![(1, 1000)], vec![(1, Some(1000))]),
                (vec![(4, 1000)], vec![(2, None), (3, None), (4, Some(1000))]),
                (vec![(10, 1600)], vec![(10, Some(1600))]),
            ]),
            // But it is not forgotten until it is reported.
            (vec![
                (vec![(1, 1000)], vec![(1, Some(1000))]),
                (
                    vec![(3, 1000), (5, 1600)],
                    vec![(2, None), (3, Some(1000)), (4, None), (5, Some(1600))],
                ),
            ]),
        ]
        .into_iter()
        .enumerate()
        {
            let mut generator = generator();

            for (received, expected) in steps {
                for (sequence_number, ms) in received {
                    receive(&mut generator, sequence_number, ms);
                }

                let expected: Vec<Statuses> = Some(expected)
                    .into_iter()
                    .filter(|expected| !expected.is_empty())
                    .collect();

                assert_eq!(feedback(&mut generator), expected, "{idx}");
            }
        }
    }

    #[test]
    fn splits() {
        // The delta does not fit.
        let mut wide_cc = generator();

        receive(&mut wide_cc, 1, 1000);
        receive(&mut wide_cc, 2, 10_000);
        assert_eq!(
            feedback(&mut wide_cc),
            [vec![(1, Some(1000))], vec![(2, Some(10_000))]]
        );

        // The packet is full.
        let mut wide_cc = TransportWideCcFeedbackGenerator::new(40, 1234);
        let mut expected: Vec<Statuses> = vec![vec![], vec![(17, None), (18, None), (19, None)]];

        for sequence_number in 1..=16 {
            let ms = 990 + i64::from(sequence_number) * 10;

            receive(&mut wide_cc, sequence_number, ms);
            expected[0].push((sequence_number, Some(ms)));
        }

        receive(&mut wide_cc, 20, 1160);
        expected[1].push((20, Some(1160)));
        assert_eq!(feedback(&mut wide_cc), expected);

        // The oldest packet is far behind.
        let mut wide_cc = generator();

        receive(&mut wide_cc, 10, 1000);
        receive(&mut wide_cc, 62_762, 1001);

        let received: Vec<_> = feedback(&mut wide_cc)
            .into_iter()
            .flatten()
            .filter(|(_, ms)| ms.is_some())
            .collect();

        assert_eq!(received, [(62_762, Some(1001)), (10, Some(1000))]);
    }

    #[test]
    fn send_interval() {
        for (bitrate, interval_ms) in [(80_000, 136), (300_000, 50), (20_000, 250), (0, 250)] {
            assert_eq!(compute_send_interval_us(bitrate), interval_ms * 1000);
        }

        // Interval between packets and their length.
        for (packet_interval_ms, len, interval_ms) in [(20, 1000, 50), (100, 250, 250)] {
            let mut generator = generator();
            let mut now_us = 1_000_000;

            assert_eq!(generator.next_timeout(), None);

            for idx in 0..50 {
                now_us += packet_interval_ms * 1000;
                generator.receive_packet(idx, SSRC, len, now_us, now_us);

                if idx == 0 {
                    assert_eq!(generator.next_timeout(), Some(now_us + 100_000));
                    assert!(generator.handle_timeout(now_us + 99_999).is_empty());
                }
            }

            assert_eq!(generator.handle_timeout(now_us).len(), 1);
            assert_eq!(generator.next_timeout(), Some(now_us + interval_ms * 1000));
        }
    }

    #[test]
    fn random_sequence_numbers() {
        let mut generator = generator();
        let mut random = 1u32;

        for idx in 0..50_000 {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            receive(&mut generator, (random >> 16) as u16, 1000 + idx);

            if idx % 500 == 0 {
                generator.generate_feedback();
            }

            assert!(generator.arrival_times.len() <= 0x1_0000);
        }
    }
}
