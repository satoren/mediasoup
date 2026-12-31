//! Offset between the wall clock of a remote sender and the local monotonic clock.

use crate::logger::ms_warn_tag;

const MS_CLASS: &str = "RTC::RemoteClockOffsetEstimator";

/// Number of most recent samples whose median is taken.
const WINDOW_SIZE: usize = 7;
/// Number of samples needed to report an offset.
const MIN_SAMPLE_COUNT: usize = 3;

/// `local_us = remote_us + offset_us`
///
/// Each sample is the arrival time of a Sender Report minus the NTP time that it carries, so it also
/// has the one way delay, which is removed with half of the RTT. The median rejects delay spikes.
///
/// An instance must be shared by all RTP streams with the same CNAME, since they come from the same
/// clock. Based on `RemoteNtpTimeEstimator` of libwebrtc.
#[derive(Debug, Default)]
pub(crate) struct RemoteClockOffsetEstimator {
    /// Oldest first.
    samples: Vec<i64>,
    last_local_arrival_us: Option<i64>,
    offset_us: Option<i64>,
}

impl RemoteClockOffsetEstimator {
    /// `remote_ntp_us` is the NTP field of the Sender Report. If the RTT is unknown, the sample
    /// carries the one way delay.
    pub(crate) fn add_sender_report(
        &mut self,
        remote_ntp_us: i64,
        local_arrival_us: i64,
        rtt_us: Option<i64>,
    ) {
        // Without NTP timestamp.
        if remote_ntp_us == 0 {
            return;
        }

        // Take a single sample per compound packet. Otherwise a delayed one would bias the median.
        if self.last_local_arrival_us == Some(local_arrival_us) {
            return;
        }

        self.last_local_arrival_us = Some(local_arrival_us);

        if self.samples.len() == WINDOW_SIZE {
            self.samples.remove(0);
        }

        self.samples
            .push(local_arrival_us - remote_ntp_us - rtt_us.unwrap_or(0) / 2);

        if self.samples.len() >= MIN_SAMPLE_COUNT {
            let mut sorted = self.samples.clone();

            sorted.sort_unstable();
            self.offset_us = Some(sorted[sorted.len() / 2]);
        }
    }

    pub(crate) fn offset_us(&self) -> Option<i64> {
        self.offset_us
    }

    /// `None` if there is no offset yet or if the given time does not map into the local clock.
    pub(crate) fn remote_us_to_local_us(&self, remote_us: i64) -> Option<i64> {
        let local_us = remote_us.saturating_add(self.offset_us?);

        if local_us < 0 {
            ms_warn_tag!(
                Rtcp,
                "RemoteUsToLocalUs",
                "remote time does not map into our clock [remoteUs:{remote_us}]"
            );

            return None;
        }

        Some(local_us)
    }

    #[cfg(test)]
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REMOTE_BASE_US: i64 = 3_976_000_000_000_000;
    const LOCAL_BASE_US: i64 = 1_000_000_000;
    const BASE_OFFSET_US: i64 = LOCAL_BASE_US - REMOTE_BASE_US;

    /// Feeds Sender Reports one second apart, starting at the given index.
    fn feed(
        estimator: &mut RemoteClockOffsetEstimator,
        first: usize,
        count: usize,
        owd_us: i64,
        rtt_us: Option<i64>,
    ) {
        for idx in first..first + count {
            let elapsed_us = idx as i64 * 1_000_000;

            estimator.add_sender_report(
                REMOTE_BASE_US + elapsed_us,
                LOCAL_BASE_US + elapsed_us + owd_us,
                rtt_us,
            );
        }
    }

    #[test]
    fn min_sample_count_is_required() {
        let mut estimator = RemoteClockOffsetEstimator::default();

        feed(&mut estimator, 0, 2, 0, Some(0));
        assert_eq!(estimator.offset_us(), None);
        assert_eq!(estimator.remote_us_to_local_us(REMOTE_BASE_US), None);
        feed(&mut estimator, 2, 1, 0, Some(0));
        assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US));

        for elapsed_us in [0, 500_000] {
            assert_eq!(
                estimator.remote_us_to_local_us(REMOTE_BASE_US + elapsed_us),
                Some(LOCAL_BASE_US + elapsed_us)
            );
        }

        assert_eq!(estimator.remote_us_to_local_us(0), None);

        estimator.reset();
        assert_eq!(estimator.offset_us(), None);
        feed(&mut estimator, 2, 3, 0, Some(0));
        assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US));
    }

    #[test]
    fn half_of_the_rtt_is_removed() {
        for (rtt_us, delay_us) in [(None, 40_000), (Some(80_000), 0)] {
            let mut estimator = RemoteClockOffsetEstimator::default();

            feed(&mut estimator, 0, 3, 40_000, rtt_us);
            assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US + delay_us));
        }
    }

    #[test]
    fn delay_changes() {
        let mut estimator = RemoteClockOffsetEstimator::default();

        // Delayed Sender Reports only matter once they are the majority.
        feed(&mut estimator, 0, 7, 0, Some(0));
        feed(&mut estimator, 7, 3, 300_000, Some(0));
        assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US));
        feed(&mut estimator, 10, 1, 300_000, Some(0));
        assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US + 300_000));
    }

    #[test]
    fn clock_drift() {
        let mut estimator = RemoteClockOffsetEstimator::default();

        for idx in 0..14 {
            estimator.add_sender_report(
                REMOTE_BASE_US + idx * 1_000_000,
                LOCAL_BASE_US + idx * 1_001_000,
                Some(0),
            );

            match idx {
                6 => assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US + 3000)),
                13 => assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US + 10_000)),
                _ => {}
            }
        }
    }

    #[test]
    fn ignored_sender_reports() {
        let mut estimator = RemoteClockOffsetEstimator::default();

        for idx in 0..3 {
            // In the same compound packet.
            estimator.add_sender_report(REMOTE_BASE_US + idx * 1000, LOCAL_BASE_US, Some(0));
            // Without NTP.
            estimator.add_sender_report(0, LOCAL_BASE_US + 1 + idx, Some(0));
        }

        assert_eq!(estimator.offset_us(), None);
        feed(&mut estimator, 1, 2, 0, Some(0));
        assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US));
    }

    #[test]
    fn single_delay_is_filtered() {
        let mut estimator = RemoteClockOffsetEstimator::default();

        feed(&mut estimator, 0, 3, 20_000, None);
        feed(&mut estimator, 3, 1, 520_000, None);
        assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US + 20_000));
        feed(&mut estimator, 4, 3, 20_000, None);
        assert_eq!(estimator.offset_us(), Some(BASE_OFFSET_US + 20_000));
    }
}
