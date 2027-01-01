//! VP9 payload, see <https://tools.ietf.org/html/draft-ietf-payload-vp9-06>.
//!
//! ```text
//!        0 1 2 3 4 5 6 7
//!       +-+-+-+-+-+-+-+-+
//!       |I|P|L|F|B|E|V|-| (REQUIRED)
//!       +-+-+-+-+-+-+-+-+
//! I:    |M| PICTURE ID  | (REQUIRED in flexible mode, RECOMMENDED otherwise)
//!       +-+-+-+-+-+-+-+-+
//! M:    | EXTENDED PID  | (RECOMMENDED)
//!       +-+-+-+-+-+-+-+-+
//! L:    | TID |U| SID |D| (CONDITIONALLY RECOMMENDED)
//!       +-+-+-+-+-+-+-+-+
//! F = 0:|   TL0PICIDX   | (CONDITIONALLY REQUIRED)
//!       +-+-+-+-+-+-+-+-+                             -\
//! P,F:  | P_DIFF      |N| (CONDITIONALLY REQUIRED)    - up to 3 times, flexible mode
//!       +-+-+-+-+-+-+-+-+                             -/
//! V:    | SS ..         |
//!       +-+-+-+-+-+-+-+-+
//! ```

use super::picture_id_unwrapper::PictureIdUnwrapper;
use super::{EncodingContext, Processed};
use crate::logger::ms_warn_tag;
use crate::rtc::seq_manager::SeqManager;

const MS_CLASS: &str = "RTC::RTP::Codecs::VP9";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PayloadDescriptor {
    /// Extended to 15 bits by [`Self::process_payload()`]. The payload is never rewritten, so it keeps
    /// the received one.
    pub(crate) picture_id: Option<u16>,
    pub(crate) has_two_bytes_picture_id: bool,
    /// P: Inter-picture predicted frame.
    pub(crate) is_inter_picture: bool,
    /// B: Start of a frame.
    pub(crate) start_of_frame: bool,
    /// E: End of a frame.
    pub(crate) end_of_frame: bool,
    pub(crate) layers: Option<Layers>,
    pub(crate) is_key_frame: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Layers {
    pub(crate) spatial: u8,
    pub(crate) temporal: u8,
    pub(crate) switching_up_point: bool,
    pub(crate) inter_layer_dependency: bool,
    /// Not present in flexible mode.
    pub(crate) tl0_picture_index: Option<u8>,
}

impl PayloadDescriptor {
    pub(crate) fn parse(data: &[u8]) -> Option<Self> {
        let mut bytes = data.iter().copied();
        let flags = bytes.next()?;
        let is_inter_picture = flags & 0x40 != 0;
        let start_of_frame = flags & 0x08 != 0;
        let mut has_two_bytes_picture_id = false;

        let picture_id = if flags & 0x80 != 0 {
            let byte = bytes.next()?;

            has_two_bytes_picture_id = byte & 0x80 != 0;

            Some(if has_two_bytes_picture_id {
                u16::from_be_bytes([byte & 0x7F, bytes.next()?])
            } else {
                u16::from(byte)
            })
        } else {
            None
        };
        let layers = if flags & 0x20 != 0 {
            let byte = bytes.next()?;
            // NOTE: There must be something else also in flexible mode.
            let next = bytes.next()?;

            Some(Layers {
                spatial: (byte >> 1) & 0x07,
                temporal: byte >> 5,
                switching_up_point: byte & 0x10 != 0,
                inter_layer_dependency: byte & 0x01 != 0,
                tl0_picture_index: (flags & 0x10 == 0).then_some(next),
            })
        } else {
            None
        };

        Some(Self {
            picture_id,
            has_two_bytes_picture_id,
            is_inter_picture,
            start_of_frame,
            end_of_frame: flags & 0x04 != 0,
            layers,
            is_key_frame: !is_inter_picture
                && start_of_frame
                && layers.is_none_or(|layers| layers.spatial == 0),
        })
    }

    /// Parses a received payload. The outer `Option` is `None` if the packet must not be forwarded, and
    /// the inner one if it only has padding.
    pub(super) fn process_payload(
        payload: &[u8],
        picture_id_unwrapper: &mut PictureIdUnwrapper,
    ) -> Option<Option<Self>> {
        if payload.is_empty() {
            return Some(None);
        }

        let mut descriptor = Self::parse(payload)?;

        descriptor.picture_id = descriptor.picture_id.map(|picture_id| {
            picture_id_unwrapper.unwrap(picture_id, descriptor.has_two_bytes_picture_id)
        });

        Some(Some(descriptor))
    }

    pub(crate) fn spatial_layer(&self) -> u8 {
        self.layers.map_or(0, |layers| layers.spatial)
    }

    pub(crate) fn temporal_layer(&self) -> u8 {
        self.layers.map_or(0, |layers| layers.temporal)
    }

    pub(super) fn process(&self, context: &mut EncodingContext) -> Option<Processed> {
        let filter_spatial_layers = !context.is_simulcast();
        let (packet_spatial, packet_temporal) = (self.spatial_layer(), self.temporal_layer());

        if packet_temporal >= context.temporal_layers() {
            ms_warn_tag!(
                Codec,
                "Process",
                "too high packet temporal layer {packet_temporal}"
            );

            return None;
        }

        if filter_spatial_layers && packet_spatial >= context.spatial_layers() {
            ms_warn_tag!(
                Codec,
                "Process",
                "too high packet spatial layer {packet_spatial}"
            );

            return None;
        }

        let (packet_spatial, packet_temporal) = (Some(packet_spatial), Some(packet_temporal));

        if let Some(picture_id) = self.picture_id.filter(|_| context.sync_required) {
            context.picture_id_manager.sync(picture_id.wrapping_sub(1));
            context.sync_required = false;
        }

        let picture_id = self.picture_id.unwrap_or(0);
        let is_old = self.picture_id.is_some()
            && SeqManager::<15>::is_lower(picture_id, context.picture_id_manager.max_input());
        let (current, target) = (context.current_layers(), context.target_layers());
        let mut layers = current;

        if !is_old {
            context.forget_old_layer_changes(picture_id);
        }

        if !is_old && filter_spatial_layers {
            let can_change = if target.spatial > current.spatial || context.is_ksvc() {
                self.is_key_frame
            } else {
                // Downgrading in full SVC does not need a key frame.
                packet_spatial == target.spatial && self.end_of_frame
            };

            if can_change && target.spatial != current.spatial {
                layers.spatial = target.spatial;
                layers.temporal = Some(0);
            }
        }

        if filter_spatial_layers {
            let spatial_layer = if is_old {
                context.spatial_layer_for_frame(picture_id)
            } else {
                layers.spatial
            };
            // In K-SVC lower spatial layers are only needed in key frames.
            let is_unneeded =
                context.is_ksvc() && self.is_inter_picture && packet_spatial != spatial_layer;

            if packet_spatial > spatial_layer || is_unneeded {
                return None;
            }
        }

        if !is_old {
            if target.temporal > current.temporal {
                let is_switching_up_point = current.temporal.is_none()
                    || self.layers.is_some_and(|layers| layers.switching_up_point);

                // NOTE: The packet may belong to a layer above the target one.
                if packet_temporal > current.temporal
                    && packet_temporal <= target.temporal
                    && is_switching_up_point
                    && self.start_of_frame
                {
                    layers.temporal = packet_temporal;
                }
            } else if target.temporal < current.temporal
                && packet_temporal == target.temporal
                && self.end_of_frame
            {
                layers.temporal = target.temporal;
            }
        }

        let temporal_layer = if is_old {
            context.temporal_layer_for_frame(picture_id)
        } else {
            layers.temporal
        };

        if packet_temporal > temporal_layer {
            return None;
        }

        if self.picture_id.is_some() {
            // Just to update the highest one, since it is not rewritten.
            context.picture_id_manager.input(picture_id);
        }

        if filter_spatial_layers {
            context.change_spatial_layer(layers.spatial, picture_id);
        }

        context.change_temporal_layer(layers.temporal, picture_id);

        Some(Processed {
            marker: (!filter_spatial_layers || packet_spatial == layers.spatial)
                && self.end_of_frame,
            encoder: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::dependency_descriptor::DependencyDescriptor;
    use super::super::test_utils::{TestPacket, L1T2_KEY_FRAME};
    use super::super::{process_rtp_packet, CodecKind, EncodingContextParams, ParsingContext};
    use super::*;

    const MAX_PICTURE_ID: u16 = 0x7FFF;

    fn context(params: EncodingContextParams, sync: bool, target: Option<u8>) -> EncodingContext {
        let mut context = EncodingContext::new(CodecKind::Vp9, params);

        if sync {
            context.sync_required();
        }
        if !params.simulcast {
            context.set_current_spatial_layer(Some(0));
            context.set_target_spatial_layer(Some(0));
        }

        context.set_current_temporal_layer(target);
        context.set_target_temporal_layer(target);

        context
    }

    fn params(temporal_layers: u8) -> EncodingContextParams {
        EncodingContextParams {
            temporal_layers,
            ..Default::default()
        }
    }

    /// Packet with the I, L, B, E and U bits.
    fn process(context: &mut EncodingContext, picture_id: u16, temporal_layer: u8) -> bool {
        let [high, low] = picture_id.to_be_bytes();
        let payload = [0xAD, high | 0x80, low, temporal_layer << 5 | 0x10, 0, 0];

        PayloadDescriptor::parse(&payload)
            .unwrap()
            .process(context)
            .is_some()
    }

    #[test]
    fn parse() {
        assert_eq!(
            PayloadDescriptor::parse(&[0xAD, 0x81, 0x2C, 0x37, 9]),
            Some(PayloadDescriptor {
                picture_id: Some(300),
                has_two_bytes_picture_id: true,
                is_inter_picture: false,
                start_of_frame: true,
                end_of_frame: true,
                layers: Some(Layers {
                    spatial: 3,
                    temporal: 1,
                    switching_up_point: true,
                    inter_layer_dependency: true,
                    tl0_picture_index: Some(9),
                }),
                is_key_frame: false,
            })
        );

        let is_key_frame = |data: &[u8]| PayloadDescriptor::parse(data).unwrap().is_key_frame;

        assert!(is_key_frame(&[0x08]));
        assert!(is_key_frame(&[0x28, 0x20, 0]));
        assert!(!is_key_frame(&[0x48]));
        assert!(!is_key_frame(&[0x04]));

        for truncated in [
            &[][..],
            &[0x80],
            &[0x80, 0x80],
            &[0x20],
            &[0x20, 0],
            &[0x30, 0],
        ] {
            assert_eq!(PayloadDescriptor::parse(truncated), None);
        }
    }

    #[test]
    fn drop_higher_temporal_layers_after_a_wrap() {
        let mut context = context(params(3), true, Some(0));

        assert!(process(&mut context, MAX_PICTURE_ID, 0));
        assert!(process(&mut context, 0, 0));
        assert!(!process(&mut context, 1, 1));
    }

    #[test]
    fn unordered_packets() {
        const START: u16 = MAX_PICTURE_ID - 20;

        let mut context = context(params(3), true, None);

        // Picture id, new target layer if any, and layers sent.
        for (picture_id, target, sent) in [
            (START, Some(0), [true, false]),
            (START + 1, None, [true, false]),
            (START + 2, None, [true, false]),
            (START + 10, Some(1), [true, true]),
            (START + 11, None, [true, true]),
            (START + 3, None, [true, false]), // Old packet.
            (START + 12, None, [true, true]),
            (START + 14, Some(0), [true, false]),
            (START + 13, None, [true, true]), // Old packet.
            (START + 15, Some(1), [true, true]),
            (0, Some(0), [true, false]),
            (1, None, [true, false]),
            (START + 16, None, [true, true]), // Old packet.
        ] {
            if target.is_some() {
                context.set_target_temporal_layer(target);
            }

            assert_eq!(
                [0, 1].map(|layer| process(&mut context, picture_id, layer)),
                sent,
                "{picture_id}"
            );
        }
    }

    #[test]
    fn upgrades_do_not_exceed_the_target_temporal_layer() {
        for current in [None, Some(0)] {
            let mut context = context(params(3), true, current);

            context.set_target_temporal_layer(Some(1));
            assert!(!process(&mut context, 1, 2));
            assert_eq!(context.current_layers().temporal, current);
            assert!(process(&mut context, 2, 1));
            assert_eq!(context.current_layers().temporal, Some(1));
            assert!(!process(&mut context, 3, 2));
        }
    }

    #[test]
    fn sender_with_7_bits_picture_ids() {
        let mut parsing_context = ParsingContext::default();
        let mut context = context(params(3), true, Some(0));
        let mut process = |context: &mut EncodingContext, picture_id: u8, temporal_layer: u8| {
            let mut packet =
                TestPacket::new(&[0xAD, picture_id, temporal_layer << 5 | 0x10, 0, 0, 0]);
            let handlers =
                process_rtp_packet(CodecKind::Vp9, &mut packet, &mut parsing_context).unwrap();

            handlers.process(context, &mut packet).is_some()
        };

        for picture_id in [126, 127, 0, 1] {
            assert!(process(&mut context, picture_id, 0));
        }

        context.set_target_temporal_layer(Some(1));
        assert!(process(&mut context, 2, 1));
        assert_eq!(context.current_layers().temporal, Some(1));
    }

    #[test]
    fn simulcast_does_not_filter_spatial_layers() {
        let mut context = context(
            EncodingContextParams {
                spatial_layers: 3,
                temporal_layers: 3,
                simulcast: true,
                ..Default::default()
            },
            true,
            Some(0),
        );

        assert!(process(&mut context, 1, 0));
        assert!(!process(&mut context, 2, 1));
        context.set_target_temporal_layer(Some(1));
        assert!(process(&mut context, 3, 1));
        // Other stream.
        context.sync_required();
        assert!(process(&mut context, 1000, 0));
        assert!(process(&mut context, 1001, 1));
        assert!(!process(&mut context, 1002, 2));
    }

    /// Spatial layers change in key frames, except when downgrading in full SVC.
    #[test]
    fn spatial_layers() {
        for ksvc in [false, true] {
            let mut context = context(
                EncodingContextParams {
                    spatial_layers: 2,
                    ksvc,
                    ..Default::default()
                },
                true,
                Some(0),
            );
            let mut process = |flags: u8, picture_id: u8, spatial_layer: u8, target: u8| {
                context.set_target_spatial_layer(Some(target));
                PayloadDescriptor::parse(&[0xA0 | flags, 0x80, picture_id, spatial_layer << 1, 0])
                    .unwrap()
                    .process(&mut context)
                    .map(|processed| processed.marker)
            };
            const KEY: u8 = 0x0C;
            const DELTA: u8 = 0x4C;

            assert_eq!(process(KEY, 1, 0, 0), Some(true));
            assert_eq!(process(DELTA, 2, 0, 1), Some(true));
            assert_eq!(process(DELTA, 2, 1, 1), None);
            // Upgrade. The lower layer is still needed in key frames.
            assert_eq!(process(KEY, 3, 0, 1), Some(false));
            assert_eq!(process(KEY, 3, 1, 1), Some(true));
            assert_eq!(process(DELTA, 4, 0, 1), (!ksvc).then_some(false));
            assert_eq!(process(DELTA, 4, 1, 1), Some(true));
            // Downgrade.
            assert_eq!(process(DELTA, 5, 0, 0), (!ksvc).then_some(true));
            assert_eq!(process(DELTA, 5, 1, 0), ksvc.then_some(true));
            assert_eq!(process(KEY, 6, 0, 0), Some(true));
            assert_eq!(process(DELTA, 6, 1, 0), None);
        }
    }

    #[test]
    fn dependency_descriptor_only_serves_consumers_that_negotiated_it() {
        for (prefer_dependency_descriptor, bitmask) in [(true, Some(0b01)), (false, None)] {
            let mut parsing_context = ParsingContext::default();
            let mut context = context(
                EncodingContextParams {
                    prefer_dependency_descriptor,
                    ..params(2)
                },
                false,
                Some(0),
            );

            DependencyDescriptor::parse(
                &L1T2_KEY_FRAME,
                &mut parsing_context.dependency_descriptor,
            )
            .unwrap();

            let mut packet = TestPacket::new(&[0xAD, 0x80, 0, 0, 0, 0])
                .with_dependency_descriptor(&[0x00, 0x00, 0xE8], 4);
            let handlers =
                process_rtp_packet(CodecKind::Vp9, &mut packet, &mut parsing_context).unwrap();

            assert!(handlers.process(&mut context, &mut packet).is_some());

            let sent = DependencyDescriptor::parse(
                &packet.dependency_descriptor.unwrap(),
                &mut parsing_context.dependency_descriptor,
            )
            .unwrap();

            assert_eq!(sent.active_decode_targets_bitmask, bitmask);
        }
    }
}
