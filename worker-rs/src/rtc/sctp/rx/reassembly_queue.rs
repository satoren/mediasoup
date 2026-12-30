//! Received data that was not delivered yet.
//!
//! It handles partial reliability and stream resets, and accounts the memory used. It can exceed
//! its maximum size, so the caller must check `is_full()` before adding data.

use super::reassembly_streams::ReassemblyStreams;
use crate::rtc::sctp::packet::chunk::SkippedStream;
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::types::Message;
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::collections::{BTreeSet, VecDeque};

/// Beyond this percentage of the maximum size only data that fills gaps should be accepted.
const HIGH_WATERMARK_PERCENTAGE: usize = 90;

/// Minimum size of the queue needed to hold a message of the given length below the watermark.
pub(crate) fn min_max_len_for(message_len: usize) -> usize {
    (message_len.saturating_add(1))
        .saturating_mul(100)
        .div_ceil(HIGH_WATERMARK_PERCENTAGE)
}

/// Things received while waiting to reset some streams.
#[derive(Debug, Clone)]
enum DeferredAction {
    AddData(u32, UserData),
    HandleForwardTsn(u32, Vec<SkippedStream>),
}

#[derive(Debug, Clone)]
struct DeferredReset {
    sender_last_assigned_tsn: i64,
    /// Empty means all of them.
    stream_ids: BTreeSet<u16>,
    actions: Vec<DeferredAction>,
}

#[derive(Debug, Clone)]
pub(crate) struct ReassemblyQueue {
    max_len: usize,
    watermark_len: usize,
    tsn_unwrapper: Unwrapper<u32>,
    messages: VecDeque<Message>,
    deferred_reset: Option<DeferredReset>,
    /// Payload bytes, both reassembled and not.
    queued_bytes: usize,
    streams: ReassemblyStreams,
}

impl ReassemblyQueue {
    pub(crate) fn new(max_len: usize, use_message_interleaving: bool) -> Self {
        Self {
            max_len,
            watermark_len: (max_len as u64 * HIGH_WATERMARK_PERCENTAGE as u64 / 100) as usize,
            tsn_unwrapper: Unwrapper::default(),
            messages: VecDeque::new(),
            deferred_reset: None,
            queued_bytes: 0,
            streams: ReassemblyStreams::new(use_message_interleaving),
        }
    }

    pub(crate) fn add_data(&mut self, tsn: u32, data: UserData) {
        let unwrapped_tsn = self.tsn_unwrapper.unwrap(tsn);

        // RFC 6525 section 5.2.2: "In this mode, any data arriving with a TSN larger than the
        // Sender's Last Assigned TSN for the affected stream(s) MUST be queued locally and held
        // until the cumulative acknowledgment point reaches the Sender's Last Assigned TSN."
        if let Some(reset) = self.deferred_reset.as_mut().filter(|reset| {
            unwrapped_tsn > reset.sender_last_assigned_tsn
                && (reset.stream_ids.is_empty() || reset.stream_ids.contains(&data.stream_id))
        }) {
            self.queued_bytes += data.payload.len();
            reset.actions.push(DeferredAction::AddData(tsn, data));

            return;
        }

        let mut messages = Vec::new();
        let variation = self.streams.add_data(unwrapped_tsn, data, &mut messages);

        self.queued_bytes = self.queued_bytes.saturating_add_signed(variation);
        self.add_messages(messages);
    }

    /// Forgets some chunks, as part of the partial reliability extension.
    pub(crate) fn handle_forward_tsn(
        &mut self,
        new_cumulative_tsn: u32,
        skipped_streams: &[SkippedStream],
    ) {
        let tsn = self.tsn_unwrapper.unwrap(new_cumulative_tsn);

        if let Some(reset) = self
            .deferred_reset
            .as_mut()
            .filter(|reset| tsn > reset.sender_last_assigned_tsn)
        {
            self.queued_bytes += forward_tsn_cost(skipped_streams.len());
            reset.actions.push(DeferredAction::HandleForwardTsn(
                new_cumulative_tsn,
                skipped_streams.to_vec(),
            ));

            return;
        }

        let mut messages = Vec::new();
        let removed_bytes = self
            .streams
            .handle_forward_tsn(tsn, skipped_streams, &mut messages);

        self.queued_bytes = self.queued_bytes.saturating_sub(removed_bytes);
        self.add_messages(messages);
    }

    /// Starts to hold data beyond the given TSN for the given streams, or for all if none given.
    /// It does nothing if it was already doing so.
    pub(crate) fn enter_deferred_reset(
        &mut self,
        sender_last_assigned_tsn: u32,
        stream_ids: &[u16],
    ) {
        if self.deferred_reset.is_none() {
            self.deferred_reset = Some(DeferredReset {
                sender_last_assigned_tsn: self.tsn_unwrapper.unwrap(sender_last_assigned_tsn),
                stream_ids: stream_ids.iter().copied().collect(),
                actions: Vec::new(),
            });
        }
    }

    /// Resets the given streams, or all if none given, and processes everything on hold.
    pub(crate) fn reset_streams_and_leave_deferred_reset(&mut self, stream_ids: &[u16]) {
        self.streams.reset_streams(stream_ids);

        for action in self
            .deferred_reset
            .take()
            .into_iter()
            .flat_map(|reset| reset.actions)
        {
            match action {
                DeferredAction::AddData(tsn, data) => {
                    self.queued_bytes = self.queued_bytes.saturating_sub(data.payload.len());
                    self.add_data(tsn, data);
                }
                DeferredAction::HandleForwardTsn(tsn, skipped_streams) => {
                    self.queued_bytes = self
                        .queued_bytes
                        .saturating_sub(forward_tsn_cost(skipped_streams.len()));
                    self.handle_forward_tsn(tsn, &skipped_streams);
                }
            }
        }
    }

    fn add_messages(&mut self, messages: Vec<Message>) {
        self.queued_bytes += messages
            .iter()
            .map(|message| message.payload.len())
            .sum::<usize>();
        self.messages.extend(messages);
    }

    pub(crate) fn next_message(&mut self) -> Option<Message> {
        let message = self.messages.pop_front()?;

        self.queued_bytes = self.queued_bytes.saturating_sub(message.payload.len());

        Some(message)
    }

    pub(crate) fn has_messages(&self) -> bool {
        !self.messages.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    /// Bytes that can be added before reaching the watermark.
    pub(crate) fn remaining_bytes(&self) -> usize {
        self.watermark_len.saturating_sub(self.queued_bytes)
    }

    pub(crate) fn is_full(&self) -> bool {
        self.queued_bytes >= self.max_len
    }

    pub(crate) fn is_above_watermark(&self) -> bool {
        self.queued_bytes >= self.watermark_len
    }
}

/// Memory used by a deferred FORWARD-TSN, measured as in the wire.
fn forward_tsn_cost(num_skipped_streams: usize) -> usize {
    (1 + num_skipped_streams) * 4
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_LEN: usize = 1000;

    fn data(stream_id: u16, ssn: u16, payload: &[u8]) -> UserData {
        UserData {
            stream_id,
            ssn,
            mid: u32::from(ssn),
            payload: payload.to_vec(),
            is_beginning: true,
            is_end: true,
            ..Default::default()
        }
    }

    fn take_payloads(queue: &mut ReassemblyQueue) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| queue.next_message())
            .map(|message| message.payload)
            .collect()
    }

    #[test]
    fn accounting() {
        let mut queue = ReassemblyQueue::new(MAX_LEN, false);

        assert_eq!(queue.remaining_bytes(), 900);
        queue.add_data(1, data(1, 0, &[0; 100]));
        assert!(queue.has_messages());
        assert_eq!(queue.queued_bytes(), 100);
        assert_eq!(queue.remaining_bytes(), 800);

        queue.add_data(3, data(1, 2, &[0; 799]));
        assert!(!queue.is_above_watermark());
        queue.add_data(4, data(1, 3, &[0]));
        assert!(queue.is_above_watermark());
        assert!(!queue.is_full());
        queue.add_data(5, data(1, 4, &[0; 200]));
        assert!(queue.is_full());
        assert_eq!(queue.remaining_bytes(), 0);

        assert_eq!(take_payloads(&mut queue).len(), 1);
        assert_eq!(queue.queued_bytes(), 1000);
        queue.add_data(2, data(1, 1, &[0; 5]));
        assert_eq!(queue.queued_bytes(), 1005);
        assert_eq!(take_payloads(&mut queue).len(), 4);
        assert_eq!(queue.queued_bytes(), 0);
    }

    #[test]
    fn forward_tsn() {
        for use_message_interleaving in [false, true] {
            let mut queue = ReassemblyQueue::new(MAX_LEN, use_message_interleaving);
            let skipped_streams = [SkippedStream {
                stream_id: 1,
                ssn: 0,
                mid: 0,
                unordered: false,
            }];

            queue.add_data(
                2,
                UserData {
                    is_beginning: false,
                    ..data(1, 0, &[2])
                },
            );
            queue.add_data(3, data(1, 1, &[3]));
            assert_eq!(queue.queued_bytes(), 2);
            queue.handle_forward_tsn(2, &skipped_streams);
            assert_eq!(queue.queued_bytes(), 1);
            assert_eq!(take_payloads(&mut queue), [[3]]);
            assert_eq!(queue.queued_bytes(), 0);
        }
    }

    #[test]
    fn deferred_reset() {
        for (stream_ids, is_other_stream_deferred) in [(&[][..], true), (&[1], false)] {
            let mut queue = ReassemblyQueue::new(MAX_LEN, false);

            queue.add_data(10, data(1, 0, &[10]));
            assert_eq!(take_payloads(&mut queue), [[10]]);

            queue.enter_deferred_reset(11, stream_ids);
            // Ignored since it is already waiting.
            queue.enter_deferred_reset(99, &[]);

            // Sent after the reset.
            queue.add_data(12, data(1, 0, &[12]));
            queue.add_data(13, data(2, 0, &[13]));
            queue.handle_forward_tsn(
                14,
                &[SkippedStream {
                    stream_id: 1,
                    ssn: 1,
                    ..Default::default()
                }],
            );
            queue.add_data(15, data(1, 2, &[15]));

            assert_eq!(
                take_payloads(&mut queue),
                if is_other_stream_deferred {
                    vec![]
                } else {
                    vec![[13]]
                }
            );
            assert_eq!(
                queue.queued_bytes(),
                8 + if is_other_stream_deferred { 3 } else { 2 }
            );

            // Sent before the reset.
            queue.add_data(11, data(1, 1, &[11]));
            assert_eq!(take_payloads(&mut queue), [[11]]);

            queue.reset_streams_and_leave_deferred_reset(stream_ids);
            assert_eq!(
                take_payloads(&mut queue),
                if is_other_stream_deferred {
                    vec![[12], [13], [15]]
                } else {
                    vec![[12], [15]]
                }
            );
            assert_eq!(queue.queued_bytes(), 0);
        }
    }

    #[test]
    fn minimum_size() {
        let message_len = 256 * 1024;
        let max_len = min_max_len_for(message_len);

        assert!(ReassemblyQueue::new(max_len, false).watermark_len > message_len);
        assert_eq!(
            ReassemblyQueue::new(max_len - 2, false).watermark_len,
            message_len - 1
        );
    }

    /// All permutations of the numbers from 0 to `len - 1`.
    fn permutations(len: usize) -> Vec<Vec<usize>> {
        if len == 0 {
            return vec![vec![]];
        }

        permutations(len - 1)
            .into_iter()
            .flat_map(|permutation| {
                (0..len).map(move |position| {
                    let mut permutation = permutation.clone();

                    permutation.insert(position, len - 1);

                    permutation
                })
            })
            .collect()
    }

    #[test]
    fn all_permutations() {
        for use_message_interleaving in [false, true] {
            for permutation in permutations(4) {
                // Fragments of a message.
                let mut queue = ReassemblyQueue::new(MAX_LEN, use_message_interleaving);

                for index in &permutation {
                    assert!(!queue.has_messages());
                    queue.add_data(
                        10 + *index as u32,
                        UserData {
                            fsn: *index as u32,
                            is_beginning: *index == 0,
                            is_end: *index == 3,
                            ..data(1, 0, &[*index as u8; 4])
                        },
                    );
                }

                let message = [[0; 4], [1; 4], [2; 4], [3; 4]];

                assert_eq!(take_payloads(&mut queue), [message.concat()]);
                assert_eq!(queue.queued_bytes(), 0);

                // Ordered messages.
                for index in &permutation {
                    queue.add_data(
                        14 + *index as u32,
                        data(2, *index as u16, &[*index as u8; 4]),
                    );
                }
                assert_eq!(take_payloads(&mut queue), message);
                assert_eq!(queue.queued_bytes(), 0);
            }
        }

        // Interleaved fragments of unordered messages in two streams.
        let fragments = [(1, 0), (2, 0), (1, 1), (1, 2), (2, 1), (2, 2)];

        for permutation in permutations(6) {
            let mut queue = ReassemblyQueue::new(MAX_LEN, true);

            for index in permutation {
                let (stream_id, fsn) = fragments[index];

                queue.add_data(
                    10 + index as u32,
                    UserData {
                        fsn,
                        is_beginning: fsn == 0,
                        is_end: fsn == 2,
                        is_unordered: true,
                        ..data(stream_id, 0, &[fsn as u8; 2])
                    },
                );
            }

            let mut messages = std::iter::from_fn(|| queue.next_message()).collect::<Vec<_>>();

            messages.sort_by_key(|message| message.stream_id);
            assert_eq!(
                messages,
                [1, 2].map(|stream_id| Message::new(stream_id, 0, [0, 0, 1, 1, 2, 2]))
            );
            assert_eq!(queue.queued_bytes(), 0);
        }
    }

    #[test]
    fn retransmitted_fragment() {
        let mut queue = ReassemblyQueue::new(MAX_LEN, false);
        let mut add = |tsn: u32, payload: &[u8]| {
            queue.add_data(
                tsn,
                UserData {
                    is_beginning: tsn == 10,
                    is_end: tsn == 20,
                    ..data(1, 0, payload)
                },
            );

            queue.queued_bytes()
        };

        for tsn in [10, 12, 13, 14, 15, 16, 17, 11, 18, 19] {
            add(tsn, &[tsn as u8]);
        }
        assert_eq!(add(20, &[20, 21, 22]), 13);
        assert_eq!(take_payloads(&mut queue), [(10..=22).collect::<Vec<_>>()]);
    }

    #[test]
    fn forward_tsn_of_unordered_messages() {
        let mut queue = ReassemblyQueue::new(MAX_LEN, false);
        let add = |queue: &mut ReassemblyQueue, tsn: u32, ssn| {
            queue.add_data(
                tsn,
                UserData {
                    is_beginning: tsn == 10 || tsn == 14,
                    is_end: tsn == 13 || tsn == 17,
                    is_unordered: true,
                    ..data(1, ssn, &[tsn as u8])
                },
            );
        };

        for tsn in [10, 12, 13, 14, 15, 17] {
            add(&mut queue, tsn, u16::from(tsn >= 14));
        }
        assert_eq!(queue.queued_bytes(), 6);
        queue.handle_forward_tsn(13, &[]);
        assert_eq!(queue.queued_bytes(), 3);
        add(&mut queue, 16, 1);
        assert_eq!(queue.queued_bytes(), 4);
        assert_eq!(take_payloads(&mut queue), [[14, 15, 16, 17]]);
    }
}
