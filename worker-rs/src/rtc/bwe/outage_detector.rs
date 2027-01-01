//! Detection of the outages of the link and of when they are over.

use super::types::{apply_bitrate_factor, BandwidthUsage};
use std::collections::VecDeque;

/// Time during which almost everything must be lost to take it as an outage.
const LOSSES_WINDOW_US: i64 = 300_000;
/// Packets that must be sent meanwhile. A few ones may be lost for any other reason.
const MIN_PACKETS: usize = 10;
const MIN_LOSS_PERCENT: usize = 90;
/// Fraction of the bitrate before the drop below which it is an outage no matter the losses, which are fewer
/// if the queue of the link is long.
const OUTAGE_BITRATE_RATIO: f64 = 0.1;
/// Time until the estimate falls since almost everything is lost, and the one that the fall may take.
const MAX_DROP_DELAY_US: i64 = 1_000_000;
/// Fraction of the bitrate before the outage below which the current one is taken as a consequence of it.
const BITRATE_DROP_THRESHOLD: f64 = 0.66;
/// Fraction of the bitrate before the outage that is probed.
const PROBE_FRACTION: f64 = 0.85;
/// Time without congestion after which the outage may be over.
const MIN_TIME_WITHOUT_CONGESTION_US: i64 = 100_000;
/// Time until the next probe, since any of them may be lost. It is doubled every time.
const PROBING_INTERVAL_US: i64 = 300_000;
/// Time since the first probe. The link may have less capacity than before the outage, so its bitrate is no longer
/// pursued.
const RECOVERY_TIMEOUT_US: i64 = 10_000_000;
/// Time since the bitrate fell if there is not even a chance to probe.
const OUTAGE_TIMEOUT_US: i64 = 60_000_000;

/// What the remote endpoint reported about some packets, and how the estimate is after that.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LinkReport {
    pub(crate) num_packets: usize,
    pub(crate) num_lost_packets: usize,
    pub(crate) delay_state: BandwidthUsage,
    pub(crate) target_bitrate: i64,
    /// The target cannot be higher, no matter how the link is.
    pub(crate) max_bitrate: i64,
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
    /// Since when the target bitrate is lower than that.
    lower_since_us: Option<i64>,
    /// `None` if there was no large drop.
    dropped_at_us: Option<i64>,
    /// When almost everything was lost for the last time.
    last_outage_us: Option<i64>,
    /// `None` if there is congestion.
    uncongested_since_us: Option<i64>,
    first_probe_us: Option<i64>,
    last_probe_us: Option<i64>,
    next_probe_us: i64,
    probing_interval_us: i64,
}

impl Default for OutageDetector {
    fn default() -> Self {
        Self {
            reports: VecDeque::new(),
            bitrate_before_drop: 0,
            lower_since_us: None,
            dropped_at_us: None,
            last_outage_us: None,
            uncongested_since_us: None,
            first_probe_us: None,
            last_probe_us: None,
            next_probe_us: 0,
            probing_interval_us: PROBING_INTERVAL_US,
        }
    }
}

impl OutageDetector {
    pub(crate) fn handle_report(&mut self, report: LinkReport, now_us: i64) {
        // Otherwise a lower limit would look like a drop.
        self.bitrate_before_drop = self.bitrate_before_drop.min(report.max_bitrate);
        self.update_drop(report.target_bitrate, now_us);

        let is_huge_drop = report.target_bitrate
            < apply_bitrate_factor(self.bitrate_before_drop, OUTAGE_BITRATE_RATIO);

        // NOTE: The bitrate remains low until it recovers, so then it does not mean that the outage goes on.
        if self.is_almost_everything_lost(report, now_us) {
            self.last_outage_us = Some(now_us);

            // It is another one, unless what was lost is the probe.
            if self
                .last_probe_us
                .is_some_and(|probe_us| now_us - probe_us > MAX_DROP_DELAY_US)
            {
                self.reset_probing();
            }
        } else if is_huge_drop && !self.is_recovering(now_us) {
            self.last_outage_us = Some(now_us);
        }

        // The link is not back if what was probed does not fit, so the capacity just fell.
        if report.delay_state == BandwidthUsage::Overusing
            && self.first_probe_us.is_some()
            && self.is_recovering(now_us)
        {
            self.accept_bitrate(report.target_bitrate);
            self.last_outage_us = None;
        }

        // A single one may be lost for any other reason, but not if nothing else is received.
        let has_losses = report.num_lost_packets > 1
            || (report.num_lost_packets > 0 && report.num_lost_packets == report.num_packets);

        if report.delay_state == BandwidthUsage::Overusing || has_losses {
            self.uncongested_since_us = None;
        } else {
            self.uncongested_since_us.get_or_insert(now_us);
        }
    }

    /// Whether the estimate is low because of an outage, no matter whether it is over.
    pub(crate) fn is_recovering(&self, now_us: i64) -> bool {
        self.recovering_since(now_us).is_some()
    }

    /// When the estimate fell because of an outage, if it has not recovered yet.
    pub(crate) fn recovering_since(&self, now_us: i64) -> Option<i64> {
        self.dropped_at_us.filter(|dropped_at_us| {
            self.last_outage_us.is_some_and(|outage_us| {
                let is_too_late = match self.first_probe_us {
                    Some(probe_us) => now_us - probe_us.max(outage_us) > RECOVERY_TIMEOUT_US,
                    None => now_us - *dropped_at_us > OUTAGE_TIMEOUT_US,
                };

                *dropped_at_us - outage_us <= MAX_DROP_DELAY_US && !is_too_late
            })
        })
    }

    /// Returns the bitrate to be probed if the outage seems to be over. The losses that were reported
    /// during it must not be taken into account anymore.
    ///
    /// NOTE: It must also be called periodically. If a probe is lost the bitrate may be too low to send
    /// anything else, so there would be no more reports.
    pub(crate) fn bitrate_to_probe(&mut self, now_us: i64) -> Option<i64> {
        if !self.is_recovering(now_us)
            || self
                .uncongested_since_us
                .is_none_or(|since_us| now_us - since_us < MIN_TIME_WITHOUT_CONGESTION_US)
            || now_us < self.next_probe_us
        {
            return None;
        }

        self.first_probe_us.get_or_insert(now_us);
        self.last_probe_us = Some(now_us);
        self.next_probe_us = now_us + self.probing_interval_us;
        self.probing_interval_us *= 2;

        Some(apply_bitrate_factor(
            self.bitrate_before_drop,
            PROBE_FRACTION,
        ))
    }

    fn update_drop(&mut self, target_bitrate: i64, now_us: i64) {
        if target_bitrate >= self.bitrate_before_drop {
            return self.accept_bitrate(target_bitrate);
        }

        let is_large_drop =
            target_bitrate < apply_bitrate_factor(self.bitrate_before_drop, BITRATE_DROP_THRESHOLD);
        let has_recovered = self.dropped_at_us.is_some() && !is_large_drop;
        // NOTE: The bitrate may fall in several steps, and then the one before all of them is what matters. If it has
        // any other cause, or after so long, it is the new normal one.
        let is_accepted = !self.is_recovering(now_us)
            && now_us - *self.lower_since_us.get_or_insert(now_us) > MAX_DROP_DELAY_US;

        if has_recovered || is_accepted {
            self.accept_bitrate(target_bitrate);
        } else if is_large_drop {
            self.dropped_at_us.get_or_insert(now_us);
        }
    }

    /// From now on it is the normal one.
    fn accept_bitrate(&mut self, bitrate: i64) {
        self.bitrate_before_drop = bitrate;
        self.lower_since_us = None;
        self.dropped_at_us = None;
        self.reset_probing();
    }

    fn reset_probing(&mut self) {
        self.first_probe_us = None;
        self.last_probe_us = None;
        self.next_probe_us = 0;
        self.probing_interval_us = PROBING_INTERVAL_US;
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
        max_bitrate: i64,
    }

    impl Tester {
        /// It was sending before the capacity of the link changed.
        fn new() -> Self {
            let mut tester = Self {
                detector: OutageDetector::default(),
                now_us: 0,
                max_bitrate: i64::MAX,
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
                    max_bitrate: self.max_bitrate,
                },
                self.now_us,
            );
            self.detector.bitrate_to_probe(self.now_us)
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
        assert_eq!(tester.probes(70_000, 0), [150, 450, 1050, 2250, 4650, 9450]);
    }

    /// There are no more reports if the first probe is lost and nothing else can be sent.
    #[test]
    fn it_insists_without_reports() {
        let mut tester = Tester::new();

        tester.report(50, 49, BandwidthUsage::Overusing, 70_000);
        tester.report(1, 0, BandwidthUsage::Normal, 70_000);

        let probes: Vec<_> = (0..20)
            .filter(|step| {
                let now_us = tester.now_us + step * INTERVAL_US;

                tester.detector.bitrate_to_probe(now_us).is_some()
            })
            .collect();

        assert_eq!(probes, [2, 8]);
    }

    #[test]
    fn the_estimate_may_fall_later_than_the_losses() {
        for (delay_us, expected) in [(900_000, true), (1_100_000, false)] {
            let mut tester = Tester::new();

            tester.report(50, 49, BandwidthUsage::Normal, BITRATE);
            tester.now_us += delay_us - INTERVAL_US;
            tester.report(1, 0, BandwidthUsage::Overusing, 150_000);
            assert_eq!(!tester.probes(150_000, 0).is_empty(), expected);
        }
    }

    #[test]
    fn other_drops_change_what_is_pursued() {
        let mut tester = Tester::new();

        for _ in 0..=MAX_DROP_DELAY_US / INTERVAL_US + 1 {
            tester.report(10, 0, BandwidthUsage::Normal, 400_000);
        }

        tester.report(50, 50, BandwidthUsage::Overusing, 30_000);
        tester.report(1, 0, BandwidthUsage::Normal, 30_000);
        tester.report(1, 0, BandwidthUsage::Normal, 30_000);
        assert_eq!(
            tester.report(1, 0, BandwidthUsage::Normal, 30_000),
            Some(340_000)
        );
    }

    #[test]
    fn it_gives_up_if_what_was_probed_does_not_fit() {
        let mut tester = Tester::new();

        tester.report(50, 49, BandwidthUsage::Overusing, 70_000);
        assert!(tester.detector.is_recovering(tester.now_us));
        // Before probing it is still the outage.
        tester.report(1, 0, BandwidthUsage::Overusing, 70_000);

        while tester
            .report(1, 0, BandwidthUsage::Normal, 70_000)
            .is_none()
        {}

        tester.report(1, 0, BandwidthUsage::Overusing, 70_000);
        assert!(!tester.detector.is_recovering(tester.now_us));
        assert_eq!(tester.probes(70_000, 0), [0; 0]);
    }

    #[test]
    fn outages_may_be_long() {
        let mut tester = Tester::new();

        for _ in 0..30_000_000 / INTERVAL_US {
            assert_eq!(tester.report(10, 10, BandwidthUsage::Normal, 50_000), None);
        }

        assert!(!tester.probes(50_000, 0).is_empty());

        // There may be no feedback at all.
        let mut tester = Tester::new();

        tester.report(50, 49, BandwidthUsage::Overusing, 50_000);
        tester.now_us += 30_000_000;
        assert!(!tester.probes(50_000, 0).is_empty());
    }

    #[test]
    fn a_lower_limit_is_not_an_outage() {
        let mut tester = Tester::new();

        tester.max_bitrate = 50_000;
        tester.report(10, 0, BandwidthUsage::Normal, 50_000);
        assert!(!tester.detector.is_recovering(tester.now_us));
        assert_eq!(tester.probes(50_000, 0), [0; 0]);
    }

    #[test]
    fn a_huge_drop_is_an_outage() {
        for (bitrate, expected) in [(99_000, true), (100_000, false)] {
            let mut tester = Tester::new();

            tester.report(50, 25, BandwidthUsage::Overusing, bitrate);
            assert_eq!(!tester.probes(bitrate, 0).is_empty(), expected);
        }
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
        assert_eq!(tester.probes(150_000, 0), [0; 0]);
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
            .report(5, 1, BandwidthUsage::Normal, 70_000)
            .is_some());
    }

    #[test]
    fn it_waits_while_nothing_is_received() {
        let mut tester = Tester::new();

        tester.report(50, 50, BandwidthUsage::Overusing, 70_000);
        assert_eq!(tester.probes(70_000, 1), [0; 0]);
        assert_eq!(tester.probes(70_000, 0)[0], 150);
    }

    #[test]
    fn the_bitrate_before_the_drop_is_the_one_before_all_its_steps() {
        let mut tester = Tester::new();

        for bitrate in [700_000, 470_000, 99_000] {
            tester.report(10, 5, BandwidthUsage::Overusing, bitrate);
        }

        // `PROBE_BITRATE` is checked.
        assert_eq!(tester.probes(99_000, 0)[0], 150);
    }

    #[test]
    fn slow_drops_change_what_is_pursued() {
        let mut tester = Tester::new();

        for bitrate in [800_000, 600_000] {
            for _ in 0..=MAX_DROP_DELAY_US / INTERVAL_US + 1 {
                tester.report(10, 0, BandwidthUsage::Normal, bitrate);
            }
        }

        assert_eq!(tester.detector.bitrate_before_drop, 600_000);
    }

    #[test]
    fn it_probes_soon_after_every_outage() {
        let mut tester = Tester::new();

        tester.report(50, 50, BandwidthUsage::Overusing, 70_000);

        // The last one is at 4650 ms and the next one would be at 9450 ms.
        for _ in 0..6_000_000 / INTERVAL_US {
            tester.report(1, 0, BandwidthUsage::Normal, 70_000);
        }

        tester.report(100, 100, BandwidthUsage::Normal, 70_000);
        tester.now_us += LOSSES_WINDOW_US;
        assert_eq!(tester.probes(70_000, 0)[..2], [150, 450]);
    }

    #[test]
    fn a_lost_probe_is_not_another_outage() {
        let mut tester = Tester::new();
        let mut probes = Vec::new();

        tester.report(50, 50, BandwidthUsage::Overusing, 70_000);

        let start_us = tester.now_us;

        while tester.now_us - start_us < 4_000_000 {
            if tester
                .report(1, 0, BandwidthUsage::Normal, 70_000)
                .is_some()
            {
                probes.push((tester.now_us - start_us) / 1000);
                tester.report(50, 50, BandwidthUsage::Normal, 70_000);
            }
        }

        assert_eq!(probes, [150, 450, 1050, 2250]);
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
                150_000,
            );
            assert_eq!(tester.probes(150_000, 0), [0; 0]);
        }

        // The estimate did not fall.
        let mut tester = Tester::new();

        tester.report(50, 50, BandwidthUsage::Normal, BITRATE);
        assert_eq!(tester.probes(BITRATE, 0), [0; 0]);
    }
}
