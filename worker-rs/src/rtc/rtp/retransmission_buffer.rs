//! Packets sent to a Consumer that may have to be retransmitted.

use crate::logger::ms_warn_tag;
use crate::rtc::rtp::codecs::Encoder;
use crate::rtc::rtp::packet::Packet;
use crate::utils::number::SeqNumber;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

const MS_CLASS: &str = "RTC::RTP::RetransmissionBuffer";

/// Packet as received by the Producer and what is needed to rebuild the one that was sent.
///
/// NOTE: There is one per packet and Consumer, and by the time that its slot is used again it is no longer
/// in the CPU cache, which takes a good part of the time needed to forward the packet. So keep it small.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    /// Shared with other Consumers.
    pub(crate) packet: Rc<Packet>,
    /// How its payload was rewritten.
    pub(crate) encoder: Option<Encoder>,
    pub(crate) sequence_number: u16,
    pub(crate) timestamp: u32,
    pub(crate) marker: bool,
    pub(crate) stored_at_us: i64,
}

const _: () = assert!(size_of::<Option<Item>>() <= 32);

impl Item {
    /// `sent` is the packet to be sent and `original` the one that it was made of.
    pub(crate) fn new(
        sent: &Packet,
        original: &Rc<Packet>,
        encoder: Option<Encoder>,
        now_us: i64,
    ) -> Self {
        Self {
            packet: Rc::clone(original),
            encoder,
            sequence_number: sent.sequence_number(),
            timestamp: sent.timestamp(),
            marker: sent.has_marker(),
            stored_at_us: now_us,
        }
    }

    /// Creates the packet that was sent.
    fn rebuild(&self, ssrc: u32) -> Packet {
        let mut packet = Packet::clone(&self.packet);

        packet.set_ssrc(ssrc);
        packet.set_sequence_number(self.sequence_number);
        packet.set_timestamp(self.timestamp);
        packet.set_marker(self.marker);

        if let Some(encoder) = &self.encoder {
            packet.encode_payload(encoder);
        }

        packet
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RetransmissionBufferParams {
    /// The one of all the packets sent.
    pub(crate) ssrc: u32,
    /// Number of items (blank slots included) above which the ones stored more than
    /// `min_retention_us` ago are removed.
    pub(crate) max_items: usize,
    /// Number of items (blank slots included) that is never exceeded. It cannot be lower than
    /// `max_items`.
    pub(crate) absolute_max_items: usize,
    pub(crate) min_retention_us: i64,
    pub(crate) max_retransmission_delay_us: i64,
    pub(crate) clock_rate: u32,
}

/// Items sorted by sequence number, whose timestamps never decrease. It only covers the range of
/// sequence numbers between the oldest and the newest items.
#[derive(Debug)]
pub(crate) struct RetransmissionBuffer {
    params: RetransmissionBufferParams,
    /// `None` for those not stored. Neither the first nor the last one are `None`.
    items: VecDeque<Option<Item>>,
    /// Last time that the stored items were retransmitted, by sequence number. Few of them are.
    resent_at_us: HashMap<u16, i64>,
}

impl RetransmissionBuffer {
    pub(crate) fn new(params: RetransmissionBufferParams) -> Self {
        debug_assert!(params.max_items > 0 && params.absolute_max_items >= params.max_items);

        Self {
            params,
            items: VecDeque::new(),
            resent_at_us: HashMap::new(),
        }
    }

    pub(crate) fn contains(&self, seq: u16) -> bool {
        self.index(seq)
            .is_some_and(|index| self.items[index].is_some())
    }

    fn get_recent(&self, seq: u16, now_us: i64) -> Option<&Item> {
        self.items[self.index(seq)?]
            .as_ref()
            .filter(|item| now_us - item.stored_at_us <= self.params.max_retransmission_delay_us)
    }

    /// Last time that a stored packet was retransmitted.
    pub(crate) fn resent_at_us(&self, seq: u16) -> Option<i64> {
        self.resent_at_us.get(&seq).copied()
    }

    /// Approximate length of a packet that can be retransmitted.
    pub(crate) fn packet_len(&self, seq: u16, now_us: i64) -> Option<usize> {
        self.get_recent(seq, now_us).map(|item| item.packet.len())
    }

    /// Returns the packet to retransmit, and whether it is its first retransmission. `None` if it is not
    /// stored, or if it was stored longer than the maximum retransmission delay ago.
    pub(crate) fn resend(&mut self, seq: u16, now_us: i64) -> Option<(Packet, bool)> {
        let packet = self.get_recent(seq, now_us)?.rebuild(self.params.ssrc);
        let is_first = self.resent_at_us.insert(seq, now_us).is_none();

        Some((packet, is_first))
    }

    /// Index of its slot, if any.
    fn index(&self, seq: u16) -> Option<usize> {
        let (oldest_seq, _) = self.oldest()?;

        if seq.is_lower_than(oldest_seq) {
            return None;
        }

        Some(usize::from(seq.wrapping_sub(oldest_seq))).filter(|index| *index < self.items.len())
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
        self.resent_at_us.clear();
    }

    /// Returns `false` if the item is discarded because it is too old or it does not fit among the
    /// stored ones.
    pub(crate) fn insert(&mut self, item: Item) -> bool {
        const FUNC: &str = "Insert";

        let (ssrc, seq, timestamp) = (self.params.ssrc, item.sequence_number, item.timestamp);
        let warn = |reason: &str| {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "{reason} [ssrc:{ssrc}, seq:{seq}, timestamp:{timestamp}]"
            );
        };

        if let Some((newest_seq, newest_timestamp)) = self.newest() {
            if seq.is_lower_than(newest_seq) && timestamp.is_higher_than(newest_timestamp) {
                warn("packet has lower seq but higher timestamp than newest packet in the buffer, emptying the buffer");
                self.clear();
            } else {
                // NOTE: After a huge packet loss the received packet may be the one with the highest
                // timestamp even if its sequence number looks older.
                self.remove_too_old(if timestamp.is_higher_than(newest_timestamp) {
                    timestamp
                } else {
                    newest_timestamp
                });
            }
        }

        let (Some((oldest_seq, oldest_timestamp)), Some((newest_seq, newest_timestamp))) =
            (self.oldest(), self.newest())
        else {
            self.items.push_back(Some(item));

            return true;
        };

        // It becomes the newest one.
        if seq.is_higher_than(newest_seq) {
            if timestamp.is_lower_than(newest_timestamp) {
                if !self.is_too_old_timestamp(timestamp, newest_timestamp) {
                    warn("packet has higher seq but lower timestamp than newest packet in the buffer, discarding it");

                    return false;
                }

                // The stored packets belong to a timeline that is over.
                warn("packet has higher seq but much lower timestamp than newest packet in the buffer, emptying the buffer");
                self.clear();
            }

            let blank_slots = usize::from(seq.wrapping_sub(newest_seq)) - 1;

            self.make_room(blank_slots + 1, item.stored_at_us, &warn);

            // There are no blank slots if there is nothing before them.
            if !self.items.is_empty() {
                self.items
                    .extend(std::iter::repeat_with(|| None).take(blank_slots));
            }

            self.items.push_back(Some(item));

            return true;
        }

        // It becomes the oldest one.
        if seq.is_lower_than(oldest_seq) {
            if self.is_too_old_timestamp(timestamp, newest_timestamp) {
                return false;
            }

            if timestamp.is_higher_than(oldest_timestamp) {
                warn("packet has lower seq but higher timestamp than oldest packet in the buffer, discarding it");

                return false;
            }

            let blank_slots = usize::from(oldest_seq.wrapping_sub(seq)) - 1;

            // NOTE: `max_items` does not matter since the packet, being stored now, could not be removed
            // because of it.
            if self.items.len() + blank_slots + 1 > self.params.absolute_max_items {
                warn("discarding received old packet to not exceed max buffer size");

                return false;
            }

            for _ in 0..blank_slots {
                self.items.push_front(None);
            }

            self.items.push_front(Some(item));

            return true;
        }

        // Otherwise there is a slot for it.
        let index = usize::from(seq.wrapping_sub(oldest_seq));

        if self.items.get(index).is_none_or(Option::is_some) {
            return false;
        }

        if self
            .items
            .range(..index)
            .rev()
            .flatten()
            .next()
            .is_some_and(|older| timestamp.is_lower_than(older.timestamp))
        {
            warn("packet timestamp is lower than timestamp of immediate older packet in the buffer, discarding it");

            return false;
        }

        if self
            .items
            .range(index + 1..)
            .flatten()
            .next()
            .is_some_and(|newer| timestamp.is_higher_than(newer.timestamp))
        {
            warn("packet timestamp is higher than timestamp of immediate newer packet in the buffer, discarding it");

            return false;
        }

        self.items[index] = Some(item);

        true
    }

    /// Removes the oldest items so that the given number of them can be pushed back.
    fn make_room(&mut self, new_items: usize, now_us: i64, warn: &impl Fn(&str)) {
        let params = self.params;
        let required = self.items.len() + new_items;

        // At least the new item must fit, but not its blank slots.
        if required - params.absolute_max_items.min(required) >= self.items.len() {
            if !self.items.is_empty() {
                warn("packet has too high seq and forces buffer emptying");
                self.clear();
            }

            return;
        }

        while self.items.len() + new_items > params.absolute_max_items {
            self.remove_oldest();
        }

        while self.items.len() + new_items > params.max_items
            && self
                .items
                .front()
                .and_then(Option::as_ref)
                .is_some_and(|oldest| now_us - oldest.stored_at_us > params.min_retention_us)
        {
            self.remove_oldest();
        }
    }

    /// Also removes the blank slots that follow it.
    fn remove_oldest(&mut self) {
        if let Some(item) = self.items.pop_front().flatten() {
            if !self.resent_at_us.is_empty() {
                self.resent_at_us.remove(&item.sequence_number);
            }
        }

        while self.items.front().is_some_and(Option::is_none) {
            self.items.pop_front();
        }
    }

    fn remove_too_old(&mut self, newest_timestamp: u32) {
        // Following items are never older.
        while self
            .oldest()
            .is_some_and(|(_, timestamp)| self.is_too_old_timestamp(timestamp, newest_timestamp))
        {
            self.remove_oldest();
        }
    }

    fn is_too_old_timestamp(&self, timestamp: u32, newest_timestamp: u32) -> bool {
        if timestamp.is_higher_than(newest_timestamp) {
            return false;
        }

        let diff = i64::from(newest_timestamp.wrapping_sub(timestamp));

        diff * 1_000_000 / i64::from(self.params.clock_rate.max(1))
            > self.params.max_retransmission_delay_us
    }

    /// Sequence number and timestamp.
    fn oldest(&self) -> Option<(u16, u32)> {
        let item = self.items.front()?.as_ref()?;

        Some((item.sequence_number, item.timestamp))
    }

    /// Sequence number and timestamp.
    fn newest(&self) -> Option<(u16, u32)> {
        let item = self.items.back()?.as_ref()?;

        Some((item.sequence_number, item.timestamp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOCK_RATE: u32 = 90000;
    const MAX_DELAY_US: i64 = 2_000_000;
    const MAX_DIFF_TS: u32 = 2 * CLOCK_RATE;

    /// Max items, absolute max items and min retention in milliseconds.
    type Params = (usize, usize, i64);
    /// Sequence number, timestamp and milliseconds at which it is stored.
    type Insertion = (u16, u32, i64);

    fn buffer(
        (max_items, absolute_max_items, min_retention_ms): Params,
        insertions: &[Insertion],
    ) -> RetransmissionBuffer {
        let mut buffer = RetransmissionBuffer::new(RetransmissionBufferParams {
            ssrc: 1,
            max_items,
            absolute_max_items,
            min_retention_us: min_retention_ms * 1000,
            max_retransmission_delay_us: MAX_DELAY_US,
            clock_rate: CLOCK_RATE,
        });

        for (seq, timestamp, now_ms) in insertions {
            let mut packet = Packet::new();

            packet.set_sequence_number(*seq);
            packet.set_timestamp(*timestamp);

            let item = Item::new(&packet, &Rc::new(packet.clone()), None, now_ms * 1000);

            buffer.insert(item);
        }

        buffer
    }

    /// The expected sequence numbers are 0 in the blank slots.
    fn validate(params: Params, insertions: &[Insertion], expected: &[u16]) {
        let buffer = buffer(params, insertions);
        let seqs = buffer
            .items
            .iter()
            .map(|item| item.as_ref().map_or(0, |item| item.sequence_number))
            .collect::<Vec<_>>();

        assert_eq!(seqs, expected, "{insertions:?}");
    }

    #[test]
    fn insertions() {
        const SMALL: Params = (4, 4, 0);

        for (insertions, expected) in [
            // In order.
            (
                &[(1, 100, 0), (2, 100, 0), (3, 300, 0), (4, 300, 0)][..],
                &[1, 2, 3, 4][..],
            ),
            // Out of order.
            (
                &[(4, 300, 0), (1, 100, 0), (3, 300, 0), (2, 100, 0)],
                &[1, 2, 3, 4],
            ),
            // Too new.
            (
                &[(1, 100, 0), (2, 100, 0), (3, 300, 0), (9999, 3000, 0)],
                &[9999],
            ),
            // Too old sequence number.
            (
                &[(10001, 101, 0), (10002, 102, 0), (40000, 100, 0)],
                &[10001, 10002],
            ),
            // Higher timestamp than the newest one but lower sequence number.
            (
                &[
                    (24816, 1_024_930_187, 0),
                    (24980, 1_025_106_407, 0),
                    (18365, 1_026_593_387, 0),
                ],
                &[18365],
            ),
            (&[(331, 1, 0), (332, 2, 0), (330, 3, 0)], &[330]),
            // Older sequence number than the oldest one but higher timestamp.
            (&[(11, 100, 0), (12, 300, 0), (10, 200, 0)], &[11, 12]),
            // Too old timestamp in both ends.
            (
                &[
                    (11, 500_001, 0),
                    (12, 500_003, 0),
                    (10, 500_000 - MAX_DIFF_TS, 0),
                ],
                &[11, 12],
            ),
            (
                &[
                    (11, 500_001, 0),
                    (12, 500_003, 0),
                    (13, 500_000 - MAX_DIFF_TS, 0),
                ],
                &[13],
            ),
            // The numbers wrap.
            (&[(65535, u32::MAX, 0), (1, 1, 0)], &[65535, 0, 1]),
            // https://github.com/versatica/mediasoup/issues/1027#issuecomment-1478464584
            (
                &[
                    (12645, 828_702_743, 0),
                    (33998, 2_228_092_928, 0),
                    (33998, 2_228_092_928, 0),
                ],
                &[33998],
            ),
        ] {
            validate(SMALL, insertions, expected);
        }

        validate(
            (10, 10, 0),
            &[
                (102, 2, 0),
                // Lower timestamp than the previous one.
                (103, 1, 0),
                (104, 4, 0),
                (102, 2, 0),
                (108, 8, 0),
                (106, 6, 0),
                (100, 0, 0),
            ],
            &[100, 0, 102, 0, 104, 0, 106, 0, 108],
        );
        // The timestamps wrap around the gap.
        for timestamp in [u32::MAX, 0, 1] {
            validate(
                SMALL,
                &[(1, u32::MAX - 1, 0), (3, 2, 0), (2, timestamp, 0)],
                &[1, 2, 3],
            );
        }

        // The timestamp does not fit among the ones around.
        validate(
            (5, 5, 0),
            &[
                (1, 100, 0),
                (3, 300, 0),
                (5, 500, 0),
                (2, 301, 0),
                (4, 299, 0),
                (4, 300, 0),
            ],
            &[1, 0, 3, 4, 5],
        );
    }

    #[test]
    fn max_items() {
        const PARAMS: Params = (4, 8, 1000);

        validate(
            PARAMS,
            &[
                (1, 1, 0),
                (2, 2, 0),
                (3, 3, 0),
                (4, 4, 0),
                (5, 5, 0),
                (6, 6, 0),
            ],
            &[1, 2, 3, 4, 5, 6],
        );
        // Those older than the retention time are removed.
        validate(
            PARAMS,
            &[
                (1, 1, 0),
                (2, 2, 0),
                (3, 3, 500),
                (4, 4, 500),
                (5, 5, 500),
                (6, 6, 500),
                (7, 7, 1001),
            ],
            &[3, 4, 5, 6, 7],
        );
        validate(
            (2, 4, 1000),
            &[(1, 1, 0), (2, 2, 0), (3, 3, 0), (4, 4, 0), (5, 5, 0)],
            &[2, 3, 4, 5],
        );
        // There are no blank slots if everything is removed.
        validate(PARAMS, &[(1, 1, 0), (6, 6, 1001)], &[6]);
        validate(PARAMS, &[(1, 1, 0), (6, 6, 10)], &[1, 0, 0, 0, 0, 6]);
        // Not even an old packet makes it exceed the absolute maximum.
        validate(
            PARAMS,
            &[(9, 9, 0), (1, 1, 0), (2, 2, 0)],
            &[2, 0, 0, 0, 0, 0, 0, 9],
        );
    }

    #[test]
    fn old_items_are_not_retransmitted() {
        const MAX_DELAY_MS: i64 = MAX_DELAY_US / 1000;

        let buffer = buffer((4, 4, 0), &[(1, 100, 5000), (3, 100, 5001)]);
        let is_found = |seq, now_ms: i64| buffer.get_recent(seq, now_ms * 1000).is_some();

        assert!(is_found(1, 5000 + MAX_DELAY_MS));
        assert!(!is_found(1, 5001 + MAX_DELAY_MS));
        assert!(is_found(3, 5001 + MAX_DELAY_MS));
        assert!(![0, 2, 4].into_iter().any(|seq| is_found(seq, 5000)));
        assert!(buffer.contains(1) && !buffer.contains(2) && !buffer.contains(4));
    }

    /// The sequence numbers are used again by other packets.
    #[test]
    fn retransmissions_are_forgotten_with_their_items() {
        let mut buffer = buffer((2, 2, 0), &[(1, 100, 0), (2, 100, 0)]);

        assert!(buffer.resend(3, 0).is_none());

        for (seq, now_us, is_first) in [(1, 10, true), (1, 20, false), (2, 30, true)] {
            assert_eq!(buffer.resend(seq, now_us).unwrap().1, is_first);
            assert_eq!(buffer.resent_at_us(seq), Some(now_us));
        }

        let mut packet = Packet::new();

        packet.set_sequence_number(3);
        packet.set_timestamp(100);
        assert!(buffer.insert(Item::new(&packet, &Rc::new(packet.clone()), None, 0)));
        assert_eq!(
            (buffer.resent_at_us(1), buffer.resent_at_us(2)),
            (None, Some(30))
        );

        buffer.clear();
        assert_eq!(buffer.resent_at_us(2), None);
    }
}
