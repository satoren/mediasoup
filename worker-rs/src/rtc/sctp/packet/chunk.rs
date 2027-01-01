//! SCTP chunks.

use super::error_cause::ErrorCause;
use super::parameter::{parameter_type, Parameter};
use super::tlv::{self, Tlv};
use super::user_data::UserData;
use crate::logger::ms_warn_tag;
use crate::utils::bytes::{get_u16, get_u32, pad_to_4_bytes};
use std::cmp::max;

const MS_CLASS: &str = "RTC::SCTP::Chunk";

pub(crate) const DATA_HEADER_LEN: usize = 16;
pub(crate) const I_DATA_HEADER_LEN: usize = 20;
const SACK_HEADER_LEN: usize = 16;

pub(crate) mod chunk_type {
    pub(crate) const DATA: u8 = 0x00;
    pub(crate) const INIT: u8 = 0x01;
    pub(crate) const INIT_ACK: u8 = 0x02;
    pub(crate) const SACK: u8 = 0x03;
    pub(crate) const HEARTBEAT_REQUEST: u8 = 0x04;
    pub(crate) const HEARTBEAT_ACK: u8 = 0x05;
    pub(crate) const ABORT: u8 = 0x06;
    pub(crate) const SHUTDOWN: u8 = 0x07;
    pub(crate) const SHUTDOWN_ACK: u8 = 0x08;
    pub(crate) const OPERATION_ERROR: u8 = 0x09;
    pub(crate) const COOKIE_ECHO: u8 = 0x0A;
    pub(crate) const COOKIE_ACK: u8 = 0x0B;
    pub(crate) const SHUTDOWN_COMPLETE: u8 = 0x0E;
    /// RFC 8260.
    pub(crate) const I_DATA: u8 = 0x40;
    /// RFC 6525.
    pub(crate) const RE_CONFIG: u8 = 0x82;
    /// RFC 3758.
    pub(crate) const FORWARD_TSN: u8 = 0xC0;
    /// RFC 8260.
    pub(crate) const I_FORWARD_TSN: u8 = 0xC2;
}

/// Flag of ABORT and SHUTDOWN-COMPLETE. If set, the packet has the verification tag of the sender
/// rather than the one of the receiver.
const FLAG_T: u8 = 0x01;
/// Flags of DATA and I-DATA.
const FLAG_E: u8 = 0x01;
const FLAG_B: u8 = 0x02;
const FLAG_U: u8 = 0x04;
const FLAG_I: u8 = 0x08;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Chunk<'a> {
    Data(DataChunk<'a>),
    IData(DataChunk<'a>),
    Init(InitChunk<'a>),
    InitAck(InitChunk<'a>),
    Sack(SackChunk),
    /// The bytes are its parameters, which are already validated. The last one may lack padding.
    HeartbeatRequest(&'a [u8]),
    /// Same as in HEARTBEAT-REQUEST.
    HeartbeatAck(&'a [u8]),
    Abort {
        t: bool,
        error_causes: Vec<ErrorCause<'a>>,
    },
    Shutdown {
        cumulative_tsn: u32,
    },
    ShutdownAck,
    OperationError(Vec<ErrorCause<'a>>),
    /// It carries the State Cookie, that may be empty.
    CookieEcho(&'a [u8]),
    CookieAck,
    ShutdownComplete {
        t: bool,
    },
    ForwardTsn(ForwardTsnChunk),
    IForwardTsn(ForwardTsnChunk),
    ReConfig(Vec<Parameter<'a>>),
    Unknown(UnknownChunk<'a>),
}

/// DATA or I-DATA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DataChunk<'a> {
    pub(crate) tsn: u32,
    /// Whether the sender wants the SACK to be sent without delay (RFC 7053).
    pub(crate) immediate_ack: bool,
    pub(crate) user_data: UserData<&'a [u8]>,
}

/// INIT or INIT-ACK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InitChunk<'a> {
    pub(crate) initiate_tag: u32,
    /// Advertised receiver window credit.
    pub(crate) a_rwnd: u32,
    pub(crate) number_of_outbound_streams: u16,
    pub(crate) number_of_inbound_streams: u16,
    pub(crate) initial_tsn: u32,
    pub(crate) parameters: Vec<Parameter<'a>>,
}

/// Range of received TSNs, both ends included, relative to the cumulative one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GapAckBlock {
    pub(crate) start: u16,
    pub(crate) end: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SackChunk {
    pub(crate) cumulative_tsn_ack: u32,
    /// Advertised receiver window credit.
    pub(crate) a_rwnd: u32,
    /// As received, so not validated.
    pub(crate) gap_ack_blocks: Vec<GapAckBlock>,
    pub(crate) duplicate_tsns: Vec<u32>,
}

/// Messages that the receiver must forget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SkippedStream {
    /// Only used in I-FORWARD-TSN.
    pub(crate) unordered: bool,
    pub(crate) stream_id: u16,
    /// Last skipped stream sequence number, only used in FORWARD-TSN.
    pub(crate) ssn: u16,
    /// Last skipped message identifier, only used in I-FORWARD-TSN.
    pub(crate) mid: u32,
}

/// FORWARD-TSN or I-FORWARD-TSN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForwardTsnChunk {
    pub(crate) new_cumulative_tsn: u32,
    pub(crate) skipped_streams: Vec<SkippedStream>,
}

/// The whole chunk, with header and padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnknownChunk<'a>(&'a [u8]);

impl<'a> Chunk<'a> {
    pub(super) fn parse(tlv: Tlv<'a>) -> Option<Self> {
        let [chunk_type, flags] = tlv.item_type().to_be_bytes();
        let value = tlv.value;
        let parsed = match chunk_type {
            chunk_type::DATA => DataChunk::parse(flags, value, false).map(Self::Data),
            chunk_type::I_DATA => DataChunk::parse(flags, value, true).map(Self::IData),
            chunk_type::INIT => InitChunk::parse(tlv).map(Self::Init),
            chunk_type::INIT_ACK => InitChunk::parse(tlv).map(Self::InitAck),
            chunk_type::SACK => SackChunk::parse(value).map(Self::Sack),
            chunk_type::HEARTBEAT_REQUEST => tlv::parse_all(tlv.padded_value(), Parameter::parse)
                .map(|_| Self::HeartbeatRequest(value)),
            chunk_type::HEARTBEAT_ACK => tlv::parse_all(tlv.padded_value(), Parameter::parse)
                .map(|_| Self::HeartbeatAck(value)),
            chunk_type::ABORT => {
                tlv::parse_all(tlv.padded_value(), ErrorCause::parse).map(|error_causes| {
                    Self::Abort {
                        t: flags & FLAG_T != 0,
                        error_causes,
                    }
                })
            }
            chunk_type::SHUTDOWN => (value.len() == 4).then(|| Self::Shutdown {
                cumulative_tsn: get_u32(value, 0),
            }),
            chunk_type::SHUTDOWN_ACK => value.is_empty().then_some(Self::ShutdownAck),
            chunk_type::OPERATION_ERROR => {
                tlv::parse_all(tlv.padded_value(), ErrorCause::parse).map(Self::OperationError)
            }
            chunk_type::COOKIE_ECHO => Some(Self::CookieEcho(value)),
            chunk_type::COOKIE_ACK => value.is_empty().then_some(Self::CookieAck),
            chunk_type::SHUTDOWN_COMPLETE => value.is_empty().then_some(Self::ShutdownComplete {
                t: flags & FLAG_T != 0,
            }),
            chunk_type::FORWARD_TSN => ForwardTsnChunk::parse(value, false).map(Self::ForwardTsn),
            chunk_type::I_FORWARD_TSN => ForwardTsnChunk::parse(value, true).map(Self::IForwardTsn),
            chunk_type::RE_CONFIG => {
                tlv::parse_all(tlv.padded_value(), Parameter::parse).map(Self::ReConfig)
            }
            _ => Some(Self::Unknown(UnknownChunk(tlv.data))),
        };

        if parsed.is_none() {
            ms_warn_tag!(
                Sctp,
                "ParseStrict",
                "wrong chunk [type:{chunk_type}, valueLen:{}]",
                value.len()
            );
        }

        parsed
    }

    /// Writes the chunk with its padding.
    pub(super) fn write(&self, out: &mut Vec<u8>) {
        let (chunk_type, flags) = match self {
            Self::Data(chunk) => (chunk_type::DATA, chunk.flags()),
            Self::IData(chunk) => (chunk_type::I_DATA, chunk.flags()),
            Self::Init(_) => (chunk_type::INIT, 0),
            Self::InitAck(_) => (chunk_type::INIT_ACK, 0),
            Self::Sack(_) => (chunk_type::SACK, 0),
            Self::HeartbeatRequest(_) => (chunk_type::HEARTBEAT_REQUEST, 0),
            Self::HeartbeatAck(_) => (chunk_type::HEARTBEAT_ACK, 0),
            Self::Abort { t, .. } => (chunk_type::ABORT, u8::from(*t) * FLAG_T),
            Self::Shutdown { .. } => (chunk_type::SHUTDOWN, 0),
            Self::ShutdownAck => (chunk_type::SHUTDOWN_ACK, 0),
            Self::OperationError(_) => (chunk_type::OPERATION_ERROR, 0),
            Self::CookieEcho(_) => (chunk_type::COOKIE_ECHO, 0),
            Self::CookieAck => (chunk_type::COOKIE_ACK, 0),
            Self::ShutdownComplete { t } => (chunk_type::SHUTDOWN_COMPLETE, u8::from(*t) * FLAG_T),
            Self::ForwardTsn(_) => (chunk_type::FORWARD_TSN, 0),
            Self::IForwardTsn(_) => (chunk_type::I_FORWARD_TSN, 0),
            Self::ReConfig(_) => (chunk_type::RE_CONFIG, 0),
            Self::Unknown(chunk) => {
                out.extend(chunk.0);

                return;
            }
        };

        tlv::write(
            out,
            u16::from_be_bytes([chunk_type, flags]),
            |out| match self {
                Self::Data(chunk) => chunk.write(out, false),
                Self::IData(chunk) => chunk.write(out, true),
                Self::Init(chunk) | Self::InitAck(chunk) => chunk.write(out),
                Self::Sack(chunk) => chunk.write(out),
                Self::HeartbeatRequest(value)
                | Self::HeartbeatAck(value)
                | Self::CookieEcho(value) => {
                    out.extend(*value);

                    0
                }
                Self::Abort { error_causes, .. } | Self::OperationError(error_causes) => {
                    tlv::write_all(out, error_causes, ErrorCause::write)
                }
                Self::Shutdown { cumulative_tsn } => {
                    out.extend(cumulative_tsn.to_be_bytes());

                    0
                }
                Self::ForwardTsn(chunk) => chunk.write(out, false),
                Self::IForwardTsn(chunk) => chunk.write(out, true),
                Self::ReConfig(parameters) => tlv::write_all(out, parameters, Parameter::write),
                Self::ShutdownAck
                | Self::CookieAck
                | Self::ShutdownComplete { .. }
                | Self::Unknown(_) => 0,
            },
        );
    }
}

/// Length of a DATA or I-DATA chunk with the given payload, including padding.
pub(crate) fn data_chunk_len(use_message_interleaving: bool, payload_len: usize) -> usize {
    pad_to_4_bytes(data_chunk_header_len(use_message_interleaving) + payload_len)
}

pub(crate) const fn data_chunk_header_len(use_message_interleaving: bool) -> usize {
    if use_message_interleaving {
        I_DATA_HEADER_LEN
    } else {
        DATA_HEADER_LEN
    }
}

/// First Heartbeat Info in the parameters of a HEARTBEAT-REQUEST or HEARTBEAT-ACK chunk.
pub(crate) fn find_heartbeat_info(mut parameters: &[u8]) -> Option<&[u8]> {
    // NOTE: The last parameter may not include its padding.
    while parameters.len() >= tlv::HEADER_LEN {
        let len = usize::from(get_u16(parameters, 2));

        if get_u16(parameters, 0) == parameter_type::HEARTBEAT_INFO {
            return parameters.get(tlv::HEADER_LEN..len);
        }

        parameters = parameters.get(max(pad_to_4_bytes(len), tlv::HEADER_LEN)..)?;
    }

    None
}

impl<'a> DataChunk<'a> {
    fn parse(flags: u8, value: &'a [u8], interleaved: bool) -> Option<Self> {
        let fixed_len = data_chunk_header_len(interleaved) - tlv::HEADER_LEN;

        if value.len() < fixed_len {
            return None;
        }

        let is_beginning = flags & FLAG_B != 0;
        let mut user_data = UserData {
            stream_id: get_u16(value, 4),
            payload: &value[fixed_len..],
            is_beginning,
            is_end: flags & FLAG_E != 0,
            is_unordered: flags & FLAG_U != 0,
            ..Default::default()
        };

        if interleaved {
            user_data.mid = get_u32(value, 8);

            // The meaning of this field depends on the flag B.
            if is_beginning {
                user_data.ppid = get_u32(value, 12);
            } else {
                user_data.fsn = get_u32(value, 12);
            }
        } else {
            user_data.ssn = get_u16(value, 6);
            user_data.ppid = get_u32(value, 8);
        }

        Some(Self {
            tsn: get_u32(value, 0),
            immediate_ack: flags & FLAG_I != 0,
            user_data,
        })
    }

    fn flags(&self) -> u8 {
        [
            (self.immediate_ack, FLAG_I),
            (self.user_data.is_unordered, FLAG_U),
            (self.user_data.is_beginning, FLAG_B),
            (self.user_data.is_end, FLAG_E),
        ]
        .into_iter()
        .filter(|(is_set, _)| *is_set)
        .fold(0, |flags, (_, flag)| flags | flag)
    }

    fn write(&self, out: &mut Vec<u8>, interleaved: bool) -> usize {
        let data = &self.user_data;

        out.extend(self.tsn.to_be_bytes());
        out.extend(data.stream_id.to_be_bytes());

        if interleaved {
            let ppid_or_fsn = if data.is_beginning {
                data.ppid
            } else {
                data.fsn
            };

            out.extend([0; 2]);
            out.extend(data.mid.to_be_bytes());
            out.extend(ppid_or_fsn.to_be_bytes());
        } else {
            out.extend(data.ssn.to_be_bytes());
            out.extend(data.ppid.to_be_bytes());
        }

        out.extend(data.payload);

        0
    }
}

impl<'a> InitChunk<'a> {
    fn parse(tlv: Tlv<'a>) -> Option<Self> {
        const FIXED_LEN: usize = 16;

        if tlv.value.len() < FIXED_LEN {
            return None;
        }

        let value = tlv.padded_value();

        Some(Self {
            initiate_tag: get_u32(value, 0),
            a_rwnd: get_u32(value, 4),
            number_of_outbound_streams: get_u16(value, 8),
            number_of_inbound_streams: get_u16(value, 10),
            initial_tsn: get_u32(value, 12),
            parameters: tlv::parse_all(&value[FIXED_LEN..], Parameter::parse)?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) -> usize {
        out.extend(self.initiate_tag.to_be_bytes());
        out.extend(self.a_rwnd.to_be_bytes());
        out.extend(self.number_of_outbound_streams.to_be_bytes());
        out.extend(self.number_of_inbound_streams.to_be_bytes());
        out.extend(self.initial_tsn.to_be_bytes());

        tlv::write_all(out, &self.parameters, Parameter::write)
    }
}

impl SackChunk {
    pub(crate) const fn len_for(num_gap_ack_blocks: usize, num_duplicate_tsns: usize) -> usize {
        SACK_HEADER_LEN + num_gap_ack_blocks * 4 + num_duplicate_tsns * 4
    }

    fn parse(value: &[u8]) -> Option<Self> {
        const FIXED_LEN: usize = SACK_HEADER_LEN - tlv::HEADER_LEN;

        if value.len() < FIXED_LEN {
            return None;
        }

        let (fixed, variable) = value.split_at(FIXED_LEN);
        let gap_ack_blocks_len = usize::from(get_u16(fixed, 8)) * 4;
        let duplicate_tsns_len = usize::from(get_u16(fixed, 10)) * 4;

        if gap_ack_blocks_len + duplicate_tsns_len != variable.len() {
            return None;
        }

        let (gap_ack_blocks, duplicate_tsns) = variable.split_at(gap_ack_blocks_len);

        Some(Self {
            cumulative_tsn_ack: get_u32(fixed, 0),
            a_rwnd: get_u32(fixed, 4),
            gap_ack_blocks: gap_ack_blocks
                .as_chunks::<4>()
                .0
                .iter()
                .map(|block| GapAckBlock {
                    start: get_u16(block, 0),
                    end: get_u16(block, 2),
                })
                .collect(),
            duplicate_tsns: duplicate_tsns
                .as_chunks::<4>()
                .0
                .iter()
                .map(|tsn| get_u32(tsn, 0))
                .collect(),
        })
    }

    fn write(&self, out: &mut Vec<u8>) -> usize {
        out.extend(self.cumulative_tsn_ack.to_be_bytes());
        out.extend(self.a_rwnd.to_be_bytes());
        out.extend((self.gap_ack_blocks.len() as u16).to_be_bytes());
        out.extend((self.duplicate_tsns.len() as u16).to_be_bytes());

        for block in &self.gap_ack_blocks {
            out.extend(block.start.to_be_bytes());
            out.extend(block.end.to_be_bytes());
        }

        for tsn in &self.duplicate_tsns {
            out.extend(tsn.to_be_bytes());
        }

        0
    }

    /// Blocks sorted, without wrong ones, and with overlapping and adjacent ones merged.
    pub(crate) fn validated_gap_ack_blocks(&self) -> Vec<GapAckBlock> {
        let mut blocks = self
            .gap_ack_blocks
            .iter()
            .copied()
            // A block with a single TSN is fine.
            .filter(|block| block.end >= block.start)
            .collect::<Vec<_>>();

        blocks.sort_by_key(|block| block.start);
        blocks.dedup_by(|block, previous| {
            let must_merge = u32::from(previous.end) + 1 >= u32::from(block.start);

            if must_merge {
                previous.end = max(previous.end, block.end);
            }

            must_merge
        });

        blocks
    }
}

impl ForwardTsnChunk {
    pub(crate) const fn len_for(interleaved: bool, num_skipped_streams: usize) -> usize {
        8 + num_skipped_streams * if interleaved { 8 } else { 4 }
    }

    fn parse(value: &[u8], interleaved: bool) -> Option<Self> {
        const FIXED_LEN: usize = 4;

        let stream_len = if interleaved { 8 } else { 4 };

        if value.len() < FIXED_LEN || !(value.len() - FIXED_LEN).is_multiple_of(stream_len) {
            return None;
        }

        Some(Self {
            new_cumulative_tsn: get_u32(value, 0),
            skipped_streams: value[FIXED_LEN..]
                .chunks_exact(stream_len)
                .map(|stream| {
                    if interleaved {
                        SkippedStream {
                            unordered: stream[3] & 0x01 != 0,
                            stream_id: get_u16(stream, 0),
                            mid: get_u32(stream, 4),
                            ssn: 0,
                        }
                    } else {
                        SkippedStream {
                            stream_id: get_u16(stream, 0),
                            ssn: get_u16(stream, 2),
                            ..Default::default()
                        }
                    }
                })
                .collect(),
        })
    }

    fn write(&self, out: &mut Vec<u8>, interleaved: bool) -> usize {
        out.extend(self.new_cumulative_tsn.to_be_bytes());

        for stream in &self.skipped_streams {
            out.extend(stream.stream_id.to_be_bytes());

            if interleaved {
                out.extend(u16::from(stream.unordered).to_be_bytes());
                out.extend(stream.mid.to_be_bytes());
            } else {
                out.extend(stream.ssn.to_be_bytes());
            }
        }

        0
    }
}

impl<'a> UnknownChunk<'a> {
    pub(crate) fn chunk_type(&self) -> u8 {
        self.0[0]
    }

    /// Whether the remaining chunks in the packet can be processed.
    pub(crate) fn can_skip(&self) -> bool {
        self.chunk_type() & 0x80 != 0
    }

    pub(crate) fn must_report(&self) -> bool {
        self.chunk_type() & 0x40 != 0
    }

    pub(crate) fn data(&self) -> &'a [u8] {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::sctp::packet::parameter::OutgoingSsnResetRequest;

    fn parse(data: &[u8]) -> Option<Vec<Chunk<'_>>> {
        tlv::parse_all(data, Chunk::parse)
    }

    /// Checks that the chunk is parsed from and written into the same bytes.
    fn check(data: &[u8], chunk: &Chunk<'_>) {
        let mut out = Vec::new();

        chunk.write(&mut out);
        assert_eq!(out, data, "{chunk:?}");
        assert_eq!(parse(data).unwrap(), std::slice::from_ref(chunk));
    }

    #[test]
    fn parse_and_write() {
        check(
            &[
                0x00, 0b1010, 0, 19, 0x11, 0x22, 0x33, 0x44, 0xFF, 0x00, 0x62, 0x00, 1, 2, 3, 4,
                0xAA, 0xBB, 0xCC, 0,
            ],
            &Chunk::Data(DataChunk {
                tsn: 0x1122_3344,
                immediate_ack: true,
                user_data: UserData {
                    stream_id: 0xFF00,
                    ssn: 0x6200,
                    ppid: 0x0102_0304,
                    payload: &[0xAA, 0xBB, 0xCC],
                    is_beginning: true,
                    ..Default::default()
                },
            }),
        );
        check(
            &[
                0x40, 0b0111, 0, 22, 0, 0, 0, 1, 0, 2, 0, 0, 0, 0, 0, 3, 0, 0, 0, 4, 5, 6, 0, 0,
            ],
            &Chunk::IData(DataChunk {
                tsn: 1,
                immediate_ack: false,
                user_data: UserData {
                    stream_id: 2,
                    mid: 3,
                    ppid: 4,
                    payload: &[5, 6],
                    is_beginning: true,
                    is_end: true,
                    is_unordered: true,
                    ..Default::default()
                },
            }),
        );
        check(
            &[
                0x40, 0b0001, 0, 21, 0, 0, 0, 1, 0, 2, 0, 0, 0, 0, 0, 3, 0, 0, 0, 4, 5, 0, 0, 0,
            ],
            &Chunk::IData(DataChunk {
                tsn: 1,
                immediate_ack: false,
                user_data: UserData {
                    stream_id: 2,
                    mid: 3,
                    fsn: 4,
                    payload: &[5],
                    is_end: true,
                    ..Default::default()
                },
            }),
        );

        let init = InitChunk {
            initiate_tag: 1,
            a_rwnd: 2,
            number_of_outbound_streams: 3,
            number_of_inbound_streams: 4,
            initial_tsn: 5,
            parameters: vec![
                Parameter::ForwardTsnSupported,
                Parameter::SupportedExtensions(&[0x82, 0xC0, 0x40]),
            ],
        };
        let mut init_data = [
            // NOTE: The length does not include the padding of the last parameter.
            1, 0, 0, 31, 0, 0, 0, 1, 0, 0, 0, 2, 0, 3, 0, 4, 0, 0, 0, 5, 0xC0, 0, 0, 4, 0x80, 8, 0,
            7, 0x82, 0xC0, 0x40, 0,
        ];

        check(&init_data, &Chunk::Init(init.clone()));
        init_data[0] = 2;
        check(&init_data, &Chunk::InitAck(init));

        check(
            &[
                3, 0, 0, 28, 0, 0, 0, 1, 0, 0, 0, 2, 0, 2, 0, 1, 0, 2, 0, 3, 0, 5, 0, 5, 0, 0, 0, 9,
            ],
            &Chunk::Sack(SackChunk {
                cumulative_tsn_ack: 1,
                a_rwnd: 2,
                gap_ack_blocks: vec![
                    GapAckBlock { start: 2, end: 3 },
                    GapAckBlock { start: 5, end: 5 },
                ],
                duplicate_tsns: vec![9],
            }),
        );
        check(
            &[4, 0, 0, 12, 0, 1, 0, 6, 1, 2, 0, 0],
            &Chunk::HeartbeatRequest(&[0, 1, 0, 6, 1, 2, 0, 0]),
        );
        check(
            &[4, 0, 0, 10, 0, 1, 0, 6, 1, 2, 0, 0],
            &Chunk::HeartbeatRequest(&[0, 1, 0, 6, 1, 2]),
        );
        check(
            &[5, 0, 0, 8, 0, 1, 0, 4],
            &Chunk::HeartbeatAck(&[0, 1, 0, 4]),
        );
        check(
            &[6, 1, 0, 10, 0, 12, 0, 6, b'h', b'i', 0, 0],
            &Chunk::Abort {
                t: true,
                error_causes: vec![ErrorCause::UserInitiatedAbort(b"hi")],
            },
        );
        check(
            &[9, 0, 0, 8, 0, 4, 0, 4],
            &Chunk::OperationError(vec![ErrorCause::OutOfResource]),
        );
        check(
            &[7, 0, 0, 8, 1, 2, 3, 4],
            &Chunk::Shutdown {
                cumulative_tsn: 0x0102_0304,
            },
        );
        check(&[8, 0, 0, 4], &Chunk::ShutdownAck);
        check(&[10, 0, 0, 5, 7, 0, 0, 0], &Chunk::CookieEcho(&[7]));
        check(&[10, 0, 0, 4], &Chunk::CookieEcho(&[]));
        check(&[11, 0, 0, 4], &Chunk::CookieAck);
        check(&[14, 1, 0, 4], &Chunk::ShutdownComplete { t: true });
        check(
            &[0xC0, 0, 0, 12, 0, 0, 0, 1, 0, 2, 0, 3],
            &Chunk::ForwardTsn(ForwardTsnChunk {
                new_cumulative_tsn: 1,
                skipped_streams: vec![SkippedStream {
                    stream_id: 2,
                    ssn: 3,
                    ..Default::default()
                }],
            }),
        );
        check(
            &[0xC2, 0, 0, 16, 0, 0, 0, 1, 0, 2, 0, 1, 0, 0, 0, 3],
            &Chunk::IForwardTsn(ForwardTsnChunk {
                new_cumulative_tsn: 1,
                skipped_streams: vec![SkippedStream {
                    unordered: true,
                    stream_id: 2,
                    mid: 3,
                    ssn: 0,
                }],
            }),
        );
        check(
            &[0x82, 0, 0, 12, 0, 15, 0, 8, 0, 0, 0, 1],
            &Chunk::ReConfig(vec![Parameter::SsnTsnResetRequest { request_seq: 1 }]),
        );

        let unknown_data = [0xDF, 0, 0, 6, 1, 2, 3, 4];

        check(&unknown_data, &Chunk::Unknown(UnknownChunk(&unknown_data)));
    }

    #[test]
    fn wrong_chunks() {
        for data in [
            // Too short.
            &[0, 0, 0, 12, 0, 0, 0, 0, 0, 0, 0, 0][..],
            &[
                0x40, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
            &[1, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[1, 0, 0, 19, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[3, 0, 0, 12, 0, 0, 0, 0, 0, 0, 0, 0],
            &[7, 0, 0, 4],
            &[0xC0, 0, 0, 4],
            // Too long.
            &[8, 0, 0, 5, 0, 0, 0, 0],
            &[11, 0, 0, 8, 0, 0, 0, 0],
            &[14, 0, 0, 8, 0, 0, 0, 0],
            // Wrong counters.
            &[3, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
            &[
                3, 0, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0,
            ],
            // Wrong skipped streams.
            &[0xC0, 0, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0xC2, 0, 0, 12, 0, 0, 0, 0, 0, 0, 0, 0],
            &[
                0xC0, 0, 0, 14, 1, 2, 3, 4, 0x12, 0x34, 0x43, 0x21, 1, 2, 0, 0,
            ],
            &[
                0xC2, 0, 0, 20, 1, 2, 3, 4, 1, 1, 0, 1, 0, 0, 0, 1, 2, 2, 0, 0,
            ],
            // Wrong SACK lengths: too short, too long and without the announced blocks.
            &[
                3, 0, 0, 24, 0, 0, 0, 1, 0, 0, 0, 2, 0, 1, 0, 2, 3, 0xE8, 7, 0xCF, 0, 0, 0, 3,
            ],
            &[
                3, 0, 0, 32, 0, 0, 0, 1, 0, 0, 0, 2, 0, 1, 0, 2, 3, 0xE8, 7, 0xCF, 0, 0, 0, 3, 0,
                0, 0, 4, 0, 0, 0, 5,
            ],
            &[
                3, 0, 0, 24, 0, 0, 0, 1, 0, 0, 0, 2, 0, 1, 0, 0, 3, 0xE8, 7, 0xCF,
            ],
            // Wrong nested items.
            &[4, 0, 0, 8, 0, 1, 0, 5],
            &[6, 0, 0, 8, 0, 4, 0, 3],
            &[0x82, 0, 0, 8, 0, 15, 0, 4],
        ] {
            assert_eq!(parse(data), None, "{data:?}");
        }
    }

    #[test]
    fn heartbeat_info() {
        assert_eq!(find_heartbeat_info(&[]), None);
        assert_eq!(find_heartbeat_info(&[0x80, 1, 0, 8, 0, 0, 0, 0]), None);
        assert_eq!(
            find_heartbeat_info(&[0x99, 1, 0, 5, 9, 0, 0, 0, 0, 1, 0, 6, 1, 2]),
            Some(&[1, 2][..])
        );
        // These ones are rejected when parsing the chunk.
        assert_eq!(find_heartbeat_info(&[0x99, 1, 0, 0]), None);
        assert_eq!(find_heartbeat_info(&[0, 1, 0, 6, 1]), None);
        assert_eq!(find_heartbeat_info(&[0, 1, 0, 3, 1]), None);
    }

    #[test]
    fn unknown_chunk_actions() {
        for (chunk_type, can_skip, must_report) in [
            (0x3F, false, false),
            (0x7F, false, true),
            (0xBF, true, false),
            (0xFF, true, true),
        ] {
            let data = [chunk_type, 0, 0, 4];
            let chunk = UnknownChunk(&data);

            assert_eq!(chunk.can_skip(), can_skip);
            assert_eq!(chunk.must_report(), must_report);
        }
    }

    #[test]
    fn gap_ack_blocks_are_validated() {
        for (received, validated) in [
            (&[][..], &[][..]),
            (&[(2, 3), (5, 6)], &[(2, 3), (5, 6)]),
            (&[(2, 2), (4, 4)], &[(2, 2), (4, 4)]),
            // Unsorted.
            (&[(5, 6), (2, 3)], &[(2, 3), (5, 6)]),
            // End before start.
            (&[(3, 2), (5, 6)], &[(5, 6)]),
            // Adjacent and overlapping.
            (&[(2, 3), (4, 5)], &[(2, 5)]),
            (&[(2, 9), (4, 5), (8, 12), (14, 15)], &[(2, 12), (14, 15)]),
            (&[(1, 1), (65535, 65535)], &[(1, 1), (65535, 65535)]),
            (&[(1, 65535), (65535, 65535)], &[(1, 65535)]),
            (&[(1000, 1999), (2000, 2999)], &[(1000, 2999)]),
            (
                &[(10000, 19999), (20000, 20999), (60000, 60999)],
                &[(10000, 20999), (60000, 60999)],
            ),
        ] {
            let chunk = SackChunk {
                gap_ack_blocks: received
                    .iter()
                    .map(|&(start, end)| GapAckBlock { start, end })
                    .collect(),
                ..Default::default()
            };
            let blocks = chunk
                .validated_gap_ack_blocks()
                .iter()
                .map(|block| (block.start, block.end))
                .collect::<Vec<_>>();

            assert_eq!(blocks, validated);
        }
    }

    /// Payloads that make the padded length be 65536, which does not fit in 16 bits.
    #[test]
    fn huge_chunks() {
        for (chunk_type, item_type) in [(4, 1), (9, 6)] {
            let mut data = vec![0; 65536];

            data[..8].copy_from_slice(&[chunk_type, 0, 0xFF, 0xFD, 0, item_type, 0xFF, 0xF9]);

            match &parse(&data).unwrap()[..] {
                [Chunk::HeartbeatRequest(parameters)] => {
                    assert_eq!(find_heartbeat_info(parameters).unwrap().len(), 65525);
                }
                [Chunk::OperationError(error_causes)] => {
                    assert_eq!(
                        error_causes[..],
                        [ErrorCause::UnrecognizedChunkType(&[0; 65525])]
                    );
                }
                chunks => panic!("{chunks:?}"),
            }
        }
    }

    #[test]
    fn several_items_inside_a_chunk() {
        // The padding of the last parameter may be included in the length or not.
        for len in [22, 24] {
            let data = [
                4, 0, 0, len, 0, 1, 0, 11, 1, 2, 3, 4, 5, 6, 7, 0, 0xC0, 7, 0, 6, 0xAB, 0xCD, 0, 0,
            ];

            check(&data, &Chunk::HeartbeatRequest(&data[4..usize::from(len)]));
            assert_eq!(
                find_heartbeat_info(&data[4..usize::from(len)]),
                Some(&[1, 2, 3, 4, 5, 6, 7][..])
            );
        }

        check(
            &[
                9, 0, 0, 21, 0, 1, 0, 8, 0x12, 0x34, 0, 0, 0, 4, 0, 4, 0xC0, 7, 0, 5, 0xAB, 0, 0, 0,
            ],
            &Chunk::OperationError(vec![
                ErrorCause::InvalidStreamIdentifier(0x1234),
                ErrorCause::OutOfResource,
                ErrorCause::Unknown {
                    code: 0xC007,
                    value: &[0xAB],
                },
            ]),
        );
        check(
            &[
                0x82, 0, 0, 38, 0, 13, 0, 22, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0x50, 1, 0x50, 2,
                0x50, 3, 0, 0, 0, 14, 0, 10, 0, 0, 0, 4, 0x60, 1, 0, 0,
            ],
            &Chunk::ReConfig(vec![
                Parameter::OutgoingSsnResetRequest(OutgoingSsnResetRequest {
                    request_seq: 1,
                    response_seq: 2,
                    sender_last_assigned_tsn: 3,
                    stream_ids: vec![0x5001, 0x5002, 0x5003],
                }),
                Parameter::IncomingSsnResetRequest {
                    request_seq: 4,
                    stream_ids: vec![0x6001],
                },
            ]),
        );
        check(
            &[
                0xC2, 0, 0, 32, 0, 0, 0, 9, 0x10, 1, 0, 1, 0, 0, 0, 1, 0x20, 2, 0, 0, 0, 0, 0, 2,
                0x30, 3, 0, 1, 0, 0, 0, 3,
            ],
            &Chunk::IForwardTsn(ForwardTsnChunk {
                new_cumulative_tsn: 9,
                skipped_streams: [(true, 0x1001, 1), (false, 0x2002, 2), (true, 0x3003, 3)]
                    .map(|(unordered, stream_id, mid)| SkippedStream {
                        unordered,
                        stream_id,
                        mid,
                        ssn: 0,
                    })
                    .to_vec(),
            }),
        );
    }

    #[test]
    fn data_chunk_lengths() {
        for (payload_len, data_len, i_data_len) in [
            (0, 16, 20),
            (1, 20, 24),
            (4, 20, 24),
            (5, 24, 28),
            (1000, 1016, 1020),
        ] {
            assert_eq!(data_chunk_len(false, payload_len), data_len);
            assert_eq!(data_chunk_len(true, payload_len), i_data_len);
        }
    }
}
