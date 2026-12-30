//! Round trip time of a transport.

/// How long a measurement counts towards the average.
const MEASUREMENT_WINDOW_US: i64 = 1_500_000;
/// How often the average is computed again, since it changes when measurements expire.
const UPDATE_INTERVAL_US: i64 = 1_000_000;
/// Weight of the measurements in the window, being the rest the previous average.
const WEIGHT_FACTOR: f32 = 0.3;

#[derive(Debug, Clone, Copy)]
struct Measurement {
    rtt_ms: i64,
    at_us: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RttUpdate {
    pub(crate) avg_rtt_ms: i64,
    /// Highest measurement in the window.
    pub(crate) max_rtt_ms: i64,
}

/// Averages the recent measurements taken by the streams of a transport.
///
/// [`Self::add_rtt()`] and [`Self::handle_timeout()`] return the new round trip time, to be notified
/// to whoever needs it.
#[derive(Debug, Default)]
pub(crate) struct RttCalculator {
    /// Oldest first.
    measurements: Vec<Measurement>,
    avg_rtt_ms: Option<i64>,
    last_rtt_ms: Option<i64>,
    next_update_us: Option<i64>,
}

impl RttCalculator {
    pub(crate) fn add_rtt(&mut self, rtt_ms: i64, now_us: i64) -> Option<RttUpdate> {
        self.next_update_us
            .get_or_insert(now_us + UPDATE_INTERVAL_US);
        self.measurements.push(Measurement {
            rtt_ms,
            at_us: now_us,
        });

        self.update(now_us)
    }

    /// `None` while nothing recent enough has been measured.
    #[cfg(test)]
    pub(crate) fn avg_rtt_ms(&self) -> Option<i64> {
        self.avg_rtt_ms
    }

    /// Latest average, no matter how long ago it was.
    pub(crate) fn last_rtt_ms(&self) -> Option<i64> {
        self.last_rtt_ms
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.next_update_us
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) -> Option<RttUpdate> {
        if self.next_update_us? > now_us {
            return None;
        }

        self.next_update_us = Some(now_us + UPDATE_INTERVAL_US);

        self.update(now_us)
    }

    fn update(&mut self, now_us: i64) -> Option<RttUpdate> {
        self.measurements
            .retain(|measurement| now_us - measurement.at_us <= MEASUREMENT_WINDOW_US);

        let Some(max_rtt_ms) = self.measurements.iter().map(|m| m.rtt_ms).max() else {
            self.avg_rtt_ms = None;
            self.next_update_us = None;

            return None;
        };
        let sum_ms: i64 = self.measurements.iter().map(|m| m.rtt_ms).sum();
        let window_rtt_ms = sum_ms / self.measurements.len() as i64;
        let avg_rtt_ms = match self.avg_rtt_ms {
            Some(avg_rtt_ms) => {
                (avg_rtt_ms as f32 * (1.0 - WEIGHT_FACTOR) + window_rtt_ms as f32 * WEIGHT_FACTOR)
                    as i64
            }
            None => window_rtt_ms,
        };

        self.avg_rtt_ms = Some(avg_rtt_ms);
        self.last_rtt_ms = Some(avg_rtt_ms);

        Some(RttUpdate {
            avg_rtt_ms,
            max_rtt_ms: max_rtt_ms.max(0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_US: i64 = 1_000_000_000;

    #[test]
    fn averages() {
        // (measured RTT, or `None` for a timeout, elapsed ms, average, maximum)
        type Steps = &'static [(Option<i64>, i64, i64, i64)];

        let cases: [Steps; 4] = [
            &[
                (Some(100), 0, 100, 100),
                (Some(120), 1000, 103, 120),
                (Some(80), 2000, 102, 120),
                (None, 3000, 95, 80),
            ],
            &[
                (Some(100), 0, 100, 100),
                (None, 1000, 100, 100),
                (Some(80), 1000, 97, 100),
                (None, 2000, 91, 80),
            ],
            &[
                (Some(100), 0, 100, 100),
                (Some(40), 1000, 91, 100),
                (None, 2000, 75, 40),
            ],
            &[
                (Some(10), 0, 10, 10),
                (Some(30), 0, 13, 30),
                (Some(10), 1000, 13, 30),
                (Some(30), 1000, 15, 30),
            ],
        ];

        for steps in cases {
            let mut calculator = RttCalculator::default();

            for (rtt_ms, elapsed_ms, avg_rtt_ms, max_rtt_ms) in steps {
                let now_us = BASE_US + elapsed_ms * 1000;
                let update = match rtt_ms {
                    Some(rtt_ms) => calculator.add_rtt(*rtt_ms, now_us),
                    None => calculator.handle_timeout(now_us),
                };

                assert_eq!(
                    update,
                    Some(RttUpdate {
                        avg_rtt_ms: *avg_rtt_ms,
                        max_rtt_ms: *max_rtt_ms
                    }),
                    "{steps:?}"
                );
                assert_eq!(calculator.avg_rtt_ms(), Some(*avg_rtt_ms));
            }
        }
    }

    #[test]
    fn average_is_forgotten() {
        let mut calculator = RttCalculator::default();

        assert_eq!(calculator.next_timeout(), None);
        assert_eq!(calculator.last_rtt_ms(), None);

        calculator.add_rtt(100, BASE_US);
        assert_eq!(calculator.next_timeout(), Some(BASE_US + 1_000_000));
        // Too early.
        assert_eq!(calculator.handle_timeout(BASE_US + 999_999), None);
        assert_eq!(calculator.avg_rtt_ms(), Some(100));

        assert_eq!(calculator.handle_timeout(BASE_US + 2_000_000), None);
        assert_eq!(calculator.avg_rtt_ms(), None);
        assert_eq!(calculator.last_rtt_ms(), Some(100));
        assert_eq!(calculator.next_timeout(), None);

        calculator.add_rtt(40, BASE_US + 2_000_000);
        assert_eq!(calculator.avg_rtt_ms(), Some(40));
        assert_eq!(calculator.next_timeout(), Some(BASE_US + 3_000_000));
    }
}
