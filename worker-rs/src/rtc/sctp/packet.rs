//! Parsing and writing of SCTP packets (RFC 9260 section 3).
//!
//! ```text
//!  0                   1                   2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |      Source Port Number       |    Destination Port Number    |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                       Verification Tag                        |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                           Checksum                            |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                            Chunks                             |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! ```

pub(crate) mod chunk;
pub(crate) mod error_cause;
pub(crate) mod parameter;
mod tlv;
pub(crate) mod user_data;

use crate::logger::ms_warn_tag;
use crate::utils::bytes::{get_u16, get_u32, is_padded_to_4_bytes, set_u32};
use crate::utils::crypto::{crc32c, crc32c_of_parts};
use chunk::Chunk;

const MS_CLASS: &str = "RTC::SCTP::Packet";

pub(crate) const COMMON_HEADER_LEN: usize = 12;
const CHECKSUM_OFFSET: usize = 8;

/// Whether the given data can be a SCTP packet.
pub(crate) fn is_sctp(data: &[u8]) -> bool {
    data.len() >= COMMON_HEADER_LEN && is_padded_to_4_bytes(data.len())
}

/// Received packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Packet<'a> {
    data: &'a [u8],
    pub(crate) source_port: u16,
    pub(crate) destination_port: u16,
    pub(crate) verification_tag: u32,
    pub(crate) checksum: u32,
    pub(crate) chunks: Vec<Chunk<'a>>,
}

impl<'a> Packet<'a> {
    pub(crate) fn parse(data: &'a [u8]) -> Option<Self> {
        if !is_sctp(data) {
            ms_warn_tag!(Sctp, "Parse", "not an SCTP packet");

            return None;
        }

        Some(Self {
            data,
            source_port: get_u16(data, 0),
            destination_port: get_u16(data, 2),
            verification_tag: get_u32(data, 4),
            checksum: get_u32(data, CHECKSUM_OFFSET),
            chunks: tlv::parse_all(&data[COMMON_HEADER_LEN..], Chunk::parse)?,
        })
    }

    pub(crate) fn has_valid_checksum(&self) -> bool {
        // The fuzzer could hardly guess it.
        cfg!(fuzzing) || self.checksum == compute_checksum(self.data)
    }
}

/// It is computed as if the checksum of the packet was zero.
fn compute_checksum(data: &[u8]) -> u32 {
    crc32c_of_parts(&[
        &data[..CHECKSUM_OFFSET],
        &[0; 4],
        &data[CHECKSUM_OFFSET + 4..],
    ])
}

/// Packet to be sent.
#[derive(Debug, Clone)]
pub(crate) struct PacketBuilder {
    data: Vec<u8>,
    max_len: usize,
}

impl PacketBuilder {
    pub(crate) fn new(
        source_port: u16,
        destination_port: u16,
        verification_tag: u32,
        max_len: usize,
    ) -> Self {
        let mut data = Vec::with_capacity(max_len);

        data.extend(source_port.to_be_bytes());
        data.extend(destination_port.to_be_bytes());
        data.extend(verification_tag.to_be_bytes());
        data.extend([0; 4]);

        Self { data, max_len }
    }

    /// Bytes available for more chunks.
    pub(crate) fn available_len(&self) -> usize {
        self.max_len.saturating_sub(self.data.len())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.data.len() == COMMON_HEADER_LEN
    }

    /// Adds the chunk and returns `true`, or does nothing and returns `false` if it does not fit.
    #[must_use]
    pub(crate) fn try_add(&mut self, chunk: &Chunk<'_>) -> bool {
        let previous_len = self.data.len();

        chunk.write(&mut self.data);

        if self.data.len() > self.max_len {
            self.data.truncate(previous_len);

            return false;
        }

        true
    }

    /// Adds a chunk that is known to fit.
    pub(crate) fn add(&mut self, chunk: &Chunk<'_>) {
        let added = self.try_add(chunk);

        debug_assert!(added, "chunk does not fit in the packet: {chunk:?}");
    }

    pub(crate) fn build(mut self, write_checksum: bool) -> Vec<u8> {
        if write_checksum {
            // NOTE: The checksum field is zero at this point.
            let checksum = crc32c(&self.data);

            set_u32(&mut self.data, CHECKSUM_OFFSET, checksum);
        }

        self.data
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Writes a packet with the given chunks and a valid checksum.
    pub(crate) fn build_packet(verification_tag: u32, chunks: &[Chunk<'_>]) -> Vec<u8> {
        let mut packet = PacketBuilder::new(5000, 5000, verification_tag, 65536);

        for chunk in chunks {
            packet.add(chunk);
        }

        packet.build(/*write_checksum*/ true)
    }

    #[test]
    fn parse_and_write() {
        let chunks = [Chunk::CookieAck, Chunk::Shutdown { cumulative_tsn: 9 }];
        let data = build_packet(0x1122_3344, &chunks);
        let packet = Packet::parse(&data).unwrap();

        assert_eq!(data.len(), 12 + 4 + 8);
        assert_eq!(data[..8], [0x13, 0x88, 0x13, 0x88, 0x11, 0x22, 0x33, 0x44]);
        assert_eq!((packet.source_port, packet.destination_port), (5000, 5000));
        assert_eq!(packet.verification_tag, 0x1122_3344);
        assert_eq!(packet.chunks, chunks);
        assert!(packet.has_valid_checksum());

        let mut wrong_data = data.clone();

        wrong_data[9] ^= 1;
        assert!(!Packet::parse(&wrong_data).unwrap().has_valid_checksum());
    }

    #[test]
    fn without_chunks_nor_checksum() {
        let packet = PacketBuilder::new(1, 2, 3, 20);

        assert!(packet.is_empty());
        assert_eq!(packet.available_len(), 8);

        let data = packet.build(/*write_checksum*/ false);

        assert_eq!(data, [0, 1, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0]);
        assert_eq!(Packet::parse(&data).unwrap().chunks, []);
    }

    #[test]
    fn chunks_that_do_not_fit_are_not_added() {
        let mut packet = PacketBuilder::new(1, 2, 3, 18);

        assert!(packet.try_add(&Chunk::CookieAck));
        assert!(!packet.try_add(&Chunk::CookieAck));
        assert_eq!(packet.available_len(), 2);
        assert_eq!(packet.build(false).len(), 16);
    }

    #[test]
    fn wrong_packets() {
        let header = [0; COMMON_HEADER_LEN];

        assert_eq!(Packet::parse(&[]), None);
        assert_eq!(Packet::parse(&header[..8]), None);
        assert!(Packet::parse(&header).is_some());

        for chunks in [
            // Not padded to 4 bytes.
            &[0x0B, 0, 0][..],
            &[0x0B, 0, 0, 4, 0],
            // Wrong lengths.
            &[0x0B, 0, 0, 0],
            &[0x0B, 0, 0, 3],
            &[0x0B, 0, 0, 5],
            &[0x0B, 0, 0xFF, 0xFF],
            // The second chunk is wrong.
            &[0x0B, 0, 0, 4, 0x0B, 0, 0, 8],
        ] {
            assert_eq!(Packet::parse(&[&header, chunks].concat()), None);
        }
    }

    /// Same packet as in the C++ tests, and its checksum.
    #[test]
    fn known_packets() {
        let header = [0x27, 0x10, 0x3E, 0x7F, 0xFF, 0xFF, 0xFF, 0xF5, 0, 0, 0, 5];
        let packet = Packet::parse(&header).unwrap();

        assert_eq!(
            (packet.source_port, packet.destination_port),
            (10000, 15999)
        );
        assert_eq!(packet.verification_tag, 4_294_967_285);
        assert_eq!(packet.checksum, 5);
        assert!(!packet.has_valid_checksum());
        assert_eq!(compute_checksum(&header), 3_098_504_256);

        let chunks = [
            0, 0b1011, 0, 18, 0x11, 0x22, 0x33, 0x44, 0xFF, 0, 0x66, 0x77, 0x12, 0x34, 0x12, 0x34,
            0xAB, 0xCD, 0, 0, 0xEE, 0b1100, 0, 7, 0xAA, 0xBB, 0xCC, 0, 5, 0, 0, 10, 0, 1, 0, 6,
            0x11, 0x22, 0, 0,
        ];
        let data = [&header[..], &chunks].concat();
        let packet = Packet::parse(&data).unwrap();
        let [Chunk::Data(chunk), Chunk::Unknown(unknown), Chunk::HeartbeatAck(parameters)] =
            &packet.chunks[..]
        else {
            panic!("{packet:?}");
        };

        assert_eq!(chunk.tsn, 0x1122_3344);
        assert!(chunk.immediate_ack);
        assert_eq!(
            chunk.user_data,
            user_data::UserData {
                stream_id: 0xFF00,
                ssn: 0x6677,
                ppid: 0x1234_1234,
                payload: &[0xAB, 0xCD][..],
                is_beginning: true,
                is_end: true,
                ..Default::default()
            }
        );
        assert_eq!(unknown.chunk_type(), 0xEE);
        assert!(unknown.can_skip() && unknown.must_report());
        assert_eq!(unknown.data(), &chunks[20..28]);
        assert_eq!(*parameters, &chunks[32..38]);
    }
}
