//! Dumps and statistics.

use super::*;
use crate::fbs::rtc::rtp::types::{
    KeyValueParametersEntry, KeyValueParametersInteger, KeyValueParametersValue, RtcpParameters,
};
use mediasoup_types as types;

impl Tester {
    fn consumer_dump(&mut self) -> types::ConsumerDump {
        self.request("consumer", Body::ConsumerDump(Box::default()))
            .unwrap();

        match self.responses.borrow_mut().pop() {
            Some(ResponseData::ConsumerDump(dump)) => *dump,
            response => panic!("not a dump: {response:?}"),
        }
    }
}

/// Parameters that are told as they were given, since they have no defaults to be filled.
fn full_parameters(payload_type: u8, encodings: Vec<RtpEncodingParameters>) -> RtpParameters {
    let mut codecs = codecs("video/VP9", payload_type, payload_type + 1);

    codecs[0].parameters = Some(vec![KeyValueParametersEntry {
        key: "profile-id".to_owned(),
        value: KeyValueParametersValue::KeyValueParametersInteger(Box::new(
            KeyValueParametersInteger { value: 2 },
        )),
    }]);
    codecs[1].rtcp_feedback = Some(Vec::new());

    let mut header_extensions = header_extensions([(Uri::Mid, 1), (Uri::AbsSendTime, 4)]);

    header_extensions[0].encrypt = true;

    for extension in &mut header_extensions {
        extension.parameters = Some(Vec::new());
    }

    RtpParameters {
        mid: Some("m".to_owned()),
        codecs,
        header_extensions,
        encodings,
        rtcp: Box::new(RtcpParameters {
            cname: Some("name".to_owned()),
            reduced_size: false,
        }),
        msid: Some("a b".to_owned()),
    }
}

/// How [`full_parameters()`] are dumped.
fn dumped_parameters(
    payload_type: u8,
    encodings: Vec<types::RtpEncodingParameters>,
) -> types::RtpParametersDump {
    let codec = |mime_type, payload_type, (key, value): (&'static str, u8)| {
        let mut parameters = types::RtpCodecParametersParameters::default();

        parameters.insert(key, value);

        types::RtpCodecParametersDump {
            mime_type: types::MimeType::Video(mime_type),
            payload_type,
            clock_rate: 90_000,
            channels: None,
            parameters,
            rtcp_feedback: vec![],
        }
    };
    let feedback = |r#type: &str, parameter: Option<&str>| types::RtcpFeedbackDump {
        r#type: r#type.to_owned(),
        parameter: parameter.map(str::to_owned),
    };
    let mut media = codec(types::MimeTypeVideo::Vp9, payload_type, ("profile-id", 2));

    media.rtcp_feedback = vec![
        feedback("nack", None),
        feedback("nack", Some("pli")),
        feedback("ccm", Some("fir")),
    ];

    types::RtpParametersDump {
        mid: Some("m".to_owned()),
        codecs: vec![
            media,
            codec(
                types::MimeTypeVideo::Rtx,
                payload_type + 1,
                ("apt", payload_type),
            ),
        ],
        header_extensions: vec![
            dumped_extension(types::RtpHeaderExtensionUri::Mid, 1, true),
            dumped_extension(types::RtpHeaderExtensionUri::AbsSendTime, 4, false),
        ],
        encodings,
        rtcp: types::RtcpParameters {
            cname: Some("name".to_owned()),
            reduced_size: Some(false),
        },
        msid: Some("a b".to_owned()),
    }
}

fn dumped_extension(
    uri: types::RtpHeaderExtensionUri,
    id: u8,
    encrypt: bool,
) -> types::RtpHeaderExtensionParametersDump {
    types::RtpHeaderExtensionParametersDump {
        uri,
        id,
        encrypt,
        parameters: types::RtpCodecParametersParameters::default(),
    }
}

/// Encoding that also has RTX.
fn dumped_encoding(ssrc: u32, scalability_mode: &str) -> types::RtpEncodingParameters {
    types::RtpEncodingParameters {
        ssrc: Some(ssrc),
        rid: None,
        codec_payload_type: Some(MAPPED_PAYLOAD_TYPE),
        rtx: Some(types::RtpEncodingParametersRtx { ssrc: ssrc + 1 }),
        dtx: Some(false),
        scalability_mode: Some(scalability_mode.to_owned()),
        max_bitrate: None,
    }
}

#[test]
fn dumps() {
    let encodings: Vec<_> = ["r0", "r1"]
        .into_iter()
        .map(|rid| RtpEncodingParameters {
            ssrc: None,
            rid: Some(rid.to_owned()),
            codec_payload_type: Some(PAYLOAD_TYPE),
            rtx: None,
            dtx: true,
            scalability_mode: Some("L1T3".to_owned()),
            max_bitrate: Some(1_000_000),
        })
        .collect();
    let mut tester = Tester::new();
    let mut request = produce_request("video/VP9", encodings.clone());

    *request.rtp_parameters = full_parameters(PAYLOAD_TYPE, encodings);
    request
        .rtp_parameters
        .header_extensions
        .push(RtpHeaderExtensionParameters {
            parameters: Some(Vec::new()),
            ..header_extensions([(Uri::RtpStreamId, received_id(Uri::RtpStreamId))]).remove(0)
        });
    request.paused = true;

    tester.produce(request);
    // The stream is created even while paused.
    tester.receive(&with_extensions(
        packet(5, 1, &vp9(true, 0)),
        &[(Uri::RtpStreamId, b"r1")],
    ));
    tester
        .request(
            "producer",
            Body::ProducerEnableTraceEvent(Box::new(fbs::ProducerEnableTraceEventRequest {
                events: vec![producer_types::TraceEventType::Sr; 2],
            })),
        )
        .unwrap();

    tester
        .request("producer", Body::ProducerDump(Box::default()))
        .unwrap();

    let Some(ResponseData::ProducerDump(mut dump)) = tester.responses.borrow_mut().pop() else {
        panic!("not a dump");
    };

    dump.rtp_mapping
        .codecs
        .sort_by_key(|codec| codec.payload_type);

    let mut rtp_parameters = dumped_parameters(
        PAYLOAD_TYPE,
        ["r0", "r1"]
            .into_iter()
            .map(|rid| types::RtpEncodingParameters {
                ssrc: None,
                rid: Some(rid.to_owned()),
                codec_payload_type: Some(PAYLOAD_TYPE),
                rtx: None,
                dtx: Some(true),
                scalability_mode: Some("L1T3".to_owned()),
                max_bitrate: Some(1_000_000),
            })
            .collect(),
    );

    rtp_parameters.header_extensions.push(dumped_extension(
        types::RtpHeaderExtensionUri::RtpStreamId,
        received_id(Uri::RtpStreamId),
        false,
    ));
    assert_eq!(dump.id, "producer");
    assert_eq!(dump.r#type, types::ProducerType::Simulcast);
    assert_eq!(dump.rtp_parameters, rtp_parameters);
    assert_eq!(
        dump.rtp_mapping,
        types::RtpCodecsEncodingsMapping {
            codecs: [
                (PAYLOAD_TYPE, MAPPED_PAYLOAD_TYPE),
                (RTX_PAYLOAD_TYPE, MAPPED_RTX_PAYLOAD_TYPE),
            ]
            .into_iter()
            .map(
                |(payload_type, mapped_payload_type)| types::RtpCodecsEncodingsMappingCodec {
                    payload_type,
                    mapped_payload_type,
                }
            )
            .collect(),
            encodings: ["r0", "r1"]
                .into_iter()
                .zip(mapped_ssrcs(2))
                .map(
                    |(rid, mapped_ssrc)| types::RtpCodecsEncodingsMappingEncoding {
                        ssrc: None,
                        rid: Some(rid.to_owned()),
                        mapped_ssrc,
                    }
                )
                .collect(),
        }
    );
    assert!(dump.paused);
    assert_eq!(dump.trace_event_types, [types::ProducerTraceEventType::SR]);
    assert_eq!(dump.rtp_streams.len(), 1);
    assert_eq!(
        dump.rtp_streams[0].params,
        types::RtpStreamParams {
            encoding_idx: 1,
            ssrc: 5,
            payload_type: PAYLOAD_TYPE,
            mime_type: types::MimeType::Video(types::MimeTypeVideo::Vp9),
            clock_rate: 90_000,
            rid: Some("r1".to_owned()),
            cname: "name".to_owned(),
            rtx_ssrc: None,
            rtx_payload_type: None,
            use_nack: true,
            use_pli: true,
            use_fir: true,
            use_in_band_fec: false,
            use_dtx: true,
            spatial_layers: 1,
            temporal_layers: 3,
        }
    );

    let mut request = consume_request("video/VP9", 2);

    *request.rtp_parameters = full_parameters(
        MAPPED_PAYLOAD_TYPE,
        vec![RtpEncodingParameters {
            codec_payload_type: Some(MAPPED_PAYLOAD_TYPE),
            scalability_mode: Some("L2T3".to_owned()),
            ..encoding(CONSUMER_SSRC)
        }],
    );

    for encoding in &mut request.consumable_rtp_encodings {
        encoding.codec_payload_type = Some(MAPPED_PAYLOAD_TYPE);
        encoding.scalability_mode = Some("L1T3".to_owned());
    }

    request.paused = true;

    tester.consume(request);

    let dump = tester.consumer_dump();

    assert_eq!(dump.id, "consumer");
    assert_eq!(dump.producer_id, "producer");
    assert_eq!(dump.r#type, types::ConsumerType::Simulcast);
    assert_eq!(
        dump.rtp_parameters,
        dumped_parameters(
            MAPPED_PAYLOAD_TYPE,
            vec![dumped_encoding(CONSUMER_SSRC, "L2T3")]
        )
    );
    assert_eq!(
        dump.consumable_rtp_encodings,
        mapped_ssrcs(2)
            .map(|ssrc| dumped_encoding(ssrc, "L1T3"))
            .collect::<Vec<_>>()
    );
    assert_eq!(dump.supported_codec_payload_types, [MAPPED_PAYLOAD_TYPE]);
    assert!(dump.paused && dump.producer_paused);
    assert_eq!(dump.priority, 1);
    assert_eq!(dump.rtp_streams.len(), 1);
    assert_eq!(
        dump.rtp_streams[0].params.rtx_payload_type,
        Some(MAPPED_RTX_PAYLOAD_TYPE)
    );
    assert_eq!(
        (dump.preferred_spatial_layer, dump.preferred_temporal_layer),
        (1, 2)
    );
    assert_eq!(
        (dump.target_spatial_layer, dump.target_temporal_layer),
        (-1, -1)
    );
    assert_eq!(
        (dump.current_spatial_layer, dump.current_temporal_layer),
        (-1, -1)
    );
}

#[test]
fn consumers_without_layers_are_dumped() {
    // The current layers of the simple ones are always the lowest ones.
    for (type_, current) in [
        (RtpParametersType::Simple, 0),
        (RtpParametersType::Pipe, -1),
    ] {
        let mut tester = Tester::new();
        let mut request = consume_request("video/VP8", 1);

        request.type_ = type_;
        tester.produce(produce_request("video/VP8", encodings(1)));
        tester.consume(request);

        let dump = tester.consumer_dump();

        assert_eq!(dump.r#type, type_.into());
        assert_eq!(
            [
                dump.preferred_spatial_layer,
                dump.target_spatial_layer,
                dump.current_spatial_layer,
                dump.preferred_temporal_layer,
                dump.target_temporal_layer,
                dump.current_temporal_layer,
            ],
            [-1, -1, current, -1, -1, current]
        );
    }
}

#[test]
fn stats() {
    let mut tester = Tester::with_consumer("video/VP8");

    // Without streams there is nothing to tell.
    assert_eq!(tester.stats("producer"), []);

    for seq in [1, 2, 4] {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    tester.receive(&rtx(&packet(SSRC, 3, &vp8(false)), 1));
    // It was already received.
    tester.receive(&rtx(&packet(SSRC, 3, &vp8(false)), 2));
    // It is not known whether the sender restarted.
    tester.receive(&packet(SSRC, 30_000, &vp8(false)));
    tester.receive_rtcp("send", sender_report(SSRC, 5000, 90_000));

    let first = tester.sent_seqs()[0];

    tester.receive_rtcp(
        "recv",
        rtcp::Nack {
            sender_ssrc: 0,
            media_ssrc: CONSUMER_SSRC,
            items: vec![rtcp::NackItem {
                packet_id: first,
                lost_packet_bitmask: 0,
            }],
        },
    );
    tester.receive_rtcp(
        "recv",
        rtcp::Pli {
            sender_ssrc: 0,
            media_ssrc: CONSUMER_SSRC,
        },
    );

    let stats = tester.stats("producer");
    let [Stats::InboundRtp(inbound), Stats::RemoteOutboundRtp(remote_outbound), Stats::Codec(codec)] =
        &stats[..]
    else {
        panic!("{stats:?}");
    };

    assert_eq!(inbound.id, "inbound-rtp-1000");
    assert_eq!(inbound.codec_id, codec.id);
    assert_eq!(inbound.remote_id.as_ref(), Some(&remote_outbound.id));
    assert_eq!(inbound.mid.as_deref(), Some("mid"));
    assert_eq!(inbound.rtx_ssrc, Some(RTX_SSRC));
    // 3 media packets of 4 bytes and 2 RTX ones of 6 bytes.
    assert_eq!(inbound.packets_received, 5);
    assert_eq!(inbound.bytes_received, 3 * 4 + 2 * 6);
    assert_eq!(inbound.header_bytes_received, 5 * 12);
    assert_eq!(inbound.packets_discarded, 1);
    assert_eq!(inbound.retransmitted_packets_received, Some(2));
    assert_eq!(inbound.retransmitted_bytes_received, Some(12));
    assert_eq!(inbound.packets_repaired, 1);
    assert_eq!(inbound.pli_count, 1);
    assert_eq!(inbound.score, 10);
    assert_eq!(inbound.recv_bitrate_by_layer, None);
    assert_eq!(remote_outbound.local_id, inbound.id);
    assert_eq!(codec.id, "codec-100-producer");
    assert_eq!(codec.mime_type.as_str(), "video/VP8");
    assert_eq!((codec.payload_type, codec.clock_rate), (100, 90_000));
    assert_eq!(codec.sdp_fmtp_line, None);

    let stats = tester.stats("consumer");
    let [Stats::OutboundRtp(outbound), Stats::Codec(codec)] = &stats[..] else {
        panic!("{stats:?}");
    };

    assert_eq!(outbound.id, "outbound-rtp-7000");
    assert_eq!(outbound.codec_id, codec.id);
    assert_eq!(outbound.remote_id, None);
    assert_eq!(outbound.mid.as_deref(), Some("7"));
    assert_eq!(outbound.rtx_ssrc, Some(CONSUMER_RTX_SSRC));
    assert!(outbound.active);
    assert_eq!(outbound.scalability_mode.as_deref(), Some("L1T3"));
    assert_eq!(outbound.packets_sent, 5);
    assert_eq!(outbound.bytes_sent, 4 * 4 + 6);
    assert_eq!(outbound.retransmitted_packets_sent, 1);
    assert_eq!(outbound.retransmitted_bytes_sent, 6);
    assert_eq!((outbound.nack_count, outbound.pli_count), (1, 1));
    assert_eq!(codec.id, "codec-110-consumer");

    // Pipe Consumers share the codec among their streams.
    let mut request = consume_request("video/VP8", 1);

    request.consumer_id = "pipe".to_owned();
    request.type_ = RtpParametersType::Pipe;
    request.rtp_parameters.encodings = vec![encoding(8000)];
    tester.consume(request);
    tester
        .request("consumer", Body::ConsumerPause(Box::default()))
        .unwrap();

    match &tester.stats("consumer")[0] {
        Stats::OutboundRtp(stats) => assert!(!stats.active),
        stats => panic!("{stats:?}"),
    }
}

/// Two streams with the same codec.
#[test]
fn codecs_are_told_once() {
    let mut tester = Tester::new();

    tester.produce(produce_request("video/VP8", encodings(2)));

    let mut request = consume_request("video/VP8", 2);

    request.type_ = RtpParametersType::Pipe;
    request.rtp_parameters.encodings = vec![encoding(7000), encoding(7010)];
    tester.consume(request);
    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.receive(&packet(SSRC + 10, 1, &vp8(true)));

    for id in ["producer", "consumer"] {
        let stats = tester.stats(id);

        assert_eq!(stats.len(), 3);
        assert_eq!(
            stats
                .iter()
                .filter(|stats| matches!(stats, Stats::Codec(_)))
                .count(),
            1
        );
    }
}

#[test]
fn packets_that_the_socket_does_not_take() {
    let mut tester = Tester::new();

    // Broadcasting is not allowed.
    tester.create_plain_transport(("255.255.255.255", 9), fbs::TransportOptions::default());
    tester.produce(produce_request("video/VP8", encodings(1)));
    tester
        .request(
            "plain",
            Body::TransportConsume(Box::new(consume_request("video/VP8", 1))),
        )
        .unwrap();
    tester.receive(&packet(SSRC, 1, &vp8(true)));

    match &tester.stats("consumer")[0] {
        Stats::OutboundRtp(stats) => {
            assert_eq!(stats.packets_sent, 1);
            assert_eq!(stats.packets_discarded_on_send, 1);
            assert_eq!(stats.bytes_discarded_on_send, 4);
        }
        stats => panic!("{stats:?}"),
    }
}

/// What it takes to receive up to each layer, which in K-SVC does not include the lower spatial ones.
#[test]
fn bitrate_by_layer() {
    for (mode, includes_lower) in [("L2T1", true), ("L2T1_KEY", false)] {
        let mut tester = Tester::new();
        let mut request = produce_request("video/VP9", encodings(1));

        request.rtp_parameters.encodings[0].scalability_mode = Some(mode.to_owned());
        tester.produce(request);

        for frame in 0..100 {
            // 100 and 300 bytes along with the header.
            for (layer, len) in [(0, 88), (1, 288)] {
                let mut payload = vec![0; len];

                payload[..4].copy_from_slice(&vp9(frame == 0 && layer == 0, 0));
                payload[1] |= layer << 1;
                tester.receive(&packet(SSRC, frame * 2 + u16::from(layer), &payload));
            }

            tester.advance(20);
        }

        let stats = tester.stats("producer");
        let Stats::InboundRtp(stats) = &stats[0] else {
            panic!("{stats:?}");
        };
        let bitrates = stats.recv_bitrate_by_layer.as_ref().unwrap();

        assert!(bitrates.keys().eq(["0.0", "1.0"]), "{bitrates:?}");

        let (lower, higher) = (bitrates["0.0"], bitrates["1.0"]);

        assert!(lower > 0);
        assert!(stats.recv_bitrate.abs_diff(lower * 4) <= 8);

        let expected = lower * if includes_lower { 4 } else { 3 };

        assert!(higher.abs_diff(expected) <= 8, "{mode} {bitrates:?}");
    }
}
