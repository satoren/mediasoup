//! Transport-wide Congestion Control feedback (draft-holmer-rmcat-transport-wide-cc-extensions-01).

use super::{RtcpPacket, COMMON_HEADER_LEN, FEEDBACK_SSRCS_LEN, FMT_TCC, RTPFB};
use crate::logger::ms_warn_tag;
use crate::utils::bytes;
use crate::utils::number::SeqNumber;
use std::ops::Range;

const MS_CLASS: &str = "RTC::RTCP::TransportWideCcPacket";

/// Receive deltas are expressed in multiples of this.
pub(crate) const DELTA_TICK_US: i64 = 250;
/// The reference time is expressed in multiples of this.
pub(crate) const BASE_TIME_TICK_US: i64 = DELTA_TICK_US << 8;
/// Period after which the reference time wraps around.
pub(crate) const TIME_WRAP_PERIOD_US: i64 = BASE_TIME_TICK_US << 24;

/// Part of the content before the chunks.
const FIXED_LEN: usize = FEEDBACK_SSRCS_LEN + 8;
const CHUNK_LEN: usize = 2;
const MAX_LEN: usize = (1 << 16) * 4;

const MAX_RUN_LENGTH_CAPACITY: usize = 0x1FFF;
const MAX_ONE_BIT_CAPACITY: usize = 14;
const MAX_TWO_BIT_CAPACITY: usize = 7;
/// Delta size of a packet received with a large or negative delta.
const LARGE_DELTA_SIZE: u8 = 2;

/// It is parsed from the network or created with [`TransportWideCcBuilder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransportWideCc {
    pub(crate) sender_ssrc: u32,
    pub(crate) media_ssrc: u32,
    pub(crate) feedback_packet_count: u8,
    base_sequence_number: u16,
    packet_status_count: u16,
    /// 24 bits signed integer.
    reference_time: i32,
    /// They have at least `packet_status_count` symbols. They are kept encoded so that a malicious
    /// packet does not take much memory.
    chunks: Vec<u16>,
    /// Encoded receive deltas, or `None` if not included.
    deltas: Option<Vec<u8>>,
}

/// Consecutive packets with the same status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PacketRun {
    /// Distance from the first packet of the feedback.
    pub(crate) offsets: Range<usize>,
    /// Receive time relative to the reference time, or `None` if they were not received. If so, there may
    /// be many of them. Otherwise there is just one.
    pub(crate) received_us: Option<i64>,
}

/// Symbols of a chunk along with how many times each one is repeated. They are the length of the receive
/// delta of each packet, which is 0 if the packet was not received.
fn chunk_runs(chunk: u16) -> impl Iterator<Item = (u8, usize)> {
    let (num_runs, run_len, bits, shift) = if chunk & 0x8000 == 0 {
        (1, usize::from(chunk) & MAX_RUN_LENGTH_CAPACITY, 2, 13)
    } else if chunk & 0x4000 == 0 {
        (MAX_ONE_BIT_CAPACITY, 1, 1, 13)
    } else {
        (MAX_TWO_BIT_CAPACITY, 1, 2, 12)
    };
    let mask = (1 << bits) - 1;

    (0..num_runs).map(move |idx| (((chunk >> (shift - bits * idx)) & mask) as u8, run_len))
}

impl TransportWideCc {
    pub(super) fn parse(content: &[u8]) -> Option<Self> {
        let (fixed, encoded) = content.split_at_checked(FIXED_LEN)?;
        let packet_status_count = bytes::get_u16(fixed, 10);
        let mut packet = Self {
            sender_ssrc: bytes::get_u32(fixed, 0),
            media_ssrc: bytes::get_u32(fixed, 4),
            base_sequence_number: bytes::get_u16(fixed, 8),
            packet_status_count,
            reference_time: bytes::get_i24(fixed, 12),
            feedback_packet_count: fixed[15],
            chunks: Vec::new(),
            deltas: None,
        };
        let mut num_symbols = 0;
        let mut offset = 0;

        while num_symbols < usize::from(packet_status_count) {
            let Some(chunk) = encoded.get(offset..offset + CHUNK_LEN) else {
                ms_warn_tag!(Rtcp, "ParseStrict", "no space for packet chunks");

                return None;
            };
            let chunk = bytes::get_u16(chunk, 0);

            num_symbols += chunk_runs(chunk).map(|(_, len)| len).sum::<usize>();
            packet.chunks.push(chunk);
            offset += CHUNK_LEN;
        }

        let deltas_len = packet
            .runs()
            .map(|(symbol, len)| usize::from(symbol) * len)
            .sum();

        // Deltas are included if there is space for all of them.
        if let Some(deltas) = encoded[offset..].get(..deltas_len) {
            if packet.runs().any(|(symbol, _)| symbol > LARGE_DELTA_SIZE) {
                ms_warn_tag!(Rtcp, "ParseStrict", "invalid delta size");

                return None;
            }

            packet.deltas = Some(deltas.to_vec());
        }

        Some(packet)
    }

    /// Wide sequence number of the first packet.
    pub(crate) fn base_sequence_number(&self) -> u16 {
        self.base_sequence_number
    }

    /// Number of packets that this feedback is about, received or not.
    pub(crate) fn packet_status_count(&self) -> u16 {
        self.packet_status_count
    }

    pub(crate) fn has_deltas(&self) -> bool {
        self.deltas.is_some()
    }

    /// Reference time.
    ///
    /// It includes an extra [`TIME_WRAP_PERIOD_US`] so that packets received before it can be
    /// represented.
    pub(crate) fn base_time_us(&self) -> i64 {
        TIME_WRAP_PERIOD_US + i64::from(self.reference_time) * BASE_TIME_TICK_US
    }

    /// Difference between the reference time and the given one, compensating the wrap around.
    pub(crate) fn base_delta_us(&self, previous_us: i64) -> i64 {
        let delta = self.base_time_us() - previous_us;

        if (delta - TIME_WRAP_PERIOD_US).abs() < delta.abs() {
            delta - TIME_WRAP_PERIOD_US
        } else if (delta + TIME_WRAP_PERIOD_US).abs() < delta.abs() {
            delta + TIME_WRAP_PERIOD_US
        } else {
            delta
        }
    }

    /// Same as [`chunk_runs()`] for all the packets, without the symbols that are not about any of them.
    fn runs(&self) -> impl Iterator<Item = (u8, usize)> + '_ {
        let mut remaining = usize::from(self.packet_status_count);

        self.chunks
            .iter()
            .flat_map(|chunk| chunk_runs(*chunk))
            .map(move |(symbol, len)| {
                let len = len.min(remaining);

                remaining -= len;

                (symbol, len)
            })
            .filter(|(_, len)| *len > 0)
    }

    /// Runs of packets, along with the ticks of their receive delta or `None` if they were not received.
    /// Ticks are 0 if deltas are not included.
    fn statuses(&self) -> impl Iterator<Item = (Range<usize>, Option<i16>)> + '_ {
        let mut offset = 0;
        let mut deltas = self.deltas.iter().flatten().copied();

        self.runs()
            // Each received packet has its own delta.
            .flat_map(|(symbol, len)| match symbol {
                0 => std::iter::repeat_n((symbol, len), 1),
                _ => std::iter::repeat_n((symbol, 1), len),
            })
            .map(move |(symbol, len)| {
                let delta_ticks = match symbol {
                    0 => None,
                    1 => Some(i16::from(deltas.next().unwrap_or(0))),
                    _ => Some(i16::from_be_bytes([
                        deltas.next().unwrap_or(0),
                        deltas.next().unwrap_or(0),
                    ])),
                };
                let offsets = offset..offset + len;

                offset = offsets.end;

                (offsets, delta_ticks)
            })
    }

    /// All the packets in order.
    ///
    /// Those not received are not told one by one, since a few bytes can announce thousands of them.
    pub(crate) fn packet_runs(&self) -> impl Iterator<Item = PacketRun> + '_ {
        let mut since_base_us = 0;

        self.statuses().map(move |(offsets, ticks)| PacketRun {
            offsets,
            received_us: ticks.map(|ticks| {
                since_base_us += i64::from(ticks) * DELTA_TICK_US;
                since_base_us
            }),
        })
    }

    /// Wide sequence number and receive delta, in ticks, of the received packets.
    #[cfg(test)]
    pub(crate) fn received_packets(&self) -> impl Iterator<Item = (u16, i16)> + '_ {
        self.statuses()
            .filter_map(|(offsets, ticks)| Some((self.sequence_number_at(offsets.start), ticks?)))
    }

    /// Wide sequence number of all packets, along with their receive time relative to the reference
    /// time or `None` if they were not received.
    #[cfg(test)]
    pub(crate) fn packets(&self) -> impl Iterator<Item = (u16, Option<i64>)> + '_ {
        self.packet_runs().flat_map(move |run| {
            run.offsets
                .map(move |offset| (self.sequence_number_at(offset), run.received_us))
        })
    }

    #[cfg(test)]
    fn sequence_number_at(&self, offset: usize) -> u16 {
        self.base_sequence_number.wrapping_add(offset as u16)
    }
}

impl RtcpPacket for TransportWideCc {
    fn packet_type(&self) -> u8 {
        RTPFB
    }

    fn count(&self) -> u8 {
        FMT_TCC
    }

    fn content_len(&self) -> usize {
        FIXED_LEN + self.chunks.len() * CHUNK_LEN + self.deltas.as_ref().map_or(0, Vec::len)
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, &[self.sender_ssrc, self.media_ssrc]);
        out.extend_from_slice(&self.base_sequence_number.to_be_bytes());
        out.extend_from_slice(&self.packet_status_count.to_be_bytes());
        super::write_u32s(
            out,
            &[(self.reference_time as u32) << 8 | u32::from(self.feedback_packet_count)],
        );

        for chunk in &self.chunks {
            out.extend_from_slice(&chunk.to_be_bytes());
        }

        if let Some(deltas) = &self.deltas {
            out.extend_from_slice(deltas);
        }
    }
}

/// Symbols of the last chunk, which can still grow.
#[derive(Debug, Clone, Copy, Default)]
struct LastChunk {
    symbols: [u8; MAX_ONE_BIT_CAPACITY],
    /// It may be greater than the length of the array if all symbols are the same.
    len: usize,
}

impl LastChunk {
    fn stored(&self) -> &[u8] {
        &self.symbols[..self.len.min(MAX_ONE_BIT_CAPACITY)]
    }

    fn all_same(&self) -> bool {
        self.stored()
            .iter()
            .all(|symbol| *symbol == self.symbols[0])
    }

    fn has_large_delta(&self) -> bool {
        self.stored().contains(&LARGE_DELTA_SIZE)
    }

    fn can_add(&self, symbol: u8) -> bool {
        self.len < MAX_TWO_BIT_CAPACITY
            || (self.len < MAX_ONE_BIT_CAPACITY
                && !self.has_large_delta()
                && symbol != LARGE_DELTA_SIZE)
            || (self.len < MAX_RUN_LENGTH_CAPACITY && self.symbols[0] == symbol && self.all_same())
    }

    fn add(&mut self, symbol: u8) {
        debug_assert!(self.can_add(symbol));

        if let Some(slot) = self.symbols.get_mut(self.len) {
            *slot = symbol;
        }

        self.len += 1;
    }

    fn encode_run_length(&self) -> u16 {
        u16::from(self.symbols[0]) << 13 | self.len as u16
    }

    fn encode_one_bit(&self) -> u16 {
        self.stored()
            .iter()
            .enumerate()
            .fold(0x8000, |chunk, (idx, symbol)| {
                chunk | u16::from(*symbol) << (MAX_ONE_BIT_CAPACITY - 1 - idx)
            })
    }

    fn encode_two_bit(&self) -> u16 {
        self.stored()
            .iter()
            .take(MAX_TWO_BIT_CAPACITY)
            .enumerate()
            .fold(0xC000, |chunk, (idx, symbol)| {
                chunk | u16::from(*symbol) << (2 * (MAX_TWO_BIT_CAPACITY - 1 - idx))
            })
    }

    /// Encodes all symbols, keeping them.
    fn encode(&self) -> u16 {
        if self.all_same() {
            self.encode_run_length()
        } else if self.len <= MAX_TWO_BIT_CAPACITY {
            self.encode_two_bit()
        } else {
            self.encode_one_bit()
        }
    }

    /// Encodes as many symbols as possible and removes them. To be used once it is full.
    fn emit(&mut self) -> u16 {
        if self.all_same() {
            let chunk = self.encode_run_length();

            self.len = 0;

            return chunk;
        }

        if self.len == MAX_ONE_BIT_CAPACITY {
            let chunk = self.encode_one_bit();

            self.len = 0;

            return chunk;
        }

        let chunk = self.encode_two_bit();

        self.symbols.copy_within(MAX_TWO_BIT_CAPACITY.., 0);
        self.len -= MAX_TWO_BIT_CAPACITY;

        chunk
    }
}

/// Encodes received packets.
#[derive(Debug, Clone)]
pub(crate) struct TransportWideCcBuilder {
    packet: TransportWideCc,
    max_len: usize,
    /// Also encoded in the last chunk of the packet unless it is empty.
    last_chunk: LastChunk,
    last_time_us: i64,
}

impl TransportWideCcBuilder {
    /// `max_len` is the maximum length of the serialized packet.
    pub(crate) fn new(max_len: usize, include_deltas: bool) -> Self {
        Self {
            packet: TransportWideCc {
                sender_ssrc: 0,
                media_ssrc: 0,
                feedback_packet_count: 0,
                base_sequence_number: 0,
                packet_status_count: 0,
                reference_time: 0,
                chunks: Vec::new(),
                deltas: include_deltas.then(Vec::new),
            },
            max_len: max_len.min(MAX_LEN),
            last_chunk: LastChunk::default(),
            last_time_us: TIME_WRAP_PERIOD_US,
        }
    }

    /// Sets the wide sequence number of the first packet and the reference time. It does nothing if
    /// packets were already added.
    pub(crate) fn set_base(&mut self, base_sequence_number: u16, reference_time_us: i64) {
        if self.packet.packet_status_count > 0 {
            return;
        }

        let ticks = reference_time_us % TIME_WRAP_PERIOD_US / BASE_TIME_TICK_US;

        self.packet.base_sequence_number = base_sequence_number;
        // Extend the sign of the 24 bits field.
        self.packet.reference_time = (ticks as i32) << 8 >> 8;
        self.last_time_us = self.packet.base_time_us();
    }

    pub(crate) fn packet(&self) -> &TransportWideCc {
        &self.packet
    }

    pub(crate) fn build(self) -> TransportWideCc {
        self.packet
    }

    /// Adds a received packet, and the missing ones since the previous one.
    ///
    /// Returns `false`, doing nothing, if its sequence number is not higher than the previous one,
    /// if its delta cannot be represented or if there is no space. If so, a new feedback packet is
    /// needed.
    #[must_use]
    pub(crate) fn add_received_packet(&mut self, sequence_number: u16, time_us: i64) -> bool {
        let delta_ticks = if self.packet.has_deltas() {
            let Some(delta_ticks) = self.delta_ticks(time_us) else {
                ms_warn_tag!(
                    Rtcp,
                    "AddReceivedRtpPacket",
                    "delta value too large (>= 2^16 ticks)"
                );

                return false;
            };

            delta_ticks
        } else {
            0
        };
        let symbol = if (0..=0xFF).contains(&delta_ticks) {
            1
        } else {
            LARGE_DELTA_SIZE
        };
        let next_sequence_number = self
            .packet
            .base_sequence_number
            .wrapping_add(self.packet.packet_status_count);

        if sequence_number == next_sequence_number {
            if !self.add_symbol(symbol) {
                return false;
            }
        } else {
            if !sequence_number.is_higher_than(next_sequence_number.wrapping_sub(1)) {
                return false;
            }

            let num_missing = sequence_number.wrapping_sub(next_sequence_number);

            // NOTE: Do not notify missing packets without the received one. Otherwise they would be
            // also notified by the next feedback packet.
            if !self.add_missing_and_symbol(usize::from(num_missing), symbol) {
                return false;
            }
        }

        if let Some(deltas) = &mut self.packet.deltas {
            if symbol == 1 {
                deltas.push(delta_ticks as u8);
            } else {
                deltas.extend_from_slice(&delta_ticks.to_be_bytes());
            }
        }

        self.last_time_us += i64::from(delta_ticks) * DELTA_TICK_US;

        true
    }

    /// `None` if it does not fit in 16 bits.
    fn delta_ticks(&self, time_us: i64) -> Option<i16> {
        let delta_us = (time_us - self.last_time_us).rem_euclid(TIME_WRAP_PERIOD_US);
        let rounded_us = if delta_us > TIME_WRAP_PERIOD_US / 2 {
            delta_us - TIME_WRAP_PERIOD_US - DELTA_TICK_US / 2
        } else {
            delta_us + DELTA_TICK_US / 2
        };

        i16::try_from(rounded_us / DELTA_TICK_US).ok()
    }

    fn has_space_for(&self, additional_len: usize) -> bool {
        let len = COMMON_HEADER_LEN + self.packet.content_len() + additional_len;

        bytes::pad_to_4_bytes(len) <= self.max_len
    }

    fn update_last_chunk(&mut self) {
        if let Some(chunk) = self.packet.chunks.last_mut() {
            *chunk = self.last_chunk.encode();
        }
    }

    fn add_symbol(&mut self, symbol: u8) -> bool {
        if self.packet.packet_status_count == u16::MAX {
            return false;
        }

        let is_empty = self.last_chunk.len == 0;
        let can_add = self.last_chunk.can_add(symbol);
        let chunk_len = if is_empty || !can_add { CHUNK_LEN } else { 0 };

        if !self.has_space_for(usize::from(symbol) + chunk_len) {
            return false;
        }

        if !can_add {
            let emitted = self.last_chunk.emit();

            if let Some(chunk) = self.packet.chunks.last_mut() {
                *chunk = emitted;
            }
        }

        if is_empty || !can_add {
            self.packet.chunks.push(0);
        }

        self.last_chunk.add(symbol);
        self.update_last_chunk();
        self.packet.packet_status_count += 1;

        true
    }

    /// NOTE: It may do part of the work before failing.
    fn add_missing(&mut self, mut num_missing: usize) -> bool {
        let Ok(packet_status_count) =
            u16::try_from(usize::from(self.packet.packet_status_count) + num_missing)
        else {
            return false;
        };

        if self.last_chunk.len > 0 {
            while num_missing > 0 && self.last_chunk.can_add(0) {
                self.last_chunk.add(0);
                num_missing -= 1;
            }

            if num_missing == 0 {
                self.update_last_chunk();
                self.packet.packet_status_count = packet_status_count;

                return true;
            }

            let emitted = self.last_chunk.emit();

            if let Some(chunk) = self.packet.chunks.last_mut() {
                *chunk = emitted;
            }

            debug_assert_eq!(self.last_chunk.len, 0);
        }

        let num_chunks = num_missing.div_ceil(MAX_RUN_LENGTH_CAPACITY);

        if !self.has_space_for(num_chunks * CHUNK_LEN) {
            return false;
        }

        // Run length chunks of missing packets.
        self.packet.chunks.extend(std::iter::repeat_n(
            MAX_RUN_LENGTH_CAPACITY as u16,
            num_missing / MAX_RUN_LENGTH_CAPACITY,
        ));
        self.last_chunk = LastChunk {
            symbols: [0; MAX_ONE_BIT_CAPACITY],
            len: num_missing % MAX_RUN_LENGTH_CAPACITY,
        };

        if self.last_chunk.len > 0 {
            self.packet.chunks.push(self.last_chunk.encode());
        }

        self.packet.packet_status_count = packet_status_count;

        true
    }

    /// If something does not fit, everything is left as it was.
    fn add_missing_and_symbol(&mut self, num_missing: usize, symbol: u8) -> bool {
        let last_chunk = self.last_chunk;
        let packet_status_count = self.packet.packet_status_count;
        let num_chunks = self.packet.chunks.len();
        let last_encoded_chunk = self.packet.chunks.last().copied();

        if self.add_missing(num_missing) && self.add_symbol(symbol) {
            return true;
        }

        self.packet.chunks.truncate(num_chunks);

        if let (Some(chunk), Some(value)) = (self.packet.chunks.last_mut(), last_encoded_chunk) {
            *chunk = value;
        }

        self.packet.packet_status_count = packet_status_count;
        self.last_chunk = last_chunk;

        false
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    const MAX_PACKET_LEN: usize = 1200;
    const DELTA_LIMIT_US: i64 = 0xFF * DELTA_TICK_US;

    fn parse(data: &[u8]) -> Option<TransportWideCc> {
        match Packet::parse(data) {
            Some((Packet::TransportWideCc(packet), _)) => Some(packet),
            _ => None,
        }
    }

    fn builder(base: u16, base_time_us: i64) -> TransportWideCcBuilder {
        let mut builder = TransportWideCcBuilder::new(MAX_PACKET_LEN, true);

        builder.set_base(base, base_time_us);

        builder
    }

    fn received(packet: &TransportWideCc) -> Vec<(u16, i16)> {
        packet.received_packets().collect()
    }

    #[test]
    fn parsing() {
        #[rustfmt::skip]
        let mut data = [
            0x8F, 0xCD, 0, 7,
            0xFA, 0x17, 0xFA, 0x17,
            0x09, 0xFA, 0xFF, 0x67,
            0, 39, 0, 13,
            0x5F, 0xC2, 0xF1, 3,
            0xBF, 0x8E, 0x10, 0,
            0, 0, 0, 0,
            0, 0x1C, 4, 0,
        ];
        let packet = parse(&data).unwrap();

        assert_eq!(packet.sender_ssrc, 0xFA17_FA17);
        assert_eq!(packet.media_ssrc, 0x09FA_FF67);
        assert_eq!(packet.base_sequence_number(), 39);
        assert_eq!(packet.packet_status_count(), 13);
        assert_eq!(packet.feedback_packet_count, 3);
        assert_eq!(
            packet.base_time_us(),
            TIME_WRAP_PERIOD_US + 6_275_825 * BASE_TIME_TICK_US
        );
        assert!(packet.has_deltas());
        assert_eq!(
            received(&packet),
            [
                (39, 16),
                (40, 0),
                (41, 0),
                (42, 0),
                (43, 0),
                (44, 0),
                (45, 0),
                (49, 28),
                (50, 4),
                (51, 0)
            ]
        );
        check_round_trip(packet, &data);

        // Negative reference time.
        data[16] = 0xFF;
        assert_eq!(
            parse(&data).unwrap().base_time_us(),
            TIME_WRAP_PERIOD_US + (0xC2F1 - 0x1_0000) * BASE_TIME_TICK_US
        );
    }

    #[test]
    fn parsing_with_padding() {
        let fixed = [
            0xAF, 0xCD, 0, 5, 0, 0, 0, 0, 0, 0, 4, 0xD2, 0, 13, 0, 1, 0, 0x8A, 0xB0, 0,
        ];
        let data = [&fixed[..], &[0x20, 1, 0xE4, 1]].concat();
        let packet = parse(&data).unwrap();

        assert_eq!(packet.base_time_us(), 1_076_014_080_000);
        assert_eq!(received(&packet), [(13, 228)]);
        check_round_trip(packet, &data);

        // Zero padding without padding bit, and more padding than needed.
        let data = [&[0x8F], &fixed[1..], &[0x20, 1, 0, 0]].concat();

        assert_eq!(received(&parse(&data).unwrap()), [(13, 0)]);

        let mut data = [&fixed[..], &[0x20, 1, 0, 0, 0, 0, 0, 5]].concat();

        data[3] = 6;
        assert_eq!(received(&parse(&data).unwrap()), [(13, 0)]);
    }

    #[test]
    fn parsing_without_deltas() {
        let data = [
            0xAF, 0xCD, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 13, 0, 0, 0, 0, 0xB0, 0xF2, 0, 2,
        ];
        let packet = parse(&data).unwrap();
        let mut builder = TransportWideCcBuilder::new(MAX_PACKET_LEN, false);
        let seqs = [1, 2, 7, 8, 9, 10, 13];

        assert!(!packet.has_deltas());
        assert_eq!(received(&packet), seqs.map(|seq| (seq, 0)));

        builder.set_base(1, 1000);

        for seq in seqs {
            assert!(builder.add_received_packet(seq, i64::from(seq) * 1000));
        }

        assert_eq!(builder.build(), packet);
        check_round_trip(packet, &data);

        // Without packets.
        let data = [
            0x8F, 0xCD, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 39, 0, 0, 0xFF, 0xFF, 0xFE, 1,
        ];
        let packet = parse(&data).unwrap();

        assert_eq!(packet.packets().count(), 0);
        assert_eq!(
            packet.base_time_us(),
            TIME_WRAP_PERIOD_US - 2 * BASE_TIME_TICK_US
        );
    }

    #[test]
    fn parsing_fails() {
        let fixed = |words: u8, count: u8| {
            [
                0x8F, 0xCD, 0, words, 0, 0, 4, 87, 0, 0, 8, 0xAE, 0, 1, 0, count, 0, 0, 0, 0,
            ]
        };

        assert_eq!(Packet::parse(&fixed(3, 0)[..16]), None);
        // Not enough symbols.
        let chunks = [0xBF, 0xFF, 0, 0];
        assert_eq!(Packet::parse(&[&fixed(5, 20)[..], &chunks].concat()), None);
        // Reserved symbol.
        let chunks = [0xF0, 0, 1, 2, 3, 0, 0, 0];
        assert_eq!(Packet::parse(&[&fixed(6, 1)[..], &chunks].concat()), None);
    }

    #[test]
    fn building() {
        let mut builder = builder(1000, 1_000_000_000_000);

        builder.packet.sender_ssrc = 1111;
        builder.packet.media_ssrc = 2222;
        builder.packet.feedback_packet_count = 3;
        assert!(builder.add_received_packet(1000, 1_000_000_001_000));
        assert!(builder.add_received_packet(1001, 1_000_000_002_000));
        assert!(builder.add_received_packet(1003, 1_000_000_003_000));
        assert_eq!(builder.packet().base_time_us(), 1_000_000_000_000);
        #[rustfmt::skip]
        check_round_trip(
            builder.clone().build(),
            &[
                0xAF, 0xCD, 0, 6,
                0, 0, 4, 87,
                0, 0, 8, 0xAE,
                3, 0xE8, 0, 4,
                0xEE, 0x6B, 0x28, 3,
                0xD4, 0x40, 4, 4,
                4, 0, 0, 3,
            ],
        );
        assert!(builder.add_received_packet(1004, 1_000_000_004_000));
        assert_eq!(
            received(builder.packet()),
            [(1000, 4), (1001, 4), (1003, 4), (1004, 4)]
        );
        assert_eq!(
            builder.packet().packets().collect::<Vec<_>>(),
            [
                (1000, Some(1000)),
                (1001, Some(2000)),
                (1002, None),
                (1003, Some(3000)),
                (1004, Some(4000))
            ]
        );
    }

    #[test]
    fn no_space() {
        let mut builder = TransportWideCcBuilder::new(24, true);

        builder.set_base(0, 0);
        assert!(builder.add_received_packet(0, 0));

        let previous = builder.packet().clone();

        // The missing packet fits but the large delta does not.
        assert!(!builder.add_received_packet(2, 300 * DELTA_TICK_US));
        assert_eq!(builder.packet(), &previous);
        assert!(builder.add_received_packet(1, DELTA_TICK_US));
        assert!(!builder.add_received_packet(2, 0));
        assert_eq!(builder.packet().len(), 24);
        assert_eq!(received(builder.packet()), [(0, 0), (1, 1)]);

        // The same after adding chunks.
        let mut builder = TransportWideCcBuilder::new(28, true);

        builder.set_base(0, 0);
        assert!(builder.add_received_packet(0, 0));
        assert!(!builder.add_received_packet(24, 300 * DELTA_TICK_US));
        assert_eq!(builder.packet(), &previous);
        assert!(builder.add_received_packet(1, DELTA_TICK_US));
        assert_eq!(received(builder.packet()), [(0, 0), (1, 1)]);
    }

    /// Checks the packet with the given received packets, being `chunks` and `deltas_len` the
    /// expected ones.
    fn check(packets: &[(u16, i64)], chunks: usize, deltas_len: usize) {
        let mut builder = builder(packets[0].0, packets[0].1);

        for (seq, time_us) in packets {
            assert!(builder.add_received_packet(*seq, *time_us));
        }

        let packet = builder.build();
        // It compensates the lower precision of the reference time.
        let first_delta_us = -packet.base_delta_us(packets[0].1);
        let expected: Vec<_> = packets
            .iter()
            .enumerate()
            .map(|(idx, (seq, time_us))| match idx {
                0 => (*seq, first_delta_us),
                _ => (*seq, time_us - packets[idx - 1].1),
            })
            .collect();
        let deltas: Vec<_> = packet
            .received_packets()
            .map(|(seq, ticks)| (seq, i64::from(ticks) * DELTA_TICK_US))
            .collect();

        assert_eq!(deltas, expected);
        assert_eq!(packet.chunks.len(), chunks, "{packets:?}");
        assert_eq!(packet.deltas.as_ref().unwrap().len(), deltas_len);
        assert_eq!(parse(&packet.to_vec()), Some(packet));
    }

    /// Received at multiples of the given time.
    fn check_evenly_received(seqs: &[u16], delta_us: i64, chunks: usize, deltas_len: usize) {
        let packets: Vec<_> = seqs
            .iter()
            .map(|seq| {
                let wraps = *seq < seqs[0];

                (
                    *seq,
                    (i64::from(*seq) + if wraps { 0x1_0000 } else { 0 }) * delta_us,
                )
            })
            .collect();

        check(&packets, chunks, deltas_len);
    }

    #[test]
    fn chunks() {
        let small_us = DELTA_TICK_US * 4;
        let large_us = DELTA_LIMIT_US + DELTA_TICK_US;

        // One bit vector, also full and wrapping around.
        check_evenly_received(&[1, 2, 7, 8, 9, 10, 13], small_us, 1, 7);
        check_evenly_received(&[1, 2, 7, 8, 9, 10, 13, 14], small_us, 1, 8);
        check_evenly_received(&[65533, 65534, 65535, 0, 1, 2], small_us, 1, 6);
        check_evenly_received(&[65533, 65534, 1, 2], small_us, 1, 4);
        // Two bit vector. The first delta is small.
        check_evenly_received(&[1, 2, 6, 7], large_us, 1, 7);
        check_evenly_received(&[1, 2, 6, 7, 8], large_us, 2, 9);
        // Large and negative deltas.
        check(
            &[
                (1, 2000),
                (2, 1000),
                (6, 4000),
                (7, 3000),
                (8, 3000 + large_us),
            ],
            2,
            8,
        );
        // One bit vector + run length + run length.
        check(&[(0, 1000), ((1 << 13) - 1 + 14, 2000)], 3, 2);
        check(&[(0, 1000), (29, 2000)], 3, 2);
        // One bit vector to two bit vector.
        check(&[(0, 0), (6, large_us)], 1, 3);
        check(&[(0, 0), (7, large_us)], 2, 3);
        // The one bit vector is split.
        let mut time_us = 0;
        let packets: Vec<_> = (0..22)
            .map(|seq| {
                time_us += if seq == 8 { large_us } else { 1000 };
                (seq, time_us)
            })
            .collect();

        check(&packets, 3, 23);

        // Any number of small deltas followed by a large one.
        for count in 0..=15u16 {
            let mut builder = builder(0, 0);

            for seq in 0..count {
                assert!(builder.add_received_packet(seq, i64::from(seq) * 1000));
            }

            assert!(builder.add_received_packet(count, i64::from(count) * 1000 + large_us));

            let packet = parse(&builder.packet().to_vec()).unwrap();

            assert_eq!(packet.received_packets().count(), usize::from(count) + 1);
        }
    }

    #[test]
    fn times() {
        // Large base time.
        check(&[(0, 0x7FFF_FFFF * DELTA_TICK_US)], 1, 1);

        // Deltas are not multiple of a tick.
        let mut builder = builder(0, 0);

        for seq in 0..100 {
            assert!(builder.add_received_packet(seq, i64::from(seq) * (DELTA_TICK_US / 3)));
        }

        for (seq, time_us) in builder.packet().packets() {
            let expected_us = i64::from(seq) * (DELTA_TICK_US / 3);

            assert!((time_us.unwrap() - expected_us).abs() <= DELTA_TICK_US / 2);
        }
    }

    #[test]
    fn base_time_wraps() {
        let max_us = TIME_WRAP_PERIOD_US - BASE_TIME_TICK_US;
        let packets = [max_us, max_us + BASE_TIME_TICK_US].map(|time_us| {
            let mut builder = builder(0, time_us);

            assert!(builder.add_received_packet(0, time_us));
            parse(&builder.packet().to_vec()).unwrap()
        });

        assert_eq!(
            packets[1].base_delta_us(packets[0].base_time_us()),
            BASE_TIME_TICK_US
        );

        // Reference times are -1, 0 and 1.
        let [first, second, third] = [0, 1, 2].map(|ticks| {
            builder(0, max_us + ticks * BASE_TIME_TICK_US)
                .packet()
                .clone()
        });

        assert_eq!(first.base_time_us(), 1_073_741_760_000);
        assert_eq!(second.base_time_us(), 1_073_741_824_000);
        assert_eq!(third.base_time_us(), 1_073_741_888_000);
        assert_eq!(first.base_delta_us(first.base_time_us()), 0);
        assert_eq!(second.base_delta_us(first.base_time_us()), 64_000);
        assert_eq!(third.base_delta_us(second.base_time_us()), 64_000);
        assert_eq!(third.base_delta_us(first.base_time_us()), 128_000);
    }

    #[test]
    fn limits() {
        // Higher than half of the sequence number space.
        for seq in [0x8000, 0x8001] {
            let mut builder = builder(0, 0);

            assert!(builder.add_received_packet(0, 0));
            assert!(!builder.add_received_packet(seq, 1000));
        }

        // Maximum number of packets.
        let mut max = builder(0, 0);

        assert!(max.add_received_packet(0, 0));
        assert!(max.add_received_packet(0x7FFF, 1000));
        assert!(max.add_received_packet(0xFFFE, 2000));
        assert!(!max.add_received_packet(0xFFFF, 3000));

        // Too large deltas.
        let base_us = 1_000_000_000_000;

        for (ticks, fits) in [
            (i64::from(i16::MAX), true),
            (i64::from(i16::MAX) + 1, false),
            (i64::from(i16::MIN), true),
            (i64::from(i16::MIN) - 1, false),
        ] {
            assert_eq!(
                builder(0, base_us).add_received_packet(1, base_us + ticks * DELTA_TICK_US),
                fits
            );
        }
    }

    #[test]
    fn max_length() {
        let min_delta_us = i64::from(i16::MIN) * DELTA_TICK_US;
        let mut builder = TransportWideCcBuilder::new(usize::MAX, true);
        let mut time_us = 1000 * TIME_WRAP_PERIOD_US;
        let mut count = 0u16;

        builder.set_base(0, time_us);

        loop {
            time_us += min_delta_us;

            if !builder.add_received_packet(count.wrapping_add(1), time_us) {
                break;
            }

            count += 1;
        }

        let packet = parse(&builder.packet().to_vec()).unwrap();

        assert!(count > 60_000);
        assert_eq!(packet.received_packets().count(), usize::from(count));
        assert!(packet
            .received_packets()
            .all(|(_, ticks)| ticks == i16::MIN));
    }

    #[test]
    fn packets_of_chrome() {
        type Case = (i64, u16, &'static [i16], &'static [u8]);

        // Reference time, base sequence number and deltas given by libwebrtc, and the packet.
        #[rustfmt::skip]
        let cases: [Case; 14] = [
            (
                1_076_014_080_000,
                13,
                &[228],
                &[
                    0xAF, 0xCD, 0x00, 0x05, 0xFA, 0x17, 0xFA, 0x17, 0x00, 0x00, 0x04, 0xD2, 0x00, 0x0D,
                    0x00, 0x01, 0x00, 0x8A, 0xB0, 0x00, 0x20, 0x01, 0xE4, 0x01,
                ],
            ),
            (
                1_076_014_080_000,
                14,
                &[232, 8, 12, 220],
                &[
                    0xAF, 0xCD, 0x00, 0x06, 0xFA, 0x17, 0xFA, 0x17, 0x1C, 0xB7, 0xDA, 0xF3, 0x00, 0x0E,
                    0x00, 0x04, 0x00, 0x8A, 0xB0, 0x01, 0x20, 0x04, 0xE8, 0x08, 0x0C, 0xDC, 0x00, 0x02,
                ],
            ),
            (
                1_076_014_144_000,
                18,
                &[240, 24, 20, 36, 88],
                &[
                    0xAF, 0xCD, 0x00, 0x06, 0xFA, 0x17, 0xFA, 0x17, 0x1C, 0xB7, 0xDA, 0xF3, 0x00, 0x12,
                    0x00, 0x05, 0x00, 0x8A, 0xB1, 0x02, 0x20, 0x05, 0xF0, 0x18, 0x14, 0x24, 0x58, 0x01,
                ],
            ),
            (
                1_113_285_696_000,
                2924,
                &[12, 20, 20, 0, 40, 0, 0, 16, 0, 4, 0, 8, 0, 8, 0, 8, 0, 8, 0, 4, 0, 16],
                &[
                    0x8F, 0xCD, 0x00, 0x0A, 0xFA, 0x17, 0xFA, 0x17, 0x06, 0xF5, 0x11, 0x4C, 0x0B, 0x6C,
                    0x00, 0x16, 0x09, 0x6D, 0x91, 0xEE, 0x20, 0x16, 0x0C, 0x14, 0x14, 0x00, 0x28, 0x00,
                    0x00, 0x10, 0x00, 0x04, 0x00, 0x08, 0x00, 0x08, 0x00, 0x08, 0x00, 0x08, 0x00, 0x04,
                    0x00, 0x10,
                ],
            ),
            (
                794_159_744_000,
                1,
                &[140, 68],
                &[
                    0x8F, 0xCD, 0x00, 0x05, 0xFA, 0x17, 0xFA, 0x17, 0x39, 0xE9, 0x42, 0x38, 0x00, 0x01,
                    0x00, 0x02, 0xBD, 0x57, 0xAA, 0x00, 0x20, 0x02, 0x8C, 0x44,
                ],
            ),
            (
                1_126_157_504_000,
                930,
                &[248, 72, 20, 24, 76],
                &[
                    0xAF, 0xCD, 0x00, 0x06, 0xFA, 0x17, 0xFA, 0x17, 0x26, 0x9E, 0x8E, 0x50, 0x03, 0xA2,
                    0x00, 0x05, 0x0C, 0x7F, 0x33, 0x9F, 0x20, 0x05, 0xF8, 0x48, 0x14, 0x18, 0x4C, 0x01,
                ],
            ),
            (
                1_126_157_568_000,
                921,
                &[56, 20, 24, 24, 28, 56, 20],
                &[
                    0xAF, 0xCD, 0x00, 0x07, 0xFA, 0x17, 0xFA, 0x17, 0x33, 0xB0, 0x4A, 0xE8, 0x03, 0x99,
                    0x00, 0x07, 0x0C, 0x7F, 0x34, 0x9F, 0x20, 0x07, 0x38, 0x14, 0x18, 0x18, 0x1C, 0x38,
                    0x14, 0x00, 0x00, 0x03,
                ],
            ),
            (
                1_126_157_568_000,
                935,
                &[228, 0, 24, 20, 20, 96, 0],
                &[
                    0xAF, 0xCD, 0x00, 0x07, 0xFA, 0x17, 0xFA, 0x17, 0x26, 0x9E, 0x8E, 0x50, 0x03, 0xA7,
                    0x00, 0x07, 0x0C, 0x7F, 0x34, 0xA0, 0x20, 0x07, 0xE4, 0x00, 0x18, 0x14, 0x14, 0x60,
                    0x00, 0x00, 0x00, 0x03,
                ],
            ),
            (
                1_126_157_568_000,
                928,
                &[252, 44, 84, 24, 0],
                &[
                    0xAF, 0xCD, 0x00, 0x06, 0xFA, 0x17, 0xFA, 0x17, 0x33, 0xB0, 0x4A, 0xE8, 0x03, 0xA0,
                    0x00, 0x05, 0x0C, 0x7F, 0x34, 0xA0, 0x20, 0x05, 0xFC, 0x2C, 0x54, 0x18, 0x00, 0x01,
                ],
            ),
            (
                1_126_157_632_000,
                942,
                &[156, 52, 36, 20, 16, 52],
                &[
                    0x8F, 0xCD, 0x00, 0x06, 0xFA, 0x17, 0xFA, 0x17, 0x26, 0x9E, 0x8E, 0x50, 0x03, 0xAE,
                    0x00, 0x06, 0x0C, 0x7F, 0x35, 0xA1, 0x20, 0x06, 0x9C, 0x34, 0x24, 0x14, 0x10, 0x34,
                ],
            ),
            (
                1_126_319_296_000,
                10,
                &[100, 8, 8, 12, 4, 4, 12],
                &[
                    0xAF, 0xCD, 0x00, 0x07, 0xFA, 0x17, 0xFA, 0x17, 0x00, 0x00, 0x04, 0xD2, 0x00, 0x0A,
                    0x00, 0x07, 0x0C, 0x89, 0x13, 0x00, 0x20, 0x07, 0x64, 0x08, 0x08, 0x0C, 0x04, 0x04,
                    0x0C, 0x00, 0x00, 0x03,
                ],
            ),
            (
                1_126_319_360_000,
                17,
                &[176, 72],
                &[
                    0x8F, 0xCD, 0x00, 0x05, 0xFA, 0x17, 0xFA, 0x17, 0x08, 0xEB, 0x06, 0xD7, 0x00, 0x11,
                    0x00, 0x02, 0x0C, 0x89, 0x14, 0x01, 0x20, 0x02, 0xB0, 0x48,
                ],
            ),
            (
                1_126_319_360_000,
                17,
                &[248],
                &[
                    0xAF, 0xCD, 0x00, 0x05, 0xFA, 0x17, 0xFA, 0x17, 0x20, 0x92, 0x5E, 0xB7, 0x00, 0x11,
                    0x00, 0x01, 0x0C, 0x89, 0x14, 0x00, 0x20, 0x01, 0xF8, 0x01,
                ],
            ),
            (
                1_126_319_488_000,
                19,
                &[16, 0, 16, 0],
                &[
                    0xAF, 0xCD, 0x00, 0x06, 0xFA, 0x17, 0xFA, 0x17, 0x08, 0xEB, 0x06, 0xD7, 0x00, 0x13,
                    0x00, 0x04, 0x0C, 0x89, 0x16, 0x02, 0x20, 0x04, 0x10, 0x00, 0x10, 0x00, 0x00, 0x02,
                ],
            ),
        ];

        for (base_time_us, base, deltas, data) in cases {
            let packet = parse(data).unwrap();
            let expected: Vec<_> = (base..).zip(deltas.iter().copied()).collect();

            assert_eq!(packet.base_time_us(), base_time_us);
            assert_eq!(packet.base_sequence_number(), base);
            assert_eq!(usize::from(packet.packet_status_count()), deltas.len());
            assert_eq!(packet.feedback_packet_count, data[19]);
            assert_eq!(received(&packet), expected);
            check_round_trip(packet, data);
        }
    }

    #[test]
    fn received_and_missing_packets() {
        type Case = (i64, u16, &'static [(u16, i64)]);

        const BASE_US: i64 = 1_000_000_000_000;

        // (time given to set the base, status count, received packets), being times relative to
        // `BASE_US`.
        let cases: [Case; 7] = [
            // Run length of small deltas and a single large one.
            (
                0,
                16,
                &[
                    (1000, 0),
                    (1001, 1000),
                    (1002, 12_000),
                    (1003, 15_000),
                    (1004, 17_000),
                    (1005, 18_000),
                    (1006, 18_000),
                    (1007, 18_000),
                    (1008, 18_000),
                    (1009, 19_000),
                    (1010, 10_000),
                    (1011, 11_000),
                    (1012, 11_000),
                    (1013, 13_000),
                    (1014, 13_000 - 128_000),
                    (1015, 15_000),
                ],
            ),
            // Run length of missing packets and a large delta.
            (0, 51, &[(1000, 0), (1050, 216_000)]),
            // Mixed chunks.
            (
                0,
                18,
                &[
                    (1000, 0),
                    (1001, 100_000),
                    (1002, 200_000),
                    (1015, 300_000),
                    (1016, 400_000),
                    (1017, 500_000),
                ],
            ),
            // Incomplete two bit vector.
            (0, 2, &[(1000, 100_000), (1001, 700_000)]),
            // Two consecutive feedbacks.
            (
                0,
                8,
                &[
                    (1000, 0),
                    (1001, 3000),
                    (1002, 3000),
                    (1003, 3000),
                    (1004, 4000),
                    (1005, 5000),
                    (1006, 5000),
                    (1007, 7000),
                ],
            ),
            (
                7000,
                7,
                &[
                    (1008, 8000),
                    (1009, 9000),
                    (1010, 10_000),
                    (1011, 10_000),
                    (1012, 10_000),
                    (1013, 14_000),
                    (1014, 14_000),
                ],
            ),
            (10_000, 4, &[(1000, 10_000), (1003, 12_000)]),
        ];

        for (base_us, count, packets) in cases {
            let base = packets[0].0;
            let mut builder = builder(base, BASE_US + base_us);
            // The reference time only has whole ticks, and `BASE_US` is a multiple of them.
            let mut expected: Vec<_> = (base..base + count).map(|seq| (seq, None)).collect();

            for (seq, time_us) in packets {
                assert!(builder.add_received_packet(*seq, BASE_US + time_us));
                expected[usize::from(seq - base)].1 = Some(*time_us);
            }

            let packet = builder.build();

            assert_eq!(packet.packet_status_count(), count);
            assert_eq!(packet.packets().collect::<Vec<_>>(), expected);

            let parsed = parse(&packet.to_vec()).unwrap();

            assert_eq!(parsed.packets().collect::<Vec<_>>(), expected);
            assert_eq!(parsed, packet);
        }

        // Without deltas.
        let mut builder = TransportWideCcBuilder::new(MAX_PACKET_LEN, false);

        builder.set_base(1000, 10_000);
        assert!(builder.add_received_packet(1000, 0));
        assert!(builder.add_received_packet(1003, 0));

        let packet = parse(&builder.build().to_vec()).unwrap();

        assert!(!packet.has_deltas());
        assert_eq!(
            packet
                .packets()
                .map(|(seq, time_us)| (seq, time_us.is_some()))
                .collect::<Vec<_>>(),
            [(1000, true), (1001, false), (1002, false), (1003, true)]
        );
    }

    #[test]
    fn padding() {
        let mut builder = builder(0, 0);

        assert!(builder.add_received_packet(0, 0));
        check_round_trip(
            builder.build(),
            &[
                0xAF, 0xCD, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0x20, 1, 0, 1,
            ],
        );
    }

    #[test]
    fn symbols_that_are_not_about_any_packet() {
        // A small delta and the invalid symbol, with two bits symbols or an empty run.
        for chunks in [&[0b1101_1100_0000_0000][..], &[0x6000, 0xD000]] {
            let mut content = vec![0; 8];

            for value in [7, 1, 0, 0].iter().chain(chunks) {
                content.extend_from_slice(&u16::to_be_bytes(*value));
            }

            content.push(4);

            let packet = TransportWideCc::parse(&content).unwrap();

            assert!(packet.has_deltas());
            assert_eq!(packet.packets().collect::<Vec<_>>(), [(7, Some(1000))]);
        }
    }
}
