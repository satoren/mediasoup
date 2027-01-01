//! Parameters of the INIT, INIT-ACK, HEARTBEAT-REQUEST, HEARTBEAT-ACK and RE-CONFIG chunks.

use super::tlv::{self, Tlv};
use crate::logger::ms_warn_tag;
use crate::rtc::sctp::types::ZeroChecksumMethod;
use crate::utils::bytes::{get_u16, get_u32};

const MS_CLASS: &str = "RTC::SCTP::Parameter";

pub(super) mod parameter_type {
    pub(crate) const HEARTBEAT_INFO: u16 = 0x0001;
    pub(super) const IPV4_ADDRESS: u16 = 0x0005;
    pub(super) const IPV6_ADDRESS: u16 = 0x0006;
    pub(super) const STATE_COOKIE: u16 = 0x0007;
    pub(super) const UNRECOGNIZED_PARAMETER: u16 = 0x0008;
    pub(super) const COOKIE_PRESERVATIVE: u16 = 0x0009;
    pub(super) const SUPPORTED_ADDRESS_TYPES: u16 = 0x000C;
    /// RFC 6525, same as the following ones.
    pub(super) const OUTGOING_SSN_RESET_REQUEST: u16 = 0x000D;
    pub(super) const INCOMING_SSN_RESET_REQUEST: u16 = 0x000E;
    pub(super) const SSN_TSN_RESET_REQUEST: u16 = 0x000F;
    pub(super) const RECONFIGURATION_RESPONSE: u16 = 0x0010;
    pub(super) const ADD_OUTGOING_STREAMS_REQUEST: u16 = 0x0011;
    pub(super) const ADD_INCOMING_STREAMS_REQUEST: u16 = 0x0012;
    /// RFC 9653.
    pub(super) const ZERO_CHECKSUM_ACCEPTABLE: u16 = 0x8001;
    /// RFC 5061.
    pub(super) const SUPPORTED_EXTENSIONS: u16 = 0x8008;
    /// RFC 3758.
    pub(super) const FORWARD_TSN_SUPPORTED: u16 = 0xC000;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Parameter<'a> {
    HeartbeatInfo(&'a [u8]),
    Ipv4Address([u8; 4]),
    Ipv6Address([u8; 16]),
    StateCookie(&'a [u8]),
    /// Sent back by the peer because it does not know it.
    Unrecognized(&'a [u8]),
    /// Suggested increment of the life span of the cookie, in milliseconds.
    CookiePreservative(u32),
    SupportedAddressTypes(Vec<u16>),
    OutgoingSsnResetRequest(OutgoingSsnResetRequest),
    IncomingSsnResetRequest {
        request_seq: u32,
        stream_ids: Vec<u16>,
    },
    SsnTsnResetRequest {
        request_seq: u32,
    },
    ReconfigurationResponse(ReconfigurationResponse),
    AddOutgoingStreamsRequest {
        request_seq: u32,
        number_of_new_streams: u16,
    },
    AddIncomingStreamsRequest {
        request_seq: u32,
        number_of_new_streams: u16,
    },
    ZeroChecksumAcceptable(ZeroChecksumMethod),
    /// Types of chunks.
    SupportedExtensions(&'a [u8]),
    ForwardTsnSupported,
    Unknown {
        parameter_type: u16,
        value: &'a [u8],
    },
}

/// The sender wants to reset its outgoing streams, or all of them if none is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutgoingSsnResetRequest {
    pub(crate) request_seq: u32,
    pub(crate) response_seq: u32,
    /// Everything up to this TSN must be received before resetting the streams.
    pub(crate) sender_last_assigned_tsn: u32,
    pub(crate) stream_ids: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReconfigurationResponse {
    pub(crate) response_seq: u32,
    /// The value itself if it is unknown.
    pub(crate) result: Result<ReconfigurationResult, u32>,
    /// Next TSN of the sender and of the receiver.
    pub(crate) next_tsns: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum ReconfigurationResult {
    SuccessNothingToDo = 0,
    SuccessPerformed = 1,
    Denied = 2,
    ErrorWrongSsn = 3,
    ErrorRequestAlreadyInProgress = 4,
    ErrorBadSequenceNumber = 5,
    InProgress = 6,
}

impl ReconfigurationResult {
    const VALUES: [Self; 7] = [
        Self::SuccessNothingToDo,
        Self::SuccessPerformed,
        Self::Denied,
        Self::ErrorWrongSsn,
        Self::ErrorRequestAlreadyInProgress,
        Self::ErrorBadSequenceNumber,
        Self::InProgress,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SuccessNothingToDo => "SUCCESS_NOTHING_TO_DO",
            Self::SuccessPerformed => "SUCCESS_PERFORMED",
            Self::Denied => "DENIED",
            Self::ErrorWrongSsn => "ERROR_WRONG_SSN",
            Self::ErrorRequestAlreadyInProgress => "ERROR_REQUEST_ALREADY_IN_PROGRESS",
            Self::ErrorBadSequenceNumber => "ERROR_BAD_SEQUENCE_NUMBER",
            Self::InProgress => "IN_PROGRESS",
        }
    }
}

impl OutgoingSsnResetRequest {
    /// Number of streams that fit in a parameter of the given length, which must be multiple of 4
    /// since it includes the padding.
    pub(crate) const fn max_streams_for(len: usize) -> usize {
        len.saturating_sub(16) / 2
    }
}

impl ReconfigurationResponse {
    pub(crate) fn new(response_seq: u32, result: ReconfigurationResult) -> Self {
        Self {
            response_seq,
            result: Ok(result),
            next_tsns: None,
        }
    }
}

/// Reads all 16 bits numbers in the given data.
fn parse_u16_list(data: &[u8]) -> Option<Vec<u16>> {
    data.len().is_multiple_of(2).then(|| {
        data.as_chunks::<2>()
            .0
            .iter()
            .map(|item| get_u16(item, 0))
            .collect()
    })
}

impl<'a> Parameter<'a> {
    pub(super) fn parse(tlv: Tlv<'a>) -> Option<Self> {
        let parsed = Self::parse_value(tlv.item_type(), tlv.value);

        if parsed.is_none() {
            ms_warn_tag!(
                Sctp,
                "ParseStrict",
                "wrong parameter [type:{}, valueLen:{}]",
                tlv.item_type(),
                tlv.value.len()
            );
        }

        parsed
    }

    fn parse_value(parameter_type: u16, value: &'a [u8]) -> Option<Self> {
        let has_len = |len| value.len() == len;

        Some(match parameter_type {
            parameter_type::HEARTBEAT_INFO => Self::HeartbeatInfo(value),
            parameter_type::IPV4_ADDRESS => Self::Ipv4Address(value.try_into().ok()?),
            parameter_type::IPV6_ADDRESS => Self::Ipv6Address(value.try_into().ok()?),
            parameter_type::STATE_COOKIE => Self::StateCookie(value),
            parameter_type::UNRECOGNIZED_PARAMETER => Self::Unrecognized(value),
            parameter_type::COOKIE_PRESERVATIVE if has_len(4) => {
                Self::CookiePreservative(get_u32(value, 0))
            }
            parameter_type::SUPPORTED_ADDRESS_TYPES => {
                Self::SupportedAddressTypes(parse_u16_list(value)?)
            }
            parameter_type::OUTGOING_SSN_RESET_REQUEST if value.len() >= 12 => {
                Self::OutgoingSsnResetRequest(OutgoingSsnResetRequest {
                    request_seq: get_u32(value, 0),
                    response_seq: get_u32(value, 4),
                    sender_last_assigned_tsn: get_u32(value, 8),
                    stream_ids: parse_u16_list(&value[12..])?,
                })
            }
            parameter_type::INCOMING_SSN_RESET_REQUEST if value.len() >= 4 => {
                Self::IncomingSsnResetRequest {
                    request_seq: get_u32(value, 0),
                    stream_ids: parse_u16_list(&value[4..])?,
                }
            }
            parameter_type::SSN_TSN_RESET_REQUEST if has_len(4) => Self::SsnTsnResetRequest {
                request_seq: get_u32(value, 0),
            },
            parameter_type::RECONFIGURATION_RESPONSE if has_len(8) || has_len(16) => {
                let result = get_u32(value, 4);

                Self::ReconfigurationResponse(ReconfigurationResponse {
                    response_seq: get_u32(value, 0),
                    result: ReconfigurationResult::VALUES
                        .into_iter()
                        .find(|value| *value as u32 == result)
                        .ok_or(result),
                    next_tsns: has_len(16).then(|| (get_u32(value, 8), get_u32(value, 12))),
                })
            }
            parameter_type::ADD_OUTGOING_STREAMS_REQUEST if has_len(8) => {
                Self::AddOutgoingStreamsRequest {
                    request_seq: get_u32(value, 0),
                    number_of_new_streams: get_u16(value, 4),
                }
            }
            parameter_type::ADD_INCOMING_STREAMS_REQUEST if has_len(8) => {
                Self::AddIncomingStreamsRequest {
                    request_seq: get_u32(value, 0),
                    number_of_new_streams: get_u16(value, 4),
                }
            }
            parameter_type::ZERO_CHECKSUM_ACCEPTABLE if has_len(4) => {
                Self::ZeroChecksumAcceptable(ZeroChecksumMethod::from_u32(get_u32(value, 0)))
            }
            parameter_type::SUPPORTED_EXTENSIONS => Self::SupportedExtensions(value),
            parameter_type::FORWARD_TSN_SUPPORTED if has_len(0) => Self::ForwardTsnSupported,
            parameter_type::COOKIE_PRESERVATIVE
            | parameter_type::OUTGOING_SSN_RESET_REQUEST
            | parameter_type::INCOMING_SSN_RESET_REQUEST
            | parameter_type::SSN_TSN_RESET_REQUEST
            | parameter_type::RECONFIGURATION_RESPONSE
            | parameter_type::ADD_OUTGOING_STREAMS_REQUEST
            | parameter_type::ADD_INCOMING_STREAMS_REQUEST
            | parameter_type::ZERO_CHECKSUM_ACCEPTABLE
            | parameter_type::FORWARD_TSN_SUPPORTED => return None,
            _ => Self::Unknown {
                parameter_type,
                value,
            },
        })
    }

    /// Writes the parameter with its padding, and returns the length of the latter.
    pub(super) fn write(&self, out: &mut Vec<u8>) -> usize {
        match self {
            Self::HeartbeatInfo(value) => {
                tlv::write_bytes(out, parameter_type::HEARTBEAT_INFO, value)
            }
            Self::Ipv4Address(ip) => tlv::write_bytes(out, parameter_type::IPV4_ADDRESS, ip),
            Self::Ipv6Address(ip) => tlv::write_bytes(out, parameter_type::IPV6_ADDRESS, ip),
            Self::StateCookie(value) => tlv::write_bytes(out, parameter_type::STATE_COOKIE, value),
            Self::Unrecognized(value) => {
                tlv::write_bytes(out, parameter_type::UNRECOGNIZED_PARAMETER, value)
            }
            Self::CookiePreservative(increment) => tlv::write_bytes(
                out,
                parameter_type::COOKIE_PRESERVATIVE,
                &increment.to_be_bytes(),
            ),
            Self::SupportedAddressTypes(types) => {
                write_numbers(out, parameter_type::SUPPORTED_ADDRESS_TYPES, &[], types)
            }
            Self::OutgoingSsnResetRequest(request) => write_numbers(
                out,
                parameter_type::OUTGOING_SSN_RESET_REQUEST,
                &[
                    request.request_seq,
                    request.response_seq,
                    request.sender_last_assigned_tsn,
                ],
                &request.stream_ids,
            ),
            Self::IncomingSsnResetRequest {
                request_seq,
                stream_ids,
            } => write_numbers(
                out,
                parameter_type::INCOMING_SSN_RESET_REQUEST,
                &[*request_seq],
                stream_ids,
            ),
            Self::SsnTsnResetRequest { request_seq } => write_numbers(
                out,
                parameter_type::SSN_TSN_RESET_REQUEST,
                &[*request_seq],
                &[],
            ),
            Self::ReconfigurationResponse(response) => {
                let result = match response.result {
                    Ok(result) => result as u32,
                    Err(result) => result,
                };
                let (next_tsns, len) = match response.next_tsns {
                    Some((sender, receiver)) => ([sender, receiver], 2),
                    None => ([0; 2], 0),
                };
                let numbers = [response.response_seq, result, next_tsns[0], next_tsns[1]];

                write_numbers(
                    out,
                    parameter_type::RECONFIGURATION_RESPONSE,
                    &numbers[..2 + len],
                    &[],
                )
            }
            Self::AddOutgoingStreamsRequest {
                request_seq,
                number_of_new_streams,
            } => write_numbers(
                out,
                parameter_type::ADD_OUTGOING_STREAMS_REQUEST,
                &[*request_seq],
                &[*number_of_new_streams, 0],
            ),
            Self::AddIncomingStreamsRequest {
                request_seq,
                number_of_new_streams,
            } => write_numbers(
                out,
                parameter_type::ADD_INCOMING_STREAMS_REQUEST,
                &[*request_seq],
                &[*number_of_new_streams, 0],
            ),
            Self::ZeroChecksumAcceptable(method) => write_numbers(
                out,
                parameter_type::ZERO_CHECKSUM_ACCEPTABLE,
                &[*method as u32],
                &[],
            ),
            Self::SupportedExtensions(value) => {
                tlv::write_bytes(out, parameter_type::SUPPORTED_EXTENSIONS, value)
            }
            Self::ForwardTsnSupported => {
                tlv::write_bytes(out, parameter_type::FORWARD_TSN_SUPPORTED, &[])
            }
            Self::Unknown {
                parameter_type,
                value,
            } => tlv::write_bytes(out, *parameter_type, value),
        }
    }

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();

        self.write(&mut out);

        out
    }
}

fn write_numbers(
    out: &mut Vec<u8>,
    parameter_type: u16,
    numbers_32: &[u32],
    numbers_16: &[u16],
) -> usize {
    tlv::write(out, parameter_type, |out| {
        out.extend(numbers_32.iter().flat_map(|number| number.to_be_bytes()));
        out.extend(numbers_16.iter().flat_map(|number| number.to_be_bytes()));

        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &[u8]) -> Option<Vec<Parameter<'_>>> {
        tlv::parse_all(data, Parameter::parse)
    }

    #[test]
    fn parse_and_write() {
        let cases: &[(&[u8], Parameter<'_>)] = &[
            (
                &[0, 1, 0, 7, 1, 2, 3, 0],
                Parameter::HeartbeatInfo(&[1, 2, 3]),
            ),
            (
                &[0, 5, 0, 8, 1, 2, 3, 4],
                Parameter::Ipv4Address([1, 2, 3, 4]),
            ),
            (
                &[0, 6, 0, 20, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9],
                Parameter::Ipv6Address([9; 16]),
            ),
            (&[0, 7, 0, 5, 1, 0, 0, 0], Parameter::StateCookie(&[1])),
            (&[0, 7, 0, 4], Parameter::StateCookie(&[])),
            (&[0, 8, 0, 6, 1, 2, 0, 0], Parameter::Unrecognized(&[1, 2])),
            (&[0, 9, 0, 8, 0, 0, 0, 1], Parameter::CookiePreservative(1)),
            (
                &[0, 12, 0, 10, 0, 5, 0, 6, 0, 7, 0, 0],
                Parameter::SupportedAddressTypes(vec![5, 6, 7]),
            ),
            (
                &[0, 13, 0, 18, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 4, 0, 0],
                Parameter::OutgoingSsnResetRequest(OutgoingSsnResetRequest {
                    request_seq: 1,
                    response_seq: 2,
                    sender_last_assigned_tsn: 3,
                    stream_ids: vec![4],
                }),
            ),
            (
                &[0, 14, 0, 12, 0, 0, 0, 1, 0, 2, 0, 3],
                Parameter::IncomingSsnResetRequest {
                    request_seq: 1,
                    stream_ids: vec![2, 3],
                },
            ),
            (
                &[0, 15, 0, 8, 0, 0, 0, 1],
                Parameter::SsnTsnResetRequest { request_seq: 1 },
            ),
            (
                &[0, 16, 0, 12, 0, 0, 0, 1, 0, 0, 0, 6],
                Parameter::ReconfigurationResponse(ReconfigurationResponse::new(
                    1,
                    ReconfigurationResult::InProgress,
                )),
            ),
            (
                &[0, 16, 0, 20, 0, 0, 0, 1, 0, 0, 0, 7, 0, 0, 0, 3, 0, 0, 0, 4],
                Parameter::ReconfigurationResponse(ReconfigurationResponse {
                    response_seq: 1,
                    result: Err(7),
                    next_tsns: Some((3, 4)),
                }),
            ),
            (
                &[0, 17, 0, 12, 0, 0, 0, 1, 0, 2, 0, 0],
                Parameter::AddOutgoingStreamsRequest {
                    request_seq: 1,
                    number_of_new_streams: 2,
                },
            ),
            (
                &[0, 18, 0, 12, 0, 0, 0, 1, 0, 2, 0, 0],
                Parameter::AddIncomingStreamsRequest {
                    request_seq: 1,
                    number_of_new_streams: 2,
                },
            ),
            (
                &[0x80, 1, 0, 8, 0xFF, 0xFF, 0xFF, 0xFE],
                Parameter::ZeroChecksumAcceptable(ZeroChecksumMethod::TrustedNetwork),
            ),
            (
                &[0x80, 8, 0, 6, 0x82, 0xC0, 0, 0],
                Parameter::SupportedExtensions(&[0x82, 0xC0]),
            ),
            (&[0xC0, 0, 0, 4], Parameter::ForwardTsnSupported),
            (
                &[0x99, 9, 0, 5, 1, 0, 0, 0],
                Parameter::Unknown {
                    parameter_type: 0x9909,
                    value: &[1],
                },
            ),
        ];

        for (data, parameter) in cases {
            assert_eq!(parameter.to_bytes(), *data);
            assert_eq!(parse(data).unwrap(), std::slice::from_ref(parameter));
        }

        // All together.
        let data = cases.iter().flat_map(|(data, _)| *data).copied();
        let data = data.collect::<Vec<_>>();

        assert_eq!(parse(&data).unwrap().len(), cases.len());
    }

    #[test]
    fn wrong_parameters() {
        for data in [
            &[0, 1, 0, 3][..],
            &[0, 5, 0, 4],
            &[0, 5, 0, 7, 1, 2, 3, 0],
            &[0, 5, 0, 9, 1, 2, 3, 4, 5, 0, 0, 0],
            &[0, 5, 0, 8],
            &[0, 6, 0, 8, 1, 2, 3, 4],
            &[0, 6, 0, 19, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 0],
            &[
                0, 6, 0, 21, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 0, 0, 0,
            ],
            &[0, 9, 0, 7, 1, 2, 3, 4],
            &[0, 9, 0, 9, 1, 2, 3, 4, 5, 0, 0, 0],
            &[0, 1, 0, 11, 1, 2, 3, 4],
            &[0xC0, 7, 0, 3, 1, 2, 3, 4],
            &[0xC0, 7, 0, 11, 1, 2, 3, 4],
            &[0, 16, 0, 20, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1],
            &[0, 9, 0, 4],
            &[0, 12, 0, 5, 1, 0, 0, 0],
            &[0, 13, 0, 12, 0, 0, 0, 1, 0, 0, 0, 2],
            &[0, 13, 0, 17, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0],
            &[0, 14, 0, 4],
            &[0, 14, 0, 9, 0, 0, 0, 1, 0, 0, 0, 0],
            &[0, 15, 0, 4],
            &[0, 16, 0, 8, 0, 0, 0, 1],
            &[0, 16, 0, 16, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1],
            &[0, 17, 0, 8, 0, 0, 0, 1],
            &[0, 18, 0, 8, 0, 0, 0, 1],
            &[0x80, 1, 0, 4],
            &[0xC0, 0, 0, 8, 0, 0, 0, 0],
        ] {
            assert_eq!(parse(data), None, "{data:?}");
        }
    }

    #[test]
    fn outgoing_ssn_reset_request_max_streams() {
        let len_for = |num_streams| {
            let parameter = Parameter::OutgoingSsnResetRequest(OutgoingSsnResetRequest {
                request_seq: 1,
                response_seq: 1,
                sender_last_assigned_tsn: 1,
                stream_ids: vec![0; num_streams],
            });

            parameter.to_bytes().len()
        };

        assert_eq!(OutgoingSsnResetRequest::max_streams_for(12), 0);
        for len in (16..32).step_by(4) {
            let max_streams = OutgoingSsnResetRequest::max_streams_for(len);

            assert!(len_for(max_streams) <= len);
            assert!(len_for(max_streams + 1) > len);
        }
    }
}
