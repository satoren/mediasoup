//! Sliding window rate meter.

use crate::utils::time;

pub(crate) const DEFAULT_WINDOW_US: i64 = 1_000_000;
/// Gives bits per second out of bytes.
pub(crate) const DEFAULT_BPS_SCALE: f32 = 8000.0;
pub(crate) const DEFAULT_WINDOW_ITEMS: u16 = 100;
/// Factor of the window within which the latest sample still counts as recent.
const RECENT_SAMPLE_MARGIN_FACTOR: f64 = 1.5;

#[derive(Debug, Clone, Copy, Default)]
struct Item {
    /// Sum of the sizes of its samples.
    count: u64,
    samples: u64,
}

/// Sample at which the measured period starts.
#[derive(Debug, Clone, Copy)]
struct FirstSample {
    time_ms: i64,
    /// Left out of the rate for as long as the period starts at it. Zeroed once its item expires.
    count: u64,
    item_index: usize,
}

/// Accumulates data into a ring of items of fixed duration that covers the whole window. It works
/// with a resolution of milliseconds.
///
/// Time is expected to increase monotonically. Going backwards is tolerated, being the data added
/// to the newest item.
#[derive(Debug, Clone)]
pub(crate) struct RateCalculator {
    window_ms: i64,
    item_ms: i64,
    scale: f64,
    /// How long after a sample the next one still counts as the same stretch of traffic.
    recent_sample_margin_ms: i64,
    items: Vec<Item>,
    newest_item_index: usize,
    newest_item_start_ms: i64,
    /// Expiration does not remove it since, from that point on, the period is the window itself.
    first_sample: Option<FirstSample>,
    last_sample_ms: Option<i64>,
    total_count: u64,
    total_samples: u64,
    /// Not affected by [`Self::reset()`].
    bytes: u64,
}

impl Default for RateCalculator {
    fn default() -> Self {
        Self::new(DEFAULT_WINDOW_US, DEFAULT_BPS_SCALE, DEFAULT_WINDOW_ITEMS)
    }
}

impl RateCalculator {
    /// The rate is `scale * size / milliseconds`.
    pub(crate) fn new(window_us: i64, scale: f32, window_items: u16) -> Self {
        let window_ms = time::us_to_ms(window_us).max(1);
        let items = i64::from(window_items).max(1);
        // Rounded up so that `items` items always cover the window.
        let item_ms = (window_ms + items - 1) / items;

        Self {
            window_ms,
            item_ms,
            scale: f64::from(scale).max(0.0),
            recent_sample_margin_ms: (RECENT_SAMPLE_MARGIN_FACTOR * window_ms as f64) as i64,
            items: vec![Item::default(); ((window_ms + item_ms - 1) / item_ms) as usize],
            newest_item_index: 0,
            newest_item_start_ms: 0,
            first_sample: None,
            last_sample_ms: None,
            total_count: 0,
            total_samples: 0,
            bytes: 0,
        }
    }

    pub(crate) fn with_window(window_us: i64) -> Self {
        Self::new(window_us, DEFAULT_BPS_SCALE, DEFAULT_WINDOW_ITEMS)
    }

    pub(crate) fn update(&mut self, size: usize, now_us: i64) {
        let mut now_ms = time::us_to_ms(now_us);
        // NOTE: Must be told before sliding the window, which may expire the data.
        let last_sample_is_recent = self.total_samples != 0
            && self
                .last_sample_ms
                .is_some_and(|last_ms| last_ms > now_ms - self.recent_sample_margin_ms);

        // Data older than the whole window is still data that went through.
        if !self.slide_window(now_ms) {
            now_ms = self.newest_item_start_ms;
        }

        // A stream that sends less often than the window keeps its period. Otherwise it would
        // restart at every sample and it would never be measured.
        if self.first_sample.is_none() || (self.total_samples == 0 && !last_sample_is_recent) {
            self.first_sample = Some(FirstSample {
                time_ms: now_ms,
                count: size as u64,
                item_index: self.newest_item_index,
            });
        }

        let item = &mut self.items[self.newest_item_index];

        item.count += size as u64;
        item.samples += 1;
        self.total_count += size as u64;
        self.total_samples += 1;
        self.bytes += size as u64;
        self.last_sample_ms = Some(now_ms);
    }

    /// Rate of the data within the window that ends now, computed over the period that such data
    /// spans.
    ///
    /// `None` if there is nothing to measure: no samples in the window, a period of a single
    /// millisecond or a single sample while the window is not filled.
    pub(crate) fn rate(&mut self, now_us: i64) -> Option<i64> {
        self.rate_with_overhead(0, now_us)
    }

    fn period_ms(&self, first_sample: FirstSample, now_ms: i64) -> i64 {
        (now_ms - first_sample.time_ms + 1).clamp(1, self.window_ms)
    }

    /// How many times longer the window is than the period that the data spans.
    pub(crate) fn window_factor(&self, now_us: i64) -> f64 {
        self.first_sample.map_or(1.0, |first_sample| {
            self.window_ms as f64 / self.period_ms(first_sample, time::us_to_ms(now_us)) as f64
        })
    }

    /// Same as [`Self::rate_with_overhead()`] but always over the whole window, even if it is not filled
    /// yet.
    pub(crate) fn rate_over_window(&mut self, overhead: i64, now_us: i64) -> i64 {
        self.slide_window(time::us_to_ms(now_us));

        let size = self.total_count as f64 + self.total_samples as f64 * overhead as f64;

        (size * self.scale / self.window_ms as f64) as i64
    }

    /// Same as [`Self::rate()`] but as if every sample had been `overhead` larger.
    pub(crate) fn rate_with_overhead(&mut self, overhead: i64, now_us: i64) -> Option<i64> {
        let now_ms = time::us_to_ms(now_us);

        self.slide_window(now_ms);

        let first_sample = self.first_sample?;

        if self.total_samples == 0 {
            return None;
        }

        let period_ms = self.period_ms(first_sample, now_ms);

        if period_ms <= 1 || (self.total_samples <= 1 && period_ms < self.window_ms) {
            return None;
        }

        // While the period starts at a sample, it does not cover the time that such a sample took
        // to arrive.
        let (count, samples) = if period_ms < self.window_ms && first_sample.count != 0 {
            (
                self.total_count - first_sample.count,
                self.total_samples - 1,
            )
        } else {
            (self.total_count, self.total_samples)
        };
        let count = (count as i64 + overhead * samples as i64).max(0);
        let rate = (count as f64 * self.scale / period_ms as f64 + 0.5).trunc();

        (rate < i64::MAX as f64).then_some(rate as i64)
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    pub(crate) fn reset(&mut self) {
        self.items.fill(Item::default());
        self.newest_item_index = 0;
        self.newest_item_start_ms = 0;
        self.first_sample = None;
        self.last_sample_ms = None;
        self.total_count = 0;
        self.total_samples = 0;
    }

    /// Expires old items. Returns `false`, doing nothing, if the time is older than the window.
    fn slide_window(&mut self, now_ms: i64) -> bool {
        let elapsed_ms = now_ms - self.newest_item_start_ms;

        if elapsed_ms <= -self.window_ms {
            return false;
        }

        if elapsed_ms < self.item_ms {
            return true;
        }

        let steps = elapsed_ms / self.item_ms;

        // A whole window elapsed.
        if steps >= self.items.len() as i64 {
            if self.total_samples != 0 {
                self.items.fill(Item::default());
                self.total_count = 0;
                self.total_samples = 0;
            }

            if let Some(first_sample) = &mut self.first_sample {
                first_sample.count = 0;
            }

            self.newest_item_index = 0;
            self.newest_item_start_ms = now_ms;

            return true;
        }

        for _ in 0..steps {
            self.newest_item_index = (self.newest_item_index + 1) % self.items.len();

            let item = std::mem::take(&mut self.items[self.newest_item_index]);

            self.total_count -= item.count;
            self.total_samples -= item.samples;

            if let Some(first_sample) = &mut self.first_sample {
                if first_sample.item_index == self.newest_item_index {
                    first_sample.count = 0;
                }
            }
        }

        // NOTE: Advance by whole items. Otherwise the ring would span more time than the window.
        self.newest_item_start_ms += steps * self.item_ms;

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_MS: i64 = 12_345_678;

    /// Milliseconds based wrapper.
    struct Meter(RateCalculator);

    impl Meter {
        fn new(window_ms: i64, scale: f32, items: u16) -> Self {
            Self(RateCalculator::new(window_ms * 1000, scale, items))
        }

        fn update(&mut self, size: usize, offset_ms: i64) {
            self.0.update(size, (NOW_MS + offset_ms) * 1000);
        }

        fn rate(&mut self, offset_ms: i64) -> Option<i64> {
            self.0.rate((NOW_MS + offset_ms) * 1000)
        }
    }

    #[test]
    fn overhead() {
        let mut without = Meter::new(1000, 8000.0, 100);
        let mut with = Meter::new(1000, 8000.0, 100);

        // Including the period in which the window is not filled yet and the one after a pause.
        for offset in (0..3000).step_by(70).chain((9000..12000).step_by(70)) {
            without.update(130, offset);
            with.update(100, offset);
            assert_eq!(
                with.0.rate_with_overhead(30, (NOW_MS + offset) * 1000),
                without.rate(offset)
            );
        }
    }

    #[test]
    fn rate_over_window() {
        let mut meter = Meter::new(1000, 8000.0, 100);
        let rate =
            |meter: &mut Meter, offset| meter.0.rate_over_window(30, (NOW_MS + offset) * 1000);

        assert_eq!(rate(&mut meter, 0), 0);

        for _ in 0..10 {
            meter.update(70, 0);
        }

        for offset in [0, 1, 500, 999] {
            assert_eq!(rate(&mut meter, offset), 8000);
        }

        assert_eq!(rate(&mut meter, 1000), 0);
    }

    #[test]
    fn rates_after_each_sample() {
        type Samples = &'static [(i64, usize, Option<i64>)];

        // (window ms, items, [(offset ms, size, rate)])
        let cases: [(i64, u16, Samples); 8] = [
            (1000, 100, &[(0, 5, None)]),
            (
                1000,
                100,
                &[
                    (0, 5, None),
                    (100, 2, Some(158)),
                    (300, 2, Some(106)),
                    (999, 4, Some(104)),
                ],
            ),
            (
                1000,
                100,
                &[(0, 5, None), (1000, 5, Some(40)), (2000, 5, Some(40))],
            ),
            (
                1000,
                1000,
                &[
                    (0, 5, None),
                    (999, 2, Some(56)),
                    (1001, 1, Some(24)),
                    (1001, 1, Some(32)),
                    (2000, 1, Some(24)),
                ],
            ),
            (
                1000,
                100,
                &[
                    (0, 5, None),
                    (999, 2, Some(56)),
                    (1001, 1, Some(24)),
                    (1001, 1, Some(32)),
                    (2000, 1, Some(8)),
                ],
            ),
            // It wraps.
            (
                1000,
                5,
                &[
                    (1000, 1, None),
                    (1200, 1, Some(40)),
                    (1400, 1, Some(40)),
                    (1600, 1, Some(40)),
                    (1800, 1, Some(40)),
                    (2000, 1, Some(40)),
                    (2200, 1, Some(40)),
                    (2400, 1, Some(40)),
                    (2600, 1, Some(40)),
                    (2800, 1, Some(40)),
                ],
            ),
            // https://github.com/versatica/mediasoup/issues/1316
            (
                1000,
                3,
                &[
                    (0, 1, None),
                    (333, 1, Some(24)),
                    (666, 1, Some(24)),
                    (999, 1, Some(32)),
                ],
            ),
            // The period is kept even if the samples are a whole window apart.
            (1000, 1000, &[(0, 1, None), (1000, 1, Some(8))]),
        ];

        for (window_ms, items, samples) in cases {
            let mut meter = Meter::new(window_ms, 8000.0, items);

            for (offset, size, rate) in samples {
                meter.update(*size, *offset);
                assert_eq!(meter.rate(*offset), *rate, "{samples:?} {offset}");
            }

            meter.0.reset();

            for (offset, size, _) in samples {
                meter.update(*size, *offset);
                // A time older than the window leaves the data untouched.
                assert_eq!(meter.rate(offset - NOW_MS), None);
            }

            let (offset, _, rate) = samples.last().unwrap();

            assert_eq!(meter.rate(*offset), *rate);
            assert_eq!(meter.0.rate(i64::MAX), None);
        }
    }

    #[test]
    fn lone_sample_is_measured_once_the_window_is_filled() {
        let mut meter = Meter::new(500, 8000.0, 500);

        assert_eq!(meter.rate(0), None);
        meter.update(500, 0);
        assert_eq!(meter.rate(498), None);
        assert_eq!(meter.rate(499), Some(8000));
        meter.update(500, 499);
        assert_eq!(meter.rate(499), Some(16000));
        assert_eq!(meter.rate(500), Some(8000));

        let mut meter = Meter::new(1000, 8000.0, 100);

        meter.update(5, 0);
        assert_eq!(meter.rate(999), Some(40));
        assert_eq!(meter.rate(1000), None);

        meter.0.reset();
        meter.update(1000, 0);
        meter.update(1000, 999);
        assert_eq!(meter.rate(999), Some(16000));
    }

    #[test]
    fn empty_samples_are_measured_as_zero() {
        let mut meter = Meter::new(500, 8000.0, 500);

        meter.update(500, 0);
        meter.update(0, 499);
        assert_eq!(meter.rate(499), Some(8000));
        assert_eq!(meter.rate(500), Some(0));
        assert_eq!(meter.rate(1000), None);

        meter.update(0, 1500);
        assert_eq!(meter.rate(1500), None);
        meter.update(0, 1501);
        assert_eq!(meter.rate(1501), Some(0));
    }

    #[test]
    fn long_silence_starts_a_new_period() {
        let mut meter = Meter::new(500, 8000.0, 500);
        let mut previous_error = 8_000_000;
        let mut rate = None;

        for i in 1..10_000 {
            meter.update(1000, i);
            rate = meter.rate(i);

            if let Some(rate) = rate {
                let error = (8_000_000 - rate).abs();

                assert!(error <= previous_error + 1);
                previous_error = error;
            }
        }

        assert_eq!(rate, Some(8_000_000));
        assert_eq!(meter.rate(10_500), None);
        meter.update(1000, 10_500);
        meter.update(1000, 10_501);
        assert_eq!(meter.rate(10_501), Some(4_000_000));

        meter.0.reset();
        assert_eq!(meter.rate(10_501), None);
        meter.update(1000, 10_501);
        meter.update(1000, 10_502);
        assert_eq!(meter.rate(10_502), Some(4_000_000));
    }

    #[test]
    fn samples_older_than_the_window_count() {
        let mut meter = Meter::new(1000, 8000.0, 1000);

        meter.update(1000, 0);
        meter.update(1000, 500);
        assert_eq!(meter.rate(500), Some(15968));
        meter.update(1000, -5000);
        assert_eq!(meter.0.bytes(), 3000);
        assert_eq!(meter.rate(500), Some(31936));
        // Several reads at the same time.
        assert_eq!(meter.rate(500), Some(31936));
    }

    #[test]
    fn too_high_rates_are_discarded() {
        let mut meter = Meter::new(1000, 1e30, 1000);

        meter.update(1000, 0);
        meter.update(1000, 1);
        assert_eq!(meter.rate(1), None);
    }

    #[test]
    fn items_do_not_drift() {
        let mut meter = Meter::new(1000, 8000.0, 100);

        for i in 0..=100 {
            meter.update(1, i * 11);
        }

        assert_eq!(meter.rate(1100), Some(91 * 8));

        let mut meter = Meter::new(1000, 8000.0, 3);

        for i in 0..100 {
            meter.update(1, i * 334);
        }

        assert_eq!(meter.rate(99 * 334), Some(24));
    }

    #[test]
    fn wrong_arguments_are_clamped() {
        for (window_ms, items, rate) in [(1000, 0, Some(80)), (1000, 1, Some(80)), (0, 100, None)] {
            let mut meter = Meter::new(window_ms, 8000.0, items);

            meter.update(5, 0);
            meter.update(5, 500);
            assert_eq!(meter.rate(500), rate);
        }
    }

    #[test]
    fn first_sample_expires_before_the_window_is_filled() {
        let mut meter = Meter::new(1000, 8000.0, 100);

        meter.update(1, 0);
        assert_eq!(meter.rate(2000), None);
        meter.update(100, 2005);
        meter.update(1, 2500);
        meter.update(1, 2600);
        assert_eq!(meter.rate(3000), Some(16));
    }

    #[test]
    fn quiet_periods() {
        let mut meter = Meter::new(500, 8000.0, 500);

        // Empty samples measure that there is no data, until the window is empty.
        meter.update(0, 0);
        assert_eq!(meter.rate(499), Some(0));
        assert_eq!(meter.rate(500), None);
        meter.update(0, 1500);
        assert_eq!(meter.rate(1500), None);
        meter.update(0, 1501);
        assert_eq!(meter.rate(1501), Some(0));

        // Samples as often as the window.
        let mut meter = Meter::new(1000, 1000.0, 1000);

        for i in 0..10 {
            meter.update(1, i * 1000);
            assert_eq!(meter.rate(i * 1000), (i > 0).then_some(1));
        }

        for items in [100, 1000] {
            let mut meter = Meter::new(1000, 8000.0, items);

            for offset in [0, 999, 1001, 2000] {
                meter.update(1, offset);
            }

            assert!(meter.rate(2000).is_some());
            assert_eq!(meter.rate(3001), None);
        }
    }

    #[test]
    fn rate_is_updated_with_samples_at_the_same_time() {
        let mut meter = Meter::new(1000, 8000.0, 100);

        meter.update(5, 0);

        for rate in [80, 160, 240] {
            meter.update(5, 500);
            assert_eq!(meter.rate(500), Some(rate));
            assert_eq!(meter.rate(500), Some(rate));
        }

        // Time 0 is not special.
        let mut calculator = RateCalculator::default();

        for _ in 0..2 {
            assert_eq!(calculator.rate(0), None);
            calculator.update(5, 0);
            calculator.update(5, 500_000);
            assert_eq!(calculator.rate(500_000), Some(80));
            calculator.reset();
        }
    }
}
