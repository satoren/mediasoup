//! Deltas between consecutive bursts of received packets.

use crate::logger::ms_warn_tag;
use crate::utils::number::SeqNumber;

const MS_CLASS: &str = "RTC::BWE::InterArrival";

/// Maximum arrival time delta for a packet to be part of the current burst.
const BURST_DELTA_THRESHOLD_US: i64 = 5000;
const MAX_BURST_DURATION_US: i64 = 100_000;
/// Number of consecutive reordered groups that reset the state.
const REORDERED_RESET_THRESHOLD: usize = 3;
/// Difference between the arrival and the local time deltas that resets the state.
const ARRIVAL_TIME_OFFSET_THRESHOLD_US: i64 = 3_000_000;

/// Deltas between two consecutive groups of packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Deltas {
    /// In ticks.
    pub(crate) timestamp_delta: u32,
    pub(crate) arrival_delta_us: i64,
    pub(crate) size_delta: i64,
}

#[derive(Debug, Clone, Copy)]
struct TimestampGroup {
    size: usize,
    first_timestamp: u32,
    timestamp: u32,
    first_arrival_time_us: i64,
    complete_time_us: i64,
    last_system_time_us: i64,
}

/// It does the same as [`InterArrivalDelta`] in the receiving side, where the send times are the
/// timestamps that the packets carry, which wrap around.
///
/// [`InterArrivalDelta`]: super::inter_arrival_delta::InterArrivalDelta
#[derive(Debug, Clone)]
pub(crate) struct InterArrival {
    /// Packets sent within this time of the first one of a group belong to it.
    timestamp_group_length_ticks: u32,
    tick_us: f64,
    current_group: Option<TimestampGroup>,
    previous_group: Option<TimestampGroup>,
    num_consecutive_reordered_groups: usize,
}

impl InterArrival {
    /// `tick_us` is the duration of each timestamp unit.
    pub(crate) fn new(timestamp_group_length_ticks: u32, tick_us: f64) -> Self {
        Self {
            timestamp_group_length_ticks,
            tick_us,
            current_group: None,
            previous_group: None,
            num_consecutive_reordered_groups: 0,
        }
    }

    /// `now_us` is only used to detect that the arrival times have jumped.
    ///
    /// Returns the deltas between the last two complete groups once a new one starts.
    pub(crate) fn compute_deltas(
        &mut self,
        timestamp: u32,
        arrival_time_us: i64,
        now_us: i64,
        packet_size: usize,
    ) -> Option<Deltas> {
        let new_group = TimestampGroup {
            size: packet_size,
            first_timestamp: timestamp,
            timestamp,
            first_arrival_time_us: arrival_time_us,
            complete_time_us: arrival_time_us,
            last_system_time_us: now_us,
        };
        let Some(current) = self.current_group else {
            self.current_group = Some(new_group);

            return None;
        };

        // Reordered packet.
        if timestamp.is_lower_than(current.first_timestamp) {
            return None;
        }

        if self.belongs_to_burst(&current, arrival_time_us, timestamp)
            || timestamp.wrapping_sub(current.first_timestamp) <= self.timestamp_group_length_ticks
        {
            self.current_group = Some(TimestampGroup {
                size: current.size + packet_size,
                timestamp: if timestamp.is_higher_than(current.timestamp) {
                    timestamp
                } else {
                    current.timestamp
                },
                complete_time_us: arrival_time_us,
                last_system_time_us: now_us,
                ..current
            });

            return None;
        }

        let deltas = match self.previous_group {
            Some(previous) => Some(self.deltas_between(&previous, &current)?),
            None => None,
        };

        self.previous_group = Some(current);
        self.current_group = Some(new_group);

        deltas
    }

    /// Whether the packet was serialized by the network together with the group.
    fn belongs_to_burst(
        &self,
        group: &TimestampGroup,
        arrival_time_us: i64,
        timestamp: u32,
    ) -> bool {
        let arrival_delta_us = arrival_time_us - group.complete_time_us;
        let ticks = timestamp.wrapping_sub(group.timestamp);
        let send_delta_us = (self.tick_us * f64::from(ticks)).round() as i64;

        // Sent within the same millisecond, which is the resolution of the thresholds.
        if (send_delta_us as f64 / 1000.0).round() == 0.0 {
            return true;
        }

        arrival_delta_us < send_delta_us
            && arrival_delta_us <= BURST_DELTA_THRESHOLD_US
            && arrival_time_us - group.first_arrival_time_us < MAX_BURST_DURATION_US
    }

    /// `None` if the packet that completes the group must be ignored.
    fn deltas_between(
        &mut self,
        previous: &TimestampGroup,
        current: &TimestampGroup,
    ) -> Option<Deltas> {
        let arrival_delta_us = current.complete_time_us - previous.complete_time_us;
        let own_delta_us = current.last_system_time_us - previous.last_system_time_us;

        if arrival_delta_us - own_delta_us >= ARRIVAL_TIME_OFFSET_THRESHOLD_US {
            ms_warn_tag!(
                Bwe,
                "ComputeDeltas",
                "arrival time clock offset has changed, resetting [diff:{} us]",
                arrival_delta_us - own_delta_us
            );
            self.reset();

            return None;
        }

        if arrival_delta_us < 0 {
            self.num_consecutive_reordered_groups += 1;

            if self.num_consecutive_reordered_groups >= REORDERED_RESET_THRESHOLD {
                ms_warn_tag!(
                    Bwe,
                    "ComputeDeltas",
                    "packets between send bursts arrived out of order, resetting [arrivalDelta:{arrival_delta_us} us]"
                );
                self.reset();
            }

            return None;
        }

        self.num_consecutive_reordered_groups = 0;

        Some(Deltas {
            timestamp_delta: current.timestamp.wrapping_sub(previous.timestamp),
            arrival_delta_us,
            size_delta: current.size as i64 - previous.size as i64,
        })
    }

    fn reset(&mut self) {
        *self = Self::new(self.timestamp_group_length_ticks, self.tick_us);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP_US: i64 = 5000;
    const STEP_US: i64 = 20;
    /// Enough to start a new group.
    const NEW_GROUP_US: i64 = GROUP_US + STEP_US;
    /// Enough not to be in the same burst.
    const GAP_MS: i64 = 6;
    const ABS_SEND_TIME_SHIFT: u32 = 26;

    fn rtp_timestamp(us: i64) -> u32 {
        ((us * 90 + 500) / 1000) as u32
    }

    fn abs_send_time(us: i64) -> u32 {
        ((((us << 18) + 500_000) / 1_000_000) as u32 & 0x00FF_FFFF) << 8
    }

    /// Feeds the same packets with both kinds of timestamps.
    struct Tester {
        rtp: InterArrival,
        abs: InterArrival,
        near: u32,
    }

    impl Tester {
        fn new(near: u32) -> Self {
            Self {
                rtp: InterArrival::new(rtp_timestamp(GROUP_US), 1000.0 / 90.0),
                abs: InterArrival::new(
                    abs_send_time(GROUP_US),
                    1_000_000.0 / f64::from(1u32 << ABS_SEND_TIME_SHIFT),
                ),
                near,
            }
        }

        /// `expected` are the timestamp delta (us), the arrival delta (ms) and the size delta.
        #[track_caller]
        fn feed(
            &mut self,
            timestamp_us: i64,
            arrival_ms: i64,
            size: usize,
            expected: Option<(i64, i64, i64)>,
        ) {
            let arrival_us = arrival_ms * 1000;

            for (deltas, timestamp, near) in [
                (
                    self.rtp.compute_deltas(
                        rtp_timestamp(timestamp_us),
                        arrival_us,
                        arrival_us,
                        size,
                    ),
                    rtp_timestamp as fn(i64) -> u32,
                    self.near,
                ),
                (
                    self.abs.compute_deltas(
                        abs_send_time(timestamp_us),
                        arrival_us,
                        arrival_us,
                        size,
                    ),
                    abs_send_time,
                    self.near << 8,
                ),
            ] {
                assert_eq!(
                    deltas.map(|deltas| (deltas.arrival_delta_us / 1000, deltas.size_delta)),
                    expected.map(|(_, arrival_ms, size)| (arrival_ms, size))
                );

                if let (Some(deltas), Some((timestamp_us, ..))) = (deltas, expected) {
                    assert!(deltas.timestamp_delta.abs_diff(timestamp(timestamp_us)) <= near);
                }
            }
        }
    }

    #[test]
    fn a_group_is_measured_when_the_third_one_starts() {
        let mut tester = Tester::new(0);

        tester.feed(0, 17, 1, None);
        tester.feed(NEW_GROUP_US, 23, 2, None);
        tester.feed(2 * NEW_GROUP_US, 29, 1, Some((NEW_GROUP_US, 6, 1)));
        tester.feed(3 * NEW_GROUP_US, 35, 2, Some((NEW_GROUP_US, 6, -1)));
    }

    #[test]
    fn packets_within_a_group() {
        for (is_backwards, reordered) in [(false, false), (false, true), (true, true)] {
            let mut tester = Tester::new(0);

            tester.feed(0, 17, 1, None);
            tester.feed(NEW_GROUP_US, 28, 2, None);

            for idx in 0..10 {
                let steps = if is_backwards { 10 - idx } else { idx + 1 };

                tester.feed(NEW_GROUP_US + steps * STEP_US, 34 + idx * GAP_MS, 1, None);
            }

            // It belongs to the first group, so it is dropped.
            if reordered {
                tester.feed(0, 281, 100, None);
            }

            tester.feed(
                2 * NEW_GROUP_US,
                500,
                100,
                Some((NEW_GROUP_US + 10 * STEP_US, 88 - 17, 11)),
            );
        }
    }

    #[test]
    fn bursts() {
        let mut tester = Tester::new(0);

        // They arrive together although they were not sent together.
        tester.feed(0, 17, 1, None);

        for idx in 1..=10 {
            tester.feed(NEW_GROUP_US + idx * 30_000, 100 + idx * 5, 1, None);
        }

        tester.feed(
            NEW_GROUP_US + 330_000,
            156,
            100,
            Some((NEW_GROUP_US + 300_000, 150 - 17, 9)),
        );

        let mut tester = Tester::new(0);

        tester.feed(0, 17, 1, None);
        tester.feed(NEW_GROUP_US, 28, 2, None);
        tester.feed(NEW_GROUP_US + 30_000, 34, 100, Some((NEW_GROUP_US, 11, 1)));
    }

    #[test]
    fn wrap_around() {
        // Of RTP timestamps and of abs-send-time.
        for start_us in [47_721_858_827, 63_999_995] {
            for is_backwards in [false, true] {
                let mut tester = Tester::new(1);
                let quarter_us = start_us / 4;

                tester.feed(0, 17, 1, None);
                tester.feed(quarter_us, 23, 1, None);
                tester.feed(start_us / 2, 29, 1, Some((quarter_us, 6, 0)));
                tester.feed(start_us / 2 + quarter_us, 35, 1, Some((quarter_us, 6, 0)));
                tester.feed(start_us, 41, 2, Some((quarter_us, 6, 0)));

                for idx in 0..10 {
                    let steps = if is_backwards { 9 - idx } else { idx };

                    tester.feed(start_us + steps * STEP_US, 47 + idx * GAP_MS, 1, None);
                }

                // Older than the group.
                tester.feed(start_us - 100, 107, 100, None);
                tester.feed(
                    start_us + NEW_GROUP_US,
                    113,
                    10,
                    Some((quarter_us + 9 * STEP_US, 101 - 35, 11)),
                );
                tester.feed(start_us + GROUP_US, 119, 100, None);
                tester.feed(
                    start_us + 2 * NEW_GROUP_US,
                    125,
                    100,
                    Some((NEW_GROUP_US - 9 * STEP_US, 113 - 101, -2)),
                );
            }
        }
    }

    #[test]
    fn arrival_time_jumps() {
        // Being the jump before the given packet, and how many packets produce no deltas after the
        // first ones.
        for (jump_ms, jump_at, first_deltas_at) in [(3000, 2, 6), (-1000, 3, 9)] {
            let mut inter_arrival = InterArrival::new(5, 1000.0);

            for idx in 0..=first_deltas_at {
                let elapsed_ms = i64::from(idx) * 30;
                let offset_ms = if idx >= jump_at { jump_ms } else { 0 };
                let deltas = inter_arrival.compute_deltas(
                    10_000 + elapsed_ms as u32,
                    (20_000 + elapsed_ms + offset_ms) * 1000,
                    (30_000 + elapsed_ms) * 1000,
                    1000,
                );

                assert_eq!(
                    deltas,
                    (idx == 2 || idx == first_deltas_at).then_some(Deltas {
                        timestamp_delta: 30,
                        arrival_delta_us: 30_000,
                        size_delta: 0
                    }),
                    "{jump_ms} {idx}"
                );
            }
        }
    }
}
