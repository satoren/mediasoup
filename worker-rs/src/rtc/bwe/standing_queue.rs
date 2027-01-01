//! Measure of the queue that remains in the link after congestion, in order to drain it.
//!
//! The delay based estimator just looks at how the delay changes. So if the capacity of the link falls and its queue
//! gets full, the delay no longer grows and everything looks normal, although packets wait for long and many of them
//! are lost. Since what is sent from then on is about the capacity, the queue would remain for seconds.

use super::types::ReceivedPacket;
use std::collections::VecDeque;

/// Time during which the lowest delay is the one of a link without queue. The clocks of both ends drift and the route
/// may change, so it cannot be too long.
const BASE_WINDOW_US: i64 = 10_000_000;
const BASE_BUCKET_US: i64 = 1_000_000;
/// The lowest delay within it does not include the jitter.
const QUEUE_WINDOW_US: i64 = 200_000;
/// Queue that is worth draining, and the one that is taken as empty.
const LONG_QUEUE_US: i64 = 50_000;
const EMPTY_QUEUE_US: i64 = 20_000;
/// The longer it is the less the bitrate is reduced.
const DRAIN_TIME_US: i64 = 500_000;
/// Fraction of the bitrate that is always kept.
const MIN_FRACTION: f64 = 0.1;
/// If there is still a queue after this time, either not draining it or doing it, it is not ours or it is not a
/// queue. For instance because packets go through another route.
const QUEUE_TIMEOUT_US: i64 = 3_000_000;

#[derive(Debug, Default)]
pub(crate) struct StandingQueue {
    /// Lowest one-way delay of each bucket, and when the latter started. They include the offset between the clocks.
    base_delays: VecDeque<(i64, i64)>,
    /// Arrival time of the last packets, and their one-way delay.
    delays: VecDeque<(i64, i64)>,
    /// When the packets that were not reported yet were sent, and their size in bytes.
    in_flight: VecDeque<(i64, usize)>,
    /// When the last packet that was received was sent.
    last_reported_us: Option<i64>,
    /// Bitrate at which the queue is drained.
    link_bitrate: i64,
    long_since_us: Option<i64>,
    draining_since_us: Option<i64>,
    /// Those sent before it went through another path.
    path_changed_us: Option<i64>,
    /// What a packet sent at the last update would wait for.
    queue_us: i64,
}

impl StandingQueue {
    pub(crate) fn path_changed(&mut self, now_us: i64) {
        *self = Self {
            path_changed_us: Some(now_us),
            ..Default::default()
        };
    }

    pub(crate) fn packet_sent(&mut self, size: usize, now_us: i64) {
        // Without feedback nobody would remove them.
        while self
            .in_flight
            .front()
            .is_some_and(|(sent_us, _)| now_us - sent_us > BASE_WINDOW_US)
        {
            self.in_flight.pop_front();
        }

        self.in_flight.push_back((now_us, size));
    }

    /// `packets` are sorted by arrival time. Those that were lost are not in the queue anymore.
    pub(crate) fn handle_feedback(
        &mut self,
        packets: &[ReceivedPacket],
        last_lost_sent_us: Option<i64>,
        link_bitrate: i64,
        is_congested: bool,
        now_us: i64,
    ) {
        self.link_bitrate = link_bitrate;

        for packet in packets {
            let sent_us = packet.sent_packet.send_time_us;

            if Some(sent_us) < self.path_changed_us {
                continue;
            }

            let delay_us = packet.receive_time_us - sent_us;

            self.last_reported_us = self.last_reported_us.max(Some(sent_us));
            self.delays.push_back((packet.receive_time_us, delay_us));

            match self.base_delays.back_mut() {
                Some((start_us, lowest_us)) if now_us - *start_us < BASE_BUCKET_US => {
                    *lowest_us = delay_us.min(*lowest_us);
                }
                _ => self.base_delays.push_back((now_us, delay_us)),
            }
        }

        if let Some((last_us, _)) = self.delays.back().copied() {
            let last_reported_us = self.last_reported_us.unwrap_or(0);

            // NOTE: The remote endpoint may say that they arrived at any time, such as always the same one or before the
            // previous ones. But it cannot change when they were sent, so there is a limit in any case.
            self.delays.retain(|(arrival_us, delay_us)| {
                let sent_us = arrival_us - delay_us;

                (0..=QUEUE_WINDOW_US).contains(&(last_us - arrival_us))
                    && last_reported_us - sent_us <= BASE_WINDOW_US
            });
        }

        self.base_delays
            .retain(|(start_us, _)| now_us - start_us <= BASE_WINDOW_US);

        let last_arrived_or_lost_us = self.last_reported_us.max(last_lost_sent_us);

        while self
            .in_flight
            .front()
            .is_some_and(|(sent_us, _)| Some(*sent_us) <= last_arrived_or_lost_us)
        {
            self.in_flight.pop_front();
        }

        self.update(now_us);

        // NOTE: A burst that was just sent, such as a key frame, also counts. But if the delay did not grow there is no
        // queue, so the congestion must be due to random losses.
        let has_delay = self
            .measured_queue_us()
            .is_some_and(|queue_us| queue_us > EMPTY_QUEUE_US);

        if is_congested && has_delay && self.is_long() {
            self.draining_since_us.get_or_insert(now_us);
        }
    }

    /// It must also be called periodically. Once the queue is known to be empty there is no need to wait for the
    /// feedback, which may even not come if nothing is being sent.
    pub(crate) fn update(&mut self, now_us: i64) {
        self.queue_us = self.expected_queue_us(now_us);

        if self.queue_us < EMPTY_QUEUE_US {
            self.long_since_us = None;
            self.draining_since_us = None;
        } else if self.is_long() {
            self.long_since_us.get_or_insert(now_us);
        }

        let since_us = self.draining_since_us.or(self.long_since_us);

        if since_us.is_some_and(|since_us| now_us - since_us > QUEUE_TIMEOUT_US) {
            self.long_since_us = None;
            self.draining_since_us = None;
            self.queue_us = 0;
            self.base_delays.clear();
        }
    }

    /// Whether it is worth draining it, no matter whether it is being done.
    pub(crate) fn is_long(&self) -> bool {
        self.queue_us > LONG_QUEUE_US
    }

    pub(crate) fn stop_draining(&mut self) {
        self.draining_since_us = None;
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.draining_since_us.is_some()
    }

    /// Bitrate to be sent so that the queue is drained, given the one that the link can deliver.
    pub(crate) fn limit_bitrate(&self, bitrate: i64) -> i64 {
        if !self.is_draining() {
            return bitrate;
        }

        let fraction = 1.0 - self.queue_us as f64 / DRAIN_TIME_US as f64;

        (bitrate as f64 * fraction.max(MIN_FRACTION)) as i64
    }

    /// The feedback tells how the queue was a round trip ago. What was sent since then is known, and so is the time
    /// that the link had to deliver it.
    fn expected_queue_us(&self, now_us: i64) -> i64 {
        let (Some(measured_us), Some(last_reported_us)) =
            (self.measured_queue_us(), self.last_reported_us)
        else {
            return 0;
        };
        let in_flight: usize = self.in_flight.iter().map(|(_, size)| size).sum();
        let in_flight_us = in_flight as i64 * 8_000_000 / self.link_bitrate.max(1);

        (measured_us + in_flight_us - (now_us - last_reported_us)).max(0)
    }

    /// The one that the last packets that were reported waited for.
    fn measured_queue_us(&self) -> Option<i64> {
        let lowest = |delays: &VecDeque<(i64, i64)>| delays.iter().map(|(_, delay)| *delay).min();

        Some(lowest(&self.delays)? - lowest(&self.base_delays)?)
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::SentPacket;
    use super::*;

    const MS: i64 = 1000;
    /// The clock of the other end has nothing to do with this one.
    const CLOCK_OFFSET_US: i64 = -7_000_000;
    const PROPAGATION_US: i64 = 30 * MS;
    const BITRATE: i64 = 1_000_000;
    /// 10 ms each.
    const PACKET_SIZE: usize = 1250;
    const INTERVAL_US: i64 = 10 * MS;

    struct Tester {
        queue: StandingQueue,
        now_us: i64,
    }

    impl Tester {
        /// It knows the delay of the link without queue.
        fn new() -> Self {
            let mut tester = Self {
                queue: StandingQueue::default(),
                now_us: 100_000_000,
            };

            tester.run(0, false, 50);
            assert!(!tester.queue.is_draining());

            tester
        }

        /// Sends packets that wait for the given time, each one reported at once.
        fn run(&mut self, queue_us: i64, is_congested: bool, count: usize) {
            for _ in 0..count {
                self.now_us += INTERVAL_US;
                self.queue.packet_sent(PACKET_SIZE, self.now_us);
                self.report(queue_us, is_congested);
            }
        }

        /// The last packet sent reaches the other end.
        fn report(&mut self, queue_us: i64, is_congested: bool) {
            let sent_packet = SentPacket {
                send_time_us: self.now_us,
                ..Default::default()
            };
            let packet = ReceivedPacket {
                sent_packet,
                receive_time_us: self.now_us + CLOCK_OFFSET_US + PROPAGATION_US + queue_us,
            };

            self.queue
                .handle_feedback(&[packet], None, BITRATE, is_congested, self.now_us);
        }

        fn limit(&self) -> i64 {
            self.queue.limit_bitrate(BITRATE)
        }
    }

    #[test]
    fn the_queue_is_drained_if_there_is_congestion() {
        let mut tester = Tester::new();

        tester.run(200 * MS, false, 30);
        assert_eq!(tester.limit(), BITRATE);
        assert!(tester.queue.is_long());
        tester.run(200 * MS, true, 1);
        assert_eq!(tester.limit(), 600_000);
        // No matter whether it still looks like congestion, until it is empty.
        tester.run(100 * MS, false, 30);
        assert_eq!(tester.limit(), 800_000);
        tester.run(21 * MS, false, 30);
        assert!(tester.queue.is_draining());
        tester.run(19 * MS, false, 1);
        assert_eq!(tester.limit(), BITRATE);
    }

    #[test]
    fn something_is_sent_even_with_a_very_long_queue() {
        let mut tester = Tester::new();

        tester.run(900 * MS, true, 30);
        assert_eq!(tester.limit(), BITRATE / 10);
    }

    #[test]
    fn short_queues_and_jitter_are_ignored() {
        let mut tester = Tester::new();

        tester.run(50 * MS, true, 30);
        assert!(!tester.queue.is_draining());

        for _ in 0..30 {
            tester.run(150 * MS, true, 5);
            tester.run(0, true, 1);
        }

        assert!(!tester.queue.is_draining());
    }

    #[test]
    fn what_is_sent_later_counts() {
        let mut tester = Tester::new();

        tester.run(100 * MS, true, 30);

        // 50 ms to deliver them, and 20 that have gone by.
        for _ in 0..5 {
            tester.queue.packet_sent(PACKET_SIZE, tester.now_us + 1);
        }

        tester.queue.update(tester.now_us + 20 * MS);
        assert_eq!(tester.limit(), 740_000);
    }

    #[test]
    fn it_ends_without_feedback() {
        let mut tester = Tester::new();

        tester.run(100 * MS, true, 30);
        tester.queue.update(tester.now_us + 80 * MS);
        assert!(tester.queue.is_draining());
        tester.queue.update(tester.now_us + 81 * MS);
        assert!(!tester.queue.is_draining());
    }

    /// For instance because of another route, or if the queue is filled by others.
    #[test]
    fn a_delay_that_does_not_go_down_is_accepted() {
        let mut tester = Tester::new();

        tester.run(100 * MS, true, 320);
        assert!(!tester.queue.is_draining());
        tester.run(100 * MS, true, 1000);
        assert!(!tester.queue.is_draining());
        tester.run(200 * MS, true, 30);
        assert!(tester.queue.is_draining());
    }

    #[test]
    fn a_delay_that_does_not_go_down_is_accepted_without_draining() {
        let mut tester = Tester::new();

        tester.run(100 * MS, false, 300);
        assert!(tester.queue.is_long());
        tester.run(100 * MS, false, 20);
        assert!(!tester.queue.is_long());
        tester.run(100 * MS, true, 30);
        assert!(!tester.queue.is_draining());
    }

    #[test]
    fn bursts_are_not_drained_if_the_delay_does_not_grow() {
        for (queue_us, expected) in [(10 * MS, false), (30 * MS, true)] {
            let mut tester = Tester::new();

            tester.run(queue_us, false, 20);
            // 100 ms.
            tester
                .queue
                .packet_sent(BITRATE as usize / 8 / 10, tester.now_us + 1);
            tester.report(queue_us, true);
            assert!(tester.queue.is_long());
            assert_eq!(tester.queue.is_draining(), expected);
        }
    }

    #[test]
    fn measures_are_not_kept_forever_no_matter_the_arrival_times() {
        // The remote clock goes back or is stopped.
        for step_us in [-100 * MS, 0] {
            let mut tester = Tester::new();
            let start_us = tester.now_us;

            for index in 0..5000 {
                tester.now_us += INTERVAL_US;

                // Instead of the arrival time it is given the delay.
                let arrival_us = start_us + index * step_us;

                tester.report(arrival_us - tester.now_us, false);
            }

            assert!(
                tester.queue.delays.len() as i64 <= BASE_WINDOW_US / INTERVAL_US + 1,
                "{step_us} {}",
                tester.queue.delays.len()
            );
        }
    }

    #[test]
    fn lost_packets_are_not_in_the_queue() {
        let mut tester = Tester::new();

        tester.now_us += 10 * MS;
        // 100 ms.
        tester
            .queue
            .packet_sent(BITRATE as usize / 8 / 10, tester.now_us);
        tester.queue.update(tester.now_us);
        assert!(tester.queue.is_long());
        tester
            .queue
            .handle_feedback(&[], Some(tester.now_us), BITRATE, true, tester.now_us);
        assert!(!tester.queue.is_long());
        assert!(!tester.queue.is_draining());
    }

    #[test]
    fn the_delay_of_the_previous_path_is_ignored() {
        let mut tester = Tester::new();

        tester.queue.path_changed(tester.now_us + 1);
        // Sent before the change.
        tester.report(0, false);
        tester.now_us += 1;
        tester.run(100 * MS, true, 30);
        assert!(!tester.queue.is_long());
    }
}
