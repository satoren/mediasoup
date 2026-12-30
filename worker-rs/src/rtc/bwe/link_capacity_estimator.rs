//! Capacity of the link based on the bitrates that caused congestion.

use super::types::BITRATE_INFINITE;

/// Weight of the samples. It is low for an overuse since it does not tell where the capacity is.
const OVERUSE_ALPHA: f64 = 0.05;
#[cfg(test)]
const PROBE_ALPHA: f64 = 0.5;
/// Standard deviations covered by the confidence interval.
const BOUND_DEVIATIONS: f64 = 3.0;
/// Limits of the variance, which is normalized by the estimate.
const MIN_DEVIATION_KBPS: f64 = 0.4;
const MAX_DEVIATION_KBPS: f64 = 2.5;

/// Exponential filter that also tracks the variance to get a confidence interval.
///
/// It works in kbps since the limits of the variance are calibrated in those units.
#[derive(Debug, Clone)]
pub(crate) struct LinkCapacityEstimator {
    estimate_kbps: Option<f64>,
    deviation_kbps: f64,
}

impl Default for LinkCapacityEstimator {
    fn default() -> Self {
        Self {
            estimate_kbps: None,
            deviation_kbps: MIN_DEVIATION_KBPS,
        }
    }
}

impl LinkCapacityEstimator {
    pub(crate) fn on_overuse_detected(&mut self, acked_bitrate: i64) {
        self.update(acked_bitrate, OVERUSE_ALPHA);
    }

    #[cfg(test)]
    pub(crate) fn on_probe_rate(&mut self, probe_bitrate: i64) {
        self.update(probe_bitrate, PROBE_ALPHA);
    }

    pub(crate) fn estimate(&self) -> Option<i64> {
        self.estimate_kbps.map(|kbps| (kbps * 1000.0) as i64)
    }

    /// [`BITRATE_INFINITE`] if there is no estimate.
    pub(crate) fn upper_bound(&self) -> i64 {
        self.estimate_kbps.map_or(BITRATE_INFINITE, |kbps| {
            ((kbps + BOUND_DEVIATIONS * self.deviation_estimate_kbps(kbps)) * 1000.0) as i64
        })
    }

    /// 0 if there is no estimate.
    pub(crate) fn lower_bound(&self) -> i64 {
        self.estimate_kbps.map_or(0, |kbps| {
            ((kbps - BOUND_DEVIATIONS * self.deviation_estimate_kbps(kbps)).max(0.0) * 1000.0)
                as i64
        })
    }

    /// The variance is kept since it depends on the network and not on the estimate.
    pub(crate) fn reset(&mut self) {
        self.estimate_kbps = None;
    }

    fn update(&mut self, bitrate: i64, alpha: f64) {
        let sample_kbps = (bitrate as f64 / 1000.0).round();
        let estimate_kbps = match self.estimate_kbps {
            Some(kbps) => (1.0 - alpha) * kbps + alpha * sample_kbps,
            None => sample_kbps,
        };
        let norm = estimate_kbps.max(1.0);
        let error_kbps = estimate_kbps - sample_kbps;

        self.estimate_kbps = Some(estimate_kbps);
        self.deviation_kbps = ((1.0 - alpha) * self.deviation_kbps
            + alpha * error_kbps * error_kbps / norm)
            .clamp(MIN_DEVIATION_KBPS, MAX_DEVIATION_KBPS);
    }

    fn deviation_estimate_kbps(&self, estimate_kbps: f64) -> f64 {
        (self.deviation_kbps * estimate_kbps).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_estimate() {
        let estimator = LinkCapacityEstimator::default();

        assert_eq!(estimator.estimate(), None);
        assert_eq!(estimator.upper_bound(), BITRATE_INFINITE);
        assert_eq!(estimator.lower_bound(), 0);
    }

    #[test]
    fn samples() {
        let mut estimator = LinkCapacityEstimator::default();

        estimator.on_overuse_detected(500_000);
        assert_eq!(estimator.estimate(), Some(500_000));
        assert_eq!(estimator.upper_bound(), 542_426);
        assert_eq!(estimator.lower_bound(), 457_573);

        let mut probed = estimator.clone();

        probed.on_probe_rate(1_000_000);
        assert_eq!(probed.estimate(), Some(750_000));

        estimator.on_overuse_detected(1_000_000);
        assert_eq!(estimator.estimate(), Some(525_000));
        assert_eq!(estimator.upper_bound(), 633_685);
        assert_eq!(estimator.lower_bound(), 416_314);

        // The variance is kept.
        estimator.reset();
        assert_eq!(estimator.estimate(), None);
        estimator.on_overuse_detected(500_000);
        assert_eq!(estimator.estimate(), Some(500_000));
        assert_eq!(estimator.upper_bound(), 603_380);
        assert_eq!(estimator.lower_bound(), 396_619);
    }

    #[test]
    fn samples_are_rounded_to_kbps() {
        for (bitrate, estimate) in [(500_499, 500_000), (500_500, 501_000)] {
            let mut estimator = LinkCapacityEstimator::default();

            estimator.on_overuse_detected(bitrate);
            assert_eq!(estimator.estimate(), Some(estimate));
        }
    }
}
