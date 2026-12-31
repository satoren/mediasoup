use super::*;
use crate::types::{RtpHeaderExtension, RtpHeaderExtensionDirection};
use std::borrow::Cow;

#[test]
fn generate_router_rtp_capabilities_succeeds() {
    let media_codecs = vec![
        RouterRtpCodecCapability::Audio {
            mime_type: MimeTypeAudio::Opus,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(48000).unwrap(),
            channels: NonZeroU8::new(2).unwrap(),
            parameters: RtpCodecParametersParameters::from([
                ("useinbandfec", 1_u32.into()),
                ("foo", "bar".into()),
            ]),
            rtcp_feedback: vec![],
        },
        RouterRtpCodecCapability::Video {
            mime_type: MimeTypeVideo::Vp8,
            // Let's force it.
            preferred_payload_type: Some(125),
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![],
        },
        RouterRtpCodecCapability::Video {
            mime_type: MimeTypeVideo::H264,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([
                ("level-asymmetry-allowed", 1_u32.into()),
                ("profile-level-id", "42e01f".into()),
                ("foo", "bar".into()),
            ]),
            // Will be ignored.
            rtcp_feedback: vec![],
        },
    ];

    let rtp_capabilities = generate_router_rtp_capabilities(media_codecs)
        .expect("Failed to generate router RTP capabilities");

    assert_eq!(
        rtp_capabilities.codecs,
        vec![
            RtpCodecCapability::Audio {
                mime_type: MimeTypeAudio::Opus,
                // 100 is the first available dynamic PT.
                preferred_payload_type: 100,
                clock_rate: NonZeroU32::new(48000).unwrap(),
                channels: NonZeroU8::new(2).unwrap(),
                parameters: RtpCodecParametersParameters::from([
                    ("useinbandfec", 1_u32.into()),
                    ("foo", "bar".into()),
                ]),
                rtcp_feedback: vec![
                    RtcpFeedback::Nack,
                    RtcpFeedback::TransportCc,
                    RtcpFeedback::AckCcfb
                ],
            },
            RtpCodecCapability::Video {
                mime_type: MimeTypeVideo::Vp8,
                preferred_payload_type: 125,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::default(),
                rtcp_feedback: vec![
                    RtcpFeedback::Nack,
                    RtcpFeedback::NackPli,
                    RtcpFeedback::CcmFir,
                    RtcpFeedback::GoogRemb,
                    RtcpFeedback::TransportCc,
                    RtcpFeedback::AckCcfb,
                ],
            },
            RtpCodecCapability::Video {
                mime_type: MimeTypeVideo::Rtx,
                // 101 is the second available dynamic PT.
                preferred_payload_type: 101,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([("apt", 125_u32.into())]),
                rtcp_feedback: vec![],
            },
            RtpCodecCapability::Video {
                mime_type: MimeTypeVideo::H264,
                // 102 is the third available dynamic PT.
                preferred_payload_type: 102,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                // Since packetization-mode param was not included in the H264 codec and it's
                // default value is 0, it's not added by ortc file.
                parameters: RtpCodecParametersParameters::from([
                    ("level-asymmetry-allowed", 1_u32.into()),
                    ("profile-level-id", "42e01f".into()),
                    ("foo", "bar".into()),
                ]),
                rtcp_feedback: vec![
                    RtcpFeedback::Nack,
                    RtcpFeedback::NackPli,
                    RtcpFeedback::CcmFir,
                    RtcpFeedback::GoogRemb,
                    RtcpFeedback::TransportCc,
                    RtcpFeedback::AckCcfb,
                ],
            },
            RtpCodecCapability::Video {
                mime_type: MimeTypeVideo::Rtx,
                preferred_payload_type: 103,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([("apt", 102_u32.into())]),
                rtcp_feedback: vec![],
            },
        ]
    );
}

#[test]
fn generate_router_rtp_capabilities_with_unsupported_codecs_fails() {
    let media_codecs = vec![RouterRtpCodecCapability::Audio {
        mime_type: MimeTypeAudio::Opus,
        preferred_payload_type: None,
        clock_rate: NonZeroU32::new(48000).unwrap(),
        channels: NonZeroU8::new(1).unwrap(),
        parameters: RtpCodecParametersParameters::default(),
        rtcp_feedback: vec![],
    }];

    assert!(matches!(
        generate_router_rtp_capabilities(media_codecs),
        Err(RtpCapabilitiesError::UnsupportedCodec { .. })
    ));
}

#[test]
fn generate_router_rtp_capabilities_with_too_many_codecs_fails() {
    let media_codecs = (0..100)
        .map(|_| RouterRtpCodecCapability::Audio {
            mime_type: MimeTypeAudio::Opus,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(48000).unwrap(),
            channels: NonZeroU8::new(2).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![],
        })
        .collect::<Vec<_>>();

    assert!(matches!(
        generate_router_rtp_capabilities(media_codecs),
        Err(RtpCapabilitiesError::CannotAllocate)
    ));
}

#[test]
fn get_producer_rtp_parameters_mapping_get_consumable_rtp_parameters_get_consumer_rtp_parameters_and_get_pipe_consumer_rtp_parameters_succeed(
) {
    let media_codecs = vec![
        RouterRtpCodecCapability::Audio {
            mime_type: MimeTypeAudio::Opus,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(48000).unwrap(),
            channels: NonZeroU8::new(2).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![],
        },
        RouterRtpCodecCapability::Video {
            mime_type: MimeTypeVideo::H264,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([
                ("level-asymmetry-allowed", 1_u32.into()),
                ("packetization-mode", 1_u32.into()),
                ("profile-level-id", "4d0032".into()),
                ("bar", "lalala".into()),
            ]),
            rtcp_feedback: vec![],
        },
    ];

    let router_rtp_capabilities = generate_router_rtp_capabilities(media_codecs)
        .expect("Failed to generate router RTP capabilities");

    let mut rtp_parameters = RtpParameters {
        mid: None,
        codecs: vec![
            RtpCodecParameters::Video {
                mime_type: MimeTypeVideo::H264,
                payload_type: 111,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([
                    ("foo", 1234_u32.into()),
                    ("packetization-mode", 1_u32.into()),
                    ("profile-level-id", "4d0032".into()),
                ]),
                rtcp_feedback: vec![
                    RtcpFeedback::Nack,
                    RtcpFeedback::NackPli,
                    RtcpFeedback::GoogRemb,
                ],
            },
            RtpCodecParameters::Video {
                mime_type: MimeTypeVideo::Rtx,
                payload_type: 112,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([("apt", 111_u32.into())]),
                rtcp_feedback: vec![],
            },
        ],
        header_extensions: vec![
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionUri::Mid,
                id: 1,
                encrypt: None,
                parameters: RtpCodecParametersParameters::default(),
            },
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionUri::VideoOrientation,
                id: 2,
                encrypt: None,
                parameters: RtpCodecParametersParameters::default(),
            },
        ],
        encodings: vec![
            RtpEncodingParameters {
                ssrc: Some(11111111),
                rtx: Some(RtpEncodingParametersRtx { ssrc: 11111112 }),
                max_bitrate: Some(111111),
                scalability_mode: Some("L1T3".to_string()),
                ..RtpEncodingParameters::default()
            },
            RtpEncodingParameters {
                ssrc: Some(21111111),
                rtx: Some(RtpEncodingParametersRtx { ssrc: 21111112 }),
                max_bitrate: Some(222222),
                scalability_mode: Some("L1T3".to_string()),
                ..RtpEncodingParameters::default()
            },
            RtpEncodingParameters {
                rid: Some("high".to_string()),
                max_bitrate: Some(333333),
                scalability_mode: Some("L1T3".to_string()),
                ..RtpEncodingParameters::default()
            },
        ],
        rtcp: RtcpParameters {
            cname: Some("qwerty1234".to_string()),
            ..RtcpParameters::default()
        },
        msid: None,
    };

    let rtp_mapping =
        get_producer_rtp_parameters_mapping(&mut rtp_parameters, &router_rtp_capabilities)
            .expect("Failed to get producer RTP parameters mapping");

    assert_eq!(
        rtp_mapping.codecs,
        vec![
            RtpCodecsEncodingsMappingCodec {
                payload_type: 111,
                mapped_payload_type: 101,
            },
            RtpCodecsEncodingsMappingCodec {
                payload_type: 112,
                mapped_payload_type: 102,
            },
        ]
    );

    assert_eq!(rtp_mapping.encodings.len(), 3);
    assert_eq!(rtp_mapping.encodings[0].ssrc, Some(11111111));
    assert_eq!(rtp_mapping.encodings[0].rid, None);
    assert_eq!(rtp_mapping.encodings[1].ssrc, Some(21111111));
    assert_eq!(rtp_mapping.encodings[1].rid, None);
    assert_eq!(rtp_mapping.encodings[2].ssrc, None);
    assert_eq!(rtp_mapping.encodings[2].rid, Some("high".to_string()));

    let consumable_rtp_parameters = get_consumable_rtp_parameters(
        MediaKind::Video,
        &rtp_parameters,
        &router_rtp_capabilities,
        &rtp_mapping,
    );

    assert_eq!(
        consumable_rtp_parameters.codecs[0].mime_type(),
        MimeType::Video(MimeTypeVideo::H264)
    );
    assert_eq!(consumable_rtp_parameters.codecs[0].payload_type(), 101);
    assert_eq!(
        consumable_rtp_parameters.codecs[0].clock_rate(),
        NonZeroU32::new(90000).unwrap()
    );
    assert_eq!(
        consumable_rtp_parameters.codecs[0].parameters(),
        &RtpCodecParametersParameters::from([
            ("foo", 1234_u32.into()),
            ("packetization-mode", 1_u32.into()),
            ("profile-level-id", "4d0032".into()),
        ])
    );

    assert_eq!(
        consumable_rtp_parameters.codecs[1].mime_type(),
        MimeType::Video(MimeTypeVideo::Rtx)
    );
    assert_eq!(consumable_rtp_parameters.codecs[1].payload_type(), 102);
    assert_eq!(
        consumable_rtp_parameters.codecs[1].clock_rate(),
        NonZeroU32::new(90000).unwrap()
    );
    assert_eq!(
        consumable_rtp_parameters.codecs[1].parameters(),
        &RtpCodecParametersParameters::from([("apt", 101_u32.into())])
    );

    assert_eq!(
        consumable_rtp_parameters.encodings,
        vec![
            RtpEncodingParameters {
                ssrc: Some(rtp_mapping.encodings[0].mapped_ssrc),
                max_bitrate: Some(111111),
                scalability_mode: Some("L1T3".to_string()),
                ..RtpEncodingParameters::default()
            },
            RtpEncodingParameters {
                ssrc: Some(rtp_mapping.encodings[1].mapped_ssrc),
                max_bitrate: Some(222222),
                scalability_mode: Some("L1T3".to_string()),
                ..RtpEncodingParameters::default()
            },
            RtpEncodingParameters {
                ssrc: Some(rtp_mapping.encodings[2].mapped_ssrc),
                max_bitrate: Some(333333),
                scalability_mode: Some("L1T3".to_string()),
                ..RtpEncodingParameters::default()
            },
        ]
    );

    assert_eq!(
        consumable_rtp_parameters.rtcp,
        RtcpParameters {
            cname: rtp_parameters.rtcp.cname.clone(),
            reduced_size: Some(true),
        }
    );

    let header_extension =
        |kind: MediaKind, uri: RtpHeaderExtensionUri, preferred_id: u8| RtpHeaderExtension {
            kind,
            uri,
            preferred_id,
            preferred_encrypt: false,
            direction: RtpHeaderExtensionDirection::SendRecv,
        };

    let remote_rtp_capabilities = RtpCapabilities {
        codecs: vec![
            RtpCodecCapability::Audio {
                mime_type: MimeTypeAudio::Opus,
                preferred_payload_type: 100,
                clock_rate: NonZeroU32::new(48000).unwrap(),
                channels: NonZeroU8::new(2).unwrap(),
                parameters: RtpCodecParametersParameters::default(),
                rtcp_feedback: vec![],
            },
            RtpCodecCapability::Video {
                mime_type: MimeTypeVideo::H264,
                preferred_payload_type: 101,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([
                    ("packetization-mode", 1_u32.into()),
                    ("profile-level-id", "4d0032".into()),
                    ("baz", "LOLOLO".into()),
                ]),
                rtcp_feedback: vec![
                    RtcpFeedback::Nack,
                    RtcpFeedback::NackPli,
                    RtcpFeedback::Unsupported {
                        type_: "foo".to_owned(),
                        parameter: "FOO".to_owned(),
                    },
                ],
            },
            RtpCodecCapability::Video {
                mime_type: MimeTypeVideo::Rtx,
                preferred_payload_type: 102,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([("apt", 101_u32.into())]),
                rtcp_feedback: vec![],
            },
        ],
        header_extensions: vec![
            header_extension(MediaKind::Audio, RtpHeaderExtensionUri::Mid, 1),
            header_extension(MediaKind::Video, RtpHeaderExtensionUri::Mid, 1),
            header_extension(MediaKind::Video, RtpHeaderExtensionUri::RtpStreamId, 2),
            header_extension(MediaKind::Audio, RtpHeaderExtensionUri::SsrcAudioLevel, 6),
            header_extension(MediaKind::Video, RtpHeaderExtensionUri::VideoOrientation, 8),
        ],
    };

    let consumer_rtp_parameters = get_consumer_rtp_parameters(
        &consumable_rtp_parameters,
        &remote_rtp_capabilities,
        /* pipe */ false,
        /* enable_mid */ true,
        /* enable_rtx */ true,
        /* enable_bwe */ true,
    )
    .expect("Failed to get consumer RTP parameters");

    assert_eq!(
        consumer_rtp_parameters.codecs,
        vec![
            RtpCodecParameters::Video {
                mime_type: MimeTypeVideo::H264,
                payload_type: 101,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([
                    ("foo", 1234_u32.into()),
                    ("packetization-mode", 1_u32.into()),
                    ("profile-level-id", "4d0032".into()),
                ]),
                rtcp_feedback: vec![
                    RtcpFeedback::Nack,
                    RtcpFeedback::NackPli,
                    RtcpFeedback::Unsupported {
                        type_: "foo".to_owned(),
                        parameter: "FOO".to_owned()
                    },
                ],
            },
            RtpCodecParameters::Video {
                mime_type: MimeTypeVideo::Rtx,
                payload_type: 102,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([("apt", 101_u32.into())]),
                rtcp_feedback: vec![],
            },
        ]
    );

    assert_eq!(consumer_rtp_parameters.encodings.len(), 1);
    assert!(consumer_rtp_parameters.encodings[0].ssrc.is_some());
    assert!(consumer_rtp_parameters.encodings[0].rtx.is_some());
    assert_eq!(
        consumer_rtp_parameters.encodings[0].scalability_mode,
        Some("L3T3".to_string())
    );
    assert_eq!(
        consumer_rtp_parameters.encodings[0].max_bitrate,
        Some(333333)
    );

    assert_eq!(
        consumer_rtp_parameters.header_extensions,
        vec![
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionUri::Mid,
                id: 1,
                encrypt: Some(false),
                parameters: RtpCodecParametersParameters::default(),
            },
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionUri::VideoOrientation,
                id: 8,
                encrypt: Some(false),
                parameters: RtpCodecParametersParameters::default(),
            },
        ]
    );

    assert_eq!(
        consumer_rtp_parameters.rtcp,
        RtcpParameters {
            cname: rtp_parameters.rtcp.cname.clone(),
            reduced_size: Some(true),
        }
    );

    let pipe_consumer_rtp_parameters =
        get_pipe_consumer_rtp_parameters(&consumable_rtp_parameters, /* enable_rtx */ false);

    assert_eq!(
        pipe_consumer_rtp_parameters.codecs,
        vec![RtpCodecParameters::Video {
            mime_type: MimeTypeVideo::H264,
            payload_type: 101,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([
                ("foo", 1234_u32.into()),
                ("packetization-mode", 1_u32.into()),
                ("profile-level-id", "4d0032".into()),
            ]),
            rtcp_feedback: vec![RtcpFeedback::NackPli, RtcpFeedback::CcmFir],
        }]
    );

    assert_eq!(pipe_consumer_rtp_parameters.encodings.len(), 3);

    for encoding in &pipe_consumer_rtp_parameters.encodings {
        assert!(encoding.ssrc.is_some());
        assert!(encoding.rtx.is_none());
        assert!(encoding.max_bitrate.is_some());
        assert_eq!(encoding.scalability_mode, Some("L1T3".to_string()));
    }

    // The Dependency-Descriptor header extension is not added since this Producer did not
    // negotiate it, so there is none to forward.
    assert_eq!(
        pipe_consumer_rtp_parameters.header_extensions,
        vec![
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionUri::VideoOrientation,
                id: 8,
                encrypt: Some(false),
                parameters: RtpCodecParametersParameters::default(),
            },
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionUri::PlayoutDelay,
                id: 10,
                encrypt: Some(false),
                parameters: RtpCodecParametersParameters::default(),
            },
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionUri::MediasoupPacketId,
                id: 11,
                encrypt: Some(false),
                parameters: RtpCodecParametersParameters::default(),
            },
        ]
    );

    assert_eq!(
        pipe_consumer_rtp_parameters.rtcp,
        RtcpParameters {
            cname: rtp_parameters.rtcp.cname.clone(),
            reduced_size: Some(true),
        }
    );
}

#[test]
fn get_producer_rtp_parameters_mapping_writes_the_selected_h264_profile_level_id_into_the_producer_codec(
) {
    let media_codecs = vec![RouterRtpCodecCapability::Video {
        mime_type: MimeTypeVideo::H264,
        preferred_payload_type: None,
        clock_rate: NonZeroU32::new(90000).unwrap(),
        parameters: RtpCodecParametersParameters::from([
            ("level-asymmetry-allowed", 1_u32.into()),
            ("packetization-mode", 1_u32.into()),
            // Constrained Baseline, level 3.1.
            ("profile-level-id", "42e01f".into()),
        ]),
        rtcp_feedback: vec![],
    }];

    let router_rtp_capabilities = generate_router_rtp_capabilities(media_codecs)
        .expect("Failed to generate router RTP capabilities");

    let mut rtp_parameters = RtpParameters {
        mid: None,
        codecs: vec![RtpCodecParameters::Video {
            mime_type: MimeTypeVideo::H264,
            payload_type: 111,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([
                ("packetization-mode", 1_u32.into()),
                // Constrained Baseline, level 5.2.
                ("profile-level-id", "42e034".into()),
            ]),
            rtcp_feedback: vec![],
        }],
        header_extensions: vec![],
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(11111111),
            ..RtpEncodingParameters::default()
        }],
        rtcp: RtcpParameters {
            cname: Some("qwerty1234".to_string()),
            ..RtcpParameters::default()
        },
        msid: None,
    };

    let rtp_mapping =
        get_producer_rtp_parameters_mapping(&mut rtp_parameters, &router_rtp_capabilities)
            .expect("Failed to get producer RTP parameters mapping");

    // Level asymmetry is not allowed by both codecs, so the lower level is selected.
    assert_eq!(
        rtp_parameters.codecs[0].parameters(),
        &RtpCodecParametersParameters::from([
            ("packetization-mode", 1_u32.into()),
            ("profile-level-id", "42e01f".into()),
        ])
    );

    let consumable_rtp_parameters = get_consumable_rtp_parameters(
        MediaKind::Video,
        &rtp_parameters,
        &router_rtp_capabilities,
        &rtp_mapping,
    );

    assert_eq!(
        consumable_rtp_parameters.codecs[0].parameters(),
        &RtpCodecParametersParameters::from([
            ("packetization-mode", 1_u32.into()),
            ("profile-level-id", "42e01f".into()),
        ])
    );
}

#[test]
fn h265_codecs_match_if_they_have_the_same_profile_tier_and_transmission_mode() {
    type Parameters<'a> = &'a [(&'static str, RtpCodecParametersParametersValue)];

    let to_parameters = |parameters: Parameters<'_>| {
        parameters
            .iter()
            .map(|(key, value)| (Cow::Borrowed(*key), value.clone()))
            .collect::<RtpCodecParametersParameters>()
    };
    let get_producer_parameters =
        |router_parameters: Parameters<'_>, producer_parameters: Parameters<'_>| {
            let router_rtp_capabilities =
                generate_router_rtp_capabilities(vec![RouterRtpCodecCapability::Video {
                    mime_type: MimeTypeVideo::H265,
                    preferred_payload_type: None,
                    clock_rate: NonZeroU32::new(90000).unwrap(),
                    parameters: to_parameters(router_parameters),
                    rtcp_feedback: vec![],
                }])
                .expect("Failed to generate router RTP capabilities");
            let mut rtp_parameters = RtpParameters {
                codecs: vec![RtpCodecParameters::Video {
                    mime_type: "video/h265".parse().unwrap(),
                    payload_type: 111,
                    clock_rate: NonZeroU32::new(90000).unwrap(),
                    parameters: to_parameters(producer_parameters),
                    rtcp_feedback: vec![],
                }],
                encodings: vec![RtpEncodingParameters {
                    ssrc: Some(11111111),
                    ..RtpEncodingParameters::default()
                }],
                ..RtpParameters::default()
            };

            get_producer_rtp_parameters_mapping(&mut rtp_parameters, &router_rtp_capabilities)
                .map(|_| rtp_parameters.codecs[0].parameters().clone())
        };

    let main = [
        ("profile-id", 1_u32.into()),
        ("tier-flag", 0_u32.into()),
        ("tx-mode", "SRST".into()),
    ];
    let with_level = |level_id: u32| [&main[..], &[("level-id", level_id.into())]].concat();
    let main_10 = [("profile-id", 2_u32.into())];

    for (router_parameters, producer_parameters) in [
        (&[][..], &[][..]),
        // Values by default.
        (&[], &main),
        (&main, &[]),
        // The level of the Producer is kept.
        (&with_level(93), &with_level(153)),
        (&main_10, &main_10),
    ] {
        assert_eq!(
            get_producer_parameters(router_parameters, producer_parameters)
                .expect("Failed to get producer RTP parameters mapping"),
            to_parameters(producer_parameters)
        );
    }

    for (router_parameters, producer_parameters) in [
        (&[][..], &main_10[..]),
        (&main_10, &main),
        (&main, &[("tier-flag", 1_u32.into())]),
        (&main, &[("tx-mode", "MRST".into())]),
    ] {
        assert!(matches!(
            get_producer_parameters(router_parameters, producer_parameters),
            Err(RtpParametersMappingError::UnsupportedCodec { .. })
        ));
    }
}

#[test]
fn get_producer_rtp_parameters_mapping_with_a_h264_profile_level_id_parsed_as_a_number_succeeds() {
    let router_rtp_capabilities =
        generate_router_rtp_capabilities(vec![RouterRtpCodecCapability::Video {
            mime_type: MimeTypeVideo::H264,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([
                ("packetization-mode", 1_u32.into()),
                ("profile-level-id", "640032".into()),
            ]),
            rtcp_feedback: vec![],
        }])
        .expect("Failed to generate router RTP capabilities");

    let mut rtp_parameters = RtpParameters {
        codecs: vec![RtpCodecParameters::Video {
            mime_type: MimeTypeVideo::H264,
            payload_type: 111,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([
                ("packetization-mode", 1_u32.into()),
                ("profile-level-id", 640032_u32.into()),
            ]),
            rtcp_feedback: vec![],
        }],
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(11111111),
            ..RtpEncodingParameters::default()
        }],
        ..RtpParameters::default()
    };

    let rtp_mapping =
        get_producer_rtp_parameters_mapping(&mut rtp_parameters, &router_rtp_capabilities)
            .expect("Failed to get producer RTP parameters mapping");

    assert_eq!(
        rtp_mapping.codecs,
        vec![RtpCodecsEncodingsMappingCodec {
            payload_type: 111,
            mapped_payload_type: 100,
        }]
    );
    assert_eq!(
        rtp_parameters.codecs[0].parameters(),
        &RtpCodecParametersParameters::from([
            ("packetization-mode", 1_u32.into()),
            ("profile-level-id", "640032".into()),
        ])
    );
}

#[test]
fn get_producer_rtp_parameters_mapping_with_empty_codec_parameters_succeeds() {
    for (mime_type, parameter) in [
        (MimeTypeVideo::Vp9, "profile-id"),
        (MimeTypeVideo::H264, "packetization-mode"),
    ] {
        let caps = generate_router_rtp_capabilities(vec![RouterRtpCodecCapability::Video {
            mime_type,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![],
        }])
        .expect("Failed to generate router RTP capabilities");
        let mapping = |value: RtpCodecParametersParametersValue| {
            get_producer_rtp_parameters_mapping(
                &mut RtpParameters {
                    codecs: vec![video_parameters(
                        mime_type,
                        111,
                        RtpCodecParametersParameters::from([(parameter, value)]),
                    )],
                    encodings: vec![RtpEncodingParameters {
                        ssrc: Some(11111111),
                        ..RtpEncodingParameters::default()
                    }],
                    ..RtpParameters::default()
                },
                &caps,
            )
        };

        assert_eq!(
            mapping("".into()).unwrap().codecs,
            [RtpCodecsEncodingsMappingCodec {
                payload_type: 111,
                mapped_payload_type: 100,
            }]
        );
        assert!(mapping(1_u32.into()).is_err());
    }
}

#[test]
fn get_producer_rtp_parameters_mapping_with_incompatible_params_fails() {
    let media_codecs = vec![
        RouterRtpCodecCapability::Audio {
            mime_type: MimeTypeAudio::Opus,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(48000).unwrap(),
            channels: NonZeroU8::new(2).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![],
        },
        RouterRtpCodecCapability::Video {
            mime_type: MimeTypeVideo::H264,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([
                ("packetization-mode", 1_u32.into()),
                ("profile-level-id", "640032".into()),
            ]),
            rtcp_feedback: vec![],
        },
    ];

    let router_rtp_capabilities = generate_router_rtp_capabilities(media_codecs)
        .expect("Failed to generate router RTP capabilities");

    let mut rtp_parameters = RtpParameters {
        mid: None,
        codecs: vec![RtpCodecParameters::Video {
            mime_type: MimeTypeVideo::Vp8,
            payload_type: 120,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![
                RtcpFeedback::Nack,
                RtcpFeedback::Unsupported {
                    type_: "nack".to_owned(),
                    parameter: "fir".to_owned(),
                },
            ],
        }],
        header_extensions: vec![],
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(11111111),
            ..RtpEncodingParameters::default()
        }],
        rtcp: RtcpParameters {
            cname: Some("qwerty1234".to_string()),
            ..RtcpParameters::default()
        },
        msid: None,
    };

    assert!(matches!(
        get_producer_rtp_parameters_mapping(&mut rtp_parameters, &router_rtp_capabilities),
        Err(RtpParametersMappingError::UnsupportedCodec { .. })
    ));
}

#[test]
fn get_producer_rtp_parameters_mapping_with_rtx_apt_pointing_to_a_non_media_codec_fails() {
    let media_codecs = vec![RouterRtpCodecCapability::Video {
        mime_type: MimeTypeVideo::Vp8,
        preferred_payload_type: None,
        clock_rate: NonZeroU32::new(90000).unwrap(),
        parameters: RtpCodecParametersParameters::default(),
        rtcp_feedback: vec![],
    }];

    let router_rtp_capabilities = generate_router_rtp_capabilities(media_codecs)
        .expect("Failed to generate router RTP capabilities");

    // The apt parameter of the RTX codec is its own payload type, which is not a media codec.
    let mut rtp_parameters = RtpParameters {
        mid: None,
        codecs: vec![
            RtpCodecParameters::Video {
                mime_type: MimeTypeVideo::Vp8,
                payload_type: 111,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::default(),
                rtcp_feedback: vec![],
            },
            RtpCodecParameters::Video {
                mime_type: MimeTypeVideo::Rtx,
                payload_type: 112,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: RtpCodecParametersParameters::from([("apt", 112_u32.into())]),
                rtcp_feedback: vec![],
            },
        ],
        header_extensions: vec![],
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(11111111),
            ..RtpEncodingParameters::default()
        }],
        rtcp: RtcpParameters {
            cname: Some("qwerty1234".to_string()),
            ..RtcpParameters::default()
        },
        msid: None,
    };

    assert!(matches!(
        get_producer_rtp_parameters_mapping(&mut rtp_parameters, &router_rtp_capabilities),
        Err(RtpParametersMappingError::MissingMediaCodecForRtx { payload_type: 112 })
    ));
}

#[test]
fn validate_rtp_parameters_and_validate_rtp_capabilities_with_an_integer_parameter_that_does_not_fit_in_32_bits_fail(
) {
    let create_rtp_parameters = |codec_value: i64, ext_value: i64| RtpParameters {
        mid: None,
        codecs: vec![RtpCodecParameters::Video {
            mime_type: MimeTypeVideo::Vp8,
            payload_type: 101,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([(
                "foo",
                RtpCodecParametersParametersValue::Number(codec_value),
            )]),
            rtcp_feedback: vec![],
        }],
        header_extensions: vec![RtpHeaderExtensionParameters {
            uri: RtpHeaderExtensionUri::Mid,
            id: 1,
            encrypt: None,
            parameters: RtpCodecParametersParameters::from([(
                "bar",
                RtpCodecParametersParametersValue::Number(ext_value),
            )]),
        }],
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(11111111),
            ..RtpEncodingParameters::default()
        }],
        rtcp: RtcpParameters {
            cname: Some("qwerty1234".to_string()),
            ..RtcpParameters::default()
        },
        msid: None,
    };

    let create_rtp_capabilities = |codec_value: i64| RtpCapabilities {
        codecs: vec![RtpCodecCapability::Video {
            mime_type: MimeTypeVideo::Vp8,
            preferred_payload_type: 101,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::from([(
                "foo",
                RtpCodecParametersParametersValue::Number(codec_value),
            )]),
            rtcp_feedback: vec![],
        }],
        header_extensions: vec![],
    };

    // The highest and the lowest values that fit in 32 bits are valid.
    assert!(
        validate_and_normalize_rtp_parameters(&mut create_rtp_parameters(
            i64::from(i32::MAX),
            i64::from(i32::MIN)
        ))
        .is_ok()
    );

    assert!(validate_rtp_capabilities(&create_rtp_capabilities(i64::from(i32::MAX))).is_ok());

    // In a codec parameter.
    assert!(matches!(
        validate_and_normalize_rtp_parameters(&mut create_rtp_parameters(
            i64::from(i32::MAX) + 1,
            0
        )),
        Err(RtpParametersError::IntegerParameterOutOfRange { .. })
    ));

    // In a header extension parameter.
    assert!(matches!(
        validate_and_normalize_rtp_parameters(&mut create_rtp_parameters(
            0,
            i64::from(i32::MIN) - 1
        )),
        Err(RtpParametersError::IntegerParameterOutOfRange { .. })
    ));

    // In a codec capability parameter.
    assert!(matches!(
        validate_rtp_capabilities(&create_rtp_capabilities(i64::from(i32::MAX) + 1)),
        Err(RtpCapabilitiesError::IntegerParameterOutOfRange { .. })
    ));
}

fn red_capability(
    mime_type: MimeTypeAudio,
    parameters: RtpCodecParametersParameters,
) -> RouterRtpCodecCapability {
    RouterRtpCodecCapability::Audio {
        mime_type,
        preferred_payload_type: None,
        clock_rate: NonZeroU32::new(48000).unwrap(),
        channels: NonZeroU8::new(2).unwrap(),
        parameters,
        rtcp_feedback: vec![],
    }
}

fn red_parameters(codecs: &[(MimeTypeAudio, u8, &RtpCodecParametersParameters)]) -> RtpParameters {
    RtpParameters {
        codecs: codecs
            .iter()
            .map(
                |&(mime_type, payload_type, parameters)| RtpCodecParameters::Audio {
                    mime_type,
                    payload_type,
                    clock_rate: NonZeroU32::new(48000).unwrap(),
                    channels: NonZeroU8::new(2).unwrap(),
                    parameters: parameters.clone(),
                    rtcp_feedback: vec![],
                },
            )
            .collect(),
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(11111111),
            ..RtpEncodingParameters::default()
        }],
        ..RtpParameters::default()
    }
}

#[test]
fn red_codecs_reference_the_payload_types_of_the_codec_they_carry() {
    let none = RtpCodecParametersParameters::default();
    let payload_types = |key: &'static str| RtpCodecParametersParameters::from([(key, "".into())]);

    // RED is given before Opus, and its payload types are ignored.
    let caps = generate_router_rtp_capabilities(vec![
        red_capability(MimeTypeAudio::Red, payload_types("111/111")),
        red_capability(MimeTypeAudio::Opus, none.clone()),
    ])
    .expect("Failed to generate router RTP capabilities");

    assert_eq!(
        caps.codecs
            .iter()
            .map(|codec| (
                CodecToMatch::from(codec).mime_type,
                codec.parameters().clone()
            ))
            .collect::<Vec<_>>(),
        [
            (
                MimeType::Audio(MimeTypeAudio::Red),
                payload_types("101/101")
            ),
            (MimeType::Audio(MimeTypeAudio::Opus), none.clone()),
        ]
    );

    // Payload types may not be given.
    for (parameters, consumable_parameters) in [
        (payload_types("111/111/111"), payload_types("101/101/101")),
        (none.clone(), payload_types("101/101")),
    ] {
        let mut rtp_parameters = red_parameters(&[
            (MimeTypeAudio::Red, 63, &parameters),
            (MimeTypeAudio::Opus, 111, &none),
        ]);
        let rtp_mapping = get_producer_rtp_parameters_mapping(&mut rtp_parameters, &caps)
            .expect("Failed to get producer RTP parameters mapping");
        let consumable_rtp_parameters =
            get_consumable_rtp_parameters(MediaKind::Audio, &rtp_parameters, &caps, &rtp_mapping);

        assert_eq!(
            consumable_rtp_parameters
                .codecs
                .iter()
                .map(|codec| (
                    codec.mime_type(),
                    codec.payload_type(),
                    codec.parameters().clone()
                ))
                .collect::<Vec<_>>(),
            [
                (MimeType::Audio(MimeTypeAudio::Opus), 101, none.clone()),
                (
                    MimeType::Audio(MimeTypeAudio::Red),
                    100,
                    consumable_parameters
                ),
            ]
        );
    }
}

#[test]
fn red_codecs_without_the_codec_they_carry_fail() {
    let none = RtpCodecParametersParameters::default();

    assert_eq!(
        generate_router_rtp_capabilities(vec![red_capability(MimeTypeAudio::Red, none.clone())]),
        Err(RtpCapabilitiesError::MissingMediaCodecForRed {
            preferred_payload_type: 100
        })
    );

    let caps = generate_router_rtp_capabilities(vec![
        red_capability(MimeTypeAudio::Opus, none.clone()),
        red_capability(MimeTypeAudio::Red, none.clone()),
    ])
    .expect("Failed to generate router RTP capabilities");

    for mut rtp_parameters in [
        red_parameters(&[(MimeTypeAudio::Red, 63, &none)]),
        red_parameters(&[
            (MimeTypeAudio::Opus, 111, &none),
            (
                MimeTypeAudio::Red,
                63,
                &RtpCodecParametersParameters::from([("112/112", "".into())]),
            ),
        ]),
    ] {
        assert_eq!(
            get_producer_rtp_parameters_mapping(&mut rtp_parameters, &caps),
            Err(RtpParametersMappingError::MissingMediaCodecForRed { payload_type: 63 })
        );
    }
}

#[test]
fn get_consumer_rtp_parameters_negotiates_a_single_bwe_mechanism() {
    use RtcpFeedback::{AckCcfb, GoogRemb, TransportCc};
    use RtpHeaderExtensionUri::{AbsSendTime, TransportWideCcDraft01};

    let clock_rate = NonZeroU32::new(90000).unwrap();
    let caps = generate_router_rtp_capabilities(vec![RouterRtpCodecCapability::Video {
        mime_type: MimeTypeVideo::Vp8,
        preferred_payload_type: None,
        clock_rate,
        parameters: RtpCodecParametersParameters::default(),
        rtcp_feedback: vec![],
    }])
    .expect("Failed to generate router RTP capabilities");
    let mut rtp_parameters = RtpParameters {
        codecs: vec![
            RtpCodecParameters::Video {
                mime_type: MimeTypeVideo::Vp8,
                payload_type: 111,
                clock_rate,
                parameters: RtpCodecParametersParameters::default(),
                rtcp_feedback: vec![],
            },
            RtpCodecParameters::Video {
                mime_type: MimeTypeVideo::Rtx,
                payload_type: 112,
                clock_rate,
                parameters: RtpCodecParametersParameters::from([("apt", 111_u32.into())]),
                rtcp_feedback: vec![],
            },
        ],
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(11111111),
            rtx: Some(RtpEncodingParametersRtx { ssrc: 11111112 }),
            ..RtpEncodingParameters::default()
        }],
        ..RtpParameters::default()
    };
    let rtp_mapping = get_producer_rtp_parameters_mapping(&mut rtp_parameters, &caps)
        .expect("Failed to get producer RTP parameters mapping");
    let consumable_rtp_parameters =
        get_consumable_rtp_parameters(MediaKind::Video, &rtp_parameters, &caps, &rtp_mapping);

    for (
        supported,
        audio_supported,
        enable_bwe,
        rtcp_feedback,
        rtx_rtcp_feedback,
        header_extensions,
    ) in [
        // It must be in all the codecs, including RTX.
        (
            vec![GoogRemb, TransportCc, AckCcfb],
            vec![TransportCc, AckCcfb],
            true,
            vec![AckCcfb],
            vec![AckCcfb],
            vec![AbsSendTime],
        ),
        (
            vec![GoogRemb, TransportCc],
            vec![TransportCc],
            true,
            vec![TransportCc],
            vec![],
            vec![AbsSendTime, TransportWideCcDraft01],
        ),
        // The endpoint would ignore it if some codec of the transport lacks it.
        (
            vec![GoogRemb, TransportCc, AckCcfb],
            vec![TransportCc],
            true,
            vec![TransportCc],
            vec![],
            vec![AbsSendTime, TransportWideCcDraft01],
        ),
        (
            vec![GoogRemb, TransportCc, AckCcfb],
            vec![TransportCc, AckCcfb],
            false,
            vec![],
            vec![],
            vec![],
        ),
    ] {
        let consumer_rtp_parameters = get_consumer_rtp_parameters(
            &consumable_rtp_parameters,
            &RtpCapabilities {
                codecs: vec![
                    RtpCodecCapability::Video {
                        mime_type: MimeTypeVideo::Vp8,
                        preferred_payload_type: 100,
                        clock_rate,
                        parameters: RtpCodecParametersParameters::default(),
                        rtcp_feedback: supported,
                    },
                    RtpCodecCapability::Video {
                        mime_type: MimeTypeVideo::Rtx,
                        preferred_payload_type: 101,
                        clock_rate,
                        parameters: RtpCodecParametersParameters::from([("apt", 100_u32.into())]),
                        rtcp_feedback: vec![],
                    },
                    RtpCodecCapability::Audio {
                        mime_type: MimeTypeAudio::Opus,
                        preferred_payload_type: 102,
                        clock_rate: NonZeroU32::new(48000).unwrap(),
                        channels: NonZeroU8::new(2).unwrap(),
                        parameters: RtpCodecParametersParameters::default(),
                        rtcp_feedback: audio_supported,
                    },
                ],
                header_extensions: caps
                    .header_extensions
                    .iter()
                    .filter(|ext| matches!(ext.uri, AbsSendTime | TransportWideCcDraft01))
                    .cloned()
                    .collect(),
            },
            /* pipe */ false,
            /* enable_mid */ true,
            /* enable_rtx */ true,
            enable_bwe,
        )
        .expect("Failed to get consumer RTP parameters");

        assert_eq!(
            consumer_rtp_parameters
                .codecs
                .iter()
                .map(|codec| codec.rtcp_feedback().to_vec())
                .collect::<Vec<_>>(),
            [rtcp_feedback, rtx_rtcp_feedback]
        );
        assert_eq!(
            consumer_rtp_parameters
                .header_extensions
                .iter()
                .map(|ext| ext.uri)
                .collect::<Vec<_>>(),
            header_extensions
        );
    }
}

/// Payload types of the codecs along with their parameters, ids of the header extensions, and the
/// mapping of payload types.
type ConsumerIds = (
    Vec<(u8, RtpCodecParametersParameters)>,
    Vec<(RtpHeaderExtensionUri, u8)>,
    Vec<(u8, u8)>,
);

fn get_consumer_ids(
    consumable_rtp_parameters: &RtpParameters,
    remote_rtp_capabilities: &RtpCapabilities,
) -> ConsumerIds {
    let rtp_parameters = get_consumer_rtp_parameters(
        consumable_rtp_parameters,
        remote_rtp_capabilities,
        false,
        true,
        true,
        true,
    )
    .expect("Failed to get consumer RTP parameters");

    (
        rtp_parameters
            .codecs
            .iter()
            .map(|codec| (codec.payload_type(), codec.parameters().clone()))
            .collect(),
        rtp_parameters
            .header_extensions
            .iter()
            .map(|ext| (ext.uri, ext.id))
            .collect(),
        get_consumer_rtp_codecs_mapping(consumable_rtp_parameters, remote_rtp_capabilities)
            .iter()
            .map(|codec| (codec.payload_type, codec.mapped_payload_type))
            .collect(),
    )
}

fn consumer_ids_router_capabilities() -> RtpCapabilities {
    generate_router_rtp_capabilities(vec![
        red_capability(MimeTypeAudio::Opus, RtpCodecParametersParameters::default()),
        red_capability(MimeTypeAudio::Red, RtpCodecParametersParameters::default()),
        RouterRtpCodecCapability::Video {
            mime_type: MimeTypeVideo::Vp8,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(90000).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![],
        },
    ])
    .expect("Failed to generate router RTP capabilities")
}

fn consumer_ids_consumable_rtp_parameters(
    kind: MediaKind,
    caps: &RtpCapabilities,
) -> RtpParameters {
    let none = RtpCodecParametersParameters::default();
    let mut rtp_parameters = match kind {
        MediaKind::Audio => red_parameters(&[
            (MimeTypeAudio::Opus, 111, &none),
            (MimeTypeAudio::Red, 63, &none),
        ]),
        MediaKind::Video => RtpParameters {
            codecs: vec![
                video_parameters(MimeTypeVideo::Vp8, 96, none),
                video_parameters(
                    MimeTypeVideo::Rtx,
                    97,
                    RtpCodecParametersParameters::from([("apt", 96_u32.into())]),
                ),
            ],
            encodings: vec![RtpEncodingParameters {
                ssrc: Some(11111111),
                ..RtpEncodingParameters::default()
            }],
            ..RtpParameters::default()
        },
    };
    let rtp_mapping = get_producer_rtp_parameters_mapping(&mut rtp_parameters, caps)
        .expect("Failed to get producer RTP parameters mapping");

    get_consumable_rtp_parameters(kind, &rtp_parameters, caps, &rtp_mapping)
}

fn video_parameters(
    mime_type: MimeTypeVideo,
    payload_type: u8,
    parameters: RtpCodecParametersParameters,
) -> RtpCodecParameters {
    RtpCodecParameters::Video {
        mime_type,
        payload_type,
        clock_rate: NonZeroU32::new(90000).unwrap(),
        parameters,
        rtcp_feedback: vec![],
    }
}

fn video_capability(
    mime_type: MimeTypeVideo,
    preferred_payload_type: u8,
    parameters: RtpCodecParametersParameters,
) -> RtpCodecCapability {
    RtpCodecCapability::Video {
        mime_type,
        preferred_payload_type,
        clock_rate: NonZeroU32::new(90000).unwrap(),
        parameters,
        rtcp_feedback: vec![],
    }
}

fn audio_capability(
    mime_type: MimeTypeAudio,
    preferred_payload_type: u8,
    parameters: RtpCodecParametersParameters,
) -> RtpCodecCapability {
    RtpCodecCapability::Audio {
        mime_type,
        preferred_payload_type,
        clock_rate: NonZeroU32::new(48000).unwrap(),
        channels: NonZeroU8::new(2).unwrap(),
        parameters,
        rtcp_feedback: vec![],
    }
}

fn header_extension(
    kind: MediaKind,
    uri: RtpHeaderExtensionUri,
    preferred_id: u8,
) -> RtpHeaderExtension {
    RtpHeaderExtension {
        kind,
        uri,
        preferred_id,
        preferred_encrypt: false,
        direction: RtpHeaderExtensionDirection::default(),
    }
}

#[test]
fn ids_of_a_consumer_are_the_ones_of_the_router_if_they_are_given() {
    let caps = consumer_ids_router_capabilities();

    for kind in [MediaKind::Audio, MediaKind::Video] {
        let consumable = consumer_ids_consumable_rtp_parameters(kind, &caps);

        assert_eq!(
            get_consumer_ids(&consumable, &caps),
            (
                consumable
                    .codecs
                    .iter()
                    .map(|codec| (codec.payload_type(), codec.parameters().clone()))
                    .collect(),
                consumable
                    .header_extensions
                    .iter()
                    // It is not used along with congestion control feedback, which the Router supports.
                    .filter(|ext| ext.uri != RtpHeaderExtensionUri::TransportWideCcDraft01)
                    .map(|ext| (ext.uri, ext.id))
                    .collect(),
                consumable
                    .codecs
                    .iter()
                    .map(|codec| (codec.payload_type(), codec.payload_type()))
                    .collect(),
            )
        );
    }
}

#[test]
fn ids_of_a_consumer_are_the_ones_of_the_router_even_if_other_codec_of_the_capabilities_matches() {
    let parameters = |profile_level_id: &'static str| {
        RtpCodecParametersParameters::from([
            ("packetization-mode", 1_u32.into()),
            ("profile-level-id", profile_level_id.into()),
        ])
    };
    // Same profile.
    let caps = generate_router_rtp_capabilities(
        ["42e01f", "42e034"]
            .into_iter()
            .map(|profile_level_id| RouterRtpCodecCapability::Video {
                mime_type: MimeTypeVideo::H264,
                preferred_payload_type: None,
                clock_rate: NonZeroU32::new(90000).unwrap(),
                parameters: parameters(profile_level_id),
                rtcp_feedback: vec![],
            })
            .collect(),
    )
    .expect("Failed to generate router RTP capabilities");
    let consumable = RtpParameters {
        codecs: vec![video_parameters(
            MimeTypeVideo::H264,
            102,
            parameters("42e034"),
        )],
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(11111111),
            ..RtpEncodingParameters::default()
        }],
        ..RtpParameters::default()
    };

    assert_eq!(get_consumer_ids(&consumable, &caps).2, [(102, 102)]);
}

#[test]
fn ids_of_a_consumer_are_the_ones_of_the_remote_side() {
    let none = RtpCodecParametersParameters::default();
    let apt = |apt: u32| RtpCodecParametersParameters::from([("apt", apt.into())]);
    let red = || RtpCodecParametersParameters::from([("111/111", "".into())]);
    let caps = consumer_ids_router_capabilities();

    assert_eq!(
        get_consumer_ids(
            &consumer_ids_consumable_rtp_parameters(MediaKind::Video, &caps),
            &RtpCapabilities {
                codecs: vec![
                    video_capability(MimeTypeVideo::Rtx, 121, apt(120)),
                    video_capability(MimeTypeVideo::Vp8, 96, none.clone()),
                    video_capability(MimeTypeVideo::Rtx, 97, apt(96)),
                ],
                header_extensions: vec![
                    // Those of the other kind are ignored.
                    header_extension(MediaKind::Audio, RtpHeaderExtensionUri::Mid, 9),
                    header_extension(MediaKind::Video, RtpHeaderExtensionUri::Mid, 4),
                    header_extension(
                        MediaKind::Video,
                        RtpHeaderExtensionUri::TransportWideCcDraft01,
                        1
                    ),
                    // It does not fit in one-byte headers.
                    header_extension(
                        MediaKind::Video,
                        RtpHeaderExtensionUri::VideoOrientation,
                        15
                    ),
                ],
            }
        ),
        (
            vec![(96, none.clone()), (97, apt(96))],
            vec![
                (RtpHeaderExtensionUri::Mid, 4),
                (RtpHeaderExtensionUri::TransportWideCcDraft01, 1),
            ],
            vec![(102, 96), (103, 97)],
        )
    );

    assert_eq!(
        get_consumer_ids(
            &consumer_ids_consumable_rtp_parameters(MediaKind::Audio, &caps),
            &RtpCapabilities {
                codecs: vec![
                    audio_capability(MimeTypeAudio::Red, 63, red()),
                    audio_capability(MimeTypeAudio::Opus, 111, none.clone()),
                ],
                header_extensions: vec![],
            }
        ),
        (
            vec![(111, none), (63, red())],
            vec![],
            vec![(100, 111), (101, 63)],
        )
    );
}

#[test]
fn ids_of_a_consumer_are_the_ones_of_the_router_just_in_codecs_whose_payload_type_is_not_valid() {
    let apt = |apt: u32| RtpCodecParametersParameters::from([("apt", apt.into())]);
    let caps = consumer_ids_router_capabilities();

    assert_eq!(
        get_consumer_ids(
            &consumer_ids_consumable_rtp_parameters(MediaKind::Video, &caps),
            &RtpCapabilities {
                codecs: vec![
                    video_capability(
                        MimeTypeVideo::Vp8,
                        96,
                        RtpCodecParametersParameters::default()
                    ),
                    video_capability(MimeTypeVideo::Rtx, u8::MAX, apt(96)),
                ],
                header_extensions: vec![],
            },
        ),
        (
            vec![
                (96, RtpCodecParametersParameters::default()),
                (103, apt(96))
            ],
            vec![],
            vec![(102, 96), (103, 103)],
        )
    );
}

#[test]
fn ids_of_a_consumer_are_the_ones_of_the_router_if_those_of_the_remote_side_are_repeated() {
    let none = RtpCodecParametersParameters::default();
    let apt = |apt: u32| RtpCodecParametersParameters::from([("apt", apt.into())]);
    let caps = consumer_ids_router_capabilities();

    assert_eq!(
        get_consumer_ids(
            &consumer_ids_consumable_rtp_parameters(MediaKind::Video, &caps),
            &RtpCapabilities {
                codecs: vec![
                    video_capability(MimeTypeVideo::Vp8, 96, none.clone()),
                    video_capability(MimeTypeVideo::Rtx, 96, apt(96)),
                ],
                header_extensions: vec![
                    header_extension(MediaKind::Video, RtpHeaderExtensionUri::Mid, 1),
                    header_extension(
                        MediaKind::Video,
                        RtpHeaderExtensionUri::TransportWideCcDraft01,
                        1
                    ),
                ],
            }
        ),
        (
            vec![(102, none), (103, apt(102))],
            vec![(RtpHeaderExtensionUri::Mid, 1)],
            vec![(102, 102), (103, 103)],
        )
    );
}
