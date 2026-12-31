//! Tells the dominant speaker.
//!
//! It implements "Dominant Speaker Identification for Multipoint Videoconferencing" by Ilana Volfin and
//! Israel Cohen, being its input the audio level RTP header extension (RFC 6464). It comes from
//! <https://github.com/jitsi/jitsi-utils/blob/master/src/main/java/org/jitsi/utils/dsi/DominantSpeakerIdentification.java>.

use crate::error::{ms_new_error, Result};
use crate::fbs::channel::ChannelNotificationBody;
use crate::fbs::rtc as fbs;
use crate::rtc::keys::ProducerKey;
use crate::utils::time::us_to_ms;

const MS_CLASS: &str = "RTC::ActiveSpeakerObserver";

/// Thresholds of the relative speech activities in the immediate, medium and long intervals.
const C1: f64 = 3.0;
const C2: f64 = 2.0;
const C3: f64 = 0.0;
/// Number of sub-bands, or of shorter intervals, in each interval.
const N1: u8 = 13;
const N2: u8 = 5;
const N3: u8 = 10;
const MEDIUMS_LEN: usize = N3 as usize;
const LEVELS_LEN: usize = N3 as usize * N2 as usize;
const MEDIUM_THRESHOLD: u8 = 7;
const LONG_THRESHOLD: u8 = 4;
const MAX_LEVEL: u8 = 127;
const SUBUNIT_LENGTH_N1: u8 = MAX_LEVEL.div_ceil(N1);
const MIN_LEVEL_WINDOW_LEN: u32 = 15 * 1000 / 20;
const MIN_ACTIVITY_SCORE: f64 = 1e-10;
/// The algorithm expects a level at this rate.
const LEVEL_INTERVAL_MS: i64 = 20;
const LEVEL_IDLE_TIMEOUT_MS: i64 = 40;
const SPEAKER_IDLE_TIMEOUT_MS: i64 = 60 * 60 * 1000;

fn binomial_coefficient(n: u8, r: u8) -> i64 {
    let r = r.max(n - r);

    (r + 1..=n)
        .rev()
        .zip(1..)
        .fold(1, |total, (i, j)| total * i64::from(i) / j)
}

fn activity_score(value: u8, max_value: u8, p: f64, lambda: f64) -> f64 {
    let value = value.min(max_value);
    let score = (binomial_coefficient(max_value, value) as f64).ln()
        + f64::from(value) * p.ln()
        + f64::from(max_value - value) * (1.0 - p).ln()
        - lambda.ln()
        + lambda * f64::from(value);

    score.max(MIN_ACTIVITY_SCORE)
}

/// Sets how many values of each longer interval are above the threshold. Returns whether anything
/// changed.
fn compute_bigs(littles: &[u8], bigs: &mut [u8], threshold: u8) -> bool {
    let littles_per_big = littles.len() / bigs.len();
    let mut changed = false;

    for (big, littles) in bigs.iter_mut().zip(littles.chunks(littles_per_big)) {
        let count = littles.iter().filter(|little| **little > threshold).count() as u8;

        changed |= std::mem::replace(big, count) != count;
    }

    changed
}

#[derive(Debug)]
struct Speaker {
    key: ProducerKey,
    id: String,
    paused: bool,
    /// In the immediate, medium and long intervals.
    activity_scores: [f64; 3],
    last_level_change_ms: i64,
    /// Estimation of the background noise.
    min_level: u8,
    next_min_level: u8,
    next_min_level_window_len: u32,
    /// Last ones, as a ring.
    levels: [u8; LEVELS_LEN],
    next_level_index: usize,
    /// From here on the newest values go first.
    immediates: [u8; LEVELS_LEN],
    mediums: [u8; MEDIUMS_LEN],
    longs: [u8; 1],
}

impl Speaker {
    fn new(key: ProducerKey, id: &str, paused: bool, now_ms: i64) -> Self {
        Self {
            key,
            id: id.to_owned(),
            paused,
            activity_scores: [MIN_ACTIVITY_SCORE; 3],
            last_level_change_ms: now_ms,
            min_level: 0,
            next_min_level: 0,
            next_min_level_window_len: 0,
            levels: [0; LEVELS_LEN],
            next_level_index: 0,
            immediates: [0; LEVELS_LEN],
            mediums: [0; MEDIUMS_LEN],
            longs: [0; 1],
        }
    }

    fn update_activity_scores(&mut self) {
        if !self.compute_immediates() {
            return;
        }

        self.activity_scores[0] = activity_score(self.immediates[0], N1, 0.5, 0.78);

        if !compute_bigs(&self.immediates, &mut self.mediums, MEDIUM_THRESHOLD) {
            return;
        }

        self.activity_scores[1] = activity_score(self.mediums[0], N2, 0.5, 24.0);

        if compute_bigs(&self.mediums, &mut self.longs, LONG_THRESHOLD) {
            self.activity_scores[2] = activity_score(self.longs[0], N3, 0.5, 47.0);
        }
    }

    fn compute_immediates(&mut self) -> bool {
        let threshold = self.min_level.saturating_add(SUBUNIT_LENGTH_N1);
        let (newer, older) = self.levels.split_at(self.next_level_index);
        let mut changed = false;

        for (immediate, level) in self
            .immediates
            .iter_mut()
            .zip(newer.iter().rev().chain(older.iter().rev()))
        {
            let value = if *level < threshold {
                0
            } else {
                level / SUBUNIT_LENGTH_N1
            };

            changed |= std::mem::replace(immediate, value) != value;
        }

        changed
    }

    /// Being 0 silence.
    fn level_changed(&mut self, level: u8, now_ms: i64) {
        if now_ms < self.last_level_change_ms {
            return;
        }

        // Packets may take longer because of DTX, other packetization time or a pause.
        let count = (now_ms - self.last_level_change_ms) / LEVEL_INTERVAL_MS;
        let level = level.min(MAX_LEVEL);

        self.last_level_change_ms = now_ms;

        for _ in 0..count.clamp(1, LEVELS_LEN as i64) {
            self.levels[self.next_level_index] = level;
            self.next_level_index = (self.next_level_index + 1) % LEVELS_LEN;
        }

        self.update_min_level(level);
    }

    fn update_min_level(&mut self, level: u8) {
        if level == 0 {
            return;
        }

        if self.min_level == 0 || self.min_level > level {
            self.min_level = level;
            self.next_min_level = 0;
            self.next_min_level_window_len = 0;

            return;
        }

        if self.next_min_level == 0 {
            self.next_min_level = level;
            self.next_min_level_window_len = 1;

            return;
        }

        self.next_min_level = self.next_min_level.min(level);
        self.next_min_level_window_len += 1;

        if self.next_min_level_window_len >= MIN_LEVEL_WINDOW_LEN {
            self.min_level =
                (f64::from(self.min_level) * f64::from(self.next_min_level)).sqrt() as u8;
            self.next_min_level = 0;
            self.next_min_level_window_len = 0;
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ActiveSpeakerObserver {
    speakers: Vec<Speaker>,
    dominant: Option<ProducerKey>,
    last_level_idle_ms: Option<i64>,
}

impl ActiveSpeakerObserver {
    pub(super) fn add_producer(
        &mut self,
        key: ProducerKey,
        id: &str,
        is_paused: bool,
        now_us: i64,
    ) -> Result<()> {
        if self.speaker(key).is_some() {
            return Err(ms_new_error!("AddProducer", "Producer already in map"));
        }

        self.speakers
            .push(Speaker::new(key, id, is_paused, us_to_ms(now_us)));

        Ok(())
    }

    /// Chooses another dominant speaker if it was the one removed.
    pub(super) fn remove_producer(
        &mut self,
        key: ProducerKey,
        now_us: i64,
    ) -> Option<ChannelNotificationBody> {
        self.speakers.retain(|speaker| speaker.key != key);

        if self.dominant != Some(key) {
            return None;
        }

        self.dominant = None;

        self.update(now_us)
    }

    pub(super) fn set_producer_paused(&mut self, key: ProducerKey, paused: bool) {
        if let Some(speaker) = self.speaker(key) {
            speaker.paused = paused;
        }
    }

    /// `level` is the one in the packet, being 127 silence.
    pub(super) fn receive_level(&mut self, key: ProducerKey, level: u8, now_us: i64) {
        if let Some(speaker) = self.speaker(key) {
            speaker.level_changed(MAX_LEVEL.saturating_sub(level), us_to_ms(now_us));
        }
    }

    /// Returns a notification if there is a new dominant speaker.
    pub(super) fn update(&mut self, now_us: i64) -> Option<ChannelNotificationBody> {
        let now_ms = us_to_ms(now_us);

        match self.last_level_idle_ms {
            Some(last_ms) if now_ms - last_ms < LEVEL_IDLE_TIMEOUT_MS => (),
            last_ms => {
                if last_ms.is_some() {
                    self.timeout_idle_levels(now_ms);
                }

                self.last_level_idle_ms = Some(now_ms);
            }
        }

        let index = self.compute_dominant()?;
        let speaker = &self.speakers[index];

        if self.dominant == Some(speaker.key) {
            return None;
        }

        self.dominant = Some(speaker.key);

        Some(
            ChannelNotificationBody::ActiveSpeakerObserverDominantSpeaker(Box::new(
                fbs::ActiveSpeakerObserverDominantSpeakerNotification {
                    producer_id: speaker.id.clone(),
                },
            )),
        )
    }

    fn speaker(&mut self, key: ProducerKey) -> Option<&mut Speaker> {
        self.speakers.iter_mut().find(|speaker| speaker.key == key)
    }

    /// Index of the speaker that must be the dominant one, or `None` if there are none.
    fn compute_dominant(&mut self) -> Option<usize> {
        if self.speakers.len() <= 1 {
            return self.speakers.len().checked_sub(1);
        }

        // If there is no dominant speaker, the first one is as good as any other.
        let current = self
            .speakers
            .iter()
            .position(|speaker| Some(speaker.key) == self.dominant)
            .unwrap_or(0);

        self.speakers[current].update_activity_scores();

        let current_scores = self.speakers[current].activity_scores;
        let mut dominant = current;
        let mut dominant_c2 = C2;

        for (index, speaker) in self.speakers.iter_mut().enumerate() {
            if index == current || speaker.paused {
                continue;
            }

            speaker.update_activity_scores();

            let relative = |interval: usize| {
                (speaker.activity_scores[interval] / current_scores[interval]).ln()
            };
            let (c1, c2, c3) = (relative(0), relative(1), relative(2));

            if c1 > C1 && c2 > C2 && c3 > C3 && c2 > dominant_c2 {
                dominant_c2 = c2;
                dominant = index;
            }
        }

        Some(dominant)
    }

    fn timeout_idle_levels(&mut self, now_ms: i64) {
        for speaker in &mut self.speakers {
            let idle_ms = now_ms - speaker.last_level_change_ms;

            if idle_ms > SPEAKER_IDLE_TIMEOUT_MS && Some(speaker.key) != self.dominant {
                speaker.paused = true;
            } else if idle_ms > LEVEL_IDLE_TIMEOUT_MS {
                speaker.level_changed(0, now_ms);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::SlotMap;

    const SILENCE: u8 = 127;
    const VOICE: u8 = 10;

    struct Conference {
        keys: SlotMap<ProducerKey, ()>,
        observer: ActiveSpeakerObserver,
        now_us: i64,
    }

    impl Conference {
        fn new() -> Self {
            Self {
                keys: SlotMap::with_key(),
                observer: ActiveSpeakerObserver::default(),
                now_us: 1_000_000,
            }
        }

        fn add(&mut self, id: &str) -> ProducerKey {
            let key = self.keys.insert(());

            self.observer
                .add_producer(key, id, false, self.now_us)
                .unwrap();
            key
        }

        /// Packets every 20 milliseconds and updates every 300. Returns the dominant speakers notified.
        fn talk(&mut self, duration_ms: i64, levels: &[(ProducerKey, u8)]) -> Vec<String> {
            let mut dominants = Vec::new();

            for i in 1..=duration_ms / 20 {
                self.now_us += 20_000;

                for (key, level) in levels {
                    self.observer.receive_level(*key, *level, self.now_us);
                }

                if i % 15 == 0 {
                    dominants.extend(dominant_id(self.observer.update(self.now_us)));
                }
            }

            dominants
        }
    }

    fn dominant_id(body: Option<ChannelNotificationBody>) -> Option<String> {
        match body? {
            ChannelNotificationBody::ActiveSpeakerObserverDominantSpeaker(body) => {
                Some(body.producer_id)
            }
            body => panic!("{body:?}"),
        }
    }

    #[test]
    fn math() {
        assert_eq!(
            [0, 1, 2, 5, 10].map(|r| binomial_coefficient(10, r)),
            [1, 10, 45, 252, 1]
        );
        assert_eq!(binomial_coefficient(13, 6), 1716);
        assert_eq!(SUBUNIT_LENGTH_N1, 10);
        // Nothing but silence.
        assert!((activity_score(0, N1, 0.5, 0.78) - MIN_ACTIVITY_SCORE).abs() < 1e-12);
        // ln(1) + 5 * ln(0.5) - ln(24) + 24 * 5
        assert!((activity_score(5, N2, 0.5, 24.0) - 113.356_210).abs() < 1e-5);
    }

    #[test]
    fn dominant_speaker() {
        let mut conference = Conference::new();

        assert_eq!(conference.observer.update(conference.now_us), None);

        let a = conference.add("a");

        // It is the only one.
        assert_eq!(conference.talk(300, &[(a, SILENCE)]), ["a"]);

        let b = conference.add("b");
        let c = conference.add("c");

        assert!(conference
            .observer
            .add_producer(b, "b", false, conference.now_us)
            .is_err());
        assert!(conference
            .talk(3000, &[(a, SILENCE), (b, SILENCE), (c, SILENCE)])
            .is_empty());
        // Somebody talks after some background noise.
        conference.talk(1000, &[(a, 100), (b, 100), (c, 100)]);
        assert_eq!(
            conference.talk(3000, &[(a, 100), (b, VOICE), (c, 100)]),
            ["b"]
        );
        // A short noise is not enough.
        assert!(conference
            .talk(100, &[(a, 100), (b, 100), (c, VOICE)])
            .is_empty());
        assert!(conference
            .talk(3000, &[(a, 100), (b, 100), (c, 100)])
            .is_empty());

        // Paused Producers are ignored.
        conference.observer.set_producer_paused(c, true);
        assert!(conference
            .talk(3000, &[(a, 100), (b, 100), (c, VOICE)])
            .is_empty());
        conference.observer.set_producer_paused(c, false);
        assert_eq!(
            conference.talk(3000, &[(a, 100), (b, 100), (c, VOICE)]),
            ["c"]
        );

        // Another one is chosen once it leaves.
        assert_eq!(
            dominant_id(conference.observer.remove_producer(b, conference.now_us)),
            None
        );
        assert_eq!(
            dominant_id(conference.observer.remove_producer(c, conference.now_us)),
            Some("a".to_owned())
        );
        assert_eq!(
            dominant_id(conference.observer.remove_producer(a, conference.now_us)),
            None
        );
    }

    #[test]
    fn idle_speakers() {
        let mut conference = Conference::new();
        let a = conference.add("a");
        let b = conference.add("b");

        conference.talk(1000, &[(a, 100), (b, 100)]);
        conference.talk(3000, &[(a, VOICE), (b, 100)]);
        // It stops sending packets, which counts as silence.
        assert_eq!(conference.talk(3000, &[(b, VOICE)]), ["b"]);
        assert_eq!(conference.observer.speakers[0].levels, [0; LEVELS_LEN]);

        // Since levels time out in every update, it only happens if there were none for an hour.
        conference.now_us += (SPEAKER_IDLE_TIMEOUT_MS + 1) * 1000;
        conference.observer.update(conference.now_us);
        assert!(conference.observer.speakers[0].paused);
        assert!(!conference.observer.speakers[1].paused);
    }

    #[test]
    fn min_level() {
        let mut speaker = Speaker::new(ProducerKey::default(), "", false, 0);

        speaker.level_changed(40, 0);
        assert_eq!(speaker.min_level, 40);
        speaker.level_changed(0, 0);
        assert_eq!(speaker.min_level, 40);

        for _ in 0..MIN_LEVEL_WINDOW_LEN {
            assert_eq!(speaker.min_level, 40);
            speaker.level_changed(90, 0);
        }

        // Geometric mean.
        assert_eq!(speaker.min_level, 60);
        speaker.level_changed(30, 0);
        assert_eq!(speaker.min_level, 30);
    }
}
