//! Conversions between Rust and FlatBuffers data structures, with the same
//! functions, in the same order, as `node/src/fbsConversions.ts`.

use mediasoup_worker::fbs;
use mediasoup_worker::types::{
    ConsumerFirTraceInfo, ConsumerKeyFrameTraceInfo, ConsumerLayers, ConsumerPliTraceInfo,
    ConsumerRtpTraceInfo, ConsumerScore, ConsumerTraceEventData, ConsumerTraceEventDirection,
    ConsumerTraceEventType, DataConsumerType, DataProducerType, DtlsFingerprintAlgorithm,
    DtlsParameters, DtlsRole, DtlsState, IceParameters, IceState, MediaKind, ProducerFirTraceInfo,
    ProducerKeyFrameTraceInfo, ProducerPliTraceInfo, ProducerRtpTraceInfo, ProducerScore,
    ProducerSrTraceInfo, ProducerTraceEventData, ProducerTraceEventDirection,
    ProducerTraceEventType, ProducerType, ProducerVideoOrientation, Rotation, RtpCodecParameters,
    RtpCodecParametersParameters, RtpCodecParametersParametersValue, RtpCodecsEncodingsMapping,
    RtpCodecsEncodingsMappingCodec, RtpEncodingParameters, RtpHeaderExtensionUri, RtpPacketDump,
    RtpParameters, SctpNegotiatedCapabilities, SctpState, SctpStreamParameters, SctpZeroChecksum,
    SrtpCryptoSuite, SrtpParameters, TransportBweTraceInfo, TransportListenInfo, TransportProtocol,
    TransportSocketFlags, TransportTraceEventData, TransportTraceEventDirection,
    TransportTraceEventType, TransportTuple,
};
use std::error::Error;
use std::ops::RangeInclusive;

// ICE.

pub(crate) fn ice_state_from_fbs(state: fbs::rtc::ice::types::IceState) -> IceState {
    match state {
        fbs::rtc::ice::types::IceState::New => IceState::New,
        fbs::rtc::ice::types::IceState::Connected => IceState::Connected,
        fbs::rtc::ice::types::IceState::Completed => IceState::Completed,
        fbs::rtc::ice::types::IceState::Disconnected => IceState::Disconnected,
    }
}

pub(crate) fn ice_parameters_from_fbs(
    parameters: &fbs::rtc::ice::types::IceParameters,
) -> IceParameters {
    IceParameters {
        username_fragment: parameters.username_fragment.clone(),
        password: parameters.password.clone(),
        ice_lite: parameters.ice_lite,
    }
}

// DTLS.

pub(crate) fn dtls_state_from_fbs(state: fbs::rtc::dtls::types::DtlsState) -> DtlsState {
    match state {
        fbs::rtc::dtls::types::DtlsState::New => DtlsState::New,
        fbs::rtc::dtls::types::DtlsState::Connecting => DtlsState::Connecting,
        fbs::rtc::dtls::types::DtlsState::Connected => DtlsState::Connected,
        fbs::rtc::dtls::types::DtlsState::Failed => DtlsState::Failed,
        fbs::rtc::dtls::types::DtlsState::Closed => DtlsState::Closed,
    }
}

pub(crate) fn dtls_role_from_fbs(role: fbs::rtc::dtls::types::DtlsRole) -> DtlsRole {
    match role {
        fbs::rtc::dtls::types::DtlsRole::Auto => DtlsRole::Auto,
        fbs::rtc::dtls::types::DtlsRole::Client => DtlsRole::Client,
        fbs::rtc::dtls::types::DtlsRole::Server => DtlsRole::Server,
    }
}

pub(crate) fn dtls_role_to_fbs(role: DtlsRole) -> fbs::rtc::dtls::types::DtlsRole {
    match role {
        DtlsRole::Auto => fbs::rtc::dtls::types::DtlsRole::Auto,
        DtlsRole::Client => fbs::rtc::dtls::types::DtlsRole::Client,
        DtlsRole::Server => fbs::rtc::dtls::types::DtlsRole::Server,
    }
}

pub(crate) fn dtls_fingerprint_algorithm_to_fbs(
    algorithm: DtlsFingerprintAlgorithm,
) -> fbs::rtc::dtls::types::DtlsFingerprintAlgorithm {
    match algorithm {
        DtlsFingerprintAlgorithm::Sha1 => fbs::rtc::dtls::types::DtlsFingerprintAlgorithm::Sha1,
        DtlsFingerprintAlgorithm::Sha224 => fbs::rtc::dtls::types::DtlsFingerprintAlgorithm::Sha224,
        DtlsFingerprintAlgorithm::Sha256 => fbs::rtc::dtls::types::DtlsFingerprintAlgorithm::Sha256,
        DtlsFingerprintAlgorithm::Sha384 => fbs::rtc::dtls::types::DtlsFingerprintAlgorithm::Sha384,
        DtlsFingerprintAlgorithm::Sha512 => fbs::rtc::dtls::types::DtlsFingerprintAlgorithm::Sha512,
    }
}

pub(crate) fn dtls_parameters_to_fbs(
    parameters: &DtlsParameters,
) -> fbs::rtc::dtls::types::DtlsParameters {
    fbs::rtc::dtls::types::DtlsParameters {
        fingerprints: parameters
            .fingerprints
            .iter()
            .map(|fingerprint| fbs::rtc::dtls::types::DtlsFingerprint {
                algorithm: dtls_fingerprint_algorithm_to_fbs(fingerprint.algorithm),
                value: fingerprint.value.clone(),
            })
            .collect(),
        role: match parameters.role {
            Some(role) => dtls_role_to_fbs(role),
            None => fbs::rtc::dtls::types::DtlsRole::Auto,
        },
    }
}

// RTP.

pub(crate) fn media_kind_to_fbs(kind: MediaKind) -> fbs::rtc::rtp::types::MediaKind {
    match kind {
        MediaKind::Audio => fbs::rtc::rtp::types::MediaKind::Audio,
        MediaKind::Video => fbs::rtc::rtp::types::MediaKind::Video,
    }
}

pub(crate) fn rtp_packet_dump_from_fbs(dump: &fbs::rtc::rtp::PacketDump) -> RtpPacketDump {
    RtpPacketDump {
        payload_type: dump.payload_type,
        sequence_number: dump.sequence_number,
        timestamp: dump.timestamp,
        marker: dump.marker,
        ssrc: dump.ssrc,
        size: dump.size,
        payload_size: dump.payload_size,
        mid: dump.mid.clone(),
        rid: dump.rid.clone(),
        rrid: dump.rrid.clone(),
        wide_sequence_number: dump.wide_sequence_number,
        is_key_frame: dump.is_key_frame,
        spatial_layer: dump.spatial_layer,
        temporal_layer: dump.temporal_layer,
    }
}

pub(crate) fn rtp_parameters_entries_to_fbs(
    parameters: &RtpCodecParametersParameters,
) -> Vec<fbs::rtc::rtp::types::KeyValueParametersEntry> {
    use fbs::rtc::rtp::types::{
        KeyValueParametersDouble, KeyValueParametersEntry, KeyValueParametersInteger,
        KeyValueParametersString, KeyValueParametersValue,
    };

    parameters
        .iter()
        .map(|(key, value)| KeyValueParametersEntry {
            key: key.to_string(),
            value: match value {
                RtpCodecParametersParametersValue::String(value) => {
                    KeyValueParametersValue::KeyValueParametersString(Box::new(
                        KeyValueParametersString {
                            value: value.to_string(),
                        },
                    ))
                }
                RtpCodecParametersParametersValue::Number(value) => {
                    KeyValueParametersValue::KeyValueParametersInteger(Box::new(
                        KeyValueParametersInteger {
                            value: *value as i32,
                        },
                    ))
                }
                RtpCodecParametersParametersValue::Double(value) => {
                    KeyValueParametersValue::KeyValueParametersDouble(Box::new(
                        KeyValueParametersDouble { value: *value },
                    ))
                }
            },
        })
        .collect()
}

pub(crate) fn rtp_header_extension_uri_to_fbs(
    uri: RtpHeaderExtensionUri,
) -> fbs::rtc::rtp::types::RtpHeaderExtensionUriType {
    match uri {
        RtpHeaderExtensionUri::Mid => fbs::rtc::rtp::types::RtpHeaderExtensionUriType::Mid,
        RtpHeaderExtensionUri::RtpStreamId => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::RtpStreamId
        }
        RtpHeaderExtensionUri::RepairRtpStreamId => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::RepairedRtpStreamId
        }
        RtpHeaderExtensionUri::AbsSendTime => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::AbsSendTime
        }
        RtpHeaderExtensionUri::TransportWideCcDraft01 => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::TransportWideCc01
        }
        RtpHeaderExtensionUri::SsrcAudioLevel => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::SsrcAudioLevel
        }
        RtpHeaderExtensionUri::DependencyDescriptor => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::DependencyDescriptor
        }
        RtpHeaderExtensionUri::VideoOrientation => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::VideoOrientation
        }
        RtpHeaderExtensionUri::AbsCaptureTime => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::AbsCaptureTime
        }
        RtpHeaderExtensionUri::PlayoutDelay => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::PlayoutDelay
        }
        RtpHeaderExtensionUri::MediasoupPacketId => {
            fbs::rtc::rtp::types::RtpHeaderExtensionUriType::MediasoupPacketId
        }
    }
}

pub(crate) fn rtp_encoding_parameters_to_fbs(
    encodings: &[RtpEncodingParameters],
) -> Vec<fbs::rtc::rtp::types::RtpEncodingParameters> {
    encodings
        .iter()
        .map(|encoding| fbs::rtc::rtp::types::RtpEncodingParameters {
            ssrc: encoding.ssrc,
            rid: encoding.rid.clone(),
            codec_payload_type: encoding.codec_payload_type,
            rtx: encoding
                .rtx
                .map(|rtx| Box::new(fbs::rtc::rtp::types::RtpRtxParameters { ssrc: rtx.ssrc })),
            dtx: encoding.dtx.unwrap_or_default(),
            scalability_mode: encoding.scalability_mode.clone(),
            max_bitrate: encoding.max_bitrate,
        })
        .collect()
}

pub(crate) fn rtp_parameters_to_fbs(
    rtp_parameters: &RtpParameters,
) -> fbs::rtc::rtp::types::RtpParameters {
    fbs::rtc::rtp::types::RtpParameters {
        mid: rtp_parameters.mid.clone(),
        codecs: rtp_parameters
            .codecs
            .iter()
            .map(|codec| fbs::rtc::rtp::types::RtpCodecParameters {
                mime_type: codec.mime_type().as_str().to_owned(),
                payload_type: codec.payload_type(),
                clock_rate: codec.clock_rate().get(),
                channels: match codec {
                    RtpCodecParameters::Audio { channels, .. } => Some(channels.get()),
                    RtpCodecParameters::Video { .. } => None,
                },
                parameters: Some(rtp_parameters_entries_to_fbs(codec.parameters())),
                rtcp_feedback: Some(
                    codec
                        .rtcp_feedback()
                        .iter()
                        .map(|rtcp_feedback| {
                            let (r#type, parameter) = rtcp_feedback.as_type_parameter();

                            fbs::rtc::rtp::types::RtcpFeedback {
                                type_: r#type.to_owned(),
                                parameter: Some(parameter.to_owned()),
                            }
                        })
                        .collect(),
                ),
            })
            .collect(),
        header_extensions: rtp_parameters
            .header_extensions
            .iter()
            .map(
                |header_extension| fbs::rtc::rtp::types::RtpHeaderExtensionParameters {
                    uri: rtp_header_extension_uri_to_fbs(header_extension.uri),
                    id: header_extension.id,
                    encrypt: header_extension.encrypt.unwrap_or_default(),
                    parameters: Some(rtp_parameters_entries_to_fbs(&header_extension.parameters)),
                },
            )
            .collect(),
        encodings: rtp_encoding_parameters_to_fbs(&rtp_parameters.encodings),
        rtcp: Box::new(fbs::rtc::rtp::types::RtcpParameters {
            cname: rtp_parameters.rtcp.cname.clone(),
            reduced_size: rtp_parameters.rtcp.reduced_size.unwrap_or(true),
        }),
        msid: rtp_parameters.msid.clone(),
    }
}

// SRTP.

pub(crate) fn srtp_crypto_suite_from_fbs(
    crypto_suite: fbs::rtc::srtp::types::SrtpCryptoSuite,
) -> SrtpCryptoSuite {
    match crypto_suite {
        fbs::rtc::srtp::types::SrtpCryptoSuite::AeadAes256Gcm => SrtpCryptoSuite::AeadAes256Gcm,
        fbs::rtc::srtp::types::SrtpCryptoSuite::AeadAes128Gcm => SrtpCryptoSuite::AeadAes128Gcm,
        fbs::rtc::srtp::types::SrtpCryptoSuite::AesCm128HmacSha180 => {
            SrtpCryptoSuite::AesCm128HmacSha180
        }
        fbs::rtc::srtp::types::SrtpCryptoSuite::AesCm128HmacSha132 => {
            SrtpCryptoSuite::AesCm128HmacSha132
        }
    }
}

pub(crate) fn srtp_crypto_suite_to_fbs(
    crypto_suite: SrtpCryptoSuite,
) -> fbs::rtc::srtp::types::SrtpCryptoSuite {
    match crypto_suite {
        SrtpCryptoSuite::AeadAes256Gcm => fbs::rtc::srtp::types::SrtpCryptoSuite::AeadAes256Gcm,
        SrtpCryptoSuite::AeadAes128Gcm => fbs::rtc::srtp::types::SrtpCryptoSuite::AeadAes128Gcm,
        SrtpCryptoSuite::AesCm128HmacSha180 => {
            fbs::rtc::srtp::types::SrtpCryptoSuite::AesCm128HmacSha180
        }
        SrtpCryptoSuite::AesCm128HmacSha132 => {
            fbs::rtc::srtp::types::SrtpCryptoSuite::AesCm128HmacSha132
        }
    }
}

pub(crate) fn srtp_parameters_from_fbs(
    parameters: &fbs::rtc::srtp::types::SrtpParameters,
) -> SrtpParameters {
    SrtpParameters {
        crypto_suite: srtp_crypto_suite_from_fbs(parameters.crypto_suite),
        key_base64: parameters.key_base64.clone(),
    }
}

pub(crate) fn srtp_parameters_to_fbs(
    parameters: &SrtpParameters,
) -> fbs::rtc::srtp::types::SrtpParameters {
    fbs::rtc::srtp::types::SrtpParameters {
        crypto_suite: srtp_crypto_suite_to_fbs(parameters.crypto_suite),
        key_base64: parameters.key_base64.clone(),
    }
}

// SCTP.

pub(crate) fn sctp_state_from_fbs(state: fbs::rtc::sctp::types::SctpState) -> SctpState {
    match state {
        fbs::rtc::sctp::types::SctpState::New => SctpState::New,
        fbs::rtc::sctp::types::SctpState::Connecting => SctpState::Connecting,
        fbs::rtc::sctp::types::SctpState::Connected => SctpState::Connected,
        fbs::rtc::sctp::types::SctpState::Failed => SctpState::Failed,
        fbs::rtc::sctp::types::SctpState::Closed => SctpState::Closed,
    }
}

pub(crate) fn sctp_zero_checksum_to_fbs(
    zero_checksum: SctpZeroChecksum,
) -> fbs::rtc::sctp::types::SctpZeroChecksum {
    match zero_checksum {
        SctpZeroChecksum::SctpOverDtls => fbs::rtc::sctp::types::SctpZeroChecksum::SctpOverDtls,
        SctpZeroChecksum::TrustedNetwork => fbs::rtc::sctp::types::SctpZeroChecksum::TrustedNetwork,
        SctpZeroChecksum::None => fbs::rtc::sctp::types::SctpZeroChecksum::None,
    }
}

pub(crate) fn sctp_negotiated_capabilities_from_fbs(
    capabilities: &fbs::rtc::sctp::types::SctpNegotiatedCapabilities,
) -> SctpNegotiatedCapabilities {
    SctpNegotiatedCapabilities {
        negotiated_max_outbound_streams: capabilities.negotiated_max_outbound_streams,
        negotiated_max_inbound_streams: capabilities.negotiated_max_inbound_streams,
    }
}

pub(crate) fn sctp_stream_parameters_to_fbs(
    parameters: &SctpStreamParameters,
) -> fbs::rtc::sctp::types::SctpStreamParameters {
    fbs::rtc::sctp::types::SctpStreamParameters {
        stream_id: parameters.stream_id,
        ordered: Some(parameters.ordered),
        max_packet_life_time: parameters.max_packet_life_time,
        max_retransmits: parameters.max_retransmits,
    }
}

// Transport.

pub(crate) fn transport_port_range_to_fbs(
    port_range: Option<&RangeInclusive<u16>>,
) -> fbs::rtc::transport_types::PortRange {
    match port_range {
        Some(port_range) => fbs::rtc::transport_types::PortRange {
            min: *port_range.start(),
            max: *port_range.end(),
        },
        None => fbs::rtc::transport_types::PortRange { min: 0, max: 0 },
    }
}

pub(crate) fn transport_socket_flags_to_fbs(
    flags: Option<TransportSocketFlags>,
) -> fbs::rtc::transport_types::SocketFlags {
    let flags = flags.unwrap_or_default();

    fbs::rtc::transport_types::SocketFlags {
        ipv6_only: flags.ipv6_only.unwrap_or_default(),
        udp_reuse_port: flags.udp_reuse_port.unwrap_or_default(),
    }
}

pub(crate) fn transport_protocol_from_fbs(
    protocol: fbs::rtc::transport_types::Protocol,
) -> TransportProtocol {
    match protocol {
        fbs::rtc::transport_types::Protocol::Udp => TransportProtocol::Udp,
        fbs::rtc::transport_types::Protocol::Tcp => TransportProtocol::Tcp,
    }
}

pub(crate) fn transport_protocol_to_fbs(
    protocol: TransportProtocol,
) -> fbs::rtc::transport_types::Protocol {
    match protocol {
        TransportProtocol::Udp => fbs::rtc::transport_types::Protocol::Udp,
        TransportProtocol::Tcp => fbs::rtc::transport_types::Protocol::Tcp,
    }
}

pub(crate) fn transport_listen_info_to_fbs(
    listen_info: &TransportListenInfo,
) -> fbs::rtc::transport_types::ListenInfo {
    let default = fbs::rtc::transport_types::ListenInfo::default();

    fbs::rtc::transport_types::ListenInfo {
        protocol: transport_protocol_to_fbs(listen_info.protocol),
        ip: listen_info.ip.to_string(),
        announced_address: listen_info.announced_address.clone(),
        expose_internal_ip: listen_info.expose_internal_ip.unwrap_or_default(),
        port: listen_info.port.unwrap_or(0),
        port_range: Box::new(transport_port_range_to_fbs(listen_info.port_range.as_ref())),
        flags: Box::new(transport_socket_flags_to_fbs(listen_info.flags)),
        send_buffer_size: listen_info.send_buffer_size.unwrap_or(0),
        recv_buffer_size: listen_info.recv_buffer_size.unwrap_or(0),
        tcp_validation_timeout_ms: listen_info
            .tcp_validation_timeout_ms
            .unwrap_or(default.tcp_validation_timeout_ms),
    }
}

pub(crate) fn transport_tuple_from_fbs(
    tuple: &fbs::rtc::TransportTuple,
) -> Result<TransportTuple, Box<dyn Error + Send + Sync>> {
    let local_address = tuple.local_address.clone();
    let local_port = tuple.local_port;
    let protocol = transport_protocol_from_fbs(tuple.protocol);

    Ok(match (&tuple.remote_ip, tuple.remote_port) {
        (Some(remote_ip), Some(remote_port)) => TransportTuple::WithRemote {
            local_address,
            local_port,
            remote_ip: remote_ip.parse()?,
            remote_port,
            protocol,
        },
        _ => TransportTuple::LocalOnly {
            local_address,
            local_port,
            protocol,
        },
    })
}

// Worker.

// Router.

// WebRtcServer.

// Transport.

pub(crate) fn transport_trace_event_data_from_fbs(
    trace: &fbs::rtc::TransportTraceNotification,
) -> Result<TransportTraceEventData, Box<dyn Error + Send + Sync>> {
    let direction = match trace.direction {
        fbs::rtc::transport_types::TraceDirection::DirectionIn => TransportTraceEventDirection::In,
        fbs::rtc::transport_types::TraceDirection::DirectionOut => {
            TransportTraceEventDirection::Out
        }
    };

    match trace.type_ {
        fbs::rtc::transport_types::TraceEventType::Bwe => {
            let Some(fbs::rtc::TransportTraceInfo::TransportBweTraceInfo(info)) = &trace.info
            else {
                return Err("wrong info in BWE trace event".into());
            };

            Ok(TransportTraceEventData::Bwe {
                timestamp: trace.timestamp,
                direction,
                info: TransportBweTraceInfo {
                    desired_bitrate: info.desired_bitrate,
                    min_bitrate: info.min_bitrate,
                    max_bitrate: info.max_bitrate,
                    available_bitrate: info.available_bitrate,
                },
            })
        }
        fbs::rtc::transport_types::TraceEventType::Probation => {
            let Some(fbs::rtc::TransportTraceInfo::TransportProbationTraceInfo(info)) = &trace.info
            else {
                return Err("wrong info in probation trace event".into());
            };

            Ok(TransportTraceEventData::Probation {
                timestamp: trace.timestamp,
                direction,
                info: rtp_packet_dump_from_fbs(&info.rtp_packet),
            })
        }
    }
}

pub(crate) fn transport_trace_event_type_to_fbs(
    event_type: TransportTraceEventType,
) -> fbs::rtc::transport_types::TraceEventType {
    match event_type {
        TransportTraceEventType::Probation => fbs::rtc::transport_types::TraceEventType::Probation,
        TransportTraceEventType::Bwe => fbs::rtc::transport_types::TraceEventType::Bwe,
    }
}

// WebRtcTransport.

// PlainTransport.

// PipeTransport.

// DirectTransport.

// Producer.

pub(crate) fn producer_type_from_fbs(
    r#type: fbs::rtc::rtp::types::RtpParametersType,
) -> Result<ProducerType, Box<dyn Error + Send + Sync>> {
    match r#type {
        fbs::rtc::rtp::types::RtpParametersType::Simple => Ok(ProducerType::Simple),
        fbs::rtc::rtp::types::RtpParametersType::Simulcast => Ok(ProducerType::Simulcast),
        fbs::rtc::rtp::types::RtpParametersType::Svc => Ok(ProducerType::Svc),
        fbs::rtc::rtp::types::RtpParametersType::Pipe => {
            Err("invalid RtpParametersType for a Producer: Pipe".into())
        }
    }
}

pub(crate) fn producer_type_to_fbs(
    r#type: ProducerType,
) -> fbs::rtc::rtp::types::RtpParametersType {
    match r#type {
        ProducerType::Simple => fbs::rtc::rtp::types::RtpParametersType::Simple,
        ProducerType::Simulcast => fbs::rtc::rtp::types::RtpParametersType::Simulcast,
        ProducerType::Svc => fbs::rtc::rtp::types::RtpParametersType::Svc,
    }
}

pub(crate) fn consumer_rtp_codecs_mapping_to_fbs(
    codecs_mapping: &[RtpCodecsEncodingsMappingCodec],
) -> Vec<fbs::rtc::ConsumerRtpCodecMapping> {
    codecs_mapping
        .iter()
        .map(|codec| fbs::rtc::ConsumerRtpCodecMapping {
            payload_type: codec.payload_type,
            mapped_payload_type: codec.mapped_payload_type,
        })
        .collect()
}

pub(crate) fn producer_rtp_mapping_to_fbs(
    rtp_mapping: &RtpCodecsEncodingsMapping,
) -> fbs::rtc::ProducerRtpMapping {
    fbs::rtc::ProducerRtpMapping {
        codecs: rtp_mapping
            .codecs
            .iter()
            .map(|codec| fbs::rtc::ProducerRtpCodecMapping {
                payload_type: codec.payload_type,
                mapped_payload_type: codec.mapped_payload_type,
            })
            .collect(),
        encodings: rtp_mapping
            .encodings
            .iter()
            .map(|encoding| fbs::rtc::ProducerRtpEncodingMapping {
                rid: encoding.rid.clone(),
                ssrc: encoding.ssrc,
                mapped_ssrc: encoding.mapped_ssrc,
            })
            .collect(),
    }
}

pub(crate) fn producer_score_from_fbs(score: &fbs::rtc::ProducerScore) -> ProducerScore {
    ProducerScore {
        encoding_idx: score.encoding_idx,
        ssrc: score.ssrc,
        rid: score.rid.clone(),
        score: score.score,
    }
}

pub(crate) fn producer_video_orientation_from_fbs(
    notification: &fbs::rtc::ProducerVideoOrientationChangeNotification,
) -> ProducerVideoOrientation {
    ProducerVideoOrientation {
        camera: notification.camera,
        flip: notification.flip,
        rotation: match notification.rotation {
            90 => Rotation::Clockwise,
            180 => Rotation::Rotate180,
            270 => Rotation::CounterClockwise,
            _ => Rotation::None,
        },
    }
}

pub(crate) fn producer_trace_event_type_to_fbs(
    event_type: ProducerTraceEventType,
) -> fbs::rtc::producer_types::TraceEventType {
    match event_type {
        ProducerTraceEventType::KeyFrame => fbs::rtc::producer_types::TraceEventType::Keyframe,
        ProducerTraceEventType::Fir => fbs::rtc::producer_types::TraceEventType::Fir,
        ProducerTraceEventType::Nack => fbs::rtc::producer_types::TraceEventType::Nack,
        ProducerTraceEventType::Pli => fbs::rtc::producer_types::TraceEventType::Pli,
        ProducerTraceEventType::Rtp => fbs::rtc::producer_types::TraceEventType::Rtp,
        ProducerTraceEventType::SR => fbs::rtc::producer_types::TraceEventType::Sr,
    }
}

pub(crate) fn producer_trace_event_data_from_fbs(
    trace: &fbs::rtc::ProducerTraceNotification,
) -> Result<ProducerTraceEventData, Box<dyn Error + Send + Sync>> {
    let timestamp = trace.timestamp;
    let direction = match trace.direction {
        fbs::rtc::producer_types::TraceDirection::DirectionIn => ProducerTraceEventDirection::In,
        fbs::rtc::producer_types::TraceDirection::DirectionOut => ProducerTraceEventDirection::Out,
    };

    match (trace.type_, &trace.info) {
        (
            fbs::rtc::producer_types::TraceEventType::Rtp,
            Some(fbs::rtc::ProducerTraceInfo::ProducerRtpTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::Rtp {
            timestamp,
            direction,
            info: ProducerRtpTraceInfo {
                rtp_packet: rtp_packet_dump_from_fbs(&info.rtp_packet),
                is_rtx: info.is_rtx,
            },
        }),
        (
            fbs::rtc::producer_types::TraceEventType::Keyframe,
            Some(fbs::rtc::ProducerTraceInfo::ProducerKeyFrameTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::KeyFrame {
            timestamp,
            direction,
            info: ProducerKeyFrameTraceInfo {
                rtp_packet: rtp_packet_dump_from_fbs(&info.rtp_packet),
                is_rtx: info.is_rtx,
            },
        }),
        (fbs::rtc::producer_types::TraceEventType::Nack, _) => Ok(ProducerTraceEventData::Nack {
            timestamp,
            direction,
        }),
        (
            fbs::rtc::producer_types::TraceEventType::Pli,
            Some(fbs::rtc::ProducerTraceInfo::ProducerPliTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::Pli {
            timestamp,
            direction,
            info: ProducerPliTraceInfo { ssrc: info.ssrc },
        }),
        (
            fbs::rtc::producer_types::TraceEventType::Fir,
            Some(fbs::rtc::ProducerTraceInfo::ProducerFirTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::Fir {
            timestamp,
            direction,
            info: ProducerFirTraceInfo { ssrc: info.ssrc },
        }),
        (
            fbs::rtc::producer_types::TraceEventType::Sr,
            Some(fbs::rtc::ProducerTraceInfo::ProducerSrTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::Sr {
            timestamp,
            direction,
            info: ProducerSrTraceInfo {
                ssrc: info.ssrc,
                ntp_sec: info.ntp_sec,
                ntp_frac: info.ntp_frac,
                rtp_ts: info.rtp_ts,
                packet_count: info.packet_count,
                octet_count: info.octet_count,
            },
        }),
        (event_type, _) => Err(format!("wrong info in Producer {event_type:?} trace event").into()),
    }
}

// Consumer.

pub(crate) fn consumer_layers_from_fbs(layers: &fbs::rtc::ConsumerLayers) -> ConsumerLayers {
    ConsumerLayers {
        spatial_layer: layers.spatial_layer,
        temporal_layer: layers.temporal_layer,
    }
}

pub(crate) fn consumer_layers_to_fbs(layers: ConsumerLayers) -> fbs::rtc::ConsumerLayers {
    fbs::rtc::ConsumerLayers {
        spatial_layer: layers.spatial_layer,
        temporal_layer: layers.temporal_layer,
    }
}

pub(crate) fn consumer_score_from_fbs(score: &fbs::rtc::ConsumerScore) -> ConsumerScore {
    ConsumerScore {
        score: score.score,
        producer_score: score.producer_score,
        producer_scores: score.producer_scores.clone(),
    }
}

pub(crate) fn consumer_trace_event_type_to_fbs(
    event_type: ConsumerTraceEventType,
) -> fbs::rtc::consumer_types::TraceEventType {
    match event_type {
        ConsumerTraceEventType::KeyFrame => fbs::rtc::consumer_types::TraceEventType::Keyframe,
        ConsumerTraceEventType::Fir => fbs::rtc::consumer_types::TraceEventType::Fir,
        ConsumerTraceEventType::Nack => fbs::rtc::consumer_types::TraceEventType::Nack,
        ConsumerTraceEventType::Pli => fbs::rtc::consumer_types::TraceEventType::Pli,
        ConsumerTraceEventType::Rtp => fbs::rtc::consumer_types::TraceEventType::Rtp,
    }
}

pub(crate) fn consumer_trace_event_data_from_fbs(
    trace: &fbs::rtc::ConsumerTraceNotification,
) -> Result<ConsumerTraceEventData, Box<dyn Error + Send + Sync>> {
    let timestamp = trace.timestamp;
    let direction = match trace.direction {
        fbs::rtc::consumer_types::TraceDirection::DirectionIn => ConsumerTraceEventDirection::In,
        fbs::rtc::consumer_types::TraceDirection::DirectionOut => ConsumerTraceEventDirection::Out,
    };

    match (trace.type_, &trace.info) {
        (
            fbs::rtc::consumer_types::TraceEventType::Rtp,
            Some(fbs::rtc::ConsumerTraceInfo::ConsumerRtpTraceInfo(info)),
        ) => Ok(ConsumerTraceEventData::Rtp {
            timestamp,
            direction,
            info: ConsumerRtpTraceInfo {
                rtp_packet: rtp_packet_dump_from_fbs(&info.rtp_packet),
                is_rtx: info.is_rtx,
            },
        }),
        (
            fbs::rtc::consumer_types::TraceEventType::Keyframe,
            Some(fbs::rtc::ConsumerTraceInfo::ConsumerKeyFrameTraceInfo(info)),
        ) => Ok(ConsumerTraceEventData::KeyFrame {
            timestamp,
            direction,
            info: ConsumerKeyFrameTraceInfo {
                rtp_packet: rtp_packet_dump_from_fbs(&info.rtp_packet),
                is_rtx: info.is_rtx,
            },
        }),
        (fbs::rtc::consumer_types::TraceEventType::Nack, _) => Ok(ConsumerTraceEventData::Nack {
            timestamp,
            direction,
        }),
        (
            fbs::rtc::consumer_types::TraceEventType::Pli,
            Some(fbs::rtc::ConsumerTraceInfo::ConsumerPliTraceInfo(info)),
        ) => Ok(ConsumerTraceEventData::Pli {
            timestamp,
            direction,
            info: ConsumerPliTraceInfo { ssrc: info.ssrc },
        }),
        (
            fbs::rtc::consumer_types::TraceEventType::Fir,
            Some(fbs::rtc::ConsumerTraceInfo::ConsumerFirTraceInfo(info)),
        ) => Ok(ConsumerTraceEventData::Fir {
            timestamp,
            direction,
            info: ConsumerFirTraceInfo { ssrc: info.ssrc },
        }),
        (event_type, _) => Err(format!("wrong info in Consumer {event_type:?} trace event").into()),
    }
}

// DataProducer.

pub(crate) fn data_producer_type_to_fbs(
    r#type: DataProducerType,
) -> fbs::rtc::data_producer_types::Type {
    match r#type {
        DataProducerType::Sctp => fbs::rtc::data_producer_types::Type::Sctp,
        DataProducerType::Direct => fbs::rtc::data_producer_types::Type::Direct,
    }
}

// DataConsumer.

pub(crate) fn data_consumer_type_to_fbs(
    r#type: DataConsumerType,
) -> fbs::rtc::data_consumer_types::Type {
    match r#type {
        DataConsumerType::Sctp => fbs::rtc::data_consumer_types::Type::Sctp,
        DataConsumerType::Direct => fbs::rtc::data_consumer_types::Type::Direct,
    }
}
