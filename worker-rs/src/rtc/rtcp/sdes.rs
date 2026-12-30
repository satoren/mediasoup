//! Source Description (RFC 3550).

use super::{RtcpPacket, SDES};
use crate::utils::bytes;

/// The source count has 5 bits.
pub(crate) const MAX_CHUNKS: usize = 31;
const MAX_VALUE_LEN: usize = 255;

/// Item types.
pub(crate) const CNAME: u8 = 1;
pub(crate) const NAME: u8 = 2;
pub(crate) const EMAIL: u8 = 3;
pub(crate) const PHONE: u8 = 4;
pub(crate) const LOC: u8 = 5;
pub(crate) const TOOL: u8 = 6;
pub(crate) const NOTE: u8 = 7;
pub(crate) const PRIV: u8 = 8;

pub(crate) fn item_type_to_str(item_type: u8) -> &'static str {
    match item_type {
        CNAME => "CNAME",
        NAME => "NAME",
        EMAIL => "EMAIL",
        PHONE => "PHONE",
        LOC => "LOC",
        TOOL => "TOOL",
        NOTE => "NOTE",
        PRIV => "PRIV",
        _ => "UNKNOWN",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SdesItem {
    /// It cannot be 0.
    pub(crate) item_type: u8,
    /// Truncated to 255 bytes when serialized.
    pub(crate) value: Vec<u8>,
}

impl SdesItem {
    fn valid_value(&self) -> &[u8] {
        &self.value[..self.value.len().min(MAX_VALUE_LEN)]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SdesChunk {
    pub(crate) ssrc: u32,
    pub(crate) items: Vec<SdesItem>,
}

impl SdesChunk {
    pub(crate) fn with_cname(ssrc: u32, cname: &str) -> Self {
        Self {
            ssrc,
            items: vec![SdesItem {
                item_type: CNAME,
                value: cname.as_bytes().to_vec(),
            }],
        }
    }

    /// Length once serialized.
    pub(crate) fn len(&self) -> usize {
        // A null byte ends the list of items.
        bytes::pad_to_4_bytes(self.unpadded_len() + 1)
    }

    fn unpadded_len(&self) -> usize {
        4 + self
            .items
            .iter()
            .map(|item| 2 + item.valid_value().len())
            .sum::<usize>()
    }

    /// Returns it along with the remaining data.
    fn parse(data: &[u8]) -> Option<(Self, &[u8])> {
        let (ssrc, mut remaining) = data.split_at_checked(4)?;
        let mut items = Vec::new();

        while *remaining.first()? != 0 {
            let len = usize::from(*remaining.get(1)?);

            items.push(SdesItem {
                item_type: remaining[0],
                value: remaining.get(2..2 + len)?.to_vec(),
            });
            remaining = &remaining[2 + len..];
        }

        let chunk = Self {
            ssrc: bytes::get_u32(ssrc, 0),
            items,
        };
        let (padding, _) = remaining.split_at_checked(chunk.len() - chunk.unpadded_len())?;

        padding
            .iter()
            .all(|byte| *byte == 0)
            .then(|| (chunk, &remaining[padding.len()..]))
    }

    fn write(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, &[self.ssrc]);

        for item in &self.items {
            let value = item.valid_value();

            out.extend_from_slice(&[item.item_type, value.len() as u8]);
            out.extend_from_slice(value);
        }

        out.resize(out.len() + self.len() - self.unpadded_len(), 0);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Sdes {
    /// Up to [`MAX_CHUNKS`], the remaining ones are not serialized.
    pub(crate) chunks: Vec<SdesChunk>,
}

impl Sdes {
    pub(super) fn parse(count: u8, content: &[u8]) -> Option<Self> {
        let mut chunks = Vec::new();
        let mut remaining = content;

        for _ in 0..count {
            let chunk;

            (chunk, remaining) = SdesChunk::parse(remaining)?;
            chunks.push(chunk);
        }

        remaining.is_empty().then_some(Self { chunks })
    }

    fn valid_chunks(&self) -> &[SdesChunk] {
        &self.chunks[..self.chunks.len().min(MAX_CHUNKS)]
    }
}

impl RtcpPacket for Sdes {
    fn packet_type(&self) -> u8 {
        SDES
    }

    fn count(&self) -> u8 {
        self.valid_chunks().len() as u8
    }

    fn content_len(&self) -> usize {
        self.valid_chunks().iter().map(SdesChunk::len).sum()
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        for chunk in self.valid_chunks() {
            chunk.write(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    fn chunk(ssrc: u32, items: &[(u8, &str)]) -> SdesChunk {
        SdesChunk {
            ssrc,
            items: items
                .iter()
                .map(|(item_type, value)| SdesItem {
                    item_type: *item_type,
                    value: value.as_bytes().to_vec(),
                })
                .collect(),
        }
    }

    #[test]
    fn round_trip() {
        check_round_trip(Sdes::default(), &[0x80, 202, 0, 0]);
        #[rustfmt::skip]
        check_round_trip(
            Sdes {
                chunks: vec![
                    chunk(1, &[(CNAME, "abc"), (NOTE, "")]),
                    chunk(2, &[]),
                    // Without room for the null byte in the last 4 bytes.
                    chunk(3, &[(CNAME, "ab")]),
                ],
            },
            &[
                0x83, 202, 0, 8,
                0, 0, 0, 1, 1, 3, b'a', b'b', b'c', 7, 0, 0,
                0, 0, 0, 2, 0, 0, 0, 0,
                0, 0, 0, 3, 1, 2, b'a', b'b', 0, 0, 0, 0,
            ],
        );
    }

    #[test]
    fn limits() {
        let long = "a".repeat(300);
        let packet = Sdes {
            chunks: vec![chunk(1, &[(CNAME, &long)]); 40],
        };
        let (parsed, len) = Packet::parse(&packet.to_vec()).unwrap();

        assert_eq!(len, packet.len());
        assert_eq!(
            parsed,
            Sdes {
                chunks: vec![chunk(1, &[(CNAME, &long[..255])]); 31]
            }
            .into()
        );
    }

    #[test]
    fn malformed() {
        for data in [
            &[0x81, 202, 0, 0][..],
            // Without null byte.
            &[0x81, 202, 0, 1, 0, 0, 0, 1],
            &[0x81, 202, 0, 2, 0, 0, 0, 1, 1, 2, b'a', b'b'],
            // Without length.
            &[0x81, 202, 0, 2, 0, 0, 0, 1, 1, 1, b'a', 1],
            // Too long item.
            &[0x81, 202, 0, 2, 0, 0, 0, 1, 1, 3, b'a', b'b'],
            // Wrong padding.
            &[0x81, 202, 0, 2, 0, 0, 0, 1, 1, 0, 0, 5],
            // Something after the last chunk.
            &[0x81, 202, 0, 3, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0x80, 202, 0, 1, 0, 0, 0, 1],
        ] {
            assert_eq!(Packet::parse(data), None, "{data:?}");
        }
    }
}
