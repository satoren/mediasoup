//! Payload descriptors of the codecs, which tell key frames and layers, filter the layers that a
//! Consumer does not want and rewrite what makes its stream continuous.
//!
//! - The Producer calls [`process_rtp_packet()`] for every received packet and stores the returned
//!   [`PayloadDescriptorHandlers`] with it.
//! - Every Consumer calls [`PayloadDescriptorHandlers::process()`] with its own [`EncodingContext`],
//!   and sends the packet. If the packet is not a clone, it then calls
//!   [`PayloadDescriptorHandlers::restore()`] so that the next Consumer gets the packet as received.
//! - To retransmit it, the Consumer calls [`PayloadDescriptorHandlers::encode()`] with the [`Encoder`]
//!   that `process()` gave.

pub(crate) mod av1;
pub(crate) mod dependency_descriptor;
pub(crate) mod dependency_descriptor_payload_descriptor;
pub(crate) mod encoding_context;
pub(crate) mod h264;
mod h265;
pub(crate) mod opus;
pub(crate) mod picture_id_unwrapper;
pub(crate) mod vp8;
pub(crate) mod vp9;

pub(crate) use encoding_context::{EncodingContext, EncodingContextParams};

use super::packet::Packet;
use super::parameters::CodecMimeType;
use crate::types::{MimeType, MimeTypeAudio, MimeTypeVideo};
use dependency_descriptor::DependencyDescriptor;
use dependency_descriptor_payload_descriptor::DependencyDescriptorPayloadDescriptor;
use picture_id_unwrapper::PictureIdUnwrapper;

/// What the codecs need from a RTP packet.
pub(crate) trait PacketPayload {
    /// Payload without padding.
    fn payload(&self) -> &[u8];

    fn payload_mut(&mut self) -> &mut [u8];

    /// Makes room for `delta` bytes (or removes `-delta`) at the given offset of the payload, which
    /// removes any padding. It returns `false` and does nothing if there is no space.
    fn shift_payload(&mut self, offset: usize, delta: isize) -> bool;

    /// Value of the Dependency Descriptor RTP header extension. `None` if the packet does not carry it.
    fn dependency_descriptor(&self) -> Option<&[u8]>;

    /// Replaces the value above, taking the padding that follows it if needed. It returns `false` and
    /// does nothing if there is no space.
    fn update_dependency_descriptor(&mut self, data: &[u8]) -> bool;
}

impl PacketPayload for Packet {
    fn payload(&self) -> &[u8] {
        self.payload()
    }

    fn payload_mut(&mut self) -> &mut [u8] {
        self.payload_mut()
    }

    fn shift_payload(&mut self, offset: usize, delta: isize) -> bool {
        self.shift_payload(offset, delta)
    }

    fn dependency_descriptor(&self) -> Option<&[u8]> {
        self.dependency_descriptor()
    }

    fn update_dependency_descriptor(&mut self, data: &[u8]) -> bool {
        self.update_dependency_descriptor(data)
    }
}

/// Codecs with a known payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodecKind {
    /// Also multiopus.
    Opus,
    Vp8,
    Vp9,
    H264,
    H265,
    Av1,
}

impl CodecKind {
    /// `None` if nothing is known about the payload of the codec.
    pub(crate) fn new(mime_type: CodecMimeType) -> Option<Self> {
        match mime_type.0 {
            MimeType::Audio(MimeTypeAudio::Opus | MimeTypeAudio::MultiChannelOpus) => {
                Some(Self::Opus)
            }
            MimeType::Video(MimeTypeVideo::Vp8) => Some(Self::Vp8),
            MimeType::Video(MimeTypeVideo::Vp9) => Some(Self::Vp9),
            MimeType::Video(MimeTypeVideo::H264) => Some(Self::H264),
            MimeType::Video(MimeTypeVideo::H265) => Some(Self::H265),
            MimeType::Video(MimeTypeVideo::AV1) => Some(Self::Av1),
            _ => None,
        }
    }

    /// Bits that the codec numbers its frames with.
    ///
    /// H264, H265 and AV1 do not number them, so they are the ones of the Dependency Descriptor. Opus
    /// frame ids are never used.
    fn frame_id_length(self) -> u32 {
        match self {
            Self::Vp8 | Self::Vp9 => 15,
            Self::Opus | Self::H264 | Self::H265 | Self::Av1 => {
                dependency_descriptor::FRAME_ID_LENGTH
            }
        }
    }
}

/// State needed to parse the packets of a received stream.
#[derive(Debug, Default, Clone)]
pub(crate) struct ParsingContext {
    pub(crate) dependency_descriptor: dependency_descriptor::Context,
    pub(crate) picture_id_unwrapper: PictureIdUnwrapper,
}

/// How the payload of a packet was rewritten for a Consumer, so that its retransmissions are rewritten
/// the very same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Encoder {
    Vp8 {
        picture_id: u16,
        tl0_picture_index: u8,
    },
    DependencyDescriptor {
        frame_number: u16,
        active_decode_targets_bitmask: u32,
    },
}

/// Result of processing a packet that must be sent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Processed {
    /// The marker bit must be set, no matter how it was received.
    pub(crate) marker: bool,
    /// `None` if the payload was not rewritten.
    pub(crate) encoder: Option<Encoder>,
}

/// It is cheap to clone.
#[derive(Debug, Clone)]
pub(crate) enum PayloadDescriptorHandler {
    Opus(opus::PayloadDescriptor),
    Vp8(vp8::PayloadDescriptor),
    Vp9(vp9::PayloadDescriptor),
    /// Also H265.
    H264(h264::PayloadDescriptor),
    Av1(av1::PayloadDescriptor),
    DependencyDescriptor(DependencyDescriptorPayloadDescriptor),
}

impl PayloadDescriptorHandler {
    /// Decides whether the packet is sent, updating the current layers of the context, and rewrites
    /// it. `None` if it must be dropped.
    pub(crate) fn process(
        &self,
        context: &mut EncodingContext,
        packet: &mut impl PacketPayload,
    ) -> Option<Processed> {
        match self {
            Self::Opus(descriptor) => descriptor.process(context),
            Self::Vp8(descriptor) => descriptor.process(context, packet.payload_mut()),
            Self::Vp9(descriptor) => descriptor.process(context),
            Self::H264(descriptor) => descriptor.process(context),
            // Without Dependency Descriptor the layers are unknown, so nothing can be filtered out.
            Self::Av1(_) => Some(Processed::default()),
            Self::DependencyDescriptor(descriptor) => descriptor.process(context, packet),
        }
    }

    /// Rewrites the packet as `process()` did.
    pub(crate) fn encode(&self, packet: &mut impl PacketPayload, encoder: &Encoder) {
        match (self, *encoder) {
            (
                Self::Vp8(descriptor),
                Encoder::Vp8 {
                    picture_id,
                    tl0_picture_index,
                },
            ) => descriptor.encode(packet.payload_mut(), picture_id, tl0_picture_index),
            (
                Self::DependencyDescriptor(descriptor),
                Encoder::DependencyDescriptor {
                    frame_number,
                    active_decode_targets_bitmask,
                },
            ) => {
                descriptor.encode(packet, frame_number, active_decode_targets_bitmask);
            }
            _ => (),
        }
    }

    /// Leaves the packet as it was received.
    #[cfg(test)]
    pub(crate) fn restore(&self, packet: &mut impl PacketPayload) {
        match self {
            Self::Vp8(descriptor) => descriptor.restore(packet.payload_mut()),
            Self::DependencyDescriptor(descriptor) => {
                descriptor.dependency_descriptor().restore(packet);
            }
            Self::Opus(_) | Self::Vp9(_) | Self::H264(_) | Self::Av1(_) => (),
        }
    }

    pub(crate) fn spatial_layer(&self) -> u8 {
        match self {
            Self::Vp9(descriptor) => descriptor.spatial_layer(),
            Self::DependencyDescriptor(descriptor) => {
                descriptor.dependency_descriptor().spatial_layer
            }
            Self::Opus(_) | Self::Vp8(_) | Self::H264(_) | Self::Av1(_) => 0,
        }
    }

    pub(crate) fn temporal_layer(&self) -> u8 {
        match self {
            Self::Vp8(descriptor) => descriptor.temporal_layer.unwrap_or(0),
            Self::Vp9(descriptor) => descriptor.temporal_layer(),
            Self::H264(descriptor) => descriptor.temporal_layer(),
            Self::DependencyDescriptor(descriptor) => {
                descriptor.dependency_descriptor().temporal_layer
            }
            Self::Opus(_) | Self::Av1(_) => 0,
        }
    }

    pub(crate) fn is_key_frame(&self) -> bool {
        match self {
            Self::Opus(_) => false,
            Self::Vp8(descriptor) => descriptor.is_key_frame,
            Self::Vp9(descriptor) => descriptor.is_key_frame,
            Self::H264(descriptor) => descriptor.is_key_frame,
            Self::Av1(descriptor) => descriptor.is_key_frame,
            Self::DependencyDescriptor(descriptor) => {
                descriptor.dependency_descriptor().is_key_frame
            }
        }
    }

    /// Bytes that the Dependency Descriptor of the packet may take once rewritten, or 0 if it is never
    /// rewritten.
    pub(crate) fn dependency_descriptor_max_length(&self) -> usize {
        match self {
            Self::DependencyDescriptor(descriptor) => {
                descriptor.dependency_descriptor().max_length()
            }
            _ => 0,
        }
    }
}

/// Handlers of a packet. Methods that do not depend on a Consumer use the Dependency Descriptor one if
/// present.
#[derive(Debug, Default, Clone)]
pub(crate) struct PayloadDescriptorHandlers {
    /// The one of the codec.
    payload: Option<PayloadDescriptorHandler>,
    /// Only for the Consumers that negotiated the Dependency Descriptor.
    dependency_descriptor: Option<PayloadDescriptorHandler>,
}

impl PayloadDescriptorHandlers {
    /// The ones of an Opus payload.
    pub(crate) fn opus(payload: &[u8]) -> Self {
        Self {
            payload: opus::PayloadDescriptor::parse(payload).map(PayloadDescriptorHandler::Opus),
            dependency_descriptor: None,
        }
    }

    pub(crate) fn get(
        &self,
        prefer_dependency_descriptor: bool,
    ) -> Option<&PayloadDescriptorHandler> {
        self.dependency_descriptor
            .as_ref()
            .filter(|_| prefer_dependency_descriptor)
            .or(self.payload.as_ref())
    }

    /// See [`PayloadDescriptorHandler::process()`].
    pub(crate) fn process(
        &self,
        context: &mut EncodingContext,
        packet: &mut impl PacketPayload,
    ) -> Option<Processed> {
        match self.get(context.prefers_dependency_descriptor()) {
            Some(handler) => handler.process(context, packet),
            None => Some(Processed::default()),
        }
    }

    pub(crate) fn encode(&self, packet: &mut impl PacketPayload, encoder: &Encoder) {
        // NOTE: In AV1 it is the handler of the payload, but then there is no other one.
        let is_dependency_descriptor = matches!(encoder, Encoder::DependencyDescriptor { .. });

        if let Some(handler) = self.get(is_dependency_descriptor) {
            handler.encode(packet, encoder);
        }
    }

    #[cfg(test)]
    pub(crate) fn restore(
        &self,
        packet: &mut impl PacketPayload,
        prefer_dependency_descriptor: bool,
    ) {
        if let Some(handler) = self.get(prefer_dependency_descriptor) {
            handler.restore(packet);
        }
    }

    pub(crate) fn is_key_frame(&self) -> bool {
        self.get(true).is_some_and(|it| it.is_key_frame())
    }

    pub(crate) fn spatial_layer(&self) -> u8 {
        self.get(true).map_or(0, |it| it.spatial_layer())
    }

    pub(crate) fn temporal_layer(&self) -> u8 {
        self.get(true).map_or(0, |it| it.temporal_layer())
    }

    pub(crate) fn dependency_descriptor_max_length(&self) -> usize {
        self.get(true)
            .map_or(0, |it| it.dependency_descriptor_max_length())
    }
}

/// Parses a received packet, whose payload may be rewritten. `None` if the packet must not be
/// forwarded: its Dependency Descriptor or payload is not valid, or there is no space for what is
/// written into the latter.
pub(crate) fn process_rtp_packet(
    codec: CodecKind,
    packet: &mut impl PacketPayload,
    context: &mut ParsingContext,
) -> Option<PayloadDescriptorHandlers> {
    use PayloadDescriptorHandler as Handler;

    if codec == CodecKind::Opus {
        return Some(PayloadDescriptorHandlers::opus(packet.payload()));
    }

    let dependency_descriptor = match packet.dependency_descriptor() {
        Some(data) => Some(DependencyDescriptorPayloadDescriptor::new(
            DependencyDescriptor::parse(data, &mut context.dependency_descriptor)?,
        )),
        None => None,
    };
    // NOTE: The descriptor of the codec is also parsed if there is a Dependency Descriptor, for the
    // Consumers that did not negotiate the latter.
    let payload = match codec {
        CodecKind::Opus => None,
        CodecKind::Vp8 => {
            vp8::PayloadDescriptor::process_rtp_packet(packet, &mut context.picture_id_unwrapper)?
                .map(Handler::Vp8)
        }
        CodecKind::Vp9 => vp9::PayloadDescriptor::process_payload(
            packet.payload(),
            &mut context.picture_id_unwrapper,
        )?
        .map(Handler::Vp9),
        CodecKind::H264 | CodecKind::H265 => Some(Handler::H264(h264::PayloadDescriptor::new(
            if codec == CodecKind::H264 {
                h264::is_key_frame(packet.payload())
            } else {
                h265::is_key_frame(packet.payload())
            },
            dependency_descriptor
                .as_ref()
                .map(|descriptor| descriptor.dependency_descriptor()),
        ))),
        // NOTE: The Dependency Descriptor also serves the Consumers that did not negotiate it, since
        // nothing else tells the layers of AV1. An endpoint without it takes every frame for spatial
        // layer 0, so sending several ones would mix them up. See
        // https://issues.webrtc.org/issues/560293075.
        CodecKind::Av1 => {
            return Some(PayloadDescriptorHandlers {
                payload: match dependency_descriptor {
                    Some(descriptor) => Some(Handler::DependencyDescriptor(descriptor)),
                    None => av1::PayloadDescriptor::parse(packet.payload()).map(Handler::Av1),
                },
                dependency_descriptor: None,
            });
        }
    };

    Some(PayloadDescriptorHandlers {
        payload,
        dependency_descriptor: dependency_descriptor.map(Handler::DependencyDescriptor),
    })
}

#[cfg(test)]
pub(crate) mod test_utils {
    use super::*;

    /// Key frame number 232 of a L1T2 stream, with a chain and 2 decode targets, whose templates are:
    ///
    /// ```text
    /// id  sId  tId  indications
    ///  0    0    0  SS
    ///  1    0    0  SS
    ///  2    0    1  -D
    /// ```
    pub(crate) const L1T2_KEY_FRAME: [u8; 15] = [
        0x80, 0x00, 0xE8, 0x80, 0x01, 0x1E, 0xA8, 0x51, 0x41, 0x01, 0x0C, 0x13, 0xFC, 0x0B, 0x3C,
    ];

    /// Key frame number 79 of a L3T3_KEY stream captured from Chrome.
    ///
    /// ```text
    /// id  sId  tId  indications
    ///  1    0    0  SSS------
    ///  2    0    1  -DS------
    ///  3    0    2  --D------
    ///  4    0    2  --D------
    ///  6    1    0  ---SSS---
    ///  7    1    1  ----DS---
    ///  8    1    2  -----D---
    ///  9    1    2  -----D---
    /// 11    2    0  ------SSS
    /// 12    2    1  -------DS
    /// 13    2    2  --------D
    /// 14    2    2  --------D
    /// ```
    pub(crate) const L3T3_KEY_KEY_FRAME: [u8; 90] = [
        0xc0, 0x00, 0x4f, 0x80, 0x08, 0x14, 0x85, 0x21, 0x4e, 0xaa, 0xaa, 0xa8, 0x00, 0x06, 0x00,
        0x00, 0x40, 0x00, 0x10, 0x00, 0x02, 0xaa, 0x80, 0xa8, 0x00, 0x06, 0x00, 0x00, 0x40, 0x00,
        0x10, 0x00, 0x02, 0xa0, 0x00, 0xa8, 0x00, 0x06, 0x00, 0x00, 0x40, 0x00, 0x16, 0xd5, 0x49,
        0x24, 0x1b, 0x55, 0x24, 0x90, 0x6d, 0x54, 0x92, 0x31, 0x57, 0xe0, 0x01, 0x97, 0x4c, 0xa8,
        0x64, 0x33, 0x0e, 0x22, 0x23, 0x96, 0xec, 0xa8, 0x65, 0x53, 0x04, 0x22, 0x43, 0x90, 0xec,
        0xa8, 0x77, 0x53, 0x01, 0x3f, 0x00, 0xb3, 0x02, 0x7f, 0x01, 0x67, 0x04, 0xff, 0x02, 0xcf,
    ];

    #[derive(Debug, Clone, Default)]
    pub(crate) struct TestPacket {
        pub(crate) payload: Vec<u8>,
        /// Maximum payload length.
        pub(crate) payload_capacity: usize,
        pub(crate) dependency_descriptor: Option<Vec<u8>>,
        /// Space for the Dependency Descriptor.
        pub(crate) dependency_descriptor_capacity: usize,
    }

    impl TestPacket {
        pub(crate) fn new(payload: &[u8]) -> Self {
            Self {
                payload: payload.to_vec(),
                payload_capacity: 1500,
                ..Self::default()
            }
        }

        pub(crate) fn with_dependency_descriptor(mut self, data: &[u8], capacity: usize) -> Self {
            self.dependency_descriptor = Some(data.to_vec());
            self.dependency_descriptor_capacity = capacity;
            self
        }
    }

    impl PacketPayload for TestPacket {
        fn payload(&self) -> &[u8] {
            &self.payload
        }

        fn payload_mut(&mut self) -> &mut [u8] {
            &mut self.payload
        }

        fn shift_payload(&mut self, offset: usize, delta: isize) -> bool {
            assert_eq!(delta, 1);

            if offset >= self.payload.len() || self.payload.len() >= self.payload_capacity {
                return false;
            }

            self.payload.insert(offset, self.payload[offset]);

            true
        }

        fn dependency_descriptor(&self) -> Option<&[u8]> {
            self.dependency_descriptor.as_deref()
        }

        fn update_dependency_descriptor(&mut self, data: &[u8]) -> bool {
            if data.is_empty() || data.len() > self.dependency_descriptor_capacity {
                return false;
            }

            self.dependency_descriptor = Some(data.to_vec());

            true
        }
    }

    /// Deterministic pseudo random numbers.
    pub(crate) struct Random(pub(crate) u64);

    impl Random {
        pub(crate) fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        pub(crate) fn below(&mut self, max: usize) -> usize {
            (self.next() >> 16) as usize % max
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_utils::{Random, TestPacket, L1T2_KEY_FRAME, L3T3_KEY_KEY_FRAME};
    use super::*;
    use crate::rtc::rtp::packet::Extension;
    use crate::rtc::rtp::parameters::{ExtensionMapping, RtpHeaderExtensionUriType};

    const VIDEO_CODECS: [CodecKind; 5] = [
        CodecKind::Vp8,
        CodecKind::Vp9,
        CodecKind::H264,
        CodecKind::H265,
        CodecKind::Av1,
    ];

    #[test]
    fn codec_kinds() {
        for (mime_type, expected) in [
            ("audio/opus", Some(CodecKind::Opus)),
            ("audio/multiopus", Some(CodecKind::Opus)),
            ("video/VP8", Some(CodecKind::Vp8)),
            ("video/VP9", Some(CodecKind::Vp9)),
            ("video/H264", Some(CodecKind::H264)),
            ("video/H265", Some(CodecKind::H265)),
            ("video/AV1", Some(CodecKind::Av1)),
            ("audio/PCMA", None),
            ("video/rtx", None),
        ] {
            assert_eq!(CodecKind::new(mime_type.parse().unwrap()), expected);
        }
    }

    #[test]
    fn real_packet() {
        let mut mapping = ExtensionMapping::default();
        let mut packet = Packet::new();
        let uri = RtpHeaderExtensionUriType::DependencyDescriptor;

        mapping.set(uri, 1);
        assert!(packet.set_extensions(&[Extension {
            uri,
            id: 1,
            value: &L1T2_KEY_FRAME,
        }]));
        packet.set_extension_mapping(mapping);
        // Picture id with 7 bits.
        assert!(packet.set_payload(&[0x90, 0xE0, 5, 9, 0x20, 0]));

        let handlers =
            process_rtp_packet(CodecKind::Vp8, &mut packet, &mut ParsingContext::default())
                .unwrap();

        assert_eq!(packet.payload(), [0x90, 0xE0, 0x80, 5, 9, 0x20, 0]);
        assert_eq!(
            handlers.dependency_descriptor_max_length(),
            L1T2_KEY_FRAME.len()
        );

        for prefer_dependency_descriptor in [false, true] {
            let mut context = EncodingContext::new(
                CodecKind::Vp8,
                EncodingContextParams {
                    temporal_layers: 2,
                    prefer_dependency_descriptor,
                    ..Default::default()
                },
            );
            let mut sent = packet.clone();

            context.sync_required();
            context.set_target_spatial_layer(Some(0));
            context.set_target_temporal_layer(Some(0));

            let encoder = handlers
                .process(&mut context, &mut sent)
                .unwrap()
                .encoder
                .unwrap();
            let mut retransmitted = packet.clone();

            assert_eq!(
                sent.payload() != packet.payload(),
                !prefer_dependency_descriptor
            );
            assert_eq!(
                sent.dependency_descriptor() != packet.dependency_descriptor(),
                prefer_dependency_descriptor
            );
            handlers.encode(&mut retransmitted, &encoder);
            assert_eq!(retransmitted.data(), sent.data());
        }
    }

    #[test]
    fn invalid_dependency_descriptors_are_rejected() {
        // It carries a template dependency structure but does not start a frame.
        let mut descriptor = L1T2_KEY_FRAME;

        descriptor[0] = 0;

        for codec in VIDEO_CODECS {
            let mut packet = TestPacket::new(&[]).with_dependency_descriptor(&descriptor, 255);

            assert!(process_rtp_packet(codec, &mut packet, &mut Default::default()).is_none());
        }
    }

    /// Random, mutated and truncated packets must neither panic nor be left modified.
    #[test]
    fn garbage() {
        let mut random = Random(0x1234_5678_9ABC_DEF1);
        let codecs = [CodecKind::Opus]
            .into_iter()
            .chain(VIDEO_CODECS)
            .collect::<Vec<_>>();
        let descriptors: [&[u8]; 3] = [&L1T2_KEY_FRAME, &L3T3_KEY_KEY_FRAME, &[0x4d, 0x00, 0x60]];

        for codec in codecs {
            let mut parsing_context = ParsingContext::default();
            let mut contexts = [(true, true), (true, false), (false, true), (false, false)].map(
                |(simulcast, prefer_dependency_descriptor)| {
                    let mut context = EncodingContext::new(
                        codec,
                        EncodingContextParams {
                            spatial_layers: 3,
                            temporal_layers: 3,
                            ksvc: prefer_dependency_descriptor,
                            simulcast,
                            prefer_dependency_descriptor,
                        },
                    );

                    context.sync_required();
                    context
                },
            );

            for _ in 0..20_000 {
                let mut payload = vec![0; random.below(12)];

                payload.fill_with(|| random.next() as u8);

                let mut packet = TestPacket::new(&payload);

                packet.payload_capacity = payload.len() + random.below(2);

                if random.below(2) == 0 {
                    let mut descriptor = descriptors[random.below(descriptors.len())].to_vec();

                    for _ in 0..random.below(3) {
                        let index = random.below(descriptor.len());

                        descriptor[index] ^= 1 << random.below(8);
                    }
                    if random.below(4) == 0 {
                        descriptor.truncate(random.below(descriptor.len()));
                    }

                    let capacity = descriptor.len() + random.below(6);

                    packet = packet.with_dependency_descriptor(&descriptor, capacity);
                }

                let Some(handlers) = process_rtp_packet(codec, &mut packet, &mut parsing_context)
                else {
                    continue;
                };
                let received = packet.clone();

                assert!(handlers.dependency_descriptor_max_length() <= 255);

                for context in &mut contexts {
                    context.set_target_spatial_layer(Some(random.below(3) as u8));
                    context.set_target_temporal_layer(Some(random.below(3) as u8));

                    let processed = handlers.process(context, &mut packet);
                    let sent = packet.clone();

                    handlers.restore(&mut packet, context.prefers_dependency_descriptor());
                    assert_eq!(packet.payload, received.payload);
                    assert_eq!(packet.dependency_descriptor, received.dependency_descriptor);

                    if let Some(encoder) = processed.and_then(|processed| processed.encoder) {
                        handlers.encode(&mut packet, &encoder);
                        assert_eq!(packet.payload, sent.payload);
                        assert_eq!(packet.dependency_descriptor, sent.dependency_descriptor);
                        handlers.restore(&mut packet, context.prefers_dependency_descriptor());

                        // A truncated payload.
                        let mut truncated = packet.clone();

                        truncated.payload.truncate(random.below(4));
                        handlers.encode(&mut truncated, &encoder);
                    }
                }
            }
        }
    }
}
