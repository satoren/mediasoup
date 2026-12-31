//! Detection of the application limited region (ALR).

use super::interval_budget::IntervalBudget;
use super::types::apply_bitrate_factor;

/// Fraction of the estimated bitrate that the sender is expected to use.
const BANDWIDTH_USAGE_RATIO: f64 = 0.65;
const START_BUDGET_LEVEL_RATIO: f64 = 0.80;
/// Lower than the previous one so that a short burst does not end the state.
const STOP_BUDGET_LEVEL_RATIO: f64 = 0.50;
/// Time without sending anything after which the budget grows by itself.
const MAX_SILENCE_US: i64 = 500_000;

/// Tells whether the sender does not send enough to fill the link. If so, nothing measured tells its
/// capacity so the only way to discover it is probing.
#[derive(Debug, Clone)]
pub(crate) struct AlrDetector {
    /// What the sender was expected to use.
    budget: IntervalBudget,
    last_sent_us: Option<i64>,
    start_us: Option<i64>,
}

impl Default for AlrDetector {
    fn default() -> Self {
        Self {
            budget: IntervalBudget::new(0, /*can_build_up_underuse*/ true),
            last_sent_us: None,
            start_us: None,
        }
    }
}

impl AlrDetector {
    pub(crate) fn on_bytes_sent(&mut self, bytes: i64, sent_at_us: i64) {
        let Some(last_sent_us) = self.last_sent_us.replace(sent_at_us) else {
            return;
        };

        self.budget.use_budget(bytes);
        self.advance(last_sent_us, sent_at_us);
    }

    /// To be called periodically. Otherwise the state would not change while nothing is sent.
    pub(crate) fn process(&mut self, now_us: i64) {
        if let Some(last_us) = self
            .last_sent_us
            .filter(|last_us| now_us - last_us >= MAX_SILENCE_US)
        {
            self.last_sent_us = Some(now_us);
            self.advance(last_us, now_us);
        }
    }

    fn advance(&mut self, last_us: i64, now_us: i64) {
        self.budget.increase_budget(now_us - last_us);

        let ratio = self.budget.budget_ratio();

        if ratio > START_BUDGET_LEVEL_RATIO {
            self.start_us.get_or_insert(now_us);
        } else if ratio < STOP_BUDGET_LEVEL_RATIO {
            self.start_us = None;
        }
    }

    pub(crate) fn set_estimated_bitrate(&mut self, bitrate: i64) {
        self.budget
            .set_target_bitrate(apply_bitrate_factor(bitrate, BANDWIDTH_USAGE_RATIO));
    }

    /// When the state started, or `None` if the sender fills the link.
    pub(crate) fn start_time_us(&self) -> Option<i64> {
        self.start_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BITRATE: i64 = 300_000;
    const STEP_US: i64 = 10_000;

    #[test]
    fn it_starts_while_nothing_is_sent() {
        let mut detector = AlrDetector::default();

        detector.set_estimated_bitrate(BITRATE);

        for i in 0..100 {
            detector.on_bytes_sent(BITRATE * STEP_US / 8_000_000, i * STEP_US);
        }

        assert_eq!(detector.start_time_us(), None);

        for i in 100..300 {
            detector.process(i * STEP_US);
        }

        assert!(detector.start_time_us().is_some());
    }

    #[test]
    fn state_changes() {
        // [(estimated bitrate, usage percentage, duration in ms, is in ALR)]
        let cases: [&[(i64, i64, i64, bool)]; 3] = [
            &[
                (BITRATE, 90, 1000, false),
                (BITRATE, 20, 1500, true),
                (BITRATE, 100, 4000, false),
            ],
            // A short burst does not end the state.
            &[
                (BITRATE, 20, 1000, true),
                (BITRATE, 150, 100, true),
                (BITRATE, 100, 3000, false),
            ],
            // The estimate changes.
            &[
                (BITRATE, 20, 1000, true),
                (BITRATE / 5, 0, 0, true),
                (BITRATE / 5, 50, 1000, false),
            ],
        ];

        for steps in cases {
            let mut detector = AlrDetector::default();
            let mut now_us = 1_000_000;

            for (bitrate, usage, duration_ms, in_alr) in steps {
                detector.set_estimated_bitrate(*bitrate);

                for _ in 0..duration_ms * 1000 / STEP_US {
                    now_us += STEP_US;
                    detector.on_bytes_sent(BITRATE * usage * STEP_US / (100 * 8_000_000), now_us);
                }

                assert_eq!(detector.start_time_us().is_some(), *in_alr, "{steps:?}");
            }
        }
    }
}
