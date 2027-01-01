//! How the media was seen.

use super::scenario::Kind;
use super::*;

/// Nobody can know that the capacity went down before it happens, so what happens during this time is
/// told apart.
const REACTION_US: i64 = 1000 * MS;
const LONG_QUEUE_US: i64 = 200 * MS;
/// Time without frames since which the video looks frozen.
const FREEZE_US: i64 = 300 * MS;

pub(super) type Column = fn(&Report) -> f64;

/// Averages of all the viewers. Times are in seconds.
#[derive(Debug, Clone)]
pub(super) struct Report {
    pub(super) seed: u64,
    pub(super) kind: Kind,
    /// Time with a long queue right after the capacity goes down, and the rest of the time.
    pub(super) queue_after_drop_s: f64,
    pub(super) queue_s: f64,
    /// Percentage of the packets that were dropped by the queue.
    pub(super) dropped_percent: f64,
    /// Time that the video is frozen, by video.
    pub(super) frozen_after_drop_s: f64,
    pub(super) frozen_s: f64,
    pub(super) longest_freeze_s: f64,
    pub(super) fps: f64,
    /// 95th percentile of the time since a frame is captured until it is shown, in milliseconds.
    pub(super) delay_ms: f64,
    /// Bitrate of what was seen, compared to what would fit in the link.
    pub(super) usage_percent: f64,
    /// Key frames per second that each sender was asked for.
    pub(super) key_frames: f64,
    pub(super) layer_changes: f64,
}

impl Report {
    pub(super) fn new(
        scenario: &Scenario,
        key_frames: f64,
        viewers: &[(Viewer, Link)],
        from_us: i64,
        to_us: i64,
    ) -> Self {
        let mut report = Self {
            seed: scenario.seed,
            kind: scenario.kind,
            queue_after_drop_s: 0.0,
            queue_s: 0.0,
            dropped_percent: 0.0,
            frozen_after_drop_s: 0.0,
            frozen_s: 0.0,
            longest_freeze_s: 0.0,
            fps: 0.0,
            delay_ms: 0.0,
            usage_percent: 0.0,
            key_frames,
            layer_changes: 0.0,
        };
        let bitrates = scenario.source.bitrates();
        let num_viewers = viewers.len() as f64;
        let seconds = (to_us - from_us) as f64 / 1e6;

        for (viewer, link) in viewers {
            let drops: Vec<_> = link.drops().collect();
            let is_after_drop = |at_us: i64| {
                drops
                    .iter()
                    .any(|drop_us| (*drop_us..drop_us + REACTION_US).contains(&at_us))
            };

            for (at_us, queue_us) in link.queue.iter().filter(|(at_us, _)| *at_us >= from_us) {
                if *queue_us > LONG_QUEUE_US {
                    *(if is_after_drop(*at_us) {
                        &mut report.queue_after_drop_s
                    } else {
                        &mut report.queue_s
                    }) += link::SAMPLE_INTERVAL_US as f64 / 1e6 / num_viewers;
                }
            }

            let sent: Vec<_> = link.sent.iter().filter(|it| it.0 >= from_us).collect();
            let num_dropped = sent.iter().filter(|(.., dropped)| *dropped).count();

            report.dropped_percent +=
                100.0 * num_dropped as f64 / sent.len().max(1) as f64 / num_viewers;

            let num_videos = viewer.videos.len() as f64;
            let weight = 1.0 / num_viewers / num_videos;
            let mut seen_bits = 0.0;

            for video in &viewer.videos {
                let shown: Vec<_> = video
                    .shown
                    .iter()
                    .filter(|it| it.at_us >= from_us)
                    .collect();
                let instants = std::iter::once(from_us)
                    .chain(shown.iter().map(|it| it.at_us))
                    .chain([to_us]);

                for (previous_us, at_us) in instants.clone().zip(instants.skip(1)) {
                    let gap_us = at_us - previous_us;

                    if gap_us < FREEZE_US {
                        continue;
                    }

                    let after_drop_us: i64 = drops
                        .iter()
                        .map(|drop_us| {
                            (at_us.min(drop_us + REACTION_US) - previous_us.max(*drop_us)).max(0)
                        })
                        .sum::<i64>()
                        .min(gap_us);

                    report.frozen_after_drop_s += after_drop_us as f64 / 1e6 * weight;
                    report.frozen_s += (gap_us - after_drop_us) as f64 / 1e6 * weight;
                    report.longest_freeze_s = report.longest_freeze_s.max(gap_us as f64 / 1e6);
                }

                report.fps += shown.len() as f64 / seconds * weight;
                report.delay_ms += percentile(shown.iter().map(|it| it.delay_us), 95) * weight;
                report.layer_changes += shown
                    .windows(2)
                    .filter(|pair| pair[0].layer != pair[1].layer)
                    .count() as f64
                    * weight;
                seen_bits += shown
                    .iter()
                    .map(|it| {
                        // Average size of the frames of its layer.
                        bitrates[usize::from(it.layer)] as f64 * sender::FRAME_INTERVAL_US as f64
                            / 1e6
                    })
                    .sum::<f64>();
            }

            let max_bitrate = bitrates.iter().max().unwrap() * viewer.videos.len() as i64;
            let possible_bits = link
                .queue
                .iter()
                .filter(|(at_us, _)| *at_us >= from_us)
                .map(|(at_us, _)| {
                    link.capacity(*at_us).min(max_bitrate) as f64 * link::SAMPLE_INTERVAL_US as f64
                        / 1e6
                })
                .sum::<f64>();

            report.usage_percent += 100.0 * seen_bits / possible_bits / num_viewers;
        }

        report
    }

    pub(super) const COLUMNS: [(&'static str, Column); 12] = [
        ("queue s", |it| it.queue_s),
        ("(drop)", |it| it.queue_after_drop_s),
        ("lost %", |it| it.dropped_percent),
        ("frozen s", |it| it.frozen_s),
        ("(drop)", |it| it.frozen_after_drop_s),
        ("longest", |it| it.longest_freeze_s),
        (">=3 s %", |it| {
            if it.longest_freeze_s >= 3.0 {
                100.0
            } else {
                0.0
            }
        }),
        ("fps", |it| it.fps),
        ("delay ms", |it| it.delay_ms),
        ("usage %", |it| it.usage_percent),
        ("key/s", |it| it.key_frames),
        ("changes", |it| it.layer_changes),
    ];
}

fn percentile(values: impl Iterator<Item = i64>, percent: usize) -> f64 {
    let mut values: Vec<_> = values.collect();

    values.sort_unstable();

    values
        .get(values.len() * percent / 100)
        .map_or(0.0, |value| *value as f64 / MS as f64)
}
