//! Conversions of what the user gives into what the worker takes, in those cases in which they are
//! not the same type.

use mediasoup_worker::protocol::{self, KeyValueParameters, ListenInfo, PortRange, SocketFlags};
use mediasoup_worker::types::{
    RtpCodecParameters, RtpParameters, SctpStreamParameters, TransportListenInfo,
};

pub(crate) fn rtp_parameters(rtp_parameters: &RtpParameters) -> protocol::RtpParameters {
    protocol::RtpParameters {
        mid: rtp_parameters.mid.clone(),
        codecs: rtp_parameters
            .codecs
            .iter()
            .map(rtp_codec_parameters)
            .collect(),
        header_extensions: rtp_parameters.header_extensions.clone(),
        encodings: rtp_parameters.encodings.clone(),
        rtcp: rtp_parameters.rtcp.clone(),
        msid: rtp_parameters.msid.clone(),
    }
}

fn rtp_codec_parameters(codec: &RtpCodecParameters) -> protocol::RtpCodecParameters {
    protocol::RtpCodecParameters {
        mime_type: codec.mime_type().as_str().to_string(),
        payload_type: codec.payload_type(),
        clock_rate: codec.clock_rate().get(),
        channels: match codec {
            RtpCodecParameters::Audio { channels, .. } => Some(channels.get()),
            RtpCodecParameters::Video { .. } => None,
        },
        parameters: KeyValueParameters(
            codec
                .parameters()
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
        ),
        rtcp_feedback: codec
            .rtcp_feedback()
            .iter()
            .map(|rtcp_feedback| {
                let (r#type, parameter) = rtcp_feedback.as_type_parameter();

                protocol::RtcpFeedback {
                    r#type: r#type.to_string(),
                    parameter: Some(parameter.to_string()),
                }
            })
            .collect(),
    }
}

pub(crate) fn sctp_stream_parameters(
    parameters: SctpStreamParameters,
) -> protocol::SctpStreamParameters {
    protocol::SctpStreamParameters {
        stream_id: parameters.stream_id,
        ordered: Some(parameters.ordered),
        max_packet_life_time: parameters.max_packet_life_time,
        max_retransmits: parameters.max_retransmits,
    }
}

pub(crate) fn listen_info(listen_info: &TransportListenInfo) -> ListenInfo {
    let flags = listen_info.flags.unwrap_or_default();

    ListenInfo {
        protocol: listen_info.protocol,
        ip: listen_info.ip.to_string(),
        announced_address: listen_info.announced_address.clone(),
        expose_internal_ip: listen_info.expose_internal_ip.unwrap_or_default(),
        port: listen_info.port.unwrap_or_default(),
        port_range: listen_info
            .port_range
            .as_ref()
            .map(|port_range| PortRange {
                min: *port_range.start(),
                max: *port_range.end(),
            })
            .unwrap_or_default(),
        flags: SocketFlags {
            ipv6_only: flags.ipv6_only.unwrap_or_default(),
            udp_reuse_port: flags.udp_reuse_port.unwrap_or_default(),
        },
        send_buffer_size: listen_info.send_buffer_size.unwrap_or_default(),
        recv_buffer_size: listen_info.recv_buffer_size.unwrap_or_default(),
        tcp_validation_timeout_ms: listen_info
            .tcp_validation_timeout_ms
            .unwrap_or_else(ListenInfo::default_tcp_validation_timeout_ms),
    }
}
