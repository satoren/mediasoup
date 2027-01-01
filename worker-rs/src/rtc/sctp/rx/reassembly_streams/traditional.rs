//! Reassembly of DATA chunks (RFC 9260). The TSNs of the fragments of a message are consecutive.

use super::{assemble_message, payload_len};
use crate::rtc::sctp::packet::chunk::SkippedStream;
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::types::Message;
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};

/// Fragments by TSN.
type ChunkMap = BTreeMap<i64, UserData>;

#[derive(Debug, Clone, Default)]
pub(in super::super) struct TraditionalReassemblyStreams {
    unordered_streams: BTreeMap<u16, UnorderedStream>,
    ordered_streams: BTreeMap<u16, OrderedStream>,
}

impl TraditionalReassemblyStreams {
    pub(super) fn add_data(
        &mut self,
        tsn: i64,
        data: UserData,
        messages: &mut Vec<Message>,
    ) -> isize {
        if data.is_unordered {
            self.unordered_streams
                .entry(data.stream_id)
                .or_default()
                .add_data(tsn, data, messages)
        } else {
            self.ordered_streams
                .entry(data.stream_id)
                .or_default()
                .add_data(tsn, data, messages)
        }
    }

    pub(super) fn handle_forward_tsn(
        &mut self,
        new_cumulative_tsn: i64,
        skipped_streams: &[SkippedStream],
        messages: &mut Vec<Message>,
    ) -> usize {
        // The skipped streams only cover ordered messages.
        let unordered_bytes = self
            .unordered_streams
            .values_mut()
            .map(|stream| stream.erase_to(new_cumulative_tsn))
            .sum::<usize>();
        let ordered_bytes = skipped_streams
            .iter()
            .map(|skipped| {
                self.ordered_streams
                    .entry(skipped.stream_id)
                    .or_default()
                    .erase_to(skipped.ssn, messages)
            })
            .sum::<usize>();

        unordered_bytes + ordered_bytes
    }

    pub(super) fn reset_streams(&mut self, stream_ids: &[u16]) {
        if stream_ids.is_empty() {
            self.ordered_streams
                .values_mut()
                .for_each(OrderedStream::reset);
        } else {
            for stream_id in stream_ids {
                if let Some(stream) = self.ordered_streams.get_mut(stream_id) {
                    stream.reset();
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct UnorderedStream {
    /// Consecutive fragments of the same message, by the TSN of the first one. There is nothing in
    /// the chunks that identifies their message, so those that could be joined always are. This way
    /// there is no need to walk the fragments to know whether the message is complete.
    runs: BTreeMap<i64, VecDeque<UserData>>,
}

impl UnorderedStream {
    fn add_data(&mut self, tsn: i64, data: UserData, messages: &mut Vec<Message>) -> isize {
        // There is no need to queue complete messages.
        if data.is_beginning && data.is_end {
            assemble_message([data], messages);

            return 0;
        }

        let previous_run = self
            .runs
            .range(..=tsn)
            .next_back()
            .map(|(first_tsn, run)| (*first_tsn, first_tsn + run.len() as i64, run));

        if previous_run.is_some_and(|(_, end_tsn, _)| tsn < end_tsn) {
            return 0;
        }

        let previous_first_tsn = previous_run
            .filter(|(_, end_tsn, run)| {
                *end_tsn == tsn && !data.is_beginning && run.back().is_some_and(|last| !last.is_end)
            })
            .map(|(first_tsn, ..)| first_tsn);
        let is_followed = !data.is_end
            && self
                .runs
                .get(&(tsn + 1))
                .and_then(VecDeque::front)
                .is_some_and(|next| !next.is_beginning);
        let first_tsn = previous_first_tsn.unwrap_or(tsn);
        let len = data.payload.len();
        let mut run = self.runs.remove(&first_tsn).unwrap_or_default();

        run.push_back(data);

        if is_followed {
            run = join(run, self.runs.remove(&(tsn + 1)).unwrap_or_default());
        }

        let is_complete = run.front().is_some_and(|first| first.is_beginning)
            && run.back().is_some_and(|last| last.is_end);

        if is_complete {
            return len as isize - assemble_message(run, messages) as isize;
        }

        self.runs.insert(first_tsn, run);

        len as isize
    }

    fn erase_to(&mut self, tsn: i64) -> usize {
        let remaining_runs = self.runs.split_off(&(tsn + 1));
        let mut removed_runs = std::mem::replace(&mut self.runs, remaining_runs);

        // The last one may go beyond the TSN.
        if let Some(mut entry) = removed_runs.last_entry() {
            let removed_len = (tsn + 1 - entry.key()) as usize;

            if removed_len < entry.get().len() {
                self.runs
                    .insert(tsn + 1, entry.get_mut().split_off(removed_len));
            }
        }

        payload_len(removed_runs.values().flatten())
    }
}

/// Moves the shortest run, so the total cost does not depend on the order in which they arrive.
fn join(mut first: VecDeque<UserData>, mut second: VecDeque<UserData>) -> VecDeque<UserData> {
    if first.len() >= second.len() {
        first.append(&mut second);

        return first;
    }

    for data in first.into_iter().rev() {
        second.push_front(data);
    }

    second
}

#[derive(Debug, Clone)]
struct OrderedStream {
    chunks_by_ssn: BTreeMap<i64, ChunkMap>,
    ssn_unwrapper: Unwrapper<u16>,
    /// SSN of the next message to be delivered.
    next_ssn: i64,
}

impl Default for OrderedStream {
    fn default() -> Self {
        let mut stream = Self {
            chunks_by_ssn: BTreeMap::new(),
            ssn_unwrapper: Unwrapper::default(),
            next_ssn: 0,
        };

        stream.reset();

        stream
    }
}

impl OrderedStream {
    fn reset(&mut self) {
        self.ssn_unwrapper.reset();
        self.next_ssn = self.ssn_unwrapper.unwrap(0);
    }

    fn add_data(&mut self, tsn: i64, data: UserData, messages: &mut Vec<Message>) -> isize {
        let ssn = self.ssn_unwrapper.unwrap(data.ssn);
        let len = data.payload.len();
        let is_next = ssn == self.next_ssn;

        // There is no need to queue complete messages.
        if is_next && data.is_beginning && data.is_end {
            assemble_message([data], messages);
            self.next_ssn += 1;

            return -(self.try_to_assemble_messages(messages) as isize);
        }

        match self.chunks_by_ssn.entry(ssn).or_default().entry(tsn) {
            Entry::Vacant(entry) => entry.insert(data),
            Entry::Occupied(_) => return 0,
        };

        if is_next {
            len as isize - self.try_to_assemble_messages(messages) as isize
        } else {
            len as isize
        }
    }

    fn erase_to(&mut self, ssn: u16, messages: &mut Vec<Message>) -> usize {
        let ssn = self.ssn_unwrapper.unwrap(ssn);
        let remaining_chunks = self.chunks_by_ssn.split_off(&(ssn + 1));
        let removed_chunks = std::mem::replace(&mut self.chunks_by_ssn, remaining_chunks);
        let removed_bytes = payload_len(removed_chunks.values().flat_map(BTreeMap::values));

        if ssn >= self.next_ssn {
            self.next_ssn = ssn + 1;
        }

        removed_bytes + self.try_to_assemble_messages(messages)
    }

    fn try_to_assemble_messages(&mut self, messages: &mut Vec<Message>) -> usize {
        let mut assembled_bytes = 0;

        while let Some(entry) = self
            .chunks_by_ssn
            .first_entry()
            .filter(|entry| *entry.key() == self.next_ssn && is_complete(entry.get()))
        {
            assembled_bytes += assemble_message(entry.remove().into_values(), messages);
            self.next_ssn += 1;
        }

        assembled_bytes
    }
}

fn is_complete(chunks: &ChunkMap) -> bool {
    match (chunks.first_key_value(), chunks.last_key_value()) {
        (Some((first_tsn, first)), Some((last_tsn, last))) => {
            first.is_beginning && last.is_end && last_tsn - first_tsn == chunks.len() as i64 - 1
        }
        _ => false,
    }
}
