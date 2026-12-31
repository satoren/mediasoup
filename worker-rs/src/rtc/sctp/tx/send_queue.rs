//! Messages that are waiting to be sent, grouped by stream.
//!
//! Messages can be queued before the association is established, so this queue is not part of the
//! TCB. It fragments them, and `StreamScheduler` decides the order of the streams.

use super::stream_scheduler::{DataToSend, StreamProducer, StreamScheduler};
use crate::rtc::sctp::options::{SctpOptions, SendMessageOptions};
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::types::{AssociationEvent, Message};
use crate::rtc::sctp::Events;
use std::cmp::min;
use std::collections::{BTreeMap, VecDeque};
use std::mem;

/// Value that notifies when it falls to or below a threshold.
#[derive(Debug, Clone, Copy, Default)]
struct ThresholdWatcher {
    value: usize,
    low_threshold: usize,
}

impl ThresholdWatcher {
    fn increase(&mut self, bytes: usize) {
        self.value += bytes;
    }

    /// Returns whether the threshold was reached.
    #[must_use]
    fn decrease(&mut self, bytes: usize) -> bool {
        debug_assert!(bytes <= self.value);

        let previous_value = self.value;

        self.value = self.value.saturating_sub(bytes);

        previous_value > self.low_threshold && self.value <= self.low_threshold
    }

    /// Returns whether the threshold was reached.
    #[must_use]
    fn set_low_threshold(&mut self, low_threshold: usize) -> bool {
        let reached = self.low_threshold < self.value && low_threshold >= self.value;

        self.low_threshold = low_threshold;

        reached
    }
}

/// To reset a stream it must be paused first, once the message being sent (if any) is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PauseState {
    NotPaused,
    /// A reset was requested but there is a message being sent.
    Pending,
    /// Ready to be reset.
    Paused,
    /// A reset request was sent to the peer, and there is no response yet.
    Resetting,
}

#[derive(Debug, Clone)]
struct Item {
    outgoing_message_id: u32,
    message: Message,
    options: SendMessageOptions,
    expires_at_us: Option<i64>,
    /// Bytes already sent.
    sent_len: usize,
    /// Assigned when the first fragment is sent.
    mid: Option<u32>,
    ssn: u16,
    next_fsn: u32,
}

impl Item {
    fn remaining_len(&self) -> usize {
        self.message.payload.len() - self.sent_len
    }

    fn is_partially_sent(&self) -> bool {
        self.mid.is_some()
    }
}

#[derive(Debug, Clone)]
struct OutgoingStream {
    stream_id: u16,
    buffered_amount: ThresholdWatcher,
    pause_state: PauseState,
    next_unordered_mid: u32,
    next_ordered_mid: u32,
    next_ssn: u16,
    items: VecDeque<Item>,
}

impl OutgoingStream {
    fn is_paused(&self) -> bool {
        matches!(self.pause_state, PauseState::Paused | PauseState::Resetting)
    }

    fn bytes_to_send_in_next_message(&self) -> usize {
        match self.items.front() {
            Some(item) if !self.is_paused() => item.remaining_len(),
            _ => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SendQueue {
    default_low_threshold: usize,
    scheduler: StreamScheduler,
    streams: Streams,
}

/// Everything but the scheduler, so that the latter can take data from it.
#[derive(Debug, Clone)]
struct Streams {
    total_buffered_amount: ThresholdWatcher,
    next_outgoing_message_id: u32,
    map: BTreeMap<u16, OutgoingStream>,
}

impl SendQueue {
    pub(crate) fn new(options: &SctpOptions) -> Self {
        Self {
            default_low_threshold: options.default_stream_buffered_amount_low_threshold,
            scheduler: StreamScheduler::new(options.mtu, options.default_stream_priority),
            streams: Streams {
                total_buffered_amount: ThresholdWatcher {
                    value: 0,
                    low_threshold: options.total_buffered_amount_low_threshold,
                },
                next_outgoing_message_id: 0,
                map: BTreeMap::new(),
            },
        }
    }

    /// Messages must not be empty.
    pub(crate) fn add_message(
        &mut self,
        now_us: i64,
        message: Message,
        options: &SendMessageOptions,
    ) {
        debug_assert!(!message.payload.is_empty());

        let stream_id = message.stream_id;
        let len = message.payload.len();
        let outgoing_message_id = self.streams.next_outgoing_message_id;

        self.streams.next_outgoing_message_id = outgoing_message_id.wrapping_add(1);
        self.streams.total_buffered_amount.increase(len);

        let stream = self.stream(stream_id);
        let was_active = stream.bytes_to_send_in_next_message() > 0;

        stream.buffered_amount.increase(len);
        stream.items.push_back(Item {
            outgoing_message_id,
            message,
            options: options.clone(),
            // The message is alive during its entire lifetime, which can be zero.
            expires_at_us: options
                .lifetime_us
                .map(|lifetime_us| now_us.saturating_add(lifetime_us).saturating_add(1)),
            sent_len: 0,
            mid: None,
            ssn: 0,
            next_fsn: 0,
        });

        if !was_active {
            let bytes = stream.bytes_to_send_in_next_message();

            self.scheduler.may_make_active(stream_id, bytes);
        }

        self.assert_is_consistent();
    }

    /// Takes a fragment whose payload has at most `max_len` bytes.
    pub(crate) fn produce(
        &mut self,
        now_us: i64,
        max_len: usize,
        events: &mut Events,
    ) -> Option<DataToSend> {
        let data_to_send = self.scheduler.produce(
            &mut Producer {
                streams: &mut self.streams,
                events,
            },
            now_us,
            max_len,
        );

        self.assert_is_consistent();

        data_to_send
    }

    /// Discards what remains to be sent of a message whose first fragments were already sent.
    /// Returns whether there was something.
    pub(crate) fn discard(
        &mut self,
        stream_id: u16,
        outgoing_message_id: u32,
        events: &mut Events,
    ) -> bool {
        let Some(stream) = self.streams.map.get_mut(&stream_id) else {
            return false;
        };

        // Only partially sent messages are discarded, so it can only be the first one.
        let Some(item) = stream
            .items
            .pop_front_if(|item| item.outgoing_message_id == outgoing_message_id)
        else {
            return false;
        };

        if stream.pause_state == PauseState::Pending {
            stream.pause_state = PauseState::Paused;
        }

        let bytes = stream.bytes_to_send_in_next_message();

        self.scheduler.force_reschedule();

        if bytes == 0 {
            self.scheduler.make_inactive(stream_id);
        }

        self.streams.handle_message_expired(&item, events);
        self.assert_is_consistent();

        true
    }

    /// Discards all messages in the stream that were not even partially sent, and pauses it as soon
    /// as possible. Messages added later are not sent until the reset ends.
    pub(crate) fn prepare_reset_stream(&mut self, stream_id: u16, events: &mut Events) {
        let stream = self.stream(stream_id);

        if stream.pause_state != PauseState::NotPaused {
            return;
        }

        // RFC 8831 section 6.7 allows both to deliver and to abandon the messages before the reset.
        let (partially_sent_items, discarded_items) =
            mem::take(&mut stream.items)
                .into_iter()
                .partition::<VecDeque<_>, _>(Item::is_partially_sent);

        stream.pause_state = if partially_sent_items.is_empty() {
            PauseState::Paused
        } else {
            PauseState::Pending
        };
        stream.items = partially_sent_items;

        if stream.is_paused() {
            self.scheduler.make_inactive(stream_id);
        }

        for item in &discarded_items {
            self.streams.handle_message_expired(item, events);
        }

        self.assert_is_consistent();
    }

    pub(crate) fn has_streams_ready_to_be_reset(&self) -> bool {
        self.streams_in(PauseState::Paused).next().is_some()
    }

    pub(crate) fn number_of_streams_ready_to_be_reset(&self) -> usize {
        self.streams_in(PauseState::Paused).count()
    }

    /// Streams to be included in a reset request. `commit_reset_streams()` or
    /// `rollback_reset_streams()` must be called before calling this again.
    pub(crate) fn begin_reset_streams(&mut self) -> Vec<u16> {
        debug_assert_eq!(self.streams_in(PauseState::Resetting).count(), 0);

        let stream_ids = self.streams_in(PauseState::Paused).collect::<Vec<_>>();

        for stream_id in &stream_ids {
            self.stream(*stream_id).pause_state = PauseState::Resetting;
        }

        stream_ids
    }

    /// The streams were reset, so their sequence numbers start again, and they are resumed.
    pub(crate) fn commit_reset_streams(&mut self) {
        for stream_id in self.streams_in(PauseState::Resetting).collect::<Vec<_>>() {
            self.reset_stream(stream_id);
        }

        self.assert_is_consistent();
    }

    /// The streams were not reset. They are resumed, but discarded messages are not recovered.
    pub(crate) fn rollback_reset_streams(&mut self) {
        for stream_id in self.streams_in(PauseState::Resetting).collect::<Vec<_>>() {
            let stream = self.stream(stream_id);

            stream.pause_state = PauseState::NotPaused;

            let bytes = stream.bytes_to_send_in_next_message();

            self.scheduler.may_make_active(stream_id, bytes);
        }

        self.assert_is_consistent();
    }

    /// Makes all sequence numbers start again, and partially sent messages be sent again in full.
    /// It is used when the peer restarts the association.
    pub(crate) fn reset(&mut self) {
        // Buffered amounts change as partially sent messages come back to the queue.
        for stream_id in self.streams.map.keys().copied().collect::<Vec<_>>() {
            self.reset_stream(stream_id);
        }

        self.scheduler.force_reschedule();
        self.assert_is_consistent();
    }

    fn reset_stream(&mut self, stream_id: u16) {
        let Some(stream) = self.streams.map.get_mut(&stream_id) else {
            return;
        };
        let was_paused = stream.is_paused();

        stream.pause_state = PauseState::NotPaused;
        stream.next_ordered_mid = 0;
        stream.next_unordered_mid = 0;
        stream.next_ssn = 0;

        if let Some(item) = stream.items.front_mut() {
            let sent_len = mem::take(&mut item.sent_len);

            item.mid = None;
            item.next_fsn = 0;
            stream.buffered_amount.increase(sent_len);
            self.streams.total_buffered_amount.increase(sent_len);

            if was_paused {
                let bytes = stream.bytes_to_send_in_next_message();

                self.scheduler.may_make_active(stream_id, bytes);
            }
        }
    }

    pub(crate) fn enable_message_interleaving(&mut self, enabled: bool) {
        self.scheduler.enable_message_interleaving(enabled);
    }

    #[cfg(test)]
    pub(crate) fn stream_priority(&self, stream_id: u16) -> u16 {
        self.scheduler.priority(stream_id)
    }

    #[cfg(test)]
    pub(crate) fn set_stream_priority(&mut self, stream_id: u16, priority: u16) {
        self.scheduler.set_priority(stream_id, priority);
    }

    pub(crate) fn total_buffered_amount(&self) -> usize {
        self.streams.total_buffered_amount.value
    }

    pub(crate) fn stream_buffered_amount(&self, stream_id: u16) -> usize {
        self.streams
            .map
            .get(&stream_id)
            .map_or(0, |stream| stream.buffered_amount.value)
    }

    pub(crate) fn stream_buffered_amount_low_threshold(&self, stream_id: u16) -> usize {
        self.streams
            .map
            .get(&stream_id)
            .map_or(self.default_low_threshold, |stream| {
                stream.buffered_amount.low_threshold
            })
    }

    pub(crate) fn set_stream_buffered_amount_low_threshold(
        &mut self,
        stream_id: u16,
        bytes: usize,
        events: &mut Events,
    ) {
        if self
            .stream(stream_id)
            .buffered_amount
            .set_low_threshold(bytes)
        {
            events.push_back(AssociationEvent::StreamBufferedAmountLow(stream_id));
        }
    }

    fn streams_in(&self, pause_state: PauseState) -> impl Iterator<Item = u16> + '_ {
        self.streams
            .map
            .values()
            .filter(move |stream| stream.pause_state == pause_state)
            .map(|stream| stream.stream_id)
    }

    fn stream(&mut self, stream_id: u16) -> &mut OutgoingStream {
        let low_threshold = self.default_low_threshold;

        self.streams
            .map
            .entry(stream_id)
            .or_insert_with(|| OutgoingStream {
                stream_id,
                buffered_amount: ThresholdWatcher {
                    value: 0,
                    low_threshold,
                },
                pause_state: PauseState::NotPaused,
                next_unordered_mid: 0,
                next_ordered_mid: 0,
                next_ssn: 0,
                items: VecDeque::new(),
            })
    }

    /// It walks every message, so it only does something in tests.
    fn assert_is_consistent(&self) {
        #[cfg(test)]
        {
            let streams = || self.streams.map.values();

            for stream in streams() {
                assert_eq!(
                    stream.items.iter().map(Item::remaining_len).sum::<usize>(),
                    stream.buffered_amount.value
                );
            }
            assert_eq!(
                streams()
                    .map(|stream| stream.buffered_amount.value)
                    .sum::<usize>(),
                self.total_buffered_amount()
            );
            assert_eq!(
                streams()
                    .filter(|stream| stream.bytes_to_send_in_next_message() > 0)
                    .map(|stream| stream.stream_id)
                    .collect::<std::collections::BTreeSet<_>>(),
                self.scheduler.active_stream_ids()
            );
        }
    }
}

impl Streams {
    fn decrease_buffered_amount(&mut self, stream_id: u16, bytes: usize, events: &mut Events) {
        if let Some(stream) = self.map.get_mut(&stream_id) {
            if stream.buffered_amount.decrease(bytes) {
                events.push_back(AssociationEvent::StreamBufferedAmountLow(stream_id));
            }
        }

        if self.total_buffered_amount.decrease(bytes) {
            events.push_back(AssociationEvent::TotalBufferedAmountLow);
        }
    }

    /// Handles a message already removed from the queue without having been sent in full.
    fn handle_message_expired(&mut self, item: &Item, events: &mut Events) {
        self.decrease_buffered_amount(item.message.stream_id, item.remaining_len(), events);

        if let Some(lifecycle_id) = item.options.lifecycle_id {
            events.push_back(AssociationEvent::LifecycleMessageExpired {
                lifecycle_id,
                maybe_delivered: false,
            });
            events.push_back(AssociationEvent::LifecycleMessageEnd(lifecycle_id));
        }
    }
}

struct Producer<'a> {
    streams: &'a mut Streams,
    events: &'a mut Events,
}

impl StreamProducer for Producer<'_> {
    fn produce(&mut self, stream_id: u16, now_us: i64, max_len: usize) -> Option<DataToSend> {
        // Messages that expired before sending any fragment.
        while let Some(item) = self.streams.map.get_mut(&stream_id)?.items.pop_front_if(
            // NOTE: The message in the front may be waiting for the stream to be resumed.
            |item| {
                !item.is_partially_sent() && item.expires_at_us.is_some_and(|time| time <= now_us)
            },
        ) {
            self.streams.handle_message_expired(&item, self.events);
        }

        let stream = self.streams.map.get_mut(&stream_id)?;
        let item = stream.items.front_mut()?;
        let is_unordered = item.options.unordered;
        let mid = *item.mid.get_or_insert_with(|| {
            let next_mid = if is_unordered {
                &mut stream.next_unordered_mid
            } else {
                item.ssn = stream.next_ssn;
                stream.next_ssn = stream.next_ssn.wrapping_add(1);

                &mut stream.next_ordered_mid
            };
            let mid = *next_mid;

            *next_mid = mid.wrapping_add(1);

            mid
        });
        let message = &mut item.message;
        let start = item.sent_len;
        let end = min(start + max_len, message.payload.len());
        let is_beginning = start == 0;
        let is_end = end == message.payload.len();
        let data_to_send = DataToSend {
            outgoing_message_id: item.outgoing_message_id,
            data: UserData {
                stream_id,
                ssn: item.ssn,
                mid,
                fsn: item.next_fsn,
                ppid: message.ppid,
                payload: if is_beginning && is_end {
                    mem::take(&mut message.payload)
                } else {
                    message.payload[start..end].to_vec()
                },
                is_beginning,
                is_end,
                is_unordered,
            },
            max_retransmissions: item.options.max_retransmissions,
            expires_at_us: item.expires_at_us,
            lifecycle_id: item.options.lifecycle_id.filter(|_| is_end),
        };

        if is_end {
            stream.items.pop_front();

            if stream.pause_state == PauseState::Pending {
                stream.pause_state = PauseState::Paused;
            }
        } else {
            item.sent_len = end;
            item.next_fsn = item.next_fsn.wrapping_add(1);
        }

        self.streams
            .decrease_buffered_amount(stream_id, end - start, self.events);

        Some(data_to_send)
    }

    fn bytes_to_send_in_next_message(&self, stream_id: u16) -> usize {
        self.streams
            .map
            .get(&stream_id)
            .map_or(0, OutgoingStream::bytes_to_send_in_next_message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_US: i64 = 0;
    const PPID: u32 = 53;

    struct Test {
        queue: SendQueue,
        events: Events,
    }

    impl Test {
        fn new() -> Self {
            Self::with_low_thresholds(0, 0)
        }

        fn with_low_thresholds(stream: usize, total: usize) -> Self {
            Self {
                queue: SendQueue::new(&SctpOptions {
                    mtu: 1000,
                    default_stream_buffered_amount_low_threshold: stream,
                    total_buffered_amount_low_threshold: total,
                    ..Default::default()
                }),
                events: Events::new(),
            }
        }

        fn add(&mut self, stream_id: u16, ppid: u32, len: usize) {
            self.add_with(stream_id, ppid, len, &SendMessageOptions::default());
        }

        fn add_with(
            &mut self,
            stream_id: u16,
            ppid: u32,
            len: usize,
            options: &SendMessageOptions,
        ) {
            self.queue
                .add_message(NOW_US, Message::new(stream_id, ppid, vec![0; len]), options);
        }

        fn produce(&mut self, max_len: usize) -> Option<DataToSend> {
            self.queue.produce(NOW_US, max_len, &mut self.events)
        }

        /// Stream id, PPID and payload length of everything that can be produced.
        fn produce_all(&mut self, max_len: usize) -> Vec<(u16, u32, usize)> {
            std::iter::from_fn(|| self.produce(max_len))
                .map(|data_to_send| {
                    let data = data_to_send.data;

                    (data.stream_id, data.ppid, data.payload.len())
                })
                .collect()
        }

        /// SSNs and MIDs of the next `count` fragments.
        fn produce_numbers(&mut self, count: usize) -> Vec<(u16, u32)> {
            (0..count)
                .map(|_| {
                    let data = self.produce(1000).unwrap().data;

                    (data.ssn, data.mid)
                })
                .collect()
        }

        fn prepare_reset(&mut self, stream_id: u16) {
            self.queue.prepare_reset_stream(stream_id, &mut self.events);
        }

        fn take_events(&mut self) -> Vec<AssociationEvent> {
            self.events.drain(..).collect()
        }
    }

    fn unordered() -> SendMessageOptions {
        SendMessageOptions {
            unordered: true,
            ..Default::default()
        }
    }

    fn with_lifecycle_id(lifecycle_id: u64) -> SendMessageOptions {
        SendMessageOptions {
            lifecycle_id: Some(lifecycle_id),
            ..Default::default()
        }
    }

    fn expired(lifecycle_id: u64) -> [AssociationEvent; 2] {
        [
            AssociationEvent::LifecycleMessageExpired {
                lifecycle_id,
                maybe_delivered: false,
            },
            AssociationEvent::LifecycleMessageEnd(lifecycle_id),
        ]
    }

    #[test]
    fn fragments() {
        let mut test = Test::new();

        assert_eq!(test.produce(100), None);
        test.add_with(
            1,
            PPID,
            60,
            &SendMessageOptions {
                max_retransmissions: Some(3),
                lifetime_us: Some(10),
                ..with_lifecycle_id(9)
            },
        );
        assert_eq!(test.queue.total_buffered_amount(), 60);

        for (index, (len, is_beginning, is_end)) in
            [(20, true, false), (20, false, false), (20, false, true)]
                .into_iter()
                .enumerate()
        {
            assert_eq!(
                test.produce(20),
                Some(DataToSend {
                    outgoing_message_id: 0,
                    data: UserData {
                        stream_id: 1,
                        ssn: 0,
                        mid: 0,
                        fsn: index as u32,
                        ppid: PPID,
                        payload: vec![0; len],
                        is_beginning,
                        is_end,
                        is_unordered: false,
                    },
                    max_retransmissions: Some(3),
                    expires_at_us: Some(11),
                    // Only in the last fragment.
                    lifecycle_id: is_end.then_some(9),
                })
            );
        }
        assert_eq!(test.produce(20), None);
        assert_eq!(test.queue.total_buffered_amount(), 0);
    }

    #[test]
    fn sequence_numbers() {
        let mut test = Test::new();

        test.add(1, PPID, 1);
        test.add_with(1, PPID, 1, &unordered());
        test.add(1, PPID, 1);
        test.add_with(1, PPID, 1, &unordered());
        test.add(2, PPID, 1);

        // Unordered messages do not have SSN, and have their own MIDs.
        let mut numbers = std::iter::from_fn(|| test.produce(1000))
            .map(|data_to_send| data_to_send.data)
            .map(|data| (data.stream_id, data.is_unordered, data.ssn, data.mid))
            .collect::<Vec<_>>();

        numbers.sort();
        assert_eq!(
            numbers,
            [
                (1, false, 0, 0),
                (1, false, 1, 1),
                (1, true, 0, 0),
                (1, true, 0, 1),
                (2, false, 0, 0),
            ]
        );
    }

    #[test]
    fn order_of_streams() {
        let mut test = Test::new();

        // Messages are sent in full before moving to the next stream.
        for (stream_id, ppid, len) in [(1, 1, 25), (1, 2, 5), (2, 3, 15), (2, 4, 5), (3, 5, 5)] {
            test.add(stream_id, ppid, len);
        }
        assert_eq!(
            test.produce_all(10),
            [
                (1, 1, 10),
                (1, 1, 10),
                (1, 1, 5),
                (2, 3, 10),
                (2, 3, 5),
                (3, 5, 5),
                (1, 2, 5),
                (2, 4, 5),
            ]
        );
    }

    #[test]
    fn lifetimes() {
        let mut test = Test::new();
        let lifetime = |lifetime_us, lifecycle_id| SendMessageOptions {
            lifetime_us: Some(lifetime_us),
            ..with_lifecycle_id(lifecycle_id)
        };

        // Messages live during their whole lifetime, even if it is 0.
        test.add_with(1, 1, 1, &lifetime(0, 1));
        assert_eq!(test.produce_all(100).len(), 1);

        test.events.clear();
        test.add_with(1, 2, 1, &lifetime(10, 2));
        test.add_with(1, 3, 1, &lifetime(11, 3));
        assert_eq!(
            test.queue
                .produce(11, 100, &mut test.events)
                .unwrap()
                .data
                .ppid,
            3
        );
        assert_eq!(test.take_events()[..2], expired(2));

        // Partially sent messages do not expire here.
        test.add_with(1, 4, 20, &lifetime(0, 4));
        assert!(test.produce(10).is_some());
        assert!(test.queue.produce(100, 10, &mut test.events).is_some());
    }

    #[test]
    fn discard() {
        let mut test = Test::new();

        test.add_with(1, 1, 50, &with_lifecycle_id(1));
        test.add(1, 2, 10);
        test.add(2, 3, 10);

        let message_id = test.produce(20).unwrap().outgoing_message_id;

        assert!(!test.queue.discard(1, 99, &mut test.events));
        assert!(!test.queue.discard(9, message_id, &mut test.events));
        assert_eq!(test.events, []);
        assert!(test.queue.discard(1, message_id, &mut test.events));
        assert_eq!(test.take_events(), expired(1));
        assert!(!test.queue.discard(1, message_id, &mut test.events));
        assert_eq!(test.produce_all(20), [(2, 3, 10), (1, 2, 10)]);

        // The stream has nothing else.
        test.add(1, 1, 50);

        let message_id = test.produce(20).unwrap().outgoing_message_id;

        assert!(test.queue.discard(1, message_id, &mut test.events));
        assert_eq!(test.queue.total_buffered_amount(), 0);
        assert_eq!(test.produce(20), None);
    }

    #[test]
    fn reset_streams() {
        for is_committed in [true, false] {
            let mut test = Test::new();

            test.add(1, 1, 5);
            test.add(3, 1, 5);
            assert_eq!(test.produce_numbers(2), [(0, 0), (0, 0)]);

            // Messages in the queue are discarded.
            test.add_with(1, 2, 5, &with_lifecycle_id(1));
            assert!(!test.queue.has_streams_ready_to_be_reset());
            test.events.clear();
            test.prepare_reset(1);
            // Again, so it does nothing.
            test.prepare_reset(1);
            assert_eq!(test.queue.total_buffered_amount(), 0);
            assert_eq!(test.take_events()[2..], expired(1));
            assert_eq!(test.queue.number_of_streams_ready_to_be_reset(), 1);

            // Those added later have to wait.
            test.add(1, 3, 5);
            assert_eq!(test.produce(100), None);
            assert_eq!(test.queue.begin_reset_streams(), [1]);
            assert!(!test.queue.has_streams_ready_to_be_reset());
            assert_eq!(test.produce(100), None);

            if is_committed {
                test.queue.commit_reset_streams();
                assert_eq!(test.produce_numbers(1), [(0, 0)]);
            } else {
                test.queue.rollback_reset_streams();
                assert_eq!(test.produce_numbers(1), [(1, 1)]);
            }

            // The other stream is not affected.
            test.add(3, 1, 5);
            assert_eq!(test.produce_numbers(1), [(1, 1)]);
        }
    }

    #[test]
    fn reset_stream_with_a_partially_sent_message() {
        for is_discarded in [false, true] {
            let mut test = Test::new();

            test.add(1, 1, 30);
            test.add(1, 2, 10);

            let message_id = test.produce(10).unwrap().outgoing_message_id;

            test.prepare_reset(1);
            test.add(1, 3, 10);
            assert!(!test.queue.has_streams_ready_to_be_reset());

            if is_discarded {
                assert!(test.queue.discard(1, message_id, &mut test.events));
            } else {
                assert_eq!(test.produce_all(10), [(1, 1, 10), (1, 1, 10)]);
            }
            assert_eq!(test.produce(10), None);
            assert_eq!(test.queue.begin_reset_streams(), [1]);
            test.queue.commit_reset_streams();
            assert_eq!(test.produce_all(10), [(1, 3, 10)]);
        }
    }

    #[test]
    fn reset() {
        let mut test = Test::new();

        test.add(1, 1, 30);
        test.add(2, 2, 10);
        test.add(3, 3, 10);
        test.prepare_reset(3);
        test.add(3, 4, 10);
        assert_eq!(test.queue.begin_reset_streams(), [3]);
        assert!(test.produce(10).is_some());
        assert!(test.produce(10).is_some());
        assert_eq!(test.queue.total_buffered_amount(), 30);

        // The partially sent message is sent again in full, and all streams are resumed.
        test.queue.reset();
        assert_eq!(test.queue.total_buffered_amount(), 50);

        let mut produced = test.produce_all(100);

        produced.sort();
        assert_eq!(produced, [(1, 1, 30), (2, 2, 10), (3, 4, 10)]);
    }

    #[test]
    fn buffered_amount_low() {
        let stream_low = AssociationEvent::StreamBufferedAmountLow(1);
        let mut test = Test::with_low_thresholds(10, 25);

        test.add(1, 1, 30);
        assert_eq!(test.take_events(), []);
        // 30 → 15.
        test.produce(15);
        assert_eq!(
            test.take_events(),
            [AssociationEvent::TotalBufferedAmountLow]
        );
        // 15 → 10, so it is reached.
        test.produce(5);
        assert_eq!(test.take_events(), std::slice::from_ref(&stream_low));
        // It is only reported when crossing the threshold.
        test.produce(5);
        assert_eq!(test.take_events(), []);
        // 5 → 11 → 6.
        test.add(1, 1, 6);
        test.produce(5);
        assert_eq!(test.take_events(), std::slice::from_ref(&stream_low));

        // Change the threshold.
        let set_threshold = |test: &mut Test, bytes| {
            test.queue
                .set_stream_buffered_amount_low_threshold(1, bytes, &mut test.events);

            test.take_events()
        };

        assert_eq!(set_threshold(&mut test, 3), []);
        assert_eq!(set_threshold(&mut test, 5), []);
        assert_eq!(set_threshold(&mut test, 6), [stream_low]);
        assert_eq!(set_threshold(&mut test, 7), []);
        assert_eq!(test.queue.stream_buffered_amount(1), 6);
        assert_eq!(test.queue.stream_buffered_amount_low_threshold(1), 7);
        assert_eq!(test.queue.stream_buffered_amount_low_threshold(2), 10);
    }

    #[test]
    fn message_ids_are_never_reset() {
        let mut test = Test::new();

        for expected in [(0, 0), (1, 1), (2, 0)] {
            test.add(1, PPID, 50);

            let data_to_send = test.produce(100).unwrap();

            assert_eq!(
                (data_to_send.outgoing_message_id, data_to_send.data.ssn),
                expected
            );

            if expected.0 == 1 {
                test.prepare_reset(1);
                assert_eq!(test.queue.begin_reset_streams(), [1]);
                test.queue.commit_reset_streams();
            }
        }
    }

    #[test]
    fn messages_added_while_sending_other() {
        let mut test = Test::new();

        test.add(5, PPID, 1);
        assert_eq!(test.produce(100).unwrap().data.stream_id, 5);
        test.add(1, PPID, 200);
        assert_eq!(test.produce(100).unwrap().data.stream_id, 1);
        test.add(6, PPID, 1);
        assert_eq!(test.produce_all(100), [(1, PPID, 100), (6, PPID, 1)]);
    }

    #[test]
    fn priorities() {
        let mut test = Test::new();

        assert_eq!(test.queue.stream_priority(1), 256);
        test.queue.enable_message_interleaving(true);

        for (stream_id, priority, len) in [(1, 10, 40), (2, 20, 20), (3, 30, 10)] {
            test.queue.set_stream_priority(stream_id, priority);
            assert_eq!(test.queue.stream_priority(stream_id), priority);
            test.add(stream_id, PPID, len);
        }

        let stream_ids = test
            .produce_all(10)
            .into_iter()
            .map(|(stream_id, ..)| stream_id)
            .collect::<Vec<_>>();

        assert_eq!(stream_ids, [3, 2, 2, 1, 1, 1, 1]);
    }

    /// Nothing is reported while the buffered amount remains below the threshold.
    #[test]
    fn buffered_amount_always_low() {
        let mut test = Test::with_low_thresholds(1000, 500);

        for len in [10, 20, 499] {
            test.add(1, PPID, len);
            assert_eq!(test.queue.stream_buffered_amount(1), len);
            assert_eq!(test.produce_all(1000), [(1, PPID, len)]);
        }
        assert_eq!(test.take_events(), []);

        test.add(1, PPID, 500);
        test.add(1, PPID, 1);
        assert_eq!(test.take_events(), []);
        test.produce(100);
        assert_eq!(
            test.take_events(),
            [AssociationEvent::TotalBufferedAmountLow]
        );
    }

    #[test]
    fn thresholds_changed_many_times() {
        let mut test = Test::new();

        test.add(1, PPID, 100);

        for (bytes, is_low) in [
            (50, false),
            (99, false),
            (100, true),
            (50, false),
            (150, true),
            (0, false),
        ] {
            test.queue
                .set_stream_buffered_amount_low_threshold(1, bytes, &mut test.events);
            assert_eq!(!test.take_events().is_empty(), is_low, "{bytes}");
        }
    }
}
