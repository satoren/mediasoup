//! Receiver Estimated Maximum Bitrate (draft-alvestrand-rmcat-remb-03).

use super::{RtcpPacket, FEEDBACK_SSRCS_LEN, FMT_AFB, PSFB};
use crate::utils::bytes;

const UNIQUE_IDENTIFIER: &[u8; 4] = b"REMB";
/// SSRCs of the feedback header, unique identifier, number of SSRCs and bitrate.
const FIXED_LEN: usize = 16;
const MANTISSA_BITS: u32 = 18;

/// The number of SSRCs has 8 bits.
pub(crate) const MAX_SSRCS: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remb {
    pub(crate) sender_ssrc: u32,
    pub(crate) media_ssrc: u32,
    /// In bps. It is serialized with a mantissa of 18 bits, so high values lose precision.
    pub(crate) bitrate: i64,
    /// Up to [`MAX_SSRCS`], the remaining ones are not serialized.
    pub(crate) ssrcs: Vec<u32>,
}

impl Remb {
    pub(super) fn is_remb(content: &[u8]) -> bool {
        content.get(FEEDBACK_SSRCS_LEN..FEEDBACK_SSRCS_LEN + 4) == Some(UNIQUE_IDENTIFIER)
    }

    pub(super) fn parse(content: &[u8]) -> Option<Self> {
        if content.len() < FIXED_LEN || !Self::is_remb(content) {
            return None;
        }

        let num_ssrcs = usize::from(content[12]);

        if content.len() != FIXED_LEN + num_ssrcs * 4 {
            return None;
        }

        let exponent = u32::from(content[13] >> 2);
        let mantissa = i64::from(bytes::get_u24(content, 13) & ((1 << MANTISSA_BITS) - 1));

        // The bitrate must fit.
        if mantissa != 0 && exponent >= mantissa.leading_zeros() {
            return None;
        }

        Some(Self {
            sender_ssrc: bytes::get_u32(content, 0),
            media_ssrc: bytes::get_u32(content, 4),
            bitrate: mantissa << exponent,
            ssrcs: (0..num_ssrcs)
                .map(|idx| bytes::get_u32(content, FIXED_LEN + idx * 4))
                .collect(),
        })
    }

    fn valid_ssrcs(&self) -> &[u32] {
        &self.ssrcs[..self.ssrcs.len().min(MAX_SSRCS)]
    }
}

impl RtcpPacket for Remb {
    fn packet_type(&self) -> u8 {
        PSFB
    }

    fn count(&self) -> u8 {
        FMT_AFB
    }

    fn content_len(&self) -> usize {
        FIXED_LEN + self.valid_ssrcs().len() * 4
    }

    fn write_content(&self, out: &mut Vec<u8>) {
        let bitrate = self.bitrate.max(0);
        let exponent = (i64::BITS - bitrate.leading_zeros()).saturating_sub(MANTISSA_BITS);
        let mantissa = (bitrate >> exponent) as u32;
        let num_ssrcs = self.valid_ssrcs().len() as u32;

        super::write_u32s(out, &[self.sender_ssrc, self.media_ssrc]);
        out.extend_from_slice(UNIQUE_IDENTIFIER);
        super::write_u32s(
            out,
            &[(num_ssrcs << 24) | (exponent << MANTISSA_BITS) | mantissa],
        );
        super::write_u32s(out, self.valid_ssrcs());
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_round_trip;
    use super::super::Packet;
    use super::*;

    fn remb(bitrate: i64, ssrcs: &[u32]) -> Remb {
        Remb {
            sender_ssrc: 0x1234_5678,
            media_ssrc: 0,
            bitrate,
            ssrcs: ssrcs.to_vec(),
        }
    }

    #[rustfmt::skip]
    const DATA: [u8; 32] = [
        0x8F, 206, 0, 7,
        0x12, 0x34, 0x56, 0x78,
        0, 0, 0, 0,
        b'R', b'E', b'M', b'B',
        3, 0x07, 0xFB, 0x93,
        0x23, 0x45, 0x67, 0x89,
        0x23, 0x45, 0x67, 0x8A,
        0x23, 0x45, 0x67, 0x8B,
    ];

    #[test]
    fn round_trip() {
        check_round_trip(
            remb(522_022, &[0x2345_6789, 0x2345_678A, 0x2345_678B]),
            &DATA,
        );
    }

    #[test]
    fn bitrates() {
        for (bitrate, serialized) in [
            (0, 0),
            (1000, 1000),
            (0x3FFFF, 0x3FFFF),
            (0x40000, 0x40000),
            (0x40001, 0x40000),
            (0x3FB93 << 30, 0x3FB93 << 30),
            (i64::MAX, 0x3FFFF << 45),
            (-1, 0),
        ] {
            let (packet, _) = Packet::parse(&remb(bitrate, &[]).to_vec()).unwrap();

            assert_eq!(packet, remb(serialized, &[]).into());
        }
    }

    #[test]
    fn too_many_ssrcs() {
        let packet = remb(1, &[7; 300]);
        let data = packet.to_vec();

        assert_eq!(data.len(), packet.len());
        assert_eq!(
            Packet::parse(&data).unwrap().0,
            remb(1, &[7; MAX_SSRCS]).into()
        );
    }

    #[test]
    fn malformed() {
        for changes in [
            // Wrong lengths.
            &[(3, 3)][..],
            &[(3, 6)],
            &[(16, 2)],
            // Too high bitrates.
            &[(17, 0xFF)],
            &[(17, 0xE0), (18, 0), (19, 0xC8)],
        ] {
            let mut data = DATA;

            for (index, value) in changes {
                data[*index] = *value;
            }

            assert_eq!(Packet::parse(&data), None, "{changes:?}");
        }

        // It is not REMB.
        let mut data = DATA;

        data[12] = b'N';
        assert!(matches!(
            Packet::parse(&data),
            Some((Packet::UnknownFeedback(_), 32))
        ));
    }
}
