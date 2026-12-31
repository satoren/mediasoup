//! Functions of [`mediasoup_worker::ortc`] for JavaScript, whose arguments and results are JSON.
//!
//! JavaScript applications may give codecs, RTP header extensions, etc. that mediasoup does not
//! know, which the types of the worker cannot represent. Those in RTP capabilities are ignored since
//! there is nothing to match them with.

use mediasoup_worker::ortc;
use mediasoup_worker::supported_rtp_capabilities::get_supported_rtp_capabilities;
use mediasoup_worker::types::{
    ConsumerRtpParametersError, MediaKind, MimeTypeAudio, MimeTypeVideo, RouterRtpCodecCapability,
    RtpCapabilities, RtpCapabilitiesError, RtpCodecCapability, RtpCodecParameters,
    RtpCodecParametersParametersValue, RtpCodecsEncodingsMapping, RtpEncodingParameters,
    RtpHeaderExtension, RtpHeaderExtensionDirection, RtpHeaderExtensionParameters,
    RtpHeaderExtensionUri, RtpParameters, RtpParametersMappingError,
};
use napi_derive::napi;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `code` of the error that is thrown, out of which the Node library throws its own one.
#[derive(Debug, Clone, Copy)]
pub enum ErrorCode {
    /// Something is valid but not supported.
    Unsupported,
    /// Something that was given is not valid.
    InvalidType,
    Other,
}

impl AsRef<str> for ErrorCode {
    fn as_ref(&self) -> &str {
        match self {
            Self::Unsupported => "UNSUPPORTED",
            Self::InvalidType => "INVALID_TYPE",
            Self::Other => "OTHER",
        }
    }
}

type Error = napi::Error<ErrorCode>;
type Result<T> = std::result::Result<T, Error>;

fn invalid(error: impl ToString) -> Error {
    Error::new(ErrorCode::InvalidType, error.to_string())
}

fn capabilities_error(error: RtpCapabilitiesError) -> Error {
    let code = match error {
        RtpCapabilitiesError::UnsupportedCodec { .. }
        | RtpCapabilitiesError::MissingMediaCodecForRed { .. } => ErrorCode::Unsupported,
        RtpCapabilitiesError::CannotAllocate => ErrorCode::Other,
        RtpCapabilitiesError::InvalidAptParameter(_)
        | RtpCapabilitiesError::IntegerParameterOutOfRange { .. }
        | RtpCapabilitiesError::DuplicatedPreferredPayloadType(_) => ErrorCode::InvalidType,
    };

    Error::new(code, error.to_string())
}

fn mapping_error(error: RtpParametersMappingError) -> Error {
    let code = match error {
        RtpParametersMappingError::UnsupportedCodec { .. }
        | RtpParametersMappingError::UnsupportedRtxCodec { .. } => ErrorCode::Unsupported,
        RtpParametersMappingError::MissingMediaCodecForRtx { .. }
        | RtpParametersMappingError::MissingMediaCodecForRed { .. } => ErrorCode::InvalidType,
    };

    Error::new(code, error.to_string())
}

fn consumer_error(error: ConsumerRtpParametersError) -> Error {
    match error {
        ConsumerRtpParametersError::InvalidCapabilities(error) => capabilities_error(error),
        ConsumerRtpParametersError::NoCompatibleMediaCodecs => {
            Error::new(ErrorCode::Unsupported, error.to_string())
        }
    }
}

fn parse<'a, T: Deserialize<'a>>(json: &'a str) -> Result<T> {
    serde_json::from_str(json).map_err(invalid)
}

fn stringify(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|error| Error::new(ErrorCode::Other, error.to_string()))
}

/// The one of the codec, unless mediasoup does not know it.
fn check_mime_type(codec: &Value) -> Result<()> {
    let mime_type = codec["mimeType"].as_str().unwrap_or_default();

    if mime_type.parse::<MimeTypeAudio>().is_ok() || mime_type.parse::<MimeTypeVideo>().is_ok() {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::Unsupported,
            format!("media codec not supported [mimeType:{mime_type}]"),
        ))
    }
}

/// RTP capabilities of an endpoint.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EndpointRtpCapabilities {
    #[serde(default)]
    codecs: Vec<Value>,
    #[serde(default)]
    header_extensions: Vec<Value>,
}

/// The fields that matter in the RTP header extensions of an endpoint.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EndpointRtpHeaderExtension {
    kind: MediaKind,
    uri: RtpHeaderExtensionUri,
    preferred_id: u8,
}

/// Whether the codec has congestion control feedback (RFC 8888), or it is a RTX one, which may lack
/// it.
fn supports_ccfb(codec: &Value) -> bool {
    let is_rtx = codec["mimeType"]
        .as_str()
        .is_some_and(|mime_type| mime_type.to_ascii_lowercase().ends_with("/rtx"));

    is_rtx
        || codec["rtcpFeedback"]
            .as_array()
            .is_some_and(|feedbacks| feedbacks.iter().any(is_ccfb))
}

fn is_ccfb(feedback: &Value) -> bool {
    feedback["type"] == "ack" && feedback["parameter"] == "ccfb"
}

fn parse_endpoint_rtp_capabilities(json: &str) -> Result<RtpCapabilities> {
    let mut caps = parse::<EndpointRtpCapabilities>(json)?;

    // It is just used if all the codecs of the endpoint have it, including those that are ignored
    // below.
    if !caps.codecs.iter().all(supports_ccfb) {
        for codec in &mut caps.codecs {
            if let Some(feedbacks) = codec["rtcpFeedback"].as_array_mut() {
                feedbacks.retain(|feedback| !is_ccfb(feedback));
            }
        }
    }

    let codecs = caps
        .codecs
        .into_iter()
        .filter(|codec| check_mime_type(codec).is_ok())
        .filter_map(|mut codec| {
            // If it is not told, or not valid, the one of the Router must be used, which is what this one
            // does since it is not valid within RTP.
            if codec["preferredPayloadType"]
                .as_u64()
                .is_none_or(|payload_type| payload_type > 127)
            {
                codec["preferredPayloadType"] = u8::MAX.into();
            }

            // Those with values that no codec of a Router can have (such as a clock rate of 0) do not match
            // any, so they do not prevent the others from being used.
            serde_json::from_value::<RtpCodecCapability>(codec).ok()
        })
        .collect();
    let header_extensions = caps
        .header_extensions
        .into_iter()
        .filter_map(|ext| serde_json::from_value::<EndpointRtpHeaderExtension>(ext).ok())
        .map(|ext| RtpHeaderExtension {
            kind: ext.kind,
            uri: ext.uri,
            preferred_id: ext.preferred_id,
            preferred_encrypt: false,
            direction: RtpHeaderExtensionDirection::default(),
        })
        .collect();

    Ok(RtpCapabilities {
        codecs,
        header_extensions,
    })
}

/// RTP parameters of a Producer.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProducerRtpParameters {
    #[serde(default)]
    mid: Option<String>,
    codecs: Vec<Value>,
    #[serde(default)]
    header_extensions: Vec<Value>,
    #[serde(default)]
    encodings: Vec<RtpEncodingParameters>,
    #[serde(default)]
    rtcp: mediasoup_worker::types::RtcpParameters,
    #[serde(default)]
    msid: Option<String>,
}

fn parse_producer_rtp_parameters(json: &str) -> Result<RtpParameters> {
    let params = parse::<ProducerRtpParameters>(json)?;
    let codecs = params
        .codecs
        .into_iter()
        .map(|codec| {
            check_mime_type(&codec)?;

            serde_json::from_value::<RtpCodecParameters>(codec).map_err(invalid)
        })
        .collect::<Result<_>>()?;
    let header_extensions = params
        .header_extensions
        .into_iter()
        // The ones that mediasoup does not know are not given to the Consumers.
        .filter(|ext| {
            ext["uri"]
                .as_str()
                .is_some_and(|uri| uri.parse::<RtpHeaderExtensionUri>().is_ok())
        })
        .map(|ext| serde_json::from_value::<RtpHeaderExtensionParameters>(ext).map_err(invalid))
        .collect::<Result<_>>()?;

    Ok(RtpParameters {
        mid: params.mid,
        codecs,
        header_extensions,
        encodings: params.encodings,
        rtcp: params.rtcp,
        msid: params.msid,
    })
}

#[napi(js_name = "getSupportedRtpCapabilities", catch_unwind)]
pub fn supported_rtp_capabilities() -> Result<String> {
    stringify(&get_supported_rtp_capabilities())
}

#[napi(catch_unwind)]
pub fn generate_router_rtp_capabilities(media_codecs: String) -> Result<String> {
    let media_codecs = parse::<Vec<Value>>(&media_codecs)?
        .into_iter()
        .map(|codec| {
            check_mime_type(&codec)?;

            serde_json::from_value::<RouterRtpCodecCapability>(codec).map_err(invalid)
        })
        .collect::<Result<_>>()?;

    stringify(&ortc::generate_router_rtp_capabilities(media_codecs).map_err(capabilities_error)?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProducerMapping {
    rtp_mapping: RtpCodecsEncodingsMapping,
    /// The `profile-level-id` parameter that each codec must have, if any.
    profile_level_ids: Vec<Option<RtpCodecParametersParametersValue>>,
}

#[napi(catch_unwind)]
pub fn get_producer_rtp_parameters_mapping(params: String, caps: String) -> Result<String> {
    let mut params = parse_producer_rtp_parameters(&params)?;
    let rtp_mapping = ortc::get_producer_rtp_parameters_mapping(&mut params, &parse(&caps)?)
        .map_err(mapping_error)?;

    stringify(&ProducerMapping {
        rtp_mapping,
        profile_level_ids: params
            .codecs
            .iter()
            .map(|codec| codec.parameters().get("profile-level-id").cloned())
            .collect(),
    })
}

#[napi(catch_unwind)]
pub fn get_consumable_rtp_parameters(
    kind: String,
    params: String,
    caps: String,
    rtp_mapping: String,
) -> Result<String> {
    let kind = match kind.as_str() {
        "audio" => MediaKind::Audio,
        "video" => MediaKind::Video,
        _ => return Err(invalid(format!("invalid kind '{kind}'"))),
    };

    stringify(&ortc::get_consumable_rtp_parameters(
        kind,
        &parse_producer_rtp_parameters(&params)?,
        &parse(&caps)?,
        &parse(&rtp_mapping)?,
    ))
}

#[napi(catch_unwind)]
pub fn can_consume(consumable_params: String, caps: String) -> Result<bool> {
    ortc::can_consume(
        &parse(&consumable_params)?,
        &parse_endpoint_rtp_capabilities(&caps)?,
    )
    .map_err(capabilities_error)
}

#[napi(catch_unwind)]
pub fn get_consumer_rtp_codecs_mapping(
    consumable_params: String,
    remote_caps: String,
) -> Result<String> {
    stringify(&ortc::get_consumer_rtp_codecs_mapping(
        &parse(&consumable_params)?,
        &parse_endpoint_rtp_capabilities(&remote_caps)?,
    ))
}

#[napi(catch_unwind)]
pub fn get_consumer_rtp_parameters(
    consumable_params: String,
    remote_caps: String,
    pipe: bool,
    enable_mid: bool,
    enable_rtx: bool,
    enable_bwe: bool,
) -> Result<String> {
    stringify(
        &ortc::get_consumer_rtp_parameters(
            &parse(&consumable_params)?,
            &parse_endpoint_rtp_capabilities(&remote_caps)?,
            pipe,
            enable_mid,
            enable_rtx,
            enable_bwe,
        )
        .map_err(consumer_error)?,
    )
}

#[napi(catch_unwind)]
pub fn get_pipe_consumer_rtp_parameters(
    consumable_params: String,
    enable_rtx: bool,
) -> Result<String> {
    stringify(&ortc::get_pipe_consumer_rtp_parameters(
        &parse(&consumable_params)?,
        enable_rtx,
    ))
}
