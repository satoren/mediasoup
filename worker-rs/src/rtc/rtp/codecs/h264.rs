//! H264 payload. The layers of the frame are only told by the Dependency Descriptor, as in H265, which
//! also uses the [`PayloadDescriptor`] of this module.

use super::dependency_descriptor::DependencyDescriptor;
use super::{EncodingContext, Processed};
use crate::utils::bytes;

const NAL_SPS: u8 = 7;
const NAL_STAP_A: u8 = 24;
const NAL_FU_A: u8 = 28;
const NAL_FU_B: u8 = 29;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PayloadDescriptor {
    pub(crate) is_key_frame: bool,
    /// Without it the frames and the temporal layers are unknown, so no packet is dropped.
    frame: Option<FrameInfo>,
}

/// What the Dependency Descriptor tells. It is copied here since the Consumers that did not negotiate
/// it must filter layers all the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameInfo {
    frame_number: u16,
    temporal_layer: u8,
    end_of_frame: bool,
    /// Temporal layers in which decoding can start at this frame, one bit each.
    temporal_layer_switch_points: u8,
}

impl PayloadDescriptor {
    pub(super) fn new(
        is_key_frame: bool,
        dependency_descriptor: Option<&DependencyDescriptor>,
    ) -> Self {
        Self {
            is_key_frame,
            frame: dependency_descriptor.map(|descriptor| FrameInfo {
                frame_number: descriptor.frame_number,
                temporal_layer: descriptor.temporal_layer,
                end_of_frame: descriptor.end_of_frame,
                temporal_layer_switch_points: descriptor.temporal_layer_switch_points(),
            }),
        }
    }

    pub(crate) fn temporal_layer(&self) -> u8 {
        self.frame.map_or(0, |frame| frame.temporal_layer)
    }

    pub(super) fn process(&self, context: &mut EncodingContext) -> Option<Processed> {
        context.set_current_spatial_layer(Some(0));

        let Some(frame) = self.frame else {
            context.set_current_temporal_layer(Some(0));

            return Some(Processed::default());
        };
        // A reordered packet must be judged by the layer of its frame rather than by the current one.
        // Otherwise frames whose references were dropped would be sent.
        //
        // NOTE: Not in simulcast, since frame numbers of different streams cannot be compared.
        let is_old = !context.is_simulcast() && context.is_old_frame(frame.frame_number);

        if is_old {
            let temporal_layer = context.temporal_layer_for_frame(frame.frame_number);

            return (Some(frame.temporal_layer) <= temporal_layer).then(Processed::default);
        }

        context.update_max_frame_id(frame.frame_number);

        let target = context.target_layers().temporal;
        let mut temporal_layer = context.current_layers().temporal;

        // Upgrade only in switch points of the target layer or in key frames, which do not depend on
        // dropped frames.
        let can_upgrade =
            target > temporal_layer && (self.is_key_frame || frame.is_switch_point(target));
        // Downgrade only at the end of a frame of the target layer, not to cut a frame in half.
        let can_downgrade =
            target < temporal_layer && Some(frame.temporal_layer) == target && frame.end_of_frame;

        if can_upgrade || can_downgrade {
            temporal_layer = target;
        }

        if Some(frame.temporal_layer) > temporal_layer {
            return None;
        }

        context.change_temporal_layer(temporal_layer, frame.frame_number);

        Some(Processed::default())
    }
}

impl FrameInfo {
    fn is_switch_point(&self, temporal_layer: Option<u8>) -> bool {
        temporal_layer
            .and_then(|layer| 1u8.checked_shl(layer.into()))
            .is_some_and(|bit| self.temporal_layer_switch_points & bit != 0)
    }
}

/// Whether the packet has a SPS (sequence parameter set).
pub(super) fn is_key_frame(data: &[u8]) -> bool {
    let [header, second, ..] = *data else {
        return false;
    };

    match header & 0x1F {
        NAL_SPS => true,
        NAL_STAP_A => {
            let mut nalus = &data[1..];

            while nalus.len() >= 3 {
                if nalus[2] & 0x1F == NAL_SPS {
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
        NAL_FU_A | NAL_FU_B => second & 0x80 != 0 && second & 0x1F == NAL_SPS,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::{TestPacket, L1T2_KEY_FRAME};
    use super::super::{
        process_rtp_packet, CodecKind, EncodingContextParams, ParsingContext,
        PayloadDescriptorHandlers,
    };
    use super::*;

    const KEY_FRAME: [u8; 4] = [0x07, 0x80, 0x11, 0x00];
    const DELTA_FRAME: [u8; 4] = [0x01, 0x80, 0x11, 0x00];
    /// Templates of a L1T2 stream. Frames of the lower layer are a switch point for both of them, and
    /// the ones of the upper layer for none.
    const LOWER: u8 = 1;
    const UPPER: u8 = 2;

    struct Stream {
        parsing_context: ParsingContext,
        context: EncodingContext,
    }

    impl Stream {
        fn new(
            simulcast: bool,
            prefer_dependency_descriptor: bool,
            current: Option<u8>,
            target: u8,
        ) -> Self {
            let mut parsing_context = ParsingContext::default();
            let mut context = EncodingContext::new(
                CodecKind::H264,
                EncodingContextParams {
                    temporal_layers: 2,
                    simulcast,
                    prefer_dependency_descriptor,
                    ..Default::default()
                },
            );

            DependencyDescriptor::parse(
                &L1T2_KEY_FRAME,
                &mut parsing_context.dependency_descriptor,
            )
            .unwrap();
            context.set_target_temporal_layer(Some(target));
            context.set_current_temporal_layer(current);

            if !simulcast {
                context.set_target_spatial_layer(Some(0));
                context.set_current_spatial_layer(Some(0));
            }

            Self {
                parsing_context,
                context,
            }
        }

        fn parse(&mut self, packet: &mut TestPacket) -> PayloadDescriptorHandlers {
            process_rtp_packet(CodecKind::H264, packet, &mut self.parsing_context).unwrap()
        }

        fn frame(
            &mut self,
            template: u8,
            end_of_frame: bool,
            frame_number: u16,
            payload: &[u8],
        ) -> bool {
            let [high, low] = frame_number.to_be_bytes();
            let descriptor = [u8::from(end_of_frame) << 6 | template, high, low];
            let mut packet = TestPacket::new(payload).with_dependency_descriptor(&descriptor, 4);
            let handlers = self.parse(&mut packet);

            handlers.process(&mut self.context, &mut packet).is_some()
        }

        fn current_layer(&self) -> Option<u8> {
            self.context.current_layers().temporal
        }
    }

    #[test]
    fn key_frames() {
        for (data, expected) in [
            (&KEY_FRAME[..], true),
            (&DELTA_FRAME, false),
            (&[0x07], false),
            // STAP-A whose second unit is a SPS.
            (&[24, 0, 1, 1, 0, 1, 7], true),
            (&[24, 0, 1, 1, 0, 1, 1], false),
            (&[24, 0xFF, 0xFF, 1, 0, 1, 7], false),
            (&[24, 0, 0, 1, 7], false),
            // FU-A.
            (&[28, 0x87], true),
            (&[28, 0x07], false),
            (&[29, 0x87], true),
        ] {
            assert_eq!(is_key_frame(data), expected, "{data:?}");
        }
    }

    #[test]
    fn dependency_descriptor_is_rewritten_if_negotiated() {
        for (simulcast, target, bitmask) in [(false, 0, 0b01), (true, 1, 0b11)] {
            let mut stream = Stream::new(simulcast, true, Some(target), target);
            let mut upper =
                TestPacket::new(&DELTA_FRAME).with_dependency_descriptor(&[UPPER, 0x00, 0xE9], 4);
            let mut packet =
                TestPacket::new(&KEY_FRAME).with_dependency_descriptor(&[0x00, 0x00, 0xE8], 4);

            assert_eq!(stream.parse(&mut upper).temporal_layer(), 1);

            let handlers = stream.parse(&mut packet);

            assert_eq!(handlers.temporal_layer(), 0);

            assert_eq!(handlers.dependency_descriptor_max_length(), 4);
            assert!(handlers.process(&mut stream.context, &mut packet).is_some());

            let sent = DependencyDescriptor::parse(
                packet.dependency_descriptor.as_ref().unwrap(),
                &mut stream.parsing_context.dependency_descriptor,
            )
            .unwrap();

            assert_eq!(sent.active_decode_targets_bitmask, Some(bitmask));
        }
    }

    /// The key frame of the second stream repeats a frame number, so the endpoint would drop it.
    #[test]
    fn frame_numbers_go_on_across_streams() {
        let mut stream = Stream::new(true, true, Some(1), 1);

        for frame_number in [232, 233] {
            stream.parsing_context = ParsingContext::default();
            stream.context.sync_required();

            let mut packet =
                TestPacket::new(&KEY_FRAME).with_dependency_descriptor(&L1T2_KEY_FRAME, 16);
            let handlers = stream.parse(&mut packet);

            assert!(handlers.process(&mut stream.context, &mut packet).is_some());
            assert_eq!(
                bytes::get_u16(&packet.dependency_descriptor.unwrap(), 1),
                frame_number
            );
        }
    }

    #[test]
    fn upgrade_in_switch_points() {
        let mut stream = Stream::new(false, false, Some(0), 0);

        assert!(!stream.frame(UPPER, true, 233, &DELTA_FRAME));
        stream.context.set_target_temporal_layer(Some(1));
        assert!(!stream.frame(UPPER, true, 234, &DELTA_FRAME));
        assert_eq!(stream.current_layer(), Some(0));
        assert!(stream.frame(LOWER, true, 235, &DELTA_FRAME));
        assert_eq!(stream.current_layer(), Some(1));
        assert!(stream.frame(UPPER, true, 236, &DELTA_FRAME));
    }

    #[test]
    fn upgrade_in_key_frames() {
        let mut stream = Stream::new(false, false, Some(0), 1);

        assert!(stream.frame(UPPER, true, 233, &KEY_FRAME));
        assert_eq!(stream.current_layer(), Some(1));
        assert!(stream.frame(UPPER, true, 234, &DELTA_FRAME));
    }

    #[test]
    fn downgrade_at_the_end_of_a_frame() {
        let mut stream = Stream::new(false, false, Some(1), 1);

        assert!(stream.frame(UPPER, false, 233, &DELTA_FRAME));
        stream.context.set_target_temporal_layer(Some(0));
        assert!(stream.frame(UPPER, false, 233, &DELTA_FRAME));
        assert!(stream.frame(UPPER, true, 233, &DELTA_FRAME));
        assert_eq!(stream.current_layer(), Some(1));
        assert!(stream.frame(LOWER, true, 234, &DELTA_FRAME));
        assert_eq!(stream.current_layer(), Some(0));
        assert!(!stream.frame(UPPER, true, 235, &DELTA_FRAME));
    }

    #[test]
    fn reordered_packets() {
        let mut stream = Stream::new(false, false, Some(0), 1);

        assert!(stream.frame(LOWER, true, 233, &DELTA_FRAME));
        assert!(stream.frame(UPPER, true, 234, &DELTA_FRAME));
        stream.context.set_target_temporal_layer(Some(0));
        assert!(stream.frame(LOWER, true, 235, &DELTA_FRAME));
        assert_eq!(stream.current_layer(), Some(0));
        assert!(stream.frame(UPPER, true, 234, &DELTA_FRAME));
        assert_eq!(stream.current_layer(), Some(0));
    }

    #[test]
    fn without_dependency_descriptor() {
        let mut stream = Stream::new(false, false, None, 0);
        let mut packet = TestPacket::new(&DELTA_FRAME);
        let handlers = stream.parse(&mut packet);

        assert!(handlers.process(&mut stream.context, &mut packet).is_some());
        assert_eq!(stream.current_layer(), Some(0));
        assert_eq!(handlers.dependency_descriptor_max_length(), 0);
        assert!(!handlers.is_key_frame());
        assert!(stream
            .parse(&mut TestPacket::new(&KEY_FRAME))
            .is_key_frame());
    }
}
