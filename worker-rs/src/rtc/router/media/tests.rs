//! Everything that goes through Producers and Consumers, from requests and received packets to
//! notifications and sent packets. DirectTransports are used, so all of it goes through the channel.

mod bitrate;
mod observers;
mod rtcp_packets;
mod simulation;
mod stats;
mod streams;
mod timers;

use super::*;
use crate::channel::{ChannelSocket, HandlerId};
use crate::protocol::{RequestBody as Body, RtcpFeedback, RtpCodecParameters, RtpParameters, *};
use crate::rtc::keys::RouterKey;
use crate::rtc::producer::mapped_extension_id;
use crate::rtc::rtp::packet::Extension;
use crate::rtc::rtp::parameters::tests::{codec, integer_parameter, rtx_codec};
use crate::rtc::rtp::red::tests::red;
use crate::settings::{LogLevel, LogTag};
use crate::shared::Shared;
use crate::types::*;
use crate::{logger, settings};
use std::cell::RefCell;
use ConsumerType as RtpParametersType;
use RtpHeaderExtensionUri as Uri;

const PAYLOAD_TYPE: u8 = 100;
const RTX_PAYLOAD_TYPE: u8 = 101;
const MAPPED_PAYLOAD_TYPE: u8 = 110;
const MAPPED_RTX_PAYLOAD_TYPE: u8 = 111;
const RED_PAYLOAD_TYPE: u8 = 63;
const MAPPED_RED_PAYLOAD_TYPE: u8 = 112;
/// Those of a Consumer whose remote side does not use the ones of the Router. The first one is another
/// one in the Router.
const OWN_PAYLOAD_TYPE: u8 = MAPPED_RTX_PAYLOAD_TYPE;
const OWN_RTX_PAYLOAD_TYPE: u8 = 97;
const OWN_RED_PAYLOAD_TYPE: u8 = 35;
const SSRC: u32 = 1000;
const RTX_SSRC: u32 = 1001;
const MAPPED_SSRC: u32 = 5000;
const CONSUMER_SSRC: u32 = 7000;
const CONSUMER_RTX_SSRC: u32 = 7001;
const NOTHING: [&str; 0] = [];
const LOG_TAGS: [LogTag; 13] = [
    LogTag::Info,
    LogTag::Ice,
    LogTag::Dtls,
    LogTag::Rtp,
    LogTag::Srtp,
    LogTag::Rtcp,
    LogTag::Rtx,
    LogTag::Bwe,
    LogTag::Score,
    LogTag::Simulcast,
    LogTag::Svc,
    LogTag::Codec,
    LogTag::Sctp,
];

/// Whatever the Router told.
#[derive(Default)]
struct Output {
    /// Those sent by Consumers.
    packets: Vec<Packet>,
    /// Except the empty ones.
    responses: Vec<ResponseData>,
    /// Descriptions of the notifications, along with the sent RTCP packets.
    events: Vec<String>,
    /// Spatial layers that Producers tell as wanted.
    wanted_layers: Vec<Option<u8>>,
    /// Transport wide sequence numbers of the packets traced by Consumers.
    traced_wide_seqs: Vec<u16>,
    /// SSRC and sequence number of the same ones.
    traced_seqs: Vec<(u32, u16)>,
    /// Sent RTCP packets.
    rtcp: Vec<rtcp::Packet>,
    logs: Vec<String>,
}

struct Tester {
    router: Router,
    shared: Rc<Shared>,
    /// Messages sent through the channel.
    messages: Rc<RefCell<Vec<WorkerMessage>>>,
    now_us: i64,
}

impl Drop for Tester {
    fn drop(&mut self) {
        // NOTE: The thread may run other tests.
        logger::set_channel(None);
        settings::apply(settings::Settings::default()).unwrap();
    }
}

impl Tester {
    /// It has a Transport for Producers ('send') and other for Consumers ('recv').
    fn new() -> Self {
        let messages = Rc::new(RefCell::new(Vec::new()));
        let channel = ChannelSocket::new({
            let messages = Rc::clone(&messages);

            move |message| messages.borrow_mut().push(message)
        });
        let shared = Rc::new(Shared::with_channel_for_tests(channel));

        settings::apply(settings::Settings {
            log_level: LogLevel::Debug,
            log_tags: LOG_TAGS.to_vec(),
            ..Default::default()
        })
        .unwrap();
        logger::set_channel(Some(Rc::clone(&shared.channel)));

        let mut tester = Self {
            router: Router::new(&shared, RouterKey::default(), "router").unwrap(),
            now_us: shared.clock.now_us(),
            shared,
            messages,
        };

        for id in ["send", "recv"] {
            let base = TransportOptions {
                enable_bwe: false,
                ..Default::default()
            };

            tester
                .request(
                    "router",
                    Body::RouterCreateDirectTransport(Box::new(
                        RouterCreateDirectTransportRequest {
                            transport_id: id.to_owned(),
                            base,
                        },
                    )),
                )
                .unwrap();
        }

        tester.take();
        tester
    }

    /// With a Producer of a single stream and its Consumer.
    fn with_consumer(mime_type: &str) -> Self {
        let mut tester = Self::new();

        tester.produce(produce_request(mime_type, vec![encoding(SSRC)]));
        tester.consume(consume_request(mime_type, 1));
        tester.take();
        tester
    }

    fn entity(&self, id: &str) -> Option<RouterEntity> {
        match self.shared.registrator.handler(id) {
            Some(HandlerId::RouterEntity(_, entity)) => Some(entity),
            _ => None,
        }
    }

    fn transport(&self, id: &str) -> TransportKey {
        match self.entity(id) {
            Some(RouterEntity::Transport(key)) => key,
            entity => panic!("wrong Transport: {entity:?}"),
        }
    }

    fn request(&mut self, handler_id: &str, body: Body) -> Result<()> {
        let channel = Rc::clone(&self.shared.channel);
        let request = ChannelRequest::new(&channel, 1, body.method(), handler_id);
        let now_us = self.now_us;
        let router = &mut self.router;
        let result = match self.shared.registrator.handler(handler_id) {
            Some(HandlerId::RouterEntity(_, entity)) => match entity {
                RouterEntity::Transport(key) => {
                    router.handle_transport_request(key, &request, body, now_us)
                }
                RouterEntity::Producer(key) => {
                    router.handle_producer_request(key, &request, body, now_us)
                }
                RouterEntity::Consumer(key) => {
                    router.handle_consumer_request(key, &request, body, now_us)
                }
                RouterEntity::RtpObserver(key) => {
                    router.handle_rtp_observer_request(key, &request, &body, now_us)
                }
                entity => panic!("unexpected entity: {entity:?}"),
            },
            _ => {
                let result = router.handle_request(&request, body);

                // NOTE: It uses the real time.
                self.now_us = now_us.max(self.shared.clock.now_us());

                result
            }
        };

        self.router.settle(self.now_us);

        result
    }

    /// Response to a request that must succeed. What was sent before it is kept.
    fn response(&mut self, handler_id: &str, body: Body) -> ResponseData {
        self.request(handler_id, body).unwrap();

        let mut messages = self.messages.borrow_mut();
        let index = messages
            .iter()
            .rposition(|message| matches!(message, WorkerMessage::Response { .. }))
            .unwrap();

        match messages.remove(index) {
            WorkerMessage::Response { result, .. } => result.unwrap(),
            message => unreachable!("not a response: {message:?}"),
        }
    }

    /// Error of a request that must fail.
    fn request_error(&mut self, handler_id: &str, body: Body) -> String {
        self.request(handler_id, body).unwrap_err().to_string()
    }

    fn produce(&mut self, request: TransportProduceRequest) {
        self.request("send", Body::TransportProduce(Box::new(request)))
            .unwrap();
    }

    fn consume(&mut self, request: TransportConsumeRequest) {
        self.request("recv", Body::TransportConsume(Box::new(request)))
            .unwrap();
    }

    fn set_producer_paused(&mut self, paused: bool) {
        let body = if paused {
            Body::ProducerPause
        } else {
            Body::ProducerResume
        };

        self.request("producer", body).unwrap();
    }

    fn set_consumer_paused(&mut self, paused: bool) {
        let body = if paused {
            Body::ConsumerPause
        } else {
            Body::ConsumerResume
        };

        self.request("consumer", body).unwrap();
    }

    fn request_key_frame(&mut self) {
        self.request("consumer", Body::ConsumerRequestKeyFrame)
            .unwrap();
    }

    /// Reads what was sent through the channel since the last call.
    fn take(&mut self) -> Output {
        let mut output = Output::default();

        for message in self.messages.take() {
            match message {
                WorkerMessage::Notification { handler_id, body } => {
                    output.add_notification(&handler_id, body);
                }
                WorkerMessage::Response { result, .. } => match result.unwrap() {
                    ResponseData::Empty => {}
                    response => output.responses.push(response),
                },
                WorkerMessage::Log(log) => output.logs.push(log),
            }
        }

        output
    }

    fn events(&mut self) -> Vec<String> {
        self.take().events
    }

    /// Without the periodic RTCP.
    fn media_events(&mut self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter(|event| {
                !["SR", "RR", "SDES", "XR"]
                    .iter()
                    .any(|name| event.contains(&format!("rtcp {name}")))
            })
            .collect()
    }

    /// Text of the only warning or error.
    fn warning(&mut self) -> String {
        let logs: Vec<_> = self
            .take()
            .logs
            .into_iter()
            .filter(|log| !log.starts_with('D'))
            .collect();

        assert_eq!(logs.len(), 1, "{logs:?}");
        logs[0].split_once(" | ").unwrap().1.to_owned()
    }

    /// Lets the time go by, running whatever has to be run in the meantime.
    fn advance(&mut self, ms: i64) {
        let end_us = self.now_us + ms * 1000;

        while self.run_next_timer(end_us) {}

        self.now_us = end_us;
    }

    /// Lets the time go by until the next timer, unless it is later than the given time.
    fn run_next_timer(&mut self, end_us: i64) -> bool {
        let next = self.shared.timers.borrow_mut().next_deadline();
        let Some(deadline_us) = next.filter(|next| *next <= end_us) else {
            return false;
        };

        self.now_us = self.now_us.max(deadline_us);

        let expired = self.shared.timers.borrow_mut().pop_expired(self.now_us);
        let (_, entity) = expired.unwrap();

        self.router.handle_entity_timeout(entity, self.now_us);

        true
    }

    fn stats(&mut self, id: &str) -> Vec<Stats> {
        let body = match self.entity(id).unwrap() {
            RouterEntity::Transport(_) => Body::TransportGetStats,
            RouterEntity::Producer(_) => Body::ProducerGetStats,
            _ => Body::ConsumerGetStats,
        };

        match self.response(id, body) {
            ResponseData::Stats(stats) => stats,
            response => panic!("not stats: {response:?}"),
        }
    }

    /// Creates the Transport 'plain', connected to the given address. Unlike the other ones it estimates
    /// the bitrate, but the channel does not tell what it sends.
    fn create_plain_transport(&mut self, address: (&str, u16), base: TransportOptions) {
        self.request(
            "router",
            Body::RouterCreatePlainTransport(Box::new(plain_transport_request(base))),
        )
        .unwrap();
        self.request(
            "plain",
            Body::PlainTransportConnect(PlainTransportConnectRequest {
                ip: Some(address.0.to_owned()),
                port: Some(address.1),
                ..Default::default()
            }),
        )
        .unwrap();
    }

    /// Sequence numbers of the sent packets.
    fn sent_seqs(&mut self) -> Vec<u16> {
        self.take()
            .packets
            .iter()
            .map(Packet::sequence_number)
            .collect()
    }

    /// Checks that the given number of packets was sent with consecutive sequence numbers. Returns the
    /// last one.
    fn verify_sent(&mut self, previous: Option<u16>, num: u16) -> Option<u16> {
        let seqs = self.sent_seqs();
        let first = previous.map_or_else(
            || seqs.first().copied().unwrap_or(0),
            |previous| previous.wrapping_add(1),
        );
        let expected: Vec<_> = (0..num).map(|index| first.wrapping_add(index)).collect();

        assert_eq!(seqs, expected);
        seqs.last().copied().or(previous)
    }

    fn receive(&mut self, packet: &Packet) {
        // As received from the network.
        let packet = Packet::parse(packet.data().to_vec()).unwrap();

        self.router
            .receive_rtp_packet(self.transport("send"), packet, Ecn::NotEct, self.now_us);
        self.router.settle(self.now_us);
    }

    fn receive_rtcp(&mut self, transport: &str, packet: impl Into<rtcp::Packet>) {
        let mut compound = rtcp::CompoundPacket::default();

        compound.push(packet);

        let compound = rtcp::CompoundPacket::parse(&compound.to_vec()).unwrap();

        self.router
            .receive_rtcp_packets(self.transport(transport), compound, self.now_us);
        self.router.settle(self.now_us);
    }
}

fn listen_info(protocol: TransportProtocol) -> ListenInfo {
    ListenInfo {
        protocol,
        ip: "127.0.0.1".to_owned(),
        announced_address: None,
        expose_internal_ip: false,
        port: 0,
        port_range: PortRange::default(),
        flags: SocketFlags::default(),
        send_buffer_size: 0,
        recv_buffer_size: 0,
        tcp_validation_timeout_ms: ListenInfo::default_tcp_validation_timeout_ms(),
    }
}

/// PlainTransport whose id is 'plain'.
fn plain_transport_request(base: TransportOptions) -> RouterCreatePlainTransportRequest {
    RouterCreatePlainTransportRequest {
        transport_id: "plain".to_owned(),
        base,
        listen_info: listen_info(TransportProtocol::Udp),
        rtcp_listen_info: None,
        comedia: false,
        enable_srtp: false,
        srtp_crypto_suite: None,
    }
}

impl Output {
    fn add_notification(&mut self, id: &str, body: WorkerNotification) {
        use WorkerNotification::*;

        let event = match body {
            ConsumerRtp { data } => {
                self.packets.push(Packet::parse(data).unwrap());

                return;
            }
            DirectTransportRtcp { data } => {
                let compound = rtcp::CompoundPacket::parse(&data).unwrap();

                self.events.extend(
                    compound
                        .packets
                        .iter()
                        .map(|packet| format!("{id} rtcp {}", describe_rtcp(packet))),
                );
                self.rtcp.extend(compound.packets);

                return;
            }
            ConsumerScore(score) => format!(
                "score {}/{} {:?}",
                score.score, score.producer_score, score.producer_scores
            ),
            ConsumerLayersChange { layers } => match layers {
                Some(layers) => format!(
                    "layers {}:{}",
                    layers.spatial_layer,
                    layers.temporal_layer.unwrap()
                ),
                None => "layers none".to_owned(),
            },
            ConsumerProducerPause => "producer pause".to_owned(),
            ConsumerProducerResume => "producer resume".to_owned(),
            ConsumerProducerClose => "producer close".to_owned(),
            ConsumerTrace(trace) => {
                use ConsumerTraceEventData::*;

                match *trace {
                    Rtp {
                        direction, info, ..
                    } => {
                        let packet = info.rtp_packet;

                        self.traced_wide_seqs.extend(packet.wide_sequence_number);
                        self.traced_seqs.push((packet.ssrc, packet.sequence_number));

                        format!(
                            "trace Rtp {direction:?} {} rtx:{}",
                            packet.ssrc, info.is_rtx
                        )
                    }
                    KeyFrame {
                        direction, info, ..
                    } => format!(
                        "trace KeyFrame {direction:?} {} rtx:{}",
                        info.rtp_packet.ssrc, info.is_rtx
                    ),
                    Nack { direction, .. } => format!("trace Nack {direction:?}"),
                    Pli {
                        direction, info, ..
                    } => format!("trace Pli {direction:?} {}", info.ssrc),
                    Fir {
                        direction, info, ..
                    } => format!("trace Fir {direction:?} {}", info.ssrc),
                }
            }
            ProducerScore { scores } => {
                let scores: Vec<_> = scores
                    .iter()
                    .map(|score| {
                        let rid = score.rid.as_deref().unwrap_or_default();

                        format!("{}:{}{rid}:{}", score.encoding_idx, score.ssrc, score.score)
                    })
                    .collect();

                format!("score {}", scores.join(" "))
            }
            ProducerWantedLayersChange { layers } => {
                self.wanted_layers
                    .push(layers.map(|layers| layers.spatial_layer));

                return;
            }
            ProducerVideoOrientationChange(orientation) => format!(
                "orientation {} {} {}",
                orientation.camera, orientation.flip, orientation.rotation as u16
            ),
            ProducerTrace(trace) => {
                use ProducerTraceEventData::*;

                match *trace {
                    Rtp {
                        direction, info, ..
                    } => format!(
                        "trace Rtp {direction:?} {} rtx:{}",
                        info.rtp_packet.ssrc, info.is_rtx
                    ),
                    KeyFrame {
                        direction, info, ..
                    } => format!(
                        "trace KeyFrame {direction:?} {} rtx:{}",
                        info.rtp_packet.ssrc, info.is_rtx
                    ),
                    Nack { direction, .. } => format!("trace Nack {direction:?}"),
                    Pli {
                        direction, info, ..
                    } => format!("trace Pli {direction:?} {}", info.ssrc),
                    Fir {
                        direction, info, ..
                    } => format!("trace Fir {direction:?} {}", info.ssrc),
                    Sr {
                        direction, info, ..
                    } => format!("trace Sr {direction:?} {} {}", info.ssrc, info.packet_count),
                }
            }
            AudioLevelObserverSilence => "silence".to_owned(),
            AudioLevelObserverVolumes { volumes } => {
                let volumes: Vec<_> = volumes
                    .iter()
                    .map(|volume| format!("{}:{}", volume.producer_id, volume.volume))
                    .collect();

                format!("volumes {}", volumes.join(" "))
            }
            ActiveSpeakerObserverDominantSpeaker { producer_id } => {
                format!("dominant {producer_id}")
            }
            body => panic!("unexpected notification: {body:?}"),
        };

        self.events.push(format!("{id} {}", event.trim_end()));
    }
}

fn describe_rtcp(packet: &rtcp::Packet) -> String {
    match packet {
        rtcp::Packet::Pli(pli) => format!("PLI {}", pli.media_ssrc),
        rtcp::Packet::Fir(fir) => format!("FIR {}", fir.items[0].ssrc),
        rtcp::Packet::Nack(nack) => {
            let item = nack.items[0];

            format!(
                "NACK {} {}+{:b}",
                nack.media_ssrc, item.packet_id, item.lost_packet_bitmask
            )
        }
        rtcp::Packet::SenderReport(report) => {
            format!("SR {} {}", report.ssrc, report.packet_count)
        }
        rtcp::Packet::ReceiverReport(report) => {
            let ssrcs: Vec<_> = report
                .report_blocks
                .iter()
                .map(|block| block.ssrc)
                .collect();

            format!("RR {ssrcs:?}")
        }
        rtcp::Packet::Sdes(_) => "SDES".to_owned(),
        rtcp::Packet::Xr(_) => "XR".to_owned(),
        packet => format!("{packet:?}"),
    }
}

/// Header extensions that a Producer may forward, with the id that they have within the Router.
const EXTENSIONS: [(Uri, u8); 9] = [
    (Uri::Mid, mapped_extension_id::MID),
    (Uri::AbsSendTime, mapped_extension_id::ABS_SEND_TIME),
    (
        Uri::TransportWideCcDraft01,
        mapped_extension_id::TRANSPORT_WIDE_CC_01,
    ),
    (Uri::SsrcAudioLevel, mapped_extension_id::SSRC_AUDIO_LEVEL),
    (
        Uri::DependencyDescriptor,
        mapped_extension_id::DEPENDENCY_DESCRIPTOR,
    ),
    (
        Uri::VideoOrientation,
        mapped_extension_id::VIDEO_ORIENTATION,
    ),
    (Uri::AbsCaptureTime, mapped_extension_id::ABS_CAPTURE_TIME),
    (Uri::PlayoutDelay, mapped_extension_id::PLAYOUT_DELAY),
    (
        Uri::MediasoupPacketId,
        mapped_extension_id::MEDIASOUP_PACKET_ID,
    ),
];

/// Id that a header extension has in the received packets.
fn received_id(uri: Uri) -> u8 {
    uri as u8 + 20
}

fn header_extensions(
    extensions: impl IntoIterator<Item = (Uri, u8)>,
) -> Vec<RtpHeaderExtensionParameters> {
    extensions
        .into_iter()
        .map(|(uri, id)| RtpHeaderExtensionParameters {
            uri,
            id,
            encrypt: None,
            parameters: Default::default(),
        })
        .collect()
}

fn codecs(mime_type: &str, payload_type: u8, rtx_payload_type: u8) -> Vec<RtpCodecParameters> {
    let feedback = |type_: &str, parameter: &str| RtcpFeedback {
        r#type: type_.to_owned(),
        parameter: Some(parameter.to_owned()).filter(|it| !it.is_empty()),
    };
    let media = RtpCodecParameters {
        rtcp_feedback: vec![
            feedback("nack", ""),
            feedback("nack", "pli"),
            feedback("ccm", "fir"),
        ],
        ..codec(mime_type, payload_type)
    };

    vec![media, rtx_codec(rtx_payload_type, payload_type.into())]
}

fn encoding(ssrc: u32) -> RtpEncodingParameters {
    RtpEncodingParameters {
        ssrc: Some(ssrc),
        rtx: Some(RtpEncodingParametersRtx { ssrc: ssrc + 1 }),
        ..Default::default()
    }
}

fn encodings(num: usize) -> Vec<RtpEncodingParameters> {
    (0..num as u32)
        .map(|index| encoding(SSRC + index * 10))
        .collect()
}

fn mapped_ssrcs(num: usize) -> impl Iterator<Item = u32> {
    (0..num as u32).map(|index| MAPPED_SSRC + index * 10)
}

fn media_kind(mime_type: &str) -> MediaKind {
    if mime_type.starts_with("audio") {
        MediaKind::Audio
    } else {
        MediaKind::Video
    }
}

fn rtcp_parameters() -> RtcpParameters {
    RtcpParameters {
        cname: Some("cname".to_owned()),
        reduced_size: Some(true),
    }
}

/// Producer whose id is 'producer'.
fn produce_request(
    mime_type: &str,
    encodings: Vec<RtpEncodingParameters>,
) -> TransportProduceRequest {
    let mapped_payload_types = [
        (PAYLOAD_TYPE, MAPPED_PAYLOAD_TYPE),
        (RTX_PAYLOAD_TYPE, MAPPED_RTX_PAYLOAD_TYPE),
    ];

    TransportProduceRequest {
        producer_id: "producer".to_owned(),
        kind: media_kind(mime_type),
        rtp_mapping: RtpCodecsEncodingsMapping {
            codecs: mapped_payload_types
                .into_iter()
                .map(
                    |(payload_type, mapped_payload_type)| RtpCodecsEncodingsMappingCodec {
                        payload_type,
                        mapped_payload_type,
                    },
                )
                .collect(),
            encodings: encodings
                .iter()
                .zip(mapped_ssrcs(encodings.len()))
                .map(
                    |(encoding, mapped_ssrc)| RtpCodecsEncodingsMappingEncoding {
                        rid: encoding.rid.clone(),
                        ssrc: encoding.ssrc,
                        mapped_ssrc,
                    },
                )
                .collect(),
        },
        rtp_parameters: RtpParameters {
            mid: Some("mid".to_owned()),
            codecs: codecs(mime_type, PAYLOAD_TYPE, RTX_PAYLOAD_TYPE),
            header_extensions: header_extensions(
                EXTENSIONS
                    .iter()
                    .map(|(uri, _)| *uri)
                    .chain([Uri::RtpStreamId])
                    .map(|uri| (uri, received_id(uri))),
            ),
            encodings,
            rtcp: rtcp_parameters(),
            ..Default::default()
        },
        paused: false,
        key_frame_request_delay: None,
        enable_mediasoup_packet_id_header_extension: false,
    }
}

/// Consumer of 'producer', which has the given number of encodings, whose id is 'consumer'.
fn consume_request(mime_type: &str, num_encodings: usize) -> TransportConsumeRequest {
    let scalability_mode = Some(format!("L{num_encodings}T3"));

    TransportConsumeRequest {
        consumer_id: "consumer".to_owned(),
        producer_id: "producer".to_owned(),
        kind: media_kind(mime_type),
        rtp_parameters: RtpParameters {
            mid: Some("7".to_owned()),
            codecs: codecs(mime_type, MAPPED_PAYLOAD_TYPE, MAPPED_RTX_PAYLOAD_TYPE),
            header_extensions: header_extensions(EXTENSIONS),
            encodings: vec![RtpEncodingParameters {
                scalability_mode,
                ..encoding(CONSUMER_SSRC)
            }],
            rtcp: rtcp_parameters(),
            ..Default::default()
        },
        r#type: RtpParametersType::Simple,
        consumable_rtp_encodings: mapped_ssrcs(num_encodings).map(encoding).collect(),
        paused: false,
        preferred_layers: None,
        ignore_dtx: false,
        codecs_mapping: Vec::new(),
    }
}

/// VP9 payload with whole frames of the lowest spatial layer.
fn vp9(is_key_frame: bool, temporal_layer: u8) -> [u8; 4] {
    [
        if is_key_frame { 0x2C } else { 0x6C },
        temporal_layer << 5 | 0x10,
        0,
        0,
    ]
}

/// VP8 payload whose temporal layer is 0.
fn vp8(is_key_frame: bool) -> [u8; 4] {
    [0x90, 0x20, 0x20, u8::from(!is_key_frame)]
}

fn packet(ssrc: u32, seq: u16, payload: &[u8]) -> Packet {
    let mut packet = Packet::new();

    packet.set_payload_type(PAYLOAD_TYPE);
    packet.set_ssrc(ssrc);
    packet.set_sequence_number(seq);
    packet.set_timestamp(90_000);
    assert!(packet.set_payload(payload));
    packet
}

fn with_payload_type(mut packet: Packet, payload_type: u8) -> Packet {
    packet.set_payload_type(payload_type);
    packet
}

fn with_extensions(mut packet: Packet, extensions: &[(Uri, &[u8])]) -> Packet {
    let extensions: Vec<_> = extensions
        .iter()
        .map(|(uri, value)| Extension {
            uri: *uri,
            id: received_id(*uri),
            value,
        })
        .collect();

    assert!(packet.set_extensions(&extensions));
    packet
}

/// RTX packet that retransmits the given one.
fn rtx(packet: &Packet, seq: u16) -> Packet {
    let mut packet = packet.clone();

    assert!(packet.rtx_encode(RTX_PAYLOAD_TYPE, RTX_SSRC, seq));
    packet
}

fn sender_report(ssrc: u32, ntp_ms: i64, rtp_timestamp: u32) -> rtcp::SenderReport {
    rtcp::SenderReport {
        ssrc,
        ntp: Ntp::from_time_us(ntp_ms * 1000),
        rtp_timestamp,
        packet_count: 1,
        octet_count: 4,
        report_blocks: Vec::new(),
    }
}

#[test]
fn wrong_producers_are_rejected() {
    type Modify = fn(&mut TransportProduceRequest);

    let cases: [(&str, usize, Modify, &str); 12] = [
        (
            "audio/opus",
            2,
            |_| {},
            "audio/opus codec not supported for simulcast",
        ),
        (
            "audio/opus",
            1,
            |request| {
                request.rtp_parameters.encodings[0].scalability_mode = Some("L1T3".to_owned());
            },
            "invalid RTP parameters",
        ),
        (
            "video/VP8",
            2,
            |request| request.rtp_mapping.encodings[1].ssrc = None,
            "wrong entry in rtpMapping.encodings (missing ssrc or rid)",
        ),
        (
            "video/VP8",
            1,
            |request| {
                request.rtp_mapping.encodings[0].ssrc = None;
                request.rtp_parameters.mid = None;
            },
            "wrong entry in rtpMapping.encodings (missing ssrc or rid, or rtpParameters.mid)",
        ),
        (
            "video/VP8",
            1,
            |request| request.rtp_mapping.encodings[0].mapped_ssrc = 0,
            "wrong entry in rtpMapping.encodings (missing mappedSsrc)",
        ),
        (
            "video/VP8",
            1,
            |request| request.rtp_parameters.header_extensions[0].id = 0,
            "invalid id 0",
        ),
        (
            "video/VP8",
            1,
            |request| request.rtp_parameters.rtcp.cname = None,
            "missing cname",
        ),
        (
            "video/VP8",
            1,
            |request| request.rtp_parameters.rtcp.cname = Some(String::new()),
            "empty cname",
        ),
        (
            "video/VP8",
            1,
            |request| request.rtp_parameters.rtcp.cname = Some("c".repeat(256)),
            "cname too long [len:256, max len:255]",
        ),
        (
            "video/VP8",
            2,
            |request| {
                request.rtp_mapping.encodings.pop();
            },
            "rtpParameters.encodings size does not match rtpMapping.encodings size",
        ),
        (
            "video/VP8",
            1,
            |request| request.rtp_parameters.encodings.clear(),
            "empty encodings",
        ),
        (
            "video/VP8",
            2,
            |request| request.rtp_parameters.encodings[1].ssrc = Some(SSRC),
            "ssrc already exists in RTP listener [ssrc:1000]",
        ),
    ];
    let mut tester = Tester::new();

    for (mime_type, num_encodings, modify, error) in cases {
        let mut request = produce_request(mime_type, encodings(num_encodings));

        modify(&mut request);
        assert_eq!(
            tester.request_error("send", Body::TransportProduce(Box::new(request))),
            error
        );
        // Nothing of it remains.
        assert_eq!(tester.entity("producer"), None);
    }

    let request = produce_request("video/VP8", encodings(1));

    tester.produce(request.clone());
    assert_eq!(
        tester.request_error("send", Body::TransportProduce(Box::new(request))),
        "an entity with ID producer already exists"
    );
}

#[test]
fn wrong_consumers_are_rejected() {
    type Modify = fn(&mut TransportConsumeRequest);

    let cases: [(Modify, &str); 12] = [
        (
            |request| request.producer_id = "foo".to_owned(),
            "Producer not found [producerId:foo]",
        ),
        (
            |request| request.rtp_parameters.mid = Some("123456789".to_owned()),
            "rtpParameters.mid too long [len:9, max len:8]",
        ),
        (
            |request| request.rtp_parameters.encodings[0].ssrc = None,
            "invalid encoding in rtpParameters (missing ssrc)",
        ),
        (
            |request| {
                request.rtp_parameters.encodings[0].rtx =
                    Some(RtpEncodingParametersRtx { ssrc: 0 });
            },
            "invalid encoding in rtpParameters (missing rtx.ssrc)",
        ),
        (
            |request| request.rtp_parameters.encodings = vec![encoding(7000), encoding(8000)],
            "rtpParameters.encodings must have a single encoding in non pipe Consumer",
        ),
        (
            |request| request.consumable_rtp_encodings[1].ssrc = None,
            "wrong encoding in consumableRtpEncodings (missing ssrc)",
        ),
        (
            |request| request.consumable_rtp_encodings.clear(),
            "empty consumableRtpEncodings",
        ),
        (
            |request| {
                request.consumable_rtp_encodings.pop();
            },
            "number of consumableRtpEncodings and Producer encodings do not match",
        ),
        (
            |request| request.consumable_rtp_encodings[1].ssrc = Some(1),
            "SSRC in consumableRtpEncodings is not a mapped SSRC of the Producer [ssrc:1]",
        ),
        (
            |request| request.r#type = RtpParametersType::Pipe,
            "number of rtpParameters.encodings and consumableRtpEncodings do not match",
        ),
        (
            |request| {
                request.rtp_parameters.encodings[0].scalability_mode = Some("L3T3".to_owned());
            },
            "encoding.spatialLayers does not match number of consumableRtpEncodings",
        ),
        (
            |request| request.rtp_parameters.codecs = vec![codec("audio/opus", 110)],
            "audio/opus codec not supported for simulcast",
        ),
    ];
    let mut tester = Tester::new();

    tester.produce(produce_request("video/VP8", encodings(2)));

    for (modify, error) in cases {
        let mut request = consume_request("video/VP8", 2);

        modify(&mut request);
        assert_eq!(
            tester.request_error("recv", Body::TransportConsume(Box::new(request))),
            error
        );
        assert_eq!(tester.entity("consumer"), None);
    }

    let request = consume_request("video/VP8", 2);

    tester.consume(request.clone());
    assert_eq!(
        tester.request_error("recv", Body::TransportConsume(Box::new(request))),
        "an entity with ID consumer already exists"
    );
}

#[test]
fn streams_are_found_by_ssrc() {
    let mut tester = Tester::with_consumer("video/VP8");
    let media = packet(SSRC, 10, &vp8(true));

    // The media stream does not exist yet, and the payload type is not the one of its codec.
    tester.receive(&rtx(&media, 1));
    tester.receive(&with_payload_type(media.clone(), 99));
    assert_eq!(tester.events(), NOTHING);
    tester.receive(&media);
    assert_eq!(
        tester.events(),
        ["producer score 0:1000:10", "consumer score 10/10 [10]"]
    );
    tester.receive(&packet(SSRC, 12, &vp8(false)));
    tester.receive(&rtx(&packet(SSRC, 11, &vp8(false)), 1));

    let packets = tester.take().packets;

    assert_eq!(packets.len(), 2);
    assert_eq!(
        packets[1].sequence_number(),
        packets[0].sequence_number().wrapping_sub(1)
    );
    assert_eq!(packets[1].payload_type(), MAPPED_PAYLOAD_TYPE);
    assert_eq!(packets[1].payload(), vp8(false));
}

#[test]
fn streams_are_found_by_rid() {
    let rid_encoding = |rid: &str| RtpEncodingParameters {
        rid: Some(rid.to_owned()),
        ..Default::default()
    };
    let received = |ssrc, rid: &str| {
        with_extensions(
            packet(ssrc, 1, &vp8(true)),
            &[(Uri::Mid, b"mid"), (Uri::RtpStreamId, rid.as_bytes())],
        )
    };
    let mut tester = Tester::new();

    tester.produce(produce_request(
        "video/VP8",
        vec![rid_encoding("r0"), rid_encoding("r1")],
    ));
    tester.receive(&received(1, "r1"));
    assert_eq!(tester.events(), ["producer score 1:1r1:10"]);
    tester.receive(&received(2, "r0"));
    assert_eq!(tester.events(), ["producer score 0:2r0:10 1:1r1:10"]);
    // An unknown RID, and other SSRC for an encoding that already has a stream.
    tester.receive(&received(3, "r2"));
    tester.receive(&received(4, "r1"));
    assert_eq!(tester.events(), NOTHING);

    // SSRCs that end up having no stream are forgotten.
    let listener = &tester.router.transports[tester.transport("send")].rtp_listener;

    assert_eq!(
        [1, 2, 3, 4].map(|ssrc| listener.producer_for_ssrc(ssrc).is_some()),
        [true, true, false, false]
    );
}

#[test]
fn single_encoding_without_ssrc_nor_rid() {
    let received = |ssrc| with_extensions(packet(ssrc, 1, &vp8(true)), &[(Uri::Mid, b"mid")]);
    let mut tester = Tester::new();

    tester.produce(produce_request(
        "video/VP8",
        vec![RtpEncodingParameters::default()],
    ));
    tester.receive(&received(5));
    assert_eq!(tester.events(), ["producer score 0:5:10"]);
    tester.receive(&received(6));
    assert_eq!(tester.events(), NOTHING);
}

#[test]
fn rtx_ssrc_may_not_be_given() {
    let received = |seq, is_key_frame| {
        with_extensions(packet(SSRC, seq, &vp8(is_key_frame)), &[(Uri::Mid, b"mid")])
    };
    let mut tester = Tester::new();

    tester.produce(produce_request(
        "video/VP8",
        vec![RtpEncodingParameters {
            rtx: None,
            ..encoding(SSRC)
        }],
    ));
    tester.consume(consume_request("video/VP8", 1));
    tester.take();
    tester.receive(&received(10, true));
    tester.receive(&received(12, false));
    tester.receive(&rtx(&received(11, false), 1));
    assert_eq!(tester.take().packets.len(), 3);
}

#[test]
fn key_frames_are_requested_when_needed() {
    let mut tester = Tester::new();

    tester.produce(produce_request("video/VP8", encodings(1)));
    // The first packets were lost.
    tester.receive(&packet(SSRC, 10, &vp8(false)));
    assert_eq!(
        tester.events(),
        ["producer score 0:1000:10", "send rtcp PLI 1000"]
    );
    // It is not requested again while there is one pending.
    tester.consume(consume_request("video/VP8", 1));
    assert_eq!(tester.events(), NOTHING);
    tester.receive(&packet(SSRC, 11, &vp8(true)));
    tester.request_key_frame();
    assert_eq!(tester.events(), ["send rtcp PLI 1000"]);
    tester.receive(&packet(SSRC, 12, &vp8(true)));
    // Requested by the remote side.
    tester.receive_rtcp(
        "recv",
        rtcp::Pli {
            sender_ssrc: 0,
            media_ssrc: CONSUMER_SSRC,
        },
    );
    assert_eq!(tester.events(), ["send rtcp PLI 1000"]);
    tester.receive(&packet(SSRC, 13, &vp8(true)));

    // Not while paused, but always once resumed even if the Consumer has just done it.
    tester.set_producer_paused(true);
    tester.request_key_frame();
    assert_eq!(tester.events(), ["consumer producer pause"]);
    tester.set_producer_paused(false);

    assert_eq!(
        tester.events(),
        [
            "consumer producer resume",
            "send rtcp PLI 1000",
            "send rtcp PLI 1000",
        ]
    );
}

#[test]
fn the_first_key_frame_needs_no_request() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 10, &vp8(true)));

    let output = tester.take();

    assert_eq!(output.packets.len(), 1);
    assert!(!output.events.iter().any(|event| event.contains("PLI")));
}

#[test]
fn video_packets_are_mangled() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&with_extensions(
        packet(SSRC, 10, &vp8(true)),
        &[
            (Uri::Mid, b"mid"),
            (Uri::AbsSendTime, &[1, 2, 3]),
            (Uri::TransportWideCcDraft01, &[4, 5]),
            (Uri::SsrcAudioLevel, &[6]),
            (Uri::VideoOrientation, &[0b1101]),
            (Uri::AbsCaptureTime, &[1, 2, 3, 4, 5, 6, 7, 8]),
            (Uri::PlayoutDelay, &[7, 8, 9]),
            (Uri::MediasoupPacketId, &[1, 1, 1, 1]),
        ],
    ));

    let output = tester.take();
    let sent = &output.packets[0];

    assert_eq!(sent.payload_type(), MAPPED_PAYLOAD_TYPE);
    assert_eq!(sent.ssrc(), CONSUMER_SSRC);
    assert_eq!(sent.timestamp(), 90_000);
    assert_eq!(sent.payload(), vp8(true));

    for (uri, id) in EXTENSIONS {
        let expected: Option<&[u8]> = match uri {
            Uri::Mid => Some(b"7"),
            // Written by the Transport if needed.
            Uri::AbsSendTime => Some(&[0; 3]),
            Uri::TransportWideCcDraft01 => Some(&[0; 2]),
            Uri::VideoOrientation => Some(&[0b1101]),
            // The offset between clocks is not known yet.
            Uri::AbsCaptureTime => Some(&[1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0]),
            Uri::PlayoutDelay => Some(&[7, 8, 9]),
            Uri::MediasoupPacketId => Some(&[1, 1, 1, 1]),
            _ => None,
        };

        assert_eq!(sent.extension(id), expected, "{uri:?}");
    }

    assert!(output
        .events
        .contains(&"producer orientation true true 90".to_owned()));

    // It is only notified if it changes.
    for (seq, orientation, expected) in [
        (11, Some(0b1101), None),
        (12, None, None),
        (
            13,
            Some(0b0010),
            Some("producer orientation false false 180"),
        ),
    ] {
        let value = [orientation.unwrap_or_default()];
        let extensions: &[(Uri, &[u8])] = &[(Uri::VideoOrientation, &value)];
        let num = usize::from(orientation.is_some());

        tester.receive(&with_extensions(
            packet(SSRC, seq, &vp8(false)),
            &extensions[..num],
        ));
        assert_eq!(tester.events(), Vec::from_iter(expected));
    }
}

/// Payload types and header extension ids that are not the ones of the Router.
fn with_own_ids(mut request: TransportConsumeRequest) -> TransportConsumeRequest {
    let mime_type = request.rtp_parameters.codecs[0].mime_type.clone();

    request.codecs_mapping = [
        (MAPPED_PAYLOAD_TYPE, OWN_PAYLOAD_TYPE),
        (MAPPED_RTX_PAYLOAD_TYPE, OWN_RTX_PAYLOAD_TYPE),
        (MAPPED_RED_PAYLOAD_TYPE, OWN_RED_PAYLOAD_TYPE),
    ]
    .into_iter()
    .map(
        |(payload_type, mapped_payload_type)| RtpCodecsEncodingsMappingCodec {
            payload_type,
            mapped_payload_type,
        },
    )
    .collect();
    request.rtp_parameters.codecs = codecs(&mime_type, OWN_PAYLOAD_TYPE, OWN_RTX_PAYLOAD_TYPE);
    request.rtp_parameters.header_extensions = header_extensions([
        (Uri::Mid, mapped_extension_id::ABS_SEND_TIME),
        (Uri::TransportWideCcDraft01, mapped_extension_id::MID),
        (Uri::VideoOrientation, 14),
    ]);
    request
}

#[test]
fn packets_have_the_ids_of_the_remote_side() {
    let mut tester = Tester::new();

    tester.produce(produce_request("video/VP8", vec![encoding(SSRC)]));
    tester.consume(with_own_ids(consume_request("video/VP8", 1)));
    tester.take();

    for (seq, is_key_frame) in [(1, true), (2, false)] {
        tester.receive(&with_extensions(
            packet(SSRC, seq, &vp8(is_key_frame)),
            &[
                (Uri::Mid, b"mid"),
                (Uri::TransportWideCcDraft01, &[4, 5]),
                (Uri::VideoOrientation, &[0b1101]),
                // The remote side did not negotiate it.
                (Uri::PlayoutDelay, &[7, 8, 9]),
            ],
        ));
    }

    let sent = tester.take().packets;

    assert_eq!(sent.len(), 2);

    for packet in &sent {
        assert_eq!(packet.payload_type(), OWN_PAYLOAD_TYPE);

        for id in 1..=14 {
            let expected: Option<&[u8]> = match id {
                mapped_extension_id::ABS_SEND_TIME => Some(b"7"),
                mapped_extension_id::MID => Some(&[0; 2]),
                14 => Some(&[0b1101]),
                _ => None,
            };

            assert_eq!(packet.extension(id), expected, "{id}");
        }
    }

    // So do the retransmitted ones.
    tester.receive_rtcp(
        "recv",
        rtcp::Nack {
            sender_ssrc: 0,
            media_ssrc: CONSUMER_SSRC,
            items: vec![rtcp::NackItem {
                packet_id: sent[0].sequence_number(),
                lost_packet_bitmask: 1,
            }],
        },
    );

    let retransmitted = tester.take().packets;

    assert_eq!(retransmitted.len(), 2);

    for (mut packet, original) in retransmitted.into_iter().zip(&sent) {
        assert_eq!(packet.payload_type(), OWN_RTX_PAYLOAD_TYPE);
        assert!(packet.rtx_decode(OWN_PAYLOAD_TYPE, CONSUMER_SSRC));
        assert_eq!(packet.data(), original.data());
    }
}

#[test]
fn red_packets_have_the_payload_types_of_the_remote_side() {
    for supports_red in [true, false] {
        let mut tester = Tester::new();
        let mut request = with_own_ids(consume_request("audio/opus", 1));

        if supports_red {
            request
                .rtp_parameters
                .codecs
                .insert(0, codec("audio/red", OWN_RED_PAYLOAD_TYPE));
        }

        tester.produce(red_produce_request());
        tester.consume(request);
        tester.take();
        tester.receive(&red_packet(
            1,
            &[(PAYLOAD_TYPE, &[1; 300]), (PAYLOAD_TYPE, &[2; 4])],
        ));

        let expected = if supports_red {
            (
                OWN_RED_PAYLOAD_TYPE,
                red(&[(OWN_PAYLOAD_TYPE, &[1; 300]), (OWN_PAYLOAD_TYPE, &[2; 4])]),
            )
        } else {
            (OWN_PAYLOAD_TYPE, vec![2; 4])
        };

        assert_eq!(sent_payloads(&mut tester), [expected]);
    }
}

#[test]
fn audio_packets_are_mangled() {
    let mut tester = Tester::new();
    let mut request = produce_request("audio/opus", encodings(1));

    request.enable_mediasoup_packet_id_header_extension = true;
    tester.produce(request);
    tester.consume(consume_request("audio/opus", 1));

    for seq in [1, 2] {
        tester.receive(&with_extensions(
            packet(SSRC, seq, &[1, 2, 3, 4]),
            &[
                (Uri::SsrcAudioLevel, &[0x85]),
                (Uri::AbsSendTime, &[1, 2, 3]),
                (Uri::VideoOrientation, &[1]),
                // Its length is wrong.
                (Uri::AbsCaptureTime, &[1, 2, 3]),
            ],
        ));
    }

    let packets = tester.take().packets;

    // NOTE: Tests that run at the same time may use ids too.
    assert!(packets.iter().all(|packet| packet
        .extension(mapped_extension_id::MEDIASOUP_PACKET_ID)
        .is_some_and(|value| value.len() == 4)));
    assert_eq!(
        packets[0].extension(mapped_extension_id::SSRC_AUDIO_LEVEL),
        Some(&[0x85][..])
    );

    for id in [
        mapped_extension_id::ABS_SEND_TIME,
        mapped_extension_id::VIDEO_ORIENTATION,
        mapped_extension_id::ABS_CAPTURE_TIME,
    ] {
        assert_eq!(packets[0].extension(id), None);
    }
}

#[test]
fn packets_that_cannot_be_forwarded_are_discarded() {
    let mut tester = Tester::new();
    let mut request = produce_request("video/VP8", encodings(1));

    // Its payload type has no mapping.
    request.rtp_mapping.codecs.remove(0);
    tester.produce(request);
    tester.consume(consume_request("video/VP8", 1));
    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.verify_sent(None, 0);

    // It would be longer than what receivers accept once RTX encoded and protected.
    for (len, num_sent) in [(1900, 1), (2000, 0), (2020, 0)] {
        let mut payload = vec![0; len];
        let mut tester = Tester::with_consumer("video/VP8");

        payload[..4].copy_from_slice(&vp8(true));
        tester.receive(&packet(SSRC, 1, &payload));
        tester.verify_sent(None, num_sent);
    }
}

#[test]
fn audio_packets_that_are_not_sent_leave_no_gaps() {
    let mut tester = Tester::with_consumer("audio/opus");
    let payload = [0xFF; 4];

    // The Consumer is not active.
    tester.set_consumer_paused(true);
    tester.receive(&packet(SSRC, 1, &payload));
    tester.verify_sent(None, 0);
    tester.set_consumer_paused(false);

    for seq in 2..=4 {
        tester.receive(&packet(SSRC, seq, &payload));
    }

    let last = tester.verify_sent(None, 3);

    // It has no payload.
    tester.receive(&packet(SSRC, 5, &[]));
    tester.verify_sent(last, 0);
    tester.receive(&packet(SSRC, 6, &payload));
    tester.verify_sent(last, 1);
}

#[test]
fn unsupported_payload_types_are_not_sent() {
    let mut tester = Tester::new();
    let mut request = produce_request("audio/opus", encodings(1));

    // NOTE: The Producer maps the payload type to one that the Consumer does not have.
    request.rtp_mapping.codecs[0].mapped_payload_type = 112;
    tester.produce(request);
    tester.consume(consume_request("audio/opus", 1));
    tester.receive(&packet(SSRC, 1, &[0xFF; 4]));
    tester.verify_sent(None, 0);
}

/// Producer of Opus and RED, being the latter the preferred one.
fn red_produce_request() -> TransportProduceRequest {
    let mut request = produce_request("audio/opus", encodings(1));

    request
        .rtp_parameters
        .codecs
        .insert(0, codec("audio/red", RED_PAYLOAD_TYPE));
    request
        .rtp_mapping
        .codecs
        .push(RtpCodecsEncodingsMappingCodec {
            payload_type: RED_PAYLOAD_TYPE,
            mapped_payload_type: MAPPED_RED_PAYLOAD_TYPE,
        });
    request
}

fn red_packet(seq: u16, blocks: &[(u8, &[u8])]) -> Packet {
    with_payload_type(packet(SSRC, seq, &red(blocks)), RED_PAYLOAD_TYPE)
}

/// Payload types and payloads of the packets sent since the last call.
fn sent_payloads(tester: &mut Tester) -> Vec<(u8, Vec<u8>)> {
    tester
        .take()
        .packets
        .iter()
        .map(|packet| (packet.payload_type(), packet.payload().to_vec()))
        .collect()
}

#[test]
fn red_is_sent_to_consumers_that_support_it() {
    let mut tester = Tester::new();
    let mut request = consume_request("audio/opus", 1);

    request
        .rtp_parameters
        .codecs
        .insert(0, codec("audio/red", MAPPED_RED_PAYLOAD_TYPE));
    tester.produce(red_produce_request());
    tester.consume(request);
    tester.take();

    // NOTE: The stream is created by a RED packet.
    tester.receive(&red_packet(
        1,
        &[(PAYLOAD_TYPE, &[1; 300]), (PAYLOAD_TYPE, &[2; 4])],
    ));
    // The sender does not use RED if the packet would be too big.
    tester.receive(&packet(SSRC, 2, &[3; 4]));
    assert_eq!(
        sent_payloads(&mut tester),
        [
            (
                MAPPED_RED_PAYLOAD_TYPE,
                red(&[
                    (MAPPED_PAYLOAD_TYPE, &[1; 300]),
                    (MAPPED_PAYLOAD_TYPE, &[2; 4])
                ])
            ),
            (MAPPED_PAYLOAD_TYPE, vec![3; 4]),
        ]
    );
}

#[test]
fn red_is_removed_for_consumers_that_do_not_support_it() {
    let mut tester = Tester::new();

    tester.produce(red_produce_request());
    tester.consume(consume_request("audio/opus", 1));
    tester.take();

    tester.receive(&red_packet(
        1,
        &[(PAYLOAD_TYPE, &[1; 300]), (PAYLOAD_TYPE, &[2; 4])],
    ));
    tester.receive(&packet(SSRC, 2, &[3; 4]));

    let sent = tester.take().packets;

    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[1].sequence_number(),
        sent[0].sequence_number().wrapping_add(1)
    );

    for (packet, payload) in sent.iter().zip([[2; 4], [3; 4]]) {
        assert_eq!(packet.payload_type(), MAPPED_PAYLOAD_TYPE);
        assert_eq!(packet.payload(), payload);
        assert_eq!(packet.timestamp(), 90_000);
    }

    // The retransmitted packet is the one that was sent.
    tester.receive_rtcp(
        "recv",
        rtcp::Nack {
            sender_ssrc: 0,
            media_ssrc: CONSUMER_SSRC,
            items: vec![rtcp::NackItem {
                packet_id: sent[0].sequence_number(),
                lost_packet_bitmask: 0,
            }],
        },
    );

    let mut retransmitted = tester.take().packets.remove(0);

    assert!(retransmitted.rtx_decode(MAPPED_PAYLOAD_TYPE, CONSUMER_SSRC));
    assert_eq!(retransmitted.data(), sent[0].data());
}

#[test]
fn dtx_in_red_is_ignored_if_requested() {
    for (ignore_dtx, num_sent) in [(false, 2), (true, 1)] {
        let mut tester = Tester::new();

        tester.produce(red_produce_request());
        tester.consume(TransportConsumeRequest {
            ignore_dtx,
            ..consume_request("audio/opus", 1)
        });
        tester.receive(&red_packet(
            1,
            &[(PAYLOAD_TYPE, &[0; 4]), (PAYLOAD_TYPE, &[0])],
        ));
        tester.receive(&red_packet(
            2,
            &[(PAYLOAD_TYPE, &[0]), (PAYLOAD_TYPE, &[0; 4])],
        ));
        tester.verify_sent(None, num_sent);
    }
}

#[test]
fn wrong_red_packets_are_discarded() {
    let mut tester = Tester::new();

    tester.produce(red_produce_request());
    tester.consume(consume_request("audio/opus", 1));
    tester.take();

    // Not valid, with a payload type that has no mapping and RED within RED.
    tester.receive(&with_payload_type(
        packet(SSRC, 1, &[0x80 | PAYLOAD_TYPE, 0, 9, 0]),
        RED_PAYLOAD_TYPE,
    ));
    tester.receive(&red_packet(2, &[(99, &[1]), (PAYLOAD_TYPE, &[2; 4])]));
    tester.receive(&red_packet(3, &[(RED_PAYLOAD_TYPE, &[1; 4])]));
    tester.verify_sent(None, 0);

    // It just has padding, so it leaves no gap.
    tester.receive(&packet(SSRC, 4, &[2; 4]));

    let last = tester.verify_sent(None, 1);

    tester.receive(&with_payload_type(packet(SSRC, 5, &[]), RED_PAYLOAD_TYPE));
    tester.receive(&red_packet(6, &[(PAYLOAD_TYPE, &[2; 4])]));
    tester.verify_sent(last, 1);
}

/// NOTE: The Producer discards duplicated packets, so the Consumer is given them here.
#[test]
fn already_dropped_sequence_numbers_are_not_sent() {
    let mut tester = Tester::with_consumer("audio/opus");
    let send = |tester: &mut Tester, seq, payload_type| {
        let mut packet = packet(MAPPED_SSRC, seq, &[0xFF; 4]);

        packet.set_payload_type(payload_type);

        let Some(RouterEntity::Producer(key)) = tester.entity("producer") else {
            panic!("no Producer");
        };

        tester.router.forward_rtp_packet(key, packet, tester.now_us);
    };

    tester.receive(&packet(SSRC, 1, &[0xFF; 4]));

    for seq in 2..=3 {
        send(&mut tester, seq, MAPPED_PAYLOAD_TYPE);
    }

    let last = tester.verify_sent(None, 3);

    send(&mut tester, 4, MAPPED_PAYLOAD_TYPE + 5);
    send(&mut tester, 4, MAPPED_PAYLOAD_TYPE);
    tester.verify_sent(last, 0);
    send(&mut tester, 5, MAPPED_PAYLOAD_TYPE);
    tester.verify_sent(last, 1);
}

#[test]
fn packets_previous_to_the_key_frame_are_sent_after_it() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 65_533, &vp8(true)));
    tester.receive(&packet(SSRC, 65_534, &vp8(false)));

    let last = tester.verify_sent(None, 2);

    tester.set_consumer_paused(true);
    tester.set_consumer_paused(false);

    // They wait for the key frame, which comes right before the last one across the wrap.
    for seq in [65_534, 0] {
        tester.receive(&packet(SSRC, seq, &vp8(false)));
    }

    tester.verify_sent(last, 0);
    tester.receive(&packet(SSRC, 65_535, &vp8(true)));

    let last = tester.verify_sent(last, 2);

    // They were not kept.
    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.verify_sent(last, 1);
}

/// NOTE: In the C++ worker the packets that wait for the key frame have the MID of the first Consumer
/// that kept them.
#[test]
fn every_consumer_has_its_own_mid() {
    let mut tester = Tester::with_consumer("video/VP8");
    let mut request = consume_request("video/VP8", 1);

    request.consumer_id = "other".to_owned();
    request.rtp_parameters.mid = Some("8".to_owned());
    request.rtp_parameters.encodings = vec![encoding(8000)];
    tester.consume(request);

    for (seq, is_key_frame) in [(2, false), (1, true), (3, false)] {
        tester.receive(&packet(SSRC, seq, &vp8(is_key_frame)));
    }

    let packets = tester.take().packets;

    assert_eq!(packets.len(), 6);

    for packet in packets {
        let expected: &[u8] = if packet.ssrc() == CONSUMER_SSRC {
            b"7"
        } else {
            b"8"
        };

        assert_eq!(packet.extension(mapped_extension_id::MID), Some(expected));
    }
}

#[test]
fn sync_survives_a_key_frame_dropped_because_of_its_layers() {
    let mut tester = Tester::new();
    let mut request = consume_request("video/VP9", 1);

    request.preferred_layers = Some(ConsumerLayers {
        spatial_layer: 0,
        temporal_layer: Some(0),
    });
    tester.produce(produce_request("video/VP9", encodings(1)));

    // The Consumer needs that the layer is being received.
    for seq in 901..=1000 {
        tester.receive(&packet(SSRC, seq, &vp9(seq == 901, 0)));
        tester.now_us += 1000;
    }

    let scalability_mode = Some("L1T3".to_owned());

    request.consumable_rtp_encodings[0].scalability_mode = scalability_mode;
    tester.consume(request);
    tester.take();

    for seq in 1001..=1003 {
        tester.receive(&packet(SSRC, seq, &vp9(seq == 1001, 0)));
    }

    let last = tester.verify_sent(None, 3);

    tester.set_consumer_paused(true);
    tester.set_consumer_paused(false);
    tester.receive(&packet(SSRC, 1004, &vp9(false, 0)));
    // That temporal layer does not exist.
    tester.receive(&packet(SSRC, 1005, &vp9(true, 3)));
    tester.verify_sent(last, 0);
    tester.receive(&packet(SSRC, 1006, &vp9(true, 0)));
    tester.verify_sent(last, 1);
}

#[test]
fn nothing_is_sent_while_the_producer_is_paused() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 1, &vp8(true)));

    let last = tester.verify_sent(None, 1);

    tester.set_producer_paused(true);
    tester.receive(&packet(SSRC, 2, &vp8(true)));

    let output = tester.take();

    assert_eq!(output.packets.len(), 0);
    assert_eq!(output.events, ["consumer producer pause"]);
    tester.set_producer_paused(false);
    tester.receive(&packet(SSRC, 3, &vp8(true)));
    tester.verify_sent(last, 1);
}

#[test]
fn lost_packets_are_retransmitted() {
    let mut tester = Tester::with_consumer("video/VP8");

    for (seq, is_key_frame) in [(1, true), (2, false)] {
        tester.receive(&packet(SSRC, seq, &vp8(is_key_frame)));
    }

    let sent = tester.take().packets;

    tester
        .request(
            "consumer",
            Body::ConsumerEnableTraceEvent(EnableTraceEventRequest {
                events: vec![ConsumerTraceEventType::Nack, ConsumerTraceEventType::Rtp],
            }),
        )
        .unwrap();
    tester.receive_rtcp(
        "recv",
        rtcp::Nack {
            sender_ssrc: 0,
            media_ssrc: CONSUMER_SSRC,
            items: vec![rtcp::NackItem {
                packet_id: sent[0].sequence_number(),
                lost_packet_bitmask: 1,
            }],
        },
    );

    let output = tester.take();

    assert_eq!(
        output.events,
        [
            "consumer trace Nack In",
            "consumer trace Rtp Out 7001 rtx:true",
            "consumer trace Rtp Out 7001 rtx:true",
        ]
    );
    assert_eq!(output.packets.len(), 2);

    for (mut packet, original) in output.packets.into_iter().zip(&sent) {
        assert_eq!(packet.payload_type(), MAPPED_RTX_PAYLOAD_TYPE);
        assert_eq!(packet.ssrc(), CONSUMER_RTX_SSRC);
        assert!(packet.rtx_decode(MAPPED_PAYLOAD_TYPE, CONSUMER_SSRC));
        assert_eq!(packet.data(), original.data());
    }
}

#[test]
fn traces() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester
        .request(
            "producer",
            Body::ProducerEnableTraceEvent(EnableTraceEventRequest {
                events: vec![
                    ProducerTraceEventType::KeyFrame,
                    ProducerTraceEventType::Rtp,
                    ProducerTraceEventType::Pli,
                    ProducerTraceEventType::SR,
                    ProducerTraceEventType::Nack,
                ],
            }),
        )
        .unwrap();
    tester
        .request(
            "consumer",
            Body::ConsumerEnableTraceEvent(EnableTraceEventRequest {
                events: vec![
                    ConsumerTraceEventType::KeyFrame,
                    ConsumerTraceEventType::Rtp,
                    ConsumerTraceEventType::Pli,
                    ConsumerTraceEventType::Fir,
                ],
            }),
        )
        .unwrap();
    tester.take();
    tester.receive(&packet(SSRC, 2, &vp8(true)));
    tester.receive(&packet(SSRC, 3, &vp8(false)));
    assert_eq!(
        tester.events(),
        [
            "producer trace KeyFrame In 1000 rtx:false",
            "consumer trace KeyFrame Out 7000 rtx:false",
            "producer trace Rtp In 1000 rtx:false",
            "consumer trace Rtp Out 7000 rtx:false",
        ]
    );
    tester.receive_rtcp(
        "recv",
        rtcp::Pli {
            sender_ssrc: 0,
            media_ssrc: CONSUMER_SSRC,
        },
    );
    assert_eq!(
        tester.events(),
        [
            "consumer trace Pli In 7000",
            "producer trace Pli Out 1000",
            "send rtcp PLI 1000",
        ]
    );
    tester.receive_rtcp(
        "recv",
        rtcp::Fir {
            sender_ssrc: 0,
            media_ssrc: 0,
            items: vec![rtcp::FirItem {
                ssrc: CONSUMER_SSRC,
                sequence_number: 1,
            }],
        },
    );
    assert_eq!(tester.events(), ["consumer trace Fir In 7000"]);
    tester.receive_rtcp(
        "send",
        rtcp::SenderReport {
            ssrc: SSRC,
            ntp: Ntp::from_time_us(1_000_000),
            rtp_timestamp: 90_000,
            packet_count: 3,
            octet_count: 12,
            report_blocks: Vec::new(),
        },
    );
    assert_eq!(tester.events(), ["producer trace Sr In 1000 3"]);
}

/// The header extensions written by the Transport are also traced.
#[test]
fn traced_packets_are_the_sent_ones() {
    let mut tester = Tester::new();
    let mut request = consume_request("video/VP8", 1);

    // There is no bandwidth estimation in DirectTransports.
    tester.create_plain_transport(("127.0.0.1", 9), TransportOptions::default());
    request.rtp_parameters.codecs[0]
        .rtcp_feedback
        .push(RtcpFeedback {
            r#type: "transport-cc".to_owned(),
            parameter: None,
        });
    tester.produce(produce_request("video/VP8", encodings(1)));
    tester
        .request("plain", Body::TransportConsume(Box::new(request)))
        .unwrap();
    tester
        .request(
            "consumer",
            Body::ConsumerEnableTraceEvent(EnableTraceEventRequest {
                events: vec![ConsumerTraceEventType::Rtp],
            }),
        )
        .unwrap();

    for seq in 1..=3 {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    let wide_seqs = tester.take().traced_wide_seqs;

    assert_eq!(wide_seqs.len(), 3);
    assert_eq!(wide_seqs[2], wide_seqs[0] + 2);
}

#[test]
fn simulcast_layers() {
    let set_preferred_layers = |tester: &mut Tester, spatial_layer, temporal_layer| {
        tester
            .request(
                "consumer",
                Body::ConsumerSetPreferredLayers(ConsumerLayers {
                    spatial_layer,
                    temporal_layer,
                }),
            )
            .unwrap();
    };
    let mut tester = Tester::new();

    tester.produce(produce_request("video/VP8", encodings(2)));

    let mut request = consume_request("video/VP8", 2);

    request.preferred_layers = Some(ConsumerLayers {
        spatial_layer: 0,
        temporal_layer: Some(7),
    });
    tester.take();
    tester.consume(request);

    let response = tester.take().responses.pop();

    assert_eq!(
        response,
        Some(ResponseData::TransportConsume(TransportConsumeResponse {
            paused: false,
            producer_paused: false,
            score: ConsumerScore {
                score: 10,
                producer_score: 0,
                producer_scores: vec![0, 0],
            },
            // Limited to the existing ones.
            preferred_layers: Some(ConsumerLayers {
                spatial_layer: 0,
                temporal_layer: Some(2),
            }),
        }))
    );

    for (index, ssrc) in [SSRC, SSRC + 10].into_iter().enumerate() {
        tester.receive(&packet(ssrc, 1, &vp8(true)));
        tester.now_us += 1000;
        tester.receive(&packet(ssrc, 2, &vp8(false)));

        let output = tester.take();

        assert_eq!(output.packets.len(), if index == 0 { 2 } else { 0 });
        assert_eq!(
            output
                .events
                .iter()
                .any(|event| event == "consumer layers 0:0"),
            index == 0
        );
    }

    // The highest temporal layer is the default one.
    for (spatial_layer, temporal_layer, expected) in [
        (9, None, (1, 2)),
        (0, Some(1), (0, 1)),
        (1, Some(5), (1, 2)),
    ] {
        set_preferred_layers(&mut tester, spatial_layer, temporal_layer);

        let response = tester.take().responses.pop();

        assert_eq!(
            response,
            Some(ResponseData::ConsumerPreferredLayers(Some(
                ConsumerLayers {
                    spatial_layer: expected.0,
                    temporal_layer: Some(expected.1),
                }
            )))
        );
    }

    tester.set_consumer_paused(true);
    assert_eq!(tester.events(), ["consumer layers none"]);
}

fn close_consumer_request(id: &str) -> Body {
    Body::TransportCloseConsumer(ConsumerIdRequest {
        consumer_id: id.to_owned(),
    })
}

/// NOTE: No packet is received, as if the remote side had already stopped sending.
#[test]
fn wanted_layers() {
    fn check(tester: &mut Tester, right_away: &[Option<u8>], later: &[Option<u8>]) {
        assert_eq!(tester.take().wanted_layers, right_away);
        tester.advance(1999);
        assert_eq!(tester.take().wanted_layers, NO_LAYERS);
        tester.advance(1);
        assert_eq!(tester.take().wanted_layers, later);
    }

    const NO_LAYERS: [Option<u8>; 0] = [];

    let mut tester = Tester::new();

    tester.produce(produce_request("video/VP8", encodings(3)));
    assert_eq!(
        tester.take().responses,
        [ResponseData::TransportProduce {
            r#type: ProducerType::Simulcast,
            wanted_layers: Some(ProducerLayers { spatial_layer: 2 }),
        }]
    );
    check(&mut tester, &[], &[None]);

    let mut request = consume_request("video/VP8", 3);

    request.preferred_layers = Some(ConsumerLayers {
        spatial_layer: 1,
        temporal_layer: None,
    });
    request.paused = true;
    tester.consume(request);
    check(&mut tester, &[], &[]);
    tester.set_consumer_paused(false);
    check(&mut tester, &[Some(1)], &[]);
    // It does not matter, since the Consumer will want the same once it is resumed.
    tester.set_producer_paused(true);
    check(&mut tester, &[], &[]);

    // The highest one among all the Consumers.
    let mut request = consume_request("video/VP8", 3);

    request.consumer_id = "other".to_owned();
    request.rtp_parameters.encodings[0].ssrc = Some(CONSUMER_SSRC + 10);
    tester.consume(request);
    check(&mut tester, &[Some(2)], &[]);

    for (spatial_layer, right_away, later) in [
        (0, vec![], vec![Some(1)]),
        (2, vec![Some(2)], vec![]),
        (1, vec![], vec![Some(1)]),
    ] {
        tester
            .request(
                "other",
                Body::ConsumerSetPreferredLayers(ConsumerLayers {
                    spatial_layer,
                    temporal_layer: None,
                }),
            )
            .unwrap();
        check(&mut tester, &right_away, &later);
    }

    tester
        .request("recv", close_consumer_request("other"))
        .unwrap();
    check(&mut tester, &[], &[]);
    tester.set_consumer_paused(true);
    check(&mut tester, &[], &[None]);
    tester.set_consumer_paused(false);
    check(&mut tester, &[Some(1)], &[]);
    tester
        .request("recv", close_consumer_request("consumer"))
        .unwrap();
    check(&mut tester, &[], &[None]);
}

#[test]
fn wanted_layers_by_type() {
    for (mime_type, produced, consumed, type_, expected) in [
        (
            "audio/opus",
            encodings(1),
            1,
            RtpParametersType::Simple,
            [None; 2],
        ),
        (
            "video/VP8",
            encodings(1),
            1,
            RtpParametersType::Simple,
            [Some(0); 2],
        ),
        (
            "video/VP8",
            encodings(3),
            3,
            RtpParametersType::Simulcast,
            [Some(2), Some(0)],
        ),
        // Nobody knows what is wanted at the other side.
        (
            "video/VP8",
            encodings(3),
            3,
            RtpParametersType::Pipe,
            [Some(2); 2],
        ),
        (
            "video/VP9",
            vec![RtpEncodingParameters {
                scalability_mode: Some("L3T3".to_owned()),
                ..encoding(SSRC)
            }],
            1,
            RtpParametersType::Svc,
            [Some(2), Some(0)],
        ),
    ] {
        let mut tester = Tester::new();

        tester.produce(produce_request(mime_type, produced));

        let [ResponseData::TransportProduce { wanted_layers, .. }] = tester.take().responses[..]
        else {
            panic!("not the expected response");
        };

        assert_eq!(
            wanted_layers.map(|layers| layers.spatial_layer),
            expected[0]
        );

        let mut request = consume_request(mime_type, consumed);

        match type_ {
            RtpParametersType::Pipe => {
                request.rtp_parameters.encodings = (0..consumed as u32)
                    .map(|index| encoding(CONSUMER_SSRC + 10 * index))
                    .collect();
            }
            RtpParametersType::Svc => {
                request.rtp_parameters.encodings[0].scalability_mode = Some("L3T3".to_owned());
                request.consumable_rtp_encodings[0].scalability_mode = Some("L3T3".to_owned());
            }
            _ => {}
        }

        request.r#type = type_;
        request.preferred_layers = Some(ConsumerLayers {
            spatial_layer: 0,
            temporal_layer: None,
        });
        tester.consume(request);
        tester.advance(5000);
        assert_eq!(
            tester.take().wanted_layers,
            expected[1..]
                .iter()
                .copied()
                .filter(|layer| *layer != expected[0])
                .collect::<Vec<_>>(),
            "{mime_type} {type_:?}"
        );
    }
}

/// What a Consumer loses is only told to the stream of the Producer that it gets.
#[test]
fn remote_losses_are_reported_per_stream() {
    for (type_, num_consumer_streams, expected) in [
        (RtpParametersType::Simulcast, 1, [true, false]),
        (RtpParametersType::Pipe, 2, [false, true]),
    ] {
        let mut tester = Tester::new();
        let mut produce = produce_request("video/VP8", encodings(2));
        let mut consume = consume_request("video/VP8", 2);

        // Otherwise the losses of Consumers are not taken into account.
        produce.rtp_parameters.codecs[0].parameters =
            KeyValueParameters(vec![integer_parameter("useinbandfec", 1)]);
        consume.r#type = type_;

        if type_ == RtpParametersType::Pipe {
            consume.rtp_parameters.encodings = vec![encoding(6990), encoding(CONSUMER_SSRC)];
        }

        assert_eq!(consume.rtp_parameters.encodings.len(), num_consumer_streams);
        consume.preferred_layers = Some(ConsumerLayers {
            spatial_layer: 0,
            temporal_layer: None,
        });
        tester.produce(produce);
        tester.consume(consume);

        // Losses are measured since the previous report.
        for seq in 1..=2 {
            for ssrc in [SSRC, SSRC + 10] {
                tester.receive(&packet(ssrc, seq, &vp8(true)));
            }

            let packets = tester.take().packets;
            let sent = packets
                .iter()
                .find(|packet| packet.ssrc() == CONSUMER_SSRC)
                .unwrap();

            tester.receive_rtcp(
                "recv",
                rtcp::ReceiverReport {
                    ssrc: 1,
                    report_blocks: vec![rtcp::ReportBlock {
                        ssrc: CONSUMER_SSRC,
                        fraction_lost: 0,
                        total_lost: i32::from(seq) - 1,
                        extended_highest_seq: sent.sequence_number().into(),
                        jitter: 0,
                        last_sender_report: 0,
                        delay_since_last_sender_report: 0,
                    }],
                },
            );
        }

        let router = &mut tester.router;
        let producer = router.producers.values_mut_unmarked().next().unwrap();
        let blocks = producer.report_blocks(tester.now_us, |key, mapped_ssrc| {
            router.consumers[key].remote_fraction_lost(mapped_ssrc)
        });

        assert_eq!(
            blocks
                .iter()
                .map(|block| (block.ssrc, block.fraction_lost > 0))
                .collect::<Vec<_>>(),
            [(SSRC, expected[0]), (SSRC + 10, expected[1])]
        );
    }
}

#[test]
fn packets_that_are_not_sent_do_not_count_in_transport_stats() {
    let mut tester = Tester::with_consumer("audio/opus");

    // It never gets connected.
    tester
        .request(
            "router",
            Body::RouterCreatePlainTransport(Box::new(plain_transport_request(
                TransportOptions::default(),
            ))),
        )
        .unwrap();

    for (id, is_sent) in [("recv", true), ("plain", false)] {
        let key = tester.transport(id);
        let transport = &mut tester.router.transports[key];
        let (_, consumer) = tester.router.consumers.iter().next().unwrap();

        for is_retransmission in [false, true] {
            transport.send_consumer_packet(
                consumer,
                &mut packet(CONSUMER_SSRC, 1, &[1; 10]),
                is_retransmission,
                tester.now_us,
            );
        }

        for calculator in [&transport.media.sent, &transport.media.sent_rtx] {
            assert_eq!(calculator.bytes() > 0, is_sent, "{id}");
        }
    }
}

#[test]
fn priority() {
    let body = |priority| Body::ConsumerSetPriority(ConsumerSetPriorityRequest { priority });
    let mut tester = Tester::with_consumer("audio/opus");

    assert_eq!(
        tester.request_error("consumer", body(0)),
        "wrong priority (must be higher than 0)"
    );
    tester.request("consumer", body(7)).unwrap();
    assert_eq!(tester.take().responses, [ResponseData::ConsumerPriority(7)]);
}

#[test]
fn wrong_requests_are_rejected() {
    let mut tester = Tester::with_consumer("audio/opus");
    let close_producer = Body::TransportCloseProducer(ProducerIdRequest {
        producer_id: "foo".to_owned(),
    });

    for (id, body, error) in [
        (
            "producer",
            Body::ConsumerPause,
            "unknown method 'consumer.pause'",
        ),
        (
            "consumer",
            Body::ProducerPause,
            "unknown method 'producer.pause'",
        ),
        (
            "send",
            close_producer,
            "Producer not found [method:transport.closeProducer]",
        ),
    ] {
        assert_eq!(tester.request_error(id, body), error);
    }
}

#[test]
fn consumers_without_layers() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester
        .request(
            "consumer",
            Body::ConsumerSetPreferredLayers(ConsumerLayers {
                spatial_layer: 1,
                temporal_layer: None,
            }),
        )
        .unwrap();

    let output = tester.take();

    assert_eq!(output.events, NOTHING);
    assert_eq!(
        output.responses,
        [ResponseData::ConsumerPreferredLayers(None)]
    );
}

#[test]
fn wrong_svc_consumers_are_rejected() {
    let mut tester = Tester::new();

    tester.produce(produce_request("video/VP9", encodings(1)));

    for (codec, mode, error) in [
        ("video/VP9", None, "invalid number of layers"),
        (
            "audio/opus",
            Some("L1T3"),
            "audio/opus codec not supported for svc",
        ),
    ] {
        let mut request = consume_request(codec, 1);

        request.consumable_rtp_encodings[0].scalability_mode = Some("L1T3".to_owned());
        request.rtp_parameters.encodings[0].scalability_mode = mode.map(str::to_owned);
        assert_eq!(
            tester.request_error("recv", Body::TransportConsume(Box::new(request))),
            error
        );
    }
}

#[test]
fn pipe_consumers_send_every_stream() {
    let mut tester = Tester::new();
    let mut request = consume_request("video/VP8", 2);

    request.r#type = RtpParametersType::Pipe;
    request.rtp_parameters.encodings = vec![encoding(7000), encoding(7010)];
    tester.produce(produce_request("video/VP8", encodings(2)));
    tester.consume(request);

    for (ssrc, expected) in [(SSRC, 7000), (SSRC + 10, 7010), (SSRC, 7000)] {
        tester.receive(&packet(ssrc, tester.now_us as u16, &vp8(true)));
        tester.now_us += 1;

        let output = tester.take();

        assert_eq!(output.packets[0].ssrc(), expected);
        // Their score is hardcoded.
        assert!(!output.events.iter().any(|event| event.contains("consumer")));
    }
}

#[test]
fn closing_a_producer_closes_its_consumers() {
    let mut tester = Tester::with_consumer("video/VP8");

    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.take();
    tester
        .request(
            "send",
            Body::TransportCloseProducer(ProducerIdRequest {
                producer_id: "producer".to_owned(),
            }),
        )
        .unwrap();
    assert_eq!(tester.events(), ["consumer producer close"]);
    assert_eq!(tester.entity("producer"), None);
    assert_eq!(tester.entity("consumer"), None);
    // Its ids and SSRCs can be used again.
    tester.produce(produce_request("video/VP8", encodings(1)));
    tester.consume(consume_request("video/VP8", 1));
    tester.receive(&packet(SSRC, 1, &vp8(true)));
    tester.verify_sent(None, 1);
}

#[test]
fn periodic_rtcp() {
    let mut tester = Tester::with_consumer("video/VP8");

    for seq in 1..=3 {
        tester.receive(&packet(SSRC, seq, &vp8(seq == 1)));
    }

    tester.take();
    tester.now_us += 1_600_000;

    for (transport, expected) in [
        ("recv", "recv rtcp SR 7000 3"),
        ("send", "send rtcp RR [1000]"),
    ] {
        let entity = tester.entity(transport).unwrap();

        tester.router.handle_entity_timeout(entity, tester.now_us);

        let events = tester.events();

        assert!(events.contains(&expected.to_owned()), "{events:?}");
        // It is not its time yet.
        tester.router.handle_entity_timeout(entity, tester.now_us);
        assert_eq!(tester.events(), NOTHING);
    }
}
