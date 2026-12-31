//! Entry points of the fuzzer in `fuzz/`. They must not panic no matter which data is given.

use crate::channel::{ChannelRequest, HandlerId, RouterEntity};
use crate::fbs;
use crate::fbs::channel::ChannelRequestBody as Body;
use crate::fbs::rtc::rtp::types as rtp;
use crate::fbs::rtc::transport_types::ListenInfo;
use crate::net::{NetEvent, PacketSource, SocketId};
use crate::rtc::dtls::{is_dtls, DtlsContext, DtlsRole, DtlsTransport};
use crate::rtc::ecn::Ecn;
use crate::rtc::ice::{IceServer, StunPacket};
use crate::rtc::keys::{RouterKey, TransportKey};
use crate::rtc::port_manager::Protocol;
use crate::rtc::router::Router;
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::sctp::{Association, Message, SctpOptions, SendMessageOptions};
use crate::rtc::srtp::{SrtpCryptoSuite, SrtpSession};
use crate::rtc::subchannels_codec::Subchannels;
use crate::rtc::transport_tuple::TransportTuple;
use crate::shared::{Shared, SocketOwner};
use planus::ReadAsRoot;
use std::net::SocketAddr;
use std::rc::Rc;

/// Takes values out of the fuzzer data. It gives zeroes once there is no more.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn u8(&mut self) -> u8 {
        self.bytes(1).first().copied().unwrap_or(0)
    }

    fn u16(&mut self) -> u16 {
        u16::from(self.u8()) << 8 | u16::from(self.u8())
    }

    fn bytes(&mut self, len: usize) -> &'a [u8] {
        let (bytes, rest) = self.0.split_at(len.min(self.0.len()));

        self.0 = rest;

        bytes
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn address(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

pub fn rtcp(data: &[u8]) {
    if let Some(packet) = rtcp::CompoundPacket::parse(data) {
        let data = packet.to_vec();

        assert_eq!(data.len(), packet.len());

        // What we serialize must be always valid.
        if !packet.packets.is_empty() {
            assert!(rtcp::CompoundPacket::parse(&data).is_some());
        }
    }
}

pub fn subchannels(data: &[u8]) {
    let mut payload = data.to_vec();

    if let Some(subchannels) = Subchannels::decode(&mut payload) {
        if subchannels.encode(&mut payload) {
            assert!(Subchannels::decode(&mut payload).is_some());
        }
    }
}

pub fn stun(data: &[u8]) {
    let mut input = Input(data);
    let mut server = IceServer::new("local".to_owned(), "password".to_owned(), 30);
    let mut now_us = 0;

    while !input.is_empty() {
        let port = u16::from(input.u8() % 4) + 1;
        let len = input.u8();
        let packet = input.bytes(usize::from(len));
        let tuple = TransportTuple::new(
            Protocol::Udp,
            SocketId(1),
            address(1000),
            None,
            address(port),
        );

        now_us += i64::from(input.u16()) * 1000;

        if let Some(packet) = StunPacket::parse(packet) {
            server.process_stun_packet(&packet, &tuple, now_us);
        }

        server.handle_timeout(now_us);
        while server.poll_event().is_some() {}
    }
}

pub fn dtls(data: &[u8]) {
    thread_local! {
        static CONTEXT: Rc<DtlsContext> =
            Rc::new(DtlsContext::generate().expect("cannot generate certificate"));
    }

    let mut input = Input(data);
    let context = CONTEXT.with(Rc::clone);
    let mut transports = [DtlsRole::Client, DtlsRole::Server].map(|role| {
        let mut transport = DtlsTransport::new(Rc::clone(&context), 0);

        transport.set_remote_fingerprint(context.fingerprints()[0].clone());
        transport.run(role, 0);
        transport
    });
    let mut now_us = 0;

    // Everything is exchanged, with some corrupted, lost or made up packets.
    for _ in 0..200 {
        let mut idle = true;

        for from in 0..2 {
            while let Some(event) = transports[from].poll_event() {
                let crate::rtc::dtls::DtlsEvent::SendData(mut data) = event else {
                    continue;
                };

                idle = false;

                match input.u8() {
                    1 => continue,
                    2 => {
                        let index = usize::from(input.u16()) % data.len();

                        data[index] ^= input.u8();
                    }
                    3 => data.truncate(usize::from(input.u16()) % data.len()),
                    4 => {
                        let len = usize::from(input.u8());

                        data = input.bytes(len).to_vec();
                    }
                    _ => {}
                }

                if is_dtls(&data) {
                    transports[1 - from].process_dtls_data(&data, now_us);
                }
            }
        }

        if idle && input.is_empty() {
            break;
        }

        now_us += 200_000;

        for transport in &mut transports {
            transport.handle_timeout(now_us);
        }
    }
}

pub fn srtp(data: &[u8]) {
    for suite in [
        SrtpCryptoSuite::AeadAes256Gcm,
        SrtpCryptoSuite::AesCm128HmacSha180,
    ] {
        let (key_len, salt_len) = suite.master_lens();
        let key = vec![7; key_len + salt_len];
        let (Ok(mut sender), Ok(mut receiver)) =
            (SrtpSession::new(suite, &key), SrtpSession::new(suite, &key))
        else {
            return;
        };
        let _ = receiver.decrypt_srtp(&mut data.to_vec());
        let _ = receiver.decrypt_srtcp(&mut data.to_vec());

        // What we encrypt can be decrypted.
        if Packet::parse(data.to_vec()).is_some() {
            let mut buffer = data.to_vec();

            buffer.resize(data.len() + sender.rtp_trailer_len(), 0);

            if let Some(len) = sender.encrypt_rtp(&mut buffer, data.len()) {
                assert_eq!(
                    receiver.decrypt_srtp(&mut buffer[..len]).as_deref(),
                    Some(data)
                );
            }
        }
    }
}

pub fn sctp(data: &[u8]) {
    let mut input = Input(data);
    let new = || Association::new(SctpOptions::default(), /*is_data_channel*/ true);
    let mut associations = [new(), new()];
    let mut now_us = 0;

    if input.u8() & 1 == 0 {
        associations[0].connect(now_us);
    }

    for _ in 0..300 {
        let mut idle = true;

        for from in 0..2 {
            while let Some(mut data) = associations[from].poll_transmit() {
                idle = false;

                match input.u8() {
                    1 => continue,
                    2 => {
                        let index = usize::from(input.u16()) % data.len();

                        data[index] ^= input.u8();
                    }
                    3 => data.truncate(usize::from(input.u16()) % data.len()),
                    // Chunks made up in an otherwise valid packet.
                    4 => {
                        let len = usize::from(input.u8());

                        data.truncate(12);
                        data.extend_from_slice(input.bytes(len));
                    }
                    _ => {}
                }

                associations[1 - from].receive(&data, now_us);
            }

            while associations[from].poll_event().is_some() {}
        }

        if input.is_empty() {
            if idle {
                break;
            }
        } else {
            let operation = input.u8();
            let association = &mut associations[usize::from(operation >> 7)];

            match operation & 7 {
                0..=3 => {
                    let options = SendMessageOptions {
                        unordered: operation & 8 != 0,
                        lifetime_us: (operation & 16 != 0).then_some(100_000),
                        max_retransmissions: (operation & 32 != 0).then_some(1),
                        lifecycle_id: None,
                    };
                    let message = Message {
                        stream_id: u16::from(input.u8()),
                        ppid: 51,
                        payload: vec![1; usize::from(input.u16())],
                    };

                    association.send_message(message, &options, now_us);
                }
                4 => {
                    association.reset_streams(&[u16::from(input.u8())], now_us);
                }
                5 => association.shutdown(now_us),
                6 => association.close(),
                _ => {}
            }
        }

        now_us += i64::from(input.u8()) * 10_000;

        for association in &mut associations {
            if association
                .next_timeout()
                .is_some_and(|timeout| timeout <= now_us)
            {
                association.handle_timeout(now_us);
            }
        }
    }
}

const CODECS: [(&str, u8, u32); 6] = [
    ("video/VP8", 101, 90000),
    ("video/VP9", 103, 90000),
    ("video/H264", 105, 90000),
    ("video/AV1", 107, 90000),
    ("video/H265", 109, 90000),
    ("audio/opus", 111, 48000),
];
/// Encodings of the video Producers.
const NUM_LAYERS: usize = 3;

const EXTENSIONS: [(rtp::RtpHeaderExtensionUriType, u8); 11] = {
    use rtp::RtpHeaderExtensionUriType::*;

    [
        (Mid, 1),
        (RtpStreamId, 2),
        (RepairedRtpStreamId, 3),
        (AbsSendTime, 4),
        (TransportWideCc01, 5),
        (SsrcAudioLevel, 6),
        (DependencyDescriptor, 7),
        (VideoOrientation, 8),
        (AbsCaptureTime, 9),
        (PlayoutDelay, 10),
        (MediasoupPacketId, 11),
    ]
};

/// Router with Producers of all codecs in a PlainTransport, each one consumed by a regular Consumer and by a
/// pipe one in another PlainTransport.
struct Session {
    shared: Rc<Shared>,
    router: Router,
    transports: Vec<TransportKey>,
    now_us: i64,
    /// Whether requests must succeed. Otherwise the fuzzer would be testing nothing.
    is_setup: bool,
    seqs: [u16; CODECS.len() * NUM_LAYERS],
    timestamps: [u32; CODECS.len() * NUM_LAYERS],
}

fn producer_ssrc(codec: usize, layer: usize) -> u32 {
    (1000 * (codec + 1) + layer) as u32
}

fn rtp_parameters(
    codec: usize,
    ssrc_base: u32,
    encodings: usize,
    supports_ccfb: bool,
) -> rtp::RtpParameters {
    let (mime_type, payload_type, clock_rate) = CODECS[codec];
    let is_video = codec < 5;
    let feedback = |type_: &str, parameter: &str| rtp::RtcpFeedback {
        type_: type_.to_owned(),
        parameter: Some(parameter.to_owned()),
    };
    let mut codecs = vec![rtp::RtpCodecParameters {
        mime_type: mime_type.to_owned(),
        payload_type,
        clock_rate,
        rtcp_feedback: Some(vec![
            feedback("nack", ""),
            feedback("nack", "pli"),
            feedback("ccm", "fir"),
            if supports_ccfb {
                feedback("ack", "ccfb")
            } else {
                feedback("transport-cc", "")
            },
        ]),
        ..Default::default()
    }];

    if is_video {
        codecs.push(rtp::RtpCodecParameters {
            mime_type: "video/rtx".to_owned(),
            payload_type: payload_type + 1,
            clock_rate,
            parameters: Some(vec![rtp::KeyValueParametersEntry {
                key: "apt".to_owned(),
                value: rtp::KeyValueParametersValue::KeyValueParametersInteger(Box::new(
                    rtp::KeyValueParametersInteger {
                        value: i32::from(payload_type),
                    },
                )),
            }]),
            rtcp_feedback: supports_ccfb.then(|| vec![feedback("ack", "ccfb")]),
            ..Default::default()
        });
    }

    rtp::RtpParameters {
        codecs,
        header_extensions: EXTENSIONS
            .iter()
            .map(|(uri, id)| rtp::RtpHeaderExtensionParameters {
                uri: *uri,
                id: *id,
                ..Default::default()
            })
            .collect(),
        encodings: (0..encodings as u32)
            .map(|layer| rtp::RtpEncodingParameters {
                ssrc: Some(ssrc_base + layer),
                rtx: is_video.then(|| {
                    Box::new(rtp::RtpRtxParameters {
                        ssrc: ssrc_base + layer + 100,
                    })
                }),
                scalability_mode: scalability_mode(codec),
                ..Default::default()
            })
            .collect(),
        rtcp: Box::new(rtp::RtcpParameters {
            cname: Some("cname".to_owned()),
            reduced_size: true,
        }),
        ..Default::default()
    }
}

/// VP9 and AV1 have a single SVC stream.
fn scalability_mode(codec: usize) -> Option<String> {
    match codec {
        0 | 2 | 4 => Some("L1T3".to_owned()),
        1 | 3 => Some("L3T3".to_owned()),
        _ => None,
    }
}

fn num_encodings(codec: usize) -> usize {
    if matches!(codec, 0 | 2 | 4) {
        NUM_LAYERS
    } else {
        1
    }
}

impl Session {
    /// Producers and Consumers support RFC 8888 or transport-cc.
    fn new(supports_ccfb: bool) -> Self {
        thread_local! {
            static SHARED: Rc<Shared> = Rc::new(Shared::new_for_tests());
        }

        let shared = SHARED.with(Rc::clone);
        let router =
            Router::new(&shared, RouterKey::default(), "router").expect("cannot create the Router");
        let now_us = shared.clock.now_us();
        let mut session = Self {
            shared,
            router,
            transports: Vec::new(),
            now_us,
            is_setup: true,
            seqs: [0; CODECS.len() * NUM_LAYERS],
            timestamps: [0; CODECS.len() * NUM_LAYERS],
        };

        for (id, port) in [("send", 9), ("recv", 9)] {
            session.create_transport(id, port);
        }

        for codec in 0..CODECS.len() {
            session.produce_and_consume(codec, supports_ccfb);
        }

        session.request(
            "send",
            Body::TransportProduceData(Box::new(fbs::rtc::TransportProduceDataRequest {
                data_producer_id: "dp".to_owned(),
                type_: fbs::rtc::data_producer_types::Type::Sctp,
                sctp_stream_parameters: Some(Box::default()),
                ..Default::default()
            })),
        );
        session.request(
            "recv",
            Body::TransportConsumeData(Box::new(fbs::rtc::TransportConsumeDataRequest {
                data_consumer_id: "dc".to_owned(),
                data_producer_id: "dp".to_owned(),
                type_: fbs::rtc::data_consumer_types::Type::Sctp,
                sctp_stream_parameters: Some(Box::default()),
                ..Default::default()
            })),
        );
        session.is_setup = false;
        session
    }

    /// Once set up it is ignored if it fails.
    fn request(&mut self, handler_id: &str, body: Body) {
        let mut builder = planus::Builder::new();
        let message = builder
            .finish(
                fbs::channel::ChannelRequest {
                    id: 1,
                    handler_id: handler_id.to_owned(),
                    body,
                },
                None,
            )
            .to_vec();
        let request = fbs::channel::ChannelRequestRef::read_as_root(&message)
            .and_then(|request| ChannelRequest::new(&self.shared.channel, request))
            .expect("valid request");
        let result = match self.shared.registrator.handler(handler_id) {
            Some(HandlerId::RouterEntity(_, entity)) => {
                self.router.handle_entity_request(entity, &request)
            }
            _ => self.router.handle_request(&request),
        };

        if let Err(error) = result {
            assert!(!self.is_setup, "{} failed: {error}", request.method);
            request.reject(&error);
        }
    }

    fn create_transport(&mut self, id: &str, port: u16) {
        let base = fbs::rtc::TransportOptions {
            enable_bwe: true,
            enable_sctp: true,
            enable_l4s: true,
            max_send_message_size: 262_144,
            max_receive_message_size: 262_144,
            sctp_send_buffer_size: 262_144,
            sctp_per_stream_send_queue_limit: 262_144,
            sctp_max_receiver_window_buffer_size: 262_144,
            ..Default::default()
        };

        self.request(
            "router",
            Body::RouterCreatePlainTransport(Box::new(
                fbs::rtc::RouterCreatePlainTransportRequest {
                    transport_id: id.to_owned(),
                    options: Box::new(fbs::rtc::PlainTransportOptions {
                        base: Box::new(base),
                        listen_info: Box::new(ListenInfo {
                            ip: "127.0.0.1".to_owned(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                },
            )),
        );
        self.request(
            id,
            Body::PlainTransportConnect(Box::new(fbs::rtc::PlainTransportConnectRequest {
                ip: Some("127.0.0.1".to_owned()),
                port: Some(port),
                ..Default::default()
            })),
        );

        let Some(HandlerId::RouterEntity(_, RouterEntity::Transport(key))) =
            self.shared.registrator.handler(id)
        else {
            panic!("the Transport must exist");
        };

        self.transports.push(key);
    }

    fn produce_and_consume(&mut self, codec: usize, supports_ccfb: bool) {
        let encodings = num_encodings(codec);
        let payload_type = CODECS[codec].1;
        let kind = if codec < 5 {
            rtp::MediaKind::Video
        } else {
            rtp::MediaKind::Audio
        };
        let mapped_ssrc = |layer: usize| producer_ssrc(codec, layer) + 50_000;

        self.request(
            "send",
            Body::TransportProduce(Box::new(fbs::rtc::TransportProduceRequest {
                producer_id: format!("p{codec}"),
                kind,
                rtp_parameters: Box::new(rtp_parameters(
                    codec,
                    producer_ssrc(codec, 0),
                    encodings,
                    supports_ccfb,
                )),
                rtp_mapping: Box::new(fbs::rtc::ProducerRtpMapping {
                    codecs: vec![fbs::rtc::ProducerRtpCodecMapping {
                        payload_type,
                        mapped_payload_type: payload_type,
                    }],
                    encodings: (0..encodings)
                        .map(|layer| fbs::rtc::ProducerRtpEncodingMapping {
                            rid: None,
                            ssrc: Some(producer_ssrc(codec, layer)),
                            mapped_ssrc: mapped_ssrc(layer),
                        })
                        .collect(),
                }),
                enable_mediasoup_packet_id_header_extension: true,
                ..Default::default()
            })),
        );

        for (id, type_, num) in [
            ("c", rtp::RtpParametersType::Simulcast, 1),
            ("pc", rtp::RtpParametersType::Pipe, encodings),
        ] {
            let ssrc = producer_ssrc(codec, 0) + if num == 1 { 100_000 } else { 200_000 };
            let mut parameters = rtp_parameters(codec, ssrc, num, supports_ccfb);

            if encodings > 1 && id == "c" {
                parameters.encodings[0].scalability_mode = Some("L3T3".to_owned());
            }

            self.request(
                "recv",
                Body::TransportConsume(Box::new(fbs::rtc::TransportConsumeRequest {
                    consumer_id: format!("{id}{codec}"),
                    producer_id: format!("p{codec}"),
                    kind,
                    rtp_parameters: Box::new(parameters),
                    type_,
                    consumable_rtp_encodings: (0..encodings)
                        .map(|layer| rtp::RtpEncodingParameters {
                            ssrc: Some(mapped_ssrc(layer)),
                            scalability_mode: scalability_mode(codec),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                })),
            );
        }
    }

    fn receive(&mut self, transport: usize, data: &[u8]) {
        let key = self.transports[transport];
        let source = PacketSource {
            protocol: Protocol::Udp,
            // NOTE: The tuple is fixed up by the Transport.
            socket_id: self.router.plain_socket_id_for_fuzzing(key),
            listener_id: SocketId(0),
            local_address: address(1),
            remote_address: address(9),
        };

        self.router.handle_net_event(
            key,
            NetEvent::Packet {
                owner: SocketOwner::Transport(RouterKey::default(), key),
                source,
                // NOTE: Some packets are marked, always the same ones.
                ecn: Ecn::from_bits(data.last().copied().unwrap_or(0)),
                data,
            },
            self.now_us,
        );
    }

    fn receive_rtp(&mut self, input: &mut Input<'_>) {
        let stream = usize::from(input.u8());
        let codec = stream % CODECS.len();
        let layer = stream / CODECS.len() % num_encodings(codec);
        let index = codec * NUM_LAYERS + layer;
        let flags = input.u8();
        let seq_delta = input.u8() as i8;
        let is_rtx = flags & 1 != 0 && codec < 5;

        self.seqs[index] = self.seqs[index].wrapping_add_signed(if flags & 2 != 0 {
            i16::from(seq_delta)
        } else {
            1
        });
        self.timestamps[index] = self.timestamps[index].wrapping_add(if flags & 4 != 0 {
            3000
        } else if flags & 8 != 0 {
            u32::from(input.u16()) << 16
        } else {
            0
        });

        let mut packet = vec![
            0x80 | (flags & 0x30),
            CODECS[codec].1 + u8::from(is_rtx) | (flags & 0x80),
        ];

        packet.extend_from_slice(&self.seqs[index].to_be_bytes());
        packet.extend_from_slice(&self.timestamps[index].to_be_bytes());
        packet.extend_from_slice(
            &(producer_ssrc(codec, layer) + if is_rtx { 100 } else { 0 }).to_be_bytes(),
        );

        // With one byte or two bytes header extensions.
        if flags & 0x10 != 0 {
            let len = usize::from(input.u8() % 32);
            let mut extensions = input.bytes(len * 4).to_vec();

            extensions.resize(len * 4, 0);
            packet.extend_from_slice(if input.u8() & 1 == 0 {
                &[0xBE, 0xDE]
            } else {
                &[0x10, 0x00]
            });
            packet.extend_from_slice(&(len as u16).to_be_bytes());
            packet.extend_from_slice(&extensions);
        }

        let len = usize::from(input.u8());

        packet.extend_from_slice(input.bytes(len));
        self.receive(0, &packet);
    }

    /// Feedback about what Consumers send.
    fn receive_feedback(&mut self, input: &mut Input<'_>) {
        const TYPES: [(u8, u8); 8] = [
            (200, 0),
            (201, 1),
            (205, 1),
            (205, 11),
            (205, 15),
            (206, 1),
            (206, 4),
            (206, 15),
        ];

        let selector = input.u8();
        let (type_, count) = TYPES[usize::from(selector) % TYPES.len()];
        let ssrc = producer_ssrc(usize::from(input.u8()) % CODECS.len(), 0) + 100_000;
        let words = usize::from(input.u8() % 32);
        let mut packet = vec![0x80 | count, type_];

        packet.extend_from_slice(&(words as u16 + 2).to_be_bytes());
        packet.extend_from_slice(&1u32.to_be_bytes());
        packet.extend_from_slice(&ssrc.to_be_bytes());

        let start = packet.len();

        packet.extend_from_slice(input.bytes(words * 4));
        packet.resize(start + words * 4, 0);
        self.receive(1, &packet);
    }

    fn advance_time(&mut self, delta_us: i64) {
        self.now_us += delta_us;

        // NOTE: Bounded since some of them are periodic.
        for _ in 0..1000 {
            let expired = self.shared.timers.borrow_mut().pop_expired(self.now_us);
            let Some((_, entity)) = expired else {
                break;
            };

            self.router.handle_entity_timeout(entity, self.now_us);
        }
    }

    fn control(&mut self, input: &mut Input<'_>) {
        let codec = usize::from(input.u8()) % CODECS.len();
        let (consumer, producer) = (format!("c{codec}"), format!("p{codec}"));

        match input.u8() % 8 {
            0 => self.request(&consumer, Body::ConsumerPause(Box::default())),
            1 => self.request(&consumer, Body::ConsumerResume(Box::default())),
            2 => self.request(&producer, Body::ProducerPause(Box::default())),
            3 => self.request(&producer, Body::ProducerResume(Box::default())),
            4 => self.request(
                &consumer,
                Body::ConsumerSetPreferredLayers(Box::new(
                    fbs::rtc::ConsumerSetPreferredLayersRequest {
                        preferred_layers: Box::new(fbs::rtc::ConsumerLayers {
                            spatial_layer: input.u8(),
                            temporal_layer: Some(input.u8()),
                        }),
                    },
                )),
            ),
            5 => self.request(&consumer, Body::ConsumerRequestKeyFrame(Box::default())),
            6 => self.request(&consumer, Body::ConsumerGetStats(Box::default())),
            _ => self.request("recv", Body::TransportGetStats(Box::default())),
        }
    }
}

/// Whole path of RTP, RTCP and SCTP packets through a Router.
pub fn router(data: &[u8]) {
    let mut input = Input(data);
    let mut session = Session::new(input.u8() & 1 != 0);

    while !input.is_empty() {
        match input.u8() % 16 {
            0..=8 => session.receive_rtp(&mut input),
            9 | 10 => session.receive_feedback(&mut input),
            11 => {
                let transport = usize::from(input.u8() & 1);
                let len = usize::from(input.u8());

                session.receive(transport, input.bytes(len));
            }
            12 | 13 => session.control(&mut input),
            _ => session.advance_time(i64::from(input.u16()) * 100),
        }
    }

    session.advance_time(1_500_000);
    session.router.close();
}
