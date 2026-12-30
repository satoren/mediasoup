//! AV1 payload. The layers of the frame are only told by the Dependency Descriptor.

/// Aggregation header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PayloadDescriptor {
    /// Z: The first OBU element continues one of the previous packet.
    pub(crate) continues_obu: bool,
    /// Y: The last OBU element continues in the next packet.
    pub(crate) obu_continues: bool,
    /// W: Number of OBU elements, or 0 if every one of them carries its length.
    pub(crate) obu_count: u8,
    /// N: First packet of a coded video sequence.
    pub(crate) starts_sequence: bool,
    /// Whether the packet starts a key frame.
    pub(crate) is_key_frame: bool,
}

impl PayloadDescriptor {
    pub(crate) fn parse(data: &[u8]) -> Option<Self> {
        let byte = *data.first()?;
        let continues_obu = byte & 0x80 != 0;
        let starts_sequence = byte & 0x08 != 0;

        Some(Self {
            continues_obu,
            obu_continues: byte & 0x40 != 0,
            obu_count: (byte >> 4) & 0x03,
            starts_sequence,
            // A coded video sequence starts with a key frame, and not in the middle of an OBU.
            is_key_frame: starts_sequence && !continues_obu,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::dependency_descriptor::tests::L3T3_KEY_KEY_FRAME;
    use super::super::test_utils::TestPacket;
    use super::super::{
        process_rtp_packet, CodecKind, EncodingContext, EncodingContextParams, ParsingContext,
    };
    use super::*;

    #[test]
    fn aggregation_header() {
        assert_eq!(
            PayloadDescriptor::parse(&[0x68, 0x0a, 0x0b]),
            Some(PayloadDescriptor {
                continues_obu: false,
                obu_continues: true,
                obu_count: 2,
                starts_sequence: true,
                is_key_frame: true,
            })
        );
        assert_eq!(PayloadDescriptor::parse(&[]), None);

        for (byte, expected) in [(0x08, true), (0x88, false), (0x80, false), (0x00, false)] {
            assert_eq!(
                PayloadDescriptor::parse(&[byte]).unwrap().is_key_frame,
                expected
            );
        }
    }

    #[test]
    fn without_dependency_descriptor() {
        for (byte, is_key_frame) in [(0x18, true), (0x10, false)] {
            let mut packet = TestPacket::new(&[byte, 0x0a, 0x0b]);
            let handlers =
                process_rtp_packet(CodecKind::Av1, &mut packet, &mut ParsingContext::default())
                    .unwrap();

            assert_eq!(handlers.is_key_frame(), is_key_frame);
            assert_eq!(handlers.dependency_descriptor_max_length(), 0);
            assert_eq!(
                (handlers.spatial_layer(), handlers.temporal_layer()),
                (0, 0)
            );
        }
    }

    /// It is used no matter whether the Consumer negotiated it. The target spatial layer is not set
    /// in simulcast.
    #[test]
    fn simulcast_with_dependency_descriptor() {
        let mut parsing_context = ParsingContext::default();
        let mut packet = TestPacket::new(&[]).with_dependency_descriptor(&L3T3_KEY_KEY_FRAME, 255);
        let handlers =
            process_rtp_packet(CodecKind::Av1, &mut packet, &mut parsing_context).unwrap();
        let mut context = EncodingContext::new(
            CodecKind::Av1,
            EncodingContextParams {
                spatial_layers: 3,
                temporal_layers: 3,
                simulcast: true,
                ..Default::default()
            },
        );

        assert!(handlers.dependency_descriptor_max_length() > 0);
        context.sync_required();
        context.set_current_temporal_layer(Some(0));
        context.set_target_temporal_layer(Some(0));

        let processed = handlers.process(&mut context, &mut packet).unwrap();

        assert!(processed.encoder.is_some());
    }
}
