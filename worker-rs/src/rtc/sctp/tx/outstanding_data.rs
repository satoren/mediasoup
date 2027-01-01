//! Data chunks that were sent and not cumulatively acknowledged yet.
//!
//! Items are added as they are sent, and removed when the cumulative TSN ack of the peer reaches
//! them. Meanwhile they can be acked, nacked, retransmitted and abandoned (RFC 3758).

use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::sctp::packet::chunk::{
    data_chunk_header_len, data_chunk_len, ForwardTsnChunk, GapAckBlock, SkippedStream,
};
use crate::rtc::sctp::packet::user_data::UserData;
use std::cmp::{max, min};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MS_CLASS: &str = "RTC::SCTP::OutstandingData";

/// See RFC 9260 section 7.2.4.
const NUMBER_OF_NACKS_FOR_RETRANSMISSION: u8 = 3;

/// Discards what remains in the send queue of the message with the given stream id and outgoing
/// message id. Returns whether there was something.
pub(crate) type DiscardFn<'a> = &'a mut dyn FnMut(u16, u32) -> bool;

/// Result of processing a SACK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AckInfo {
    pub(crate) bytes_acked: usize,
    /// Whether some chunk was reported as missing enough times to be considered lost.
    pub(crate) has_packet_loss: bool,
    /// Highest TSN newly acknowledged.
    pub(crate) highest_tsn_acked: i64,
    pub(crate) acked_lifecycle_ids: Vec<u64>,
    /// Those acked but previously abandoned.
    pub(crate) abandoned_lifecycle_ids: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// Sent.
    Active,
    ToBeRetransmitted,
    /// It will never be sent again.
    Abandoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckState {
    Unacked,
    Acked,
    /// Possibly lost.
    Nacked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NackAction {
    Nothing,
    Retransmit,
    Abandon,
}

/// Properties of the data to be inserted.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ItemOptions {
    pub(crate) outgoing_message_id: u32,
    /// `None` means no limit.
    pub(crate) max_retransmissions: Option<u16>,
    /// `None` means never.
    pub(crate) expires_at_us: Option<i64>,
    /// Only set in the last fragment of a message.
    pub(crate) lifecycle_id: Option<u64>,
}

#[derive(Debug, Clone)]
struct Item {
    options: ItemOptions,
    data: UserData,
    sent_at_us: i64,
    lifecycle: Lifecycle,
    ack_state: AckState,
    /// Times that it was reported as missing since it was sent.
    nack_count: u8,
    num_retransmissions: u16,
    /// Next TSN to be assigned when this was sent for last time, so chunks with it or a higher one
    /// were sent later.
    retransmission_boundary_tsn: i64,
}

impl Item {
    fn ack(&mut self) {
        if self.lifecycle != Lifecycle::Abandoned {
            self.lifecycle = Lifecycle::Active;
        }

        self.ack_state = AckState::Acked;
    }

    fn nack(&mut self, now_us: i64, retransmit_now: bool) -> NackAction {
        self.ack_state = AckState::Nacked;
        self.nack_count = self.nack_count.saturating_add(1);

        if self.lifecycle != Lifecycle::Active
            || (!retransmit_now && self.nack_count < NUMBER_OF_NACKS_FOR_RETRANSMISSION)
        {
            return NackAction::Nothing;
        }

        let can_be_retransmitted = self
            .options
            .max_retransmissions
            .is_none_or(|max| self.num_retransmissions < max);

        if can_be_retransmitted && !self.has_expired(now_us) {
            self.lifecycle = Lifecycle::ToBeRetransmitted;

            return NackAction::Retransmit;
        }

        NackAction::Abandon
    }

    fn mark_as_retransmitted(&mut self, next_tsn: i64) {
        self.lifecycle = Lifecycle::Active;
        self.ack_state = AckState::Unacked;
        self.nack_count = 0;
        self.num_retransmissions = self.num_retransmissions.saturating_add(1);
        self.retransmission_boundary_tsn = next_tsn;
    }

    /// Whether a SACK that does not include this chunk means that it is missing.
    ///
    /// The SACK may have been generated before the peer received a retransmission of this chunk, so
    /// it only counts if it newly acknowledges a chunk sent after it.
    fn is_miss_indication(&self, highest_tsn_newly_acked: i64) -> bool {
        self.num_retransmissions == 0 || highest_tsn_newly_acked >= self.retransmission_boundary_tsn
    }

    fn is_outstanding(&self) -> bool {
        self.ack_state != AckState::Acked && self.lifecycle == Lifecycle::Active
    }

    fn is_acked(&self) -> bool {
        self.ack_state == AckState::Acked
    }

    fn is_abandoned(&self) -> bool {
        self.lifecycle == Lifecycle::Abandoned
    }

    fn has_expired(&self, now_us: i64) -> bool {
        self.options
            .expires_at_us
            .is_some_and(|time| time <= now_us)
    }

    fn is_of_message(&self, stream_id: u16, outgoing_message_id: u32) -> bool {
        self.data.stream_id == stream_id && self.options.outgoing_message_id == outgoing_message_id
    }
}

#[derive(Debug, Clone)]
pub(crate) struct OutstandingData {
    use_message_interleaving: bool,
    last_cumulative_tsn_ack: i64,
    /// The first one has the TSN next to `last_cumulative_tsn_ack`, and they are consecutive.
    items: VecDeque<Item>,
    /// Payload of the chunks in flight.
    unacked_payload_bytes: usize,
    /// Same but including headers and padding.
    unacked_packet_bytes: usize,
    unacked_items: usize,
    to_be_fast_retransmitted: BTreeSet<i64>,
    to_be_retransmitted: BTreeSet<i64>,
    /// Next TSNs to be assigned when stream resets started. A FORWARD-TSN must not go beyond them,
    /// so that it does not mix messages sent before and after the reset.
    stream_reset_breakpoint_tsns: BTreeSet<i64>,
}

impl OutstandingData {
    pub(crate) fn new(use_message_interleaving: bool, last_cumulative_tsn_ack: i64) -> Self {
        Self {
            use_message_interleaving,
            last_cumulative_tsn_ack,
            items: VecDeque::new(),
            unacked_payload_bytes: 0,
            unacked_packet_bytes: 0,
            unacked_items: 0,
            to_be_fast_retransmitted: BTreeSet::new(),
            to_be_retransmitted: BTreeSet::new(),
            stream_reset_breakpoint_tsns: BTreeSet::new(),
        }
    }

    /// `gap_ack_blocks` must be already validated.
    pub(crate) fn handle_sack(
        &mut self,
        now_us: i64,
        cumulative_tsn_ack: i64,
        gap_ack_blocks: &[GapAckBlock],
        is_in_fast_recovery: bool,
        discard: DiscardFn<'_>,
    ) -> AckInfo {
        let has_advanced = cumulative_tsn_ack > self.last_cumulative_tsn_ack;
        let mut ack_info = AckInfo {
            bytes_acked: 0,
            has_packet_loss: false,
            highest_tsn_acked: cumulative_tsn_ack,
            acked_lifecycle_ids: Vec::new(),
            abandoned_lifecycle_ids: Vec::new(),
        };

        self.remove_acked(cumulative_tsn_ack, &mut ack_info);
        self.ack_gap_blocks(cumulative_tsn_ack, gap_ack_blocks, &mut ack_info);

        // RFC 9260 section 7.2.4: "If an endpoint is in Fast Recovery and a SACK arrives that
        // advances the Cumulative TSN Ack Point, the miss indications are incremented for all TSNs
        // reported missing in the SACK." Otherwise only for those "prior to the highest TSN newly
        // acknowledged in the SACK".
        let max_tsn_to_nack = if is_in_fast_recovery && has_advanced {
            cumulative_tsn_ack
                + gap_ack_blocks
                    .last()
                    .map_or(0, |block| i64::from(block.end))
        } else {
            ack_info.highest_tsn_acked
        };

        self.nack_between_ack_blocks(
            now_us,
            cumulative_tsn_ack,
            gap_ack_blocks,
            max_tsn_to_nack,
            &mut ack_info,
            discard,
        );
        self.assert_is_consistent();

        ack_info
    }

    fn remove_acked(&mut self, cumulative_tsn_ack: i64, ack_info: &mut AckInfo) {
        while self.last_cumulative_tsn_ack < cumulative_tsn_ack && !self.items.is_empty() {
            self.ack_chunk(self.last_cumulative_tsn_ack + 1, ack_info);

            if let Some(item) = self.items.pop_front() {
                if let Some(lifecycle_id) = item.options.lifecycle_id {
                    if item.is_abandoned() {
                        ack_info.abandoned_lifecycle_ids.push(lifecycle_id);
                    } else {
                        ack_info.acked_lifecycle_ids.push(lifecycle_id);
                    }
                }
            }

            self.last_cumulative_tsn_ack += 1;
        }

        self.stream_reset_breakpoint_tsns
            .retain(|tsn| *tsn > cumulative_tsn_ack + 1);
    }

    /// Chunks in the gap ack blocks are acked but not removed, as the peer may still discard them.
    fn ack_gap_blocks(
        &mut self,
        cumulative_tsn_ack: i64,
        gap_ack_blocks: &[GapAckBlock],
        ack_info: &mut AckInfo,
    ) {
        for block in gap_ack_blocks {
            let first = max(
                cumulative_tsn_ack + i64::from(block.start),
                self.last_cumulative_tsn_ack + 1,
            );
            let last = cumulative_tsn_ack + i64::from(block.end);

            for tsn in first..=min(last, self.highest_outstanding_tsn()) {
                self.ack_chunk(tsn, ack_info);
            }
        }
    }

    fn nack_between_ack_blocks(
        &mut self,
        now_us: i64,
        cumulative_tsn_ack: i64,
        gap_ack_blocks: &[GapAckBlock],
        max_tsn_to_nack: i64,
        ack_info: &mut AckInfo,
        discard: DiscardFn<'_>,
    ) {
        let mut previous_block_last = cumulative_tsn_ack;

        // NOTE: Chunks above the last block are not nacked, they may be in flight.
        for block in gap_ack_blocks {
            let block_first = cumulative_tsn_ack + i64::from(block.start);
            let mut tsn = previous_block_last + 1;

            // NOTE: Nacking may add a new chunk, so the limit is checked every time.
            while tsn < block_first && tsn <= max_tsn_to_nack && tsn < self.next_tsn() {
                let is_miss_indication = self
                    .item(tsn)
                    .is_some_and(|item| item.is_miss_indication(ack_info.highest_tsn_acked));

                // Every chunk that reaches the limit is fast retransmitted, no matter whether the
                // association is already in fast recovery.
                if is_miss_indication {
                    ack_info.has_packet_loss |= self.nack_item(
                        now_us, tsn, /*retransmit_now*/ false,
                        /*do_fast_retransmit*/ true, discard,
                    );
                }

                tsn += 1;
            }

            previous_block_last = cumulative_tsn_ack + i64::from(block.end);
        }
    }

    fn ack_chunk(&mut self, tsn: i64, ack_info: &mut AckInfo) {
        let use_message_interleaving = self.use_message_interleaving;
        let Some(item) = self.item_mut(tsn).filter(|item| !item.is_acked()) else {
            return;
        };
        let was_outstanding = item.is_outstanding();
        let payload_len = item.data.payload.len();

        item.ack();
        ack_info.bytes_acked += data_chunk_len(use_message_interleaving, payload_len);
        ack_info.highest_tsn_acked = max(ack_info.highest_tsn_acked, tsn);

        if was_outstanding {
            self.decrease_unacked(payload_len);
        }

        self.to_be_fast_retransmitted.remove(&tsn);
        self.to_be_retransmitted.remove(&tsn);
    }

    /// Returns whether the chunk was considered lost.
    fn nack_item(
        &mut self,
        now_us: i64,
        tsn: i64,
        retransmit_now: bool,
        do_fast_retransmit: bool,
        discard: DiscardFn<'_>,
    ) -> bool {
        let Some(item) = self.item_mut(tsn).filter(|item| !item.is_acked()) else {
            return false;
        };
        let was_outstanding = item.is_outstanding();
        let payload_len = item.data.payload.len();

        match item.nack(now_us, retransmit_now) {
            NackAction::Nothing => false,
            NackAction::Retransmit => {
                if was_outstanding {
                    self.decrease_unacked(payload_len);
                }

                if do_fast_retransmit {
                    self.to_be_fast_retransmitted.insert(tsn);
                } else {
                    self.to_be_retransmitted.insert(tsn);
                }

                ms_debug_tag!(
                    Sctp,
                    "NackItem",
                    "tsn {} marked for retransmission",
                    tsn as u32
                );

                true
            }
            NackAction::Abandon => {
                ms_debug_tag!(
                    Sctp,
                    "NackItem",
                    "tsn {} nacked, resulted in abandoning",
                    tsn as u32
                );
                self.abandon_message_of(tsn, discard);

                true
            }
        }
    }

    /// Abandons all fragments of the message that the chunk belongs to, sent or not.
    fn abandon_message_of(&mut self, tsn: i64, discard: DiscardFn<'_>) {
        let Some(item) = self.item(tsn) else {
            return;
        };
        let stream_id = item.data.stream_id;
        let outgoing_message_id = item.options.outgoing_message_id;

        if discard(stream_id, outgoing_message_id) {
            // There were fragments to be sent. Since the peer may have received all the previous
            // ones, it would see the next message before the end of this one. So add a chunk with
            // the end, that is never sent but whose TSN is used in the FORWARD-TSN.
            let next_tsn = self.next_tsn();
            let message_end = Item {
                options: ItemOptions {
                    outgoing_message_id,
                    ..Default::default()
                },
                data: UserData {
                    payload: Vec::new(),
                    is_beginning: false,
                    is_end: true,
                    ..item.data
                },
                sent_at_us: 0,
                lifecycle: Lifecycle::Active,
                // So that it does not count as unacked.
                ack_state: AckState::Acked,
                nack_count: 0,
                num_retransmissions: 0,
                retransmission_boundary_tsn: next_tsn + 1,
            };

            self.items.push_back(message_end);
            ms_debug_tag!(
                Sctp,
                "AbandonAllFor",
                "adding unsent end placeholder for message at tsn {}",
                next_tsn as u32
            );
        }

        // Just walk from the first to the last fragment. There can be fragments of other messages
        // between them if message interleaving is used.
        let Some(index) = self.index_of(tsn) else {
            return;
        };
        let first_index = (0..=index)
            .rev()
            .find(|index| {
                let item = &self.items[*index];

                item.data.is_beginning && item.is_of_message(stream_id, outgoing_message_id)
            })
            .unwrap_or(0);
        let first_tsn = self.last_cumulative_tsn_ack + 1 + first_index as i64;

        for (tsn, item) in (first_tsn..).zip(self.items.range_mut(first_index..)) {
            if !item.is_of_message(stream_id, outgoing_message_id) {
                continue;
            }

            let is_end = item.data.is_end;

            if item.is_abandoned() {
                if is_end {
                    break;
                }

                continue;
            }

            ms_warn_tag!(
                Sctp,
                "AbandonAllFor",
                "marking chunk {} as abandoned",
                tsn as u32
            );

            if item.is_outstanding() {
                self.unacked_payload_bytes -= item.data.payload.len();
                self.unacked_packet_bytes -=
                    data_chunk_len(self.use_message_interleaving, item.data.payload.len());
                self.unacked_items -= 1;
            }

            item.lifecycle = Lifecycle::Abandoned;
            self.to_be_fast_retransmitted.remove(&tsn);
            self.to_be_retransmitted.remove(&tsn);

            if is_end {
                break;
            }
        }
    }

    /// Chunks to be fast retransmitted that fit in `max_len`. Those that do not fit are left for a
    /// normal retransmission (RFC 9260 section 7.2.4).
    pub(crate) fn take_chunks_to_be_fast_retransmitted(
        &mut self,
        now_us: i64,
        max_len: usize,
        discard: DiscardFn<'_>,
    ) -> Vec<(u32, UserData)> {
        let chunks = self.extract_chunks_that_fit(now_us, /*fast*/ true, max_len, discard);

        self.to_be_retransmitted
            .append(&mut self.to_be_fast_retransmitted);
        self.assert_is_consistent();

        chunks
    }

    /// Chunks to be retransmitted that fit in `max_len`.
    pub(crate) fn take_chunks_to_be_retransmitted(
        &mut self,
        now_us: i64,
        max_len: usize,
        discard: DiscardFn<'_>,
    ) -> Vec<(u32, UserData)> {
        // Chunks to be fast retransmitted must have been already taken.
        debug_assert!(self.to_be_fast_retransmitted.is_empty());

        let chunks = self.extract_chunks_that_fit(now_us, /*fast*/ false, max_len, discard);

        self.assert_is_consistent();

        chunks
    }

    fn extract_chunks_that_fit(
        &mut self,
        now_us: i64,
        fast: bool,
        mut max_len: usize,
        discard: DiscardFn<'_>,
    ) -> Vec<(u32, UserData)> {
        let use_message_interleaving = self.use_message_interleaving;
        let mut chunks = Vec::new();
        let mut previous_tsn = self.last_cumulative_tsn_ack;

        while max_len > data_chunk_header_len(use_message_interleaving) {
            let tsns = if fast {
                &self.to_be_fast_retransmitted
            } else {
                &self.to_be_retransmitted
            };
            let Some(&tsn) = tsns.range(previous_tsn + 1..).next() else {
                break;
            };

            previous_tsn = tsn;

            let next_tsn = self.next_tsn();
            let Some(item) = self.item_mut(tsn) else {
                break;
            };

            if item.has_expired(now_us) {
                ms_debug_tag!(
                    Sctp,
                    "ExtractChunksThatCanFit",
                    "marking chunk {} and message {} as expired",
                    tsn as u32,
                    item.data.mid
                );
                self.abandon_message_of(tsn, discard);

                continue;
            }

            let payload_len = item.data.payload.len();
            let chunk_len = data_chunk_len(use_message_interleaving, payload_len);

            if chunk_len <= max_len {
                item.mark_as_retransmitted(next_tsn);
                chunks.push((tsn as u32, item.data.clone()));
                max_len -= chunk_len;
                self.increase_unacked(payload_len);
                self.to_be_fast_retransmitted.remove(&tsn);
                self.to_be_retransmitted.remove(&tsn);
            }
        }

        chunks
    }

    /// Abandons the messages with expired chunks that were already sent.
    pub(crate) fn expire_outstanding_chunks(&mut self, now_us: i64, discard: DiscardFn<'_>) {
        // Only nacked chunks expire, as the others may have been received by the peer. And stop at
        // the first one not expired because a FORWARD-TSN cannot go beyond it.
        let expired_tsns = (self.last_cumulative_tsn_ack + 1..)
            .zip(&self.items)
            .take_while(|(_, item)| {
                item.is_abandoned()
                    || (item.ack_state == AckState::Nacked && item.has_expired(now_us))
            })
            .filter(|(_, item)| !item.is_abandoned())
            .map(|(tsn, _)| tsn)
            .collect::<Vec<_>>();

        for tsn in expired_tsns {
            // It may have been abandoned together with a previous one.
            if self.item(tsn).is_some_and(|item| !item.is_abandoned()) {
                ms_debug_tag!(
                    Sctp,
                    "ExpireOutstandingChunks",
                    "marking nacked chunk {} as expired",
                    tsn as u32
                );
                self.abandon_message_of(tsn, discard);
            }
        }

        self.assert_is_consistent();
    }

    /// Adds data that is about to be sent and returns its TSN, or `None` if it must not be sent
    /// because it has already expired.
    pub(crate) fn insert(
        &mut self,
        data: UserData,
        options: ItemOptions,
        now_us: i64,
        discard: DiscardFn<'_>,
    ) -> Option<i64> {
        let tsn = self.next_tsn();
        let item = Item {
            options,
            data,
            sent_at_us: now_us,
            lifecycle: Lifecycle::Active,
            ack_state: AckState::Unacked,
            nack_count: 0,
            num_retransmissions: 0,
            retransmission_boundary_tsn: tsn + 1,
        };
        let has_expired = item.has_expired(now_us);

        self.increase_unacked(item.data.payload.len());
        self.items.push_back(item);

        if has_expired {
            ms_warn_tag!(
                Sctp,
                "Insert",
                "marking freshly produced chunk {} as expired",
                tsn as u32
            );
            self.abandon_message_of(tsn, discard);
        }

        self.assert_is_consistent();

        (!has_expired).then_some(tsn)
    }

    /// Considers lost all the chunks not acked.
    pub(crate) fn nack_all(&mut self, now_us: i64, discard: DiscardFn<'_>) {
        let tsns = (self.last_cumulative_tsn_ack + 1..)
            .zip(&self.items)
            .filter(|(_, item)| !item.is_acked())
            .map(|(tsn, _)| tsn)
            .collect::<Vec<_>>();

        for tsn in tsns {
            self.nack_item(
                now_us, tsn, /*retransmit_now*/ true, /*do_fast_retransmit*/ false,
                discard,
            );
        }

        self.assert_is_consistent();
    }

    /// Whether the next chunk not acked was abandoned, so the peer must be told to forget it.
    pub(crate) fn should_send_forward_tsn(&self) -> bool {
        self.items.front().is_some_and(Item::is_abandoned)
    }

    /// Creates a FORWARD-TSN or I-FORWARD-TSN, depending on whether message interleaving is used.
    ///
    /// It stops before the chunk whose stream would make it longer than `max_len` (RFC 3758 section
    /// 3.5), and the remaining ones go in the next FORWARD-TSN. The first one is always included.
    pub(crate) fn create_forward_tsn(&self, max_len: usize) -> ForwardTsnChunk {
        let mut new_cumulative_tsn = self.last_cumulative_tsn_ack;
        // Items are in TSN order, so the last SSN or MID of each stream is the highest one even if
        // it wraps around.
        let mut skipped_streams = BTreeMap::new();

        for item in &self.items {
            let tsn = new_cumulative_tsn + 1;

            if self.stream_reset_breakpoint_tsns.contains(&tsn) || !item.is_abandoned() {
                break;
            }

            let data = &item.data;
            let skipped_stream = if self.use_message_interleaving {
                Some(SkippedStream {
                    unordered: data.is_unordered,
                    stream_id: data.stream_id,
                    mid: data.mid,
                    ssn: 0,
                })
            } else if data.is_unordered {
                None
            } else {
                Some(SkippedStream {
                    stream_id: data.stream_id,
                    ssn: data.ssn,
                    ..Default::default()
                })
            };

            if let Some(skipped_stream) = skipped_stream {
                let key = (skipped_stream.unordered, skipped_stream.stream_id);
                let len = ForwardTsnChunk::len_for(
                    self.use_message_interleaving,
                    skipped_streams.len() + 1,
                );

                if len > max_len
                    && !skipped_streams.is_empty()
                    && !skipped_streams.contains_key(&key)
                {
                    break;
                }

                skipped_streams.insert(key, skipped_stream);
            }

            new_cumulative_tsn = tsn;
        }

        ForwardTsnChunk {
            new_cumulative_tsn: new_cumulative_tsn as u32,
            skipped_streams: skipped_streams.into_values().collect(),
        }
    }

    /// Must be called when a stream reset request is sent.
    pub(crate) fn begin_reset_streams(&mut self) {
        self.stream_reset_breakpoint_tsns.insert(self.next_tsn());
    }

    /// Time since the chunk was sent, unless it was retransmitted (Karn's algorithm).
    pub(crate) fn measure_rtt_us(&self, now_us: i64, tsn: i64) -> Option<i64> {
        self.item(tsn)
            .filter(|item| item.num_retransmissions == 0)
            .map(|item| now_us - item.sent_at_us)
    }

    pub(crate) fn unacked_packet_bytes(&self) -> usize {
        self.unacked_packet_bytes
    }

    pub(crate) fn unacked_payload_bytes(&self) -> usize {
        self.unacked_payload_bytes
    }

    pub(crate) fn unacked_items(&self) -> usize {
        self.unacked_items
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn has_data_to_be_fast_retransmitted(&self) -> bool {
        !self.to_be_fast_retransmitted.is_empty()
    }

    pub(crate) fn last_cumulative_tsn_ack(&self) -> i64 {
        self.last_cumulative_tsn_ack
    }

    pub(crate) fn next_tsn(&self) -> i64 {
        self.highest_outstanding_tsn() + 1
    }

    pub(crate) fn highest_outstanding_tsn(&self) -> i64 {
        self.last_cumulative_tsn_ack + self.items.len() as i64
    }

    fn index_of(&self, tsn: i64) -> Option<usize> {
        usize::try_from(tsn - self.last_cumulative_tsn_ack - 1).ok()
    }

    fn item(&self, tsn: i64) -> Option<&Item> {
        self.items.get(self.index_of(tsn)?)
    }

    fn item_mut(&mut self, tsn: i64) -> Option<&mut Item> {
        let index = self.index_of(tsn)?;

        self.items.get_mut(index)
    }

    fn increase_unacked(&mut self, payload_len: usize) {
        self.unacked_payload_bytes += payload_len;
        self.unacked_packet_bytes += data_chunk_len(self.use_message_interleaving, payload_len);
        self.unacked_items += 1;
    }

    fn decrease_unacked(&mut self, payload_len: usize) {
        self.unacked_payload_bytes -= payload_len;
        self.unacked_packet_bytes -= data_chunk_len(self.use_message_interleaving, payload_len);
        self.unacked_items -= 1;
    }

    /// It walks every item, so it only does something in tests.
    fn assert_is_consistent(&self) {
        #[cfg(test)]
        {
            let outstanding = || self.items.iter().filter(|item| item.is_outstanding());
            let payload_len = |item: &Item| item.data.payload.len();

            assert_eq!(outstanding().count(), self.unacked_items);
            assert_eq!(
                outstanding().map(payload_len).sum::<usize>(),
                self.unacked_payload_bytes
            );
            assert_eq!(
                outstanding()
                    .map(|item| data_chunk_len(self.use_message_interleaving, payload_len(item)))
                    .sum::<usize>(),
                self.unacked_packet_bytes
            );
            assert_eq!(
                (self.last_cumulative_tsn_ack + 1..)
                    .zip(&self.items)
                    .filter(|(_, item)| item.lifecycle == Lifecycle::ToBeRetransmitted)
                    .map(|(tsn, _)| tsn)
                    .collect::<BTreeSet<_>>(),
                &self.to_be_retransmitted | &self.to_be_fast_retransmitted
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::sctp::packet::chunk::DATA_HEADER_LEN;
    use AckState::{Acked, Nacked, Unacked};

    const NOW_US: i64 = 42_000;
    const PAYLOAD_LEN: usize = 1;
    const CHUNK_LEN: usize = DATA_HEADER_LEN + 4;

    /// Messages in the send queue that still have fragments, and those that were discarded.
    #[derive(Default)]
    struct TestSendQueue {
        partially_sent: Vec<(u16, u32)>,
        discarded: Vec<(u16, u32)>,
    }

    struct Test {
        outstanding: OutstandingData,
        queue: TestSendQueue,
    }

    /// State of the chunks in a compact way: in flight, nacked, to be retransmitted, acked and
    /// abandoned.
    fn state(item: &Item) -> char {
        match (item.lifecycle, item.ack_state) {
            (Lifecycle::Abandoned, _) => 'X',
            (Lifecycle::ToBeRetransmitted, _) => 'R',
            (Lifecycle::Active, Acked) => 'A',
            (Lifecycle::Active, Nacked) => 'N',
            (Lifecycle::Active, Unacked) => 'F',
        }
    }

    impl Test {
        fn new() -> Self {
            Self::with_interleaving(false)
        }

        fn with_interleaving(use_message_interleaving: bool) -> Self {
            Self {
                outstanding: OutstandingData::new(use_message_interleaving, 9),
                queue: TestSendQueue::default(),
            }
        }

        fn call<T>(&mut self, f: impl FnOnce(&mut OutstandingData, DiscardFn<'_>) -> T) -> T {
            let queue = &mut self.queue;

            f(&mut self.outstanding, &mut |stream_id, message_id| {
                queue.discarded.push((stream_id, message_id));

                let previous_len = queue.partially_sent.len();

                queue
                    .partially_sent
                    .retain(|message| *message != (stream_id, message_id));

                queue.partially_sent.len() < previous_len
            })
        }

        /// Inserts one fragment. Flags are `B` and `E` as in the chunk, and `U` for unordered.
        fn insert(&mut self, flags: &str, options: ItemOptions) -> Option<i64> {
            self.insert_data(
                UserData {
                    stream_id: 1,
                    payload: vec![0; PAYLOAD_LEN],
                    is_beginning: flags.contains('B'),
                    is_end: flags.contains('E'),
                    is_unordered: flags.contains('U'),
                    ..Default::default()
                },
                options,
            )
        }

        fn insert_data(&mut self, data: UserData, options: ItemOptions) -> Option<i64> {
            self.call(|outstanding, discard| outstanding.insert(data, options, NOW_US, discard))
        }

        fn insert_many(&mut self, count: usize, options: ItemOptions) {
            for _ in 0..count {
                self.insert("BE", options);
            }
        }

        fn sack_at(
            &mut self,
            now_us: i64,
            cumulative_tsn_ack: i64,
            blocks: &[(u16, u16)],
            is_in_fast_recovery: bool,
        ) -> AckInfo {
            let blocks = blocks
                .iter()
                .map(|&(start, end)| GapAckBlock { start, end })
                .collect::<Vec<_>>();

            self.call(|outstanding, discard| {
                outstanding.handle_sack(
                    now_us,
                    cumulative_tsn_ack,
                    &blocks,
                    is_in_fast_recovery,
                    discard,
                )
            })
        }

        fn sack(&mut self, cumulative_tsn_ack: i64, blocks: &[(u16, u16)]) -> AckInfo {
            self.sack_at(NOW_US, cumulative_tsn_ack, blocks, false)
        }

        fn retransmit(&mut self, now_us: i64, fast: bool, max_len: usize) -> Vec<u32> {
            self.call(|outstanding, discard| {
                if fast {
                    outstanding.take_chunks_to_be_fast_retransmitted(now_us, max_len, discard)
                } else {
                    outstanding.take_chunks_to_be_retransmitted(now_us, max_len, discard)
                }
            })
            .into_iter()
            .map(|(tsn, _)| tsn)
            .collect()
        }

        fn states(&self) -> String {
            self.outstanding.items.iter().map(state).collect()
        }
    }

    fn rtx_limit(max_retransmissions: u16) -> ItemOptions {
        ItemOptions {
            max_retransmissions: Some(max_retransmissions),
            ..Default::default()
        }
    }

    fn expires_at(expires_at_us: i64) -> ItemOptions {
        ItemOptions {
            expires_at_us: Some(expires_at_us),
            ..Default::default()
        }
    }

    #[test]
    fn insert_and_ack() {
        let mut test = Test::new();

        assert!(test.outstanding.is_empty());
        assert_eq!(test.outstanding.next_tsn(), 10);
        assert!(!test.outstanding.should_send_forward_tsn());

        assert_eq!(test.insert("BE", ItemOptions::default()), Some(10));
        assert_eq!(test.outstanding.unacked_packet_bytes(), CHUNK_LEN);
        assert_eq!(test.outstanding.unacked_payload_bytes(), PAYLOAD_LEN);
        assert_eq!(test.outstanding.unacked_items(), 1);
        assert_eq!(test.outstanding.highest_outstanding_tsn(), 10);
        assert_eq!(test.states(), "F");

        // Acking the previous one does nothing.
        assert_eq!(test.sack(9, &[]).bytes_acked, 0);
        assert_eq!(test.states(), "F");

        let ack_info = test.sack(10, &[]);

        assert_eq!(ack_info.bytes_acked, CHUNK_LEN);
        assert_eq!(ack_info.highest_tsn_acked, 10);
        assert!(!ack_info.has_packet_loss);
        assert_eq!(test.outstanding.unacked_packet_bytes(), 0);
        assert_eq!(test.outstanding.last_cumulative_tsn_ack(), 10);
        assert_eq!(test.outstanding.next_tsn(), 11);
        assert!(test.outstanding.is_empty());
    }

    #[test]
    fn gap_ack_blocks() {
        let mut test = Test::new();

        test.insert_many(2, ItemOptions::default());

        let ack_info = test.sack(9, &[(2, 2)]);

        assert_eq!(ack_info.bytes_acked, CHUNK_LEN);
        assert_eq!(ack_info.highest_tsn_acked, 11);
        assert!(!ack_info.has_packet_loss);
        assert_eq!(test.states(), "NA");
        // The same one again is not a miss indication, so it is never retransmitted.
        for _ in 0..3 {
            assert!(!test.sack(9, &[(2, 2)]).has_packet_loss);
        }
        assert_eq!(test.states(), "NA");

        // Example in RFC 9260 section 3.3.4.
        let mut test = Test::new();

        test.insert_many(8, ItemOptions::default());
        assert_eq!(test.sack(12, &[(2, 3), (5, 5)]).bytes_acked, 6 * CHUNK_LEN);
        assert_eq!(test.states(), "NAANA");

        // Out of bounds.
        let mut test = Test::new();

        test.insert_many(2, ItemOptions::default());
        test.sack(9, &[(4, 60000)]);
        test.sack(9, &[(0, 1), (65535, 65535)]);
        assert_eq!(test.states(), "AF");
    }

    #[test]
    fn three_nacks_result_in_retransmission() {
        let mut test = Test::new();

        test.insert_many(4, ItemOptions::default());

        assert!(!test.sack(9, &[(2, 2)]).has_packet_loss);
        assert!(!test.sack(9, &[(2, 3)]).has_packet_loss);
        assert!(!test.outstanding.has_data_to_be_fast_retransmitted());
        assert!(test.sack(9, &[(2, 4)]).has_packet_loss);
        assert!(test.outstanding.has_data_to_be_fast_retransmitted());
        assert_eq!(test.states(), "RAAA");

        assert_eq!(test.retransmit(NOW_US, true, 1000), [10]);
        assert_eq!(test.retransmit(NOW_US, false, 1000), []);
        assert_eq!(test.states(), "FAAA");
        assert_eq!(test.outstanding.unacked_items(), 1);
    }

    #[test]
    fn three_nacks_result_in_abandoning() {
        let mut test = Test::new();

        for (flags, outgoing_message_id) in [("B", 0), ("", 0), ("E", 0), ("BE", 1)] {
            test.insert(
                flags,
                ItemOptions {
                    outgoing_message_id,
                    ..rtx_limit(0)
                },
            );
        }

        test.sack(9, &[(2, 2)]);
        test.sack(9, &[(2, 3)]);
        assert!(test.sack(9, &[(2, 4)]).has_packet_loss);
        assert!(!test.outstanding.has_data_to_be_fast_retransmitted());
        // The last one is another message.
        assert_eq!(test.states(), "XXXA");
        assert_eq!(test.outstanding.next_tsn(), 14);
        assert!(test.outstanding.should_send_forward_tsn());

        // There is a placeholder if there were fragments in the send queue.
        let mut test = Test::new();

        test.queue.partially_sent.push((1, 0));
        for flags in ["B", "", "", ""] {
            test.insert(flags, rtx_limit(0));
        }
        for block in [(2, 2), (2, 3), (2, 4)] {
            test.sack(9, &[block]);
        }
        assert_eq!(test.states(), "XXXXX");
        assert_eq!(test.outstanding.next_tsn(), 15);
        assert_eq!(test.outstanding.unacked_items(), 0);
        assert_eq!(
            test.outstanding
                .create_forward_tsn(usize::MAX)
                .new_cumulative_tsn,
            14
        );
    }

    #[test]
    fn must_retransmit_before_being_nacked_again() {
        let mut test = Test::new();

        test.insert_many(10, rtx_limit(1));

        for end in 2..=4 {
            test.sack(9, &[(2, end)]);
        }
        assert_eq!(test.states(), "RAAAFFFFFF");

        // Not retransmitted yet, so these SACKs do not matter.
        for end in 5..=7 {
            assert!(!test.sack(9, &[(2, end)]).has_packet_loss);
        }
        assert_eq!(test.states(), "RAAAAAAFFF");

        assert_eq!(test.retransmit(NOW_US, true, 1000), [10]);

        // These SACKs do not ack anything sent after the retransmission.
        for end in 8..=10 {
            assert!(!test.sack(9, &[(2, end)]).has_packet_loss);
        }
        assert_eq!(test.states(), "FAAAAAAAAA");

        // But those do.
        test.insert_many(3, rtx_limit(1));
        assert!(!test.sack(9, &[(2, 11)]).has_packet_loss);
        assert!(!test.sack(9, &[(2, 12)]).has_packet_loss);
        assert!(test.sack(9, &[(2, 13)]).has_packet_loss);
        assert!(test.states().starts_with('X'));
    }

    #[test]
    fn lifecycle_ids() {
        let with_id = |lifecycle_id, max_retransmissions, outgoing_message_id| ItemOptions {
            lifecycle_id: Some(lifecycle_id),
            max_retransmissions,
            outgoing_message_id,
            expires_at_us: None,
        };
        let mut test = Test::new();

        test.insert("BE", with_id(42, None, 1));
        test.insert("BE", ItemOptions::default());
        test.insert("BE", with_id(44, None, 3));

        assert_eq!(test.sack(11, &[]).acked_lifecycle_ids, [42]);

        // Those acked by gap ack blocks have to wait.
        test.insert("BE", with_id(45, None, 4));
        assert_eq!(test.sack(11, &[(2, 2)]).acked_lifecycle_ids, []);
        assert_eq!(test.sack(13, &[]).acked_lifecycle_ids, [44, 45]);

        // Abandoned when the T3-rtx timer expires.
        test.insert("B", rtx_limit(0));
        test.insert("E", with_id(46, Some(0), 0));
        test.call(|outstanding, discard| outstanding.nack_all(NOW_US, discard));
        assert_eq!(test.states(), "XX");

        let ack_info = test.sack(15, &[]);

        assert_eq!(ack_info.acked_lifecycle_ids, []);
        assert_eq!(ack_info.abandoned_lifecycle_ids, [46]);
    }

    #[test]
    fn forward_tsn() {
        let ordered = |stream_id, ssn, mid| UserData {
            stream_id,
            ssn,
            mid,
            payload: vec![0],
            is_beginning: true,
            is_end: true,
            ..Default::default()
        };

        for use_message_interleaving in [false, true] {
            let mut test = Test::with_interleaving(use_message_interleaving);

            // Sequence numbers wrap around.
            test.insert_data(ordered(1, 65535, u32::MAX), rtx_limit(0));
            test.insert_data(ordered(1, 0, 0), rtx_limit(0));
            test.insert_data(ordered(2, 7, 8), rtx_limit(0));
            test.insert_data(
                UserData {
                    is_unordered: true,
                    ..ordered(1, 0, 9)
                },
                rtx_limit(0),
            );
            test.outstanding.begin_reset_streams();
            test.insert_data(ordered(1, 0, 0), rtx_limit(0));
            test.call(|outstanding, discard| outstanding.nack_all(NOW_US, discard));
            assert_eq!(test.states(), "XXXXX");

            let skipped = |unordered, stream_id, ssn, mid| {
                if use_message_interleaving {
                    SkippedStream {
                        unordered,
                        stream_id,
                        mid,
                        ssn: 0,
                    }
                } else {
                    SkippedStream {
                        stream_id,
                        ssn,
                        ..Default::default()
                    }
                }
            };
            let mut skipped_streams = vec![skipped(false, 1, 0, 0), skipped(false, 2, 7, 8)];

            if use_message_interleaving {
                skipped_streams.push(skipped(true, 1, 0, 9));
            }

            // It does not go beyond the stream reset.
            assert_eq!(
                test.outstanding.create_forward_tsn(usize::MAX),
                ForwardTsnChunk {
                    new_cumulative_tsn: 13,
                    skipped_streams,
                }
            );

            test.sack(13, &[]);
            assert_eq!(
                test.outstanding.create_forward_tsn(usize::MAX),
                ForwardTsnChunk {
                    new_cumulative_tsn: 14,
                    skipped_streams: vec![skipped(false, 1, 0, 0)],
                }
            );
        }
    }

    #[test]
    fn rtt_measurement() {
        let mut test = Test::new();

        test.insert_many(2, ItemOptions::default());
        assert_eq!(test.outstanding.measure_rtt_us(NOW_US + 123, 10), Some(123));
        assert_eq!(test.outstanding.measure_rtt_us(NOW_US, 9), None);
        assert_eq!(test.outstanding.measure_rtt_us(NOW_US, 12), None);

        test.call(|outstanding, discard| outstanding.nack_all(NOW_US, discard));
        test.retransmit(NOW_US, false, 1000);
        assert_eq!(test.outstanding.measure_rtt_us(NOW_US, 10), None);
    }

    #[test]
    fn fast_recovery_counts_all_missing_chunks_when_the_cumulative_ack_advances() {
        for (is_in_fast_recovery, expected) in [(false, "NAF"), (true, "RAF")] {
            let mut test = Test::new();

            test.insert_many(5, ItemOptions::default());
            test.sack(9, &[(4, 4)]);
            assert_eq!(test.states(), "NNNAF");
            // They only newly acknowledge the first chunk, but that is enough if in fast recovery.
            test.sack_at(NOW_US, 10, &[(3, 3)], is_in_fast_recovery);
            test.sack_at(NOW_US, 11, &[(2, 2)], is_in_fast_recovery);
            assert_eq!(test.states(), expected);
        }
    }

    #[test]
    fn expiration() {
        // Expired before being sent for first time.
        let mut test = Test::new();

        assert_eq!(test.insert("BE", expires_at(NOW_US + 1)), Some(10));
        test.queue.partially_sent.push((1, 1));
        assert_eq!(
            test.insert(
                "B",
                ItemOptions {
                    outgoing_message_id: 1,
                    ..expires_at(NOW_US)
                }
            ),
            None
        );
        assert_eq!(test.states(), "FXX");

        // Chunks in flight do not expire.
        let expire = |test: &mut Test, now_us| {
            test.call(|outstanding, discard| {
                outstanding.expire_outstanding_chunks(now_us, discard);
            });
        };

        expire(&mut test, NOW_US + 1);
        assert_eq!(test.states(), "FXX");
        test.insert(
            "BE",
            ItemOptions {
                outgoing_message_id: 2,
                ..Default::default()
            },
        );
        test.sack(9, &[(4, 4)]);
        expire(&mut test, NOW_US);
        assert_eq!(test.states(), "NXXA");
        expire(&mut test, NOW_US + 1);
        assert_eq!(test.states(), "XXXA");

        // When nacked by the T3-rtx timer.
        let mut test = Test::new();

        test.insert("BE", expires_at(NOW_US + 1));
        test.call(|outstanding, discard| outstanding.nack_all(NOW_US + 1, discard));
        assert_eq!(test.states(), "X");
    }

    #[test]
    fn expiration_before_retransmitting() {
        let mut test = Test::new();
        let expiring = |outgoing_message_id| ItemOptions {
            outgoing_message_id,
            ..expires_at(NOW_US + 1)
        };

        test.insert("BE", ItemOptions::default());
        test.insert("BE", expiring(1));
        test.insert("B", expiring(2));
        test.queue.partially_sent.push((1, 2));
        test.call(|outstanding, discard| outstanding.nack_all(NOW_US, discard));
        assert_eq!(test.states(), "RRR");

        // The one that does not expire goes first, and there is no room for the others.
        assert_eq!(test.retransmit(NOW_US, false, CHUNK_LEN), [10]);
        assert_eq!(test.states(), "FRR");
        assert_eq!(test.retransmit(NOW_US + 1, false, 1000), []);
        // There is a placeholder for the second message.
        assert_eq!(test.states(), "FXXX");
        assert_eq!(test.queue.discarded, [(1, 1), (1, 2)]);
    }

    #[test]
    fn fast_retransmissions_that_do_not_fit() {
        let mut test = Test::new();

        test.insert_many(6, ItemOptions::default());
        for end in 4..=6 {
            test.sack(9, &[(4, end)]);
        }
        assert_eq!(test.states(), "RRRAAA");

        assert_eq!(test.retransmit(NOW_US, true, 2 * CHUNK_LEN + 3), [10, 11]);
        assert!(!test.outstanding.has_data_to_be_fast_retransmitted());
        assert_eq!(test.retransmit(NOW_US, false, CHUNK_LEN - 1), []);
        assert_eq!(test.retransmit(NOW_US, false, CHUNK_LEN), [12]);
        assert_eq!(test.states(), "FFFAAA");
    }

    #[test]
    fn sacks_predating_a_retransmission_are_not_miss_indications() {
        let mut test = Test::new();
        let has_packet_loss = |test: &mut Test, end, is_in_fast_recovery| {
            test.sack_at(NOW_US, 9, &[(2, end)], is_in_fast_recovery)
                .has_packet_loss
        };

        test.insert_many(21, ItemOptions::default());
        assert!(!has_packet_loss(&mut test, 2, false));
        assert!(!has_packet_loss(&mut test, 3, false));
        assert!(has_packet_loss(&mut test, 4, false));
        assert_eq!(test.retransmit(NOW_US, true, 1000), [10]);

        // They may have been generated before the peer got the retransmission.
        for end in 5..=21 {
            assert!(!has_packet_loss(&mut test, end, true), "{end}");
            assert!(!test.outstanding.has_data_to_be_fast_retransmitted());
        }

        test.insert_many(3, ItemOptions::default());
        assert!(!has_packet_loss(&mut test, 22, true));
        assert!(!has_packet_loss(&mut test, 23, true));
        assert!(has_packet_loss(&mut test, 24, true));
        assert_eq!(test.retransmit(NOW_US, true, 1000), [10]);
    }

    #[test]
    fn several_gaps_in_fast_recovery() {
        let mut test = Test::new();

        test.insert_many(7, ItemOptions::default());
        test.sack_at(NOW_US, 10, &[(2, 2), (4, 4), (6, 6)], false);
        test.sack_at(NOW_US, 11, &[(1, 1), (3, 3), (5, 5)], true);
        test.sack_at(NOW_US, 12, &[(2, 2), (4, 4)], true);
        assert_eq!(test.states(), "RARA");
    }

    #[test]
    fn sacks_out_of_bounds() {
        let mut test = Test::new();

        test.insert_many(5, ItemOptions::default());
        test.sack(10, &[(1, 40000)]);
        assert_eq!(test.states(), "AAAA");

        let mut test = Test::new();

        test.insert_many(7, ItemOptions::default());
        test.sack(10, &[(2, 2), (4, 4), (6, 6)]);
        assert_eq!(test.outstanding.unacked_items(), 3);
        test.sack_at(NOW_US, 11, &[(1, 1), (1000, 60000)], true);
        assert_eq!(test.outstanding.unacked_items(), 2);
    }

    #[test]
    fn abandoned_lifecycle_ids_have_to_wait_for_the_cumulative_ack() {
        // Lost because of 3 nacks or because of the T3-rtx timer.
        for sacks in [&[2, 3, 4][..], &[4]] {
            let mut test = Test::new();

            for flags in ["B", "", "", "E"] {
                test.insert(
                    flags,
                    ItemOptions {
                        lifecycle_id: flags.contains('E').then_some(42),
                        ..rtx_limit(0)
                    },
                );
            }
            for end in sacks {
                assert_eq!(test.sack(9, &[(2, *end)]).abandoned_lifecycle_ids, []);
            }
            if sacks.len() == 1 {
                assert_eq!(test.states(), "NAAA");
                test.call(|outstanding, discard| outstanding.nack_all(NOW_US, discard));
            }

            assert_eq!(test.states(), "XXXX");
            assert_eq!(test.queue.discarded, [(1, 0)]);
            assert!(test.outstanding.should_send_forward_tsn());
            assert_eq!(
                test.outstanding
                    .create_forward_tsn(usize::MAX)
                    .new_cumulative_tsn,
                13
            );

            let ack_info = test.sack(13, &[]);

            assert!(!ack_info.has_packet_loss);
            assert_eq!(ack_info.abandoned_lifecycle_ids, [42]);
        }
    }

    #[test]
    fn forward_tsn_until_next_stream_reset() {
        let mut test = Test::new();

        // Stream and SSN of the messages between each stream reset. The last one is reliable.
        for (index, (stream_id, ssn)) in (0_u16..).zip([
            (1, 42),
            (1, 43),
            (1, 44),
            (2, 45),
            (2, 46),
            (3, 47),
            (3, 48),
        ]) {
            if index == 3 || index == 5 {
                test.outstanding.begin_reset_streams();
            }

            test.insert_data(
                UserData {
                    stream_id,
                    ssn,
                    payload: vec![0],
                    is_beginning: true,
                    is_end: true,
                    ..Default::default()
                },
                ItemOptions {
                    outgoing_message_id: index.into(),
                    max_retransmissions: (index < 6).then_some(0),
                    ..Default::default()
                },
            );
        }

        assert!(!test.outstanding.should_send_forward_tsn());
        test.sack(11, &[]);
        test.call(|outstanding, discard| outstanding.nack_all(NOW_US, discard));
        assert_eq!(test.states(), "XXXXR");
        assert_eq!(test.queue.discarded, [(1, 2), (2, 3), (2, 4), (3, 5)]);

        for (cumulative_tsn_ack, new_cumulative_tsn, stream_id, ssn) in [
            (11, 12, 1, 44),
            (12, 14, 2, 46),
            (13, 14, 2, 46),
            (14, 15, 3, 47),
        ] {
            test.sack(cumulative_tsn_ack, &[]);
            assert!(test.outstanding.should_send_forward_tsn());
            assert_eq!(
                test.outstanding.create_forward_tsn(usize::MAX),
                ForwardTsnChunk {
                    new_cumulative_tsn,
                    skipped_streams: vec![SkippedStream {
                        stream_id,
                        ssn,
                        ..Default::default()
                    }],
                }
            );
        }

        test.sack(15, &[]);
        assert!(!test.outstanding.should_send_forward_tsn());
    }

    #[test]
    fn expiration_behind_other_chunks() {
        const EXPIRES_AT_US: i64 = NOW_US + 50_000;

        // The first message is reliable, and the second one has two fragments.
        let new = || {
            let mut test = Test::new();
            let expiring = ItemOptions {
                outgoing_message_id: 2,
                ..expires_at(EXPIRES_AT_US)
            };

            test.insert("BE", ItemOptions::default());
            test.insert("B", expiring);
            test.insert("E", expiring);

            test
        };
        let mut test = new();

        test.call(|outstanding, discard| {
            outstanding.nack_all(NOW_US, discard);
        });
        test.call(|outstanding, discard| {
            outstanding.expire_outstanding_chunks(EXPIRES_AT_US, discard);
        });
        // A FORWARD-TSN could not go beyond the first one, so do not bother.
        assert_eq!(test.states(), "RRR");
        // But they are not retransmitted.
        assert_eq!(test.retransmit(EXPIRES_AT_US, false, 1000), [10]);
        assert_eq!(test.queue.discarded, [(1, 2)]);
        assert_eq!(test.states(), "FXX");
        assert!(!test.outstanding.should_send_forward_tsn());
        test.sack(10, &[]);
        assert!(test.outstanding.should_send_forward_tsn());
        assert_eq!(
            test.outstanding
                .create_forward_tsn(usize::MAX)
                .new_cumulative_tsn,
            12
        );

        // Before the expiration.
        let mut test = new();

        test.call(|outstanding, discard| outstanding.nack_all(NOW_US, discard));
        assert_eq!(
            test.retransmit(EXPIRES_AT_US - 1000, false, 1000),
            [10, 11, 12]
        );

        // Expired when nacked.
        let mut test = new();

        test.call(|outstanding, discard| outstanding.nack_all(EXPIRES_AT_US, discard));
        assert_eq!(test.states(), "RXX");
        assert_eq!(test.queue.discarded, [(1, 2)]);
    }

    #[test]
    fn expiration_of_fast_retransmissions() {
        const EXPIRES_AT_US: i64 = NOW_US + 50_000;

        for (last_sack_us, max_len, expected) in [
            (EXPIRES_AT_US, 1000, "RXAAA"),
            (NOW_US + 30_000, CHUNK_LEN, "RRAAA"),
        ] {
            let mut test = Test::new();

            for index in 0..5 {
                test.insert(
                    "BE",
                    ItemOptions {
                        outgoing_message_id: index,
                        expires_at_us: (index == 1).then_some(EXPIRES_AT_US),
                        ..Default::default()
                    },
                );
            }

            test.sack_at(NOW_US + 10_000, 9, &[(3, 3)], false);
            test.sack_at(NOW_US + 20_000, 9, &[(3, 4)], false);
            test.sack_at(last_sack_us, 9, &[(3, 5)], false);
            assert_eq!(test.states(), expected);
            assert_eq!(test.retransmit(last_sack_us, true, max_len), [10]);
            assert_eq!(test.retransmit(EXPIRES_AT_US, false, 1000), []);
            assert_eq!(test.queue.discarded, [(1, 1)]);
            assert_eq!(test.states(), "FXAAA");
        }
    }

    #[test]
    fn expired_chunks_do_not_take_room() {
        let mut test = Test::new();

        test.insert("BE", expires_at(NOW_US + 1));
        test.insert(
            "BE",
            ItemOptions {
                outgoing_message_id: 1,
                ..Default::default()
            },
        );
        test.call(|outstanding, discard| outstanding.nack_all(NOW_US, discard));
        assert_eq!(test.retransmit(NOW_US + 1, false, CHUNK_LEN), [11]);
        assert_eq!(test.states(), "XF");
    }
}
