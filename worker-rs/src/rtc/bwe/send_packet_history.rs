//! Packets that were sent and whose feedback is awaited.

use super::types::{ProbeCluster, SentPacket};
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::collections::BTreeMap;

/// How long a packet is kept.
const WINDOW_DURATION_US: i64 = 60_000_000;

#[derive(Debug, Clone, Copy)]
struct Entry {
    packet: SentPacket,
    created_at_us: i64,
    sent: bool,
}

/// It gives sequence numbers to the packets, whose lowest 16 bits go on the wire.
#[derive(Debug, Clone, Default)]
pub(crate) struct SendPacketHistory {
    history: BTreeMap<i64, Entry>,
    /// Shared by sent packets and feedback, so that there is a single count.
    unwrapper: Unwrapper<u16>,
    next_wire_sequence_number: u16,
    /// Bytes that left untracked and were not attributed to any packet yet.
    pending_untracked_bytes: usize,
}

impl SendPacketHistory {
    /// Adds a packet about to be sent and returns its sequence number. The size includes the overhead
    /// up to the IP layer.
    pub(crate) fn add_packet(
        &mut self,
        size: usize,
        probe_cluster: Option<ProbeCluster>,
        now_us: i64,
    ) -> i64 {
        while let Some(oldest) = self.history.first_entry() {
            if now_us - oldest.get().created_at_us <= WINDOW_DURATION_US {
                break;
            }

            oldest.remove();
        }

        let sequence_number = self.unwrapper.unwrap(self.next_wire_sequence_number);

        self.next_wire_sequence_number = self.next_wire_sequence_number.wrapping_add(1);
        self.history.entry(sequence_number).or_insert(Entry {
            packet: SentPacket {
                sequence_number,
                size,
                probe_cluster,
                ..Default::default()
            },
            created_at_us: now_us,
            sent: false,
        });

        sequence_number
    }

    /// Recovers the sequence number of a packet out of the one in the wire. It is resolved against the
    /// previous one.
    pub(crate) fn unwrap_sequence_number(&mut self, wire_sequence_number: u16) -> i64 {
        self.unwrapper.unwrap(wire_sequence_number)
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

    /// Takes the packet reported by a feedback. Those reported as lost are kept since a later feedback
    /// may report them as received. `None` if it is unknown or if it never left.
    pub(crate) fn retrieve_packet(
        &mut self,
        sequence_number: i64,
        received: bool,
    ) -> Option<SentPacket> {
        let entry = self.history.get(&sequence_number)?;

        if !entry.sent {
            return None;
        }

        let packet = entry.packet;

        if received {
            self.history.remove(&sequence_number);
        }

        Some(packet)
    }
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
        });

        assert_eq!(history.add_packet(1000, probe_cluster, NOW_US), 0);
        // It has not left yet.
        assert_eq!(history.retrieve_packet(0, true), None);

        let packet = Some(SentPacket {
            sequence_number: 0,
            send_time_us: NOW_US + 500,
            size: 1000,
            prior_unacked_data: 0,
            probe_cluster,
        });

        assert_eq!(history.process_sent_packet(0, NOW_US + 500), packet);
        // It leaves twice.
        assert_eq!(history.process_sent_packet(0, NOW_US + 500), None);

        // Lost packets are kept.
        assert_eq!(history.retrieve_packet(0, false), packet);
        assert_eq!(history.retrieve_packet(0, false), packet);
        assert_eq!(history.retrieve_packet(0, true), packet);
        assert_eq!(history.retrieve_packet(0, true), None);

        for sequence_number in [-1, 1, 1_000_000] {
            assert_eq!(history.retrieve_packet(sequence_number, true), None);
            assert_eq!(history.process_sent_packet(sequence_number, NOW_US), None);
        }
    }

    #[test]
    fn old_packets_are_removed() {
        let mut history = SendPacketHistory::default();

        for idx in 0..3 {
            history.add_packet(1000, None, NOW_US + idx * 1000);
            history.process_sent_packet(idx, NOW_US);
        }

        history.add_packet(1000, None, NOW_US + 60_001_000);
        assert_eq!(history.retrieve_packet(0, true), None);
        assert!(history.retrieve_packet(1, true).is_some());

        // Their age is the one since they were added, not since they were sent.
        let mut history = SendPacketHistory::default();

        history.add_packet(1000, None, NOW_US);
        history.process_sent_packet(0, NOW_US + 60_000_000);
        assert!(history.retrieve_packet(0, false).is_some());
        history.add_packet(1000, None, NOW_US + 60_001_000);
        assert_eq!(history.retrieve_packet(0, false), None);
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
    fn sequence_numbers_wrap() {
        let mut history = SendPacketHistory::default();

        for idx in 0..70_000 {
            assert_eq!(history.add_packet(1000, None, NOW_US), idx);
        }

        assert_eq!(history.unwrap_sequence_number(69_999u32 as u16), 69_999);
        assert_eq!(history.unwrap_sequence_number(65_535), 65_535);
    }
}
