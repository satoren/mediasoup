//! Payload of redundant audio data (RED), as defined in RFC 2198.
//!
//! ```text
//!  0                   1                    2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3  4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |1|   block PT  |  timestamp offset         |   block length    |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |0|   block PT  |
//! +-+-+-+-+-+-+-+-+
//! ```
//!
//! There is one of the former headers per redundant block, followed by the latter one, which is the
//! one of the primary block. The blocks come next in the same order, so the primary one is the last.

use crate::utils::bytes::get_u16;

const REDUNDANT_HEADER_LEN: usize = 4;
const MORE_HEADERS_MASK: u8 = 0x80;
const PAYLOAD_TYPE_MASK: u8 = 0x7F;
const BLOCK_LEN_MASK: u16 = 0x03FF;

/// Offsets within the payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    primary_header: usize,
    primary_block: usize,
}

impl Layout {
    /// `None` if the payload is not valid.
    fn parse(payload: &[u8]) -> Option<Self> {
        let mut primary_header = 0;
        let mut redundant_len = 0;

        while payload.get(primary_header)? & MORE_HEADERS_MASK != 0 {
            let header = payload.get(primary_header..primary_header + REDUNDANT_HEADER_LEN)?;

            redundant_len += usize::from(get_u16(header, 2) & BLOCK_LEN_MASK);
            primary_header += REDUNDANT_HEADER_LEN;
        }

        let primary_block = primary_header + 1 + redundant_len;

        (primary_block <= payload.len()).then_some(Self {
            primary_header,
            primary_block,
        })
    }
}

/// Payload type and data of the primary block. `None` if the payload is not valid.
pub(crate) fn primary_block(payload: &[u8]) -> Option<(u8, &[u8])> {
    let layout = Layout::parse(payload)?;

    Some((
        payload[layout.primary_header] & PAYLOAD_TYPE_MASK,
        &payload[layout.primary_block..],
    ))
}

/// Replaces the payload type of every block. It returns `false` if the payload is not valid or if
/// there is no replacement for any of them, in which case the payload must not be used.
#[must_use]
pub(crate) fn map_payload_types(payload: &mut [u8], map: impl Fn(u8) -> Option<u8>) -> bool {
    let Some(layout) = Layout::parse(payload) else {
        return false;
    };

    for offset in (0..=layout.primary_header).step_by(REDUNDANT_HEADER_LEN) {
        let Some(payload_type) = map(payload[offset] & PAYLOAD_TYPE_MASK) else {
            return false;
        };

        payload[offset] = payload[offset] & MORE_HEADERS_MASK | payload_type & PAYLOAD_TYPE_MASK;
    }

    true
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Payload with the given blocks, being the primary one the last.
    pub(crate) fn red(blocks: &[(u8, &[u8])]) -> Vec<u8> {
        let (primary, redundant) = blocks.split_last().unwrap();
        let mut payload = Vec::new();

        for (payload_type, block) in redundant {
            // The timestamp offset is 960.
            let fields = 960 << 10 | block.len() as u32;

            payload.push(MORE_HEADERS_MASK | payload_type);
            payload.extend_from_slice(&fields.to_be_bytes()[1..]);
        }

        payload.push(primary.0);

        for (_, block) in blocks {
            payload.extend_from_slice(block);
        }

        payload
    }

    #[test]
    fn primary_block_is_found() {
        assert_eq!(
            primary_block(&red(&[(111, &[1, 2])])),
            Some((111, &[1, 2][..]))
        );
        assert_eq!(
            primary_block(&red(&[(111, &[1; 1023]), (112, &[2; 300]), (113, &[3, 4])])),
            Some((113, &[3, 4][..]))
        );
        assert_eq!(
            primary_block(&red(&[(111, &[1]), (111, &[])])),
            Some((111, &[][..]))
        );
    }

    #[test]
    fn payload_types_are_mapped() {
        let mut payload = red(&[(111, &[1; 1023]), (111, &[2]), (112, &[3])]);

        assert!(map_payload_types(&mut payload, |payload_type| Some(
            payload_type - 11
        )));
        assert_eq!(payload, red(&[(100, &[1; 1023]), (100, &[2]), (101, &[3])]));
        assert!(!map_payload_types(&mut payload, |payload_type| {
            (payload_type == 100).then_some(111)
        }));
    }

    #[test]
    fn wrong_payloads_are_rejected() {
        let payload = red(&[(111, &[1, 2, 3]), (111, &[])]);

        for len in 0..payload.len() {
            let mut truncated = payload[..len].to_vec();

            assert_eq!(primary_block(&truncated), None, "len {len}");
            assert!(!map_payload_types(&mut truncated, Some), "len {len}");
        }

        // There is no primary block.
        assert_eq!(primary_block(&[0x80; 100]), None);
    }
}
