//! Spreads the packets over the time instead of sending each frame at once.
//!
//! Otherwise each frame fills the queue of the link, which delays everything else, looks like congestion
//! and loses packets if the queue is short. The routers that support L4S even mark packets that wait for
//! more than about a millisecond.

use std::collections::VecDeque;

/// Packets are sent a bit faster than the available bitrate, so that frames, whose size is variable, do
/// not accumulate. If it was higher, packets would be marked before the media fills the link, since
/// this is the bitrate that reaches it while there is something to send.
const PACING_FACTOR: f64 = 1.1;
/// Packets are sent even faster if they would have to wait for longer than this, up to
/// [`MAX_PACING_FACTOR`].
const TARGET_QUEUE_TIME_US: i64 = 250_000;
/// Otherwise a big key frame would be sent several times faster than what the link can deliver, which
/// makes the available bitrate fall.
const MAX_PACING_FACTOR: f64 = 2.0;
/// But they are sent as fast as needed not to wait for much longer than this, since the available bitrate
/// may be far below the real one. The end of a big frame does wait for longer, up to about 3 times, since
/// the bitrate falls along with the queue.
const MAX_QUEUE_TIME_US: i64 = 500_000;
/// Late timers are compensated by sending together what should have been sent during this time. It
/// must be longer than the resolution of the event loop, which is a millisecond.
const MAX_LAG_US: i64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PacketPriority {
    /// The receiver is already waiting for it.
    Retransmission,
    Media,
}

#[derive(Debug)]
struct Entry<T> {
    packet: T,
    /// Including what it takes in the network besides its length.
    size: usize,
}

/// Queue of packets to be sent.
#[derive(Debug)]
pub(crate) struct Pacer<T> {
    retransmissions: VecDeque<Entry<T>>,
    media: VecDeque<Entry<T>>,
    queued_bytes: i64,
    /// When the next packet can be sent, as if the previous ones had been sent on time.
    next_send_us: i64,
}

impl<T> Default for Pacer<T> {
    fn default() -> Self {
        Self {
            retransmissions: VecDeque::new(),
            media: VecDeque::new(),
            queued_bytes: 0,
            next_send_us: 0,
        }
    }
}

impl<T> Pacer<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.retransmissions.is_empty() && self.media.is_empty()
    }

    pub(crate) fn push(&mut self, packet: T, size: usize, priority: PacketPriority) {
        let queue = match priority {
            PacketPriority::Retransmission => &mut self.retransmissions,
            PacketPriority::Media => &mut self.media,
        };

        queue.push_back(Entry { packet, size });
        self.queued_bytes += size as i64;
    }

    /// Next packet if its time has come. It must be called until it returns `None`.
    pub(crate) fn pop(&mut self, available_bitrate: i64, now_us: i64) -> Option<T> {
        if self.next_send_us > now_us {
            return None;
        }

        let available_bitrate = available_bitrate as f64;
        let bitrate_to_wait_for =
            |time_us: i64| self.queued_bytes as f64 * 8_000_000.0 / time_us as f64;
        let bitrate = bitrate_to_wait_for(TARGET_QUEUE_TIME_US)
            .min(available_bitrate * MAX_PACING_FACTOR)
            .max(available_bitrate * PACING_FACTOR)
            .max(bitrate_to_wait_for(MAX_QUEUE_TIME_US))
            .max(1.0);
        let Entry { packet, size } = self
            .retransmissions
            .pop_front()
            .or_else(|| self.media.pop_front())?;

        self.queued_bytes -= size as i64;
        self.next_send_us = self.next_send_us.max(now_us - MAX_LAG_US)
            + (size as f64 * 8_000_000.0 / bitrate) as i64;

        Some(packet)
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        (!self.is_empty()).then_some(self.next_send_us)
    }
}

#[cfg(test)]
mod tests {
    use super::PacketPriority::{Media, Retransmission};
    use super::*;

    const START_US: i64 = 100_000_000;
    const SIZE: usize = 1100;
    /// A packet each millisecond.
    const BITRATE: i64 = 8_000_000;

    fn pop_all(pacer: &mut Pacer<u32>, now_us: i64) -> Vec<u32> {
        std::iter::from_fn(|| pacer.pop(BITRATE, now_us)).collect()
    }

    #[test]
    fn packets_are_spread() {
        let mut pacer = Pacer::default();

        assert!(pacer.is_empty());
        assert_eq!(pacer.next_timeout(), None);

        for packet in 0..10 {
            pacer.push(packet, SIZE, Media);
        }

        let mut now_us = START_US;

        // Nothing was sent recently.
        assert_eq!(pop_all(&mut pacer, now_us), [0, 1, 2]);

        for packet in 3..10 {
            assert_eq!(pacer.next_timeout(), Some(now_us + 1000));
            assert_eq!(pop_all(&mut pacer, now_us + 999), []);
            now_us += 1000;
            assert_eq!(pop_all(&mut pacer, now_us), [packet]);
        }

        assert_eq!(pacer.next_timeout(), None);

        // The last one still counts.
        pacer.push(10, SIZE, Media);
        assert_eq!(pop_all(&mut pacer, now_us), []);
        assert_eq!(pop_all(&mut pacer, now_us + 1000), [10]);
    }

    #[test]
    fn late_timers_are_compensated() {
        let mut pacer = Pacer::default();

        for packet in 0..100 {
            pacer.push(packet, SIZE, Media);
        }

        let num_sent: usize = (0..10)
            .map(|index| pop_all(&mut pacer, START_US + index * 1900).len())
            .sum();

        assert_eq!(num_sent, 3 + 9 * 1900 / 1000);
        // Up to some extent.
        assert_eq!(pop_all(&mut pacer, START_US + 50_000).len(), 3);
    }

    #[test]
    fn retransmissions_go_first() {
        let mut pacer = Pacer::default();

        for (packet, priority) in [
            (0, Media),
            (1, Retransmission),
            (2, Media),
            (3, Retransmission),
        ] {
            pacer.push(packet, 1, priority);
        }

        assert_eq!(pop_all(&mut pacer, START_US), [1, 3, 0, 2]);

        pacer.push(4, 1, Media);
        pacer.clear();
        assert!(pacer.is_empty());
        assert_eq!(pop_all(&mut pacer, START_US), []);
    }

    /// A big key frame is not sent much faster than what the link can deliver.
    #[test]
    fn bursts_are_limited() {
        // At the available bitrate 100 packets would be sent in that time.
        for (num_queued, num_sent_in_100_ms) in [(200, 110), (800, 200), (1500, 272)] {
            let mut pacer = Pacer::default();

            for packet in 0..num_queued {
                pacer.push(packet, 1000, Media);
            }

            let num_sent: usize = (0..100)
                .map(|index| pop_all(&mut pacer, START_US + index * 1000).len())
                .sum();

            assert!(
                num_sent.abs_diff(num_sent_in_100_ms) <= 5,
                "{num_queued} {num_sent}"
            );
        }
    }

    /// No matter how low the available bitrate is.
    #[test]
    fn packets_do_not_wait_forever() {
        for available_bitrate in [0, 30_000, 1_000_000] {
            let mut pacer = Pacer::default();
            let mut now_us = START_US;
            let mut num_sent = 0;

            // 8 Mbps.
            for packet in 0..2000 {
                pacer.push(packet, 1000, Media);
                num_sent += std::iter::from_fn(|| pacer.pop(available_bitrate, now_us)).count();
                now_us += 1000;
            }

            assert!(2000 - num_sent <= 500, "{num_sent}");
        }
    }
}
