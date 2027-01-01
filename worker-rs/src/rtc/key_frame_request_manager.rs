//! Limits the rate of key frame requests, and repeats the ones that get no key frame.

use std::collections::{BTreeMap, VecDeque};

/// Time after which a requested key frame is considered lost.
const KEY_FRAME_RETRANSMISSION_WAIT_US: i64 = 1_000_000;

#[derive(Debug)]
struct PendingKeyFrame {
    expires_at_us: i64,
    retry_on_timeout: bool,
}

impl PendingKeyFrame {
    fn new(now_us: i64) -> Self {
        Self {
            expires_at_us: now_us + KEY_FRAME_RETRANSMISSION_WAIT_US,
            retry_on_timeout: true,
        }
    }
}

/// While it exists the requests for its SSRC are postponed.
#[derive(Debug)]
struct Delayer {
    expires_at_us: i64,
    key_frame_requested: bool,
}

/// It must be polled after calling any method that takes the current time.
#[derive(Debug)]
pub(crate) struct KeyFrameRequestManager {
    /// 0 means disabled.
    key_frame_request_delay_us: i64,
    pending_key_frames: BTreeMap<u32, PendingKeyFrame>,
    delayers: BTreeMap<u32, Delayer>,
    events: VecDeque<u32>,
}

impl KeyFrameRequestManager {
    pub(crate) fn new(key_frame_request_delay_us: i64) -> Self {
        Self {
            key_frame_request_delay_us,
            pending_key_frames: BTreeMap::new(),
            delayers: BTreeMap::new(),
            events: VecDeque::new(),
        }
    }

    pub(crate) fn key_frame_needed(&mut self, ssrc: u32, now_us: i64) {
        if self.key_frame_request_delay_us > 0 {
            if let Some(delayer) = self.delayers.get_mut(&ssrc) {
                delayer.key_frame_requested = true;

                return;
            }

            self.add_delayer(ssrc, now_us);
        }

        if let Some(pending) = self.pending_key_frames.get_mut(&ssrc) {
            // Request it again if not received on time.
            pending.retry_on_timeout = true;

            return;
        }

        self.pending_key_frames
            .insert(ssrc, PendingKeyFrame::new(now_us));
        self.events.push_back(ssrc);
    }

    /// Same as [`Self::key_frame_needed()`] but always requesting it right now.
    pub(crate) fn force_key_frame_needed(&mut self, ssrc: u32, now_us: i64) {
        if self.key_frame_request_delay_us > 0 {
            self.add_delayer(ssrc, now_us);
        }

        self.pending_key_frames
            .insert(ssrc, PendingKeyFrame::new(now_us));
        self.events.push_back(ssrc);
    }

    /// A postponed request is also fulfilled by it, no matter why the key frame was sent.
    ///
    /// Besides, libwebrtc sends a key frame of all the simulcast streams if it is requested for any of
    /// them. So if it was recently requested for other SSRC, postpone the requests for this one as much as
    /// the ones for the other. Otherwise there would be as many key frames within the delay as streams.
    pub(crate) fn key_frame_received(&mut self, ssrc: u32) {
        self.pending_key_frames.remove(&ssrc);

        if let Some(delayer) = self.delayers.get_mut(&ssrc) {
            delayer.key_frame_requested = false;
        } else if let Some(expires_at_us) = self.delayers.values().map(|it| it.expires_at_us).max()
        {
            self.delayers.insert(
                ssrc,
                Delayer {
                    expires_at_us,
                    key_frame_requested: false,
                },
            );
        }
    }

    /// SSRC of the stream whose key frame must be requested.
    pub(crate) fn poll_event(&mut self) -> Option<u32> {
        self.events.pop_front()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        let pending = self.pending_key_frames.values().map(|it| it.expires_at_us);
        let delayers = self.delayers.values().map(|it| it.expires_at_us);

        pending.chain(delayers).min()
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        let requested = expired(&self.delayers, |it| it.expires_at_us <= now_us)
            .into_iter()
            .filter(|ssrc| {
                self.delayers
                    .remove(ssrc)
                    .is_some_and(|it| it.key_frame_requested)
            })
            .collect::<Vec<_>>();

        for ssrc in requested {
            self.key_frame_needed(ssrc, now_us);
        }

        for ssrc in expired(&self.pending_key_frames, |it| it.expires_at_us <= now_us) {
            let retry = self
                .pending_key_frames
                .remove(&ssrc)
                .is_some_and(|it| it.retry_on_timeout);

            // Best effort in case the PLI or FIR was lost. Do not retry again unless requested.
            if retry {
                self.pending_key_frames.insert(
                    ssrc,
                    PendingKeyFrame {
                        retry_on_timeout: false,
                        ..PendingKeyFrame::new(now_us)
                    },
                );
                self.events.push_back(ssrc);
            }
        }
    }

    fn add_delayer(&mut self, ssrc: u32, now_us: i64) {
        self.delayers.insert(
            ssrc,
            Delayer {
                expires_at_us: now_us + self.key_frame_request_delay_us,
                key_frame_requested: false,
            },
        );
    }
}

fn expired<T>(map: &BTreeMap<u32, T>, is_expired: impl Fn(&T) -> bool) -> Vec<u32> {
    map.iter()
        .filter(|(_, value)| is_expired(value))
        .map(|(ssrc, _)| *ssrc)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSRC: u32 = 1111;
    const MS: i64 = 1000;
    const WAIT: i64 = KEY_FRAME_RETRANSMISSION_WAIT_US;

    impl KeyFrameRequestManager {
        fn requests(&mut self) -> usize {
            std::iter::from_fn(|| self.poll_event())
                .inspect(|ssrc| assert_eq!(*ssrc, SSRC))
                .count()
        }

        /// Requests made at the next timeout, which must be the given one.
        fn requests_at(&mut self, now_us: i64) -> usize {
            assert_eq!(self.next_timeout(), Some(now_us));
            self.handle_timeout(now_us - 1);
            assert_eq!(self.requests(), 0);
            self.handle_timeout(now_us);
            self.requests()
        }
    }

    #[test]
    fn requested_once_and_not_received() {
        let mut manager = KeyFrameRequestManager::new(0);

        manager.key_frame_needed(SSRC, 0);
        assert_eq!(manager.requests(), 1);
        // Retried once, and then given up.
        assert_eq!(manager.requests_at(WAIT), 1);
        assert_eq!(manager.requests_at(2 * WAIT), 0);
        assert_eq!(manager.next_timeout(), None);
    }

    #[test]
    fn requested_many_times_and_not_received() {
        let mut manager = KeyFrameRequestManager::new(0);

        for _ in 0..4 {
            manager.key_frame_needed(SSRC, 0);
        }

        assert_eq!(manager.requests(), 1);
        assert_eq!(manager.requests_at(WAIT), 1);
        // Requested during the retry, so it is retried again.
        manager.key_frame_needed(SSRC, WAIT);
        assert_eq!(manager.requests(), 0);
        assert_eq!(manager.requests_at(2 * WAIT), 1);
    }

    #[test]
    fn received_on_time() {
        let mut manager = KeyFrameRequestManager::new(0);

        manager.key_frame_needed(SSRC, 0);
        manager.key_frame_received(SSRC);
        assert_eq!((manager.requests(), manager.next_timeout()), (1, None));
    }

    #[test]
    fn forced() {
        let mut manager = KeyFrameRequestManager::new(0);

        manager.key_frame_needed(SSRC, 0);
        manager.force_key_frame_needed(SSRC, 10);
        assert_eq!(manager.requests(), 2);
        assert_eq!(manager.requests_at(WAIT + 10), 1);
        manager.key_frame_received(SSRC);
        assert_eq!(manager.next_timeout(), None);
    }

    #[test]
    fn requested_within_the_delay() {
        let mut manager = KeyFrameRequestManager::new(500 * MS);

        for _ in 0..4 {
            manager.key_frame_needed(SSRC, 0);
        }

        assert_eq!(manager.requests(), 1);
        // The first request is still pending, so it is just retried.
        assert_eq!(manager.requests_at(500 * MS), 0);
        manager.key_frame_received(SSRC);
        manager.key_frame_needed(SSRC, 600 * MS);
        assert_eq!(manager.requests(), 0);
        assert_eq!(manager.requests_at(1000 * MS), 1);
    }

    #[test]
    fn received_within_the_delay() {
        let mut manager = KeyFrameRequestManager::new(500 * MS);

        manager.key_frame_needed(SSRC, 0);
        manager.key_frame_received(SSRC);
        assert_eq!(manager.requests(), 1);
        // This one is fulfilled by a key frame that was not requested because of it.
        manager.key_frame_needed(SSRC, 200 * MS);
        manager.key_frame_received(SSRC);
        assert_eq!(manager.requests_at(500 * MS), 0);
        assert_eq!(manager.next_timeout(), None);
    }

    #[test]
    fn received_because_of_a_request_for_other_stream() {
        const OTHER_SSRC: u32 = 2222;
        let mut manager = KeyFrameRequestManager::new(500 * MS);

        // Nobody requested this one, so it delays nothing.
        manager.key_frame_received(SSRC);
        assert_eq!(manager.next_timeout(), None);
        manager.key_frame_needed(OTHER_SSRC, 0);
        assert_eq!(manager.poll_event(), Some(OTHER_SSRC));
        manager.key_frame_received(OTHER_SSRC);
        manager.key_frame_received(SSRC);
        manager.key_frame_needed(SSRC, 100 * MS);
        assert_eq!(manager.requests(), 0);
        assert_eq!(manager.requests_at(500 * MS), 1);
    }

    #[test]
    fn forced_within_the_delay() {
        let mut manager = KeyFrameRequestManager::new(500 * MS);

        manager.key_frame_needed(SSRC, 0);
        manager.force_key_frame_needed(SSRC, 300 * MS);
        assert_eq!(manager.requests(), 2);
        manager.key_frame_needed(SSRC, 300 * MS);
        // The delay started again.
        assert_eq!(manager.requests_at(800 * MS), 0);
        assert_eq!(manager.requests_at(1300 * MS), 1);
    }
}
