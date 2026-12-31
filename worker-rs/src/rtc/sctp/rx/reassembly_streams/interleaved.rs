//! Reassembly of I-DATA chunks (RFC 8260). Fragments of different messages can be interleaved, so
//! messages are identified by their MID and fragments by their FSN.

use super::{assemble_message, payload_len};
use crate::rtc::sctp::packet::chunk::SkippedStream;
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::types::Message;
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;

/// Fragments by FSN.
type ChunkMap = BTreeMap<u32, UserData>;

#[derive(Debug, Clone, Default)]
pub(in super::super) struct InterleavedReassemblyStreams {
    /// By whether they are unordered and by id.
    streams: BTreeMap<(bool, u16), Stream>,
}

impl InterleavedReassemblyStreams {
    pub(super) fn add_data(&mut self, data: UserData, messages: &mut Vec<Message>) -> isize {
        self.stream(data.is_unordered, data.stream_id)
            .add_data(data, messages)
    }

    pub(super) fn handle_forward_tsn(
        &mut self,
        skipped_streams: &[SkippedStream],
        messages: &mut Vec<Message>,
    ) -> usize {
        skipped_streams
            .iter()
            .map(|skipped| {
                self.stream(skipped.unordered, skipped.stream_id)
                    .erase_to(skipped.mid, messages)
            })
            .sum()
    }

    pub(super) fn reset_streams(&mut self, stream_ids: &[u16]) {
        if stream_ids.is_empty() {
            self.streams.values_mut().for_each(Stream::reset);
        } else {
            for stream_id in stream_ids {
                for is_unordered in [false, true] {
                    if let Some(stream) = self.streams.get_mut(&(is_unordered, *stream_id)) {
                        stream.reset();
                    }
                }
            }
        }
    }

    fn stream(&mut self, is_unordered: bool, stream_id: u16) -> &mut Stream {
        self.streams
            .entry((is_unordered, stream_id))
            .or_insert_with(|| Stream::new(is_unordered))
    }
}

#[derive(Debug, Clone)]
struct Stream {
    is_unordered: bool,
    chunks_by_mid: BTreeMap<i64, ChunkMap>,
    mid_unwrapper: Unwrapper<u32>,
    /// MID of the next message to be delivered, only used if ordered.
    next_mid: i64,
}

impl Stream {
    fn new(is_unordered: bool) -> Self {
        let mut stream = Self {
            is_unordered,
            chunks_by_mid: BTreeMap::new(),
            mid_unwrapper: Unwrapper::default(),
            next_mid: 0,
        };

        stream.reset();

        stream
    }

    fn reset(&mut self) {
        self.mid_unwrapper.reset();
        self.next_mid = self.mid_unwrapper.unwrap(0);
    }

    fn add_data(&mut self, data: UserData, messages: &mut Vec<Message>) -> isize {
        let mid = self.mid_unwrapper.unwrap(data.mid);
        let len = data.payload.len();
        let is_next = !self.is_unordered && mid == self.next_mid;

        // There is no need to queue complete messages.
        if (self.is_unordered || is_next) && data.is_beginning && data.is_end {
            assemble_message([data], messages);

            if self.is_unordered {
                return 0;
            }

            self.next_mid += 1;

            return -(self.try_to_assemble_messages(messages) as isize);
        }

        match self.chunks_by_mid.entry(mid).or_default().entry(data.fsn) {
            Entry::Vacant(entry) => entry.insert(data),
            Entry::Occupied(_) => return 0,
        };

        let assembled_bytes = if self.is_unordered {
            self.try_to_assemble_message(mid, messages)
        } else if is_next {
            self.try_to_assemble_messages(messages)
        } else {
            0
        };

        len as isize - assembled_bytes as isize
    }

    fn erase_to(&mut self, mid: u32, messages: &mut Vec<Message>) -> usize {
        let mid = self.mid_unwrapper.unwrap(mid);
        let remaining_chunks = self.chunks_by_mid.split_off(&(mid + 1));
        let removed_chunks = std::mem::replace(&mut self.chunks_by_mid, remaining_chunks);
        let removed_bytes = payload_len(removed_chunks.values().flat_map(BTreeMap::values));

        if self.is_unordered {
            return removed_bytes;
        }

        if mid >= self.next_mid {
            self.next_mid = mid + 1;
        }

        removed_bytes + self.try_to_assemble_messages(messages)
    }

    fn try_to_assemble_message(&mut self, mid: i64, messages: &mut Vec<Message>) -> usize {
        match self.chunks_by_mid.entry(mid) {
            Entry::Occupied(entry) if is_complete(entry.get()) => {
                assemble_message(entry.remove().into_values(), messages)
            }
            _ => 0,
        }
    }

    fn try_to_assemble_messages(&mut self, messages: &mut Vec<Message>) -> usize {
        let mut assembled_bytes = 0;

        loop {
            // NOTE: Chunks without data are discarded before, so messages are never empty.
            let len = self.try_to_assemble_message(self.next_mid, messages);

            if len == 0 {
                return assembled_bytes;
            }

            assembled_bytes += len;
            self.next_mid += 1;
        }
    }
}

fn is_complete(chunks: &ChunkMap) -> bool {
    match (chunks.first_key_value(), chunks.last_key_value()) {
        (Some((first_fsn, first)), Some((last_fsn, last))) => {
            first.is_beginning && last.is_end && (last_fsn - first_fsn) as usize == chunks.len() - 1
        }
        _ => false,
    }
}
