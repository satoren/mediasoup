//! Conditions in which the media is sent.

use crate::rtc::rtp::codecs::test_utils::Random;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Stable,
    /// The capacity falls at once, and remains there.
    Fall,
    Rise,
    /// It goes down little by little.
    Ramp,
    /// It goes up and down all the time.
    Oscillation,
    /// It almost disappears for a while.
    Outage,
}

impl Kind {
    pub(super) const ALL: [Self; 6] = [
        Self::Stable,
        Self::Fall,
        Self::Rise,
        Self::Ramp,
        Self::Oscillation,
        Self::Outage,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    /// Simulcast, as Chromium sends 960x540.
    Camera,
    /// A single stream with temporal layers, as Chromium sends 1920x1080 with `contentHint` "detail".
    Screen,
}

impl Source {
    /// Of each stream.
    pub(super) fn bitrates(self) -> &'static [i64] {
        match self {
            Self::Camera => &[150_000, 350_000, 1_500_000],
            Self::Screen => &[2_300_000],
        }
    }

    /// Size of key frames compared to the average.
    pub(super) fn key_frame_factor(self) -> f64 {
        match self {
            Self::Camera => 4.0,
            Self::Screen => 16.0,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Scenario {
    pub(super) seed: u64,
    pub(super) kind: Kind,
    /// Instants in milliseconds since the measurement starts, and the capacity of the links since then.
    pub(super) capacities: Vec<(i64, i64)>,
    pub(super) duration_ms: i64,
    /// In each direction.
    pub(super) delay_ms: i64,
    /// On average.
    pub(super) jitter_ms: i64,
    pub(super) loss_percent: usize,
    pub(super) max_queue_ms: i64,
    pub(super) num_videos: usize,
    pub(super) num_viewers: usize,
    pub(super) temporal_layers: bool,
    pub(super) source: Source,
}

impl Scenario {
    /// The same seed always gives the same one.
    pub(super) fn random(source: Source, seed: u64) -> Self {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);

        for _ in 0..8 {
            random.next();
        }

        let kind = Kind::ALL[seed as usize % Kind::ALL.len()];
        let max_videos = if source == Source::Camera { 3 } else { 1 };
        let num_videos = 1 + random.below(max_videos);
        let mut capacity = |low: i64, high: i64| {
            (low + random.below((high - low) as usize) as i64) * 1000 * num_videos as i64
        };
        // The lowest layers always fit.
        let (low, high) = match source {
            Source::Camera => (capacity(300, 900), capacity(900, 3000)),
            Source::Screen => (capacity(1300, 2300), capacity(2300, 5000)),
        };
        let duration_ms = 20_000;
        let capacities = match kind {
            Kind::Stable => vec![(0, if random.below(2) == 0 { low } else { high })],
            Kind::Fall => vec![(0, high), (2000, low)],
            Kind::Rise => vec![(0, low), (2000, high)],
            Kind::Ramp => std::iter::once((0, high))
                .chain((1..=20).map(|step| (2000 + step * 500, high + (low - high) * step / 20)))
                .collect(),
            Kind::Oscillation => {
                let period_ms = 1000 + random.below(4000) as i64;

                std::iter::once((0, high))
                    .chain(
                        (1..=18_000 / period_ms)
                            .map(|step| (step * period_ms, if step % 2 == 0 { high } else { low })),
                    )
                    .collect()
            }
            Kind::Outage => {
                let duration_ms = 300 + random.below(2000) as i64;

                vec![(0, high), (2000, 30_000), (2000 + duration_ms, high)]
            }
        };

        Self {
            seed,
            kind,
            capacities,
            duration_ms,
            delay_ms: [5, 20, 50, 100][random.below(4)],
            jitter_ms: [0, 0, 10, 30][random.below(4)],
            loss_percent: [0, 0, 1, 5][random.below(4)],
            max_queue_ms: [100, 300, 1000][random.below(3)],
            num_videos,
            num_viewers: 1 + random.below(3),
            // Without them, a single stream can only be sent as it is.
            temporal_layers: random.below(2) == 0 || source == Source::Screen,
            source,
        }
    }
}
