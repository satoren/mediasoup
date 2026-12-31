//! Tells the loudest Producers.

use crate::error::{ms_new_type_error, Result};
use crate::fbs::channel::ChannelNotificationBody;
use crate::fbs::rtc as fbs;
use crate::rtc::keys::ProducerKey;
use std::cmp::Reverse;

const MS_CLASS: &str = "RTC::AudioLevelObserver";

/// Packets needed in an interval to take a Producer into account.
const MIN_LEVELS: u64 = 10;

#[derive(Debug)]
struct Entry {
    key: ProducerKey,
    id: String,
    /// Levels received in the current interval, in negative dBov.
    levels_sum: u64,
    levels_count: u64,
}

impl Entry {
    fn reset(&mut self) {
        self.levels_sum = 0;
        self.levels_count = 0;
    }

    /// In dBov.
    fn average(&self) -> Option<i8> {
        (self.levels_count >= MIN_LEVELS)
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
            });
        }
    }

    pub(super) fn remove_producer(&mut self, key: ProducerKey) {
        self.entries.retain(|entry| entry.key != key);
    }

    pub(super) fn receive_level(&mut self, key: ProducerKey, level: u8) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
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
                    observer.receive_level(*key, *level);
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
}
