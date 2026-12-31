//! RtpObservers that observe the audio of several Producers.

use super::*;
use crate::fbs::rtc::{
    ActiveSpeakerObserverOptions, AudioLevelObserverOptions, RtpObserverAddProducerRequest,
    RtpObserverRemoveProducerRequest,
};

fn audio_level_observer(id: &str, threshold: i8) -> Body {
    Body::RouterCreateAudioLevelObserver(Box::new(fbs::RouterCreateAudioLevelObserverRequest {
        rtp_observer_id: id.to_owned(),
        options: Box::new(AudioLevelObserverOptions {
            max_entries: 2,
            threshold,
            interval: 500,
        }),
    }))
}

fn active_speaker_observer(id: &str) -> Body {
    Body::RouterCreateActiveSpeakerObserver(Box::new(
        fbs::RouterCreateActiveSpeakerObserverRequest {
            rtp_observer_id: id.to_owned(),
            options: Box::new(ActiveSpeakerObserverOptions { interval: 300 }),
        },
    ))
}

fn add(producer_id: &str) -> Body {
    Body::RtpObserverAddProducer(Box::new(RtpObserverAddProducerRequest {
        producer_id: producer_id.to_owned(),
    }))
}

fn remove(producer_id: &str) -> Body {
    Body::RtpObserverRemoveProducer(Box::new(RtpObserverRemoveProducerRequest {
        producer_id: producer_id.to_owned(),
    }))
}

fn close(id: &str) -> Body {
    Body::RouterCloseRtpObserver(Box::new(fbs::RouterCloseRtpObserverRequest {
        rtp_observer_id: id.to_owned(),
    }))
}

/// Two audio Producers, 'a' and 'b', observed by 'observer'.
struct Conference {
    tester: Tester,
    seq: u16,
}

impl Conference {
    fn new(observer: Body) -> Self {
        let mut tester = Tester::new();

        for (index, id) in ["a", "b"].into_iter().enumerate() {
            let mut request =
                produce_request("audio/opus", vec![encoding(SSRC + index as u32 * 10)]);

            request.producer_id = id.to_owned();
            request.rtp_parameters.mid = Some(id.to_owned());
            tester.produce(request);
        }

        tester.request("router", observer).unwrap();

        for id in ["a", "b"] {
            tester.request("observer", add(id)).unwrap();
        }

        tester.take();

        Self { tester, seq: 0 }
    }

    /// Each Producer sends packets of 20 ms with the given level, if any. Returns what the observer
    /// tells.
    fn talk(&mut self, duration_ms: i64, levels: [Option<u8>; 2]) -> Vec<String> {
        for _ in 0..duration_ms / 20 {
            self.seq += 1;

            for (index, level) in levels.into_iter().enumerate() {
                let Some(level) = level else {
                    continue;
                };

                self.tester.receive(&with_extensions(
                    packet(SSRC + index as u32 * 10, self.seq, &[1; 4]),
                    &[(Uri::SsrcAudioLevel, &[0x80 | level])],
                ));
            }

            self.tester.advance(20);
        }

        self.tester
            .events()
            .into_iter()
            .filter(|event| event.starts_with("observer"))
            .collect()
    }

    fn request(&mut self, id: &str, body: Body) {
        self.tester.request(id, body).unwrap();
    }
}

#[test]
fn audio_level() {
    let mut conference = Conference::new(audio_level_observer("observer", -60));

    // The threshold is included.
    assert_eq!(
        conference.talk(500, [Some(60), Some(30)]),
        ["observer volumes b:-30 a:-60"]
    );
    assert_eq!(
        conference.talk(500, [Some(61), Some(30)]),
        ["observer volumes b:-30"]
    );
    // Silence is notified once.
    assert_eq!(
        conference.talk(1500, [Some(61), None]),
        ["observer silence"]
    );

    // Paused Producers are ignored.
    conference.request("b", Body::ProducerPause(Box::default()));
    assert_eq!(
        conference.talk(500, [Some(10), Some(5)]),
        ["observer volumes a:-10"]
    );
    conference.request("b", Body::ProducerResume(Box::default()));
    assert_eq!(
        conference.talk(500, [None, Some(5)]),
        ["observer volumes b:-5"]
    );

    // The interval starts again once resumed.
    conference.request("observer", Body::RtpObserverPause(Box::default()));
    assert_eq!(
        conference.talk(1000, [Some(10), Some(5)]),
        ["observer silence"]
    );
    conference.request("observer", Body::RtpObserverResume(Box::default()));
    assert_eq!(conference.talk(480, [Some(10), Some(5)]), NOTHING);
    assert_eq!(
        conference.talk(20, [Some(10), Some(5)]),
        ["observer volumes b:-5 a:-10"]
    );

    conference.request("observer", remove("b"));
    assert_eq!(
        conference.talk(500, [Some(10), Some(5)]),
        ["observer volumes a:-10"]
    );
    // Added again, no matter how many times.
    conference.request("observer", add("b"));
    conference.request("observer", add("b"));
    assert_eq!(
        conference.talk(500, [Some(10), Some(5)]),
        ["observer volumes b:-5 a:-10"]
    );
    conference.request(
        "send",
        Body::TransportCloseProducer(Box::new(fbs::TransportCloseProducerRequest {
            producer_id: "b".to_owned(),
        })),
    );
    assert_eq!(
        conference.talk(500, [Some(10), None]),
        ["observer volumes a:-10"]
    );
    conference.request("router", close("observer"));
    assert_eq!(conference.talk(500, [Some(10), None]), NOTHING);
    assert_eq!(conference.tester.entity("observer"), None);
}

#[test]
fn active_speaker() {
    const NOISE: Option<u8> = Some(100);
    const VOICE: Option<u8> = Some(10);

    let mut conference = Conference::new(active_speaker_observer("observer"));

    // The first one until there is something better.
    assert_eq!(
        conference.talk(1200, [NOISE, NOISE]),
        ["observer dominant a"]
    );
    assert_eq!(
        conference.talk(3000, [NOISE, VOICE]),
        ["observer dominant b"]
    );
    // It is still the dominant one once paused.
    conference.request("b", Body::ProducerPause(Box::default()));
    assert_eq!(conference.talk(300, [NOISE, None]), NOTHING);
    conference.request("b", Body::ProducerResume(Box::default()));
    // Nothing is computed while the observer is paused.
    conference.request("observer", Body::RtpObserverPause(Box::default()));
    assert_eq!(conference.talk(3000, [VOICE, NOISE]), NOTHING);
    conference.request("observer", Body::RtpObserverResume(Box::default()));
    assert_eq!(
        conference.talk(3000, [VOICE, NOISE]),
        ["observer dominant a"]
    );
    // Other one is needed right now.
    conference.request(
        "send",
        Body::TransportCloseProducer(Box::new(fbs::TransportCloseProducerRequest {
            producer_id: "a".to_owned(),
        })),
    );
    assert_eq!(conference.tester.events(), ["observer dominant b"]);
    conference.request("observer", remove("b"));
    assert_eq!(conference.talk(600, [None, VOICE]), NOTHING);
    conference.request("observer", add("b"));
    assert_eq!(conference.talk(300, [None, VOICE]), ["observer dominant b"]);
    assert_eq!(
        conference.tester.request_error("observer", add("b")),
        "Producer already in map"
    );
}

#[test]
fn wrong_requests_are_rejected() {
    let mut conference = Conference::new(audio_level_observer("observer", -60));
    let tester = &mut conference.tester;
    let mut request = produce_request("video/VP8", vec![encoding(3000)]);

    request.producer_id = "video".to_owned();
    request.rtp_parameters.mid = Some("video".to_owned());
    tester.produce(request);

    for (id, body, error) in [
        (
            "router",
            active_speaker_observer("observer"),
            "an RtpObserver with same id already exists \
             [method:router.createActiveSpeakerObserver]",
        ),
        (
            "router",
            audio_level_observer("other", 1),
            "invalid threshold value 1",
        ),
        (
            "router",
            close("other"),
            "RtpObserver not found [method:router.closeRtpObserver]",
        ),
        ("observer", add("foo"), "Producer not found"),
        ("observer", remove("foo"), "Producer not found"),
        ("observer", add("video"), "not an audio Producer"),
        (
            "observer",
            Body::ProducerPause(Box::default()),
            "unknown method 'producer.pause'",
        ),
    ] {
        assert_eq!(tester.request_error(id, body), error);
    }

    assert_eq!(tester.entity("other"), None);
}
