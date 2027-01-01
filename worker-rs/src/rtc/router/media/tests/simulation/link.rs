//! Bottleneck between the Router and a viewer.

use super::*;
use crate::rtc::rtp::codecs::test_utils::Random;

pub(super) const SAMPLE_INTERVAL_US: i64 = 10 * MS;
/// The packets within it have the same jitter, as if they were held and then released by the network.
/// If each packet had its own one, since they are not reordered, all of them would just have a similar
/// delay.
const JITTER_INTERVAL_US: i64 = 20 * MS;

pub(super) struct Link {
    /// Instants from which each capacity applies, in bits per second.
    capacities: Vec<(i64, i64)>,
    delay_us: i64,
    jitter_us: i64,
    loss_percent: usize,
    max_queue_us: i64,
    random: Random,
    /// When the last packet finishes going through it.
    busy_until_us: i64,
    last_arrival_us: i64,
    current_jitter_us: i64,
    next_jitter_change_us: i64,
    /// When each one was sent, along with its size and whether it was dropped by the full queue.
    pub(super) sent: Vec<(i64, usize, bool)>,
    /// Waiting time of whatever was sent at each instant.
    pub(super) queue: Vec<(i64, i64)>,
}

impl Link {
    pub(super) fn new(scenario: &Scenario, viewer: ViewerId, start_us: i64) -> Self {
        Self {
            capacities: scenario
                .capacities
                .iter()
                .map(|(at_ms, capacity)| {
                    // The first one applies since the beginning.
                    let at_ms = if *at_ms == 0 { 0 } else { at_ms + WARM_UP_MS };

                    (start_us + at_ms * MS, *capacity)
                })
                .collect(),
            delay_us: scenario.delay_ms * MS,
            jitter_us: scenario.jitter_ms * MS,
            loss_percent: scenario.loss_percent,
            max_queue_us: scenario.max_queue_ms * MS,
            random: Random(scenario.seed * 7919 + viewer as u64 + 1),
            busy_until_us: 0,
            last_arrival_us: 0,
            current_jitter_us: 0,
            next_jitter_change_us: 0,
            sent: Vec::new(),
            queue: Vec::new(),
        }
    }

    pub(super) fn capacity(&self, at_us: i64) -> i64 {
        self.capacities
            .iter()
            .rfind(|(from_us, _)| *from_us <= at_us)
            .map_or(self.capacities[0].1, |(_, capacity)| *capacity)
    }

    /// Instants in which the capacity goes down.
    pub(super) fn drops(&self) -> impl Iterator<Item = i64> + '_ {
        self.capacities
            .windows(2)
            .filter(|pair| pair[1].1 < pair[0].1)
            .map(|pair| pair[1].0)
    }

    /// When the packet arrives, or `None` if it is lost.
    pub(super) fn send(&mut self, len: usize, is_media: bool, now_us: i64) -> Option<i64> {
        let is_full = self.busy_until_us - now_us > self.max_queue_us;

        self.sent.push((now_us, len, is_full));

        if is_full {
            return None;
        }

        // What is queued goes at the new capacity if it changes meanwhile.
        let mut remaining_bits = len as i64 * 8;
        let mut at_us = self.busy_until_us.max(now_us);

        while remaining_bits > 0 {
            let capacity = self.capacity(at_us);
            let next_change_us = self
                .capacities
                .iter()
                .map(|(from_us, _)| *from_us)
                .find(|from_us| *from_us > at_us)
                .unwrap_or(i64::MAX);
            let needed_us = (remaining_bits * 1_000_000 + capacity - 1) / capacity;

            if at_us + needed_us <= next_change_us {
                at_us += needed_us;
                break;
            }

            remaining_bits -= (next_change_us - at_us) * capacity / 1_000_000;
            at_us = next_change_us;
        }

        self.busy_until_us = at_us;

        if is_media && self.random.below(100) < self.loss_percent {
            return None;
        }

        if self.jitter_us > 0 && now_us >= self.next_jitter_change_us {
            self.current_jitter_us = self.random.below(2 * self.jitter_us as usize) as i64;
            self.next_jitter_change_us = now_us - now_us % JITTER_INTERVAL_US + JITTER_INTERVAL_US;
        }

        // It does not reorder them.
        self.last_arrival_us = self
            .last_arrival_us
            .max(self.busy_until_us + self.delay_us + self.current_jitter_us);

        Some(self.last_arrival_us)
    }

    pub(super) fn sample(&mut self, now_us: i64) {
        self.queue
            .push((now_us, (self.busy_until_us - now_us).max(0)));
    }
}
