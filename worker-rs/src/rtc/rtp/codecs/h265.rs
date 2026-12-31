//! H265 payload (RFC 7798). Its layers are handled as the ones of H264, see [`super::h264`].

use crate::utils::bytes;

const NAL_VPS: u8 = 32;
const NAL_AP: u8 = 48;
const NAL_FU: u8 = 49;

/// The payload header, which has the format of the header of a NAL unit.
const HEADER_LENGTH: usize = 2;

/// Whether the packet has a VPS (video parameter set), which is what a key frame starts with.
///
/// NOTE: The SPS, the PPS and the slices of a key frame do not count. They may come in other packets,
/// and Consumers start sending at the packet that is told to be a key frame, so the endpoint would not
/// get the VPS if it was lost or reordered.
pub(super) fn is_key_frame(data: &[u8]) -> bool {
    let Some((header, payload)) = data.split_at_checked(HEADER_LENGTH) else {
        return false;
    };

    match nal_type(header[0]) {
        NAL_VPS => true,
        NAL_AP => {
            let mut nalus = payload;

            while nalus.len() >= 3 {
                if nal_type(nalus[2]) == NAL_VPS {
                    return true;
                }

                let nalu_size = usize::from(bytes::get_u16(nalus, 0));

                match nalus.get(2 + nalu_size..) {
                    Some(remaining) => nalus = remaining,
                    None => break,
                }
            }

            false
        }
        // First fragment.
        NAL_FU => payload
            .first()
            .is_some_and(|fu_header| fu_header & 0x80 != 0 && fu_header & 0x3F == NAL_VPS),
        _ => false,
    }
}

fn nal_type(header: u8) -> u8 {
    (header >> 1) & 0x3F
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::{TestPacket, L1T2_KEY_FRAME};
    use super::super::{
        process_rtp_packet, CodecKind, EncodingContext, EncodingContextParams, ParsingContext,
    };
    use super::*;

    const VPS: u8 = 32 << 1;
    const SPS: u8 = 33 << 1;
    const PPS: u8 = 34 << 1;
    const IDR: u8 = 19 << 1;
    const TRAIL: u8 = 1 << 1;
    const AP: u8 = 48 << 1;
    const FU: u8 = 49 << 1;

    #[test]
    fn key_frames() {
        for (data, expected) in [
            (&[VPS, 1, 0x0C][..], true),
            (&[SPS, 1, 0x01], false),
            (&[PPS, 1, 0xC1], false),
            (&[IDR, 1, 0x80], false),
            (&[TRAIL, 1, 0x80], false),
            (&[], false),
            (&[VPS], false),
            // Aggregation packets.
            (&[AP, 1, 0, 2, VPS, 1, 0, 2, SPS, 1], true),
            (&[AP, 1, 0, 2, 35 << 1, 1, 0, 2, VPS, 1], true),
            (&[AP, 1, 0, 2, SPS, 1, 0, 2, PPS, 1], false),
            (&[AP, 1, 0xFF, 0xFF, SPS, 1, 0, 2, VPS, 1], false),
            (&[AP, 1, 0, 0, SPS, VPS], false),
            (&[AP, 1, 0, 2], false),
            (&[AP, 1], false),
            // Fragmentation units.
            (&[FU, 1, 0x80 | 32], true),
            (&[FU, 1, 32], false),
            (&[FU, 1, 0x40 | 32], false),
            (&[FU, 1, 0x80 | 19, 0x80], false),
            (&[FU, 1], false),
        ] {
            assert_eq!(is_key_frame(data), expected, "{data:?}");
        }
    }

    /// The Dependency Descriptor tells the temporal layers, also for the Consumers without it.
    #[test]
    fn temporal_layers() {
        // Templates of a L1T2 stream.
        const LOWER: u8 = 1;
        const UPPER: u8 = 2;

        let mut parsing_context = ParsingContext::default();
        let mut context = EncodingContext::new(
            CodecKind::H265,
            EncodingContextParams {
                temporal_layers: 2,
                ..Default::default()
            },
        );
        let mut send = |context: &mut EncodingContext, payload: &[u8], descriptor: &[u8]| {
            let mut packet = TestPacket::new(payload);

            if !descriptor.is_empty() {
                packet = packet.with_dependency_descriptor(descriptor, 16);
            }

            let handlers =
                process_rtp_packet(CodecKind::H265, &mut packet, &mut parsing_context).unwrap();

            handlers.process(context, &mut packet).is_some()
        };

        context.set_target_spatial_layer(Some(0));
        context.set_target_temporal_layer(Some(0));
        context.set_current_temporal_layer(Some(0));

        assert!(send(&mut context, &[VPS, 1, 0x0C], &L1T2_KEY_FRAME));
        assert!(!send(&mut context, &[TRAIL, 1], &[0xC0 | UPPER, 0, 233]));
        context.set_target_temporal_layer(Some(1));
        assert!(send(&mut context, &[TRAIL, 1], &[0xC0 | LOWER, 0, 234]));
        assert!(send(&mut context, &[TRAIL, 1], &[0xC0 | UPPER, 0, 235]));

        // Without it nothing is dropped.
        context.set_target_temporal_layer(Some(0));
        assert!(send(&mut context, &[TRAIL, 2], &[]));
    }
}
