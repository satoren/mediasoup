//! Deltas between consecutive bursts of sent packets.

use crate::logger::ms_warn_tag;

const MS_CLASS: &str = "RTC::BWE::InterArrivalDelta";

/// Maximum arrival time delta for a packet to be part of the current burst.
const BURST_DELTA_THRESHOLD_US: i64 = 5000;
const MAX_BURST_DURATION_US: i64 = 100_000;
/// Number of consecutive reordered groups that reset the state.
const REORDERED_RESET_THRESHOLD: usize = 3;
/// Difference between the remote and the local time deltas that resets the state.
const ARRIVAL_TIME_OFFSET_THRESHOLD_US: i64 = 3_000_000;

/// Deltas between two consecutive groups of packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Deltas {
    pub(crate) send_delta_us: i64,
    pub(crate) arrival_delta_us: i64,
    pub(crate) size_delta: i64,
}

#[derive(Debug, Clone, Copy)]
struct SendTimeGroup {
    size: usize,
    first_send_time_us: i64,
    send_time_us: i64,
    first_arrival_time_us: i64,
    complete_time_us: i64,
    last_feedback_us: i64,
}

impl SendTimeGroup {
    /// Whether the packet was serialized by the network together with the group.
    fn belongs_to_burst(&self, arrival_time_us: i64, send_time_us: i64) -> bool {
        let arrival_delta_us = arrival_time_us - self.complete_time_us;
        let send_delta_us = send_time_us - self.send_time_us;

        if send_delta_us == 0 {
            return true;
        }

        arrival_delta_us < send_delta_us
            && arrival_delta_us <= BURST_DELTA_THRESHOLD_US
            && arrival_time_us - self.first_arrival_time_us < MAX_BURST_DURATION_US
    }
}

/// Groups the packets sent within a given time of the first one of the group, so that a burst of
/// packets produces a single sample.
#[derive(Debug, Clone)]
pub(crate) struct InterArrivalDelta {
    send_time_group_length_us: i64,
    current_group: Option<SendTimeGroup>,
    previous_group: Option<SendTimeGroup>,
    num_consecutive_reordered_groups: usize,
}

impl InterArrivalDelta {
    pub(crate) fn new(send_time_group_length_us: i64) -> Self {
        Self {
            send_time_group_length_us,
            current_group: None,
            previous_group: None,
            num_consecutive_reordered_groups: 0,
        }
    }

    /// `arrival_time_us` is in the remote clock. `feedback_us` is when the feedback that reports the
    /// packet was received, in the local clock.
    ///
    /// Returns the deltas between the last two complete groups once a new one starts.
    pub(crate) fn compute_deltas(
        &mut self,
        send_time_us: i64,
        arrival_time_us: i64,
        feedback_us: i64,
        packet_size: usize,
    ) -> Option<Deltas> {
        let new_group = SendTimeGroup {
            size: packet_size,
            first_send_time_us: send_time_us,
            send_time_us,
            first_arrival_time_us: arrival_time_us,
            complete_time_us: arrival_time_us,
            last_feedback_us: feedback_us,
        };
        let Some(current) = &mut self.current_group else {
            self.current_group = Some(new_group);

            return None;
        };

        // Reordered packet.
        if current.first_send_time_us > send_time_us {
            return None;
        }

        if current.belongs_to_burst(arrival_time_us, send_time_us)
            || send_time_us - current.first_send_time_us <= self.send_time_group_length_us
        {
            current.send_time_us = current.send_time_us.max(send_time_us);
            current.size += packet_size;
            current.complete_time_us = arrival_time_us;
            current.last_feedback_us = feedback_us;

            return None;
        }

        let current = *current;
        let deltas = match self.previous_group {
            Some(previous) => Some(self.deltas_between(&previous, &current)?),
            None => None,
        };

        self.previous_group = Some(current);
        self.current_group = Some(new_group);

        deltas
    }

    /// `None` if the packet that completes the group must be ignored.
    fn deltas_between(
        &mut self,
        previous: &SendTimeGroup,
        current: &SendTimeGroup,
    ) -> Option<Deltas> {
        let send_delta_us = current.send_time_us - previous.send_time_us;
        let arrival_delta_us = current.complete_time_us - previous.complete_time_us;
        let own_delta_us = current.last_feedback_us - previous.last_feedback_us;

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
                    "packets between send bursts arrived out of order, resetting [arrivalDelta:{arrival_delta_us} us, sendDelta:{send_delta_us} us]"
                );
                self.reset();
            }

            return None;
        }

        self.num_consecutive_reordered_groups = 0;

        Some(Deltas {
            send_delta_us,
            arrival_delta_us,
            size_delta: current.size as i64 - previous.size as i64,
        })
    }

    fn reset(&mut self) {
        *self = Self::new(self.send_time_group_length_us);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START_MS: i64 = 1_000_000;
    const PACKET_SIZE: usize = 1000;

    /// Feeds packets given their send, arrival and feedback times in milliseconds, and returns the
    /// last deltas. The previous packets must not produce any.
    fn last_deltas(delta: &mut InterArrivalDelta, packets: &[(i64, i64, i64)]) -> Option<Deltas> {
        let mut deltas = None;

        for (send_ms, arrival_ms, feedback_ms) in packets {
            assert_eq!(deltas, None, "{packets:?}");
            deltas = delta.compute_deltas(
                (START_MS + send_ms) * 1000,
                (START_MS + arrival_ms) * 1000,
                (START_MS + feedback_ms) * 1000,
                PACKET_SIZE,
            );
        }

        deltas
    }

    /// Same as above with a constant delay.
    fn last_deltas_with_constant_delay(group_length_ms: i64, send_ms: &[i64]) -> Option<Deltas> {
        let packets: Vec<_> = send_ms
            .iter()
            .map(|send_ms| (*send_ms, send_ms + 100, send_ms + 100))
            .collect();

        last_deltas(
            &mut InterArrivalDelta::new(group_length_ms * 1000),
            &packets,
        )
    }

    #[test]
    fn groups() {
        for (send_ms, deltas) in [
            (&[0][..], None),
            (&[0, 1, 3, 5], None),
            (&[0, 10], None),
            (&[0, 2, 4, 10, 20], Some((6000, 6000, -2000))),
            // Sent before the current group.
            (&[100, 0], None),
        ] {
            assert_eq!(
                last_deltas_with_constant_delay(5, send_ms).map(|d| (
                    d.send_delta_us,
                    d.arrival_delta_us,
                    d.size_delta
                )),
                deltas
            );
        }

        assert_eq!(
            last_deltas_with_constant_delay(20, &[0, 10, 20, 40, 80])
                .map(|d| (d.send_delta_us, d.size_delta)),
            Some((20_000, -2000))
        );
    }

    #[test]
    fn delay_increases() {
        let deltas = last_deltas(
            &mut InterArrivalDelta::new(5000),
            &[(0, 100, 100), (10, 130, 130), (20, 140, 140)],
        )
        .unwrap();

        assert_eq!(
            (deltas.send_delta_us, deltas.arrival_delta_us),
            (10_000, 30_000)
        );
    }

    #[test]
    fn bursts() {
        // The second packet is part of the first burst.
        assert_eq!(
            last_deltas(
                &mut InterArrivalDelta::new(5000),
                &[(0, 100, 100), (10, 102, 102), (200, 300, 300)]
            ),
            None
        );

        // Too long.
        let mut delta = InterArrivalDelta::new(5000);

        assert!((1..=60)
            .any(|i| { last_deltas(&mut delta, &[(i * 10, 100 + i * 4, 100 + i * 4)]).is_some() }));
    }

    #[test]
    fn remote_clock_jumps() {
        assert!(last_deltas(
            &mut InterArrivalDelta::new(5000),
            &[
                (0, 100, 100),
                (10, 4100, 110),
                (20, 4110, 120),
                (30, 130, 130),
                (40, 140, 140),
                (50, 150, 150)
            ]
        )
        .is_some());
    }

    #[test]
    fn reordered_groups() {
        assert_eq!(
            last_deltas(
                &mut InterArrivalDelta::new(5000),
                &[
                    (0, 400, 400),
                    (20, 500, 500),
                    (22, 100, 100),
                    (40, 600, 600)
                ]
            ),
            None
        );
    }
}
