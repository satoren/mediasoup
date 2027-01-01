//! Reassembly of DATA chunks (RFC 9260). The TSNs of the fragments of a message are consecutive.

use super::{assemble_message, payload_len};
use crate::rtc::sctp::packet::chunk::SkippedStream;
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::types::Message;
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;

/// Fragments by TSN.
type ChunkMap = BTreeMap<i64, UserData>;

#[derive(Debug, Clone, Default)]
pub(in super::super) struct TraditionalReassemblyStreams {
    unordered_chunks: UnorderedChunks,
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
            self.unordered_chunks.add_data(tsn, data, messages)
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
        let unordered_bytes = self.unordered_chunks.erase_to(new_cumulative_tsn);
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

/// Fragments of the unordered messages of all the streams, since nothing is shared by those of the same
/// one. This way skipping messages does not depend on the number of streams.
#[derive(Debug, Clone, Default)]
struct UnorderedChunks {
    chunks: ChunkMap,
    /// First and last TSNs of the consecutive fragments of the same message. There is nothing in the
    /// chunks that identifies their message, so those that could be joined always are. This way there is
    /// no need to walk the fragments to know whether the message is complete.
    runs: BTreeMap<i64, i64>,
}

impl UnorderedChunks {
    fn add_data(&mut self, tsn: i64, data: UserData, messages: &mut Vec<Message>) -> isize {
        // There is no need to queue complete messages.
        if data.is_beginning && data.is_end {
            assemble_message([data], messages);

            return 0;
        }

        let follows_previous = !data.is_beginning
            && self
                .chunks
                .get(&(tsn - 1))
                .is_some_and(|previous| !previous.is_end && previous.stream_id == data.stream_id);
        let is_followed = !data.is_end
            && self
                .chunks
                .get(&(tsn + 1))
                .is_some_and(|next| !next.is_beginning && next.stream_id == data.stream_id);
        let len = data.payload.len();

        match self.chunks.entry(tsn) {
            Entry::Vacant(entry) => entry.insert(data),
            Entry::Occupied(_) => return 0,
        };

        let first_tsn = self
            .runs
            .range(..tsn)
            .next_back()
            .filter(|_| follows_previous)
            .map_or(tsn, |(first_tsn, _)| *first_tsn);
        let last_tsn = if is_followed {
            self.runs.remove(&(tsn + 1)).unwrap_or(tsn)
        } else {
            tsn
        };
        let is_complete = self
            .chunks
            .get(&first_tsn)
            .is_some_and(|first| first.is_beginning)
            && self.chunks.get(&last_tsn).is_some_and(|last| last.is_end);

        if !is_complete {
            self.runs.insert(first_tsn, last_tsn);

            return len as isize;
        }

        self.runs.remove(&first_tsn);

        let assembled_bytes = assemble_message(
            (first_tsn..=last_tsn).filter_map(|tsn| self.chunks.remove(&tsn)),
            messages,
        );

        len as isize - assembled_bytes as isize
    }

    fn erase_to(&mut self, tsn: i64) -> usize {
        let mut last_tsn = tsn;

        while let Some(run) = self.runs.first_entry().filter(|run| *run.key() <= tsn) {
            last_tsn = run.remove();
        }

        // The last one may go beyond the TSN.
        if last_tsn > tsn {
            self.runs.insert(tsn + 1, last_tsn);
        }

        let mut removed_bytes = 0;

        while let Some(chunk) = self.chunks.first_entry().filter(|it| *it.key() <= tsn) {
            removed_bytes += chunk.remove().payload.len();
        }

        removed_bytes
    }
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
