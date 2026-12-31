//! RTCP packets.
//!
//! Received ones are parsed with [`CompoundPacket::parse()`]. All packets are plain structs which
//! are serialized by means of the [`RtcpPacket`] trait.

pub(crate) mod bye;
pub(crate) mod ccfb;
pub(crate) mod compound_report_builder;
pub(crate) mod fir;
pub(crate) mod nack;
pub(crate) mod pli;
pub(crate) mod remb;
pub(crate) mod report;
pub(crate) mod sdes;
pub(crate) mod transport_wide_cc;
pub(crate) mod unknown;
pub(crate) mod xr;

pub(crate) use packets::*;

mod packets {
    pub(crate) use super::bye::Bye;
    pub(crate) use super::ccfb::{Ccfb, CcfbArrival, CcfbStream};
    pub(crate) use super::compound_report_builder::CompoundReportBuilder;
    pub(crate) use super::fir::{Fir, FirItem};
    pub(crate) use super::nack::Nack;
    #[cfg(test)]
    pub(crate) use super::nack::NackItem;
    pub(crate) use super::pli::Pli;
    pub(crate) use super::remb::Remb;
    pub(crate) use super::report::{ReceiverReport, ReportBlock, SenderReport};
    pub(crate) use super::sdes::{Sdes, SdesChunk};
    pub(crate) use super::transport_wide_cc::{TransportWideCc, TransportWideCcBuilder};
    pub(crate) use super::unknown::{UnknownFeedback, UnknownPacket};
    pub(crate) use super::xr::{DlrrSubBlock, ExtendedReport, Xr};
}

use crate::logger::ms_warn_tag;
use crate::utils::bytes;
use crate::utils::time::{self, Ntp};

const MS_CLASS: &str = "RTC::RTCP::Packet";

pub(crate) const COMMON_HEADER_LEN: usize = 4;
/// Common header and SSRCs of a feedback packet.
pub(crate) const FEEDBACK_HEADER_LEN: usize = 12;
/// SSRCs of a feedback packet.
const FEEDBACK_SSRCS_LEN: usize = FEEDBACK_HEADER_LEN - COMMON_HEADER_LEN;

const PADDING_BIT: u8 = 0x20;
const COUNT_MASK: u8 = 0x1F;

/// Packet types.
pub(crate) const SR: u8 = 200;
pub(crate) const RR: u8 = 201;
pub(crate) const SDES: u8 = 202;
pub(crate) const BYE: u8 = 203;
pub(crate) const RTPFB: u8 = 205;
pub(crate) const PSFB: u8 = 206;
pub(crate) const XR: u8 = 207;

/// Message types of RTPFB.
pub(crate) const FMT_NACK: u8 = 1;
pub(crate) const FMT_CCFB: u8 = 11;
pub(crate) const FMT_TCC: u8 = 15;
/// Message types of PSFB.
pub(crate) const FMT_PLI: u8 = 1;
pub(crate) const FMT_FIR: u8 = 4;
pub(crate) const FMT_AFB: u8 = 15;

/// Whether it looks like RTCP, as in RFC 5761 and RFC 7983.
pub(crate) fn is_rtcp(data: &[u8]) -> bool {
    data.len() >= COMMON_HEADER_LEN && data[0] >> 6 == 2 && (192..=223).contains(&data[1])
}

pub(crate) fn packet_type_to_str(packet_type: u8) -> &'static str {
    match packet_type {
        SR => "SR",
        RR => "RR",
        SDES => "SDES",
        BYE => "BYE",
        RTPFB => "RTPFB",
        PSFB => "PSFB",
        XR => "XR",
        _ => "UNKNOWN",
    }
}

/// Round trip time measured out of a report that arrived at the given time and that answers a
/// previous one. Used with report blocks (LSR and DLSR) and with DLRR sub-blocks (LRR and DLRR).
///
/// `None` if the remote endpoint did not receive any report yet.
pub(crate) fn round_trip_time_us(received_at: Ntp, last_report: u32, delay: u32) -> Option<i64> {
    (last_report != 0).then(|| {
        // NOTE: It wraps around as the compact NTP representation does.
        time::compact_ntp_rtt_to_us(
            received_at
                .to_compact()
                .wrapping_sub(delay)
                .wrapping_sub(last_report),
        )
    })
}

/// Value of DLSR and DLRR fields, in units of 1/65536 seconds.
pub(crate) fn delay_since_last_report(delay_us: i64) -> u32 {
    let delay_us = delay_us.max(0);

    ((delay_us / 1_000_000) << 16) as u32 | ((delay_us % 1_000_000) * 65536 / 1_000_000) as u32
}

/// Serialization of a packet.
pub(crate) trait RtcpPacket {
    fn packet_type(&self) -> u8;

    /// Field of 5 bits whose meaning depends on the packet type.
    fn count(&self) -> u8;

    /// Length of what goes after the common header, without padding.
    fn content_len(&self) -> usize;

    fn write_content(&self, out: &mut Vec<u8>);

    /// Length of the serialized packet, padding included.
    fn len(&self) -> usize {
        COMMON_HEADER_LEN + bytes::pad_to_4_bytes(self.content_len())
    }

    /// Appends the serialized packet.
    fn write(&self, out: &mut Vec<u8>) {
        let start = out.len();

        out.extend_from_slice(&[(2 << 6) | (self.count() & COUNT_MASK), self.packet_type()]);
        out.extend_from_slice(&[0; 2]);
        self.write_content(out);

        let content_len = out.len() - start - COMMON_HEADER_LEN;
        let padding = bytes::pad_to_4_bytes(content_len) - content_len;

        debug_assert_eq!(content_len, self.content_len());

        if padding > 0 {
            out.resize(out.len() + padding - 1, 0);
            out.push(padding as u8);
            out[start] |= PADDING_BIT;
        }

        let words = (out.len() - start) / 4 - 1;

        debug_assert!(words <= usize::from(u16::MAX));
        bytes::set_u16(out, start + 2, words as u16);
    }

    #[cfg(test)]
    fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len());

        self.write(&mut out);

        out
    }
}

fn write_u32s(out: &mut Vec<u8>, values: &[u32]) {
    for value in values {
        out.extend_from_slice(&value.to_be_bytes());
    }
}

macro_rules! define_packet {
    ($($(#[$meta:meta])* $variant:ident($type:ty)),+ $(,)?) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub(crate) enum Packet {
            $($(#[$meta])* $variant($type)),+
        }

        impl Packet {
            fn inner(&self) -> &dyn RtcpPacket {
                match self {
                    $(Self::$variant(packet) => packet),+
                }
            }
        }
    };
}

define_packet! {
    SenderReport(SenderReport),
    ReceiverReport(ReceiverReport),
    Sdes(Sdes),
    Bye(Bye),
    Nack(Nack),
    TransportWideCc(TransportWideCc),
    Ccfb(Ccfb),
    Pli(Pli),
    Fir(Fir),
    Remb(Remb),
    /// Unknown RTPFB or PSFB.
    UnknownFeedback(UnknownFeedback),
    Xr(Xr),
    Unknown(UnknownPacket),
}

macro_rules! impl_from {
    ($($type:ident),+) => {$(
        impl From<$type> for Packet {
            fn from(packet: $type) -> Self {
                Self::$type(packet)
            }
        }
    )+};
}

impl_from!(
    SenderReport,
    ReceiverReport,
    Sdes,
    Bye,
    Nack,
    TransportWideCc,
    Ccfb,
    Pli,
    Fir,
    Remb,
    UnknownFeedback,
    Xr
);

impl From<UnknownPacket> for Packet {
    fn from(packet: UnknownPacket) -> Self {
        Self::Unknown(packet)
    }
}

impl RtcpPacket for Packet {
    fn packet_type(&self) -> u8 {
        self.inner().packet_type()
    }

    fn count(&self) -> u8 {
        self.inner().count()
    }

    fn content_len(&self) -> usize {
        self.inner().content_len()
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        self.inner().write_content(out);
    }
}

impl Packet {
    /// Parses the first packet in the data. Returns it along with its length, padding included.
    pub(crate) fn parse(data: &[u8]) -> Option<(Self, usize)> {
        if !is_rtcp(data) {
            return None;
        }

        let count = data[0] & COUNT_MASK;
        let packet_type = data[1];
        let len = (usize::from(bytes::get_u16(data, 2)) + 1) * 4;
        let warn = |reason: &str| {
            ms_warn_tag!(
                Rtcp,
                "Parse",
                "{reason} [packetType:{packet_type} ({}), packetLength:{len}, bufferLength:{}]",
                packet_type_to_str(packet_type),
                data.len()
            );
        };
        let Some(content) = data.get(COMMON_HEADER_LEN..len) else {
            warn("no space for announced packet length");

            return None;
        };
        let content = if data[0] & PADDING_BIT != 0 {
            // The last byte tells the length of the padding, including itself.
            let padding = usize::from(data[len - 1]);

            if padding == 0 || padding > content.len() {
                warn("invalid padding length");

                return None;
            }

            &content[..content.len() - padding]
        } else {
            content
        };
        let packet = Self::parse_content(packet_type, count, content);

        if packet.is_none() {
            warn("malformed packet");
        }

        Some((packet?, len))
    }

    fn parse_content(packet_type: u8, count: u8, content: &[u8]) -> Option<Self> {
        Some(match packet_type {
            SR => SenderReport::parse(count, content)?.into(),
            RR => ReceiverReport::parse(count, content)?.into(),
            SDES => Sdes::parse(count, content)?.into(),
            BYE => Bye::parse(count, content)?.into(),
            XR => Xr::parse(content)?.into(),
            RTPFB | PSFB => {
                if content.len() < FEEDBACK_SSRCS_LEN {
                    return None;
                }

                match (packet_type, count) {
                    (RTPFB, FMT_NACK) => Nack::parse(content)?.into(),
                    (RTPFB, FMT_CCFB) => Ccfb::parse(content)?.into(),
                    (RTPFB, FMT_TCC) => TransportWideCc::parse(content)?.into(),
                    (PSFB, FMT_PLI) => Pli::parse(content)?.into(),
                    (PSFB, FMT_FIR) => Fir::parse(content)?.into(),
                    (PSFB, FMT_AFB) if Remb::is_remb(content) => Remb::parse(content)?.into(),
                    _ => UnknownFeedback::parse(packet_type, count, content).into(),
                }
            }
            _ => UnknownPacket {
                packet_type,
                count,
                content: content.to_vec(),
            }
            .into(),
        })
    }
}

/// Several packets sent together. It never comes empty from the network.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CompoundPacket {
    pub(crate) packets: Vec<Packet>,
}

impl CompoundPacket {
    /// The data must have exactly one compound packet. If any of its packets is malformed, the whole
    /// compound packet is discarded.
    pub(crate) fn parse(mut data: &[u8]) -> Option<Self> {
        let mut packets = Vec::new();

        if !is_rtcp(data) {
            ms_warn_tag!(Rtcp, "Parse", "not an RTCP compound packet");

            return None;
        }

        while !data.is_empty() {
            let (packet, len) = Packet::parse(data)?;

            packets.push(packet);
            data = &data[len..];
        }

        Some(Self { packets })
    }

    pub(crate) fn push(&mut self, packet: impl Into<Packet>) {
        self.packets.push(packet.into());
    }

    pub(crate) fn len(&self) -> usize {
        self.packets.iter().map(RtcpPacket::len).sum()
    }

    /// Appends the serialized packets.
    pub(crate) fn write(&self, out: &mut Vec<u8>) {
        for packet in &self.packets {
            packet.write(out);
        }
    }

    pub(crate) fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len());

        self.write(&mut out);

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::ecn::Ecn;

    /// Checks that the packet is serialized into the given data and the other way around.
    pub(super) fn check_round_trip(packet: impl Into<Packet>, data: &[u8]) {
        let packet = packet.into();

        assert_eq!(packet.to_vec(), data);
        assert_eq!(packet.len(), data.len());
        assert_eq!(Packet::parse(data), Some((packet, data.len())));
    }

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn all_packets() -> CompoundPacket {
        let mut compound = CompoundPacket::default();
        let mut tcc = TransportWideCcBuilder::new(1200, true);

        tcc.set_base(65530, 1_000_000);

        for (seq, time_us) in [(65530, 1_000_000), (3, 1_100_000), (4, 1_090_000)] {
            assert!(tcc.add_received_packet(seq, time_us));
        }

        compound.push(Bye {
            ssrcs: vec![1111],
            reason: Some(b"foo".to_vec()),
        });
        compound.push(Sdes {
            chunks: vec![SdesChunk::with_cname(3333, "abc")],
        });
        compound.push(ReceiverReport {
            ssrc: 4444,
            report_blocks: vec![ReportBlock {
                ssrc: 5555,
                fraction_lost: 10,
                total_lost: -3,
                extended_highest_seq: 100,
                jitter: 20,
                last_sender_report: 30,
                delay_since_last_sender_report: 40,
            }],
        });
        compound.push(SenderReport {
            ssrc: 6666,
            ntp: Ntp {
                seconds: 1,
                fractions: 2,
            },
            rtp_timestamp: 3,
            packet_count: 4,
            octet_count: 5,
            report_blocks: Vec::new(),
        });
        compound.push(Nack {
            sender_ssrc: 7777,
            media_ssrc: 8888,
            items: vec![NackItem {
                packet_id: 9999,
                lost_packet_bitmask: 5,
            }],
        });
        compound.push(Pli {
            sender_ssrc: 1001,
            media_ssrc: 1002,
        });
        compound.push(Fir {
            sender_ssrc: 1003,
            media_ssrc: 0,
            items: vec![FirItem {
                ssrc: 1004,
                sequence_number: 7,
            }],
        });
        compound.push(Remb {
            sender_ssrc: 1005,
            media_ssrc: 0,
            bitrate: 522_022,
            ssrcs: vec![1006],
        });
        compound.push(Xr {
            ssrc: 1007,
            reports: vec![
                ExtendedReport::ReceiverReferenceTime(Ntp {
                    seconds: 1008,
                    fractions: 1009,
                }),
                ExtendedReport::Dlrr(vec![DlrrSubBlock {
                    ssrc: 1010,
                    last_receiver_report: 1011,
                    delay_since_last_receiver_report: 1012,
                }]),
                ExtendedReport::Unknown {
                    block_type: 7,
                    type_specific: 1,
                    content: vec![1, 2, 3, 4],
                },
            ],
        });
        compound.push(tcc.build());

        let mut stream = CcfbStream::new(1013, 65535);

        for offset_us in [Some(1000), None, Some(500_000)] {
            stream.push(offset_us.map(|offset_us| CcfbArrival {
                ecn: Ecn::Ect1,
                offset_us: Some(offset_us),
            }));
        }

        compound.push(Ccfb {
            sender_ssrc: 1014,
            streams: vec![stream, CcfbStream::new(1015, 1)],
            report_timestamp: 1016,
        });

        compound
    }

    #[test]
    fn compound_packet() {
        let compound = all_packets();
        let data = compound.to_vec();
        let lens: Vec<_> = compound.packets.iter().map(RtcpPacket::len).collect();

        assert_eq!(lens, [12, 16, 32, 28, 16, 12, 20, 24, 44, 32, 36]);
        assert_eq!(compound.len(), data.len());
        assert_eq!(CompoundPacket::parse(&data), Some(compound));
    }

    #[test]
    fn unknown_packets_and_padding() {
        let data = [
            // BYE with 4 bytes of padding.
            0b1010_0001,
            BYE,
            0,
            2,
            0,
            0,
            4,
            0x57,
            0,
            0,
            0,
            4,
            // Unknown with 3 bytes of padding.
            0b1010_0101,
            222,
            0,
            2,
            0x11,
            0x22,
            0x33,
            0x44,
            0x55,
            0,
            0,
            3,
            // APP.
            0b1000_0001,
            204,
            0,
            1,
            1,
            2,
            3,
            4,
        ];
        let compound = CompoundPacket::parse(&data).unwrap();

        assert_eq!(
            compound.packets,
            [
                Packet::Bye(Bye {
                    ssrcs: vec![1111],
                    reason: None
                }),
                Packet::Unknown(UnknownPacket {
                    packet_type: 222,
                    count: 5,
                    content: vec![0x11, 0x22, 0x33, 0x44, 0x55]
                }),
                Packet::Unknown(UnknownPacket {
                    packet_type: 204,
                    count: 1,
                    content: vec![1, 2, 3, 4]
                }),
            ]
        );
        // Unneeded padding is not kept.
        assert_eq!(compound.packets[0].to_vec(), [0x81, BYE, 0, 1, 0, 0, 4, 87]);
        assert_eq!(compound.packets[1].to_vec(), data[12..24]);
    }

    #[test]
    fn padding_is_removed() {
        let mut count = 0;

        for packet in all_packets().packets {
            let data = packet.to_vec();

            // It already has it.
            if data[0] & 0x20 != 0 {
                continue;
            }

            for padding in [4, 8] {
                let len = data.len();
                let mut data = data.clone();

                data.resize(len + padding, 0);
                *data.last_mut().unwrap() = padding as u8;
                data[0] |= 0x20;
                bytes::set_u16(&mut data, 2, ((len + padding) / 4 - 1) as u16);
                assert_eq!(Packet::parse(&data), Some((packet.clone(), data.len())));
            }

            count += 1;
        }

        assert!(count >= 9);
    }

    #[test]
    fn malformed_packets() {
        let cases: [&[u8]; 15] = [
            &[],
            // Valid packet followed by a BYE whose SSRCs do not fit.
            &[0x85, 222, 0, 1, 1, 2, 3, 4, 0x82, BYE, 0, 1, 0, 0, 4, 87],
            // Extra bytes.
            &[0x81, BYE, 0, 1, 0, 0, 4, 87, 0x11, 0x22],
            // Too high length.
            &[0x81, BYE, 0, 2, 0, 0, 4, 87],
            // Wrong version.
            &[0x01, BYE, 0, 1, 0, 0, 4, 87],
            &[0x81, BYE, 0],
            // Wrong type.
            &[0x81, 0, 0, 1, 0, 0, 4, 87],
            // Wrong padding.
            &[0xA1, BYE, 0, 1, 0, 0, 4, 87],
            &[0xA1, BYE, 0, 2, 0, 0, 4, 87, 0, 0, 0, 0],
            &[0xA1, BYE, 0, 2, 0, 0, 4, 87, 0, 0, 0, 8],
            &[0xA0, BYE, 0, 0],
            // Feedback without SSRCs.
            &[0x82, RTPFB, 0, 1, 0, 0, 0, 0],
            // What remains without padding is not a multiple of 4 bytes.
            &[
                0xA1, RTPFB, 0, 4, 0, 0, 4, 87, 0, 0, 8, 0xAE, 3, 0xE8, 0, 0, 0x11, 0x22, 0, 2,
            ],
            &[0xA0, XR, 0, 3, 0, 0, 0, 1, 42, 0, 0, 0, 0x11, 0x22, 0, 2],
            // The padding is part of the block.
            &[0xA0, XR, 0, 3, 0, 0, 0, 1, 42, 0, 0, 1, 0, 0, 0, 4],
        ];

        for data in cases {
            assert_eq!(CompoundPacket::parse(data), None, "{data:?}");
        }
    }

    #[test]
    fn garbage_does_not_panic() {
        let valid = all_packets();
        let mut state = 0x1234_5678_9ABC_DEF0;
        let mut parsed = 0;

        for packet in &valid.packets {
            let data = packet.to_vec();

            for len in 0..data.len() {
                assert_eq!(Packet::parse(&data[..len]), None);

                // Truncated but with a proper length field.
                if len >= 4 && len % 4 == 0 {
                    let mut truncated = data[..len].to_vec();

                    bytes::set_u16(&mut truncated, 2, (len / 4 - 1) as u16);
                    let _ = Packet::parse(&truncated);
                }
            }
        }

        for round in 0..100_000 {
            let packet = &valid.packets[round % valid.packets.len()];
            let mut data = packet.to_vec();

            for _ in 0..=xorshift(&mut state) % 4 {
                let index = xorshift(&mut state) as usize % data.len();

                data[index] = xorshift(&mut state) as u8;
            }

            if let Some(compound) = CompoundPacket::parse(&data) {
                parsed += 1;

                // Whatever is parsed can be serialized and parsed again.
                let data = compound.to_vec();

                assert_eq!(data.len(), compound.len());
                assert_eq!(CompoundPacket::parse(&data).as_ref(), Some(&compound));

                for packet in &compound.packets {
                    if let Packet::TransportWideCc(tcc) = packet {
                        assert!(tcc.received_packets().count() <= 65535);
                    }
                }
            }
        }

        assert!(parsed > 10_000);
    }

    #[test]
    fn round_trip_time() {
        let now = Ntp {
            seconds: 0x1_0000,
            fractions: 0,
        };

        assert_eq!(round_trip_time_us(now, 0, 0), None);
        // Sent 3 seconds ago and answered after 2.5 seconds. It wraps.
        assert_eq!(
            round_trip_time_us(now, 0xFFFD_0000, delay_since_last_report(2_500_000)),
            Some(500_000)
        );
        // Never lower than 1 ms.
        assert_eq!(round_trip_time_us(now, 0xFFFF_0000, 0x2_0000), Some(1000));
        assert_eq!(delay_since_last_report(1_500_000), 0x1_8000);
        assert_eq!(delay_since_last_report(-1), 0);
    }
}
