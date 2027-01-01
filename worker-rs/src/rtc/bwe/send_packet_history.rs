//! Packets that were sent and whose feedback is awaited.

use super::types::{ProbeCluster, SentPacket};
use crate::rtc::ecn::Ecn;
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

/// How long a packet is kept.
const WINDOW_DURATION_US: i64 = 60_000_000;

/// How RFC 8888 identifies a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RtpPacketId {
    pub(crate) ssrc: u32,
    pub(crate) sequence_number: u16,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    packet: SentPacket,
    created_at_us: i64,
    sent: bool,
    /// `None` if it is identified by its wide sequence number.
    rtp_id: Option<RtpPacketId>,
    /// Whether it is not possible to know if a report is about it or about a previous copy.
    is_ambiguous: bool,
}

/// It gives sequence numbers to the packets, whose lowest 16 bits go on the wire.
#[derive(Debug, Clone, Default)]
pub(crate) struct SendPacketHistory {
    /// Without those reported as lost.
    history: BTreeMap<i64, Entry>,
    /// Packets reported as lost. They are kept since a later feedback may report them as received.
    ///
    /// NOTE: They are apart so that feedback that repeats their loss does not need to walk them.
    lost: BTreeMap<i64, Entry>,
    /// Sequence numbers of the packets identified that way.
    by_rtp_id: HashMap<RtpPacketId, i64>,
    /// Feedback does not change it, since it may say anything.
    unwrapper: Unwrapper<u16>,
    next_wire_sequence_number: u16,
    /// Bytes that left untracked and were not attributed to any packet yet.
    pending_untracked_bytes: usize,
}

impl SendPacketHistory {
    /// The one that the next packet will have.
    #[cfg(test)]
    pub(crate) fn next_wire_sequence_number(&self) -> u16 {
        self.next_wire_sequence_number
    }

    /// Adds a packet about to be sent and returns its sequence number. The size includes the overhead
    /// up to the IP layer.
    pub(crate) fn add_packet(
        &mut self,
        size: usize,
        probe_cluster: Option<ProbeCluster>,
        now_us: i64,
    ) -> i64 {
        self.add(None, Ecn::NotEct, size, probe_cluster, now_us)
    }

    /// Same as above, with a packet which is not identified by its sequence number in the feedback.
    pub(crate) fn add_rtp_packet(
        &mut self,
        id: RtpPacketId,
        is_retransmission: bool,
        ecn: Ecn,
        size: usize,
        probe_cluster: Option<ProbeCluster>,
        now_us: i64,
    ) -> i64 {
        // NOTE: It may also be an old packet, since these sequence numbers wrap.
        let previous = self
            .by_rtp_id
            .get(&id)
            .copied()
            .and_then(|sequence_number| self.remove(sequence_number));
        let sequence_number = self.add(Some(id), ecn, size, probe_cluster, now_us);

        // Retransmissions use another sequence number, unless RTX is not supported.
        if let Some(entry) = self.history.get_mut(&sequence_number) {
            entry.is_ambiguous = is_retransmission && previous.is_some();
        }

        self.by_rtp_id.insert(id, sequence_number);

        sequence_number
    }

    fn remove(&mut self, sequence_number: i64) -> Option<Entry> {
        let entry = self
            .history
            .remove(&sequence_number)
            .or_else(|| self.lost.remove(&sequence_number))?;

        if let Some(id) = &entry.rtp_id {
            self.by_rtp_id.remove(id);
        }

        Some(entry)
    }

    fn add(
        &mut self,
        rtp_id: Option<RtpPacketId>,
        ecn: Ecn,
        size: usize,
        probe_cluster: Option<ProbeCluster>,
        now_us: i64,
    ) -> i64 {
        let oldest_allowed_us = now_us - WINDOW_DURATION_US;

        while let Some(oldest) = first_older_than(&self.history, oldest_allowed_us)
            .or_else(|| first_older_than(&self.lost, oldest_allowed_us))
        {
            self.remove(oldest);
        }

        let sequence_number = self.unwrapper.unwrap(self.next_wire_sequence_number);

        self.next_wire_sequence_number = self.next_wire_sequence_number.wrapping_add(1);
        self.history.entry(sequence_number).or_insert(Entry {
            packet: SentPacket {
                sequence_number,
                size,
                probe_cluster,
                ecn,
                ..Default::default()
            },
            created_at_us: now_us,
            sent: false,
            rtp_id,
            is_ambiguous: false,
        });

        sequence_number
    }

    /// Recovers the sequence number of a packet out of the one in the wire. It is resolved against the
    /// one of the last packet.
    pub(crate) fn unwrap_sequence_number(&self, wire_sequence_number: u16) -> i64 {
        self.unwrapper.peek_unwrap(wire_sequence_number)
    }

    /// The packet has left. `None` if it is unknown or if it had already left.
    pub(crate) fn process_sent_packet(
        &mut self,
        sequence_number: i64,
        sent_at_us: i64,
    ) -> Option<SentPacket> {
        let entry = self.history.get_mut(&sequence_number)?;

        entry.packet.send_time_us = sent_at_us;
        // Attribute them to the next packet that leaves, so that the acknowledged bitrate is right.
        entry.packet.prior_unacked_data += std::mem::take(&mut self.pending_untracked_bytes);

        (!std::mem::replace(&mut entry.sent, true)).then_some(entry.packet)
    }

    /// Some bytes left in a packet without sequence number.
    pub(crate) fn process_sent_untracked_packet(&mut self, size: usize) {
        self.pending_untracked_bytes += size;
    }

    /// Takes the packet reported as received by a feedback. `None` if it is unknown or if it never left.
    pub(crate) fn retrieve_packet(&mut self, sequence_number: i64) -> Option<SentPacket> {
        if !self.entry(sequence_number)?.sent {
            return None;
        }

        self.remove(sequence_number).map(|entry| entry.packet)
    }

    /// Packets in the range reported as lost by a feedback. The loss of each one is only told once.
    ///
    /// NOTE: It walks the packets in the history, rather than the range, since the latter comes from the
    /// network and may be huge.
    pub(crate) fn report_lost(&mut self, sequence_numbers: Range<i64>) -> Vec<SentPacket> {
        let packets: Vec<_> = self
            .history
            .range(sequence_numbers)
            .filter(|(_, entry)| entry.sent)
            .map(|(_, entry)| entry.packet)
            .collect();

        for packet in &packets {
            if let Some(entry) = self.history.remove(&packet.sequence_number) {
                self.lost.insert(packet.sequence_number, entry);
            }
        }

        packets
    }

    /// Same as the ones above, with a packet reported by its RTP sequence number. Also returns whether the
    /// report may be about a previous copy of it.
    pub(crate) fn retrieve_rtp_packet(
        &mut self,
        id: RtpPacketId,
        received: bool,
    ) -> Option<(SentPacket, bool)> {
        let sequence_number = *self.by_rtp_id.get(&id)?;
        let is_ambiguous = self.entry(sequence_number)?.is_ambiguous;
        let packet = if received {
            self.retrieve_packet(sequence_number)
        } else {
            self.report_lost(sequence_number..sequence_number + 1).pop()
        };

        Some((packet?, is_ambiguous))
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, sequence_number: i64) -> bool {
        self.entry(sequence_number).is_some()
    }

    fn entry(&self, sequence_number: i64) -> Option<&Entry> {
        self.history
            .get(&sequence_number)
            .or_else(|| self.lost.get(&sequence_number))
    }
}

/// Sequence number of the first packet, if it was created before the given instant.
fn first_older_than(packets: &BTreeMap<i64, Entry>, time_us: i64) -> Option<i64> {
    packets
        .first_key_value()
        .filter(|(_, entry)| entry.created_at_us < time_us)
        .map(|(sequence_number, _)| *sequence_number)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_US: i64 = 100_000_000;

    #[test]
    fn packets_are_retrieved() {
        let mut history = SendPacketHistory::default();
        let probe_cluster = Some(ProbeCluster {
            id: 7,
            min_probes: 5,
            min_bytes: 4000,
            is_probe: true,
        });

        assert_eq!(history.add_packet(1000, probe_cluster, NOW_US), 0);
        // It has not left yet.
        assert_eq!(history.retrieve_packet(0), None);

        let packet = Some(SentPacket {
            sequence_number: 0,
            send_time_us: NOW_US + 500,
            size: 1000,
            prior_unacked_data: 0,
            probe_cluster,
            ecn: Ecn::NotEct,
        });

        assert_eq!(history.process_sent_packet(0, NOW_US + 500), packet);
        // It leaves twice.
        assert_eq!(history.process_sent_packet(0, NOW_US + 500), None);

        // Lost packets are kept.
        assert_eq!(history.report_lost(0..1), Vec::from_iter(packet));
        assert_eq!(history.retrieve_packet(0), packet);
        assert_eq!(history.retrieve_packet(0), None);

        for sequence_number in [-1, 1, 1_000_000] {
            assert_eq!(history.retrieve_packet(sequence_number), None);
            assert_eq!(history.process_sent_packet(sequence_number, NOW_US), None);
        }
    }

    #[test]
    fn losses_are_told_once() {
        let mut history = SendPacketHistory::default();
        let report_lost = |history: &mut SendPacketHistory, range| {
            history
                .report_lost(range)
                .iter()
                .map(|packet| packet.sequence_number)
                .collect::<Vec<_>>()
        };

        for idx in 0..6 {
            history.add_packet(1000, None, NOW_US);

            // The last one has not left yet.
            if idx < 5 {
                history.process_sent_packet(idx, NOW_US);
            }
        }

        assert!(history.retrieve_packet(2).is_some());
        assert_eq!(report_lost(&mut history, 1..4), [1, 3]);
        assert_eq!(report_lost(&mut history, -70_000..70_000), [0, 4]);
        assert_eq!(report_lost(&mut history, 0..6), []);
        assert_eq!(report_lost(&mut history, 3..3), []);

        // They may arrive later.
        assert!(history.retrieve_packet(3).is_some());
        assert_eq!((history.history.len(), history.lost.len()), (1, 3));

        // They are removed as the others.
        history.add_packet(1000, None, NOW_US + WINDOW_DURATION_US + 1);
        assert_eq!((history.history.len(), history.lost.len()), (1, 0));
    }

    #[test]
    fn old_packets_are_removed() {
        let mut history = SendPacketHistory::default();

        for idx in 0..3 {
            history.add_packet(1000, None, NOW_US + idx * 1000);
            history.process_sent_packet(idx, NOW_US);
        }

        history.add_packet(1000, None, NOW_US + 60_001_000);
        assert_eq!(history.retrieve_packet(0), None);
        assert!(history.retrieve_packet(1).is_some());

        // Their age is the one since they were added, not since they were sent.
        let mut history = SendPacketHistory::default();

        history.add_packet(1000, None, NOW_US);
        history.process_sent_packet(0, NOW_US + 60_000_000);
        assert!(history.contains(0));
        history.add_packet(1000, None, NOW_US + 60_001_000);
        assert!(!history.contains(0));
    }

    #[test]
    fn untracked_bytes_go_to_the_next_packet() {
        let mut history = SendPacketHistory::default();
        let mut prior_unacked_data = Vec::new();

        for idx in 0..3 {
            if idx == 1 {
                history.process_sent_untracked_packet(300);
                history.process_sent_untracked_packet(500);
            }

            history.add_packet(1000, None, NOW_US);
            prior_unacked_data.push(
                history
                    .process_sent_packet(idx, NOW_US)
                    .unwrap()
                    .prior_unacked_data,
            );
        }

        assert_eq!(prior_unacked_data, [0, 800, 0]);
    }

    #[test]
    fn packets_identified_by_their_rtp_sequence_number() {
        let mut history = SendPacketHistory::default();
        let id = |sequence_number| RtpPacketId {
            ssrc: 1,
            sequence_number,
        };
        let send = |history: &mut SendPacketHistory, id, is_retransmission| {
            let sequence_number =
                history.add_rtp_packet(id, is_retransmission, Ecn::Ect1, 1000, None, NOW_US);

            // It has not left yet.
            assert_eq!(history.retrieve_rtp_packet(id, false), None);
            assert_eq!(history.retrieve_rtp_packet(id, true), None);
            assert_eq!(
                history
                    .process_sent_packet(sequence_number, NOW_US)
                    .map(|packet| packet.ecn),
                Some(Ecn::Ect1)
            );
        };
        let retrieve = |history: &mut SendPacketHistory, id, received| {
            history
                .retrieve_rtp_packet(id, received)
                .map(|(packet, is_ambiguous)| (packet.sequence_number, is_ambiguous))
        };

        send(&mut history, id(7), false);
        send(&mut history, id(8), false);

        // Its loss is told once, but it may arrive later.
        assert_eq!(retrieve(&mut history, id(7), false), Some((0, false)));
        assert_eq!(retrieve(&mut history, id(7), false), None);
        assert_eq!(retrieve(&mut history, id(7), true), Some((0, false)));
        assert_eq!(retrieve(&mut history, id(7), true), None);
        assert_eq!(retrieve(&mut history, id(9), true), None);

        // Sent again. The previous copy does not count anymore.
        send(&mut history, id(8), true);
        assert_eq!(history.history.len(), 1);
        assert_eq!(retrieve(&mut history, id(8), true), Some((2, true)));
        // The previous copy was already acknowledged.
        send(&mut history, id(8), true);
        assert_eq!(retrieve(&mut history, id(8), true), Some((3, false)));
        // Sequence numbers have wrapped.
        send(&mut history, id(8), false);
        send(&mut history, id(8), false);
        assert_eq!(retrieve(&mut history, id(8), true), Some((5, false)));

        // They are removed as the others.
        send(&mut history, id(10), false);
        history.add_packet(1000, None, NOW_US + WINDOW_DURATION_US + 1);
        assert_eq!((history.history.len(), history.by_rtp_id.len()), (1, 0));
    }

    #[test]
    fn sequence_numbers_wrap() {
        let mut history = SendPacketHistory::default();

        for idx in 0..70_000 {
            assert_eq!(history.add_packet(1000, None, NOW_US), idx);
        }

        assert_eq!(history.unwrap_sequence_number(69_999u32 as u16), 69_999);
        assert_eq!(history.unwrap_sequence_number(65_535), 65_535);
    }
}
