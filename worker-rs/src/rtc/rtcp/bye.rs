//! Goodbye (RFC 3550).

use super::{RtcpPacket, BYE};
use crate::utils::bytes;

/// The source count has 5 bits.
pub(crate) const MAX_SSRCS: usize = 31;
const MAX_REASON_LEN: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Bye {
    /// Up to [`MAX_SSRCS`], the remaining ones are not serialized.
    pub(crate) ssrcs: Vec<u32>,
    /// Truncated to 255 bytes when serialized.
    pub(crate) reason: Option<Vec<u8>>,
}

impl Bye {
    pub(super) fn parse(count: u8, content: &[u8]) -> Option<Self> {
        let (ssrcs, reason) = content.split_at_checked(usize::from(count) * 4)?;
        let reason = match reason.split_first() {
            Some((len, reason)) => {
                let len = usize::from(*len);

                // The reason is padded to 4 bytes and it must be at the end.
                if bytes::pad_to_4_bytes(1 + len) != 1 + reason.len() {
                    return None;
                }

                Some(reason[..len].to_vec())
            }
            None => None,
        };

        Some(Self {
            ssrcs: (0..usize::from(count))
                .map(|idx| bytes::get_u32(ssrcs, idx * 4))
                .collect(),
            reason,
        })
    }

    fn valid_ssrcs(&self) -> &[u32] {
        &self.ssrcs[..self.ssrcs.len().min(MAX_SSRCS)]
    }

    fn valid_reason(&self) -> Option<&[u8]> {
        self.reason
            .as_ref()
            .map(|reason| &reason[..reason.len().min(MAX_REASON_LEN)])
    }
}

impl RtcpPacket for Bye {
    fn packet_type(&self) -> u8 {
        BYE
    }

    fn count(&self) -> u8 {
        self.valid_ssrcs().len() as u8
    }

    fn content_len(&self) -> usize {
        self.valid_ssrcs().len() * 4
            + self
                .valid_reason()
                .map_or(0, |reason| bytes::pad_to_4_bytes(1 + reason.len()))
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        super::write_u32s(out, self.valid_ssrcs());

        if let Some(reason) = self.valid_reason() {
            let len = 1 + reason.len();

            out.push(reason.len() as u8);
            out.extend_from_slice(reason);
            out.resize(out.len() + bytes::pad_to_4_bytes(len) - len, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    fn bye(ssrcs: &[u32], reason: Option<&[u8]>) -> Bye {
        Bye {
            ssrcs: ssrcs.to_vec(),
            reason: reason.map(<[u8]>::to_vec),
        }
    }

    #[test]
    fn round_trip() {
        check_round_trip(bye(&[], None), &[0x80, 203, 0, 0]);
        check_round_trip(
            bye(&[1_111_111, 2_222_222], Some(b"foobar")),
            &[
                0x82, 203, 0, 4, 0, 0x10, 0xF4, 0x47, 0, 0x21, 0xE8, 0x8E, 6, b'f', b'o', b'o',
                b'b', b'a', b'r', 0,
            ],
        );
        // Without padding.
        check_round_trip(
            bye(&[], Some(b"foo")),
            &[0x80, 203, 0, 1, 3, b'f', b'o', b'o'],
        );
        check_round_trip(bye(&[], Some(b"")), &[0x80, 203, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn limits() {
        let packet = bye(&[1; 40], Some(&[b'a'; 300]));
        let (parsed, len) = Packet::parse(&packet.to_vec()).unwrap();

        assert_eq!(len, packet.len());
        assert_eq!(parsed, bye(&[1; 31], Some(&[b'a'; 255])).into());
    }

    #[test]
    fn malformed() {
        for data in [
            // Too long reason.
            &[0x80, 203, 0, 1, 4, b'f', b'o', b'o'][..],
            // Something after the reason.
            &[0x80, 203, 0, 2, 3, b'f', b'o', b'o', 0, 0, 0, 0],
            &[0x81, 203, 0, 0],
        ] {
            assert_eq!(Packet::parse(data), None);
        }
    }
}
