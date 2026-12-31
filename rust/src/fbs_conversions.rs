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
    parameters: fbs::rtc::ice::types::IceParametersRef<'_>,
) -> Result<IceParameters, Box<dyn Error + Send + Sync>> {
    Ok(IceParameters {
        username_fragment: parameters.username_fragment()?.to_string(),
        password: parameters.password()?.to_string(),
        ice_lite: parameters.ice_lite()?,
    })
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
) -> impl planus::WriteAs<planus::Offset<fbs::rtc::dtls::types::DtlsParameters>> + '_ {
    fbs::rtc::dtls::types::DtlsParameters::builder()
        .fingerprints(vector_to_fbs(
            parameters.fingerprints.iter(),
            |fingerprint| {
                fbs::rtc::dtls::types::DtlsFingerprint::builder()
                    .algorithm(dtls_fingerprint_algorithm_to_fbs(fingerprint.algorithm))
                    .value(fingerprint.value.as_str())
            },
        ))
        .role(match parameters.role {
            Some(role) => dtls_role_to_fbs(role),
            None => fbs::rtc::dtls::types::DtlsRole::Auto,
        })
}

// RTP.

pub(crate) fn media_kind_to_fbs(kind: MediaKind) -> fbs::rtc::rtp::types::MediaKind {
    match kind {
        MediaKind::Audio => fbs::rtc::rtp::types::MediaKind::Audio,
        MediaKind::Video => fbs::rtc::rtp::types::MediaKind::Video,
    }
}

pub(crate) fn rtp_packet_dump_from_fbs(
    dump: fbs::rtc::rtp::PacketDumpRef<'_>,
) -> Result<RtpPacketDump, Box<dyn Error + Send + Sync>> {
    Ok(RtpPacketDump {
        payload_type: dump.payload_type()?,
        sequence_number: dump.sequence_number()?,
        timestamp: dump.timestamp()?,
        marker: dump.marker()?,
        ssrc: dump.ssrc()?,
        size: dump.size()?,
        payload_size: dump.payload_size()?,
        mid: dump.mid()?.map(ToString::to_string),
        rid: dump.rid()?.map(ToString::to_string),
        rrid: dump.rrid()?.map(ToString::to_string),
        wide_sequence_number: dump.wide_sequence_number()?,
        is_key_frame: dump.is_key_frame()?,
        spatial_layer: dump.spatial_layer()?,
        temporal_layer: dump.temporal_layer()?,
    })
}

pub(crate) fn rtp_parameters_entries_to_fbs(
    parameters: &RtpCodecParametersParameters,
) -> impl planus::WriteAs<
    planus::Offset<[planus::Offset<fbs::rtc::rtp::types::KeyValueParametersEntry>]>,
> + planus::WriteAsOptional<
    planus::Offset<[planus::Offset<fbs::rtc::rtp::types::KeyValueParametersEntry>]>,
> + '_ {
    vector_to_fbs(parameters.iter(), |(key, value)| {
        fbs::rtc::rtp::types::KeyValueParametersEntry::builder()
            .key(key.as_ref())
            .value(RtpParametersEntryValueFbs(value))
    })
}

/// Writes the `KeyValueParametersValue` union of a parameters entry. The planus builder of each
/// variant has its own type, so a single expression cannot pick the variant at runtime.
struct RtpParametersEntryValueFbs<'a>(&'a RtpCodecParametersParametersValue);

impl planus::WriteAsUnion<fbs::rtc::rtp::types::KeyValueParametersValue>
    for RtpParametersEntryValueFbs<'_>
{
    fn prepare(
        &self,
        builder: &mut planus::Builder,
    ) -> planus::UnionOffset<fbs::rtc::rtp::types::KeyValueParametersValue> {
        match self.0 {
            RtpCodecParametersParametersValue::String(string) => {
                fbs::rtc::rtp::types::KeyValueParametersValue::builder()
                    .key_value_parameters_string(
                        fbs::rtc::rtp::types::KeyValueParametersString::builder()
                            .value(string.as_ref()),
                    )
                    .finish(builder)
            }
            RtpCodecParametersParametersValue::Number(number) => {
                fbs::rtc::rtp::types::KeyValueParametersValue::builder()
                    .key_value_parameters_integer(
                        fbs::rtc::rtp::types::KeyValueParametersInteger::builder()
                            .value(*number as i32),
                    )
                    .finish(builder)
            }
            RtpCodecParametersParametersValue::Double(double) => {
                fbs::rtc::rtp::types::KeyValueParametersValue::builder()
                    .key_value_parameters_double(
                        fbs::rtc::rtp::types::KeyValueParametersDouble::builder().value(*double),
                    )
                    .finish(builder)
            }
        }
    }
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
) -> impl planus::WriteAs<
    planus::Offset<[planus::Offset<fbs::rtc::rtp::types::RtpEncodingParameters>]>,
> + '_ {
    vector_to_fbs(encodings.iter(), |encoding| {
        fbs::rtc::rtp::types::RtpEncodingParameters::builder()
            .ssrc(encoding.ssrc)
            .rid(encoding.rid.as_deref())
            .codec_payload_type(encoding.codec_payload_type)
            .rtx(
                encoding
                    .rtx
                    .map(|rtx| fbs::rtc::rtp::types::RtpRtxParameters::builder().ssrc(rtx.ssrc)),
            )
            .dtx(encoding.dtx.unwrap_or_default())
            .scalability_mode(encoding.scalability_mode.as_deref())
            .max_bitrate(encoding.max_bitrate)
    })
}

pub(crate) fn rtp_parameters_to_fbs(
    rtp_parameters: &RtpParameters,
) -> impl planus::WriteAs<planus::Offset<fbs::rtc::rtp::types::RtpParameters>> + '_ {
    fbs::rtc::rtp::types::RtpParameters::builder()
        .mid(rtp_parameters.mid.as_deref())
        .codecs(vector_to_fbs(rtp_parameters.codecs.iter(), |codec| {
            fbs::rtc::rtp::types::RtpCodecParameters::builder()
                .mime_type(codec.mime_type().as_str())
                .payload_type(codec.payload_type())
                .clock_rate(codec.clock_rate().get())
                .channels(match codec {
                    RtpCodecParameters::Audio { channels, .. } => Some(channels.get()),
                    RtpCodecParameters::Video { .. } => None,
                })
                .parameters(rtp_parameters_entries_to_fbs(codec.parameters()))
                .rtcp_feedback(vector_to_fbs(
                    codec.rtcp_feedback().iter(),
                    |rtcp_feedback| {
                        let (r#type, parameter) = rtcp_feedback.as_type_parameter();

                        fbs::rtc::rtp::types::RtcpFeedback::builder()
                            .type_(r#type)
                            .parameter(parameter)
                    },
                ))
        }))
        .header_extensions(vector_to_fbs(
            rtp_parameters.header_extensions.iter(),
            |header_extension| {
                fbs::rtc::rtp::types::RtpHeaderExtensionParameters::builder()
                    .uri(rtp_header_extension_uri_to_fbs(header_extension.uri))
                    .id(header_extension.id)
                    .encrypt(header_extension.encrypt.unwrap_or_default())
                    .parameters(rtp_parameters_entries_to_fbs(&header_extension.parameters))
            },
        ))
        .encodings(rtp_encoding_parameters_to_fbs(&rtp_parameters.encodings))
        .rtcp(
            fbs::rtc::rtp::types::RtcpParameters::builder()
                .cname(rtp_parameters.rtcp.cname.as_deref())
                .reduced_size(rtp_parameters.rtcp.reduced_size.unwrap_or(true)),
        )
        .msid(rtp_parameters.msid.as_deref())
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
    parameters: fbs::rtc::srtp::types::SrtpParametersRef<'_>,
) -> Result<SrtpParameters, Box<dyn Error + Send + Sync>> {
    Ok(SrtpParameters {
        crypto_suite: srtp_crypto_suite_from_fbs(parameters.crypto_suite()?),
        key_base64: parameters.key_base64()?.to_string(),
    })
}

pub(crate) fn srtp_parameters_to_fbs(
    parameters: &SrtpParameters,
) -> impl planus::WriteAs<planus::Offset<fbs::rtc::srtp::types::SrtpParameters>>
       + planus::WriteAsOptional<planus::Offset<fbs::rtc::srtp::types::SrtpParameters>>
       + '_ {
    fbs::rtc::srtp::types::SrtpParameters::builder()
        .crypto_suite(srtp_crypto_suite_to_fbs(parameters.crypto_suite))
        .key_base64(parameters.key_base64.as_str())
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
    capabilities: fbs::rtc::sctp::types::SctpNegotiatedCapabilitiesRef<'_>,
) -> Result<SctpNegotiatedCapabilities, Box<dyn Error + Send + Sync>> {
    Ok(SctpNegotiatedCapabilities {
        negotiated_max_outbound_streams: capabilities.negotiated_max_outbound_streams()?,
        negotiated_max_inbound_streams: capabilities.negotiated_max_inbound_streams()?,
    })
}

pub(crate) fn sctp_stream_parameters_to_fbs(
    parameters: &SctpStreamParameters,
) -> impl planus::WriteAs<planus::Offset<fbs::rtc::sctp::types::SctpStreamParameters>>
       + planus::WriteAsOptional<planus::Offset<fbs::rtc::sctp::types::SctpStreamParameters>> {
    fbs::rtc::sctp::types::SctpStreamParameters::builder()
        .stream_id(parameters.stream_id)
        .ordered(Some(parameters.ordered))
        .max_packet_life_time(parameters.max_packet_life_time)
        .max_retransmits(parameters.max_retransmits)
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
) -> impl planus::WriteAs<
    planus::Offset<fbs::rtc::transport_types::ListenInfo>,
    Prepared = planus::Offset<fbs::rtc::transport_types::ListenInfo>,
> + planus::WriteAsOptional<planus::Offset<fbs::rtc::transport_types::ListenInfo>>
       + '_ {
    TransportListenInfoFbs(listen_info)
}

/// Writes a `ListenInfo` leaving out a `tcp_validation_timeout_ms` that the user did not set, so
/// that the worker takes its FBS default. The planus builder of the table cannot do it in a single
/// expression, since leaving a field out gives the builder another type.
struct TransportListenInfoFbs<'a>(&'a TransportListenInfo);

impl planus::WriteAsOptional<planus::Offset<fbs::rtc::transport_types::ListenInfo>>
    for TransportListenInfoFbs<'_>
{
    type Prepared = planus::Offset<fbs::rtc::transport_types::ListenInfo>;

    fn prepare(&self, builder: &mut planus::Builder) -> Option<Self::Prepared> {
        Some(planus::WriteAs::prepare(self, builder))
    }
}

impl planus::WriteAs<planus::Offset<fbs::rtc::transport_types::ListenInfo>>
    for TransportListenInfoFbs<'_>
{
    type Prepared = planus::Offset<fbs::rtc::transport_types::ListenInfo>;

    fn prepare(&self, builder: &mut planus::Builder) -> Self::Prepared {
        let listen_info = self.0;
        let listen_info_builder = fbs::rtc::transport_types::ListenInfo::builder()
            .protocol(transport_protocol_to_fbs(listen_info.protocol))
            .ip(listen_info.ip.to_string())
            .announced_address(listen_info.announced_address.as_deref())
            .expose_internal_ip(listen_info.expose_internal_ip.unwrap_or_default())
            .port(listen_info.port.unwrap_or(0))
            .port_range(transport_port_range_to_fbs(listen_info.port_range.as_ref()))
            .flags(transport_socket_flags_to_fbs(listen_info.flags))
            .send_buffer_size(listen_info.send_buffer_size.unwrap_or(0))
            .recv_buffer_size(listen_info.recv_buffer_size.unwrap_or(0));

        match listen_info.tcp_validation_timeout_ms {
            Some(tcp_validation_timeout_ms) => listen_info_builder
                .tcp_validation_timeout_ms(tcp_validation_timeout_ms)
                .finish(builder),
            None => listen_info_builder
                .tcp_validation_timeout_ms_as_default()
                .finish(builder),
        }
    }
}

pub(crate) fn transport_tuple_from_fbs(
    tuple: fbs::rtc::TransportTupleRef<'_>,
) -> Result<TransportTuple, Box<dyn Error + Send + Sync>> {
    let local_address = tuple.local_address()?.to_string();
    let local_port = tuple.local_port()?;
    let protocol = transport_protocol_from_fbs(tuple.protocol()?);

    Ok(match (tuple.remote_ip()?, tuple.remote_port()?) {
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
    trace: fbs::rtc::TransportTraceNotificationRef<'_>,
) -> Result<TransportTraceEventData, Box<dyn Error + Send + Sync>> {
    let direction = match trace.direction()? {
        fbs::rtc::transport_types::TraceDirection::DirectionIn => TransportTraceEventDirection::In,
        fbs::rtc::transport_types::TraceDirection::DirectionOut => {
            TransportTraceEventDirection::Out
        }
    };

    match trace.type_()? {
        fbs::rtc::transport_types::TraceEventType::Bwe => {
            let Some(fbs::rtc::TransportTraceInfoRef::TransportBweTraceInfo(info)) =
                trace.info()?
            else {
                return Err("wrong info in BWE trace event".into());
            };

            Ok(TransportTraceEventData::Bwe {
                timestamp: trace.timestamp()?,
                direction,
                info: TransportBweTraceInfo {
                    desired_bitrate: info.desired_bitrate()?,
                    min_bitrate: info.min_bitrate()?,
                    max_bitrate: info.max_bitrate()?,
                    available_bitrate: info.available_bitrate()?,
                },
            })
        }
        fbs::rtc::transport_types::TraceEventType::Probation => {
            let Some(fbs::rtc::TransportTraceInfoRef::TransportProbationTraceInfo(info)) =
                trace.info()?
            else {
                return Err("wrong info in probation trace event".into());
            };

            Ok(TransportTraceEventData::Probation {
                timestamp: trace.timestamp()?,
                direction,
                info: rtp_packet_dump_from_fbs(info.rtp_packet()?)?,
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
) -> impl planus::WriteAs<planus::Offset<fbs::rtc::ProducerRtpMapping>> + '_ {
    fbs::rtc::ProducerRtpMapping::builder()
        .codecs(vector_to_fbs(rtp_mapping.codecs.iter(), |codec| {
            fbs::rtc::ProducerRtpCodecMapping::builder()
                .payload_type(codec.payload_type)
                .mapped_payload_type(codec.mapped_payload_type)
        }))
        .encodings(vector_to_fbs(rtp_mapping.encodings.iter(), |encoding| {
            fbs::rtc::ProducerRtpEncodingMapping::builder()
                .rid(encoding.rid.as_deref())
                .ssrc(encoding.ssrc)
                .mapped_ssrc(encoding.mapped_ssrc)
        }))
}

pub(crate) fn producer_score_from_fbs(
    score: fbs::rtc::ProducerScoreRef<'_>,
) -> Result<ProducerScore, Box<dyn Error + Send + Sync>> {
    Ok(ProducerScore {
        encoding_idx: score.encoding_idx()?,
        ssrc: score.ssrc()?,
        rid: score.rid()?.map(|rid| rid.to_string()),
        score: score.score()?,
    })
}

pub(crate) fn producer_video_orientation_from_fbs(
    notification: fbs::rtc::ProducerVideoOrientationChangeNotificationRef<'_>,
) -> Result<ProducerVideoOrientation, Box<dyn Error + Send + Sync>> {
    Ok(ProducerVideoOrientation {
        camera: notification.camera()?,
        flip: notification.flip()?,
        rotation: match notification.rotation()? {
            90 => Rotation::Clockwise,
            180 => Rotation::Rotate180,
            270 => Rotation::CounterClockwise,
            _ => Rotation::None,
        },
    })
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
    trace: fbs::rtc::ProducerTraceNotificationRef<'_>,
) -> Result<ProducerTraceEventData, Box<dyn Error + Send + Sync>> {
    let timestamp = trace.timestamp()?;
    let direction = match trace.direction()? {
        fbs::rtc::producer_types::TraceDirection::DirectionIn => ProducerTraceEventDirection::In,
        fbs::rtc::producer_types::TraceDirection::DirectionOut => ProducerTraceEventDirection::Out,
    };
    let info = trace.info()?;

    match (trace.type_()?, info) {
        (
            fbs::rtc::producer_types::TraceEventType::Rtp,
            Some(fbs::rtc::ProducerTraceInfoRef::ProducerRtpTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::Rtp {
            timestamp,
            direction,
            info: ProducerRtpTraceInfo {
                rtp_packet: rtp_packet_dump_from_fbs(info.rtp_packet()?)?,
                is_rtx: info.is_rtx()?,
            },
        }),
        (
            fbs::rtc::producer_types::TraceEventType::Keyframe,
            Some(fbs::rtc::ProducerTraceInfoRef::ProducerKeyFrameTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::KeyFrame {
            timestamp,
            direction,
            info: ProducerKeyFrameTraceInfo {
                rtp_packet: rtp_packet_dump_from_fbs(info.rtp_packet()?)?,
                is_rtx: info.is_rtx()?,
            },
        }),
        (fbs::rtc::producer_types::TraceEventType::Nack, _) => Ok(ProducerTraceEventData::Nack {
            timestamp,
            direction,
        }),
        (
            fbs::rtc::producer_types::TraceEventType::Pli,
            Some(fbs::rtc::ProducerTraceInfoRef::ProducerPliTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::Pli {
            timestamp,
            direction,
            info: ProducerPliTraceInfo { ssrc: info.ssrc()? },
        }),
        (
            fbs::rtc::producer_types::TraceEventType::Fir,
            Some(fbs::rtc::ProducerTraceInfoRef::ProducerFirTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::Fir {
            timestamp,
            direction,
            info: ProducerFirTraceInfo { ssrc: info.ssrc()? },
        }),
        (
            fbs::rtc::producer_types::TraceEventType::Sr,
            Some(fbs::rtc::ProducerTraceInfoRef::ProducerSrTraceInfo(info)),
        ) => Ok(ProducerTraceEventData::Sr {
            timestamp,
            direction,
            info: ProducerSrTraceInfo {
                ssrc: info.ssrc()?,
                ntp_sec: info.ntp_sec()?,
                ntp_frac: info.ntp_frac()?,
                rtp_ts: info.rtp_ts()?,
                packet_count: info.packet_count()?,
                octet_count: info.octet_count()?,
            },
        }),
        (event_type, _) => Err(format!("wrong info in Producer {event_type:?} trace event").into()),
    }
}

// Consumer.

pub(crate) fn consumer_layers_from_fbs(
    layers: fbs::rtc::ConsumerLayersRef<'_>,
) -> Result<ConsumerLayers, Box<dyn Error + Send + Sync>> {
    Ok(ConsumerLayers {
        spatial_layer: layers.spatial_layer()?,
        temporal_layer: layers.temporal_layer()?,
    })
}

pub(crate) fn consumer_layers_to_fbs(
    layers: ConsumerLayers,
) -> impl planus::WriteAs<planus::Offset<fbs::rtc::ConsumerLayers>>
       + planus::WriteAsOptional<planus::Offset<fbs::rtc::ConsumerLayers>> {
    fbs::rtc::ConsumerLayers::builder()
        .spatial_layer(layers.spatial_layer)
        .temporal_layer(layers.temporal_layer)
}

pub(crate) fn consumer_score_from_fbs(
    score: fbs::rtc::ConsumerScoreRef<'_>,
) -> Result<ConsumerScore, Box<dyn Error + Send + Sync>> {
    Ok(ConsumerScore {
        score: score.score()?,
        producer_score: score.producer_score()?,
        producer_scores: score.producer_scores()?.to_vec(),
    })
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
    trace: fbs::rtc::ConsumerTraceNotificationRef<'_>,
) -> Result<ConsumerTraceEventData, Box<dyn Error + Send + Sync>> {
    let timestamp = trace.timestamp()?;
    let direction = match trace.direction()? {
        fbs::rtc::consumer_types::TraceDirection::DirectionIn => ConsumerTraceEventDirection::In,
        fbs::rtc::consumer_types::TraceDirection::DirectionOut => ConsumerTraceEventDirection::Out,
    };
    let info = trace.info()?;

    match (trace.type_()?, info) {
        (
            fbs::rtc::consumer_types::TraceEventType::Rtp,
            Some(fbs::rtc::ConsumerTraceInfoRef::ConsumerRtpTraceInfo(info)),
        ) => Ok(ConsumerTraceEventData::Rtp {
            timestamp,
            direction,
            info: ConsumerRtpTraceInfo {
                rtp_packet: rtp_packet_dump_from_fbs(info.rtp_packet()?)?,
                is_rtx: info.is_rtx()?,
            },
        }),
        (
            fbs::rtc::consumer_types::TraceEventType::Keyframe,
            Some(fbs::rtc::ConsumerTraceInfoRef::ConsumerKeyFrameTraceInfo(info)),
        ) => Ok(ConsumerTraceEventData::KeyFrame {
            timestamp,
            direction,
            info: ConsumerKeyFrameTraceInfo {
                rtp_packet: rtp_packet_dump_from_fbs(info.rtp_packet()?)?,
                is_rtx: info.is_rtx()?,
            },
        }),
        (fbs::rtc::consumer_types::TraceEventType::Nack, _) => Ok(ConsumerTraceEventData::Nack {
            timestamp,
            direction,
        }),
        (
            fbs::rtc::consumer_types::TraceEventType::Pli,
            Some(fbs::rtc::ConsumerTraceInfoRef::ConsumerPliTraceInfo(info)),
        ) => Ok(ConsumerTraceEventData::Pli {
            timestamp,
            direction,
            info: ConsumerPliTraceInfo { ssrc: info.ssrc()? },
        }),
        (
            fbs::rtc::consumer_types::TraceEventType::Fir,
            Some(fbs::rtc::ConsumerTraceInfoRef::ConsumerFirTraceInfo(info)),
        ) => Ok(ConsumerTraceEventData::Fir {
            timestamp,
            direction,
            info: ConsumerFirTraceInfo { ssrc: info.ssrc()? },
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

/// Write a vector of tables, each item converted by `item_to_fbs()` into anything that writes the
/// table, usually its planus builder. A vector given to a planus builder only takes items that are
/// owned tables or offsets, so each item is written first and the vector is made of their offsets.
/// `items` is an iterator over borrowed items, such as `slice.iter()`, cloned to walk them when the
/// vector is written.
pub(crate) fn vector_to_fbs<T, Items, W, F>(
    items: Items,
    item_to_fbs: F,
) -> impl planus::WriteAs<planus::Offset<[planus::Offset<T>]>>
       + planus::WriteAsOptional<planus::Offset<[planus::Offset<T>]>>
where
    Items: Iterator + Clone,
    W: planus::WriteAs<planus::Offset<T>, Prepared = planus::Offset<T>>,
    F: Fn(Items::Item) -> W,
{
    VectorToFbs { items, item_to_fbs }
}

struct VectorToFbs<Items, F> {
    items: Items,
    item_to_fbs: F,
}

impl<T, Items, W, F> planus::WriteAs<planus::Offset<[planus::Offset<T>]>> for VectorToFbs<Items, F>
where
    Items: Iterator + Clone,
    W: planus::WriteAs<planus::Offset<T>, Prepared = planus::Offset<T>>,
    F: Fn(Items::Item) -> W,
{
    type Prepared = planus::Offset<[planus::Offset<T>]>;

    fn prepare(&self, builder: &mut planus::Builder) -> Self::Prepared {
        let offsets = self
            .items
            .clone()
            .map(|item| planus::WriteAs::prepare(&(self.item_to_fbs)(item), builder))
            .collect::<Vec<_>>();

        planus::WriteAs::prepare(&offsets, builder)
    }
}

impl<T, Items, W, F> planus::WriteAsOptional<planus::Offset<[planus::Offset<T>]>>
    for VectorToFbs<Items, F>
where
    Items: Iterator + Clone,
    W: planus::WriteAs<planus::Offset<T>, Prepared = planus::Offset<T>>,
    F: Fn(Items::Item) -> W,
{
    type Prepared = planus::Offset<[planus::Offset<T>]>;

    fn prepare(&self, builder: &mut planus::Builder) -> Option<Self::Prepared> {
        Some(planus::WriteAs::prepare(self, builder))
    }
}
