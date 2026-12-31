//! RTP parameters given by the Node and Rust libraries.

use crate::error::{ms_new_type_error, Error, Result};
use crate::fbs::rtc::rtp::types as fbs;
use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

pub(crate) use fbs::{
    KeyValueParametersValue, MediaKind, RtcpFeedback, RtpHeaderExtensionUriType, RtpParametersType,
};

const MS_CLASS: &str = "RTC::RTP::Types";

const APT: &str = "apt";

/// Codec specific parameters, in the order in which they were given.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct KeyValueParameters(Vec<fbs::KeyValueParametersEntry>);

impl KeyValueParameters {
    fn from_fbs(entries: Option<Vec<fbs::KeyValueParametersEntry>>) -> Self {
        let mut parameters = Self::default();

        for entry in entries.unwrap_or_default() {
            // The first one wins.
            if parameters.get(&entry.key).is_none() {
                parameters.0.push(entry);
            }
        }

        parameters
    }

    fn to_fbs(&self) -> Vec<fbs::KeyValueParametersEntry> {
        self.0.clone()
    }

    fn get(&self, key: &str) -> Option<&KeyValueParametersValue> {
        self.0
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| &entry.value)
    }

    pub(crate) fn integer(&self, key: &str) -> Option<i32> {
        match self.get(key)? {
            KeyValueParametersValue::KeyValueParametersInteger(value) => Some(value.value),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn string(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            KeyValueParametersValue::KeyValueParametersString(value) => Some(&value.value),
            _ => None,
        }
    }
}

/// As in the `a=fmtp` line of a SDP.
impl fmt::Display for KeyValueParameters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, entry) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(";")?;
            }

            write!(f, "{}=", entry.key)?;

            match &entry.value {
                KeyValueParametersValue::KeyValueParametersInteger(value) => {
                    write!(f, "{}", value.value)?;
                }
                KeyValueParametersValue::KeyValueParametersDouble(value) => {
                    write!(f, "{}", value.value)?;
                }
                KeyValueParametersValue::KeyValueParametersString(value) => {
                    f.write_str(&value.value)?;
                }
            }
        }

        Ok(())
    }
}

macro_rules! mime_subtypes {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub(crate) enum MimeSubtype {
            $($variant),+
        }

        impl MimeSubtype {
            const ALL: &[(Self, &str)] = &[$((Self::$variant, $name)),+];
        }
    };
}

mime_subtypes! {
    Opus => "opus",
    Multiopus => "multiopus",
    Pcma => "PCMA",
    Pcmu => "PCMU",
    Isac => "ISAC",
    G722 => "G722",
    Ilbc => "iLBC",
    Silk => "SILK",
    Vp8 => "VP8",
    Vp9 => "VP9",
    H264 => "H264",
    Av1 => "AV1",
    Cn => "CN",
    TelephoneEvent => "telephone-event",
    Rtx => "rtx",
    Ulpfec => "ulpfec",
    XUlpfecuc => "x-ulpfecuc",
    Flexfec => "flexfec",
    Red => "red",
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CodecMimeType {
    pub(crate) kind: MediaKind,
    pub(crate) subtype: MimeSubtype,
}

impl CodecMimeType {
    pub(crate) fn is_media_codec(self) -> bool {
        use MimeSubtype::*;

        !matches!(
            self.subtype,
            Cn | TelephoneEvent | Rtx | Ulpfec | XUlpfecuc | Flexfec | Red
        )
    }

    /// Redundant audio data, see [`super::red`]. It is not a media codec since it just carries blocks of
    /// other ones.
    pub(crate) fn is_audio_red(self) -> bool {
        self.kind == MediaKind::Audio && self.subtype == MimeSubtype::Red
    }

    /// Whether key frames can be told in it, and hence layers can be selected.
    pub(crate) fn can_be_key_frame(self) -> bool {
        use MimeSubtype::*;

        self.kind == MediaKind::Video && matches!(self.subtype, Vp8 | Vp9 | H264 | Av1)
    }

    pub(crate) fn is_valid_type(self, type_: RtpParametersType) -> bool {
        match type_ {
            RtpParametersType::Simple | RtpParametersType::Pipe => true,
            RtpParametersType::Simulcast | RtpParametersType::Svc => self.can_be_key_frame(),
        }
    }
}

impl FromStr for CodecMimeType {
    type Err = Error;

    fn from_str(mime_type: &str) -> Result<Self> {
        const FUNC: &str = "RtpCodecMimeType";

        let (kind, subtype) = mime_type
            .split_once('/')
            .filter(|(kind, subtype)| !kind.is_empty() && !subtype.is_empty())
            .ok_or_else(|| ms_new_type_error!(FUNC, "wrong codec MIME"))?;
        let kind = match kind.to_ascii_lowercase().as_str() {
            "audio" => MediaKind::Audio,
            "video" => MediaKind::Video,
            kind => {
                return Err(ms_new_type_error!(FUNC, "unknown codec MIME type '{kind}'"));
            }
        };
        let (subtype, _) = MimeSubtype::ALL
            .iter()
            .find(|(_, name)| name.eq_ignore_ascii_case(subtype))
            .ok_or_else(|| {
                ms_new_type_error!(
                    FUNC,
                    "unknown codec MIME subtype '{}'",
                    subtype.to_ascii_lowercase()
                )
            })?;

        Ok(Self {
            kind,
            subtype: *subtype,
        })
    }
}

impl fmt::Display for CodecMimeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (_, subtype) = MimeSubtype::ALL
            .iter()
            .find(|(subtype, _)| *subtype == self.subtype)
            .ok_or(fmt::Error)?;

        write!(f, "{}/{subtype}", media_kind_str(self.kind))
    }
}

pub(crate) fn media_kind_str(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RtpCodecParameters {
    pub(crate) mime_type: CodecMimeType,
    pub(crate) payload_type: u8,
    pub(crate) clock_rate: u32,
    pub(crate) channels: u8,
    pub(crate) parameters: KeyValueParameters,
    pub(crate) rtcp_feedback: Vec<RtcpFeedback>,
}

impl RtpCodecParameters {
    fn from_fbs(data: fbs::RtpCodecParameters) -> Result<Self> {
        const FUNC: &str = "RtpCodecParameters";

        let codec = Self {
            mime_type: data.mime_type.parse()?,
            payload_type: data.payload_type,
            clock_rate: data.clock_rate,
            channels: data.channels.unwrap_or(1),
            parameters: KeyValueParameters::from_fbs(data.parameters),
            rtcp_feedback: data
                .rtcp_feedback
                .unwrap_or_default()
                .into_iter()
                .map(|feedback| RtcpFeedback {
                    parameter: feedback.parameter.filter(|parameter| !parameter.is_empty()),
                    ..feedback
                })
                .collect(),
        };

        // The payload type field of the RTP header is 7 bits long.
        if codec.payload_type > 127 {
            return Err(ms_new_type_error!(
                FUNC,
                "invalid payloadType {} (greater than 127)",
                codec.payload_type
            ));
        }

        // It divides the RTP timestamps to turn them into time.
        if codec.clock_rate == 0 {
            return Err(ms_new_type_error!(FUNC, "invalid clockRate 0"));
        }

        if codec.mime_type.subtype == MimeSubtype::Rtx && codec.apt().is_none() {
            return Err(ms_new_type_error!(
                FUNC,
                "missing apt parameter in RTX codec"
            ));
        }

        Ok(codec)
    }

    fn to_fbs(&self) -> fbs::RtpCodecParameters {
        fbs::RtpCodecParameters {
            mime_type: self.mime_type.to_string(),
            payload_type: self.payload_type,
            clock_rate: self.clock_rate,
            channels: self.fbs_channels(),
            parameters: Some(self.parameters.to_fbs()),
            rtcp_feedback: Some(self.rtcp_feedback.clone()),
        }
    }

    /// Statistics of the codec, whose id is also returned by means of them.
    pub(crate) fn stats(
        &self,
        timestamp: i64,
        transport_stats_id: &str,
        owner_id: &str,
    ) -> fbs::CodecStats {
        fbs::CodecStats {
            id: format!("codec-{}-{owner_id}", self.payload_type),
            timestamp,
            transport_id: transport_stats_id.to_owned(),
            payload_type: self.payload_type,
            mime_type: self.mime_type.to_string(),
            clock_rate: self.clock_rate,
            channels: self.fbs_channels(),
            sdp_fmtp_line: Some(self.parameters.to_string()).filter(|line| !line.is_empty()),
        }
    }

    fn fbs_channels(&self) -> Option<u8> {
        (self.mime_type.kind == MediaKind::Audio).then_some(self.channels)
    }

    pub(crate) fn has_rtcp_feedback(&self, type_: &str, parameter: Option<&str>) -> bool {
        self.rtcp_feedback.iter().any(|feedback| {
            feedback.type_ == type_
                && parameter.is_none_or(|parameter| {
                    feedback.parameter.as_deref().unwrap_or("") == parameter
                })
        })
    }

    /// Payload type of the codec that this RTX codec retransmits.
    fn apt(&self) -> Option<u32> {
        self.parameters
            .integer(APT)
            .and_then(|apt| u32::try_from(apt).ok())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RtpEncodingParameters {
    pub(crate) ssrc: Option<u32>,
    /// Empty if there is not.
    pub(crate) rid: String,
    /// Payload type of the media codec, even if none was given.
    pub(crate) codec_payload_type: u8,
    pub(crate) rtx_ssrc: Option<u32>,
    pub(crate) max_bitrate: Option<i64>,
    pub(crate) dtx: bool,
    pub(crate) scalability_mode: ScalabilityMode,
}

impl RtpEncodingParameters {
    /// `default_payload_type` is the one used if there is none.
    pub(crate) fn from_fbs_ref(
        data: fbs::RtpEncodingParametersRef<'_>,
        default_payload_type: u8,
    ) -> Result<Self> {
        Self::from_fbs(data.try_into()?, default_payload_type)
    }

    fn from_fbs(data: fbs::RtpEncodingParameters, default_payload_type: u8) -> Result<Self> {
        Ok(Self {
            ssrc: data.ssrc,
            rid: data.rid.unwrap_or_default(),
            codec_payload_type: data.codec_payload_type.unwrap_or(default_payload_type),
            rtx_ssrc: data.rtx.map(|rtx| rtx.ssrc),
            max_bitrate: data
                .max_bitrate
                .map(|bitrate| i64::try_from(bitrate).unwrap_or(i64::MAX)),
            dtx: data.dtx,
            scalability_mode: match data.scalability_mode {
                Some(mode) => mode.parse()?,
                None => ScalabilityMode::default(),
            },
        })
    }

    pub(crate) fn to_fbs(&self) -> fbs::RtpEncodingParameters {
        fbs::RtpEncodingParameters {
            ssrc: self.ssrc,
            rid: non_empty(&self.rid),
            codec_payload_type: Some(self.codec_payload_type),
            rtx: self
                .rtx_ssrc
                .map(|ssrc| Box::new(fbs::RtpRtxParameters { ssrc })),
            dtx: self.dtx,
            scalability_mode: Some(self.scalability_mode.name.clone()),
            max_bitrate: self.max_bitrate.map(|bitrate| bitrate.unsigned_abs()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScalabilityMode {
    name: String,
    pub(crate) spatial_layers: u8,
    pub(crate) temporal_layers: u8,
    pub(crate) ksvc: bool,
}

impl ScalabilityMode {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

impl Default for ScalabilityMode {
    fn default() -> Self {
        Self {
            name: "S1T1".to_owned(),
            spatial_layers: 1,
            temporal_layers: 1,
            ksvc: false,
        }
    }
}

impl FromStr for ScalabilityMode {
    type Err = Error;

    /// The format is "L" or "S", the number of spatial layers, "T", the number of temporal layers
    /// and an optional "_KEY" suffix. Anything after that is ignored.
    fn from_str(mode: &str) -> Result<Self> {
        // One or two digits, being the first one not 0.
        fn take_layers(input: &str) -> Option<(u8, &str)> {
            let len = input.bytes().take(2).take_while(u8::is_ascii_digit).count();
            let (digits, rest) = input.split_at(len);

            if digits.starts_with('0') {
                return None;
            }

            Some((digits.parse().ok()?, rest))
        }

        fn parse(mode: &str) -> Option<ScalabilityMode> {
            let (spatial_layers, rest) = take_layers(mode.strip_prefix(['L', 'S'])?)?;
            let (temporal_layers, rest) = take_layers(rest.strip_prefix('T')?)?;

            Some(ScalabilityMode {
                name: mode.to_owned(),
                spatial_layers,
                temporal_layers,
                ksvc: rest.starts_with("_KEY"),
            })
        }

        parse(mode).ok_or_else(|| {
            ms_new_type_error!("RtpEncodingParameters", "invalid scalabilityMode '{mode}'")
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RtpHeaderExtensionParameters {
    pub(crate) uri: RtpHeaderExtensionUriType,
    pub(crate) id: u8,
    pub(crate) encrypt: bool,
    parameters: KeyValueParameters,
}

impl RtpHeaderExtensionParameters {
    pub(crate) fn new(uri: RtpHeaderExtensionUriType, id: u8) -> Self {
        Self {
            uri,
            id,
            encrypt: false,
            parameters: KeyValueParameters::default(),
        }
    }

    fn from_fbs(data: fbs::RtpHeaderExtensionParameters) -> Result<Self> {
        if data.id == 0 {
            return Err(ms_new_type_error!(
                "RtpHeaderExtensionParameters",
                "invalid id 0"
            ));
        }

        Ok(Self {
            uri: data.uri,
            id: data.id,
            encrypt: data.encrypt,
            parameters: KeyValueParameters::from_fbs(data.parameters),
        })
    }

    fn to_fbs(&self) -> fbs::RtpHeaderExtensionParameters {
        fbs::RtpHeaderExtensionParameters {
            uri: self.uri,
            id: self.id,
            encrypt: self.encrypt,
            parameters: Some(self.parameters.to_fbs()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RtcpParameters {
    pub(crate) cname: String,
    pub(crate) reduced_size: bool,
}

impl RtcpParameters {
    fn from_fbs(data: fbs::RtcpParameters) -> Result<Self> {
        const FUNC: &str = "RtcpParameters";
        /// Its length takes 8 bits in SDES.
        const CNAME_MAX_LEN: usize = u8::MAX as usize;

        // It tells which streams share a clock, so without it they cannot be synchronized.
        let cname = data
            .cname
            .ok_or_else(|| ms_new_type_error!(FUNC, "missing cname"))?;

        if cname.is_empty() {
            return Err(ms_new_type_error!(FUNC, "empty cname"));
        }

        if cname.len() > CNAME_MAX_LEN {
            return Err(ms_new_type_error!(
                FUNC,
                "cname too long [len:{}, max len:{CNAME_MAX_LEN}]",
                cname.len()
            ));
        }

        Ok(Self {
            cname,
            reduced_size: data.reduced_size,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RtpParameters {
    /// Empty if there is not.
    pub(crate) mid: String,
    pub(crate) codecs: Vec<RtpCodecParameters>,
    /// Never empty.
    pub(crate) encodings: Vec<RtpEncodingParameters>,
    pub(crate) header_extensions: Vec<RtpHeaderExtensionParameters>,
    pub(crate) rtcp: RtcpParameters,
    /// Empty if there is not.
    pub(crate) msid: String,
}

impl RtpParameters {
    pub(crate) fn from_fbs(data: fbs::RtpParametersRef<'_>) -> Result<Self> {
        Self::from_owned_fbs(data.try_into()?)
    }

    fn from_owned_fbs(data: fbs::RtpParameters) -> Result<Self> {
        const FUNC: &str = "RtpParameters";

        let rtcp = RtcpParameters::from_fbs(*data.rtcp)?;
        let codecs = data
            .codecs
            .into_iter()
            .map(RtpCodecParameters::from_fbs)
            .collect::<Result<Vec<_>>>()?;

        if codecs.is_empty() {
            return Err(ms_new_type_error!(FUNC, "empty codecs"));
        }

        if data.encodings.is_empty() {
            return Err(ms_new_type_error!(FUNC, "empty encodings"));
        }

        validate_codecs(&codecs)?;

        let first_media_codec = codecs
            .iter()
            .find(|codec| codec.mime_type.is_media_codec())
            .ok_or_else(|| ms_new_type_error!("ValidateEncodings", "no media codecs found"))?;
        let encodings = data
            .encodings
            .into_iter()
            .map(|encoding| {
                RtpEncodingParameters::from_fbs(encoding, first_media_codec.payload_type)
            })
            .collect::<Result<Vec<_>>>()?;

        validate_encodings(&encodings, &codecs)?;

        Ok(Self {
            mid: data.mid.unwrap_or_default(),
            codecs,
            encodings,
            header_extensions: data
                .header_extensions
                .into_iter()
                .map(RtpHeaderExtensionParameters::from_fbs)
                .collect::<Result<Vec<_>>>()?,
            rtcp,
            msid: data.msid.unwrap_or_default(),
        })
    }

    pub(crate) fn to_fbs(&self) -> fbs::RtpParameters {
        fbs::RtpParameters {
            mid: non_empty(&self.mid),
            codecs: self.codecs.iter().map(RtpCodecParameters::to_fbs).collect(),
            header_extensions: self
                .header_extensions
                .iter()
                .map(RtpHeaderExtensionParameters::to_fbs)
                .collect(),
            encodings: self
                .encodings
                .iter()
                .map(RtpEncodingParameters::to_fbs)
                .collect(),
            rtcp: Box::new(fbs::RtcpParameters {
                cname: Some(self.rtcp.cname.clone()),
                reduced_size: self.rtcp.reduced_size,
            }),
            msid: non_empty(&self.msid),
        }
    }

    /// Type that corresponds to the encodings. `None` if they are not valid for their codec.
    pub(crate) fn type_(&self) -> Option<RtpParametersType> {
        let [encoding] = self.encodings.as_slice() else {
            return Some(RtpParametersType::Simulcast);
        };
        let mode = &encoding.scalability_mode;

        if mode.spatial_layers == 1 && mode.temporal_layers == 1 {
            return Some(RtpParametersType::Simple);
        }

        let mime_type = self.codec_for_encoding(encoding).mime_type;

        [RtpParametersType::Svc, RtpParametersType::Simulcast]
            .into_iter()
            .find(|type_| mime_type.is_valid_type(*type_))
    }

    /// Media codec of one of the encodings of these parameters.
    pub(crate) fn codec_for_encoding(
        &self,
        encoding: &RtpEncodingParameters,
    ) -> &RtpCodecParameters {
        self.codecs
            .iter()
            .find(|codec| codec.payload_type == encoding.codec_payload_type)
            .expect("encodings must be validated against the codecs")
    }

    pub(crate) fn rtx_codec_for_encoding(
        &self,
        encoding: &RtpEncodingParameters,
    ) -> Option<&RtpCodecParameters> {
        self.codecs.iter().find(|codec| {
            codec.mime_type.subtype == MimeSubtype::Rtx
                && codec.apt() == Some(u32::from(encoding.codec_payload_type))
        })
    }
}

fn validate_codecs(codecs: &[RtpCodecParameters]) -> Result<()> {
    const FUNC: &str = "ValidateCodecs";

    let mut payload_types = HashSet::new();

    for codec in codecs {
        if !payload_types.insert(codec.payload_type) {
            return Err(ms_new_type_error!(FUNC, "duplicated payloadType"));
        }

        if codec.mime_type.subtype != MimeSubtype::Rtx {
            continue;
        }

        let retransmitted = codecs
            .iter()
            .find(|other| codec.apt() == Some(u32::from(other.payload_type)))
            .ok_or_else(|| {
                ms_new_type_error!(FUNC, "apt in RTX codec points to a non existing codec")
            })?;
        let wrong = match retransmitted.mime_type.subtype {
            MimeSubtype::Rtx => "RTX",
            MimeSubtype::Ulpfec => "ULPFEC",
            MimeSubtype::Flexfec => "FLEXFEC",
            _ => continue,
        };

        return Err(ms_new_type_error!(
            FUNC,
            "apt in RTX codec points to a {wrong} codec"
        ));
    }

    Ok(())
}

fn validate_encodings(
    encodings: &[RtpEncodingParameters],
    codecs: &[RtpCodecParameters],
) -> Result<()> {
    const FUNC: &str = "ValidateEncodings";

    for encoding in encodings {
        if encoding.scalability_mode.spatial_layers > 1 && encodings.len() > 1 {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot use both simulcast and encodings with multiple SVC spatial layers"
            ));
        }

        let codec = codecs
            .iter()
            .find(|codec| codec.payload_type == encoding.codec_payload_type)
            .ok_or_else(|| ms_new_type_error!(FUNC, "unknown codecPayloadType"))?;

        if !codec.mime_type.is_media_codec() {
            return Err(ms_new_type_error!(FUNC, "invalid codecPayloadType"));
        }
    }

    Ok(())
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

/// Id of each kind of RTP header extension, being 0 if it is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ExtensionMapping {
    ids: [u8; RtpHeaderExtensionUriType::ENUM_VALUES.len()],
}

impl ExtensionMapping {
    pub(crate) fn new(extensions: &[RtpHeaderExtensionParameters]) -> Self {
        let mut mapping = Self::default();

        for extension in extensions {
            // The first one wins.
            if mapping.id(extension.uri) == 0 {
                mapping.set(extension.uri, extension.id);
            }
        }

        mapping
    }

    pub(crate) fn id(&self, uri: RtpHeaderExtensionUriType) -> u8 {
        self.ids[uri as usize]
    }

    pub(crate) fn set(&mut self, uri: RtpHeaderExtensionUriType, id: u8) {
        self.ids[uri as usize] = id;
    }

    pub(crate) fn to_fbs(self) -> fbs::ExtensionMapping {
        use RtpHeaderExtensionUriType::*;

        let id = |uri| Some(self.id(uri)).filter(|id| *id != 0);

        fbs::ExtensionMapping {
            mid: id(Mid),
            rid: id(RtpStreamId),
            rrid: id(RepairedRtpStreamId),
            abs_send_time: id(AbsSendTime),
            transport_wide_cc01: id(TransportWideCc01),
            ssrc_audio_level: id(SsrcAudioLevel),
            dependency_descriptor: id(DependencyDescriptor),
            video_orientation: id(VideoOrientation),
            abs_capture_time: id(AbsCaptureTime),
            playout_delay: id(PlayoutDelay),
            mediasoup_packet_id: id(MediasoupPacketId),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn integer_parameter(key: &str, value: i32) -> fbs::KeyValueParametersEntry {
        fbs::KeyValueParametersEntry {
            key: key.to_owned(),
            value: KeyValueParametersValue::KeyValueParametersInteger(Box::new(
                fbs::KeyValueParametersInteger { value },
            )),
        }
    }

    pub(crate) fn codec(mime_type: &str, payload_type: u8) -> fbs::RtpCodecParameters {
        fbs::RtpCodecParameters {
            mime_type: mime_type.to_owned(),
            payload_type,
            clock_rate: 90000,
            ..Default::default()
        }
    }

    pub(crate) fn rtx_codec(payload_type: u8, apt: i32) -> fbs::RtpCodecParameters {
        fbs::RtpCodecParameters {
            parameters: Some(vec![integer_parameter(APT, apt)]),
            ..codec("video/rtx", payload_type)
        }
    }

    /// Valid parameters if there is a media codec.
    pub(crate) fn rtp_parameters(
        codecs: Vec<fbs::RtpCodecParameters>,
        encodings: Vec<fbs::RtpEncodingParameters>,
    ) -> Result<RtpParameters> {
        RtpParameters::from_owned_fbs(fbs::RtpParameters {
            mid: None,
            codecs,
            header_extensions: Vec::new(),
            encodings,
            rtcp: Box::new(fbs::RtcpParameters {
                cname: Some("cname".to_owned()),
                reduced_size: true,
            }),
            msid: None,
        })
    }

    #[test]
    fn mime_types() {
        for (input, output, is_media) in [
            ("audio/OPUS", "audio/opus", true),
            ("VIDEO/vp8", "video/VP8", true),
            ("audio/ilbc", "audio/iLBC", true),
            ("video/RTX", "video/rtx", false),
            ("audio/telephone-event", "audio/telephone-event", false),
        ] {
            let mime_type: CodecMimeType = input.parse().unwrap();

            assert_eq!(mime_type.to_string(), output);
            assert_eq!(mime_type.is_media_codec(), is_media);
        }

        for input in ["", "audio", "audio/", "/opus", "foo/opus", "audio/foo"] {
            assert!(input.parse::<CodecMimeType>().is_err(), "{input}");
        }
    }

    #[test]
    fn key_value_parameters_are_stringified_in_order() {
        let double = |key: &str, value| fbs::KeyValueParametersEntry {
            key: key.to_owned(),
            value: KeyValueParametersValue::KeyValueParametersDouble(Box::new(
                fbs::KeyValueParametersDouble { value },
            )),
        };
        let string = |key: &str, value: &str| fbs::KeyValueParametersEntry {
            key: key.to_owned(),
            value: KeyValueParametersValue::KeyValueParametersString(Box::new(
                fbs::KeyValueParametersString {
                    value: value.to_owned(),
                },
            )),
        };
        let parameters = KeyValueParameters::from_fbs(Some(vec![
            string("profile-level-id", "42e01f"),
            integer_parameter("packetization-mode", 1),
            string("qux", ""),
            double("foo", 222.222),
            integer_parameter("bar", -5),
            double("baz", 0.123_456_7),
            // Repeated.
            integer_parameter("bar", 0),
        ]));

        assert_eq!(
            parameters.to_string(),
            "profile-level-id=42e01f;packetization-mode=1;qux=;foo=222.222;bar=-5;baz=0.1234567"
        );
        assert_eq!(parameters.string("profile-level-id"), Some("42e01f"));
        assert_eq!(parameters.integer("foo"), None);
        assert_eq!(KeyValueParameters::default().to_string(), "");
    }

    #[test]
    fn scalability_modes() {
        for (mode, spatial_layers, temporal_layers, ksvc) in [
            ("L1T3", 1, 3, false),
            ("S1T3", 1, 3, false),
            ("L3T2_KEY", 3, 2, true),
            ("L3T2_KEY_SHIFT", 3, 2, true),
            ("S2T3", 2, 3, false),
            ("S20T3", 20, 3, false),
        ] {
            let mode: ScalabilityMode = mode.parse().unwrap();

            assert_eq!(
                (mode.spatial_layers, mode.temporal_layers, mode.ksvc),
                (spatial_layers, temporal_layers, ksvc)
            );
        }

        for mode in [
            "foo", "", "S0T3", "S1T0", "S200T3", "S1", "S1T", "LT3", "S1é",
        ] {
            assert!(mode.parse::<ScalabilityMode>().is_err(), "{mode}");
        }
    }

    #[test]
    fn wrong_codecs_are_rejected() {
        let encodings = || vec![fbs::RtpEncodingParameters::default()];

        for codecs in [
            vec![],
            vec![codec("video/VP8", 128)],
            vec![fbs::RtpCodecParameters {
                clock_rate: 0,
                ..codec("video/VP8", 101)
            }],
            vec![codec("video/VP8", 101), codec("video/VP9", 101)],
            vec![codec("video/VP8", 101), codec("video/rtx", 102)],
            vec![codec("video/VP8", 101), rtx_codec(102, -1)],
            vec![codec("video/VP8", 101), rtx_codec(102, 103)],
            vec![
                codec("video/VP8", 101),
                rtx_codec(102, 101),
                rtx_codec(103, 102),
            ],
            vec![codec("audio/CN", 13)],
        ] {
            assert!(rtp_parameters(codecs, encodings()).is_err());
        }

        for (subtype, name) in [("rtx", "RTX"), ("ulpfec", "ULPFEC"), ("flexfec", "FLEXFEC")] {
            let mut retransmitted = codec(&format!("video/{subtype}"), 102);

            // Only RTX needs it.
            retransmitted.parameters = Some(vec![integer_parameter(APT, 101)]);

            let codecs = vec![codec("video/VP8", 101), retransmitted, rtx_codec(103, 102)];

            assert_eq!(
                rtp_parameters(codecs, encodings()).unwrap_err().to_string(),
                format!("apt in RTX codec points to a {name} codec")
            );
        }

        assert!(rtp_parameters(vec![codec("video/VP8", 101)], vec![]).is_err());
    }

    #[test]
    fn encodings() {
        let codecs = || {
            vec![
                codec("video/VP8", 101),
                rtx_codec(102, 101),
                codec("video/VP9", 103),
            ]
        };
        let encoding = |codec_payload_type, mode: &str| fbs::RtpEncodingParameters {
            codec_payload_type,
            scalability_mode: Some(mode.to_owned()),
            ..Default::default()
        };
        let parameters = rtp_parameters(codecs(), vec![encoding(None, "L1T1")]).unwrap();
        let first = &parameters.encodings[0];

        assert_eq!(first.codec_payload_type, 101);
        assert_eq!(parameters.codec_for_encoding(first).payload_type, 101);
        assert_eq!(
            parameters
                .rtx_codec_for_encoding(first)
                .map(|codec| codec.payload_type),
            Some(102)
        );
        assert_eq!(parameters.type_(), Some(RtpParametersType::Simple));

        for (encodings, type_) in [
            (vec![encoding(None, "L1T3")], RtpParametersType::Svc),
            (vec![encoding(Some(103), "L3T3")], RtpParametersType::Svc),
            (
                vec![encoding(None, "L1T3"), encoding(None, "L1T3")],
                RtpParametersType::Simulcast,
            ),
        ] {
            assert_eq!(
                rtp_parameters(codecs(), encodings).unwrap().type_(),
                Some(type_)
            );
        }

        for encodings in [
            vec![encoding(Some(104), "L1T1")],
            vec![encoding(Some(102), "L1T1")],
            vec![encoding(None, "L2T1"), encoding(None, "L1T1")],
        ] {
            assert!(rtp_parameters(codecs(), encodings).is_err());
        }

        // SVC makes no sense in audio.
        assert_eq!(
            rtp_parameters(vec![codec("audio/opus", 100)], vec![encoding(None, "L1T3")])
                .unwrap()
                .type_(),
            None
        );
    }
}
