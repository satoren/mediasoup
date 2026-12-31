//! Keeps track of the TSNs received and decides when to send SACKs.
//!
//! If there is no packet loss, a SACK is sent for every second packet or after a short delay.
//! Otherwise it is sent for every packet.

use crate::rtc::sctp::options::SctpOptions;
use crate::rtc::sctp::packet::chunk::{GapAckBlock, SackChunk};
use crate::rtc::sctp::timer::BackoffTimer;
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::cmp::min;
use std::collections::BTreeSet;
use std::mem;

const MAX_DUPLICATE_TSNS_REPORTED: usize = 20;
const MAX_GAP_ACK_BLOCKS_REPORTED: usize = 20;
/// Data whose TSN is farther than this from the last cumulative acked one is dropped. It cannot be
/// higher, as gap ack blocks have 16 bits.
const MAX_ACCEPTED_OUTSTANDING_FRAGMENTS: u64 = 65535;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckState {
    /// There is nothing to acknowledge.
    Idle,
    /// Data was received in the packet being processed.
    BecomingDelayed,
    /// The delayed ack timer is running. The SACK is sent when it expires, or before if there is
    /// data to send or if more data is received.
    Delayed,
    /// The SACK must be sent after processing the current packet.
    Immediate,
}

/// Inclusive ranges of TSNs. They are sorted, and neither overlap nor are adjacent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TsnBlocks(Vec<(i64, i64)>);

impl TsnBlocks {
    /// Returns `false` if it was already in some block.
    fn add(&mut self, tsn: i64) -> bool {
        let blocks = &mut self.0;
        // First block that contains the TSN, or that can be expanded with it, or that is higher.
        let index = blocks.partition_point(|(_, last)| last + 1 < tsn);

        let Some(&(first, last)) = blocks.get(index) else {
            blocks.push((tsn, tsn));

            return true;
        };

        if (first..=last).contains(&tsn) {
            return false;
        }

        if last + 1 == tsn {
            match blocks.get(index + 1) {
                // It fills the gap between both blocks.
                Some(&(next_first, next_last)) if next_first == tsn + 1 => {
                    blocks[index].1 = next_last;
                    blocks.remove(index + 1);
                }
                _ => blocks[index].1 = tsn,
            }
        } else if first == tsn + 1 {
            blocks[index].0 = tsn;
        } else {
            blocks.insert(index, (tsn, tsn));
        }

        true
    }

    /// Removes everything up to the given TSN, included.
    fn erase_to(&mut self, tsn: i64) {
        self.0.retain(|(_, last)| *last > tsn);

        if let Some((first, _)) = self.0.first_mut().filter(|(first, _)| *first <= tsn) {
            *first = tsn + 1;
        }
    }

    /// If the first block goes right after the given TSN removes it and returns its last TSN.
    fn pop_contiguous(&mut self, tsn: i64) -> Option<i64> {
        self.0
            .first()
            .filter(|(first, _)| *first == tsn + 1)
            .map(|(_, last)| *last)
            .inspect(|_| {
                self.0.remove(0);
            })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DataTracker {
    pub(crate) delayed_ack_timer: BackoffTimer,
    has_seen_packet: bool,
    ack_state: AckState,
    tsn_unwrapper: Unwrapper<u32>,
    /// Everything up to this TSN was received.
    last_cumulative_acked_tsn: i64,
    /// TSNs received beyond the previous one.
    additional_tsn_blocks: TsnBlocks,
    duplicate_tsns: BTreeSet<u32>,
}

impl DataTracker {
    pub(crate) fn new(options: &SctpOptions, remote_initial_tsn: u32) -> Self {
        let mut tsn_unwrapper = Unwrapper::<u32>::default();
        let last_cumulative_acked_tsn = tsn_unwrapper.unwrap(remote_initial_tsn.wrapping_sub(1));

        Self {
            delayed_ack_timer: BackoffTimer::exponential(
                options.delayed_ack_max_timeout_us,
                None,
                Some(0),
            ),
            has_seen_packet: false,
            ack_state: AckState::Idle,
            tsn_unwrapper,
            last_cumulative_acked_tsn,
            additional_tsn_blocks: TsnBlocks::default(),
            duplicate_tsns: BTreeSet::new(),
        }
    }

    /// If not valid, the data must be dropped as if it was lost. Old TSNs are valid, since they
    /// are reported as duplicates.
    pub(crate) fn is_tsn_valid(&self, tsn: u32) -> bool {
        self.tsn_unwrapper
            .peek_unwrap(tsn)
            .abs_diff(self.last_cumulative_acked_tsn)
            <= MAX_ACCEPTED_OUTSTANDING_FRAGMENTS
    }

    /// Must be called for every received data chunk with a valid TSN. Returns `false` if it is
    /// duplicated.
    pub(crate) fn observe(&mut self, now_us: i64, tsn: u32, immediate_ack: bool) -> bool {
        let unwrapped_tsn = self.tsn_unwrapper.unwrap(tsn);
        let is_new = if unwrapped_tsn <= self.last_cumulative_acked_tsn {
            // RFC 9260 section 6.2: "When a packet arrives with duplicate DATA chunk(s) and with no
            // new DATA chunk(s), the endpoint MUST immediately send a SACK with no delay."
            self.set_ack_state(now_us, AckState::Immediate);

            false
        } else if unwrapped_tsn == self.last_cumulative_acked_tsn + 1 {
            self.advance_cumulative_acked_tsn(unwrapped_tsn);

            true
        } else {
            self.additional_tsn_blocks.add(unwrapped_tsn)
        };

        if !is_new && self.duplicate_tsns.len() < MAX_DUPLICATE_TSNS_REPORTED {
            self.duplicate_tsns.insert(tsn);
        }

        // Send it without delay if there is packet loss (RFC 9260 section 6.7), if the sender asks
        // for it (RFC 7053 section 5.2) and for the first DATA chunk (RFC 9260 section 5.1).
        if !self.additional_tsn_blocks.0.is_empty() || immediate_ack || !self.has_seen_packet {
            self.has_seen_packet = true;
            self.set_ack_state(now_us, AckState::Immediate);
        }

        self.observe_ack_eliciting_chunk(now_us);

        is_new
    }

    /// Acknowledge at least every second packet with data (RFC 9260 section 6.2).
    fn observe_ack_eliciting_chunk(&mut self, now_us: i64) {
        match self.ack_state {
            AckState::Idle => self.set_ack_state(now_us, AckState::BecomingDelayed),
            AckState::Delayed => self.set_ack_state(now_us, AckState::Immediate),
            AckState::BecomingDelayed | AckState::Immediate => (),
        }
    }

    fn advance_cumulative_acked_tsn(&mut self, tsn: i64) {
        self.last_cumulative_acked_tsn = self
            .additional_tsn_blocks
            .pop_contiguous(tsn)
            .unwrap_or(tsn);
    }

    /// Must be called after processing each packet.
    pub(crate) fn observe_packet_end(&mut self, now_us: i64) {
        if self.ack_state == AckState::BecomingDelayed {
            self.set_ack_state(now_us, AckState::Delayed);
        }
    }

    /// The peer wants to forget the data up to the given TSN. Returns whether it had any effect.
    pub(crate) fn handle_forward_tsn(&mut self, now_us: i64, new_cumulative_tsn: u32) -> bool {
        let tsn = self.tsn_unwrapper.unwrap(new_cumulative_tsn);

        if tsn <= self.last_cumulative_acked_tsn {
            // The previous SACK was probably lost (RFC 3758 section 3.6).
            self.set_ack_state(now_us, AckState::Immediate);

            return false;
        }

        self.additional_tsn_blocks.erase_to(tsn);
        self.advance_cumulative_acked_tsn(tsn);
        self.observe_ack_eliciting_chunk(now_us);

        true
    }

    /// Whether a SACK must be sent. If it returns `true` it assumes that the SACK is sent.
    ///
    /// If there is a delayed ack it returns `also_if_delayed`.
    #[must_use]
    pub(crate) fn should_send_ack(&mut self, now_us: i64, also_if_delayed: bool) -> bool {
        let should_send = match self.ack_state {
            AckState::Idle => false,
            AckState::Immediate => true,
            AckState::BecomingDelayed | AckState::Delayed => also_if_delayed,
        };

        if should_send {
            self.set_ack_state(now_us, AckState::Idle);
        }

        should_send
    }

    pub(crate) fn force_immediate_sack(&mut self) {
        // NOTE: The delayed ack timer is not stopped, same as dcSCTP does.
        self.ack_state = AckState::Immediate;
    }

    pub(crate) fn will_increase_cumulative_acked_tsn(&self, tsn: u32) -> bool {
        self.tsn_unwrapper.peek_unwrap(tsn) == self.last_cumulative_acked_tsn + 1
    }

    pub(crate) fn last_cumulative_acked_tsn(&self) -> u32 {
        self.last_cumulative_acked_tsn as u32
    }

    pub(crate) fn is_later_than_cumulative_acked_tsn(&self, tsn: u32) -> bool {
        self.tsn_unwrapper.peek_unwrap(tsn) > self.last_cumulative_acked_tsn
    }

    /// Length of the chunk that `create_sack()` would return.
    pub(crate) fn sack_len(&self) -> usize {
        SackChunk::len_for(
            min(
                self.additional_tsn_blocks.0.len(),
                MAX_GAP_ACK_BLOCKS_REPORTED,
            ),
            self.duplicate_tsns.len(),
        )
    }

    /// The SACK must be sent, since the duplicate TSNs in it are not reported again.
    pub(crate) fn create_sack(&mut self, a_rwnd: usize) -> SackChunk {
        // The offsets always fit due to `MAX_ACCEPTED_OUTSTANDING_FRAGMENTS`.
        let offset = |tsn: i64| (tsn - self.last_cumulative_acked_tsn) as u16;

        SackChunk {
            cumulative_tsn_ack: self.last_cumulative_acked_tsn(),
            a_rwnd: u32::try_from(a_rwnd).unwrap_or(u32::MAX),
            gap_ack_blocks: self
                .additional_tsn_blocks
                .0
                .iter()
                .take(MAX_GAP_ACK_BLOCKS_REPORTED)
                .map(|(first, last)| GapAckBlock {
                    start: offset(*first),
                    end: offset(*last),
                })
                .collect(),
            duplicate_tsns: mem::take(&mut self.duplicate_tsns).into_iter().collect(),
        }
    }

    pub(crate) fn handle_delayed_ack_timer_expiry(&mut self, now_us: i64) {
        self.set_ack_state(now_us, AckState::Immediate);
    }

    fn set_ack_state(&mut self, now_us: i64, ack_state: AckState) {
        if ack_state == self.ack_state {
            return;
        }

        if self.ack_state == AckState::Delayed {
            self.delayed_ack_timer.stop();
        } else if ack_state == AckState::Delayed {
            self.delayed_ack_timer.start(now_us);
        }

        self.ack_state = ack_state;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A_RWND: usize = 10000;
    const INITIAL_TSN: u32 = 11;

    fn new() -> DataTracker {
        DataTracker::new(&SctpOptions::default(), INITIAL_TSN)
    }

    fn observe(tracker: &mut DataTracker, tsns: &[u32]) {
        for tsn in tsns {
            tracker.observe(0, *tsn, false);
        }
    }

    /// Cumulative TSN ack, gap ack blocks and duplicate TSNs of the SACK.
    fn sack(tracker: &mut DataTracker) -> (u32, Vec<(u16, u16)>, Vec<u32>) {
        let len = tracker.sack_len();
        let sack = tracker.create_sack(A_RWND);

        assert_eq!(sack.a_rwnd, A_RWND as u32);
        assert_eq!(
            len,
            SackChunk::len_for(sack.gap_ack_blocks.len(), sack.duplicate_tsns.len())
        );

        (
            sack.cumulative_tsn_ack,
            sack.gap_ack_blocks
                .iter()
                .map(|block| (block.start, block.end))
                .collect(),
            sack.duplicate_tsns,
        )
    }

    #[test]
    fn sacks_of_received_tsns() {
        for (tsns, cumulative_tsn_ack, blocks, duplicates) in [
            (&[][..], 10, &[][..], &[][..]),
            (&[11], 11, &[], &[]),
            (&[11, 12, 13], 13, &[], &[]),
            (&[12, 13, 14, 11], 14, &[], &[]),
            (&[12], 10, &[(2, 2)], &[]),
            // RFC 9260 section 3.3.4.
            (&[11, 12, 14, 15, 17], 12, &[(2, 3), (5, 5)], &[]),
            // Duplicates.
            (&[11, 11], 11, &[], &[11]),
            (
                &[11, 12, 13, 14, 11, 12, 13, 14],
                14,
                &[],
                &[11, 12, 13, 14],
            ),
            (&[11, 13, 14, 13, 13], 11, &[(2, 3)], &[13]),
        ] {
            let mut tracker = new();

            observe(&mut tracker, tsns);
            assert_eq!(
                sack(&mut tracker),
                (cumulative_tsn_ack, blocks.to_vec(), duplicates.to_vec()),
                "{tsns:?}"
            );
            // Duplicates are only reported once.
            assert_eq!(sack(&mut tracker).2, []);
        }
    }

    #[test]
    fn reported_items_are_limited() {
        let mut tracker = new();
        let tsns = (11..=50).chain(11..=50).collect::<Vec<_>>();

        observe(&mut tracker, &tsns);
        assert_eq!(sack(&mut tracker).2, (11..=30).collect::<Vec<_>>());

        let tsns = (52..=200).step_by(2).collect::<Vec<_>>();

        observe(&mut tracker, &tsns);
        assert_eq!(sack(&mut tracker).1.len(), MAX_GAP_ACK_BLOCKS_REPORTED);
    }

    #[test]
    fn forward_tsn() {
        for (tsns, forward_tsn, cumulative_tsn_ack, blocks) in [
            (&[11, 12, 13, 15][..], 13, 13, &[(2, 2)][..]),
            (&[11, 12, 13, 15], 14, 15, &[]),
            // Example in RFC 3758: 102 is received and 101 and 103 are not.
            (&[12, 14, 15, 17], 13, 15, &[(2, 2)]),
            // It truncates a block.
            (&[13, 14, 15, 17], 14, 15, &[(2, 2)]),
            // Beyond everything.
            (&[13, 14, 15, 17], 30, 30, &[]),
            (&[], 11, 11, &[]),
        ] {
            let mut tracker = new();

            observe(&mut tracker, tsns);
            tracker.handle_forward_tsn(0, forward_tsn);
            assert_eq!(
                sack(&mut tracker),
                (cumulative_tsn_ack, blocks.to_vec(), vec![]),
                "{tsns:?} {forward_tsn}"
            );
            // Data up to it is not accepted anymore.
            assert!(!tracker.observe(0, forward_tsn, false));
            assert!(!tracker.handle_forward_tsn(0, forward_tsn));
        }
    }

    #[test]
    fn accepted_tsns() {
        let mut tracker = new();

        for (tsn, is_valid) in [
            (10, true),
            (11, true),
            (1, true),
            (10 + 65535, true),
            (10 + 65536, false),
            (0x8000_000A, false),
            (10_u32.wrapping_sub(65535), true),
            (10_u32.wrapping_sub(65536), false),
        ] {
            assert_eq!(tracker.is_tsn_valid(tsn), is_valid, "{tsn}");
        }

        observe(&mut tracker, &[10 + 65535]);
        assert_eq!(sack(&mut tracker).1, [(65535, 65535)]);
        assert!(tracker.will_increase_cumulative_acked_tsn(11));
        assert!(!tracker.will_increase_cumulative_acked_tsn(12));
        assert!(!tracker.will_increase_cumulative_acked_tsn(10));
        assert!(tracker.is_later_than_cumulative_acked_tsn(11));
        assert!(!tracker.is_later_than_cumulative_acked_tsn(10));

        // The initial TSN can be 0.
        let mut tracker = DataTracker::new(&SctpOptions::default(), 0);

        assert_eq!(tracker.last_cumulative_acked_tsn(), u32::MAX);
        observe(&mut tracker, &[0, 1]);
        assert_eq!(tracker.last_cumulative_acked_tsn(), 1);
    }

    /// Receives a packet with a chunk and tells whether a SACK is sent.
    fn receive(tracker: &mut DataTracker, tsn: u32) -> bool {
        observe(tracker, &[tsn]);
        tracker.observe_packet_end(0);
        tracker.should_send_ack(0, false)
    }

    #[test]
    fn when_to_send_sacks() {
        let mut tracker = new();

        // For the first one, then for every second one.
        assert!(receive(&mut tracker, 11));
        for tsn in [12, 14, 16] {
            assert!(!receive(&mut tracker, tsn));
            assert!(tracker.delayed_ack_timer.is_running());
            assert!(receive(&mut tracker, tsn + 1));
            assert!(!tracker.delayed_ack_timer.is_running());
        }

        // Always if there is packet loss.
        for tsn in [19, 20, 21, 22] {
            assert!(receive(&mut tracker, tsn));
        }
        // Once the gap is filled everything is as before.
        assert!(!receive(&mut tracker, 18));
        assert!(receive(&mut tracker, 23));

        // For duplicates.
        assert!(receive(&mut tracker, 23));
        assert!(receive(&mut tracker, 11));

        // If delayed.
        assert!(!receive(&mut tracker, 24));
        assert!(tracker.should_send_ack(0, true));
        assert!(!tracker.should_send_ack(0, true));
        assert!(!tracker.delayed_ack_timer.is_running());

        // If the sender asks for it or if forced.
        tracker.observe(0, 25, true);
        assert!(tracker.should_send_ack(0, false));
        tracker.force_immediate_sack();
        assert!(tracker.should_send_ack(0, false));

        // When the timer expires.
        assert!(!receive(&mut tracker, 26));
        tracker.handle_delayed_ack_timer_expiry(0);
        assert!(tracker.should_send_ack(0, false));
    }

    #[test]
    fn tsn_blocks() {
        let blocks = |tsns: &[i64]| {
            let mut blocks = TsnBlocks::default();

            for tsn in tsns {
                assert!(blocks.add(*tsn));
                assert!(!blocks.add(*tsn));
            }

            blocks
        };

        for (tsns, expected) in [
            (&[12][..], &[(12, 12)][..]),
            (&[12, 13], &[(12, 13)]),
            (&[13, 12], &[(12, 13)]),
            (&[12, 14], &[(12, 12), (14, 14)]),
            (&[14, 12], &[(12, 12), (14, 14)]),
            (&[12, 14, 13], &[(12, 14)]),
            (&[12, 20, 13], &[(12, 13), (20, 20)]),
            (&[12, 20, 19], &[(12, 12), (19, 20)]),
            (&[12, 20, 16], &[(12, 12), (16, 16), (20, 20)]),
            (&[1, 3, 5, 7, 6, 2, 4], &[(1, 7)]),
        ] {
            assert_eq!(blocks(tsns).0, expected, "{tsns:?}");
        }

        for (tsn, expected) in [
            (8, &[(12, 14), (20, 21)][..]),
            (11, &[(12, 14), (20, 21)]),
            (12, &[(13, 14), (20, 21)]),
            (13, &[(14, 14), (20, 21)]),
            (14, &[(20, 21)]),
            (19, &[(20, 21)]),
            (20, &[(21, 21)]),
            (21, &[]),
            (99, &[]),
        ] {
            let mut blocks = blocks(&[12, 13, 14, 20, 21]);

            blocks.erase_to(tsn);
            assert_eq!(blocks.0, expected, "{tsn}");
        }
    }

    #[test]
    fn several_sacks() {
        let mut tracker = new();

        for (tsns, cumulative_tsn_ack, blocks, duplicates) in [
            (&[11, 13, 14, 15][..], 11, &[(2, 4)][..], &[][..]),
            // Duplicates are only reported in the next SACK.
            (&[13, 14, 13, 16, 8], 11, &[(2, 5)], &[8, 13, 14]),
            (&[12, 17, 18], 18, &[], &[]),
            (&[12, 19, 20, 21], 21, &[], &[12]),
            (&[], 21, &[], &[]),
        ] {
            observe(&mut tracker, tsns);
            assert_eq!(
                sack(&mut tracker),
                (cumulative_tsn_ack, blocks.to_vec(), duplicates.to_vec())
            );
        }
    }

    #[test]
    fn blocks_are_merged() {
        let mut tracker = new();

        for (tsn, blocks) in [
            (22, &[(12, 12)][..]),
            (30, &[(12, 12), (20, 20)]),
            (24, &[(12, 12), (14, 14), (20, 20)]),
            (28, &[(12, 12), (14, 14), (18, 18), (20, 20)]),
            (26, &[(12, 12), (14, 14), (16, 16), (18, 18), (20, 20)]),
            (29, &[(12, 12), (14, 14), (16, 16), (18, 20)]),
            (23, &[(12, 14), (16, 16), (18, 20)]),
            (27, &[(12, 14), (16, 20)]),
            (25, &[(12, 20)]),
            (20, &[(10, 10), (12, 20)]),
            (32, &[(10, 10), (12, 20), (22, 22)]),
            (21, &[(10, 20), (22, 22)]),
            (31, &[(10, 22)]),
        ] {
            assert!(tracker.observe(0, tsn, false));
            assert_eq!(sack(&mut tracker), (10, blocks.to_vec(), vec![]), "{tsn}");
        }
    }

    #[test]
    fn forward_tsn_removes_blocks() {
        for (forward_tsn, cumulative_tsn_ack, blocks) in [
            (8, 10, &[(2, 4), (10, 12), (20, 21)][..]),
            (11, 14, &[(6, 8), (16, 17)]),
            (12, 14, &[(6, 8), (16, 17)]),
            (13, 14, &[(6, 8), (16, 17)]),
            (14, 14, &[(6, 8), (16, 17)]),
            (18, 18, &[(2, 4), (12, 13)]),
            (19, 22, &[(8, 9)]),
            (20, 22, &[(8, 9)]),
            (21, 22, &[(8, 9)]),
            (22, 22, &[(8, 9)]),
            (40, 40, &[]),
        ] {
            let mut tracker = new();

            observe(&mut tracker, &[12, 13, 14, 20, 21, 22, 30, 31]);
            assert_eq!(
                tracker.handle_forward_tsn(0, forward_tsn),
                forward_tsn != 8,
                "{forward_tsn}"
            );
            assert_eq!(
                sack(&mut tracker),
                (cumulative_tsn_ack, blocks.to_vec(), vec![]),
                "{forward_tsn}"
            );
        }
    }

    #[test]
    fn forward_tsn_and_duplicates_acknowledgement() {
        let mut tracker = new();
        let mut forward = |tsn| {
            tracker.handle_forward_tsn(0, tsn);
            tracker.observe_packet_end(0);

            let is_delayed = tracker.delayed_ack_timer.is_running();

            (tracker.should_send_ack(0, false), is_delayed)
        };

        // Same as with data, but there is nothing special with the first one.
        assert_eq!(forward(12), (false, true));
        assert_eq!(forward(13), (true, false));
        // Old ones are acknowledged immediately.
        assert_eq!(forward(13), (true, false));
        assert_eq!(forward(10), (true, false));
    }

    #[test]
    fn sack_length() {
        let mut tracker = new();

        for index in 0..25 {
            let tsn = 12 + 2 * index;

            assert!(tracker.observe(0, tsn, false));
            assert!(!tracker.observe(0, tsn, false));
        }
        // 20 gap ack blocks and 20 duplicate TSNs.
        assert_eq!(tracker.sack_len(), 176);
        assert_eq!(sack(&mut tracker).1.len(), 20);
    }
}
