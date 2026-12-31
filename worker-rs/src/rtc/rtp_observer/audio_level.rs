//! Tells the loudest Producers.

use crate::error::{ms_new_type_error, Result};
use crate::fbs::channel::ChannelNotificationBody;
use crate::fbs::rtc as fbs;
use crate::rtc::keys::ProducerKey;
use std::cmp::Reverse;

const MS_CLASS: &str = "RTC::AudioLevelObserver";

/// Audio needed in an interval to take a Producer into account.
const MIN_AUDIO_MS: u64 = 200;
/// Packets that are enough, no matter how much audio they carry.
const MAX_REQUIRED_LEVELS: u64 = 10;
const DEFAULT_PTIME_MS: u64 = 20;
/// Longest packet in Opus. A longer gap between two packets is due to DTX.
const MAX_PTIME_MS: u64 = 120;

#[derive(Debug)]
struct Entry {
    key: ProducerKey,
    id: String,
    /// Levels received in the current interval, in negative dBov.
    levels_sum: u64,
    levels_count: u64,
    /// Sequence number and RTP timestamp of the last packet.
    last_packet: Option<(u16, u32)>,
    /// Duration of the audio in each packet.
    ptime_ms: u64,
}

impl Entry {
    /// Consecutive packets tell how much audio each one carries.
    fn update_ptime(&mut self, seq: u16, timestamp: u32, clock_rate: u32) {
        let last_packet = self.last_packet.replace((seq, timestamp));
        let Some((_, last_timestamp)) =
            last_packet.filter(|(last_seq, _)| seq == last_seq.wrapping_add(1))
        else {
            return;
        };
        let units = u64::from(timestamp.wrapping_sub(last_timestamp));

        if let Some(ptime_ms) = (units * 1000)
            .checked_div(clock_rate.into())
            .filter(|ptime_ms| (1..=MAX_PTIME_MS).contains(ptime_ms))
        {
            self.ptime_ms = ptime_ms;
        }
    }

    fn reset(&mut self) {
        self.levels_sum = 0;
        self.levels_count = 0;
    }

    /// In dBov.
    fn average(&self) -> Option<i8> {
        let required_levels = (MIN_AUDIO_MS / self.ptime_ms).min(MAX_REQUIRED_LEVELS);

        (self.levels_count >= required_levels)
            .then(|| -((self.levels_sum as f64 / self.levels_count as f64).round() as i8))
    }
}

#[derive(Debug)]
pub(super) struct AudioLevelObserver {
    max_entries: usize,
    /// Minimum volume to be notified, in dBov.
    threshold: i8,
    entries: Vec<Entry>,
    /// Whether the last notification, if any, was not about volumes.
    silence: bool,
}

impl AudioLevelObserver {
    pub(super) fn new(max_entries: u16, threshold: i8) -> Result<Self> {
        if threshold > 0 {
            return Err(ms_new_type_error!(
                "AudioLevelObserver",
                "invalid threshold value {threshold}"
            ));
        }

        Ok(Self {
            max_entries: max_entries.into(),
            threshold,
            entries: Vec::new(),
            silence: true,
        })
    }

    /// It does nothing if it was already added.
    pub(super) fn add_producer(&mut self, key: ProducerKey, id: &str) {
        if self.entries.iter().all(|entry| entry.key != key) {
            self.entries.push(Entry {
                key,
                id: id.to_owned(),
                levels_sum: 0,
                levels_count: 0,
                last_packet: None,
                ptime_ms: DEFAULT_PTIME_MS,
            });
        }
    }

    pub(super) fn remove_producer(&mut self, key: ProducerKey) {
        self.entries.retain(|entry| entry.key != key);
    }

    pub(super) fn receive_level(
        &mut self,
        key: ProducerKey,
        level: u8,
        seq: u16,
        timestamp: u32,
        clock_rate: Option<u32>,
    ) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            if let Some(clock_rate) = clock_rate {
                entry.update_ptime(seq, timestamp, clock_rate);
            }

            entry.levels_sum += u64::from(level);
            entry.levels_count += 1;
        }
    }

    pub(super) fn pause(&mut self) -> Option<ChannelNotificationBody> {
        self.entries.iter_mut().for_each(Entry::reset);

        self.notify_silence()
    }

    /// Ends the current interval.
    pub(super) fn update(&mut self) -> Option<ChannelNotificationBody> {
        let mut volumes: Vec<_> = self
            .entries
            .iter()
            .filter_map(|entry| Some((entry.average()?, &entry.id)))
            .filter(|(volume, _)| *volume >= self.threshold)
            .map(|(volume, producer_id)| fbs::AudioLevelObserverVolume {
                producer_id: producer_id.clone(),
                volume,
            })
            .collect();

        self.entries.iter_mut().for_each(Entry::reset);

        if volumes.is_empty() {
            return self.notify_silence();
        }

        volumes.sort_by_key(|volume| Reverse(volume.volume));
        volumes.truncate(self.max_entries);
        self.silence = false;

        Some(ChannelNotificationBody::AudioLevelObserverVolumes(
            Box::new(fbs::AudioLevelObserverVolumesNotification { volumes }),
        ))
    }

    /// Unless it was already notified.
    fn notify_silence(&mut self) -> Option<ChannelNotificationBody> {
        (!std::mem::replace(&mut self.silence, true)).then(|| {
            ChannelNotificationBody::AudioLevelObserverSilence(Box::new(
                fbs::AudioLevelObserverSilenceNotification {},
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::SlotMap;

    #[test]
    fn volumes_and_silence() {
        let mut keys = SlotMap::<ProducerKey, ()>::with_key();
        let mut observer = AudioLevelObserver::new(2, -60).unwrap();
        let keys = ["a", "b", "c", "d"].map(|id| {
            let key = keys.insert(());

            observer.add_producer(key, id);
            key
        });
        let receive = |observer: &mut AudioLevelObserver, levels: [&[u8]; 4]| {
            for (key, levels) in keys.iter().zip(levels) {
                for level in levels {
                    observer.receive_level(*key, *level, 0, 0, None);
                }
            }
        };
        let validate = |observer: &mut AudioLevelObserver, expected: &[(&str, i8)]| {
            let Some(ChannelNotificationBody::AudioLevelObserverVolumes(body)) = observer.update()
            else {
                panic!("no volumes");
            };
            let volumes: Vec<_> = body
                .volumes
                .iter()
                .map(|volume| (volume.producer_id.as_str(), volume.volume))
                .collect();

            assert_eq!(volumes, expected);
        };
        let is_silence = |body| {
            matches!(
                body,
                Some(ChannelNotificationBody::AudioLevelObserverSilence(_))
            )
        };

        // Silence is not notified at the beginning.
        assert_eq!(observer.update(), None);

        // Rounded average. Producers with few packets are ignored.
        receive(
            &mut observer,
            [
                &[50; 10],
                &[30, 31, 30, 31, 30, 31, 30, 31, 30, 31],
                &[0; 9],
                &[40; 20],
            ],
        );
        validate(&mut observer, &[("b", -31), ("d", -40)]);
        assert!(is_silence(observer.update()));
        assert_eq!(observer.update(), None);

        // The threshold is included.
        receive(&mut observer, [&[60; 10], &[61; 10], &[127; 10], &[]]);
        validate(&mut observer, &[("a", -60)]);

        observer.remove_producer(keys[0]);
        receive(&mut observer, [&[10; 10], &[], &[20; 10], &[]]);
        validate(&mut observer, &[("c", -20)]);

        receive(&mut observer, [&[], &[], &[20; 10], &[]]);
        assert!(is_silence(observer.pause()));
        assert_eq!(observer.pause(), None);
        assert_eq!(observer.update(), None);
    }

    /// https://github.com/versatica/mediasoup/issues/1022
    #[test]
    fn required_packets_depend_on_their_duration() {
        const CLOCK_RATE: u32 = 48_000;

        for (ptime_ms, required) in [
            (10, 10),
            (20, 10),
            (30, 6),
            (40, 5),
            (60, 3),
            (100, 2),
            (120, 1),
        ] {
            let mut keys = SlotMap::<ProducerKey, ()>::with_key();
            let key = keys.insert(());
            let mut observer = AudioLevelObserver::new(1, -60).unwrap();
            // They wrap.
            let mut seq = u16::MAX - 2;
            let mut timestamp = u32::MAX - 100;
            let mut receive = |observer: &mut AudioLevelObserver, num_lost: u16, gap_ms, count| {
                seq = seq.wrapping_add(num_lost);

                for _ in 0..count {
                    seq = seq.wrapping_add(1);
                    timestamp = timestamp.wrapping_add(gap_ms * CLOCK_RATE / 1000);
                    observer.receive_level(key, 30, seq, timestamp, Some(CLOCK_RATE));
                }
            };

            observer.add_producer(key, "a");
            receive(&mut observer, 0, ptime_ms, 10);
            assert!(is_volumes(observer.update()), "{ptime_ms}");

            // Neither losses nor DTX change the duration.
            for (num_lost, gap_ms) in [(5, 50), (0, 400)] {
                receive(&mut observer, num_lost, gap_ms, 1);
                observer.update();
                receive(&mut observer, 0, ptime_ms, required - 1);
                assert!(!is_volumes(observer.update()), "{ptime_ms}");
                receive(&mut observer, 0, ptime_ms, required);
                assert!(is_volumes(observer.update()), "{ptime_ms}");
            }
        }
    }

    fn is_volumes(body: Option<ChannelNotificationBody>) -> bool {
        matches!(
            body,
            Some(ChannelNotificationBody::AudioLevelObserverVolumes(_))
        )
    }
}
