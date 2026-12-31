//! Clock of the Worker.

use crate::utils::time::UNIX_NTP_OFFSET_US;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Monotonic clock. Its relation with the wall clock is the one at the time in which it was
/// created, so whatever is derived from it is not affected by later changes of the latter.
#[derive(Debug)]
pub(crate) struct Clock {
    start: Instant,
    unix_offset_us: i64,
}

impl Clock {
    /// Time in which it starts. It is not 0 so that recent times are not negative.
    const START_US: i64 = 3_600_000_000;

    pub(crate) fn new() -> Self {
        let unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_micros() as i64);

        Self {
            start: Instant::now(),
            unix_offset_us: unix_us - Self::START_US,
        }
    }

    pub(crate) fn now_us(&self) -> i64 {
        Self::START_US + self.start.elapsed().as_micros() as i64
    }

    pub(crate) fn epoch_ms(&self) -> i64 {
        (self.now_us() + self.unix_offset_us) / 1000
    }

    /// Difference between NTP time and this clock.
    pub(crate) fn ntp_offset_us(&self) -> i64 {
        self.unix_offset_us + UNIX_NTP_OFFSET_US
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_offset() {
        let clock = Clock::new();
        let ntp_us = clock.now_us() + clock.ntp_offset_us();

        // Jan 1, 2026.
        assert!(ntp_us > 3_976_214_400_000_000);
        assert!((clock.epoch_ms() - (ntp_us - UNIX_NTP_OFFSET_US) / 1000).abs() < 1000);
    }
}
