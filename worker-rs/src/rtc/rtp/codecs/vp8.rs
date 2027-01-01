//! VP8 payload, see RFC 7741.
//!
//! ```text
//! Single octet PictureID (M = 0)        Dual octet PictureID (M = 1)
//! ==============================        ============================
//!
//!     0 1 2 3 4 5 6 7                       0 1 2 3 4 5 6 7
//!    +-+-+-+-+-+-+-+-+                     +-+-+-+-+-+-+-+-+
//!    |X|R|N|S|R| PID | (REQUIRED)          |X|R|N|S|R| PID | (REQUIRED)
//!    +-+-+-+-+-+-+-+-+                     +-+-+-+-+-+-+-+-+
//! X: |I|L|T|K| RSV   | (OPTIONAL)       X: |I|L|T|K| RSV   | (OPTIONAL)
//!    +-+-+-+-+-+-+-+-+                     +-+-+-+-+-+-+-+-+
//! I: |M| PictureID   | (OPTIONAL)       I: |M| PictureID   | (OPTIONAL)
//!    +-+-+-+-+-+-+-+-+                     +-+-+-+-+-+-+-+-+
//! L: |   TL0PICIDX   | (OPTIONAL)          |   PictureID   |
//!    +-+-+-+-+-+-+-+-+                     +-+-+-+-+-+-+-+-+
//! T/K:|TID|Y| KEYIDX | (OPTIONAL)       L: |   TL0PICIDX   | (OPTIONAL)
//!    +-+-+-+-+-+-+-+-+                     +-+-+-+-+-+-+-+-+
//!                                     T/K: |TID|Y| KEYIDX  | (OPTIONAL)
//!                                          +-+-+-+-+-+-+-+-+
//! ```

use super::picture_id_unwrapper::PictureIdUnwrapper;
use super::{Encoder, EncodingContext, PacketPayload, Processed};
use crate::rtc::seq_manager::SeqManager;

/// Offset of the picture id, if present.
const PICTURE_ID_OFFSET: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PayloadDescriptor {
    /// Extended to 15 bits by [`Self::process_rtp_packet()`].
    pub(crate) picture_id: Option<u16>,
    /// Whether the sender used 15 bits for the picture id rather than 7.
    pub(crate) has_two_bytes_picture_id: bool,
    pub(crate) tl0_picture_index: Option<u8>,
    pub(crate) temporal_layer: Option<u8>,
    /// Layer sync bit (Y).
    pub(crate) layer_sync: bool,
    pub(crate) is_key_frame: bool,
}

impl PayloadDescriptor {
    pub(crate) fn parse(data: &[u8]) -> Option<Self> {
        let mut bytes = data.iter().copied();
        let first = bytes.next()?;
        let flags = if first & 0x80 != 0 { bytes.next()? } else { 0 };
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
        let tl0_picture_index = if flags & 0x40 != 0 {
            Some(bytes.next()?)
        } else {
            None
        };
        let layers = if flags & 0x30 != 0 {
            Some(bytes.next()?)
        } else {
            None
        };
        // Start of the first partition (S = 1 and PID = 0) whose inverse key frame bit is not set.
        let is_key_frame =
            first & 0x17 == 0x10 && bytes.next().is_some_and(|byte| byte & 0x01 == 0);

        Some(Self {
            picture_id,
            has_two_bytes_picture_id,
            tl0_picture_index,
            temporal_layer: layers.map(|byte| byte >> 6),
            layer_sync: layers.is_some_and(|byte| byte & 0x20 != 0),
            is_key_frame,
        })
    }

    /// Parses a received packet, giving its picture id 15 bits. The outer `Option` is `None` if the
    /// packet must not be forwarded, and the inner one if it only has padding.
    pub(super) fn process_rtp_packet(
        packet: &mut impl PacketPayload,
        picture_id_unwrapper: &mut PictureIdUnwrapper,
    ) -> Option<Option<Self>> {
        if packet.payload().is_empty() {
            return Some(None);
        }

        let mut descriptor = Self::parse(packet.payload())?;

        if let Some(received) = descriptor.picture_id {
            let picture_id =
                picture_id_unwrapper.unwrap(received, descriptor.has_two_bytes_picture_id);

            if !descriptor.has_two_bytes_picture_id {
                // Consumers always write 15 bits, so do not forward the packet without space for them.
                if !packet.shift_payload(PICTURE_ID_OFFSET, 1) {
                    return None;
                }
            }

            // NOTE: Pipe Consumers do not rewrite the picture id, so the packet must have the extended
            // one. Otherwise the other Worker would see picture ids of 15 bits that wrap at 7 bits.
            descriptor.picture_id = Some(picture_id);
            write_picture_id(packet.payload_mut(), picture_id);
        }

        Some(Some(descriptor))
    }

    pub(super) fn process(
        &self,
        context: &mut EncodingContext,
        payload: &mut [u8],
    ) -> Option<Processed> {
        let ids = self.picture_id.zip(self.tl0_picture_index);

        if let Some((picture_id, tl0_picture_index)) = ids.filter(|_| context.sync_required) {
            context.picture_id_manager.sync(picture_id.wrapping_sub(1));
            context
                .tl0_picture_index_manager
                .sync(u16::from(tl0_picture_index).wrapping_sub(1));
            context.sync_required = false;
        }

        context.set_current_spatial_layer(Some(0));

        match self.temporal_layer {
            Some(temporal_layer) => {
                if !self.process_temporal_layer(context, temporal_layer) {
                    return None;
                }
            }
            // There is a single layer.
            None => context.set_current_temporal_layer(Some(0)),
        }

        // Do not send dropped ones.
        let picture_id = match self.picture_id {
            Some(picture_id) => Some(context.picture_id_manager.input(picture_id)?),
            None => None,
        };
        let tl0_picture_index = match self.tl0_picture_index {
            Some(index) => Some(context.tl0_picture_index_manager.input(index.into())? as u8),
            None => None,
        };

        let encoder = picture_id
            .zip(tl0_picture_index)
            .map(|(picture_id, tl0_picture_index)| {
                self.encode(payload, picture_id, tl0_picture_index);

                Encoder::Vp8 {
                    picture_id,
                    tl0_picture_index,
                }
            });

        Some(Processed {
            marker: false,
            encoder,
        })
    }

    /// Returns whether the picture must be sent. The layer only changes in pictures never seen before,
    /// so that they are sent or dropped as a whole.
    fn process_temporal_layer(&self, context: &mut EncodingContext, temporal_layer: u8) -> bool {
        let max_picture_id = context.picture_id_manager.max_input();
        let is_new = self
            .picture_id
            .is_none_or(|id| SeqManager::<15>::is_higher(id, max_picture_id));
        let is_old = self
            .picture_id
            .is_some_and(|id| SeqManager::<15>::is_lower(id, max_picture_id));
        let picture_id = self.picture_id.unwrap_or(0);
        let temporal_layer = Some(temporal_layer);
        let target = context.target_layers().temporal;
        let mut current = context.current_layers().temporal;

        if is_new {
            context.forget_old_layer_changes(picture_id);

            // Upgrade only if no dropped picture can be referenced. That is in a layer sync picture of
            // the target layer, which only depends on lower ones, or in a key frame.
            let can_upgrade = target > current
                && (self.is_key_frame || (temporal_layer == target && self.layer_sync));
            // Downgrade in a picture of the target layer, so the change always happens in a packet
            // that is sent.
            let can_downgrade = target < current && temporal_layer == target;

            if can_upgrade || can_downgrade {
                current = target;
            }
        }

        let layer_for_picture = if is_old {
            context.temporal_layer_for_frame(picture_id)
        } else {
            current
        };

        if temporal_layer > layer_for_picture {
            // Drop it, so its other packets are also dropped and there is no gap in the picture ids.
            if is_new && self.picture_id.is_some() {
                context.picture_id_manager.drop(picture_id);

                if let Some(index) = self.tl0_picture_index.filter(|_| temporal_layer == Some(0)) {
                    context.tl0_picture_index_manager.drop(index.into());
                }
            }

            return false;
        }

        context.change_temporal_layer(current, picture_id);

        true
    }

    /// Writes the given values in the payload if it has those fields. The picture id takes 15 bits.
    pub(super) fn encode(&self, payload: &mut [u8], picture_id: u16, tl0_picture_index: u8) {
        let mut offset = PICTURE_ID_OFFSET;

        if self.picture_id.is_some() {
            write_picture_id(payload, picture_id);
            offset += 2;
        }

        if self.tl0_picture_index.is_some() {
            if let Some(byte) = payload.get_mut(offset) {
                *byte = tl0_picture_index;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn restore(&self, payload: &mut [u8]) {
        if let Some((picture_id, tl0_picture_index)) = self.picture_id.zip(self.tl0_picture_index) {
            self.encode(payload, picture_id, tl0_picture_index);
        }
    }
}

fn write_picture_id(payload: &mut [u8], picture_id: u16) {
    if let Some(field) = payload.get_mut(PICTURE_ID_OFFSET..PICTURE_ID_OFFSET + 2) {
        field.copy_from_slice(&(picture_id | 0x8000).to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::TestPacket;
    use super::super::{
        process_rtp_packet, CodecKind, EncodingContextParams, ParsingContext,
        PayloadDescriptorHandler,
    };
    use super::*;

    const MAX_PICTURE_ID: u16 = 0x7FFF;

    fn descriptor() -> PayloadDescriptor {
        PayloadDescriptor {
            picture_id: None,
            has_two_bytes_picture_id: false,
            tl0_picture_index: None,
            temporal_layer: None,
            layer_sync: false,
            is_key_frame: false,
        }
    }

    #[test]
    fn parse() {
        for (data, expected) in [
            (
                &[0xd0, 0x80, 0x11, 0x00][..],
                Some(PayloadDescriptor {
                    picture_id: Some(17),
                    is_key_frame: true,
                    ..descriptor()
                }),
            ),
            (
                &[0x90, 0x80, 0x81, 0x2C, 0x00],
                Some(PayloadDescriptor {
                    picture_id: Some(300),
                    has_two_bytes_picture_id: true,
                    is_key_frame: true,
                    ..descriptor()
                }),
            ),
            (
                &[0x88, 0x3e, 0xe4, 0x00],
                Some(PayloadDescriptor {
                    temporal_layer: Some(3),
                    layer_sync: true,
                    ..descriptor()
                }),
            ),
            (
                &[0xd0, 0xc0, 0x80, 0x11, 0x03],
                Some(PayloadDescriptor {
                    picture_id: Some(17),
                    has_two_bytes_picture_id: true,
                    tl0_picture_index: Some(3),
                    ..descriptor()
                }),
            ),
            (&[0x50, 0x01], Some(descriptor())),
            (
                &[0x50, 0x00],
                Some(PayloadDescriptor {
                    is_key_frame: true,
                    ..descriptor()
                }),
            ),
            // Second partition.
            (&[0x51, 0x00], Some(descriptor())),
            // Truncated.
            (&[], None),
            (&[0x80], None),
            (&[0xd0, 0x80], None),
            (&[0xd0, 0x80, 0x80], None),
            (&[0xd0, 0x40], None),
            (&[0xd0, 0x20], None),
            (&[0xd0, 0x10], None),
        ] {
            assert_eq!(PayloadDescriptor::parse(data), expected, "{data:x?}");
        }
    }

    #[test]
    fn encode_and_restore() {
        let original = [0xd0, 0xc0, 0x80, 0x11, 0x03];
        let mut data = original;
        let descriptor = PayloadDescriptor::parse(&original).unwrap();

        descriptor.encode(&mut data, 20, 1);
        assert_eq!(data, [0xd0, 0xc0, 0x80, 20, 1]);
        descriptor.restore(&mut data);
        assert_eq!(data, original);

        // Without those fields nothing changes.
        let mut data = [0x88, 0x3e, 0xe4, 0x00];

        PayloadDescriptor::parse(&data)
            .unwrap()
            .encode(&mut data, 20, 1);
        assert_eq!(data, [0x88, 0x3e, 0xe4, 0x00]);
    }

    #[test]
    fn picture_id_is_widened() {
        let mut context = ParsingContext::default();
        let mut process = |payload: &[u8], capacity| {
            let mut packet = TestPacket::new(payload);

            packet.payload_capacity = capacity;

            process_rtp_packet(CodecKind::Vp8, &mut packet, &mut context)
                .map(|handlers| (packet.payload, handlers.get(true).is_some()))
        };

        assert_eq!(
            process(&[0x90, 0xc0, 127, 5, 9], 6),
            Some((vec![0x90, 0xc0, 0x80, 127, 5, 9], true))
        );
        assert_eq!(
            process(&[0x90, 0xc0, 0, 5, 9], 6),
            Some((vec![0x90, 0xc0, 0x80, 128, 5, 9], true))
        );
        // There is no space.
        assert_eq!(process(&[0x90, 0xc0, 1, 5, 9], 5), None);
        // Not valid.
        assert_eq!(process(&[0x90, 0xc0], 5), None);
        // Just padding.
        assert_eq!(process(&[], 5), Some((vec![], false)));
    }

    struct Stream(EncodingContext);

    impl Stream {
        fn new(sync: bool, temporal_layers: u8, target: u8) -> Self {
            let mut context = EncodingContext::new(
                CodecKind::Vp8,
                EncodingContextParams {
                    temporal_layers,
                    ..Default::default()
                },
            );

            if sync {
                context.sync_required();
            }

            context.set_current_temporal_layer(Some(0));
            context.set_target_temporal_layer(Some(target));

            Self(context)
        }

        fn set_target(&mut self, layer: u8) {
            self.0.set_target_temporal_layer(Some(layer));
        }

        fn current(&self) -> Option<u8> {
            self.0.current_layers().temporal
        }

        /// Picture id and TL0PICIDX of the packet once sent.
        fn process(
            &mut self,
            picture_id: u16,
            tl0_picture_index: u8,
            temporal_layer: u8,
            layer_sync: bool,
            key_frame: bool,
        ) -> Option<(u16, u8)> {
            let [high, low] = picture_id.to_be_bytes();
            let layers = temporal_layer << 6 | u8::from(layer_sync) << 5;
            let mut payload = [
                0x90,
                0xe0,
                high | 0x80,
                low,
                tl0_picture_index,
                layers,
                u8::from(!key_frame),
            ];
            let descriptor = PayloadDescriptor::parse(&payload).unwrap();

            assert_eq!(descriptor.is_key_frame, key_frame);
            descriptor.process(&mut self.0, &mut payload)?;

            let sent = PayloadDescriptor::parse(&payload).unwrap();

            sent.picture_id.zip(sent.tl0_picture_index)
        }

        fn sync_picture(
            &mut self,
            picture_id: u16,
            tl0_picture_index: u8,
            temporal_layer: u8,
        ) -> Option<(u16, u8)> {
            self.process(picture_id, tl0_picture_index, temporal_layer, true, false)
        }
    }

    #[test]
    fn drop_higher_layers() {
        // TL0PICIDX is not dropped with a higher layer.
        let mut stream = Stream::new(false, 2, 0);

        assert_eq!(stream.sync_picture(0, 0, 0), Some((0, 0)));
        assert_eq!(stream.sync_picture(2, 1, 1), None);
        assert_eq!(stream.sync_picture(1, 1, 0), Some((1, 1)));

        // Wrap.
        let mut stream = Stream::new(true, 2, 0);

        assert_eq!(stream.sync_picture(MAX_PICTURE_ID, 0, 0), Some((1, 1)));
        assert_eq!(stream.sync_picture(0, 0, 0), Some((2, 1)));
        assert_eq!(stream.sync_picture(1, 0, 1), None);

        // Old packet, and other whose layer is not the target one.
        let mut stream = Stream::new(true, 2, 0);

        assert_eq!(stream.sync_picture(1, 0, 0), Some((1, 1)));
        assert_eq!(stream.sync_picture(2, 0, 0), Some((2, 1)));
        assert_eq!(stream.sync_picture(0, 0, 1), None);
        stream.set_target(2);
        assert_eq!(stream.sync_picture(3, 0, 1), None);
        assert_eq!(stream.current(), Some(0));
        // There is no gap.
        assert_eq!(stream.sync_picture(4, 1, 0), Some((3, 2)));
    }

    #[test]
    fn pictures_are_not_cut_when_downgrading() {
        let mut stream = Stream::new(true, 2, 1);

        assert_eq!(stream.sync_picture(1, 0, 0), Some((1, 1)));
        assert_eq!(stream.sync_picture(2, 0, 1), Some((2, 1)));
        assert_eq!(stream.current(), Some(1));
        stream.set_target(0);
        assert_eq!(stream.sync_picture(2, 0, 1), Some((2, 1)));
        assert_eq!(stream.sync_picture(3, 0, 1), Some((3, 1)));
        assert_eq!(stream.current(), Some(1));
        assert_eq!(stream.sync_picture(4, 1, 0), Some((4, 2)));
        assert_eq!(stream.current(), Some(0));
        assert_eq!(stream.sync_picture(5, 1, 1), None);
        // Reordered.
        assert_eq!(stream.sync_picture(3, 0, 1), Some((3, 1)));
        assert_eq!(stream.current(), Some(0));
    }

    /// Without the layers changing meanwhile, picture ids wrap and the last changes look newer than any
    /// picture.
    #[test]
    fn reordered_pictures_long_after_a_layer_change() {
        let mut stream = Stream::new(true, 2, 0);

        stream.0.set_current_temporal_layer(Some(1));
        assert!(stream.sync_picture(3, 1, 0).is_some());
        stream.set_target(1);
        assert!(stream.sync_picture(4, 1, 1).is_some());

        for id in 5..u32::from(MAX_PICTURE_ID) * 2 {
            // One out of 100 pictures, of the highest layer, comes after the next one.
            let id = match id % 100 {
                50 => id + 1,
                51 => id - 1,
                _ => id,
            };
            let temporal_layer = u8::from(matches!(id % 100, 50));

            assert!(
                stream
                    .sync_picture(id as u16 & MAX_PICTURE_ID, 1, temporal_layer)
                    .is_some(),
                "{id}"
            );
        }
    }

    #[test]
    fn upgrades() {
        let mut stream = Stream::new(true, 2, 1);

        assert_eq!(stream.process(1, 0, 1, false, false), None);
        assert_eq!(stream.current(), Some(0));
        assert!(stream.process(2, 0, 1, true, false).is_some());
        assert_eq!(stream.current(), Some(1));

        let mut stream = Stream::new(true, 2, 1);

        assert!(stream.process(1, 0, 0, false, true).is_some());
        assert_eq!(stream.current(), Some(1));
        assert!(stream.process(2, 0, 1, false, false).is_some());
    }

    #[test]
    fn retransmissions_use_their_encoder() {
        let mut stream = Stream::new(false, 3, 3);
        let original = [0x80, 0xe0, 0x80, 0x01, 0x01, 0xe8, 0x40, 0x7a, 0xd8];
        let mut descriptor = PayloadDescriptor::parse(&original).unwrap();

        stream.0.set_current_temporal_layer(Some(3));

        let encoders = [1, 2].map(|picture_id| {
            descriptor.picture_id = Some(picture_id);
            descriptor
                .process(&mut stream.0, &mut original.clone())
                .unwrap()
                .encoder
                .unwrap()
        });
        let handler = PayloadDescriptorHandler::Vp8(descriptor);

        for (encoder, picture_id) in encoders.iter().zip([1, 2]) {
            let mut packet = TestPacket::new(&original);

            handler.encode(&mut packet, encoder);
            assert_eq!(packet.payload[..4], [0x80, 0xe0, 0x80, picture_id]);
        }
    }

    #[test]
    fn sender_with_7_bits_picture_ids() {
        let mut parsing_context = ParsingContext::default();
        let mut stream = Stream::new(true, 2, 0);
        let mut forward = |picture_id: u8, tl0_picture_index: u8, temporal_layer: u8| {
            let mut packet = TestPacket::new(&[
                0x90,
                0xE0,
                picture_id,
                tl0_picture_index,
                temporal_layer << 6 | 0x20,
                0x01,
            ]);
            let handlers =
                process_rtp_packet(CodecKind::Vp8, &mut packet, &mut parsing_context).unwrap();

            handlers.process(&mut stream.0, &mut packet)?;
            PayloadDescriptor::parse(&packet.payload)?.picture_id
        };
        let first = forward(126, 10, 0).unwrap();

        assert_eq!(forward(127, 10, 1), None);
        assert_eq!(forward(0, 11, 0), Some(first + 1));
        assert_eq!(forward(1, 11, 1), None);
        assert_eq!(forward(2, 12, 0), Some(first + 2));
    }
}
