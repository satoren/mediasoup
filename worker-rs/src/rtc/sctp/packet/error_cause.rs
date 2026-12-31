//! Error causes of the ABORT and OPERATION-ERROR chunks.

use super::tlv::{self, Tlv};
use crate::logger::ms_warn_tag;
use crate::utils::bytes::{get_u16, get_u32};
use std::fmt;

const MS_CLASS: &str = "RTC::SCTP::ErrorCause";

mod cause_code {
    pub(super) const INVALID_STREAM_IDENTIFIER: u16 = 0x0001;
    pub(super) const MISSING_MANDATORY_PARAMETER: u16 = 0x0002;
    pub(super) const STALE_COOKIE: u16 = 0x0003;
    pub(super) const OUT_OF_RESOURCE: u16 = 0x0004;
    pub(super) const UNRESOLVABLE_ADDRESS: u16 = 0x0005;
    pub(super) const UNRECOGNIZED_CHUNK_TYPE: u16 = 0x0006;
    pub(super) const INVALID_MANDATORY_PARAMETER: u16 = 0x0007;
    pub(super) const UNRECOGNIZED_PARAMETERS: u16 = 0x0008;
    pub(super) const NO_USER_DATA: u16 = 0x0009;
    pub(super) const COOKIE_RECEIVED_WHILE_SHUTTING_DOWN: u16 = 0x000A;
    pub(super) const RESTART_WITH_NEW_ADDRESSES: u16 = 0x000B;
    pub(super) const USER_INITIATED_ABORT: u16 = 0x000C;
    pub(super) const PROTOCOL_VIOLATION: u16 = 0x000D;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ErrorCause<'a> {
    InvalidStreamIdentifier(u16),
    /// Types of the missing parameters.
    MissingMandatoryParameter(Vec<u16>),
    /// Microseconds since the cookie expired.
    StaleCookie(u32),
    OutOfResource,
    UnresolvableAddress(&'a [u8]),
    /// The whole chunk.
    UnrecognizedChunkType(&'a [u8]),
    InvalidMandatoryParameter,
    /// The whole parameters.
    UnrecognizedParameters(&'a [u8]),
    /// TSN of the chunk without data.
    NoUserData(u32),
    CookieReceivedWhileShuttingDown,
    RestartWithNewAddresses(&'a [u8]),
    UserInitiatedAbort(&'a [u8]),
    ProtocolViolation(&'a [u8]),
    Unknown {
        code: u16,
        value: &'a [u8],
    },
}

impl<'a> ErrorCause<'a> {
    pub(super) fn parse(tlv: Tlv<'a>) -> Option<Self> {
        let parsed = Self::parse_value(tlv.item_type(), tlv.value);

        if parsed.is_none() {
            ms_warn_tag!(
                Sctp,
                "ParseStrict",
                "wrong error cause [code:{}, valueLen:{}]",
                tlv.item_type(),
                tlv.value.len()
            );
        }

        parsed
    }

    fn parse_value(code: u16, value: &'a [u8]) -> Option<Self> {
        let has_len = |len: usize| (value.len() == len).then_some(());

        Some(match code {
            cause_code::INVALID_STREAM_IDENTIFIER => {
                has_len(4)?;

                Self::InvalidStreamIdentifier(get_u16(value, 0))
            }
            cause_code::MISSING_MANDATORY_PARAMETER => {
                let (count, types) = value.split_at_checked(4)?;

                // NOTE: Use 64 bits to avoid overflows, see GHSA-p9cq-fqxc-987w.
                if u64::from(get_u32(count, 0)) * 2 != types.len() as u64 {
                    return None;
                }

                Self::MissingMandatoryParameter(
                    types
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|item| get_u16(item, 0))
                        .collect(),
                )
            }
            cause_code::STALE_COOKIE => {
                has_len(4)?;

                Self::StaleCookie(get_u32(value, 0))
            }
            cause_code::OUT_OF_RESOURCE => {
                has_len(0)?;

                Self::OutOfResource
            }
            cause_code::UNRESOLVABLE_ADDRESS => Self::UnresolvableAddress(value),
            cause_code::UNRECOGNIZED_CHUNK_TYPE => Self::UnrecognizedChunkType(value),
            cause_code::INVALID_MANDATORY_PARAMETER => {
                has_len(0)?;

                Self::InvalidMandatoryParameter
            }
            cause_code::UNRECOGNIZED_PARAMETERS => Self::UnrecognizedParameters(value),
            cause_code::NO_USER_DATA => {
                has_len(4)?;

                Self::NoUserData(get_u32(value, 0))
            }
            cause_code::COOKIE_RECEIVED_WHILE_SHUTTING_DOWN => {
                has_len(0)?;

                Self::CookieReceivedWhileShuttingDown
            }
            cause_code::RESTART_WITH_NEW_ADDRESSES => Self::RestartWithNewAddresses(value),
            cause_code::USER_INITIATED_ABORT => Self::UserInitiatedAbort(value),
            cause_code::PROTOCOL_VIOLATION => Self::ProtocolViolation(value),
            _ => Self::Unknown { code, value },
        })
    }

    /// Code and name.
    fn code(&self) -> (u16, &'static str) {
        match self {
            Self::InvalidStreamIdentifier(_) => (
                cause_code::INVALID_STREAM_IDENTIFIER,
                "INVALID-STREAM-IDENTIFIER",
            ),
            Self::MissingMandatoryParameter(_) => (
                cause_code::MISSING_MANDATORY_PARAMETER,
                "MISSING-MANDATORY-PARAMETER",
            ),
            Self::StaleCookie(_) => (cause_code::STALE_COOKIE, "STALE-COOKIE"),
            Self::OutOfResource => (cause_code::OUT_OF_RESOURCE, "OUT-OF-RESOURCE"),
            Self::UnresolvableAddress(_) => {
                (cause_code::UNRESOLVABLE_ADDRESS, "UNRESOLVABLE-ADDRESS")
            }
            Self::UnrecognizedChunkType(_) => (
                cause_code::UNRECOGNIZED_CHUNK_TYPE,
                "UNRECOGNIZED-CHUNK-TYPE",
            ),
            Self::InvalidMandatoryParameter => (
                cause_code::INVALID_MANDATORY_PARAMETER,
                "INVALID-MANDATORY-PARAMETER",
            ),
            Self::UnrecognizedParameters(_) => (
                cause_code::UNRECOGNIZED_PARAMETERS,
                "UNRECOGNIZED-PARAMETERS",
            ),
            Self::NoUserData(_) => (cause_code::NO_USER_DATA, "NO-USER-DATA"),
            Self::CookieReceivedWhileShuttingDown => (
                cause_code::COOKIE_RECEIVED_WHILE_SHUTTING_DOWN,
                "COOKIE-RECEIVED-WHILE-SHUTTING-DOWN",
            ),
            Self::RestartWithNewAddresses(_) => (
                cause_code::RESTART_WITH_NEW_ADDRESSES,
                "RESTART-OF-AN-ASSOCIATION-WITH-NEW-ADDRESSES",
            ),
            Self::UserInitiatedAbort(_) => {
                (cause_code::USER_INITIATED_ABORT, "USER-INITIATED-ABORT")
            }
            Self::ProtocolViolation(_) => (cause_code::PROTOCOL_VIOLATION, "PROTOCOL-VIOLATION"),
            Self::Unknown { code, .. } => (*code, "UNKNOWN"),
        }
    }

    /// Writes the error cause with its padding, and returns the length of the latter.
    pub(super) fn write(&self, out: &mut Vec<u8>) -> usize {
        let (code, _) = self.code();

        tlv::write(out, code, |out| {
            match self {
                Self::InvalidStreamIdentifier(stream_id) => {
                    out.extend(stream_id.to_be_bytes());
                    out.extend([0; 2]);
                }
                Self::MissingMandatoryParameter(types) => {
                    out.extend((types.len() as u32).to_be_bytes());
                    out.extend(types.iter().flat_map(|item| item.to_be_bytes()));
                }
                Self::StaleCookie(value) | Self::NoUserData(value) => {
                    out.extend(value.to_be_bytes());
                }
                Self::UnresolvableAddress(value)
                | Self::UnrecognizedChunkType(value)
                | Self::UnrecognizedParameters(value)
                | Self::RestartWithNewAddresses(value)
                | Self::UserInitiatedAbort(value)
                | Self::ProtocolViolation(value)
                | Self::Unknown { value, .. } => out.extend(*value),
                Self::OutOfResource
                | Self::InvalidMandatoryParameter
                | Self::CookieReceivedWhileShuttingDown => (),
            }

            0
        })
    }

    /// Text for the logs with the given error causes.
    pub(crate) fn join(error_causes: &[Self]) -> String {
        error_causes
            .iter()
            .map(Self::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl fmt::Display for ErrorCause<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (code, name) = self.code();

        write!(f, "{name} ({code})")?;

        match self {
            Self::InvalidStreamIdentifier(stream_id) => write!(f, " stream:{stream_id}"),
            Self::MissingMandatoryParameter(types) => write!(f, " types:{types:?}"),
            Self::StaleCookie(staleness) => write!(f, " staleness:{staleness}"),
            Self::NoUserData(tsn) => write!(f, " tsn:\"{tsn}\""),
            Self::UserInitiatedAbort(reason) if !reason.is_empty() => {
                write!(f, " reason:\"{}\"", String::from_utf8_lossy(reason))
            }
            Self::ProtocolViolation(info) if !info.is_empty() => {
                write!(f, " info:\"{}\"", String::from_utf8_lossy(info))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &[u8]) -> Option<Vec<ErrorCause<'_>>> {
        tlv::parse_all(data, ErrorCause::parse)
    }

    #[test]
    fn parse_write_and_print() {
        let cases: &[(&[u8], ErrorCause<'_>, &str)] = &[
            (
                &[0, 1, 0, 8, 0, 9, 0, 0],
                ErrorCause::InvalidStreamIdentifier(9),
                "INVALID-STREAM-IDENTIFIER (1) stream:9",
            ),
            (
                &[0, 2, 0, 14, 0, 0, 0, 3, 0, 5, 0, 6, 0, 7, 0, 0],
                ErrorCause::MissingMandatoryParameter(vec![5, 6, 7]),
                "MISSING-MANDATORY-PARAMETER (2) types:[5, 6, 7]",
            ),
            (
                &[0, 3, 0, 8, 0, 0, 1, 0],
                ErrorCause::StaleCookie(256),
                "STALE-COOKIE (3) staleness:256",
            ),
            (
                &[0, 4, 0, 4],
                ErrorCause::OutOfResource,
                "OUT-OF-RESOURCE (4)",
            ),
            (
                &[0, 5, 0, 5, 1, 0, 0, 0],
                ErrorCause::UnresolvableAddress(&[1]),
                "UNRESOLVABLE-ADDRESS (5)",
            ),
            (
                &[0, 6, 0, 8, 0xFF, 0, 0, 4],
                ErrorCause::UnrecognizedChunkType(&[0xFF, 0, 0, 4]),
                "UNRECOGNIZED-CHUNK-TYPE (6)",
            ),
            (
                &[0, 7, 0, 4],
                ErrorCause::InvalidMandatoryParameter,
                "INVALID-MANDATORY-PARAMETER (7)",
            ),
            (
                &[0, 8, 0, 8, 1, 2, 3, 4],
                ErrorCause::UnrecognizedParameters(&[1, 2, 3, 4]),
                "UNRECOGNIZED-PARAMETERS (8)",
            ),
            (
                &[0, 9, 0, 8, 0, 0, 0, 5],
                ErrorCause::NoUserData(5),
                "NO-USER-DATA (9) tsn:\"5\"",
            ),
            (
                &[0, 10, 0, 4],
                ErrorCause::CookieReceivedWhileShuttingDown,
                "COOKIE-RECEIVED-WHILE-SHUTTING-DOWN (10)",
            ),
            (
                &[0, 11, 0, 4],
                ErrorCause::RestartWithNewAddresses(&[]),
                "RESTART-OF-AN-ASSOCIATION-WITH-NEW-ADDRESSES (11)",
            ),
            (
                &[0, 12, 0, 6, b'h', b'i', 0, 0],
                ErrorCause::UserInitiatedAbort(b"hi"),
                "USER-INITIATED-ABORT (12) reason:\"hi\"",
            ),
            (
                &[0, 13, 0, 6, b'h', b'i', 0, 0],
                ErrorCause::ProtocolViolation(b"hi"),
                "PROTOCOL-VIOLATION (13) info:\"hi\"",
            ),
            (
                &[0, 13, 0, 4],
                ErrorCause::ProtocolViolation(&[]),
                "PROTOCOL-VIOLATION (13)",
            ),
            (
                &[9, 0, 0, 5, 1, 0, 0, 0],
                ErrorCause::Unknown {
                    code: 0x0900,
                    value: &[1],
                },
                "UNKNOWN (2304)",
            ),
        ];

        for (data, error_cause, text) in cases {
            let mut out = Vec::new();

            error_cause.write(&mut out);
            assert_eq!(out, *data);
            assert_eq!(parse(data).unwrap(), std::slice::from_ref(error_cause));
            assert_eq!(error_cause.to_string(), *text);
        }

        assert_eq!(ErrorCause::join(&[]), "");
        assert_eq!(
            ErrorCause::join(&[ErrorCause::OutOfResource, ErrorCause::NoUserData(1)]),
            "OUT-OF-RESOURCE (4), NO-USER-DATA (9) tsn:\"1\""
        );
    }

    #[test]
    fn wrong_error_causes() {
        for data in [
            &[0, 1, 0, 4][..],
            &[0, 1, 0, 7, 0x30, 0x39, 0, 0],
            &[0, 1, 0, 9, 0x30, 0x39, 0, 0, 1, 0, 0, 0],
            &[0, 1, 0, 8],
            &[0, 2, 0, 4],
            &[0, 2, 0, 14, 0, 0, 0, 2, 0, 5, 0, 6, 0, 9, 0, 0],
            &[0, 2, 0, 8, 0, 0, 0, 2],
            &[0, 2, 0, 10, 0, 0, 0, 2, 0, 5, 0, 0],
            // The count overflows if multiplied with 32 bits.
            &[0, 2, 0, 10, 0x80, 0, 0, 1, 0, 5, 0, 0],
            &[0, 3, 0, 4],
            &[0, 3, 0, 7, 1, 2, 3, 0],
            &[0, 3, 0, 9, 1, 2, 3, 4, 5, 0, 0, 0],
            &[0, 4, 0, 5, 1, 0, 0, 0],
            &[0, 4, 0, 8, 0, 0, 0, 0],
            &[0, 7, 0, 8, 0, 0, 0, 0],
            &[0, 9, 0, 4],
            &[0, 9, 0, 7, 1, 2, 3, 0],
            &[0, 9, 0, 9, 1, 2, 3, 4, 5, 0, 0, 0],
            // No space for the announced length.
            &[0, 6, 0, 7, 1, 2],
            &[0, 13, 0, 9, 1, 2, 3, 4],
            &[0xC0, 7, 0, 3, 1, 2, 3, 4],
            &[0, 10, 0, 5, 0, 0, 0, 0],
        ] {
            assert_eq!(parse(data), None, "{data:?}");
        }
    }
}
