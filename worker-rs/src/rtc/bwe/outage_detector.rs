//! Detection of the outages of the link and of when they are over.

use super::types::{apply_bitrate_factor, BandwidthUsage};
use std::collections::VecDeque;

/// Time during which almost everything must be lost to take it as an outage.
const LOSSES_WINDOW_US: i64 = 300_000;
/// Packets that must be sent meanwhile. A few ones may be lost for any other reason.
const MIN_PACKETS: usize = 10;
const MIN_LOSS_PERCENT: usize = 90;
/// Fraction of the bitrate before the outage below which the current one is taken as a consequence of it.
const BITRATE_DROP_THRESHOLD: f64 = 0.66;
/// Fraction of the bitrate before the outage that is probed.
const PROBE_FRACTION: f64 = 0.85;
/// Time without congestion after which the outage may be over.
const MIN_TIME_WITHOUT_CONGESTION_US: i64 = 100_000;
/// Time until the next probe, which is doubled every time.
const PROBING_INTERVAL_US: i64 = 1_000_000;
/// The link may have less capacity than before the outage, so its bitrate is no longer pursued.
const RECOVERY_TIMEOUT_US: i64 = 10_000_000;

/// What the remote endpoint reported about some packets, and how the estimate is after that.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LinkReport {
    pub(crate) num_packets: usize,
    pub(crate) num_lost_packets: usize,
    pub(crate) delay_state: BandwidthUsage,
    pub(crate) target_bitrate: i64,
}

/// During an outage the estimate falls to almost nothing, and so does what is sent. Then it takes very
/// long until there are enough measures that say that the link is fine again. But the bitrate before the
/// outage is known, so it can be probed right away.
///
/// NOTE: It is not done if the capacity just falls, since the link is usually still like that. The probes
/// would fill its queue again.
#[derive(Debug, Clone)]
pub(crate) struct OutageDetector {
    /// When they were reported, packets, and how many of them were lost.
    reports: VecDeque<(i64, usize, usize)>,
    /// Last target bitrate that was not a consequence of a large drop.
    bitrate_before_drop: i64,
    /// `None` if there was no large drop.
    dropped_at_us: Option<i64>,
    /// Whether the drop is due to an outage.
    is_outage: bool,
    uncongested_since_us: Option<i64>,
    next_probe_us: i64,
    probing_interval_us: i64,
}

impl Default for OutageDetector {
    fn default() -> Self {
        Self {
            reports: VecDeque::new(),
            bitrate_before_drop: 0,
            dropped_at_us: None,
            is_outage: false,
            uncongested_since_us: None,
            next_probe_us: 0,
            probing_interval_us: PROBING_INTERVAL_US,
        }
    }
}

impl OutageDetector {
    /// Returns the bitrate to be probed if the outage seems to be over. The losses that were reported
    /// during it must not be taken into account anymore.
    pub(crate) fn handle_report(&mut self, report: LinkReport, now_us: i64) -> Option<i64> {
        self.update_drop(report.target_bitrate, now_us);
        self.is_outage |= self.is_almost_everything_lost(report, now_us);

        // A single one may be lost for any other reason.
        if report.delay_state == BandwidthUsage::Overusing || report.num_lost_packets > 1 {
            self.uncongested_since_us = None;

            return None;
        }

        let uncongested_since_us = *self.uncongested_since_us.get_or_insert(now_us);

        if !self.is_outage
            || self.dropped_at_us.is_none()
            || report.delay_state != BandwidthUsage::Normal
            || now_us - uncongested_since_us < MIN_TIME_WITHOUT_CONGESTION_US
            || now_us < self.next_probe_us
        {
            return None;
        }

        self.next_probe_us = now_us + self.probing_interval_us;
        self.probing_interval_us *= 2;

        Some(apply_bitrate_factor(
            self.bitrate_before_drop,
            PROBE_FRACTION,
        ))
    }

    fn update_drop(&mut self, target_bitrate: i64, now_us: i64) {
        let has_recovered = target_bitrate
            >= apply_bitrate_factor(self.bitrate_before_drop, BITRATE_DROP_THRESHOLD);
        let is_too_late = self
            .dropped_at_us
            .is_some_and(|dropped_at_us| now_us - dropped_at_us > RECOVERY_TIMEOUT_US);

        if has_recovered || is_too_late {
            *self = Self {
                reports: std::mem::take(&mut self.reports),
                bitrate_before_drop: target_bitrate,
                uncongested_since_us: self.uncongested_since_us,
                ..Self::default()
            };
        } else {
            self.dropped_at_us.get_or_insert(now_us);
        }
    }

    fn is_almost_everything_lost(&mut self, report: LinkReport, now_us: i64) -> bool {
        self.reports
            .push_back((now_us, report.num_packets, report.num_lost_packets));

        while self
            .reports
            .front()
            .is_some_and(|(at_us, ..)| now_us - at_us > LOSSES_WINDOW_US)
        {
            self.reports.pop_front();
        }

        let num_packets: usize = self.reports.iter().map(|(_, packets, _)| packets).sum();
        let num_lost_packets: usize = self.reports.iter().map(|(.., lost)| lost).sum();

        num_packets >= MIN_PACKETS && num_lost_packets * 100 >= num_packets * MIN_LOSS_PERCENT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BITRATE: i64 = 1_000_000;
    const PROBE_BITRATE: i64 = 850_000;
    const INTERVAL_US: i64 = 50_000;

    struct Tester {
        detector: OutageDetector,
        now_us: i64,
    }

    impl Tester {
        /// It was sending before the capacity of the link changed.
        fn new() -> Self {
            let mut tester = Self {
                detector: OutageDetector::default(),
                now_us: 0,
            };

            assert_eq!(tester.report(10, 0, BandwidthUsage::Normal, BITRATE), None);
            tester.now_us += LOSSES_WINDOW_US;

            tester
        }

        fn report(
            &mut self,
            num_packets: usize,
            num_lost_packets: usize,
            delay_state: BandwidthUsage,
            target_bitrate: i64,
        ) -> Option<i64> {
            self.now_us += INTERVAL_US;
            self.detector.handle_report(
                LinkReport {
                    num_packets,
                    num_lost_packets,
                    delay_state,
                    target_bitrate,
                },
                self.now_us,
            )
        }

        /// Reports for a while after a drop, and returns when the probes were requested.
        fn probes(&mut self, target_bitrate: i64, num_lost_packets: usize) -> Vec<i64> {
            let start_us = self.now_us;

            (0..400)
                .filter_map(|_| {
                    self.report(1, num_lost_packets, BandwidthUsage::Normal, target_bitrate)
                        .map(|bitrate| {
                            assert_eq!(bitrate, PROBE_BITRATE);

                            (self.now_us - start_us) / 1000
                        })
                })
                .collect()
        }
    }

    #[test]
    fn it_probes_after_an_outage() {
        let mut tester = Tester::new();

        // The estimate may fall in several steps.
        for bitrate in [BITRATE, 120_000, 70_000] {
            assert_eq!(
                tester.report(50, 49, BandwidthUsage::Overusing, bitrate),
                None
            );
        }

        // More and more separated, until it gives up.
        assert_eq!(tester.probes(70_000, 0), [150, 1150, 3150, 7150]);
    }

    #[test]
    fn it_stops_once_the_bitrate_recovers() {
        let mut tester = Tester::new();

        tester.report(50, 50, BandwidthUsage::Overusing, 70_000);
        tester.report(1, 0, BandwidthUsage::Normal, 70_000);
        tester.report(1, 0, BandwidthUsage::Normal, 70_000);
        assert_eq!(
            tester.report(1, 0, BandwidthUsage::Normal, 70_000),
            Some(PROBE_BITRATE)
        );
        tester.report(10, 0, BandwidthUsage::Normal, 800_000);
        assert_eq!(tester.probes(800_000, 0), [0; 0]);
        // It was not due to the outage.
        assert_eq!(tester.probes(70_000, 0), [0; 0]);
    }

    #[test]
    fn it_waits_while_there_is_congestion() {
        let mut tester = Tester::new();

        tester.report(50, 50, BandwidthUsage::Overusing, 70_000);

        for _ in 0..10 {
            assert_eq!(tester.report(1, 0, BandwidthUsage::Overusing, 70_000), None);
            assert_eq!(tester.report(5, 2, BandwidthUsage::Normal, 70_000), None);
            assert_eq!(tester.report(1, 0, BandwidthUsage::Normal, 70_000), None);
        }

        assert_eq!(
            tester.report(1, 0, BandwidthUsage::Underusing, 70_000),
            None
        );
        assert!(tester
            .report(1, 1, BandwidthUsage::Normal, 70_000)
            .is_some());
    }

    #[test]
    fn other_drops_are_not_outages() {
        // Half of the packets or too few of them.
        for (num_packets, num_lost_packets) in [(50, 25), (50, 44), (8, 8)] {
            let mut tester = Tester::new();

            tester.report(
                num_packets,
                num_lost_packets,
                BandwidthUsage::Overusing,
                70_000,
            );
            assert_eq!(tester.probes(70_000, 0), [0; 0]);
        }

        // The estimate did not fall.
        let mut tester = Tester::new();

        tester.report(50, 50, BandwidthUsage::Normal, BITRATE);
        assert_eq!(tester.probes(BITRATE, 0), [0; 0]);
    }
}
