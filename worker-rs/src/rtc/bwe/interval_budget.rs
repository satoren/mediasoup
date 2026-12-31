//! Usage of a bitrate over a sliding span of time.

/// Span of time over which the budget is measured.
const WINDOW_US: i64 = 500_000;

/// Number of bytes refilled at the target bitrate and spent as bytes are sent. It is limited, in both
/// directions, by what the bitrate delivers in a window.
#[derive(Debug, Clone)]
pub(crate) struct IntervalBudget {
    /// Whether what is not spent in an interval is available for the next one.
    can_build_up_underuse: bool,
    target_bitrate: i64,
    max_bytes_in_budget: i64,
    bytes_remaining: i64,
}

impl IntervalBudget {
    pub(crate) fn new(target_bitrate: i64, can_build_up_underuse: bool) -> Self {
        let mut budget = Self {
            can_build_up_underuse,
            target_bitrate: 0,
            max_bytes_in_budget: 0,
            bytes_remaining: 0,
        };

        budget.set_target_bitrate(target_bitrate);

        budget
    }

    pub(crate) fn set_target_bitrate(&mut self, target_bitrate: i64) {
        self.target_bitrate = target_bitrate;
        self.max_bytes_in_budget = target_bitrate.saturating_mul(WINDOW_US) / 8_000_000;
        self.bytes_remaining = self
            .bytes_remaining
            .clamp(-self.max_bytes_in_budget, self.max_bytes_in_budget);
    }

    pub(crate) fn increase_budget(&mut self, delta_time_us: i64) {
        // NOTE: It is negative if the time runs backwards.
        let bytes = self.target_bitrate.saturating_mul(delta_time_us) / 8_000_000;

        self.bytes_remaining = if self.bytes_remaining < 0 || self.can_build_up_underuse {
            self.bytes_remaining + bytes
        } else {
            bytes
        }
        .min(self.max_bytes_in_budget);
    }

    pub(crate) fn use_budget(&mut self, bytes: i64) {
        self.bytes_remaining = (self.bytes_remaining - bytes).max(-self.max_bytes_in_budget);
    }

    #[cfg(test)]
    pub(crate) fn bytes_remaining(&self) -> i64 {
        self.bytes_remaining.max(0)
    }

    /// From -1 to 1, being 1 a full budget.
    pub(crate) fn budget_ratio(&self) -> f64 {
        if self.max_bytes_in_budget == 0 {
            return 0.0;
        }

        self.bytes_remaining as f64 / self.max_bytes_in_budget as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BITRATE: i64 = 100_000;

    fn bytes(bitrate: i64, duration_us: i64) -> i64 {
        bitrate * duration_us / 8_000_000
    }

    #[test]
    fn budget_is_limited_by_the_window() {
        // (elapsed or overused time, ratio)
        for (time_us, ratio) in [
            (0, 0.0),
            (50_000, 0.1),
            (1_000_000, 1.0),
            (-50_000, -0.1),
            (-1_000_000, -1.0),
        ] {
            let mut budget = IntervalBudget::new(BITRATE, false);

            if time_us >= 0 {
                budget.increase_budget(time_us);
            } else {
                budget.use_budget(bytes(BITRATE, -time_us));
            }

            assert_eq!(budget.budget_ratio(), ratio);
            assert_eq!(
                budget.bytes_remaining(),
                bytes(BITRATE, time_us.clamp(0, WINDOW_US))
            );
        }
    }

    #[test]
    fn target_bitrate_changes() {
        let mut budget = IntervalBudget::new(BITRATE, false);

        budget.increase_budget(WINDOW_US / 2);
        budget.set_target_bitrate(BITRATE / 10);
        assert_eq!(budget.budget_ratio(), 1.0);
        assert_eq!(budget.bytes_remaining(), bytes(BITRATE / 10, WINDOW_US));

        budget.set_target_bitrate(BITRATE / 5);
        assert_eq!(budget.budget_ratio(), 0.5);
        assert_eq!(budget.bytes_remaining(), bytes(BITRATE / 10, WINDOW_US));
    }

    #[test]
    fn underuse_builds_up() {
        for (can_build_up, ratio) in [(true, 0.2), (false, 0.1)] {
            let mut budget = IntervalBudget::new(BITRATE, can_build_up);

            budget.increase_budget(50_000);
            assert_eq!(budget.budget_ratio(), 0.1);
            budget.increase_budget(50_000);
            assert_eq!(budget.budget_ratio(), ratio);
        }
    }
}
