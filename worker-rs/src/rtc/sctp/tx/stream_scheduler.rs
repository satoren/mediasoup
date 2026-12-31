//! Decides which stream sends next.
//!
//! Each active stream (those with data to send) has a "virtual finish time", and the one with the
//! lowest value is chosen. With message interleaving it depends on the length of the next fragment
//! and on the priority of the stream, so it is Weighted Fair Queueing. Without it all streams wait
//! the same, so it is round robin and messages are sent in full.

use crate::rtc::sctp::packet::chunk::I_DATA_HEADER_LEN;
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::packet::COMMON_HEADER_LEN;
use std::cmp::{min, Ordering};
use std::collections::{BTreeMap, BTreeSet};

/// Fragment taken from the send queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DataToSend {
    pub(crate) outgoing_message_id: u32,
    pub(crate) data: UserData,
    /// `None` means no limit.
    pub(crate) max_retransmissions: Option<u16>,
    /// `None` means never.
    pub(crate) expires_at_us: Option<i64>,
    /// Only set in the last fragment.
    pub(crate) lifecycle_id: Option<u64>,
}

/// Owner of the data of the streams.
pub(crate) trait StreamProducer {
    /// Takes a fragment of the stream whose payload has at most `max_len` bytes.
    fn produce(&mut self, stream_id: u16, now_us: i64, max_len: usize) -> Option<DataToSend>;

    /// Bytes not sent yet of the next message, or 0 if there are no messages or if the stream is
    /// paused.
    fn bytes_to_send_in_next_message(&self, stream_id: u16) -> usize;
}

#[derive(Debug, Clone, Copy)]
struct Stream {
    priority: u16,
    current_virtual_time: f64,
    /// `None` if the stream is not active.
    next_finish_time: Option<f64>,
}

/// Active streams are sorted by finish time and then by id.
#[derive(Debug, Clone, Copy)]
struct ActiveStream {
    finish_time: f64,
    stream_id: u16,
}

impl Ord for ActiveStream {
    fn cmp(&self, other: &Self) -> Ordering {
        self.finish_time
            .total_cmp(&other.finish_time)
            .then(self.stream_id.cmp(&other.stream_id))
    }
}

impl PartialOrd for ActiveStream {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for ActiveStream {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for ActiveStream {}

#[derive(Debug, Clone)]
pub(crate) struct StreamScheduler {
    max_payload_len: usize,
    default_priority: u16,
    virtual_time: f64,
    use_message_interleaving: bool,
    /// Stream that is sending a message, which must be sent in full before moving to other one
    /// unless message interleaving is enabled.
    sending_stream_id: Option<u16>,
    streams: BTreeMap<u16, Stream>,
    active_streams: BTreeSet<ActiveStream>,
}

impl StreamScheduler {
    pub(crate) fn new(mtu: usize, default_priority: u16) -> Self {
        Self {
            max_payload_len: mtu.saturating_sub(COMMON_HEADER_LEN + I_DATA_HEADER_LEN),
            default_priority,
            virtual_time: 0.0,
            use_message_interleaving: false,
            sending_stream_id: None,
            streams: BTreeMap::new(),
            active_streams: BTreeSet::new(),
        }
    }

    pub(crate) fn enable_message_interleaving(&mut self, enabled: bool) {
        self.use_message_interleaving = enabled;
    }

    #[cfg(test)]
    pub(crate) fn priority(&self, stream_id: u16) -> u16 {
        self.streams
            .get(&stream_id)
            .map_or(self.default_priority, |stream| stream.priority)
    }

    #[cfg(test)]
    pub(crate) fn set_priority(&mut self, stream_id: u16, priority: u16) {
        self.stream(stream_id).priority = priority;
    }

    /// Makes the stream able to send, if it has something.
    pub(crate) fn may_make_active(&mut self, stream_id: u16, bytes_to_send_next: usize) {
        if bytes_to_send_next == 0 {
            return;
        }

        self.make_inactive(stream_id);

        let virtual_time = self.virtual_time;
        let use_message_interleaving = self.use_message_interleaving;
        let bytes_to_send_next = min(bytes_to_send_next, self.max_payload_len);
        let stream = self.stream(stream_id);

        stream.current_virtual_time = virtual_time;

        let finish_time =
            stream.calculate_finish_time(bytes_to_send_next, use_message_interleaving);

        stream.next_finish_time = Some(finish_time);
        self.active_streams.insert(ActiveStream {
            finish_time,
            stream_id,
        });
    }

    pub(crate) fn make_inactive(&mut self, stream_id: u16) {
        let stream = self.stream(stream_id);

        if let Some(finish_time) = stream.next_finish_time.take() {
            self.active_streams.remove(&ActiveStream {
                finish_time,
                stream_id,
            });
        }
    }

    /// Forgets that a message is being sent.
    pub(crate) fn force_reschedule(&mut self) {
        self.sending_stream_id = None;
    }

    pub(crate) fn produce(
        &mut self,
        producer: &mut impl StreamProducer,
        now_us: i64,
        max_len: usize,
    ) -> Option<DataToSend> {
        let previous_stream_id = self
            .sending_stream_id
            .filter(|_| !self.use_message_interleaving);

        let (stream_id, data_to_send) = match previous_stream_id {
            Some(stream_id) => {
                let data_to_send = producer.produce(stream_id, now_us, max_len);

                debug_assert!(data_to_send.is_some());

                (stream_id, data_to_send?)
            }
            None => loop {
                let stream_id = self.active_streams.first()?.stream_id;

                self.make_inactive(stream_id);

                // There is nothing if all its messages expired.
                if let Some(data_to_send) = producer.produce(stream_id, now_us, max_len) {
                    break (stream_id, data_to_send);
                }
            },
        };

        let use_message_interleaving = self.use_message_interleaving;
        let stream = self.stream(stream_id);

        stream.current_virtual_time =
            stream.calculate_finish_time(data_to_send.data.payload.len(), use_message_interleaving);
        self.virtual_time = stream.current_virtual_time;
        self.sending_stream_id = (!data_to_send.data.is_end).then_some(stream_id);

        let bytes_to_send_next = producer.bytes_to_send_in_next_message(stream_id);

        if previous_stream_id.is_none() {
            self.may_make_active(stream_id, bytes_to_send_next);
        } else if bytes_to_send_next == 0 {
            self.make_inactive(stream_id);
        }

        Some(data_to_send)
    }

    #[cfg(test)]
    pub(crate) fn active_stream_ids(&self) -> BTreeSet<u16> {
        self.active_streams
            .iter()
            .map(|stream| stream.stream_id)
            .collect()
    }

    fn stream(&mut self, stream_id: u16) -> &mut Stream {
        self.streams.entry(stream_id).or_insert(Stream {
            priority: self.default_priority,
            current_virtual_time: 0.0,
            next_finish_time: None,
        })
    }
}

impl Stream {
    fn calculate_finish_time(&self, len: usize, use_message_interleaving: bool) -> f64 {
        let delay = if use_message_interleaving {
            // NOTE: Do not divide by the priority. The result may be slightly different, which matters
            // to sort streams with the same finish time.
            len as f64 * (1.0 / f64::from(self.priority).max(1e-6))
        } else {
            1.0
        };

        self.current_virtual_time + delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::sctp::options::{SctpOptions, SendMessageOptions};
    use crate::rtc::sctp::tx::send_queue::SendQueue;
    use crate::rtc::sctp::types::Message;
    use crate::rtc::sctp::Events;
    use std::collections::VecDeque;

    const MTU: usize = 1000;

    /// Fragments to be sent by each stream, with their length and whether they end a message.
    #[derive(Default)]
    struct TestProducer(BTreeMap<u16, VecDeque<(usize, bool)>>);

    impl StreamProducer for TestProducer {
        fn produce(&mut self, stream_id: u16, _now_us: i64, max_len: usize) -> Option<DataToSend> {
            let (len, is_end) = self.0.get_mut(&stream_id)?.pop_front()?;

            assert!(len <= max_len);

            Some(DataToSend {
                outgoing_message_id: 0,
                data: UserData {
                    stream_id,
                    payload: vec![0; len],
                    is_end,
                    ..Default::default()
                },
                max_retransmissions: None,
                expires_at_us: None,
                lifecycle_id: None,
            })
        }

        fn bytes_to_send_in_next_message(&self, stream_id: u16) -> usize {
            self.0
                .get(&stream_id)
                .and_then(|fragments| fragments.front())
                .map_or(0, |(len, _)| *len)
        }
    }

    struct Test {
        scheduler: StreamScheduler,
        producer: TestProducer,
    }

    impl Test {
        fn new(use_message_interleaving: bool) -> Self {
            let mut scheduler = StreamScheduler::new(MTU, 2);

            scheduler.enable_message_interleaving(use_message_interleaving);

            Self {
                scheduler,
                producer: TestProducer::default(),
            }
        }

        fn add(&mut self, stream_id: u16, fragments: &[(usize, bool)]) {
            self.producer
                .0
                .entry(stream_id)
                .or_default()
                .extend(fragments);
            self.activate(stream_id);
        }

        fn activate(&mut self, stream_id: u16) {
            let bytes = self.producer.bytes_to_send_in_next_message(stream_id);

            if !self.scheduler.active_stream_ids().contains(&stream_id) {
                self.scheduler.may_make_active(stream_id, bytes);
            }
        }

        /// Streams that send the next `count` fragments. Fewer if there are no more.
        fn produce(&mut self, count: usize) -> Vec<u16> {
            (0..count)
                .map_while(|_| self.scheduler.produce(&mut self.producer, 0, MTU))
                .map(|data_to_send| data_to_send.data.stream_id)
                .collect()
        }
    }

    #[test]
    fn stream_properties() {
        let mut scheduler = StreamScheduler::new(MTU, 2);

        assert_eq!(scheduler.priority(1), 2);
        scheduler.set_priority(1, 0);
        assert_eq!(scheduler.priority(1), 0);
        assert_eq!(scheduler.priority(3), 2);
    }

    #[test]
    fn round_robin() {
        let mut test = Test::new(false);

        assert_eq!(test.produce(1), []);

        for stream_id in [2, 1] {
            test.add(stream_id, &[(1, true); 3]);
        }

        assert_eq!(test.produce(9), [1, 2, 1, 2, 1, 2]);
        assert!(test.scheduler.active_stream_ids().is_empty());
    }

    #[test]
    fn round_robin_sends_messages_in_full() {
        let mut test = Test::new(false);

        test.add(
            1,
            &[(1, true), (1, false), (1, false), (1, true), (1, true)],
        );
        test.add(2, &[(1, true), (1, true)]);

        assert_eq!(test.produce(9), [1, 2, 1, 1, 1, 2, 1]);
    }

    #[test]
    fn inactive_and_resumed_streams() {
        let mut test = Test::new(false);

        test.add(1, &[(1, true); 5]);
        test.add(2, &[(1, true); 3]);

        assert_eq!(test.produce(2), [1, 2]);
        test.scheduler.make_inactive(1);
        assert_eq!(test.produce(1), [2]);
        test.activate(1);
        assert_eq!(test.produce(9), [1, 2, 1, 1, 1]);
    }

    #[test]
    fn fair_queueing() {
        // Same priority but different lengths.
        let mut test = Test::new(true);

        test.add(1, &[(100, true); 8]);
        test.add(2, &[(400, true); 2]);
        assert_eq!(test.produce(9), [1, 1, 1, 1, 2, 1, 1, 1, 1, 2][..9]);

        // Fragments of different messages are interleaved.
        let mut test = Test::new(true);

        test.add(1, &[(100, false), (100, false), (100, true)]);
        test.add(2, &[(100, true); 2]);
        assert_eq!(test.produce(9), [1, 2, 1, 2, 1]);
    }

    #[test]
    fn weighted_fair_queueing() {
        // Same lengths but different priorities.
        let mut test = Test::new(true);

        for (stream_id, priority) in [(1, 125), (2, 200), (3, 500)] {
            test.scheduler.set_priority(stream_id, priority);
        }
        for (stream_id, count) in [(1, 3), (2, 3), (3, 3)] {
            test.add(stream_id, &vec![(1, true); count]);
        }
        // Finish times: 1/125 = 8, 16, 24. 1/200 = 5, 10, 15. 1/500 = 2, 4, 6.
        assert_eq!(test.produce(9), [3, 3, 2, 3, 1, 2, 2, 1, 1]);

        // Each stream sends an amount proportional to its priority.
        let mut test = Test::new(true);

        for (stream_id, priority) in [(1, 100), (2, 200), (3, 400), (4, 800)] {
            test.scheduler.set_priority(stream_id, priority);
            test.add(stream_id, &[(100, true); 2000]);
        }

        let produced = test.produce(1500);

        for (stream_id, expected) in [(1, 100), (2, 200), (3, 400), (4, 800)] {
            let count = produced.iter().filter(|&&id| id == stream_id).count();

            assert!(count.abs_diff(expected) <= 2, "{stream_id}: {count}");
        }
    }

    #[test]
    fn zero_priority() {
        let mut test = Test::new(true);

        test.scheduler.set_priority(1, 0);
        test.add(1, &[(100, true); 2]);
        test.add(2, &[(100, true); 2]);
        assert_eq!(test.produce(9), [2, 2, 1, 1]);
    }

    /// Fragments sent by each of the streams with id 1, 2...
    fn counts(test: &mut Test, count: usize) -> Vec<usize> {
        let produced = test.produce(count);

        (1..=4)
            .map(|stream_id| produced.iter().filter(|&&id| id == stream_id).count())
            .collect()
    }

    #[test]
    fn distribution() {
        // Priority and fragment length of each stream, and fragments sent by each one.
        for (use_message_interleaving, streams, expected) in [
            (false, &[(1, 4), (1, 4)][..], &[5, 5, 0, 0]),
            (true, &[(100, 4), (200, 4)], &[5, 10, 0, 0]),
            (
                true,
                &[(100, 4), (200, 4), (300, 4), (400, 4)],
                &[5, 10, 15, 20],
            ),
            (true, &[(100, 8), (400, 4)], &[10, 80, 0, 0]),
            (
                true,
                &[(100, 10), (200, 10), (200, 20), (400, 30)],
                &[15, 30, 15, 20],
            ),
        ] {
            let mut test = Test::new(use_message_interleaving);

            for (stream_id, (priority, len)) in (1..).zip(streams) {
                test.scheduler.set_priority(stream_id, *priority);
                test.add(stream_id, &[(*len, true); 100]);
            }

            assert_eq!(counts(&mut test, expected.iter().sum()), expected);
        }
    }

    #[test]
    fn distribution_with_paused_and_added_streams() {
        let mut test = Test::new(false);

        test.add(1, &[(4, true); 100]);
        test.add(2, &[(4, true); 100]);
        assert_eq!(counts(&mut test, 10), [5, 5, 0, 0]);

        test.scheduler.make_inactive(2);
        test.add(3, &[(4, true); 100]);
        test.add(4, &[(4, true); 100]);
        assert_eq!(counts(&mut test, 15), [5, 0, 5, 5]);

        test.activate(2);
        assert_eq!(counts(&mut test, 20), [5, 5, 5, 5]);
    }

    #[test]
    fn weighted_fair_queueing_with_different_lengths() {
        for (streams, expected) in [
            (
                &[(2, [30, 30, 30]), (2, [70, 70, 70])][..],
                &[1, 1, 2, 1, 2, 2][..],
            ),
            (
                &[
                    (125, [50, 20, 70]),
                    (200, [50, 70, 20]),
                    (500, [20, 50, 70]),
                ],
                &[3, 3, 2, 3, 1, 1, 2, 2, 1],
            ),
        ] {
            let mut test = Test::new(true);

            for (stream_id, (priority, lens)) in (1..).zip(streams) {
                test.scheduler.set_priority(stream_id, *priority);
                test.add(stream_id, &lens.map(|len| (len, true)));
            }

            assert_eq!(test.produce(9), expected);
        }
    }

    /// The finish time depends on the next fragment rather than on the whole message.
    #[test]
    fn large_messages() {
        for (max_payload_len, expected) in [(100, &[1, 2, 2, 1][..]), (200, &[2, 1])] {
            let options = SctpOptions {
                mtu: max_payload_len + COMMON_HEADER_LEN + I_DATA_HEADER_LEN,
                default_stream_priority: 1,
                ..Default::default()
            };
            let mut queue = SendQueue::new(&options);
            let mut events = Events::new();

            queue.enable_message_interleaving(true);

            for (stream_id, len) in [(1, 200), (2, 150)] {
                queue.add_message(
                    0,
                    Message::new(stream_id, 0, vec![0; len]),
                    &SendMessageOptions::default(),
                );
            }

            let produced = std::iter::from_fn(|| queue.produce(0, max_payload_len, &mut events))
                .map(|data_to_send| data_to_send.data.stream_id)
                .collect::<Vec<_>>();

            assert_eq!(produced, expected);
        }
    }
}
