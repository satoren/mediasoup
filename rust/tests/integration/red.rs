use crate::test_utils::create_rtp_packet;
use futures_lite::future;
use mediasoup::prelude::*;
use std::env;
use std::num::{NonZeroU32, NonZeroU8};

const OPUS_PAYLOAD_TYPE: u8 = 111;
const RED_PAYLOAD_TYPE: u8 = 63;
const SSRC: u32 = 11111111;
const PRIMARY_BLOCK_DATA: [u8; 4] = [0x31, 0x32, 0x33, 0x34];

fn init() {
    let mut builder = env_logger::builder();

    if env::var(env_logger::DEFAULT_FILTER_ENV).is_err() {
        builder.filter_level(log::LevelFilter::Off);
    }

    let _ = builder.is_test(true).try_init();
}

fn media_codecs() -> Vec<RouterRtpCodecCapability> {
    [MimeTypeAudio::Opus, MimeTypeAudio::Red]
        .map(|mime_type| RouterRtpCodecCapability::Audio {
            mime_type,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(48000).unwrap(),
            channels: NonZeroU8::new(2).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![],
        })
        .into()
}

fn producer_codecs() -> Vec<RtpCodecParameters> {
    [
        (
            MimeTypeAudio::Opus,
            OPUS_PAYLOAD_TYPE,
            RtpCodecParametersParameters::from([("useinbandfec", 1_u32.into())]),
        ),
        (
            MimeTypeAudio::Red,
            RED_PAYLOAD_TYPE,
            RtpCodecParametersParameters::default(),
        ),
    ]
    .map(
        |(mime_type, payload_type, parameters)| RtpCodecParameters::Audio {
            mime_type,
            payload_type,
            clock_rate: NonZeroU32::new(48000).unwrap(),
            channels: NonZeroU8::new(2).unwrap(),
            parameters,
            rtcp_feedback: vec![],
        },
    )
    .into()
}

fn audio_producer_options() -> ProducerOptions {
    ProducerOptions::new(
        MediaKind::Audio,
        RtpParameters {
            codecs: producer_codecs(),
            encodings: vec![RtpEncodingParameters {
                ssrc: Some(SSRC),
                ..RtpEncodingParameters::default()
            }],
            ..RtpParameters::default()
        },
    )
}

/// RED payload with two redundant blocks and the primary block, all of them having the given block
/// payload type.
fn build_red_payload(block_payload_type: u8) -> Vec<u8> {
    let mut payload = vec![
        // Block header 1: F=1, ts offset=1920, block length=3.
        0x80 | block_payload_type,
        0x1e,
        0x00,
        0x03,
        // Block header 2: F=1, ts offset=960, block length=2.
        0x80 | block_payload_type,
        0x0f,
        0x00,
        0x02,
        // Final block header: F=0.
        block_payload_type,
        // Block 1 data.
        0x11,
        0x12,
        0x13,
        // Block 2 data.
        0x21,
        0x22,
    ];

    payload.extend_from_slice(&PRIMARY_BLOCK_DATA);

    payload
}

/// Adds One-Byte header extensions to a packet with a fixed header.
fn with_extensions(packet: &[u8], extensions: &[(u8, &str)]) -> Vec<u8> {
    let mut data = Vec::new();

    for (id, value) in extensions {
        data.push(id << 4 | (value.len() as u8 - 1));
        data.extend_from_slice(value.as_bytes());
    }

    data.resize(data.len().next_multiple_of(4), 0);

    let mut result = packet[..12].to_vec();

    result[0] |= 0x10;
    result.extend_from_slice(&[0xbe, 0xde]);
    result.extend_from_slice(&(data.len() as u16 / 4).to_be_bytes());
    result.extend_from_slice(&data);
    result.extend_from_slice(&packet[12..]);

    result
}

fn get_payload_type(rtp_packet: &[u8]) -> u8 {
    rtp_packet[1] & 0x7f
}

fn get_seq(rtp_packet: &[u8]) -> u16 {
    u16::from_be_bytes([rtp_packet[2], rtp_packet[3]])
}

fn get_payload(rtp_packet: &[u8]) -> &[u8] {
    let mut offset = 12 + usize::from(rtp_packet[0] & 0x0f) * 4;

    if rtp_packet[0] & 0x10 != 0 {
        offset += 4 + usize::from(u16::from_be_bytes([
            rtp_packet[offset + 2],
            rtp_packet[offset + 3],
        ])) * 4;
    }

    &rtp_packet[offset..]
}

struct Context {
    _worker: Worker,
    router: Router,
    transport: DirectTransport,
}

impl Context {
    async fn new() -> Self {
        init();

        let worker = WorkerManager::new()
            .create_worker(WorkerSettings::default())
            .await
            .expect("Failed to create worker");
        let router = worker
            .create_router(RouterOptions::new(media_codecs()))
            .await
            .expect("Failed to create router");
        let transport = router
            .create_direct_transport(DirectTransportOptions::default())
            .await
            .expect("Failed to create Direct transport");

        Self {
            _worker: worker,
            router,
            transport,
        }
    }

    fn capabilities(&self) -> RtpCapabilities {
        let router_capabilities = self.router.rtp_capabilities();

        RtpCapabilities {
            codecs: router_capabilities.codecs.clone(),
            header_extensions: router_capabilities.header_extensions.clone(),
        }
    }

    fn capabilities_with(&self, mime_type: MimeTypeAudio) -> RtpCapabilities {
        let mut capabilities = self.capabilities();

        capabilities.codecs.retain(|codec| {
            matches!(codec, RtpCodecCapability::Audio { mime_type: codec_mime_type, .. }
                if *codec_mime_type == mime_type)
        });

        capabilities
    }

    fn mapped_payload_type(&self, mime_type: MimeTypeAudio) -> u8 {
        self.capabilities_with(mime_type).codecs[0].preferred_payload_type()
    }

    async fn produce(&self, options: ProducerOptions) -> Producer {
        self.transport
            .produce(options)
            .await
            .expect("Failed to produce audio")
    }

    async fn consume(
        &self,
        producer: &Producer,
        capabilities: RtpCapabilities,
        ignore_dtx: bool,
    ) -> (Consumer, async_channel::Receiver<Vec<u8>>) {
        let mut options = ConsumerOptions::new(producer.id(), capabilities);

        options.ignore_dtx = ignore_dtx;

        let consumer = self
            .transport
            .consume(options)
            .await
            .expect("Failed to consume audio");
        let (tx, rx) = async_channel::unbounded();

        consumer
            .on_rtp(move |packet| {
                let _ = tx.try_send(packet.to_vec());
            })
            .detach();

        (consumer, rx)
    }
}

fn send(producer: &Producer, packet: Vec<u8>) {
    let Producer::Direct(producer) = producer else {
        panic!("Expected direct producer");
    };

    producer.send(packet).expect("Failed to send RTP packet");
}

fn packet(payload_type: u8, seq: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
    create_rtp_packet(SSRC, payload_type, seq, timestamp, Some(payload))
}

#[test]
fn router_rtp_capabilities_include_red_codec() {
    future::block_on(async move {
        let context = Context::new().await;
        let codecs = context.capabilities_with(MimeTypeAudio::Red).codecs;

        assert_eq!(codecs.len(), 1);
        assert_eq!(codecs[0].clock_rate().get(), 48000);
    });
}

#[test]
fn consume_keeps_red_codec_only_if_supported_by_the_remote_endpoint() {
    future::block_on(async move {
        let context = Context::new().await;
        let producer = context.produce(audio_producer_options()).await;
        let opus_payload_type = context.mapped_payload_type(MimeTypeAudio::Opus);
        let codecs = |consumer: &Consumer| {
            consumer
                .rtp_parameters()
                .codecs
                .iter()
                .map(|codec| {
                    (
                        codec.mime_type(),
                        codec.payload_type(),
                        codec.parameters().clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let opus = (
            MimeType::Audio(MimeTypeAudio::Opus),
            opus_payload_type,
            RtpCodecParametersParameters::from([("useinbandfec", 1_u32.into())]),
        );
        let red = (
            MimeType::Audio(MimeTypeAudio::Red),
            context.mapped_payload_type(MimeTypeAudio::Red),
            // It references the payload type of the Router rather than the one of the Producer.
            RtpCodecParametersParameters::from([(
                format!("{opus_payload_type}/{opus_payload_type}"),
                "".into(),
            )]),
        );

        let (red_consumer, _) = context
            .consume(&producer, context.capabilities(), false)
            .await;

        assert_eq!(codecs(&red_consumer), [opus.clone(), red]);

        let (non_red_consumer, _) = context
            .consume(
                &producer,
                context.capabilities_with(MimeTypeAudio::Opus),
                false,
            )
            .await;

        assert_eq!(codecs(&non_red_consumer), [opus]);
    });
}

#[test]
fn can_consume_returns_false_if_the_remote_endpoint_just_supports_red() {
    future::block_on(async move {
        let context = Context::new().await;
        let producer = context.produce(audio_producer_options()).await;

        assert!(!context.router.can_consume(
            &producer.id(),
            &context.capabilities_with(MimeTypeAudio::Red)
        ));
    });
}

#[test]
fn red_packets_are_forwarded_to_consumers_supporting_red_and_unwrapped_for_others() {
    future::block_on(async move {
        let context = Context::new().await;
        let producer = context.produce(audio_producer_options()).await;
        let opus_payload_type = context.mapped_payload_type(MimeTypeAudio::Opus);
        let red_payload_type = context.mapped_payload_type(MimeTypeAudio::Red);

        // Ensure that payload types are really mapped.
        assert_ne!(opus_payload_type, OPUS_PAYLOAD_TYPE);
        assert_ne!(red_payload_type, RED_PAYLOAD_TYPE);

        let (_red_consumer, red_rx) = context
            .consume(&producer, context.capabilities(), false)
            .await;
        let (_non_red_consumer, non_red_rx) = context
            .consume(
                &producer,
                context.capabilities_with(MimeTypeAudio::Opus),
                false,
            )
            .await;

        // Send a RED packet and a regular Opus packet.
        send(
            &producer,
            packet(
                RED_PAYLOAD_TYPE,
                1000,
                960_000,
                &build_red_payload(OPUS_PAYLOAD_TYPE),
            ),
        );
        send(
            &producer,
            packet(OPUS_PAYLOAD_TYPE, 1001, 960_960, &PRIMARY_BLOCK_DATA),
        );

        for (rx, first_payload_type, first_payload) in [
            // It gets the RED packet with mapped payload types, also in its blocks.
            (
                red_rx,
                red_payload_type,
                build_red_payload(opus_payload_type),
            ),
            // It gets the primary block of the RED packet as a regular Opus packet.
            (non_red_rx, opus_payload_type, PRIMARY_BLOCK_DATA.to_vec()),
        ] {
            let first = rx.recv().await.unwrap();
            let second = rx.recv().await.unwrap();

            assert_eq!(get_payload_type(&first), first_payload_type);
            assert_eq!(get_payload(&first), first_payload);
            assert_eq!(get_payload_type(&second), opus_payload_type);
            assert_eq!(get_payload(&second), PRIMARY_BLOCK_DATA);
            assert_eq!(get_seq(&first).wrapping_add(1), get_seq(&second));
        }
    });
}

#[test]
fn the_first_consumer_codec_is_the_media_codec_even_if_the_producer_lists_red_first() {
    future::block_on(async move {
        let context = Context::new().await;
        let mut options = audio_producer_options();

        options.rtp_parameters.codecs.reverse();

        let producer = context.produce(options).await;
        let (consumer, _) = context
            .consume(&producer, context.capabilities(), false)
            .await;

        assert_eq!(
            consumer
                .rtp_parameters()
                .codecs
                .iter()
                .map(RtpCodecParameters::mime_type)
                .collect::<Vec<_>>(),
            [
                MimeType::Audio(MimeTypeAudio::Opus),
                MimeType::Audio(MimeTypeAudio::Red)
            ]
        );
    });
}

#[test]
fn red_packets_create_the_producer_rtp_stream_when_there_is_no_signaled_ssrc() {
    future::block_on(async move {
        let context = Context::new().await;

        for (mid, rid, extensions) in [
            // Single encoding without SSRC nor RID.
            ("AUDIO1", None, vec![(1, "AUDIO1")]),
            // Single encoding with RID.
            ("AUDIO2", Some("r0"), vec![(1, "AUDIO2"), (2, "r0")]),
        ] {
            let extension = |uri, id| RtpHeaderExtensionParameters {
                uri,
                id,
                encrypt: None,
                parameters: RtpCodecParametersParameters::default(),
            };
            let producer = context
                .produce(ProducerOptions::new(
                    MediaKind::Audio,
                    RtpParameters {
                        mid: Some(mid.to_string()),
                        codecs: producer_codecs(),
                        header_extensions: vec![
                            extension(RtpHeaderExtensionUri::Mid, 1),
                            extension(RtpHeaderExtensionUri::RtpStreamId, 2),
                        ],
                        encodings: vec![RtpEncodingParameters {
                            rid: rid.map(str::to_string),
                            ..RtpEncodingParameters::default()
                        }],
                        ..RtpParameters::default()
                    },
                ))
                .await;
            let (_consumer, rx) = context
                .consume(&producer, context.capabilities(), false)
                .await;

            // Just send RED packets, as endpoints may do.
            send(
                &producer,
                with_extensions(
                    &create_rtp_packet(
                        33333333,
                        RED_PAYLOAD_TYPE,
                        1000,
                        960_000,
                        Some(&build_red_payload(OPUS_PAYLOAD_TYPE)),
                    ),
                    &extensions,
                ),
            );

            assert_eq!(
                get_payload_type(&rx.recv().await.unwrap()),
                context.mapped_payload_type(MimeTypeAudio::Red)
            );
        }
    });
}

#[test]
fn invalid_red_packets_are_discarded() {
    future::block_on(async move {
        let context = Context::new().await;
        let producer = context.produce(audio_producer_options()).await;
        let (_consumer, rx) = context
            .consume(&producer, context.capabilities(), false)
            .await;

        // RED packet with a block payload type unknown to the Producer.
        send(
            &producer,
            packet(RED_PAYLOAD_TYPE, 1000, 960_000, &build_red_payload(5)),
        );
        // RED packet with a truncated block header.
        send(
            &producer,
            packet(
                RED_PAYLOAD_TYPE,
                1001,
                960_960,
                &[0x80 | OPUS_PAYLOAD_TYPE, 0x0f],
            ),
        );
        // Valid Opus packet.
        send(
            &producer,
            packet(OPUS_PAYLOAD_TYPE, 1002, 961_920, &PRIMARY_BLOCK_DATA),
        );

        // The first packet received by the Consumer must be the Opus one.
        let received = rx.recv().await.unwrap();

        assert_eq!(
            get_payload_type(&received),
            context.mapped_payload_type(MimeTypeAudio::Opus)
        );
        assert_eq!(get_payload(&received), PRIMARY_BLOCK_DATA);
    });
}

#[test]
fn red_packets_whose_primary_block_is_dtx_are_discarded_if_ignore_dtx_is_set() {
    future::block_on(async move {
        let context = Context::new().await;
        let producer = context.produce(audio_producer_options()).await;
        let (_red_consumer, red_rx) = context
            .consume(&producer, context.capabilities(), true)
            .await;
        let (_non_red_consumer, non_red_rx) = context
            .consume(
                &producer,
                context.capabilities_with(MimeTypeAudio::Opus),
                true,
            )
            .await;
        let mut dtx_payload = vec![
            0x80 | OPUS_PAYLOAD_TYPE,
            0x0f,
            0x00,
            0x04,
            OPUS_PAYLOAD_TYPE,
        ];

        dtx_payload.extend_from_slice(&PRIMARY_BLOCK_DATA);
        // Opus code 0 TOC byte only, which means DTX.
        dtx_payload.push(0x78);

        send(
            &producer,
            packet(RED_PAYLOAD_TYPE, 1000, 960_000, &dtx_payload),
        );
        // Regular RED packet.
        send(
            &producer,
            packet(
                RED_PAYLOAD_TYPE,
                1001,
                960_960,
                &build_red_payload(OPUS_PAYLOAD_TYPE),
            ),
        );

        // The first packet received by both Consumers must be the regular one.
        assert_eq!(
            get_payload(&red_rx.recv().await.unwrap()).len(),
            build_red_payload(OPUS_PAYLOAD_TYPE).len()
        );
        assert_eq!(
            get_payload(&non_red_rx.recv().await.unwrap()),
            PRIMARY_BLOCK_DATA
        );
    });
}

#[test]
fn padding_only_red_packets_are_not_treated_as_invalid_red_packets() {
    future::block_on(async move {
        let context = Context::new().await;
        let producer = context.produce(audio_producer_options()).await;
        let (_red_consumer, red_rx) = context
            .consume(&producer, context.capabilities(), false)
            .await;
        let (_non_red_consumer, non_red_rx) = context
            .consume(
                &producer,
                context.capabilities_with(MimeTypeAudio::Opus),
                false,
            )
            .await;
        let red_payload = build_red_payload(OPUS_PAYLOAD_TYPE);

        send(
            &producer,
            packet(RED_PAYLOAD_TYPE, 1000, 960_000, &red_payload),
        );

        // Padding-only packet with RED payload type (as sent by Chrome for BWE).
        let mut padding = [0; 50];

        padding[49] = 50;

        let mut padding_only_packet = packet(RED_PAYLOAD_TYPE, 1001, 960_000, &padding);

        padding_only_packet[0] |= 0x20;
        send(&producer, padding_only_packet);
        send(
            &producer,
            packet(RED_PAYLOAD_TYPE, 1002, 960_960, &red_payload),
        );

        // No sequence number gap must be seen by receivers.
        for rx in [red_rx, non_red_rx] {
            let first = rx.recv().await.unwrap();
            let second = rx.recv().await.unwrap();

            assert_eq!(get_seq(&first).wrapping_add(1), get_seq(&second));
        }

        // The Producer must not discard the padding-only packet as invalid.
        let stats = producer.get_stats().await.expect("Failed to get stats");
        let packets_discarded = stats.iter().find_map(|stats| match stats {
            Stats::InboundRtp(stats) => Some(stats.packets_discarded),
            _ => None,
        });

        assert_eq!(packets_discarded, Some(0));
    });
}
