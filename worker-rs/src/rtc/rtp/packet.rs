//! RTP packet, as defined in RFC 3550, with the header extensions of RFC 8285.

use crate::logger::ms_warn_tag;
use crate::rtc::consts::{
    INCOMING_RTP_PACKET_MAX_SIZE, MID_RTP_EXTENSION_MAX_LENGTH, RTX_OVERHEAD,
};
use crate::rtc::rtp::codecs::{
    process_rtp_packet, CodecKind, Encoder, ParsingContext, PayloadDescriptorHandlers,
};
#[cfg(test)]
use crate::rtc::rtp::codecs::{EncodingContext, Processed};
use crate::rtc::rtp::parameters::{ExtensionMapping, RtpHeaderExtensionUri};
use crate::rtc::srtp::GCM_TAG_LEN;
use crate::types::{ProducerVideoOrientation, Rotation, RtpPacketDump};
#[cfg(test)]
use crate::utils::bytes::set_u64;
use crate::utils::bytes::{
    get_u16, get_u24, get_u32, get_u64, pad_to_4_bytes, set_u16, set_u24, set_u32,
};
use crate::utils::crypto;
use std::cell::Cell;
use std::ops::Range;

const MS_CLASS: &str = "RTC::RTP::Packet";

/// Length of the header without CSRCs.
pub(crate) const FIXED_HEADER_LEN: usize = 12;

/// Packets cannot grow beyond it.
const MAX_LEN: usize = INCOMING_RTP_PACKET_MAX_SIZE;

/// Room for the header extensions that the Producer adds to the packets that it receives. It is enough for
/// all of them but the Dependency Descriptor, which if present is already in the packet.
const RECEIVED_PACKET_ROOM: usize = 64;

/// Room for what is added to the packets sent to Consumers: what makes them RTX ones and the SRTP tag.
const SENT_PACKET_ROOM: usize = RTX_OVERHEAD + GCM_TAG_LEN;

const ONE_BYTE_EXTENSIONS_ID: u16 = 0xBEDE;
const TWO_BYTE_EXTENSIONS_ID: u16 = 0x1000;
const ONE_BYTE_EXTENSION_MAX_ID: u8 = 14;
const ONE_BYTE_EXTENSION_MAX_LEN: usize = 16;
const TWO_BYTE_EXTENSION_MAX_LEN: usize = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtensionsForm {
    OneByte,
    TwoByte,
}

impl ExtensionsForm {
    /// Length of the id and length fields of each extension.
    fn header_len(self) -> usize {
        match self {
            Self::OneByte => 1,
            Self::TwoByte => 2,
        }
    }

    fn max_value_len(self) -> usize {
        match self {
            Self::OneByte => ONE_BYTE_EXTENSION_MAX_LEN,
            Self::TwoByte => TWO_BYTE_EXTENSION_MAX_LEN,
        }
    }
}

/// Extension to be written into a packet.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Extension<'a> {
    pub(crate) uri: RtpHeaderExtensionUri,
    pub(crate) id: u8,
    pub(crate) value: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioLevel {
    /// From 0 to 127, being 127 silence.
    pub(crate) volume: u8,
    pub(crate) voice: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AbsCaptureTime {
    /// Capture instant in NTP format.
    pub(crate) timestamp: u64,
    /// In 32.32 fixed point seconds.
    pub(crate) estimated_capture_clock_offset: i64,
}

/// Valid RTP packet, which owns its data.
///
/// A packet received by a Producer is shared by its Consumers, and each of them sends a modified
/// clone, so unlike in C++ there is no need to restore anything.
#[derive(Debug, Clone)]
pub(crate) struct Packet {
    data: Vec<u8>,
    /// Offset of the value of each extension within the packet and its length.
    extensions: Vec<(u8, Range<usize>)>,
    extension_mapping: ExtensionMapping,
    capture_at_us: Option<i64>,
    /// SSRC overwritten by `rtx_encode()`.
    media_ssrc: Option<u32>,
    /// Empty until `parse_payload()` is called.
    payload_descriptors: PayloadDescriptorHandlers,
}

impl Packet {
    /// Copies a received packet, to be parsed once decrypted.
    ///
    /// NOTE: Without room for its header extensions it would be reallocated when they are added, and its
    /// capacity doubled for as long as it is in the retransmission buffers.
    pub(crate) fn copy_received(data: &[u8]) -> Vec<u8> {
        let mut copy = Vec::with_capacity(data.len() + RECEIVED_PACKET_ROOM);

        copy.extend_from_slice(data);

        copy
    }

    /// Whether it may be a RTP packet. It is also true for RTCP packets, so check those before.
    pub(crate) fn is_rtp(data: &[u8]) -> bool {
        // See RFC 7983. It also implies that the version is 2.
        data.len() >= FIXED_HEADER_LEN && (128..192).contains(&data[0])
    }

    pub(crate) fn parse(data: Vec<u8>) -> Option<Self> {
        const FUNC: &str = "Parse";

        if !Self::is_rtp(&data) {
            ms_warn_tag!(Rtp, FUNC, "not a RTP packet");

            return None;
        }

        let mut packet = Self {
            data,
            extensions: Vec::new(),
            extension_mapping: ExtensionMapping::default(),
            capture_at_us: None,
            media_ssrc: None,
            payload_descriptors: PayloadDescriptorHandlers::default(),
        };
        let len = packet.data.len();
        let header_extension_start = packet.header_extension_start();

        if header_extension_start > len {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "invalid packet, not enough space for the announced CSRC list"
            );

            return None;
        }

        if packet.has_header_extension() {
            if header_extension_start + 4 > len {
                ms_warn_tag!(
                    Rtp,
                    FUNC,
                    "invalid packet, not enough space for the announced header extension"
                );

                return None;
            }

            if packet.payload_start() > len {
                ms_warn_tag!(
                    Rtp,
                    FUNC,
                    "invalid packet, not enough space for the announced header extension value"
                );

                return None;
            }

            if !packet.parse_extensions() {
                ms_warn_tag!(Rtp, FUNC, "invalid packet, invalid extensions");

                return None;
            }
        }

        if packet.has_padding() {
            let padding_len = packet.padding_len();

            if packet.payload_start() + padding_len > len {
                ms_warn_tag!(
                    Rtp,
                    FUNC,
                    "invalid packet, not enough space for announced padding"
                );

                return None;
            }

            if padding_len == 0 {
                ms_warn_tag!(Rtp, FUNC, "invalid packet, padding byte cannot be 0");

                return None;
            }
        }

        Some(packet)
    }

    /// Creates a packet with no payload and all its fields set to 0.
    pub(crate) fn new() -> Self {
        let mut data = Vec::with_capacity(MAX_LEN);

        data.resize(FIXED_HEADER_LEN, 0);
        data[0] = 0x80;

        Self {
            data,
            extensions: Vec::new(),
            extension_mapping: ExtensionMapping::default(),
            capture_at_us: None,
            media_ssrc: None,
            payload_descriptors: PayloadDescriptorHandlers::default(),
        }
    }

    /// Value for the "urn:mediasoup:params:rtp-hdrext:packet-id" extension.
    pub(crate) fn next_mediasoup_packet_id() -> u32 {
        thread_local! {
            static NEXT_ID: Cell<u32> = Cell::new(crypto::random_u32() / 2);
        }

        NEXT_ID.with(|next_id| next_id.replace(next_id.get().wrapping_add(1)))
    }

    pub(crate) fn data(&self) -> &[u8] {
        &self.data
    }

    /// Its data, to encrypt it in place. The packet must not be used once it is modified, other than by
    /// [`Self::copy_to_send_from()`].
    pub(crate) fn buffer_mut(&mut self) -> &mut Vec<u8> {
        &mut self.data
    }

    /// Clones it to be sent, so that neither turning it into a RTX one nor encrypting it reallocate it.
    pub(crate) fn clone_to_send(&self) -> Self {
        let mut data = Vec::with_capacity(self.data.len() + SENT_PACKET_ROOM);

        data.extend_from_slice(&self.data);

        Self {
            data,
            extensions: self.extensions.clone(),
            extension_mapping: self.extension_mapping,
            capture_at_us: self.capture_at_us,
            media_ssrc: self.media_ssrc,
            payload_descriptors: self.payload_descriptors.clone(),
        }
    }

    /// Same as replacing it with the result of [`Self::clone_to_send()`], but it reuses its memory.
    pub(crate) fn copy_to_send_from(&mut self, other: &Self) {
        let Self {
            data,
            extensions,
            extension_mapping,
            capture_at_us,
            media_ssrc,
            payload_descriptors,
        } = self;

        data.clear();
        data.reserve(other.data.len() + SENT_PACKET_ROOM);
        data.extend_from_slice(&other.data);
        extensions.clone_from(&other.extensions);
        *extension_mapping = other.extension_mapping;
        *capture_at_us = other.capture_at_us;
        *media_ssrc = other.media_ssrc;
        payload_descriptors.clone_from(&other.payload_descriptors);
    }

    pub(crate) fn len(&self) -> usize {
        self.data.len()
    }

    pub(crate) fn payload_type(&self) -> u8 {
        self.data[1] & 0x7F
    }

    pub(crate) fn set_payload_type(&mut self, payload_type: u8) {
        self.data[1] = (self.data[1] & 0x80) | (payload_type & 0x7F);
    }

    pub(crate) fn has_marker(&self) -> bool {
        self.data[1] & 0x80 != 0
    }

    pub(crate) fn set_marker(&mut self, marker: bool) {
        self.data[1] = (self.data[1] & 0x7F) | (u8::from(marker) << 7);
    }

    pub(crate) fn sequence_number(&self) -> u16 {
        get_u16(&self.data, 2)
    }

    pub(crate) fn set_sequence_number(&mut self, seq: u16) {
        set_u16(&mut self.data, 2, seq);
    }

    pub(crate) fn timestamp(&self) -> u32 {
        get_u32(&self.data, 4)
    }

    pub(crate) fn set_timestamp(&mut self, timestamp: u32) {
        set_u32(&mut self.data, 4, timestamp);
    }

    pub(crate) fn ssrc(&self) -> u32 {
        get_u32(&self.data, 8)
    }

    pub(crate) fn set_ssrc(&mut self, ssrc: u32) {
        set_u32(&mut self.data, 8, ssrc);
    }

    pub(crate) fn capture_at_us(&self) -> Option<i64> {
        self.capture_at_us
    }

    pub(crate) fn set_capture_at_us(&mut self, capture_at_us: i64) {
        self.capture_at_us = Some(capture_at_us);
    }

    #[cfg(test)]
    pub(crate) fn is_rtx(&self) -> bool {
        self.media_ssrc.is_some()
    }

    /// SSRC of the media stream, even if the packet is RTX encoded.
    #[cfg(test)]
    pub(crate) fn media_ssrc(&self) -> u32 {
        self.media_ssrc.unwrap_or_else(|| self.ssrc())
    }

    pub(crate) fn has_header_extension(&self) -> bool {
        self.data[0] & 0x10 != 0
    }

    fn header_extension_start(&self) -> usize {
        FIXED_HEADER_LEN + usize::from(self.data[0] & 0x0F) * 4
    }

    /// Range of the header extension without its 4 bytes header. Empty if there is not.
    fn extensions_range(&self) -> Range<usize> {
        let start = self.header_extension_start();

        if !self.has_header_extension() {
            return start..start;
        }

        start + 4..start + 4 + usize::from(get_u16(&self.data, start + 2)) * 4
    }

    fn payload_start(&self) -> usize {
        self.extensions_range().end
    }

    fn extensions_form(&self) -> Option<ExtensionsForm> {
        if !self.has_header_extension() {
            return None;
        }

        match get_u16(&self.data, self.header_extension_start()) {
            ONE_BYTE_EXTENSIONS_ID => Some(ExtensionsForm::OneByte),
            id if id & 0xFFF0 == TWO_BYTE_EXTENSIONS_ID => Some(ExtensionsForm::TwoByte),
            _ => None,
        }
    }

    fn parse_extensions(&mut self) -> bool {
        const FUNC: &str = "ParseExtensions";

        // It is fine if it does not conform to RFC 8285.
        let Some(form) = self.extensions_form() else {
            return true;
        };
        let range = self.extensions_range();
        let mut offset = range.start;

        while offset + form.header_len() <= range.end {
            let (id, len) = match form {
                ExtensionsForm::OneByte => (
                    self.data[offset] >> 4,
                    usize::from(self.data[offset] & 0x0F) + 1,
                ),
                ExtensionsForm::TwoByte => (self.data[offset], usize::from(self.data[offset + 1])),
            };

            // Padding.
            if id == 0 {
                offset += 1;

                continue;
            }

            // Reserved, it means that parsing must stop.
            if form == ExtensionsForm::OneByte && id > ONE_BYTE_EXTENSION_MAX_ID {
                break;
            }

            let value = offset + form.header_len()..offset + form.header_len() + len;

            if value.end > range.end {
                ms_warn_tag!(
                    Rtp,
                    FUNC,
                    "not enough space for the announced value of the extension with id {id}"
                );

                return false;
            }

            offset = value.end;
            self.store_extension(id, value);
        }

        true
    }

    /// If the id is repeated the last one wins.
    fn store_extension(&mut self, id: u8, value: Range<usize>) {
        match self.extensions.iter_mut().find(|(other, _)| *other == id) {
            Some((_, range)) => *range = value,
            None => self.extensions.push((id, value)),
        }
    }

    fn extension_range(&self, id: u8) -> Option<Range<usize>> {
        self.extensions
            .iter()
            .find(|(other, _)| *other == id)
            .map(|(_, range)| range.clone())
    }

    pub(crate) fn extension(&self, id: u8) -> Option<&[u8]> {
        self.extension_range(id).map(|range| &self.data[range])
    }

    pub(crate) fn extension_by_uri(&self, uri: RtpHeaderExtensionUri) -> Option<&[u8]> {
        // NOTE: There is never an extension with id 0.
        self.extension(self.extension_mapping.id(uri))
    }

    fn extension_by_uri_mut(&mut self, uri: RtpHeaderExtensionUri) -> Option<&mut [u8]> {
        self.extension_range(self.extension_mapping.id(uri))
            .map(|range| &mut self.data[range])
    }

    /// Tells which kind of extension corresponds to each id.
    pub(crate) fn set_extension_mapping(&mut self, mapping: ExtensionMapping) {
        self.extension_mapping = mapping;
    }

    /// Gives the extensions the ids of the given mapping. Those without id in it, or whose id does not
    /// fit in the form of the packet, become padding.
    pub(crate) fn replace_extension_ids(&mut self, mapping: &ExtensionMapping) {
        let Some(form) = self.extensions_form() else {
            return;
        };

        for (id, range) in &mut self.extensions {
            let new_id = self
                .extension_mapping
                .uri(*id)
                .map(|uri| mapping.id(uri))
                .filter(|id| form == ExtensionsForm::TwoByte || *id <= ONE_BYTE_EXTENSION_MAX_ID)
                .unwrap_or(0);
            let header = range.start - form.header_len();

            if new_id == 0 {
                self.data[header..range.end].fill(0);
            } else {
                self.data[header] = match form {
                    ExtensionsForm::OneByte => (new_id << 4) | (self.data[header] & 0x0F),
                    ExtensionsForm::TwoByte => new_id,
                };
            }

            *id = new_id;
        }

        self.extensions.retain(|(id, _)| *id != 0);
        self.extension_mapping = *mapping;
    }

    #[cfg(test)]
    pub(crate) fn remove_header_extension(&mut self) {
        if !self.has_header_extension() {
            return;
        }

        self.data
            .drain(self.header_extension_start()..self.payload_start());
        self.data[0] &= !0x10;
        self.extensions.clear();
    }

    /// Replaces all the extensions, using the One-Byte form if they fit in it. Returns `false`,
    /// leaving the packet untouched, if there is no room for them or they are not valid.
    #[must_use]
    pub(crate) fn set_extensions(&mut self, extensions: &[Extension<'_>]) -> bool {
        const FUNC: &str = "SetExtensions";

        // NOTE: It cannot be `is_empty()` since a Two-Byte form is used when there are none, as in
        // the C++ worker.
        let form = if !extensions.is_empty()
            && extensions.iter().all(|extension| {
                extension.id <= ONE_BYTE_EXTENSION_MAX_ID
                    && (1..=ONE_BYTE_EXTENSION_MAX_LEN).contains(&extension.value.len())
            }) {
            ExtensionsForm::OneByte
        } else {
            ExtensionsForm::TwoByte
        };

        if let Some(extension) = extensions.iter().find(|extension| {
            extension.id == 0 || extension.value.len() > TWO_BYTE_EXTENSION_MAX_LEN
        }) {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "invalid extension [id:{}, len:{}]",
                extension.id,
                extension.value.len()
            );

            return false;
        }

        let start = self.header_extension_start();
        let previous_len = self.payload_start() - start;
        let extensions_len: usize = extensions
            .iter()
            .map(|extension| form.header_len() + extension.value.len())
            .sum();
        let len = 4 + pad_to_4_bytes(extensions_len);

        if len > previous_len && self.data.len() + len - previous_len > MAX_LEN {
            ms_warn_tag!(Rtp, FUNC, "no space for the extensions");

            return false;
        }

        // Make room for them, being the padding already zeroed.
        self.data
            .splice(start..start + previous_len, std::iter::repeat_n(0, len));
        self.data[0] |= 0x10;
        self.extensions.clear();
        self.extension_mapping = ExtensionMapping::default();
        set_u16(
            &mut self.data,
            start,
            match form {
                ExtensionsForm::OneByte => ONE_BYTE_EXTENSIONS_ID,
                ExtensionsForm::TwoByte => TWO_BYTE_EXTENSIONS_ID,
            },
        );
        set_u16(&mut self.data, start + 2, ((len - 4) / 4) as u16);

        let mut offset = start + 4;

        for extension in extensions {
            let value_len = extension.value.len();

            match form {
                ExtensionsForm::OneByte => {
                    self.data[offset] = (extension.id << 4) | (value_len - 1) as u8;
                }
                ExtensionsForm::TwoByte => {
                    self.data[offset] = extension.id;
                    self.data[offset + 1] = value_len as u8;
                }
            }

            offset += form.header_len();

            let value = offset..offset + value_len;

            offset = value.end;
            self.data[value.clone()].copy_from_slice(extension.value);
            self.store_extension(extension.id, value);
            self.extension_mapping.set(extension.uri, extension.id);
        }

        true
    }

    /// Replaces the value of an extension. It can only be longer than the current one if it is
    /// followed by padding.
    #[must_use]
    fn replace_extension(&mut self, uri: RtpHeaderExtensionUri, value: &[u8]) -> bool {
        let id = self.extension_mapping.id(uri);
        let (Some(form), Some(range)) = (self.extensions_form(), self.extension_range(id)) else {
            return false;
        };

        // NOTE: The One-Byte form cannot represent an empty value.
        if value.is_empty() || value.len() > form.max_value_len() {
            return false;
        }

        let new_range = range.start..range.start + value.len();

        // The first byte of any other extension holds its id, so it is never 0.
        if new_range.end > range.end
            && (new_range.end > self.extensions_range().end
                || self.data[range.end..new_range.end]
                    .iter()
                    .any(|byte| *byte != 0))
        {
            return false;
        }

        // Turn what is released into padding.
        self.data[range.clone()].fill(0);
        self.data[new_range.clone()].copy_from_slice(value);

        let len_field = &mut self.data[range.start - 1];

        match form {
            ExtensionsForm::OneByte => {
                *len_field = (*len_field & 0xF0) | (value.len() - 1) as u8;
            }
            ExtensionsForm::TwoByte => *len_field = value.len() as u8,
        }

        self.store_extension(id, new_range);

        true
    }

    fn read_string(&self, uri: RtpHeaderExtensionUri) -> Option<&str> {
        self.extension_by_uri(uri)
            .filter(|value| !value.is_empty())
            .and_then(|value| std::str::from_utf8(value).ok())
    }

    pub(crate) fn mid(&self) -> Option<&str> {
        self.read_string(RtpHeaderExtensionUri::Mid)
    }

    /// The extension must have been written with room for any MID, see
    /// [`MID_RTP_EXTENSION_MAX_LENGTH`].
    pub(crate) fn update_mid(&mut self, mid: &str) -> bool {
        mid.len() <= MID_RTP_EXTENSION_MAX_LENGTH
            && self.replace_extension(RtpHeaderExtensionUri::Mid, mid.as_bytes())
    }

    /// RID of the stream, which in a RTX packet is in the RRID extension.
    pub(crate) fn rid(&self) -> Option<&str> {
        self.read_string(RtpHeaderExtensionUri::RtpStreamId)
            .or_else(|| self.rrid())
    }

    pub(crate) fn rrid(&self) -> Option<&str> {
        self.read_string(RtpHeaderExtensionUri::RepairRtpStreamId)
    }

    /// Raw value, see [`crate::utils::time::us_to_abs_send_time()`].
    pub(crate) fn abs_send_time(&self) -> Option<u32> {
        self.extension_by_uri(RtpHeaderExtensionUri::AbsSendTime)
            .filter(|value| value.len() == 3)
            .map(|value| get_u24(value, 0))
    }

    pub(crate) fn update_abs_send_time(&mut self, abs_send_time: u32) -> bool {
        self.extension_by_uri_mut(RtpHeaderExtensionUri::AbsSendTime)
            .filter(|value| value.len() == 3)
            .map(|value| set_u24(value, 0, abs_send_time))
            .is_some()
    }

    pub(crate) fn transport_wide_cc01(&self) -> Option<u16> {
        self.extension_by_uri(RtpHeaderExtensionUri::TransportWideCcDraft01)
            .filter(|value| value.len() == 2)
            .map(|value| get_u16(value, 0))
    }

    pub(crate) fn update_transport_wide_cc01(&mut self, wide_seq: u16) -> bool {
        self.extension_by_uri_mut(RtpHeaderExtensionUri::TransportWideCcDraft01)
            .filter(|value| value.len() == 2)
            .map(|value| set_u16(value, 0, wide_seq))
            .is_some()
    }

    pub(crate) fn ssrc_audio_level(&self) -> Option<AudioLevel> {
        match self.extension_by_uri(RtpHeaderExtensionUri::SsrcAudioLevel) {
            Some([value]) => Some(AudioLevel {
                volume: value & 0x7F,
                voice: value & 0x80 != 0,
            }),
            _ => None,
        }
    }

    pub(crate) fn dependency_descriptor(&self) -> Option<&[u8]> {
        self.extension_by_uri(RtpHeaderExtensionUri::DependencyDescriptor)
    }

    pub(crate) fn update_dependency_descriptor(&mut self, value: &[u8]) -> bool {
        let updated = self.replace_extension(RtpHeaderExtensionUri::DependencyDescriptor, value);

        if !updated {
            ms_warn_tag!(
                Rtp,
                "UpdateDependencyDescriptor",
                "cannot update dependency descriptor [len:{}]",
                value.len()
            );
        }

        updated
    }

    pub(crate) fn video_orientation(&self) -> Option<ProducerVideoOrientation> {
        match self.extension_by_uri(RtpHeaderExtensionUri::VideoOrientation) {
            Some([value]) => Some(ProducerVideoOrientation {
                camera: value & 0b1000 != 0,
                flip: value & 0b0100 != 0,
                rotation: match value & 0b0011 {
                    0 => Rotation::None,
                    1 => Rotation::Clockwise,
                    2 => Rotation::Rotate180,
                    _ => Rotation::CounterClockwise,
                },
            }),
            _ => None,
        }
    }

    pub(crate) fn abs_capture_time(&self) -> Option<AbsCaptureTime> {
        let value = self.extension_by_uri(RtpHeaderExtensionUri::AbsCaptureTime)?;

        if !matches!(value.len(), 8 | 16) {
            return None;
        }

        Some(AbsCaptureTime {
            timestamp: get_u64(value, 0),
            estimated_capture_clock_offset: if value.len() == 16 {
                get_u64(value, 8) as i64
            } else {
                0
            },
        })
    }

    /// The estimated capture clock offset is not modified.
    #[cfg(test)]
    pub(crate) fn update_abs_capture_time(&mut self, timestamp: u64) -> bool {
        self.extension_by_uri_mut(RtpHeaderExtensionUri::AbsCaptureTime)
            .filter(|value| matches!(value.len(), 8 | 16))
            .map(|value| set_u64(value, 0, timestamp))
            .is_some()
    }

    /// Minimum and maximum delay in units of 10 milliseconds.
    #[cfg(test)]
    pub(crate) fn playout_delay(&self) -> Option<(u16, u16)> {
        self.extension_by_uri(RtpHeaderExtensionUri::PlayoutDelay)
            .filter(|value| value.len() == 3)
            .map(|value| get_u24(value, 0))
            .map(|value| ((value >> 12) as u16, (value & 0xFFF) as u16))
    }

    #[cfg(test)]
    pub(crate) fn mediasoup_packet_id(&self) -> Option<u32> {
        self.extension_by_uri(RtpHeaderExtensionUri::MediasoupPacketId)
            .filter(|value| value.len() == 4)
            .map(|value| get_u32(value, 0))
    }

    pub(crate) fn has_padding(&self) -> bool {
        self.data[0] & 0x20 != 0
    }

    pub(crate) fn padding_len(&self) -> usize {
        if !self.has_padding() {
            return 0;
        }

        self.data.last().copied().map_or(0, usize::from)
    }

    fn payload_range(&self) -> Range<usize> {
        self.payload_start()..self.data.len() - self.padding_len()
    }

    /// Without padding.
    pub(crate) fn payload(&self) -> &[u8] {
        &self.data[self.payload_range()]
    }

    pub(crate) fn payload_mut(&mut self) -> &mut [u8] {
        let range = self.payload_range();

        &mut self.data[range]
    }

    pub(crate) fn payload_len(&self) -> usize {
        self.payload_range().len()
    }

    pub(crate) fn has_payload(&self) -> bool {
        !self.payload_range().is_empty()
    }

    fn remove_padding(&mut self) {
        self.data.truncate(self.data.len() - self.padding_len());
        self.data[0] &= !0x20;
    }

    /// Replaces the payload and removes the padding. Returns `false`, leaving the packet untouched,
    /// if there is no room for it.
    #[must_use]
    pub(crate) fn set_payload(&mut self, payload: &[u8]) -> bool {
        let start = self.payload_start();

        if start + payload.len() > MAX_LEN {
            return false;
        }

        self.remove_padding();
        self.data.truncate(start);
        self.data.extend_from_slice(payload);

        true
    }

    /// Returns `false`, leaving the packet untouched, if there is no room for it.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn set_padding_len(&mut self, padding_len: u8) -> bool {
        if self.payload_range().end + usize::from(padding_len) > MAX_LEN {
            return false;
        }

        self.remove_padding();

        if padding_len > 0 {
            self.data
                .resize(self.data.len() + usize::from(padding_len) - 1, 0);
            self.data.push(padding_len);
            self.data[0] |= 0x20;
        }

        true
    }

    /// Replaces the padding by the needed one, if any, to make the length multiple of 4 bytes.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn pad_to_4_bytes(&mut self) -> bool {
        let end = self.payload_range().end;

        self.set_padding_len((pad_to_4_bytes(end) - end) as u8)
    }

    /// Inserts (or removes if `delta` is negative) bytes at `offset` of the payload, and removes
    /// the padding. Inserted ones have no specific value. Returns `false`, leaving the packet
    /// untouched, if it is not possible.
    #[must_use]
    pub(crate) fn shift_payload(&mut self, offset: usize, delta: isize) -> bool {
        const FUNC: &str = "ShiftPayload";

        let range = self.payload_range();
        let count = delta.unsigned_abs();

        if delta == 0 {
            return true;
        }

        if offset >= range.len() {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "offset ({offset}) is bigger than payload length ({})",
                range.len()
            );

            return false;
        }

        let start = range.start + offset;

        if delta < 0 {
            if count > range.end - start {
                ms_warn_tag!(Rtp, FUNC, "negative delta ({delta}) too big");

                return false;
            }

            self.remove_padding();
            self.data.drain(start..start + count);
        } else {
            if range.end + count > MAX_LEN {
                ms_warn_tag!(Rtp, FUNC, "shifted payload does not fit");

                return false;
            }

            self.remove_padding();
            self.data
                .splice(start..start, std::iter::repeat_n(0, count));
        }

        true
    }

    /// Turns the packet into a RTX one, as defined in RFC 4588, removing its padding. Returns
    /// `false`, leaving the packet untouched, if there is no room.
    #[must_use]
    pub(crate) fn rtx_encode(&mut self, payload_type: u8, ssrc: u32, seq: u16) -> bool {
        let range = self.payload_range();

        if range.end + RTX_OVERHEAD > MAX_LEN {
            return false;
        }

        self.remove_padding();
        self.data.splice(
            range.start..range.start,
            self.sequence_number().to_be_bytes(),
        );
        self.media_ssrc = Some(self.ssrc());
        self.set_payload_type(payload_type);
        self.set_ssrc(ssrc);
        self.set_sequence_number(seq);

        true
    }

    /// Turns a RTX packet into the retransmitted one, removing its padding. Returns `false` if
    /// there is no payload, which happens when libwebrtc starts a stream.
    #[must_use]
    pub(crate) fn rtx_decode(&mut self, payload_type: u8, ssrc: u32) -> bool {
        let range = self.payload_range();

        if range.len() < RTX_OVERHEAD {
            return false;
        }

        let seq = get_u16(&self.data, range.start);

        self.remove_padding();
        self.data.drain(range.start..range.start + RTX_OVERHEAD);
        self.media_ssrc = None;
        self.set_payload_type(payload_type);
        self.set_ssrc(ssrc);
        self.set_sequence_number(seq);

        true
    }

    /// Processes a received packet at codec level, which may rewrite its payload. Returns `false` if
    /// it must not be forwarded.
    #[must_use]
    pub(crate) fn parse_payload(&mut self, codec: CodecKind, context: &mut ParsingContext) -> bool {
        match process_rtp_packet(codec, self, context) {
            Some(handlers) => {
                self.payload_descriptors = handlers;

                true
            }
            None => false,
        }
    }

    /// For payloads that [`Self::parse_payload()`] does not know.
    pub(crate) fn set_payload_descriptors(&mut self, handlers: PayloadDescriptorHandlers) {
        self.payload_descriptors = handlers;
    }

    /// Decides whether the packet is sent to a Consumer and rewrites its payload for it. `None` if it
    /// must be dropped.
    #[cfg(test)]
    pub(crate) fn process_payload(&mut self, context: &mut EncodingContext) -> Option<Processed> {
        // NOTE: Taken out since they need the packet.
        let handlers = std::mem::take(&mut self.payload_descriptors);
        let processed = handlers.process(context, self);

        self.payload_descriptors = handlers;

        processed
    }

    /// Rewrites the payload as `process_payload()` did when it returned the encoder.
    pub(crate) fn encode_payload(&mut self, encoder: &Encoder) {
        let handlers = std::mem::take(&mut self.payload_descriptors);

        handlers.encode(self, encoder);
        self.payload_descriptors = handlers;
    }

    /// Empty until [`Self::parse_payload()`] is called.
    pub(crate) fn payload_descriptors(&self) -> &PayloadDescriptorHandlers {
        &self.payload_descriptors
    }

    /// Whether it starts a key frame.
    pub(crate) fn is_key_frame(&self) -> bool {
        self.payload_descriptors.is_key_frame()
    }

    pub(crate) fn spatial_layer(&self) -> u8 {
        self.payload_descriptors.spatial_layer()
    }

    pub(crate) fn temporal_layer(&self) -> u8 {
        self.payload_descriptors.temporal_layer()
    }

    /// See [`PayloadDescriptorHandlers::dependency_descriptor_max_length()`].
    pub(crate) fn dependency_descriptor_max_length(&self) -> usize {
        self.payload_descriptors.dependency_descriptor_max_length()
    }

    pub(crate) fn dump(&self) -> RtpPacketDump {
        // Only known if the payload was parsed.
        let has_layers = self.payload_descriptors.get(true).is_some();

        RtpPacketDump {
            payload_type: self.payload_type(),
            sequence_number: self.sequence_number(),
            timestamp: self.timestamp(),
            marker: self.has_marker(),
            ssrc: self.ssrc(),
            size: self.len() as u32,
            payload_size: self.payload_len() as u32,
            mid: self.mid().map(str::to_owned),
            rid: self.rid().map(str::to_owned),
            rrid: self.rrid().map(str::to_owned),
            wide_sequence_number: self.transport_wide_cc01(),
            is_key_frame: self.is_key_frame(),
            spatial_layer: has_layers.then(|| self.spatial_layer()),
            temporal_layer: has_layers.then(|| self.temporal_layer()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::rtp::codecs::EncodingContextParams;
    use RtpHeaderExtensionUri::*;

    fn read_packet(name: &str) -> Packet {
        let path = format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));

        Packet::parse(std::fs::read(path).unwrap()).unwrap()
    }

    fn extension(uri: RtpHeaderExtensionUri, id: u8, value: &[u8]) -> Extension<'_> {
        Extension { uri, id, value }
    }

    /// Checks that what was written is what a receiver would parse.
    fn assert_consistent(packet: &Packet) {
        let mut parsed = Packet::parse(packet.data().to_vec()).unwrap();
        let sorted = |packet: &Packet| {
            let mut extensions = packet.extensions.clone();

            extensions.sort_by_key(|(id, _)| *id);
            extensions
        };

        parsed.set_extension_mapping(packet.extension_mapping);
        assert_eq!(sorted(&parsed), sorted(packet));
        assert_eq!(parsed.payload(), packet.payload());
        assert_eq!(parsed.padding_len(), packet.padding_len());
    }

    #[test]
    fn received_packets_have_room_for_their_extensions() {
        let mut data = vec![0; 1000];

        data[0] = 0x80;

        let mut packet = Packet::parse(Packet::copy_received(&data)).unwrap();
        let capacity = packet.data.capacity();
        // The longest ones, in the longest form.
        let extensions = [
            extension(Mid, 1, &[1; MID_RTP_EXTENSION_MAX_LENGTH]),
            extension(TransportWideCcDraft01, 2, &[1; 2]),
            extension(AbsCaptureTime, 3, &[1; 16]),
            extension(PlayoutDelay, 4, &[1; 3]),
            extension(MediasoupPacketId, 5, &[1; 4]),
            extension(AbsSendTime, 6, &[1; 3]),
            extension(VideoOrientation, 15, &[1]),
        ];

        assert!(packet.set_extensions(&extensions));
        assert_eq!(packet.extensions_form(), Some(ExtensionsForm::TwoByte));
        assert_eq!(packet.data.capacity(), capacity);
        assert!(capacity < data.len() * 2);
    }

    #[test]
    fn real_packets_are_parsed() {
        let packet = read_packet("packet1.raw");

        assert_eq!(packet.payload_type(), 111);
        assert!(!packet.has_marker());
        assert_eq!(packet.sequence_number(), 23617);
        assert_eq!(packet.timestamp(), 1_660_241_882);
        assert_eq!(packet.ssrc(), 2_674_985_186);
        assert_eq!(packet.extensions_form(), Some(ExtensionsForm::OneByte));
        assert_eq!(packet.extensions_range().len(), 4);
        assert_eq!((packet.payload_len(), packet.padding_len()), (34, 0));

        let packet = read_packet("packet2.raw");

        assert_eq!(packet.payload_type(), 100);
        assert_eq!(packet.sequence_number(), 28478);
        assert_eq!(packet.timestamp(), 172_320_136);
        assert_eq!(packet.ssrc(), 3_316_375_386);
        assert!(!packet.has_header_extension());
        assert_eq!((packet.payload_len(), packet.padding_len()), (78, 149));

        let mut packet = read_packet("packet3.raw");
        let mut mapping = ExtensionMapping::default();

        mapping.set(SsrcAudioLevel, 1);
        mapping.set(AbsSendTime, 3);
        packet.set_extension_mapping(mapping);
        assert_eq!(packet.sequence_number(), 19354);
        assert_eq!(
            packet.ssrc_audio_level(),
            Some(AudioLevel {
                volume: 80,
                voice: true
            })
        );
        assert_eq!(packet.abs_send_time(), Some(0x65_341E));
        assert!(packet.update_abs_send_time(0x12_3456));
        assert_eq!(packet.abs_send_time(), Some(0x12_3456));
        assert_consistent(&packet);
    }

    #[test]
    fn payload_descriptors() {
        let mut packet = Packet::new();

        // VP8 key frame with temporal layer 1.
        assert!(packet.set_payload(&[0x90, 0xE0, 0x80, 5, 9, 0x60, 0]));
        assert!(!packet.dump().is_key_frame);
        assert_eq!(packet.dump().spatial_layer, None);
        assert!(packet.parse_payload(CodecKind::Vp8, &mut ParsingContext::default()));

        let mut context = EncodingContext::new(
            CodecKind::Vp8,
            EncodingContextParams {
                temporal_layers: 2,
                ..Default::default()
            },
        );

        context.sync_required();
        context.set_target_temporal_layer(Some(1));

        let original = packet.clone();
        let encoder = packet.process_payload(&mut context).unwrap().encoder;
        let mut retransmitted = original.clone();

        assert_ne!(packet.payload(), original.payload());
        retransmitted.encode_payload(&encoder.unwrap());
        assert_eq!(retransmitted.payload(), packet.payload());

        for packet in [packet, original, retransmitted] {
            let dump = packet.dump();

            assert!(dump.is_key_frame);
            assert_eq!(
                (dump.spatial_layer, dump.temporal_layer),
                (Some(0), Some(1))
            );
        }

        // The extended picture id is missing.
        let mut packet = Packet::new();

        assert!(packet.set_payload(&[0x80, 0x80]));
        assert!(!packet.parse_payload(CodecKind::Vp8, &mut ParsingContext::default()));
    }

    #[test]
    fn wrong_packets_are_rejected() {
        let header = |first: u8| {
            let mut data = vec![0; FIXED_HEADER_LEN];

            data[0] = first;
            data
        };
        let with = |first, rest: &[u8]| [header(first), rest.to_vec()].concat();

        assert!(Packet::parse(header(0x80)).is_some());

        for (reason, data) in [
            ("empty", vec![]),
            ("too short", vec![0x80; 11]),
            ("version", header(0x40)),
            ("CSRCs", with(0x82, &[0; 7])),
            ("header extension", with(0x90, &[0xBE, 0xDE, 0])),
            (
                "extension length",
                with(0x90, &[0xBE, 0xDE, 0, 2, 0, 0, 0, 0]),
            ),
            (
                "One-Byte value",
                with(0x90, &[0xBE, 0xDE, 0, 1, 0, 0, 0x11, 1]),
            ),
            ("Two-Byte value", with(0x90, &[0x10, 0, 0, 1, 1, 3, 1, 2])),
            ("padding", with(0xA0, &[1, 2, 4])),
            ("padding 0", with(0xA0, &[1, 2, 0])),
        ] {
            assert!(Packet::parse(data).is_none(), "{reason}");
        }
    }

    #[test]
    fn extensions_are_parsed() {
        let data = |extensions: &[u8]| {
            let mut data = vec![0x90, 1, 0, 8, 0, 0, 0, 4, 0, 0, 0, 5];

            data.extend_from_slice(extensions);
            data.extend_from_slice(b"payload");
            data
        };
        // id=15 stops the parsing.
        let packet = Packet::parse(data(&[
            0xBE, 0xDE, 0, 3, 0x10, 0xFF, 0, 0x21, 1, 2, 0, 0, 0xF1, 0x30, 9, 9,
        ]))
        .unwrap();

        assert_eq!(packet.extension(1), Some(&[0xFF][..]));
        assert_eq!(packet.extension(2), Some(&[1, 2][..]));
        assert_eq!(packet.extension(3), None);
        assert_eq!(packet.extension(0), None);
        assert_eq!(packet.payload(), b"payload");

        let packet = Packet::parse(data(&[
            0x10, 0, 0, 3, 1, 0, 2, 1, 0x42, 0, 200, 2, 0, 1, 0, 0,
        ]))
        .unwrap();

        assert_eq!(packet.extension(1), Some(&[][..]));
        assert_eq!(packet.extension(2), Some(&[0x42][..]));
        assert_eq!(packet.extension(200), Some(&[0, 1][..]));

        // Every valid length, and padding at any place.
        let packet = Packet::parse(data(&[
            0xBE, 0xDE, 0, 3, 0x10, 0xAA, 0x21, 0xBB, 0xFF, 0, 0, 0x33, 0xFF, 0xFF, 0xFF, 0xFF,
        ]))
        .unwrap();

        assert_eq!(packet.extension(1), Some(&[0xAA][..]));
        assert_eq!(packet.extension(2), Some(&[0xBB, 0xFF][..]));
        assert_eq!(packet.extension(3), Some(&[0xFF; 4][..]));

        let packet = Packet::parse(data(&[
            0x10, 0, 0, 4, 0, 0, 1, 0, 2, 1, 0x42, 0, 3, 2, 0x11, 0x22, 0, 0, 4, 0,
        ]))
        .unwrap();

        assert_eq!(packet.extension(1), Some(&[][..]));
        assert_eq!(packet.extension(2), Some(&[0x42][..]));
        assert_eq!(packet.extension(3), Some(&[0x11, 0x22][..]));
        assert_eq!(packet.extension(4), Some(&[][..]));
        assert_eq!(packet.extension(5), None);

        // Not RFC 8285 extensions.
        let packet = Packet::parse(data(&[0xAB, 0xCD, 0, 1, 0x11, 1, 2, 3])).unwrap();

        assert_eq!(packet.extension(1), None);
        assert_eq!(packet.payload(), b"payload");
    }

    #[test]
    fn extensions_are_written() {
        let mut packet = Packet::new();

        packet.set_payload_type(100);
        packet.set_marker(true);
        packet.set_sequence_number(12345);
        packet.set_timestamp(987_654_321);
        packet.set_ssrc(1_234_567_890);
        assert!(packet.set_payload(b"hello"));

        assert!(packet.set_extensions(&[
            extension(Mid, 1, b"mid1\0\0\0\0"),
            extension(TransportWideCcDraft01, 5, &[0x12, 0x34]),
            extension(AbsCaptureTime, 6, &[1; 16]),
            extension(PlayoutDelay, 7, &[0x00, 0xA0, 0x14]),
            extension(MediasoupPacketId, 8, &[0, 0, 0, 9]),
            extension(VideoOrientation, 9, &[0b1111]),
        ]));
        assert_eq!(packet.extensions_form(), Some(ExtensionsForm::OneByte));
        assert_consistent(&packet);
        assert_eq!(packet.transport_wide_cc01(), Some(0x1234));
        assert_eq!(packet.playout_delay(), Some((10, 20)));
        assert_eq!(packet.mediasoup_packet_id(), Some(9));
        assert_eq!(
            packet.video_orientation().unwrap().rotation,
            Rotation::CounterClockwise
        );
        assert!(packet.update_transport_wide_cc01(0xFFFF));
        assert!(packet.update_abs_capture_time(7));
        assert_eq!(packet.transport_wide_cc01(), Some(0xFFFF));
        assert_eq!(packet.abs_capture_time().unwrap().timestamp, 7);

        // An extension with id 15 needs the Two-Byte form.
        assert!(packet.set_extensions(&[
            extension(RepairRtpStreamId, 15, b"r0"),
            extension(DependencyDescriptor, 3, &[1; 20]),
        ]));
        assert_eq!(packet.extensions_form(), Some(ExtensionsForm::TwoByte));
        assert_consistent(&packet);
        assert_eq!(packet.rid(), Some("r0"));
        assert_eq!(packet.rrid(), Some("r0"));
        assert_eq!(packet.mid(), None);
        assert_eq!(packet.dependency_descriptor(), Some(&[1; 20][..]));

        // So does an empty one.
        assert!(packet.set_extensions(&[extension(Mid, 1, b"")]));
        assert_eq!(packet.extensions_form(), Some(ExtensionsForm::TwoByte));
        assert_consistent(&packet);

        assert!(packet.set_extensions(&[]));
        assert_consistent(&packet);

        // No matter how many times.
        for _ in 0..2 {
            packet.remove_header_extension();
            assert!(!packet.has_header_extension());
        }

        assert_eq!(packet.payload(), b"hello");
        assert_eq!(packet.len(), FIXED_HEADER_LEN + 5);
        assert_eq!(packet.payload_type(), 100);
        assert!(packet.has_marker());
        assert_eq!(packet.sequence_number(), 12345);
        assert_eq!(packet.timestamp(), 987_654_321);
        assert_eq!(packet.ssrc(), 1_234_567_890);
    }

    #[test]
    fn extensions_form_is_chosen() {
        use ExtensionsForm::{OneByte, TwoByte};

        for (extensions, form, len) in [
            (&[(1, 1), (14, 16)][..], OneByte, 20),
            (&[(15, 1)], TwoByte, 4),
            (&[(1, 0)], TwoByte, 4),
            (&[(1, 17)], TwoByte, 20),
            (&[(1, 16), (100, 1)], TwoByte, 24),
        ] {
            let value = [7; 17];
            let extensions: Vec<_> = extensions
                .iter()
                .map(|(id, len)| extension(Mid, *id, &value[..*len]))
                .collect();
            let mut packet = Packet::new();

            assert!(packet.set_payload(b"hello"));
            assert!(packet.set_extensions(&extensions));
            assert_eq!(packet.extensions_form(), Some(form), "{extensions:?}");
            assert_eq!(packet.extensions_range().len(), len, "{extensions:?}");
            assert_consistent(&packet);
        }
    }

    #[test]
    fn extensions_with_multibyte_characters() {
        let mut packet = Packet::new();

        assert!(packet.set_extensions(&[
            extension(Mid, 1, "mid-€1".as_bytes()),
            extension(RtpStreamId, 2, "r1-ß".as_bytes()),
            extension(AbsCaptureTime, 3, &0x83AA_7E80_0000_0000_u64.to_be_bytes()),
        ]));
        assert_eq!(packet.mid(), Some("mid-€1"));
        assert_eq!(packet.rid(), Some("r1-ß"));
        // Only if there is one of its own.
        assert_eq!(packet.rrid(), None);
        assert!(packet.update_mid("mid-®2"));
        assert_eq!(packet.mid(), Some("mid-®2"));
        assert!(packet.update_abs_capture_time(0x83AA_7E81_0000_0000));
        assert_eq!(
            packet.abs_capture_time().unwrap().timestamp,
            0x83AA_7E81_0000_0000
        );
        assert_consistent(&packet);
    }

    /// It does not matter how much room the received ones take.
    #[test]
    fn received_extensions_are_replaced() {
        let mut data = vec![0x90, 1, 0, 8, 0, 0, 0, 4, 0, 0, 0, 5, 0xBE, 0xDE, 0, 100];

        data.resize(data.len() + 400, 0);
        data.extend_from_slice(b"payload");

        let mut packet = Packet::parse(data).unwrap();

        assert!(packet.set_extensions(&[extension(Mid, 1, b"a")]));
        assert_eq!(packet.payload(), b"payload");
        assert_eq!(packet.len(), FIXED_HEADER_LEN + 4 + 4 + 7);
        assert_consistent(&packet);
    }

    #[test]
    fn wrong_extensions_leave_the_packet_untouched() {
        let mut packet = Packet::new();

        assert!(packet.set_payload(&[7; 1900]));

        let data = packet.data().to_vec();

        for extensions in [
            vec![extension(Mid, 0, b"a")],
            vec![extension(Mid, 1, &[0; 256])],
            vec![extension(Mid, 1, &[0; 200])],
        ] {
            assert!(!packet.set_extensions(&extensions));
            assert_eq!(packet.data(), data);
        }
    }

    #[test]
    fn extensions_can_be_resized_within_their_padding() {
        let mut packet = Packet::new();

        assert!(packet.set_payload(b"hello"));
        assert!(packet.set_extensions(&[
            extension(Mid, 1, b"12345678"),
            extension(DependencyDescriptor, 2, &[9; 5]),
            extension(TransportWideCcDraft01, 3, &[1, 2]),
        ]));

        let len = packet.len();

        assert!(packet.update_mid("a"));
        assert_eq!(packet.mid(), Some("a"));
        assert_consistent(&packet);
        assert!(packet.update_mid("abcdefgh"));
        assert_eq!(packet.mid(), Some("abcdefgh"));
        assert!(!packet.update_mid("abcdefghi"));
        assert!(!packet.update_mid(""));

        // No padding after it.
        assert!(!packet.update_dependency_descriptor(&[8; 6]));
        assert!(packet.update_dependency_descriptor(&[8; 3]));
        assert_consistent(&packet);
        assert!(packet.update_dependency_descriptor(&[7; 5]));
        assert_consistent(&packet);
        assert_eq!(packet.dependency_descriptor(), Some(&[7; 5][..]));
        assert_eq!(packet.transport_wide_cc01(), Some(0x0102));
        assert_eq!(packet.payload(), b"hello");
        assert_eq!(packet.len(), len);

        // Same in the Two-Byte form.
        assert!(packet.set_extensions(&[
            extension(DependencyDescriptor, 20, &[9; 5]),
            extension(Mid, 21, b"mid"),
        ]));
        assert!(packet.update_dependency_descriptor(&[8; 3]));
        assert_consistent(&packet);
        assert_eq!(packet.dependency_descriptor(), Some(&[8; 3][..]));
        assert_eq!(packet.mid(), Some("mid"));
    }

    #[test]
    fn payload_and_padding() {
        let mut packet = Packet::new();

        assert!(!packet.has_payload());
        assert!(packet.set_payload(b"12345"));
        assert!(packet.pad_to_4_bytes());
        assert_eq!(packet.padding_len(), 3);
        assert_eq!(packet.payload(), b"12345");
        assert_consistent(&packet);
        assert!(packet.set_padding_len(255));
        assert_eq!(packet.len(), FIXED_HEADER_LEN + 5 + 255);
        assert_consistent(&packet);
        assert!(packet.pad_to_4_bytes());
        assert_eq!(packet.padding_len(), 3);

        assert!(packet.set_payload(b""));
        assert!(!packet.has_padding());
        assert_eq!(packet.len(), FIXED_HEADER_LEN);

        // A packet with just padding.
        assert!(packet.set_padding_len(4));
        assert!(!packet.has_payload());
        assert_consistent(&packet);

        assert!(!packet.set_payload(&[0; MAX_LEN]));
        assert_eq!(packet.padding_len(), 4);

        // Neither the padding nor the RTX header fit.
        let mut packet = Packet::new();

        assert!(packet.set_payload(&[7; MAX_LEN - FIXED_HEADER_LEN - 1]));

        let data = packet.data().to_vec();

        assert!(!packet.set_padding_len(2));
        assert!(!packet.rtx_encode(101, 2, 3));
        assert_eq!(packet.data(), data);
        assert!(!packet.is_rtx());
    }

    #[test]
    fn payload_is_shifted() {
        let mut packet = Packet::new();

        assert!(packet.set_payload(b"0123456789"));
        assert!(packet.set_padding_len(4));

        assert!(packet.shift_payload(2, -3));
        assert_eq!(packet.payload(), b"0156789");
        assert!(!packet.has_padding());

        assert!(packet.shift_payload(1, 2));
        assert_eq!(packet.payload_len(), 9);
        assert_eq!(&packet.payload()[3..], b"156789");

        assert!(packet.shift_payload(4, 0));
        assert!(!packet.shift_payload(9, 1));
        assert!(!packet.shift_payload(5, -5));
        assert!(!packet.shift_payload(0, MAX_LEN as isize));
        assert_eq!(packet.payload_len(), 9);
        assert!(packet.shift_payload(5, -4));
        assert_eq!(packet.payload_len(), 5);
    }

    #[test]
    fn rtx() {
        let mut packet = read_packet("packet3.raw");
        let original = packet.clone();

        assert!(packet.rtx_encode(102, 6, 80));
        assert_eq!(packet.payload_type(), 102);
        assert_eq!(packet.ssrc(), 6);
        assert_eq!(packet.media_ssrc(), original.ssrc());
        assert!(packet.is_rtx());
        assert_eq!(packet.sequence_number(), 80);
        assert_eq!(packet.payload_len(), original.payload_len() + 2);
        assert_eq!(get_u16(packet.payload(), 0), original.sequence_number());
        assert_consistent(&packet);

        assert!(packet.rtx_decode(original.payload_type(), original.ssrc()));
        assert!(!packet.is_rtx());
        assert_eq!(packet.data(), original.data());

        // Received ones, whose first 2 bytes are the original sequence number.
        let mut packet = Packet::new();

        assert!(packet.set_payload(&[0x30, 0x39, 0x11, 0x22, 0x33, 0x44]));
        assert!(packet.rtx_decode(100, 7));
        assert!(!packet.is_rtx());
        assert_eq!(packet.sequence_number(), 12345);
        assert_eq!(packet.payload(), [0x11, 0x22, 0x33, 0x44]);

        // The padding is not retransmitted.
        let mut packet = Packet::new();

        assert!(packet.set_payload(&[9; 10]));
        assert!(packet.pad_to_4_bytes());
        assert_eq!(packet.padding_len(), 2);
        assert!(packet.rtx_encode(101, 8, 1));
        assert_eq!((packet.payload_len(), packet.padding_len()), (12, 0));

        let mut packet = Packet::new();

        assert!(packet.set_payload(&[1]));
        assert!(!packet.rtx_decode(1, 1));
    }
}
