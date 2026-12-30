//! Dependency Descriptor RTP header extension, which tells the layers and the dependencies of a frame no
//! matter its codec. See <https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension>.

use super::PacketPayload;
use crate::logger::ms_warn_tag;
use crate::utils::bits::{BitReader, BitWriter};
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::ops::Range;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::RTP::Codecs::DependencyDescriptor";

/// Bits of the frame number.
pub(crate) const FRAME_ID_LENGTH: u32 = 16;
/// Templates that the 6 bits of a template id can tell apart.
const MAX_TEMPLATES: usize = 64;
/// AV1 uses 2 bits for the spatial id of a frame, and 3 for the temporal one.
const MAX_SPATIAL_IDS: u8 = 4;
const MAX_TEMPORAL_IDS: u8 = 8;
/// Maximum length of a RTP header extension with two bytes header.
const MAX_LENGTH: usize = 255;
/// Bits of the mandatory fields.
const MANDATORY_FIELDS_BITS: usize = 24;
/// Bits of the flags of the extended fields.
const EXTENDED_FLAGS_BITS: usize = 5;

/// What a frame means for a decode target, that is, for a spatial and temporal layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeTargetIndication {
    /// It does not belong to the decode target.
    NotPresent,
    Discardable,
    /// Decoding can start at this frame: neither it nor the next ones need older frames.
    Switch,
    Required,
}

impl From<u32> for DecodeTargetIndication {
    /// Takes 2 bits.
    fn from(value: u32) -> Self {
        match value {
            0 => Self::NotPresent,
            1 => Self::Discardable,
            2 => Self::Switch,
            _ => Self::Required,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FrameDependencyTemplate {
    spatial_layer: u8,
    temporal_layer: u8,
    decode_target_indications: Vec<DecodeTargetIndication>,
}

/// Spatial and temporal layers of a decode target.
type DecodeTargetLayers = (u8, u8);

/// It comes with key frames and applies to the next frames of the stream.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TemplateDependencyStructure {
    /// Highest spatial layer.
    pub(crate) max_spatial_layer: u8,
    template_id_offset: u8,
    chain_count: u32,
    templates: Vec<FrameDependencyTemplate>,
    /// Derived from the indications of the templates.
    decode_targets: Vec<DecodeTargetLayers>,
}

/// State needed to parse the descriptors of a stream.
#[derive(Debug, Default, Clone)]
pub(crate) struct Context {
    structure: Option<Rc<TemplateDependencyStructure>>,
    frame_number_unwrapper: Unwrapper<u16>,
    /// Frame that brought the structure in use. Retransmitted or reordered packets of older frames must
    /// not replace it.
    structure_frame_number: Option<i64>,
}

/// Changes to apply to a descriptor. What is `None` stays as received.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RewriteParams {
    pub(crate) frame_number: Option<u16>,
    /// One bit per decode target. The descriptor may get longer because of it.
    pub(crate) active_decode_targets_bitmask: Option<u32>,
}

#[derive(Debug)]
pub(crate) struct DependencyDescriptor {
    pub(crate) start_of_frame: bool,
    pub(crate) end_of_frame: bool,
    pub(crate) frame_number: u16,
    pub(crate) spatial_layer: u8,
    pub(crate) temporal_layer: u8,
    pub(crate) active_decode_targets_bitmask: Option<u32>,
    /// Whether it brings a template dependency structure.
    pub(crate) is_key_frame: bool,
    /// Shared with other descriptors, which may be rewritten once the stream already has a newer one.
    structure: Rc<TemplateDependencyStructure>,
    /// Index of its template.
    template: usize,
    /// As received.
    data: Vec<u8>,
    /// `None` if the descriptor only has the mandatory fields.
    extended_flags: Option<ExtendedFlags>,
    /// Bits of the template dependency structure, if present.
    structure_bits: Range<usize>,
    /// Bits of the custom decode target indications, frame diffs and chains, which are just copied.
    frame_dependency_definition_bits: Range<usize>,
}

#[derive(Debug, Clone, Copy)]
struct ExtendedFlags {
    structure: bool,
    active_decode_targets: bool,
    custom_decode_target_indications: bool,
    custom_frame_diffs: bool,
    custom_chains: bool,
}

impl DependencyDescriptor {
    pub(crate) fn parse(data: &[u8], context: &mut Context) -> Option<Self> {
        if data.len() * 8 < MANDATORY_FIELDS_BITS || data.len() > MAX_LENGTH {
            return None;
        }

        let mut reader = BitReader::new(data);
        let start_of_frame = reader.bit();
        let end_of_frame = reader.bit();
        let template_id = reader.bits(6) as usize;
        let frame_number = reader.bits(16) as u16;
        let mut extended_flags = None;
        let mut structure = context.structure.clone();
        let mut structure_bits = 0..0;
        let mut active_decode_targets_bitmask = None;

        if reader.left_bits() >= EXTENDED_FLAGS_BITS {
            let flags = ExtendedFlags {
                structure: reader.bit(),
                active_decode_targets: reader.bit(),
                custom_decode_target_indications: reader.bit(),
                custom_frame_diffs: reader.bit(),
                custom_chains: reader.bit(),
            };

            extended_flags = Some(flags);

            if flags.structure {
                let start = reader.offset();
                let new_structure = TemplateDependencyStructure::read(&mut reader)?;

                structure_bits = start..reader.offset();
                active_decode_targets_bitmask =
                    Some(u32::MAX >> (u32::BITS as usize - new_structure.decode_targets.len()));
                structure = Some(Rc::new(new_structure));
            }

            if flags.active_decode_targets {
                let count = structure.as_ref()?.decode_targets.len();

                if reader.left_bits() < count {
                    return None;
                }

                active_decode_targets_bitmask = Some(reader.bits(count));
            }
        }

        let structure = structure?;
        let template = (template_id + MAX_TEMPLATES - usize::from(structure.template_id_offset))
            % MAX_TEMPLATES;
        let Some(&FrameDependencyTemplate {
            spatial_layer,
            temporal_layer,
            ..
        }) = structure.templates.get(template)
        else {
            ms_warn_tag!(
                Codec,
                "ReadFrameDependencyDefinition",
                "invalid template index {template}"
            );

            return None;
        };
        let start = reader.offset();

        if let Some(flags) = extended_flags {
            skip_frame_dependency_definition(&mut reader, flags, &structure)?;
        }

        let frame_dependency_definition_bits = start..reader.offset();
        let is_key_frame = extended_flags.is_some_and(|flags| flags.structure);
        let unwrapped_frame_number = context.frame_number_unwrapper.unwrap(frame_number);

        if is_key_frame {
            if !start_of_frame {
                ms_warn_tag!(
                    Codec,
                    "Parse",
                    "template dependency structure in a packet that does not start its frame"
                );

                return None;
            }

            if context
                .structure_frame_number
                .is_none_or(|number| unwrapped_frame_number >= number)
            {
                context.structure = Some(Rc::clone(&structure));
                context.structure_frame_number = Some(unwrapped_frame_number);
            }
        }

        Some(Self {
            start_of_frame,
            end_of_frame,
            frame_number,
            spatial_layer,
            temporal_layer,
            active_decode_targets_bitmask,
            is_key_frame,
            structure,
            template,
            data: data.to_vec(),
            extended_flags,
            structure_bits,
            frame_dependency_definition_bits,
        })
    }

    pub(crate) fn structure(&self) -> &TemplateDependencyStructure {
        &self.structure
    }

    /// Rewrites the descriptor of the packet, and returns whether the packet has the given values.
    ///
    /// If there is no space for the bitmask then only the frame number is rewritten, since the endpoint
    /// cannot decode anything without it.
    pub(crate) fn rewrite(&self, params: &RewriteParams, packet: &mut impl PacketPayload) -> bool {
        let same_frame_number = params
            .frame_number
            .is_none_or(|frame_number| frame_number == self.frame_number);
        let same_bitmask = params.active_decode_targets_bitmask.is_none()
            || (self
                .extended_flags
                .is_some_and(|flags| flags.active_decode_targets)
                && self.active_decode_targets_bitmask == params.active_decode_targets_bitmask);

        if same_frame_number && same_bitmask {
            self.restore(packet);

            return true;
        }

        let mut buffer = [0; MAX_LENGTH];

        if self
            .write(params, &mut buffer)
            .is_some_and(|len| packet.update_dependency_descriptor(&buffer[..len]))
        {
            return true;
        }

        if same_frame_number || params.active_decode_targets_bitmask.is_none() {
            return false;
        }

        let params = RewriteParams {
            active_decode_targets_bitmask: None,
            ..*params
        };

        buffer.fill(0);

        let rewritten = self
            .write(&params, &mut buffer)
            .is_some_and(|len| packet.update_dependency_descriptor(&buffer[..len]));

        if rewritten {
            ms_warn_tag!(
                Codec,
                "Rewrite",
                "no room for the active decode targets bitmask, so only the frame numbers are rewritten"
            );
        }

        rewritten
    }

    /// Undoes any rewrite.
    pub(crate) fn restore(&self, packet: &mut impl PacketPayload) {
        if packet
            .dependency_descriptor()
            .is_some_and(|data| data != self.data)
        {
            packet.update_dependency_descriptor(&self.data);
        }
    }

    /// Length that the descriptor may take once rewritten, so that the Producer reserves it.
    pub(crate) fn max_length(&self) -> usize {
        let len = self.rewritten_bits(true).div_ceil(8);

        if len > MAX_LENGTH {
            ms_warn_tag!(
                Codec,
                "GetMaxLength",
                "rewritten descriptor does not fit so it will be forwarded as received [len:{len}]"
            );

            return self.data.len();
        }

        len
    }

    /// Bitmask of the decode targets that are active when the stream is sent up to the given layers.
    pub(crate) fn decode_targets_bitmask(
        &self,
        max_spatial_layer: u8,
        max_temporal_layer: u8,
    ) -> u32 {
        let forwarded = self.decode_target(max_spatial_layer, max_temporal_layer);

        // NOTE: In full SVC lower decode targets need a subset of the frames of the higher ones, so all
        // of them stay active. In K-SVC lower spatial layers are not sent, so theirs do not.
        self.structure
            .decode_targets
            .iter()
            .enumerate()
            .filter(|(index, (spatial_layer, temporal_layer))| {
                *spatial_layer <= max_spatial_layer
                    && *temporal_layer <= max_temporal_layer
                    && self.is_active(Some(*index), forwarded)
            })
            .fold(0, |bitmask, (index, _)| bitmask | 1 << index)
    }

    /// Whether an endpoint that was not receiving the given layers can be switched into them at this
    /// frame.
    pub(crate) fn is_switch_point(&self, spatial_layer: u8, temporal_layer: u8) -> bool {
        self.indication(self.decode_target(spatial_layer, temporal_layer))
            == Some(DecodeTargetIndication::Switch)
    }

    /// Temporal layers for which [`Self::is_switch_point()`] is `true` in the spatial layer of this
    /// frame, one bit each.
    pub(crate) fn temporal_layer_switch_points(&self) -> u8 {
        (0..MAX_TEMPORAL_IDS)
            .filter(|temporal_layer| self.is_switch_point(self.spatial_layer, *temporal_layer))
            .fold(0, |bitmask, temporal_layer| bitmask | 1 << temporal_layer)
    }

    /// Whether an endpoint that decodes just the given layers needs this frame. It is `true` if the
    /// stream does not have those layers.
    pub(crate) fn is_present(&self, spatial_layer: u8, temporal_layer: u8) -> bool {
        self.indication(self.decode_target(spatial_layer, temporal_layer))
            != Some(DecodeTargetIndication::NotPresent)
    }

    /// Whether every frame needed by the decode target of the given layers is also needed by the
    /// forwarded one, so an endpoint receiving the latter already has them.
    ///
    /// This tells a switch point apart from an entry point. The former is useless if the frames of the
    /// decode target were not being sent, as it happens in K-SVC.
    pub(crate) fn is_decode_target_active(
        &self,
        (spatial_layer, temporal_layer): DecodeTargetLayers,
        (forwarded_spatial_layer, forwarded_temporal_layer): DecodeTargetLayers,
    ) -> bool {
        self.is_active(
            self.decode_target(spatial_layer, temporal_layer),
            self.decode_target(forwarded_spatial_layer, forwarded_temporal_layer),
        )
    }

    fn is_active(&self, decode_target: Option<usize>, forwarded: Option<usize>) -> bool {
        // Nothing is known about decode targets that the stream does not have.
        let (Some(decode_target), Some(forwarded)) = (decode_target, forwarded) else {
            return true;
        };

        self.structure.templates.iter().all(|template| {
            let is_present = |index: usize| {
                template.decode_target_indications.get(index)
                    != Some(&DecodeTargetIndication::NotPresent)
            };

            !is_present(decode_target) || is_present(forwarded)
        })
    }

    /// Index of the first decode target with the given layers.
    fn decode_target(&self, spatial_layer: u8, temporal_layer: u8) -> Option<usize> {
        self.structure
            .decode_targets
            .iter()
            .position(|layers| *layers == (spatial_layer, temporal_layer))
    }

    fn indication(&self, decode_target: Option<usize>) -> Option<DecodeTargetIndication> {
        self.structure
            .templates
            .get(self.template)?
            .decode_target_indications
            .get(decode_target?)
            .copied()
    }

    /// Writes the descriptor with the given changes in a zeroed buffer. Returns its length, or `None` if
    /// it does not fit.
    fn write(&self, params: &RewriteParams, buffer: &mut [u8; MAX_LENGTH]) -> Option<usize> {
        let bitmask = params.active_decode_targets_bitmask;
        let bits = self.rewritten_bits(bitmask.is_some());

        if bits > MAX_LENGTH * 8 {
            return None;
        }

        let mut writer = BitWriter::new(buffer);

        writer.put_bit_range(&self.data, 0..8);
        writer.put_bits(16, params.frame_number.unwrap_or(self.frame_number).into());

        if self.extended_flags.is_some() || bitmask.is_some() {
            let has =
                |flag: fn(&ExtendedFlags) -> bool| self.extended_flags.as_ref().is_some_and(flag);

            writer.put_bit(has(|flags| flags.structure));
            writer.put_bit(bitmask.is_some());
            writer.put_bit(has(|flags| flags.custom_decode_target_indications));
            writer.put_bit(has(|flags| flags.custom_frame_diffs));
            writer.put_bit(has(|flags| flags.custom_chains));
            writer.put_bit_range(&self.data, self.structure_bits.clone());

            if let Some(bitmask) = bitmask {
                writer.put_bits(self.structure.decode_targets.len(), bitmask);
            }
        }

        writer.put_bit_range(&self.data, self.frame_dependency_definition_bits.clone());
        debug_assert_eq!(writer.offset(), bits);

        Some(bits.div_ceil(8))
    }

    fn rewritten_bits(&self, with_active_decode_targets: bool) -> usize {
        let mut bits = MANDATORY_FIELDS_BITS + self.frame_dependency_definition_bits.len();

        if self.extended_flags.is_some() || with_active_decode_targets {
            bits += EXTENDED_FLAGS_BITS + self.structure_bits.len();
        }

        if with_active_decode_targets {
            bits += self.structure.decode_targets.len();
        }

        bits
    }
}

impl TemplateDependencyStructure {
    fn read(reader: &mut BitReader) -> Option<Self> {
        if reader.left_bits() < 11 {
            return None;
        }

        let template_id_offset = reader.bits(6) as u8;
        let decode_target_count = reader.bits(5) as usize + 1;
        let mut templates = read_templates(reader)?;

        for template in &mut templates {
            if reader.left_bits() < decode_target_count * 2 {
                return None;
            }

            template.decode_target_indications = (0..decode_target_count)
                .map(|_| reader.bits(2).into())
                .collect();
        }

        // Frame diffs, which are not used.
        for _ in &templates {
            if reader.left_bits() < 1 {
                return None;
            }

            while reader.bit() {
                if reader.left_bits() < 5 {
                    return None;
                }

                reader.skip_bits(4);
            }
        }

        // Chains, which are not used.
        let chain_count = reader.non_symmetric(decode_target_count as u32 + 1)?;

        if chain_count > 0 {
            for _ in 0..decode_target_count {
                reader.non_symmetric(chain_count)?;
            }

            skip(reader, templates.len() * chain_count as usize * 4)?;
        }

        let max_spatial_layer = templates.last()?.spatial_layer;

        // Render resolutions, which are not used.
        if reader.left_bits() < 1 {
            return None;
        }

        if reader.bit() {
            skip(reader, (usize::from(max_spatial_layer) + 1) * 32)?;
        }

        // The layers of a decode target are the highest ones of the templates that belong to it.
        let decode_targets = (0..decode_target_count)
            .map(|index| {
                templates
                    .iter()
                    .filter(|template| {
                        template.decode_target_indications[index]
                            != DecodeTargetIndication::NotPresent
                    })
                    .fold((0, 0), |(spatial_layer, temporal_layer), template| {
                        (
                            template.spatial_layer.max(spatial_layer),
                            template.temporal_layer.max(temporal_layer),
                        )
                    })
            })
            .collect();

        Some(Self {
            max_spatial_layer,
            template_id_offset,
            chain_count,
            templates,
            decode_targets,
        })
    }
}

/// Reads the layers of the templates, which are sorted.
fn read_templates(reader: &mut BitReader) -> Option<Vec<FrameDependencyTemplate>> {
    const FUNC: &str = "ReadTemplateLayers";

    let mut templates = Vec::new();
    let (mut spatial_layer, mut temporal_layer) = (0, 0);

    loop {
        if templates.len() == MAX_TEMPLATES {
            ms_warn_tag!(Codec, FUNC, "more than {MAX_TEMPLATES} templates");

            return None;
        }

        templates.push(FrameDependencyTemplate {
            spatial_layer,
            temporal_layer,
            decode_target_indications: Vec::new(),
        });

        if reader.left_bits() < 2 {
            return None;
        }

        match reader.bits(2) {
            // Same layers.
            0 => (),
            1 => temporal_layer += 1,
            2 => {
                temporal_layer = 0;
                spatial_layer += 1;
            }
            _ => return Some(templates),
        }

        if temporal_layer == MAX_TEMPORAL_IDS || spatial_layer == MAX_SPATIAL_IDS {
            ms_warn_tag!(
                Codec,
                FUNC,
                "too high layers [spatial:{spatial_layer}, temporal:{temporal_layer}]"
            );

            return None;
        }
    }
}

/// These fields are not used, but their length is needed to copy them when rewriting the descriptor.
fn skip_frame_dependency_definition(
    reader: &mut BitReader,
    flags: ExtendedFlags,
    structure: &TemplateDependencyStructure,
) -> Option<()> {
    if flags.custom_decode_target_indications {
        skip(reader, structure.decode_targets.len() * 2)?;
    }

    if flags.custom_frame_diffs {
        loop {
            if reader.left_bits() < 2 {
                return None;
            }

            match reader.bits(2) {
                0 => break,
                size => skip(reader, size as usize * 4)?,
            }
        }
    }

    if flags.custom_chains {
        skip(reader, structure.chain_count as usize * 8)?;
    }

    Some(())
}

fn skip(reader: &mut BitReader, bits: usize) -> Option<()> {
    if reader.left_bits() < bits {
        return None;
    }

    reader.skip_bits(bits);

    Some(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::test_utils::TestPacket;
    use super::DecodeTargetIndication::{Discardable, NotPresent, Required, Switch};
    use super::*;

    /// Key frame number 232 of a L1T2 stream, with a chain and 2 decode targets, whose templates are:
    ///
    /// ```text
    /// id  sId  tId  indications
    ///  0    0    0  SS
    ///  1    0    0  SS
    ///  2    0    1  -D
    /// ```
    pub(in super::super) const L1T2_KEY_FRAME: [u8; 15] = [
        0x80, 0x00, 0xE8, 0x80, 0x01, 0x1E, 0xA8, 0x51, 0x41, 0x01, 0x0C, 0x13, 0xFC, 0x0B, 0x3C,
    ];
    /// Delta frame of the previous stream with the same frame number.
    const DELTA_FRAME: [u8; 3] = [0x00, 0x00, 0xE8];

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
    pub(in super::super) const L3T3_KEY_KEY_FRAME: [u8; 90] = [
        0xc0, 0x00, 0x4f, 0x80, 0x08, 0x14, 0x85, 0x21, 0x4e, 0xaa, 0xaa, 0xa8, 0x00, 0x06, 0x00,
        0x00, 0x40, 0x00, 0x10, 0x00, 0x02, 0xaa, 0x80, 0xa8, 0x00, 0x06, 0x00, 0x00, 0x40, 0x00,
        0x10, 0x00, 0x02, 0xa0, 0x00, 0xa8, 0x00, 0x06, 0x00, 0x00, 0x40, 0x00, 0x16, 0xd5, 0x49,
        0x24, 0x1b, 0x55, 0x24, 0x90, 0x6d, 0x54, 0x92, 0x31, 0x57, 0xe0, 0x01, 0x97, 0x4c, 0xa8,
        0x64, 0x33, 0x0e, 0x22, 0x23, 0x96, 0xec, 0xa8, 0x65, 0x53, 0x04, 0x22, 0x43, 0x90, 0xec,
        0xa8, 0x77, 0x53, 0x01, 0x3f, 0x00, 0xb3, 0x02, 0x7f, 0x01, 0x67, 0x04, 0xff, 0x02, 0xcf,
    ];

    fn parse_l1t2(context: &mut Context) -> DependencyDescriptor {
        DependencyDescriptor::parse(&L1T2_KEY_FRAME, context).unwrap()
    }

    fn write(descriptor: &DependencyDescriptor, params: RewriteParams) -> Vec<u8> {
        let mut buffer = [0; MAX_LENGTH];
        let len = descriptor.write(&params, &mut buffer).unwrap();

        buffer[..len].to_vec()
    }

    fn bitmask(bitmask: u32) -> RewriteParams {
        RewriteParams {
            active_decode_targets_bitmask: Some(bitmask),
            ..Default::default()
        }
    }

    /// Taken from https://issues.webrtc.org/issues/42225660.
    #[test]
    fn parse() {
        let data = [
            0x80, 0x01, 0x2F, 0x80, 0x02, 0x14, 0xEA, 0xA8, 0x60, 0x41, 0x4D, 0x14, 0x10, 0x20,
            0x84, 0x26,
        ];
        let descriptor = DependencyDescriptor::parse(&data, &mut Context::default()).unwrap();

        assert!(descriptor.start_of_frame && !descriptor.end_of_frame);
        assert!(descriptor.is_key_frame);
        assert_eq!((descriptor.template, descriptor.frame_number), (0, 303));
        assert_eq!(
            *descriptor.structure,
            TemplateDependencyStructure {
                max_spatial_layer: 0,
                template_id_offset: 0,
                chain_count: 1,
                templates: [
                    (0, [Switch, Switch, Switch]),
                    (0, [Switch, Switch, Switch]),
                    (1, [NotPresent, Discardable, Switch]),
                    (2, [NotPresent, NotPresent, Discardable]),
                    (2, [NotPresent, NotPresent, Discardable]),
                ]
                .map(|(temporal_layer, indications)| FrameDependencyTemplate {
                    spatial_layer: 0,
                    temporal_layer,
                    decode_target_indications: indications.to_vec(),
                })
                .to_vec(),
                decode_targets: vec![(0, 0), (0, 1), (0, 2)],
            }
        );
        // Everything but the padding was read.
        assert!((data.len() * 8 - 7..=data.len() * 8).contains(&descriptor.structure_bits.end));
        assert_eq!(DecodeTargetIndication::from(3), Required);

        for len in 0..data.len() {
            let mut context = Context::default();

            assert!(DependencyDescriptor::parse(&data[..len], &mut context).is_none());
            assert!(context.structure.is_none());
        }

        let mut too_long = data.to_vec();

        too_long.resize(MAX_LENGTH + 1, 0);
        assert!(DependencyDescriptor::parse(&too_long, &mut Context::default()).is_none());
    }

    #[test]
    fn highest_decode_target_counts() {
        for (data, bitmask) in [
            (
                &[
                    0xC0, 0x00, 0x00, 0x80, 0x1E, 0xEA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA,
                    0x00,
                ][..],
                0x7FFF_FFFF,
            ),
            (
                &[
                    0xC0, 0x00, 0x00, 0x80, 0x1F, 0xEA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA,
                    0x80, 0x00,
                ],
                0xFFFF_FFFF,
            ),
        ] {
            let descriptor = DependencyDescriptor::parse(data, &mut Context::default()).unwrap();

            assert_eq!(descriptor.active_decode_targets_bitmask, Some(bitmask));
            assert_eq!(descriptor.decode_targets_bitmask(0, 0), bitmask);
        }
    }

    #[test]
    fn template_and_layer_limits() {
        // Structure with a single decode target and the given number of templates, each one with the
        // given `next_layer_idc`.
        let is_valid = |count: usize, next_layer_idc| {
            let mut buffer = [0; MAX_LENGTH];
            let mut writer = BitWriter::new(&mut buffer);

            writer.put_bits(24, 0xC0_0000);
            writer.put_bits(5, 0b10000);
            writer.put_bits(11, 0);

            for _ in 1..count {
                writer.put_bits(2, next_layer_idc);
            }

            writer.put_bits(2, 3);

            for _ in 0..count {
                writer.put_bits(2, 2);
            }

            // Neither frame diffs, chains nor render resolutions.
            let len = (writer.offset() + count + 2).div_ceil(8);

            DependencyDescriptor::parse(&buffer[..len], &mut Context::default()).is_some()
        };

        for (max, next_layer_idc) in [
            (MAX_TEMPLATES, 0),
            (MAX_TEMPORAL_IDS.into(), 1),
            (MAX_SPATIAL_IDS.into(), 2),
        ] {
            assert!(is_valid(max, next_layer_idc));
            assert!(!is_valid(max + 1, next_layer_idc));
        }
    }

    #[test]
    fn write_delta_frame() {
        let mut context = Context::default();

        assert!(DependencyDescriptor::parse(&DELTA_FRAME, &mut context).is_none());
        parse_l1t2(&mut context);

        let descriptor = DependencyDescriptor::parse(&DELTA_FRAME, &mut context).unwrap();

        assert!(!descriptor.is_key_frame);
        assert_eq!(descriptor.frame_number, 232);
        assert_eq!(descriptor.active_decode_targets_bitmask, None);
        assert_eq!(descriptor.decode_targets_bitmask(0, 0), 0b01);
        assert_eq!(descriptor.decode_targets_bitmask(0, 1), 0b11);
        assert_eq!(descriptor.temporal_layer_switch_points(), 0b11);

        let written = write(&descriptor, bitmask(0b11));
        let rewritten = DependencyDescriptor::parse(&written, &mut context).unwrap();

        assert_eq!(written.len(), descriptor.max_length());
        assert_eq!(rewritten.frame_number, 232);
        assert_eq!(rewritten.active_decode_targets_bitmask, Some(0b11));
    }

    #[test]
    fn custom_fields_are_preserved() {
        // Bitmask 0b11, and custom decode target indications, frame diffs and chains.
        let data = [0xC0, 0x00, 0xE8, 0x7F, 0x6A, 0x94, 0xA0];
        let mut context = Context::default();

        parse_l1t2(&mut context);

        let descriptor = DependencyDescriptor::parse(&data, &mut context).unwrap();

        assert_eq!(descriptor.active_decode_targets_bitmask, Some(0b11));
        assert_eq!(descriptor.max_length(), data.len());
        assert_eq!(write(&descriptor, bitmask(0b11)), data);
        // Only the bitmask changes.
        assert_eq!(
            write(&descriptor, bitmask(0b01)),
            [0xC0, 0x00, 0xE8, 0x7B, 0x6A, 0x94, 0xA0]
        );

        for len in 4..data.len() {
            assert!(DependencyDescriptor::parse(&data[..len], &mut context).is_none());
        }
    }

    #[test]
    fn write_key_frame() {
        for data in [&L1T2_KEY_FRAME[..], &L3T3_KEY_KEY_FRAME] {
            let descriptor = DependencyDescriptor::parse(data, &mut Context::default()).unwrap();
            let written = write(&descriptor, bitmask(0b01));
            let rewritten = DependencyDescriptor::parse(&written, &mut Context::default()).unwrap();

            assert_eq!(written.len(), descriptor.max_length());
            assert!(rewritten.is_key_frame);
            assert_eq!(rewritten.frame_number, descriptor.frame_number);
            assert_eq!(rewritten.active_decode_targets_bitmask, Some(0b01));
            assert_eq!(rewritten.structure, descriptor.structure);
        }
    }

    #[test]
    fn rewrite_and_restore() {
        let mut context = Context::default();

        parse_l1t2(&mut context);

        let descriptor = DependencyDescriptor::parse(&DELTA_FRAME, &mut context).unwrap();
        let mut packet =
            TestPacket::new(&[]).with_dependency_descriptor(&DELTA_FRAME, descriptor.max_length());

        for value in [0b01, 0b11] {
            assert!(descriptor.rewrite(&bitmask(value), &mut packet));

            let data = packet.dependency_descriptor.clone().unwrap();
            let rewritten = DependencyDescriptor::parse(&data, &mut context).unwrap();

            assert_eq!(rewritten.active_decode_targets_bitmask, Some(value));
            descriptor.restore(&mut packet);
            assert_eq!(packet.dependency_descriptor(), Some(&DELTA_FRAME[..]));
        }

        // Without space for the bitmask.
        packet.dependency_descriptor_capacity = DELTA_FRAME.len();
        assert!(!descriptor.rewrite(&bitmask(0b01), &mut packet));
        assert_eq!(packet.dependency_descriptor(), Some(&DELTA_FRAME[..]));

        let params = RewriteParams {
            frame_number: Some(332),
            ..bitmask(0b01)
        };

        assert!(descriptor.rewrite(&params, &mut packet));
        assert_eq!(
            packet.dependency_descriptor(),
            Some(&[0x00, 0x01, 0x4C][..])
        );
        // Nothing to change, so any rewrite is undone.
        assert!(descriptor.rewrite(&RewriteParams::default(), &mut packet));
        assert_eq!(packet.dependency_descriptor(), Some(&DELTA_FRAME[..]));
    }

    #[test]
    fn structures() {
        let mut context = Context::default();

        parse_l1t2(&mut context);

        let first = Rc::downgrade(context.structure.as_ref().unwrap());
        let delta_frame = DependencyDescriptor::parse(&DELTA_FRAME, &mut context).unwrap();

        // A key frame brings a new structure, but the old one stays alive.
        let mut newer = L1T2_KEY_FRAME;

        newer[2] += 10;
        DependencyDescriptor::parse(&newer, &mut context).unwrap();

        let second = context.structure.clone().unwrap();

        assert!(!Rc::ptr_eq(&second, &delta_frame.structure));
        assert_eq!(delta_frame.decode_targets_bitmask(0, 1), 0b11);
        drop(delta_frame);
        assert!(first.upgrade().is_none());

        // Older structures are ignored.
        parse_l1t2(&mut context);
        assert!(Rc::ptr_eq(&second, context.structure.as_ref().unwrap()));

        // As well as the ones that do not start a frame.
        newer[0] = 0;
        newer[2] += 10;
        assert!(DependencyDescriptor::parse(&newer, &mut context).is_none());
        assert!(Rc::ptr_eq(&second, context.structure.as_ref().unwrap()));
    }
}
