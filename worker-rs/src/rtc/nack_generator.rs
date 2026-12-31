//! Detects lost packets and tells when to request them.

use crate::logger::ms_warn_tag;
use crate::utils::number::SeqNumber;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MS_CLASS: &str = "RTC::NackGenerator";

const DEFAULT_RTT_US: i64 = 100_000;
const MAX_PACKET_AGE: i64 = 10000;
const MAX_NACK_PACKETS: usize = 1000;
const MAX_NACK_RETRIES: u8 = 10;
const TIMER_INTERVAL_US: i64 = 40_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NackGeneratorEvent {
    /// These sequence numbers must be requested.
    NackRequired(Vec<u16>),
    KeyFrameRequired,
}

#[derive(Debug)]
struct NackInfo {
    created_at_us: i64,
    sent_at_us: Option<i64>,
    retries: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NackFilter {
    /// Packets never requested.
    Seq,
    /// Packets never requested, or requested more than a RTT ago.
    Time,
}

/// Collections are sorted by unwrapped sequence number.
#[derive(Debug)]
pub(crate) struct NackGenerator {
    send_nack_delay_us: i64,
    nack_list: BTreeMap<i64, NackInfo>,
    key_frame_list: BTreeSet<i64>,
    recovered_list: BTreeSet<i64>,
    /// Requested packets that are no longer pending, and whether they arrived.
    requested_list: BTreeMap<i64, bool>,
    started: bool,
    /// Last valid packet, unwrapped. It is kept while not started, to unwrap the numbers in
    /// `requested_list`.
    last_seq: Option<i64>,
    rtt_us: i64,
    timer_us: Option<i64>,
    events: VecDeque<NackGeneratorEvent>,
}

impl NackGenerator {
    pub(crate) fn new(send_nack_delay_us: i64) -> Self {
        Self {
            send_nack_delay_us,
            nack_list: BTreeMap::new(),
            key_frame_list: BTreeSet::new(),
            recovered_list: BTreeSet::new(),
            requested_list: BTreeMap::new(),
            started: false,
            last_seq: None,
            rtt_us: DEFAULT_RTT_US,
            timer_us: None,
            events: VecDeque::new(),
        }
    }

    /// Returns whether the packet had been requested, or whether it came via RTX (`is_recovered`) and
    /// is the newest one.
    pub(crate) fn receive_packet(
        &mut self,
        seq: u16,
        is_key_frame: bool,
        is_recovered: bool,
        now_us: i64,
    ) -> bool {
        let seq = self.unwrap(seq);

        let last_seq = match self.last_seq {
            Some(last_seq) if self.started => last_seq,
            _ => {
                let requested = self.mark_requested_as_received(seq);

                // Do not start with a retransmission, whose sequence number may be far behind the
                // current one.
                if !is_recovered && !requested {
                    self.started = true;
                    self.last_seq = Some(seq);

                    if is_key_frame {
                        self.key_frame_list.insert(seq);
                    }
                }

                return false;
            }
        };

        if seq == last_seq {
            return false;
        }

        // Out of order or retransmitted packet.
        if seq < last_seq {
            if self.nack_list.remove(&seq).is_some() {
                // Remember it, so any later copy of it is known to be a duplicate.
                self.requested_list.insert(seq, true);
                self.remove_old_requested(last_seq);

                // NOTE: Accept it even if it was not requested yet, since it would be later.
                return true;
            }

            self.mark_requested_as_received(seq);

            return false;
        }

        // Some packets may have been lost since this one is the newest.

        if is_key_frame {
            self.key_frame_list.insert(seq);
        }

        while self
            .key_frame_list
            .first()
            .is_some_and(|it| *it < seq - MAX_PACKET_AGE)
        {
            self.key_frame_list.pop_first();
        }

        if is_recovered {
            if !self.recovered_list.insert(seq) {
                return false;
            }

            while self
                .recovered_list
                .first()
                .is_some_and(|it| *it < seq - MAX_PACKET_AGE)
            {
                self.recovered_list.pop_first();
            }

            // NOTE: It may be a packet never seen before, whose transmission failed.
        }

        self.add_packets_to_nack_list(last_seq + 1, seq, now_us);
        self.last_seq = Some(seq);
        self.require_nacks(NackFilter::Seq, now_us);

        // NOTE: Do not restart it if running, or packets would never be requested more than once.
        if self.timer_us.is_none() {
            self.may_run_timer(now_us);
        }

        // libwebrtc may use RTX for probation, and such packets may contain packets that were lost.
        is_recovered
    }

    #[cfg(test)]
    pub(crate) fn nack_list_len(&self) -> usize {
        self.nack_list.len()
    }

    /// Whether the packet is being requested, or was requested and is no longer pending, so any copy of
    /// it that comes later is a retransmission.
    pub(crate) fn is_nacked(&self, seq: u16) -> bool {
        let seq = self.unwrap(seq);

        self.nack_list.contains_key(&seq) || self.requested_list.contains_key(&seq)
    }

    /// Whether the packet was requested and already arrived, so any copy of it that comes later is a
    /// duplicate.
    pub(crate) fn is_requested_and_received(&self, seq: u16) -> bool {
        self.requested_list.get(&self.unwrap(seq)) == Some(&true)
    }

    pub(crate) fn update_rtt(&mut self, rtt_us: i64) {
        self.rtt_us = rtt_us;
    }

    pub(crate) fn reset(&mut self) {
        self.nack_list.clear();
        self.key_frame_list.clear();
        self.recovered_list.clear();
        self.requested_list.clear();
        self.started = false;
        self.last_seq = None;
    }

    /// Same as [`Self::reset()`] but keeps the requested packets, so [`Self::is_nacked()`] still
    /// returns `true` for a late retransmission of any of them.
    pub(crate) fn pause(&mut self) {
        self.forget_nack_list();
        self.key_frame_list.clear();
        self.recovered_list.clear();
        self.started = false;
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.timer_us
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        if self.timer_us.is_some_and(|timer_us| timer_us <= now_us) {
            self.require_nacks(NackFilter::Time, now_us);
            self.may_run_timer(now_us);
        }
    }

    pub(crate) fn poll_event(&mut self) -> Option<NackGeneratorEvent> {
        self.events.pop_front()
    }

    fn unwrap(&self, seq: u16) -> i64 {
        let Some(last) = self.last_seq else {
            return i64::from(seq);
        };
        let last_seq = last as u16;

        if seq.is_lower_than(last_seq) {
            last - i64::from(last_seq.wrapping_sub(seq))
        } else {
            last + i64::from(seq.wrapping_sub(last_seq))
        }
    }

    /// Returns whether it was requested.
    fn mark_requested_as_received(&mut self, seq: i64) -> bool {
        self.requested_list
            .get_mut(&seq)
            .map(|received| *received = true)
            .is_some()
    }

    fn remove_old_requested(&mut self, last_seq: i64) {
        while let Some(entry) = self.requested_list.first_entry() {
            if *entry.key() >= last_seq - MAX_PACKET_AGE {
                break;
            }

            entry.remove();
        }
    }

    /// Clears the list of packets to request, taking into account that the ones already requested may
    /// still arrive.
    fn forget_nack_list(&mut self) {
        for (seq, _) in std::mem::take(&mut self.nack_list) {
            self.requested_list.entry(seq).or_insert(false);
        }
    }

    fn add_packets_to_nack_list(&mut self, seq_start: i64, seq_end: i64, now_us: i64) {
        while let Some(entry) = self.nack_list.first_entry() {
            if *entry.key() >= seq_end - MAX_PACKET_AGE {
                break;
            }

            entry.remove();
        }

        self.remove_old_requested(seq_end);

        // If the list is too large, remove packets until the oldest key frame that makes it fit. If it
        // is still too large, clear it and request a key frame.
        let new_nacks = (seq_end - seq_start) as usize;

        while self.nack_list.len() + new_nacks > MAX_NACK_PACKETS {
            if !self.remove_nack_items_until_key_frame() {
                ms_warn_tag!(
                    Rtx,
                    "AddPacketsToNackList",
                    "NACK list full, clearing it and requesting a key frame [seqEnd:{}]",
                    seq_end as u16
                );

                self.forget_nack_list();
                self.events.push_back(NackGeneratorEvent::KeyFrameRequired);

                return;
            }
        }

        for seq in seq_start..seq_end {
            // Do not request packets already recovered by RTX.
            if !self.recovered_list.contains(&seq) {
                self.nack_list.insert(
                    seq,
                    NackInfo {
                        created_at_us: now_us,
                        sent_at_us: None,
                        retries: 0,
                    },
                );
            }
        }
    }

    /// Returns whether something was removed.
    fn remove_nack_items_until_key_frame(&mut self) -> bool {
        while let Some(key_frame) = self.key_frame_list.first() {
            let newer = self.nack_list.split_off(key_frame);

            if !self.nack_list.is_empty() {
                self.forget_nack_list();
                self.nack_list = newer;

                return true;
            }

            self.nack_list = newer;
            // It is so old that it does not remove any packet, so try the next one.
            self.key_frame_list.pop_first();
        }

        false
    }

    fn require_nacks(&mut self, filter: NackFilter, now_us: i64) {
        let rtt_us = if self.rtt_us > 0 {
            self.rtt_us
        } else {
            DEFAULT_RTT_US
        };
        let mut nack_batch = Vec::new();

        self.nack_list.retain(|seq, info| {
            if now_us - info.created_at_us < self.send_nack_delay_us {
                return true;
            }

            let required = match info.sent_at_us {
                None => true,
                Some(sent_at_us) => filter == NackFilter::Time && now_us - sent_at_us >= rtt_us,
            };

            if !required {
                return true;
            }

            nack_batch.push(*seq as u16);
            info.retries += 1;
            info.sent_at_us = Some(now_us);

            if info.retries < MAX_NACK_RETRIES {
                return true;
            }

            ms_warn_tag!(
                Rtx,
                "GetNackBatch",
                "sequence number removed from the NACK list due to max retries [seq:{}]",
                *seq as u16
            );

            // The requests just sent may still be answered.
            self.requested_list.entry(*seq).or_insert(false);

            false
        });

        if !nack_batch.is_empty() {
            self.events
                .push_back(NackGeneratorEvent::NackRequired(nack_batch));
        }
    }

    fn may_run_timer(&mut self, now_us: i64) {
        self.timer_us = (!self.nack_list.is_empty()).then_some(now_us + TIMER_INTERVAL_US);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use NackGeneratorEvent::{KeyFrameRequired, NackRequired};

    fn events(generator: &mut NackGenerator) -> Vec<NackGeneratorEvent> {
        std::iter::from_fn(|| generator.poll_event()).collect()
    }

    fn nack(seqs: impl IntoIterator<Item = u16>) -> Vec<NackGeneratorEvent> {
        vec![NackRequired(seqs.into_iter().collect())]
    }

    /// Every item is a sequence number, the ones requested once it is received and the length of the
    /// list.
    fn validate(items: &[(u16, std::ops::Range<u16>, usize)]) {
        let mut generator = NackGenerator::new(0);

        for (seq, nacked, len) in items {
            generator.receive_packet(*seq, false, false, 1_000_000);

            let expected = if nacked.is_empty() {
                vec![]
            } else {
                nack(nacked.clone())
            };

            assert_eq!(events(&mut generator), expected, "seq {seq}");
            assert_eq!(generator.nack_list_len(), *len, "seq {seq}");
        }
    }

    #[test]
    fn missing_packets_are_requested() {
        validate(&[
            (2371, 0..0, 0),
            (2372, 0..0, 0),
            (2373, 0..0, 0),
            (2254, 0..0, 0),
            (2250, 0..0, 0),
        ]);
        validate(&[(2381, 0..0, 0), (2383, 2382..2383, 1)]);
        validate(&[(65534, 0..0, 0), (65535, 0..0, 0), (0, 0..0, 0)]);
        validate(&[
            (65534, 0..0, 0),
            (65535, 0..0, 0),
            (1, 0..1, 1),
            (11, 2..11, 10),
            (12, 0..0, 10),
        ]);
        validate(&[
            (1, 0..0, 0),
            (3, 2..3, 1),
            (5, 4..5, 2),
            (7, 6..7, 3),
            (9, 8..9, 4),
        ]);
        validate(&[
            (1, 0..0, 0),
            (3, 2..3, 1),
            (7, 4..7, 4),
            (9, 8..9, 5),
            (5, 0..0, 4),
        ]);
        validate(&[
            (1, 0..0, 0),
            (300, 2..300, 298),
            (3, 0..0, 297),
            (4, 0..0, 296),
            (5, 0..0, 295),
        ]);
    }

    #[test]
    fn key_frames_do_not_remove_what_fits() {
        let mut generator = NackGenerator::new(0);

        for (seq, is_key_frame) in [
            (65535, false),
            (1, false),
            (11, false),
            (12, true),
            (13, true),
        ] {
            events(&mut generator);
            generator.receive_packet(seq, is_key_frame, false, 0);
        }

        assert_eq!(events(&mut generator), []);
        assert_eq!(generator.nack_list_len(), 10);
    }

    #[test]
    fn too_many_missing_packets() {
        let mut generator = NackGenerator::new(0);

        generator.receive_packet(1, false, false, 0);
        generator.receive_packet(3, false, false, 0);
        events(&mut generator);
        generator.receive_packet(3000, false, false, 0);
        assert_eq!(events(&mut generator), [KeyFrameRequired]);
        assert_eq!(generator.nack_list_len(), 0);
        // It may still arrive.
        assert!(generator.is_nacked(2) && !generator.is_nacked(4));

        // Packets before a key frame are discarded to make room.
        generator.receive_packet(3600, true, false, 0);
        generator.receive_packet(4100, false, false, 0);
        assert_eq!(generator.nack_list_len(), 499);
        assert_eq!(events(&mut generator).last(), nack(3601..4100).last());
        assert!(generator.is_nacked(3500));
    }

    /// Packets that are too old are forgotten.
    #[test]
    fn max_age() {
        const MAX_AGE: u16 = MAX_PACKET_AGE as u16;

        let mut generator = NackGenerator::new(0);

        // Packet 2 is lost, 4 is recovered by RTX and 6 was requested before arriving.
        for (seq, is_key_frame, is_recovered) in [
            (1, true, false),
            (3, false, false),
            (4, false, true),
            (5, false, false),
            (7, false, false),
            (6, false, false),
        ] {
            generator.receive_packet(seq, is_key_frame, is_recovered, 0);
        }

        for seq in 8..=MAX_AGE + 2 {
            generator.receive_packet(seq, false, false, 0);
        }

        assert_eq!(generator.nack_list_len(), 1);
        assert!(generator.is_nacked(2) && generator.is_requested_and_received(6));
        generator.receive_packet(MAX_AGE + 3, false, false, 0);
        assert_eq!(generator.nack_list_len(), 0);
        assert!(!generator.is_nacked(2));

        for seq in MAX_AGE + 4..=MAX_AGE + 7 {
            assert!(generator.is_nacked(6));
            generator.receive_packet(seq, false, true, 0);
        }

        assert!(!generator.is_nacked(6));
        assert_eq!(
            generator.recovered_list.first(),
            Some(&(MAX_PACKET_AGE + 4))
        );
        assert!(generator.key_frame_list.is_empty());
    }

    #[test]
    fn retransmitted_packets() {
        let mut generator = NackGenerator::new(0);

        // Do not start with a retransmission.
        assert!(!generator.receive_packet(50, false, true, 0));
        assert!(!generator.receive_packet(100, false, false, 0));
        assert!(!generator.receive_packet(103, false, false, 0));
        assert!(generator.is_nacked(101) && !generator.is_requested_and_received(101));
        assert!(generator.receive_packet(101, false, true, 0));
        assert!(generator.is_nacked(101) && generator.is_requested_and_received(101));
        assert!(!generator.receive_packet(101, false, true, 0));
        // Newest packet via RTX, which is not requested later.
        assert!(generator.receive_packet(104, false, true, 0));

        generator.pause();
        assert_eq!(generator.nack_list_len(), 0);
        assert!(generator.is_nacked(102) && !generator.is_requested_and_received(102));
        assert!(!generator.receive_packet(102, false, false, 0));
        assert!(generator.is_requested_and_received(102));
        assert!(!generator.receive_packet(200, false, false, 0));
        assert!(generator.is_nacked(101) && !generator.is_nacked(150));

        generator.reset();
        assert!(!generator.is_nacked(101));
    }

    #[test]
    fn packets_are_requested_again() {
        let mut generator = NackGenerator::new(0);

        generator.update_rtt(50_000);
        generator.receive_packet(1, false, false, 0);
        assert_eq!(generator.next_timeout(), None);
        generator.receive_packet(3, false, false, 0);
        assert_eq!(events(&mut generator), nack([2]));
        assert_eq!(generator.next_timeout(), Some(TIMER_INTERVAL_US));

        let mut requests = 1;
        let mut now_us = 0;

        while let Some(timeout) = generator.next_timeout() {
            generator.handle_timeout(timeout - 1);
            assert_eq!(generator.next_timeout(), Some(timeout));
            now_us = timeout;
            generator.handle_timeout(now_us);
            requests += events(&mut generator).len() as i64;
        }

        assert_eq!(requests, i64::from(MAX_NACK_RETRIES));
        // Every 2 intervals, since the RTT is longer than one.
        assert_eq!(now_us, (requests - 1) * 2 * TIMER_INTERVAL_US);
        assert!(generator.is_nacked(2));
    }

    #[test]
    fn requests_are_delayed() {
        let mut generator = NackGenerator::new(20_000);

        generator.receive_packet(1, false, false, 0);
        generator.receive_packet(3, false, false, 0);
        generator.receive_packet(4, false, false, 10_000);
        assert_eq!(events(&mut generator), []);
        generator.receive_packet(5, false, false, 20_000);
        assert_eq!(events(&mut generator), nack([2]));
    }
}
