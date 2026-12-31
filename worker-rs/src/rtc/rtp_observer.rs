//! Observers of the audio of several Producers.

pub(crate) mod active_speaker;
pub(crate) mod audio_level;

use crate::error::{ms_new_type_error, Result};
use crate::fbs::channel::ChannelNotificationBody;
use crate::fbs::rtc as fbs;
use crate::rtc::keys::ProducerKey;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::rtp::parameters::MediaKind;
use active_speaker::ActiveSpeakerObserver;
use audio_level::AudioLevelObserver;

const MS_CLASS: &str = "RTC::RtpObserver";

#[derive(Debug)]
enum Kind {
    ActiveSpeaker(ActiveSpeakerObserver),
    AudioLevel(AudioLevelObserver),
}

/// Methods that change what is observed return the notification to be sent, if any.
#[derive(Debug)]
pub(crate) struct RtpObserver {
    kind: Kind,
    interval_us: i64,
    /// `None` while it is paused.
    timer_us: Option<i64>,
}

impl RtpObserver {
    pub(crate) fn new_active_speaker(
        options: &fbs::ActiveSpeakerObserverOptions,
        now_us: i64,
    ) -> Self {
        Self::new(
            Kind::ActiveSpeaker(ActiveSpeakerObserver::default()),
            options.interval.clamp(100, 5000),
            now_us,
        )
    }

    pub(crate) fn new_audio_level(
        options: &fbs::AudioLevelObserverOptions,
        now_us: i64,
    ) -> Result<Self> {
        Ok(Self::new(
            Kind::AudioLevel(AudioLevelObserver::new(
                options.max_entries,
                options.threshold,
            )?),
            options.interval.clamp(250, 5000),
            now_us,
        ))
    }

    fn new(kind: Kind, interval_ms: u16, now_us: i64) -> Self {
        let interval_us = i64::from(interval_ms) * 1000;

        Self {
            kind,
            interval_us,
            timer_us: Some(now_us + interval_us),
        }
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.timer_us.is_none()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.timer_us
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) -> Option<ChannelNotificationBody> {
        self.timer_us = Some(
            self.timer_us
                .filter(|timer_us| *timer_us <= now_us)
                .map(|_| now_us + self.interval_us)?,
        );

        match &mut self.kind {
            Kind::ActiveSpeaker(observer) => observer.update(now_us),
            Kind::AudioLevel(observer) => observer.update(),
        }
    }

    pub(crate) fn pause(&mut self) -> Option<ChannelNotificationBody> {
        self.timer_us.take()?;

        match &mut self.kind {
            Kind::ActiveSpeaker(_) => None,
            Kind::AudioLevel(observer) => observer.pause(),
        }
    }

    pub(crate) fn resume(&mut self, now_us: i64) {
        self.timer_us.get_or_insert(now_us + self.interval_us);
    }

    /// `is_paused` tells whether the Producer is paused.
    pub(crate) fn add_producer(
        &mut self,
        key: ProducerKey,
        id: &str,
        kind: MediaKind,
        is_paused: bool,
        now_us: i64,
    ) -> Result<()> {
        if kind != MediaKind::Audio {
            return Err(ms_new_type_error!("AddProducer", "not an audio Producer"));
        }

        match &mut self.kind {
            Kind::ActiveSpeaker(observer) => observer.add_producer(key, id, is_paused, now_us),
            Kind::AudioLevel(observer) => {
                observer.add_producer(key, id);

                Ok(())
            }
        }
    }

    /// Also to be called if the Producer is closed. It does nothing if the Producer was not added.
    pub(crate) fn remove_producer(
        &mut self,
        key: ProducerKey,
        now_us: i64,
    ) -> Option<ChannelNotificationBody> {
        match &mut self.kind {
            Kind::ActiveSpeaker(observer) => {
                let must_update = observer.remove_producer(key);

                // While it is paused nothing is notified, it is done once resumed.
                if must_update && self.timer_us.is_some() {
                    observer.update(now_us)
                } else {
                    None
                }
            }
            Kind::AudioLevel(observer) => {
                observer.remove_producer(key);

                None
            }
        }
    }

    /// It must only be called for Producers that were added.
    pub(crate) fn producer_paused(&mut self, key: ProducerKey) {
        match &mut self.kind {
            Kind::ActiveSpeaker(observer) => observer.set_producer_paused(key, true),
            Kind::AudioLevel(observer) => observer.remove_producer(key),
        }
    }

    /// It must only be called for Producers that were added.
    pub(crate) fn producer_resumed(&mut self, key: ProducerKey, id: &str) {
        match &mut self.kind {
            Kind::ActiveSpeaker(observer) => observer.set_producer_paused(key, false),
            Kind::AudioLevel(observer) => observer.add_producer(key, id),
        }
    }

    /// `clock_rate` is the one of the stream of the packet.
    pub(crate) fn receive_packet(
        &mut self,
        key: ProducerKey,
        packet: &Packet,
        clock_rate: Option<u32>,
        now_us: i64,
    ) {
        if self.is_paused() {
            return;
        }

        let Some(level) = packet.ssrc_audio_level() else {
            return;
        };

        match &mut self.kind {
            Kind::ActiveSpeaker(observer) => observer.receive_level(key, level.volume, now_us),
            Kind::AudioLevel(observer) => observer.receive_level(
                key,
                level.volume,
                packet.sequence_number(),
                packet.timestamp(),
                clock_rate,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::rtp::packet::Extension;
    use crate::rtc::rtp::parameters::RtpHeaderExtensionUriType;

    const NOW_US: i64 = 1_000_000;

    fn packet(level: Option<u8>) -> Packet {
        let mut packet = Packet::new();

        if let Some(level) = level {
            assert!(packet.set_extensions(&[Extension {
                uri: RtpHeaderExtensionUriType::SsrcAudioLevel,
                id: 1,
                value: &[0x80 | level],
            }]));
        }

        packet
    }

    fn audio_level(interval: u16) -> RtpObserver {
        RtpObserver::new_audio_level(
            &fbs::AudioLevelObserverOptions {
                max_entries: 1,
                threshold: -80,
                interval,
            },
            NOW_US,
        )
        .unwrap()
    }

    #[test]
    fn intervals_are_clamped() {
        for (interval, expected_ms) in [(0, 250), (300, 300), (6000, 5000)] {
            assert_eq!(
                audio_level(interval).next_timeout(),
                Some(NOW_US + expected_ms * 1000)
            );
        }

        for (interval, expected_ms) in [(0, 100), (300, 300), (6000, 5000)] {
            let observer = RtpObserver::new_active_speaker(
                &fbs::ActiveSpeakerObserverOptions { interval },
                NOW_US,
            );

            assert_eq!(observer.next_timeout(), Some(NOW_US + expected_ms * 1000));
        }
    }

    #[test]
    fn wrong_arguments() {
        let mut observer = audio_level(250);

        assert!(observer
            .add_producer(ProducerKey::default(), "", MediaKind::Video, false, NOW_US)
            .is_err());
        assert!(RtpObserver::new_audio_level(
            &fbs::AudioLevelObserverOptions {
                max_entries: 1,
                threshold: 1,
                interval: 250
            },
            NOW_US
        )
        .is_err());
    }

    #[test]
    fn dominant_speaker_removed_while_paused() {
        let mut keys = slotmap::SlotMap::<ProducerKey, ()>::with_key();
        let [a, b] = [(); 2].map(|()| keys.insert(()));
        let mut observer = RtpObserver::new_active_speaker(
            &fbs::ActiveSpeakerObserverOptions { interval: 300 },
            NOW_US,
        );
        let is_dominant = |body, expected_id: &str| {
            matches!(
                body,
                Some(ChannelNotificationBody::ActiveSpeakerObserverDominantSpeaker(body))
                    if body.producer_id == expected_id
            )
        };

        for (key, id) in [(a, "a"), (b, "b")] {
            observer
                .add_producer(key, id, MediaKind::Audio, false, NOW_US)
                .unwrap();
        }

        assert!(is_dominant(observer.handle_timeout(NOW_US + 300_000), "a"));
        assert_eq!(observer.pause(), None);
        assert_eq!(observer.remove_producer(a, NOW_US + 300_000), None);
        observer.resume(NOW_US + 300_000);
        assert!(is_dominant(observer.handle_timeout(NOW_US + 600_000), "b"));
    }

    #[test]
    fn pause() {
        let mut observer = audio_level(250);
        let key = ProducerKey::default();
        let receive_all = |observer: &mut RtpObserver| {
            for _ in 0..10 {
                observer.receive_packet(key, &packet(Some(20)), None, NOW_US);
                observer.receive_packet(key, &packet(None), None, NOW_US);
            }
        };

        observer
            .add_producer(key, "a", MediaKind::Audio, false, NOW_US)
            .unwrap();
        receive_all(&mut observer);
        assert_eq!(observer.handle_timeout(NOW_US + 249_999), None);
        assert!(matches!(
            observer.handle_timeout(NOW_US + 250_000),
            Some(ChannelNotificationBody::AudioLevelObserverVolumes(_))
        ));
        assert_eq!(observer.next_timeout(), Some(NOW_US + 500_000));
        assert!(matches!(
            observer.pause(),
            Some(ChannelNotificationBody::AudioLevelObserverSilence(_))
        ));
        assert_eq!(observer.pause(), None);
        assert!(observer.is_paused());
        receive_all(&mut observer);
        assert_eq!(observer.handle_timeout(NOW_US + 500_000), None);
        assert_eq!(observer.next_timeout(), None);
        observer.resume(NOW_US);
        observer.resume(NOW_US + 1);
        assert_eq!(observer.next_timeout(), Some(NOW_US + 250_000));
        assert_eq!(observer.handle_timeout(NOW_US + 250_000), None);
    }
}
