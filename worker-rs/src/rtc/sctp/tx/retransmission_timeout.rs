//! Computes the retransmission timeout (RTO) out of the measured RTTs (RFC 9260 section 6.3.1).

use crate::rtc::sctp::options::SctpOptions;

const RTO_ALPHA: f64 = 1.0 / 8.0;
const RTO_BETA: f64 = 1.0 / 4.0;
/// The minimum RTT variance is divided by this. It comes from dcSCTP, that did it by mistake and
/// kept it because its users had already measured good values with it.
const HEURISTIC_VARIANCE_ADJUSTMENT: i64 = 8;

#[derive(Debug, Clone)]
pub(crate) struct RetransmissionTimeout {
    min_rto_us: f64,
    max_rto_us: f64,
    max_rtt_us: i64,
    min_rtt_variance_us: f64,
    srtt_us: f64,
    rto_us: f64,
    rtt_var_us: f64,
    has_rtt_measurement: bool,
}

impl RetransmissionTimeout {
    pub(crate) fn new(options: &SctpOptions) -> Self {
        Self {
            min_rto_us: options.min_rto_us as f64,
            // NOTE: `clamp()` panics if the maximum is lower than the minimum.
            max_rto_us: options.max_rto_us.max(options.min_rto_us) as f64,
            max_rtt_us: options.max_rtt_us,
            min_rtt_variance_us: (options.min_rtt_variance_us / HEURISTIC_VARIANCE_ADJUSTMENT)
                as f64,
            srtt_us: options.initial_rto_us as f64,
            rto_us: options.initial_rto_us as f64,
            rtt_var_us: 0.0,
            has_rtt_measurement: false,
        }
    }

    pub(crate) fn observe_rtt_us(&mut self, rtt_us: i64) {
        // It would take a very long time to recover from unrealistic values.
        if rtt_us < 0 || rtt_us > self.max_rtt_us {
            return;
        }

        let rtt_us = rtt_us as f64;

        if self.has_rtt_measurement {
            let diff_us = (self.srtt_us - rtt_us).abs();

            self.rtt_var_us = (1.0 - RTO_BETA) * self.rtt_var_us + RTO_BETA * diff_us;
            self.srtt_us = (1.0 - RTO_ALPHA) * self.srtt_us + RTO_ALPHA * rtt_us;
        } else {
            self.srtt_us = rtt_us;
            self.rtt_var_us = rtt_us / 2.0;
            self.has_rtt_measurement = true;
        }

        self.rtt_var_us = self.rtt_var_us.max(self.min_rtt_variance_us);
        self.rto_us = (self.srtt_us + 4.0 * self.rtt_var_us)
            .clamp(self.min_rto_us, self.max_rto_us)
            .round();
    }

    pub(crate) fn rto_us(&self) -> i64 {
        self.rto_us as i64
    }

    /// Smoothed RTT. It is the initial RTO until a RTT is measured.
    pub(crate) fn srtt_us(&self) -> i64 {
        self.srtt_us as i64
    }

    pub(crate) fn has_rtt_measurement(&self) -> bool {
        self.has_rtt_measurement
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INITIAL_RTO_US: i64 = 200_000;
    const MIN_RTO_US: i64 = 120_000;
    const MAX_RTO_US: i64 = 800_000;
    const MAX_RTT_US: i64 = 8_000_000;

    fn new_with_variance(min_rtt_variance_us: i64) -> RetransmissionTimeout {
        RetransmissionTimeout::new(&SctpOptions {
            initial_rto_us: INITIAL_RTO_US,
            min_rto_us: MIN_RTO_US,
            max_rto_us: MAX_RTO_US,
            max_rtt_us: MAX_RTT_US,
            min_rtt_variance_us,
            ..Default::default()
        })
    }

    fn observe(rto: &mut RetransmissionTimeout, rtts_ms: &[i64]) -> i64 {
        for rtt_ms in rtts_ms {
            rto.observe_rtt_us(rtt_ms * 1000);
        }

        rto.rto_us()
    }

    #[test]
    fn initial_values() {
        let rto = new_with_variance(220_000);

        assert_eq!(rto.rto_us(), INITIAL_RTO_US);
        assert_eq!(rto.srtt_us(), INITIAL_RTO_US);
        assert!(!rto.has_rtt_measurement());
    }

    #[test]
    fn unrealistic_values_are_ignored() {
        let mut rto = new_with_variance(220_000);

        for rtt_us in [-10, i64::MIN, MAX_RTT_US + 1, i64::MAX] {
            rto.observe_rtt_us(rtt_us);
            assert_eq!(rto.rto_us(), INITIAL_RTO_US);
            assert!(!rto.has_rtt_measurement());
        }

        // Not even after having valid measurements.
        let previous_rto_us = observe(&mut rto, &[124]);

        rto.observe_rtt_us(MAX_RTT_US + 1);
        assert_eq!(rto.rto_us(), previous_rto_us);
    }

    #[test]
    fn limits() {
        assert_eq!(observe(&mut new_with_variance(0), &[1; 1000]), MIN_RTO_US);
        assert_eq!(
            observe(&mut new_with_variance(0), &[1000; 1000]),
            MAX_RTO_US
        );

        let mut rto = new_with_variance(0);

        rto.observe_rtt_us(300);
        assert_eq!(rto.srtt_us(), 300);
        assert!(rto.has_rtt_measurement());
    }

    #[test]
    fn stable_and_unstable_rtts() {
        let mut rto = new_with_variance(220_000);

        // The variance is half of the first RTT: 124 + 4 * 62.
        assert_eq!(observe(&mut rto, &[124]), 372_000);

        // It then converges to the RTT plus 4 times the minimum variance.
        let stable_rto_us = observe(&mut rto, &[124; 100]);

        assert!(
            (234_000..=240_000).contains(&stable_rto_us),
            "{stable_rto_us}"
        );
        assert!(rto.srtt_us().abs_diff(124_000) < 1000);

        // A sudden change increases it.
        assert!(observe(&mut rto, &[250]) > stable_rto_us);
        // It is always above the RTT.
        assert!(observe(&mut rto, &[250; 100]) > 250_000);
    }

    #[test]
    fn minimum_variance() {
        let rto_us = |variance_us| observe(&mut new_with_variance(variance_us), &[124; 100]);

        assert_eq!(rto_us(160_000), 124_000 + 4 * 20_000);
        assert_eq!(rto_us(320_000), 124_000 + 4 * 40_000);
    }

    #[test]
    fn sequences() {
        for (rtts, expected) in [
            // Stable.
            (
                &[124, 128, 123, 125, 127][..],
                &[372_000, 314_500, 268_313, 234_398, 234_724][..],
            ),
            // Unstable, that stabilizes after a while.
            (
                &[
                    124, 402, 728, 89, 126, 124, 122, 123, 124, 122, 124, 124, 124, 124,
                ],
                &[
                    372_000, 622_750, 800_000, 800_000, 800_000, 800_000, 709_247, 630_287,
                    561_742, 504_830, 453_768, 409_954, 372_264, 339_772,
                ],
            ),
        ] {
            let mut rto = new_with_variance(220_000);
            let rtos = rtts
                .iter()
                .map(|rtt_ms| observe(&mut rto, &[*rtt_ms]))
                .collect::<Vec<_>>();

            assert_eq!(rtos, expected);
        }

        for (variance_us, expected) in [(220_000, 234_000), (120_000, 184_000), (320_000, 284_000)]
        {
            let mut rto = new_with_variance(variance_us);

            assert_eq!(observe(&mut rto, &[124; 1000]), expected);
        }

        // RTTs below a millisecond are not rounded.
        let mut rto = new_with_variance(220_000);

        rto.observe_rtt_us(500);
        assert_eq!((rto.rto_us(), rto.srtt_us()), (MIN_RTO_US, 500));
    }
}
