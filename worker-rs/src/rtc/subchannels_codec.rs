//! Encodes the subchannels of a message at the beginning of its payload, so that they travel within
//! the SCTP message between pipe transports.
//!
//! ```text
//!  0                   1                   2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                       Magic Token (1/2)                       |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                     Magic Token (2/2)                     |R|I|
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |        subchannelsCount       |          Subchannel 0         |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                              ...                              |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |         Subchannel N-2        |          Subchannel N-1       |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |  requiredSubchannel (if R=1)  |   ignoredSubchannel (if I=1)  |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! ```

use crate::logger::ms_error;
use crate::utils::bytes::{get_u16, get_u64};

const MS_CLASS: &str = "RTC::SubchannelsCodec";

/// Its first byte cannot start a valid UTF-8 string, so a text message never has it, and it is very
/// improbable in a binary one.
const MAGIC_TOKEN: u64 = 0xA5F0_9CB3_D6E1_F28C;
const REQUIRED_SUBCHANNEL_FLAG: u64 = 0x2;
const IGNORED_SUBCHANNEL_FLAG: u64 = 0x1;
/// Magic Token and number of subchannels.
const MIN_HEADER_LEN: usize = 8 + 2;

/// Maximum length of what is prepended to the payload.
pub(crate) const MAX_HEADER_LEN: usize = MIN_HEADER_LEN + 0xFFFF * 2 + 2 + 2;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Subchannels {
    pub(crate) subchannels: Vec<u16>,
    pub(crate) required_subchannel: Option<u16>,
    pub(crate) ignored_subchannel: Option<u16>,
}

impl Subchannels {
    /// Prepends the subchannels to the payload. Returns `false`, without changing it, if there is
    /// nothing to encode or if there are too many.
    pub(crate) fn encode(&self, payload: &mut Vec<u8>) -> bool {
        if *self == Self::default() {
            return false;
        }

        let Ok(count) = u16::try_from(self.subchannels.len()) else {
            ms_error!(
                "EncodeSubchannels",
                "too many subchannels to encode [count:{}]",
                self.subchannels.len()
            );

            return false;
        };
        let mut magic_token = MAGIC_TOKEN;

        if self.required_subchannel.is_some() {
            magic_token |= REQUIRED_SUBCHANNEL_FLAG;
        }

        if self.ignored_subchannel.is_some() {
            magic_token |= IGNORED_SUBCHANNEL_FLAG;
        }

        let mut header = Vec::with_capacity(MIN_HEADER_LEN + self.subchannels.len() * 2 + 4);

        header.extend(magic_token.to_be_bytes());
        header.extend(count.to_be_bytes());
        header.extend(
            self.subchannels
                .iter()
                .chain(&self.required_subchannel)
                .chain(&self.ignored_subchannel)
                .flat_map(|subchannel| subchannel.to_be_bytes()),
        );
        payload.splice(..0, header);

        true
    }

    /// If the payload has encoded subchannels removes them from it and returns them.
    pub(crate) fn decode(payload: &mut Vec<u8>) -> Option<Self> {
        if payload.len() < MIN_HEADER_LEN {
            return None;
        }

        let magic_token = get_u64(payload, 0);
        let has_flag = |flag| usize::from(magic_token & flag != 0);

        if magic_token & !(REQUIRED_SUBCHANNEL_FLAG | IGNORED_SUBCHANNEL_FLAG) != MAGIC_TOKEN {
            return None;
        }

        let subchannels_end = MIN_HEADER_LEN + usize::from(get_u16(payload, 8)) * 2;
        let required_subchannel_end = subchannels_end + has_flag(REQUIRED_SUBCHANNEL_FLAG) * 2;
        let header_len = required_subchannel_end + has_flag(IGNORED_SUBCHANNEL_FLAG) * 2;

        if payload.len() < header_len {
            return None;
        }

        let read = |start, end| {
            payload[start..end]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|subchannel| get_u16(subchannel, 0))
        };
        let subchannels = Self {
            subchannels: read(MIN_HEADER_LEN, subchannels_end).collect(),
            required_subchannel: read(subchannels_end, required_subchannel_end).next(),
            ignored_subchannel: read(required_subchannel_end, header_len).next(),
        };

        payload.drain(..header_len);

        Some(subchannels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD: &[u8] = b"hello";

    #[test]
    fn encode_and_decode() {
        for (subchannels, required_subchannel, ignored_subchannel, header) in [
            (
                vec![1, 0x0203],
                None,
                None,
                &[
                    0xA5, 0xF0, 0x9C, 0xB3, 0xD6, 0xE1, 0xF2, 0x8C, 0, 2, 0, 1, 2, 3,
                ][..],
            ),
            (
                vec![1],
                Some(2),
                Some(3),
                &[
                    0xA5, 0xF0, 0x9C, 0xB3, 0xD6, 0xE1, 0xF2, 0x8F, 0, 1, 0, 1, 0, 2, 0, 3,
                ],
            ),
            (
                vec![],
                Some(2),
                None,
                &[0xA5, 0xF0, 0x9C, 0xB3, 0xD6, 0xE1, 0xF2, 0x8E, 0, 0, 0, 2],
            ),
            (
                vec![],
                None,
                Some(3),
                &[0xA5, 0xF0, 0x9C, 0xB3, 0xD6, 0xE1, 0xF2, 0x8D, 0, 0, 0, 3],
            ),
        ] {
            let subchannels = Subchannels {
                subchannels,
                required_subchannel,
                ignored_subchannel,
            };

            for content in [PAYLOAD, &[]] {
                let mut payload = content.to_vec();

                assert!(subchannels.encode(&mut payload));
                assert_eq!(payload, [header, content].concat());
                assert_eq!(Subchannels::decode(&mut payload), Some(subchannels.clone()));
                assert_eq!(payload, content);
            }
        }
    }

    #[test]
    fn number_of_subchannels() {
        let mut subchannels = Subchannels {
            subchannels: vec![7; 0xFFFF],
            required_subchannel: Some(1),
            ignored_subchannel: Some(2),
        };
        let mut payload = PAYLOAD.to_vec();

        assert!(subchannels.encode(&mut payload));
        assert_eq!(payload.len(), MAX_HEADER_LEN + PAYLOAD.len());
        assert_eq!(Subchannels::decode(&mut payload).unwrap(), subchannels);

        subchannels.subchannels.push(7);
        assert!(!subchannels.encode(&mut payload));
        assert!(!Subchannels::default().encode(&mut payload));
        assert_eq!(payload, PAYLOAD);
    }

    #[test]
    fn payloads_without_subchannels() {
        let encoded = [
            0xA5, 0xF0, 0x9C, 0xB3, 0xD6, 0xE1, 0xF2, 0x8F, 0, 1, 0, 1, 0, 2, 0, 3,
        ];
        let mut wrong_token = encoded;

        wrong_token[7] = 0x8B;

        // Any truncated one is not valid.
        for payload in (0..encoded.len())
            .map(|len| &encoded[..len])
            .chain([PAYLOAD, &wrong_token])
        {
            let mut decoded_payload = payload.to_vec();

            assert_eq!(Subchannels::decode(&mut decoded_payload), None);
            assert_eq!(decoded_payload, payload);
        }
    }
}
