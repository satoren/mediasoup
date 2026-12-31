//! Processing of packets with the Dependency Descriptor RTP header extension, no matter their codec.

use super::dependency_descriptor::{DependencyDescriptor, RewriteParams};
use super::{Encoder, EncodingContext, PacketPayload, Processed};
use crate::logger::ms_warn_tag;
use crate::rtc::seq_manager::SeqManager;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::RTP::Codecs::DependencyDescriptorPayloadDescriptor";

#[derive(Debug, Clone)]
pub(crate) struct DependencyDescriptorPayloadDescriptor(Rc<DependencyDescriptor>);

impl DependencyDescriptorPayloadDescriptor {
    pub(crate) fn new(descriptor: DependencyDescriptor) -> Self {
        Self(Rc::new(descriptor))
    }

    pub(crate) fn dependency_descriptor(&self) -> &DependencyDescriptor {
        &self.0
    }

    pub(super) fn process(
        &self,
        context: &mut EncodingContext,
        packet: &mut impl PacketPayload,
    ) -> Option<Processed> {
        let descriptor = self.dependency_descriptor();
        let frame_number = descriptor.frame_number;
        let filter_spatial_layers = !context.is_simulcast();

        if context.sync_required {
            // Do not touch the frame numbers if they already go on.
            if !SeqManager::<16>::is_higher(frame_number, context.frame_number_manager.max_input())
            {
                context
                    .frame_number_manager
                    .sync(frame_number.wrapping_sub(1));
            }

            context.sync_required = false;
        }

        // A reordered packet must be judged by the layers of its frame rather than by the current ones.
        // Otherwise frames whose references were dropped would be sent.
        //
        // NOTE: Not in simulcast, since frame numbers of different streams cannot be compared.
        let is_old = filter_spatial_layers && context.is_old_frame(frame_number);
        let mut layers = context.current_layers();

        if is_old {
            layers.spatial = context.spatial_layer_for_frame(frame_number);
            layers.temporal = context.temporal_layer_for_frame(frame_number);
        } else {
            context.update_max_frame_id(frame_number);
        }

        if descriptor.temporal_layer >= context.temporal_layers() {
            ms_warn_tag!(
                Codec,
                "Process",
                "too high packet temporal layer {}",
                descriptor.temporal_layer
            );

            return None;
        }

        if filter_spatial_layers && descriptor.spatial_layer >= context.spatial_layers() {
            ms_warn_tag!(
                Codec,
                "Process",
                "too high packet spatial layer {}",
                descriptor.spatial_layer
            );

            return None;
        }

        if !is_old && filter_spatial_layers && self.can_change_spatial_layer(context) {
            // NOTE: The temporal layer does not change, not to lose frame rate.
            layers.spatial = context.target_layers().spatial;
        }

        if filter_spatial_layers && Some(descriptor.spatial_layer) > layers.spatial {
            return None;
        }

        if !is_old && self.can_change_temporal_layer(context) {
            layers.temporal = context.target_layers().temporal;
        }

        if Some(descriptor.temporal_layer) > layers.temporal {
            return None;
        }

        if !is_old {
            if filter_spatial_layers {
                context.change_spatial_layer(layers.spatial, frame_number);
            }

            context.change_temporal_layer(layers.temporal, frame_number);
        }

        // Filter frames that the sent layers do not need, even though they are not higher.
        //
        // NOTE: Once the current layers are updated, since in K-SVC the switch points may be frames that
        // are not sent.
        if filter_spatial_layers
            && layers
                .spatial
                .zip(layers.temporal)
                .is_some_and(|(spatial, temporal)| !descriptor.is_present(spatial, temporal))
        {
            return None;
        }

        // Tell the endpoint what decode targets it must expect, or it would consider the filtered ones
        // as lost. In simulcast all the spatial layers of the stream are sent.
        //
        // NOTE: It is about the stream and not the frame, so it is based on the current layers even in
        // reordered packets.
        let current = context.current_layers();
        let max_spatial_layer = if filter_spatial_layers {
            current.spatial.unwrap_or(u8::MAX)
        } else {
            descriptor.structure().max_spatial_layer
        };
        let active_decode_targets_bitmask = descriptor
            .decode_targets_bitmask(max_spatial_layer, current.temporal.unwrap_or(u8::MAX));
        // It always returns something since nothing is dropped.
        let frame_number = context
            .frame_number_manager
            .input(frame_number)
            .unwrap_or(frame_number);

        self.encode(packet, frame_number, active_decode_targets_bitmask);

        Some(Processed {
            marker: descriptor.end_of_frame
                && (!filter_spatial_layers || Some(descriptor.spatial_layer) == layers.spatial),
            encoder: Some(Encoder::DependencyDescriptor {
                frame_number,
                active_decode_targets_bitmask,
            }),
        })
    }

    pub(super) fn encode(
        &self,
        packet: &mut impl PacketPayload,
        frame_number: u16,
        active_decode_targets_bitmask: u32,
    ) {
        self.dependency_descriptor().rewrite(
            &RewriteParams {
                frame_number: Some(frame_number),
                active_decode_targets_bitmask: Some(active_decode_targets_bitmask),
            },
            packet,
        );
    }

    /// Whether this frame, which is not old, moves the current spatial layer to the target one.
    fn can_change_spatial_layer(&self, context: &EncodingContext) -> bool {
        let descriptor = self.dependency_descriptor();
        let (current, target) = (context.current_layers(), context.target_layers());

        if target.spatial == current.spatial {
            return false;
        }

        if target.spatial > current.spatial || descriptor.is_key_frame {
            return descriptor.is_key_frame;
        }

        // Downgrade in a switch point of the target layer, as long as its frames were already being
        // sent. That is not the case in K-SVC, which has to wait for a key frame.
        let (Some(target_spatial), Some(current_spatial), Some(temporal)) =
            (target.spatial, current.spatial, current.temporal)
        else {
            return false;
        };

        descriptor.spatial_layer == target_spatial
            && descriptor.end_of_frame
            && descriptor.is_switch_point(target_spatial, temporal)
            && descriptor
                .is_decode_target_active((target_spatial, temporal), (current_spatial, temporal))
    }

    /// Whether this frame, which is not old, moves the current temporal layer to the target one.
    fn can_change_temporal_layer(&self, context: &EncodingContext) -> bool {
        let descriptor = self.dependency_descriptor();
        let (current, target) = (
            context.current_layers().temporal,
            context.target_layers().temporal,
        );

        match target {
            // Upgrade in a switch point. It must also be in the lowest spatial layer, since other ones of
            // the same picture may be already dropped.
            Some(layer) if target > current => {
                descriptor.spatial_layer == 0
                    && descriptor.is_switch_point(descriptor.spatial_layer, layer)
            }
            Some(layer) if target < current => {
                descriptor.temporal_layer == layer && descriptor.end_of_frame
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::dependency_descriptor::Context;
    use super::super::test_utils::{TestPacket, L3T3_KEY_KEY_FRAME};
    use super::super::{CodecKind, EncodingContextParams, PayloadDescriptorHandler};
    use super::*;

    /// Same as the K-SVC one, but lower spatial layers are required (R) by the higher ones.
    ///
    /// ```text
    /// id  sId  tId  indications
    ///  0    0    0  SSSRRRRRR
    ///  2    0    1  -DS-RR-RR
    ///  3    0    2  --D--R--R
    ///  4    0    2  --D--R--R
    ///  5    1    0  ---SSSRRR
    ///  7    1    1  ----DS-RR
    ///  8    1    2  -----D--R
    ///  9    1    2  -----D--R
    /// 10    2    0  ------SSS
    /// 12    2    1  -------DS
    /// 13    2    2  --------D
    /// 14    2    2  --------D
    /// ```
    const L3T3_KEY_FRAME: [u8; 95] = [
        0xc1, 0x00, 0x01, 0x80, 0x08, 0x14, 0x85, 0x21, 0x4e, 0xaf, 0xff, 0xaa, 0xaa, 0x86, 0x3c,
        0xf0, 0x43, 0x0c, 0x10, 0xc3, 0x02, 0xaf, 0xc0, 0xaa, 0xa0, 0x06, 0x3c, 0x00, 0x43, 0x00,
        0x10, 0xc0, 0x02, 0xa0, 0x00, 0xa8, 0x00, 0x06, 0x00, 0x00, 0x40, 0x00, 0x1d, 0x95, 0x49,
        0x26, 0xe0, 0x82, 0xb0, 0x4a, 0x09, 0x41, 0xb8, 0x20, 0xac, 0x12, 0x82, 0x50, 0x31, 0x57,
        0xf9, 0x74, 0x00, 0x0c, 0xa8, 0x64, 0x33, 0x0e, 0x22, 0x22, 0x22, 0xec, 0xa8, 0x65, 0x53,
        0x04, 0x22, 0x42, 0x30, 0xec, 0xa8, 0x77, 0x53, 0x01, 0x3f, 0x00, 0xb3, 0x02, 0x7f, 0x01,
        0x67, 0x04, 0xff, 0x02, 0xcf,
    ];

    /// Frames that follow the key frame: 4 pictures of 3 spatial layers.
    const KSVC_DELTA_FRAMES: [[u8; 3]; 12] = [
        [0xc3, 0x00, 0x5e], // Frame  94, S0T2.
        [0xc8, 0x00, 0x5f], // Frame  95, S1T2.
        [0x4d, 0x00, 0x60], // Frame  96, S2T2.
        [0xc2, 0x00, 0x61], // Frame  97, S0T1.
        [0xc7, 0x00, 0x62], // Frame  98, S1T1.
        [0xcc, 0x00, 0x63], // Frame  99, S2T1.
        [0xc4, 0x00, 0x64], // Frame 100, S0T2.
        [0xc9, 0x00, 0x65], // Frame 101, S1T2.
        [0xce, 0x00, 0x66], // Frame 102, S2T2.
        [0xc1, 0x00, 0x67], // Frame 103, S0T0.
        [0xc6, 0x00, 0x68], // Frame 104, S1T0.
        [0x4b, 0x00, 0x69], // Frame 105, S2T0.
    ];
    /// Same but for full SVC.
    const SVC_DELTA_FRAMES: [[u8; 3]; 12] = [
        [0xc3, 0x00, 0x04],
        [0xc8, 0x00, 0x05],
        [0xcd, 0x00, 0x06],
        [0xc2, 0x00, 0x07],
        [0xc7, 0x00, 0x08],
        [0xcc, 0x00, 0x09],
        [0xc4, 0x00, 0x0a],
        [0xc9, 0x00, 0x0b],
        [0xce, 0x00, 0x0c],
        [0xc0, 0x00, 0x0d],
        [0xc5, 0x00, 0x0e],
        [0x4a, 0x00, 0x0f],
    ];
    const S0T1: usize = 3;
    const S0T2: usize = 6;
    const S1T2: usize = 7;
    const S2T2: usize = 8;
    const S0T0: usize = 9;
    const S1T0: usize = 10;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Sent {
        marker: bool,
        bitmask: u32,
        frame_number: u16,
    }

    struct Stream {
        parsing_context: Context,
        context: EncodingContext,
        key_frame: &'static [u8],
        delta_frames: [[u8; 3]; 12],
    }

    impl Stream {
        fn new(ksvc: bool, simulcast: bool, target: (u8, u8)) -> Self {
            let mut context = EncodingContext::new(
                CodecKind::Av1,
                EncodingContextParams {
                    spatial_layers: 3,
                    temporal_layers: 3,
                    simulcast,
                    ..Default::default()
                },
            );

            if !simulcast {
                context.set_target_spatial_layer(Some(target.0));
            }

            context.set_target_temporal_layer(Some(target.1));

            Self {
                parsing_context: Context::default(),
                context,
                key_frame: if ksvc {
                    &L3T3_KEY_KEY_FRAME
                } else {
                    &L3T3_KEY_FRAME
                },
                delta_frames: if ksvc {
                    KSVC_DELTA_FRAMES
                } else {
                    SVC_DELTA_FRAMES
                },
            }
        }

        fn current(&self) -> (Option<u8>, Option<u8>) {
            let layers = self.context.current_layers();

            (layers.spatial, layers.temporal)
        }

        fn process(&mut self, data: &[u8]) -> Option<Sent> {
            let descriptor = DependencyDescriptor::parse(data, &mut self.parsing_context).unwrap();
            let mut packet =
                TestPacket::new(&[]).with_dependency_descriptor(data, descriptor.max_length());
            let processed = DependencyDescriptorPayloadDescriptor::new(descriptor)
                .process(&mut self.context, &mut packet)?;
            let sent = DependencyDescriptor::parse(
                &packet.dependency_descriptor.unwrap(),
                &mut self.parsing_context.clone(),
            )
            .unwrap();

            Some(Sent {
                marker: processed.marker,
                bitmask: sent.active_decode_targets_bitmask.unwrap(),
                frame_number: sent.frame_number,
            })
        }

        fn key_frame(&mut self) -> Option<Sent> {
            self.process(self.key_frame)
        }

        /// Key frames that follow other frames must have a higher frame number.
        fn next_key_frame(&mut self, frame_number: u8) -> Option<Sent> {
            let mut data = self.key_frame.to_vec();

            data[2] = frame_number;

            self.process(&data)
        }

        fn delta_frame(&mut self, index: usize) -> Option<Sent> {
            let data = self.delta_frames[index];

            self.process(&data)
        }
    }

    #[test]
    fn ksvc_only_sends_the_target_spatial_layer() {
        for (target, bitmask) in [
            ((2, 2), 0b1_1100_0000),
            ((0, 2), 0b0_0000_0111),
            ((2, 0), 0b0_0100_0000),
        ] {
            let mut stream = Stream::new(true, false, target);

            stream.context.set_current_spatial_layer(Some(0));
            stream.context.set_current_temporal_layer(Some(0));

            let key_frame = stream.key_frame().unwrap();

            assert_eq!(key_frame.bitmask, bitmask, "{target:?}");

            for index in 0..stream.delta_frames.len() {
                let spatial_layer = index as u8 % 3;
                let temporal_layer = [2, 1, 2, 0][index / 3];
                let sent = stream.delta_frame(index);

                assert_eq!(
                    sent.is_some(),
                    spatial_layer == target.0 && temporal_layer <= target.1,
                    "{target:?} {index}"
                );

                if let Some(sent) = sent {
                    assert!(sent.marker);
                    assert_eq!(sent.bitmask, bitmask);
                }
            }
        }
    }

    #[test]
    fn ksvc_changes_the_spatial_layer_in_key_frames() {
        let mut stream = Stream::new(true, false, (2, 2));

        assert!(stream.key_frame().is_some());
        assert_eq!(stream.current(), (Some(2), Some(2)));

        for index in 0..S0T2 {
            stream.delta_frame(index);
        }

        stream.context.set_target_spatial_layer(Some(1));
        assert!(stream.delta_frame(S1T2).is_none());
        assert!(stream.delta_frame(S2T2).is_some());
        assert!(stream.delta_frame(S0T0).is_none());
        // It is a switch point, but the frames that it needs were not sent.
        assert!(stream.delta_frame(S1T0).is_none());
        assert_eq!(stream.current(), (Some(2), Some(2)));
        assert!(stream.next_key_frame(200).is_some());
        assert_eq!(stream.current(), (Some(1), Some(2)));

        // Upgrade.
        stream.context.set_target_spatial_layer(Some(2));
        assert!(stream.next_key_frame(210).is_some());
        assert_eq!(stream.current(), (Some(2), Some(2)));

        let mut stream = Stream::new(true, false, (0, 0));

        assert!(stream.key_frame().is_some());
        stream.context.set_target_spatial_layer(Some(2));
        assert!(stream.delta_frame(S0T0).is_some());
        assert!(stream.delta_frame(S1T0).is_none());
        assert_eq!(stream.current(), (Some(0), Some(0)));
        assert!(stream.next_key_frame(200).is_some());
        assert_eq!(stream.current(), (Some(2), Some(0)));
    }

    #[test]
    fn temporal_layer_is_upgraded_in_switch_points() {
        let mut stream = Stream::new(true, false, (2, 0));

        assert!(stream.key_frame().is_some());
        assert!(stream.delta_frame(S0T1).is_none());
        stream.context.set_target_temporal_layer(Some(2));
        assert!(stream.delta_frame(S0T2).is_none());
        assert_eq!(stream.current().1, Some(0));
        // It changes even though this frame is not sent.
        assert!(stream.delta_frame(S0T0).is_none());
        assert_eq!(stream.current().1, Some(2));
    }

    #[test]
    fn full_svc_sends_every_layer() {
        let mut stream = Stream::new(false, false, (2, 2));

        assert_eq!(stream.key_frame().unwrap().bitmask, 0b1_1111_1111);

        for index in 0..stream.delta_frames.len() {
            let sent = stream.delta_frame(index).unwrap();

            assert_eq!(sent.marker, index % 3 == 2);
            assert_eq!(sent.bitmask, 0b1_1111_1111);
        }
    }

    /// The sender uses more layers than the announced ones.
    #[test]
    fn too_high_layers() {
        for (spatial_layers, temporal_layers, sent_frame) in [(2, 3, S0T1), (3, 1, S1T0)] {
            let mut stream = Stream::new(false, false, (1, 0));

            stream.context = EncodingContext::new(
                CodecKind::Av1,
                EncodingContextParams {
                    spatial_layers,
                    temporal_layers,
                    ..Default::default()
                },
            );
            stream.context.set_target_spatial_layer(Some(1));
            stream
                .context
                .set_target_temporal_layer(Some(temporal_layers - 1));
            assert!(stream.key_frame().is_some());
            assert!(stream.delta_frame(sent_frame).is_some());
            assert!(stream.delta_frame(S2T2).is_none());
        }
    }

    #[test]
    fn reordered_across_a_temporal_upgrade() {
        let mut stream = Stream::new(false, false, (2, 0));

        assert!(stream.key_frame().is_some());
        assert!(stream.delta_frame(S0T2).is_none());
        stream.context.set_target_temporal_layer(Some(2));
        assert!(stream.delta_frame(S0T0).is_some());
        assert_eq!(stream.current().1, Some(2));
        assert!(stream.delta_frame(S0T2).is_none());
    }

    #[test]
    fn reordered_across_a_spatial_downgrade() {
        let mut stream = Stream::new(false, false, (2, 2));

        assert!(stream.key_frame().is_some());

        for index in 0..S2T2 {
            assert!(stream.delta_frame(index).is_some());
        }

        stream.context.set_target_spatial_layer(Some(0));

        let settled = stream.delta_frame(S0T0).unwrap();

        assert_eq!(stream.current().0, Some(0));
        assert_eq!(settled.bitmask, 0b111);
        // It is sent, but it tells the current decode targets rather than its own ones.
        assert_eq!(stream.delta_frame(S2T2).unwrap().bitmask, settled.bitmask);
        assert_eq!(stream.current().0, Some(0));
    }

    #[test]
    fn sync_forgets_previous_frames() {
        let mut stream = Stream::new(false, false, (2, 0));

        assert!(stream.key_frame().is_some());

        for index in 0..stream.delta_frames.len() {
            stream.delta_frame(index);
        }

        stream.context.set_target_temporal_layer(Some(2));
        stream.context.sync_required();
        assert!(stream.delta_frame(S0T0).is_some());
        assert_eq!(stream.current().1, Some(2));
    }

    #[test]
    fn frame_numbers_go_on_across_streams() {
        let mut stream = Stream::new(true, true, (0, 2));

        stream.context.set_current_temporal_layer(Some(2));
        stream.context.sync_required();
        assert_eq!(stream.key_frame().unwrap().frame_number, 79);

        for index in 0..stream.delta_frames.len() {
            assert_eq!(
                stream.delta_frame(index).unwrap().frame_number,
                94 + index as u16
            );
        }

        // Other stream with the same frame numbers.
        stream.parsing_context = Context::default();
        stream.context.sync_required();
        assert_eq!(stream.key_frame().unwrap().frame_number, 106);
        assert_eq!(stream.delta_frame(0).unwrap().frame_number, 106 + 94 - 79);

        // A stream whose frame numbers are already higher is not changed.
        let mut stream = Stream::new(true, true, (0, 2));

        stream.context.set_current_temporal_layer(Some(2));
        stream.context.sync_required();
        assert_eq!(stream.key_frame().unwrap().frame_number, 79);
        stream.context.sync_required();
        assert_eq!(stream.delta_frame(0).unwrap().frame_number, 94);
    }

    #[test]
    fn retransmissions_use_their_encoder() {
        let mut stream = Stream::new(true, true, (0, 2));

        stream.context.set_current_temporal_layer(Some(2));
        stream.context.sync_required();
        stream.key_frame().unwrap();
        stream.context.sync_required();

        let descriptor =
            DependencyDescriptor::parse(&L3T3_KEY_KEY_FRAME, &mut Context::default()).unwrap();
        let handler = PayloadDescriptorHandler::DependencyDescriptor(
            DependencyDescriptorPayloadDescriptor::new(descriptor),
        );
        let mut packet = TestPacket::new(&[]).with_dependency_descriptor(&L3T3_KEY_KEY_FRAME, 255);
        let encoder = handler
            .process(&mut stream.context, &mut packet)
            .unwrap()
            .encoder
            .unwrap();
        let sent = packet.dependency_descriptor.clone();

        handler.restore(&mut packet);
        assert_eq!(
            packet.dependency_descriptor(),
            Some(&L3T3_KEY_KEY_FRAME[..])
        );
        // The numbering goes on meanwhile.
        stream.context.sync_required();
        stream.key_frame().unwrap();
        handler.encode(&mut packet, &encoder);
        assert_eq!(packet.dependency_descriptor, sent);
    }
}
