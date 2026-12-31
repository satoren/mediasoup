//! RTP and RTCP that go through the network. What Producers and Consumers do with them is tested in
//! the Router.

use super::web_rtc::{individual, options, Client};
use super::*;
use crate::rtc::ecn::Ecn;
use crate::rtc::rtcp::{ExtendedReport, Fir, FirItem, Nack, NackItem, Pli};
use crate::rtc::rtp::parameters::tests::{codec, rtx_codec};
use crate::sys::udp_ecn;
use crate::utils::time::Ntp;
use base64ct::{Base64, Encoding};
use rtc::rtp::types::{
    MediaKind, RtcpFeedback, RtcpParameters, RtpEncodingParameters, RtpHeaderExtensionParameters,
    RtpHeaderExtensionUriType as Uri, RtpParameters, RtpParametersType, RtpRtxParameters,
};
use rtc::srtp::types::SrtpParameters;
use socket2::SockRef;
use std::ops::Deref;

const PAYLOAD_TYPE: u8 = 100;
pub(super) const PRODUCER_SSRC: u32 = 1000;
pub(super) const CONSUMER_SSRC: u32 = 7000;
const CONSUMER_RTX_SSRC: u32 = 7001;
const MAPPED_SSRC: u32 = 5000;
/// Header extensions of the packets of the remote side.
pub(super) const EXTENSIONS: [(Uri, u8); 2] = [(Uri::AbsSendTime, 4), (Uri::TransportWideCc01, 5)];

/// Remote side of the Transport 't'.
pub(super) enum Remote {
    WebRtc(Box<Client>),
    Plain {
        socket: mio::net::UdpSocket,
        /// If it does not use RTCP-mux.
        rtcp_socket: Option<mio::net::UdpSocket>,
        srtp: Box<SrtpPeer>,
        /// Marks of the packets in `srtp.rtp`, if they are wanted.
        marks: Vec<Ecn>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum RemoteKind {
    WebRtc(Protocol),
    Plain { rtcp_mux: bool },
    Pipe,
}

impl Remote {
    pub(super) fn srtp(&mut self) -> &mut SrtpPeer {
        match self {
            Self::WebRtc(client) => client.srtp.as_mut().unwrap(),
            Self::Plain { srtp, .. } => srtp,
        }
    }

    /// Takes everything received.
    pub(super) fn process(&mut self) {
        match self {
            Self::WebRtc(client) => client.process(),
            Self::Plain {
                socket,
                rtcp_socket,
                srtp,
                marks,
            } => {
                let mut buffer = [0; 65536];

                for (is_rtcp, socket) in [(false, Some(&*socket)), (true, rtcp_socket.as_ref())] {
                    while let Some(Ok((len, _, ecn))) =
                        socket.map(|socket| udp_ecn::recv_from(socket, &mut buffer))
                    {
                        assert!(!is_rtcp || rtcp::is_rtcp(&buffer[..len]));

                        // Only RTP is marked.
                        if rtcp::is_rtcp(&buffer[..len]) {
                            assert_eq!(ecn, Ecn::NotEct);
                        } else {
                            marks.push(ecn);
                        }

                        assert!(srtp.receive(&buffer[..len]));
                    }
                }
            }
        }
    }

    /// Sends something as is.
    pub(super) fn send(&mut self, data: &[u8]) {
        match self {
            Self::WebRtc(client) => client.send(data),
            Self::Plain {
                socket,
                rtcp_socket,
                ..
            } => {
                let socket = match rtcp_socket {
                    Some(rtcp_socket) if rtcp::is_rtcp(data) => rtcp_socket,
                    _ => socket,
                };

                socket.send(data).unwrap();
            }
        }
    }

    pub(super) fn send_rtp(&mut self, packet: &Packet) {
        let data = self.srtp().protect_rtp(packet.data());

        self.send(&data);
    }

    pub(super) fn send_rtcp(&mut self, packet: impl Into<rtcp::Packet>) {
        let mut compound = rtcp::CompoundPacket::default();

        compound.push(packet.into());

        let data = self.srtp().protect_rtcp(&compound.to_vec());

        self.send(&data);
    }
}

pub(super) fn feedback(type_: &str, parameter: &str) -> RtcpFeedback {
    RtcpFeedback {
        type_: type_.to_owned(),
        parameter: Some(parameter.to_owned()),
    }
}

fn to_non_blocking(socket: UdpSocket) -> mio::net::UdpSocket {
    udp_ecn::enable_receiving(SockRef::from(&socket).deref()).unwrap();
    socket.set_nonblocking(true).unwrap();
    mio::net::UdpSocket::from_std(socket)
}

/// `bwe_feedback` is the type and the optional parameter.
fn rtp_parameters(ssrc: u32, bwe_feedback: &str) -> Box<RtpParameters> {
    let mut codec = codec("video/VP8", PAYLOAD_TYPE);
    let (type_, parameter) = bwe_feedback.split_once(' ').unwrap_or((bwe_feedback, ""));

    codec.rtcp_feedback = Some(vec![
        feedback("nack", ""),
        feedback("nack", "pli"),
        feedback("ccm", "fir"),
        feedback(type_, parameter),
    ]);

    let mut rtx_codec = rtx_codec(PAYLOAD_TYPE + 1, PAYLOAD_TYPE.into());

    if type_ == "ack" {
        // It must be in all of them.
        rtx_codec.rtcp_feedback = Some(vec![feedback(type_, parameter)]);
    }

    Box::new(RtpParameters {
        codecs: vec![codec, rtx_codec],
        header_extensions: EXTENSIONS
            .iter()
            // Those that need the other one are not used.
            .filter(|(uri, _)| (*uri == Uri::TransportWideCc01) == (bwe_feedback == "transport-cc"))
            .map(|(uri, id)| RtpHeaderExtensionParameters {
                uri: *uri,
                id: *id,
                ..Default::default()
            })
            .collect(),
        encodings: vec![RtpEncodingParameters {
            ssrc: Some(ssrc),
            rtx: Some(Box::new(RtpRtxParameters { ssrc: ssrc + 1 })),
            ..Default::default()
        }],
        rtcp: Box::new(RtcpParameters {
            cname: Some("cname".to_owned()),
            reduced_size: true,
        }),
        ..Default::default()
    })
}

/// Whole key frame of VP8 with the given sequence number.
pub(super) fn key_frame(seq: u16, len: usize) -> Packet {
    let mut packet = Packet::new();
    let mut payload = vec![seq as u8; len];

    payload[..4].copy_from_slice(&[0x90, 0x20, 0x20, 0]);
    packet.set_payload_type(PAYLOAD_TYPE);
    packet.set_ssrc(PRODUCER_SSRC);
    packet.set_sequence_number(seq);
    packet.set_timestamp(u32::from(seq) * 3000);
    packet.set_marker(true);
    assert!(packet.set_payload(&payload));
    packet
}

impl Tester {
    /// Creates the Transport 't' and connects it. There is also a DirectTransport called 'direct'.
    pub(super) fn with_remote(kind: RemoteKind, base: rtc::TransportOptions) -> (Self, Remote) {
        let mut tester = Self::new();

        tester.create_direct("direct");

        let base = Box::new(base);
        let remote = match kind {
            RemoteKind::WebRtc(protocol) => tester.connect_web_rtc("t", protocol, base),
            RemoteKind::Plain { rtcp_mux } => tester.connect_plain_with_srtp(rtcp_mux, base),
            RemoteKind::Pipe => tester.connect_pipe_with_srtp(base),
        };

        tester.take_sent();

        (tester, remote)
    }

    pub(super) fn create_direct(&mut self, id: &str) {
        self.ok(
            "router",
            Request::RouterCreateDirectTransport(Box::new(
                rtc::RouterCreateDirectTransportRequest {
                    transport_id: id.to_owned(),
                    options: Box::new(rtc::DirectTransportOptions {
                        base: Box::new(rtc::TransportOptions {
                            direct: true,
                            max_send_message_size: 262_144,
                            max_receive_message_size: 262_144,
                            ..Default::default()
                        }),
                    }),
                },
            )),
        );
    }

    pub(super) fn connect_web_rtc(
        &mut self,
        id: &str,
        protocol: Protocol,
        base: Box<rtc::TransportOptions>,
    ) -> Remote {
        let options = rtc::WebRtcTransportOptions {
            base,
            ..options(individual(vec![listen_info(protocol)]))
        };
        let dump = self.try_web_rtc(id, options).unwrap();
        let mut client = Client::new(&dump, protocol);

        self.connect_client(id, &mut client);

        Remote::WebRtc(Box::new(client))
    }

    fn connect_plain_with_srtp(
        &mut self,
        rtcp_mux: bool,
        base: Box<rtc::TransportOptions>,
    ) -> Remote {
        let crypto_suite = SrtpCryptoSuite::AesCm128HmacSha180;
        let key = [7; 30];
        let response = self.data(
            "router",
            Request::RouterCreatePlainTransport(Box::new(rtc::RouterCreatePlainTransportRequest {
                transport_id: "t".to_owned(),
                options: Box::new(rtc::PlainTransportOptions {
                    base,
                    listen_info: Box::new(listen_info(Protocol::Udp)),
                    rtcp_listen_info: (!rtcp_mux).then(|| Box::new(listen_info(Protocol::Udp))),
                    enable_srtp: true,
                    srtp_crypto_suite: Some(crypto_suite),
                    ..Default::default()
                }),
            })),
        );
        let ResponseData::PlainTransportDump(dump) = response else {
            panic!("not a dump: {response:?}");
        };
        let connect = |port| {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();

            socket.connect(("127.0.0.1", port)).unwrap();
            to_non_blocking(socket)
        };
        let socket = connect(dump.tuple.local_port());
        let rtcp_socket = dump.rtcp_tuple.map(|tuple| connect(tuple.local_port()));
        let port = |socket: &mio::net::UdpSocket| socket.local_addr().unwrap().port();

        self.ok(
            "t",
            Request::PlainTransportConnect(Box::new(rtc::PlainTransportConnectRequest {
                ip: Some("127.0.0.1".to_owned()),
                port: Some(port(&socket)),
                rtcp_port: rtcp_socket.as_ref().map(port),
                srtp_parameters: Some(Box::new(SrtpParameters {
                    crypto_suite,
                    key_base64: Base64::encode_string(&key),
                })),
            })),
        );

        let their_key = Base64::decode_vec(&dump.srtp_parameters.unwrap().key_base64).unwrap();

        Remote::Plain {
            socket,
            rtcp_socket,
            srtp: Box::new(SrtpPeer::new(crypto_suite, &key, &their_key)),
            marks: Vec::new(),
        }
    }

    fn connect_pipe_with_srtp(&mut self, base: Box<rtc::TransportOptions>) -> Remote {
        let key = [7; 44];
        let response = self.data(
            "router",
            Request::RouterCreatePipeTransport(Box::new(rtc::RouterCreatePipeTransportRequest {
                transport_id: "t".to_owned(),
                options: Box::new(rtc::PipeTransportOptions {
                    base,
                    listen_info: Box::new(listen_info(Protocol::Udp)),
                    enable_rtx: true,
                    enable_srtp: true,
                }),
            })),
        );
        let ResponseData::PipeTransportDump(dump) = response else {
            panic!("not a dump: {response:?}");
        };
        let parameters = dump.srtp_parameters.unwrap();
        // The only one that these Transports use.
        let crypto_suite = SrtpCryptoSuite::AeadAes256Gcm;

        assert_eq!(parameters.crypto_suite, crypto_suite.into());

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();

        socket
            .connect(("127.0.0.1", dump.tuple.local_port()))
            .unwrap();

        let socket = to_non_blocking(socket);

        self.ok(
            "t",
            Request::PipeTransportConnect(Box::new(rtc::PipeTransportConnectRequest {
                ip: "127.0.0.1".to_owned(),
                port: Some(socket.local_addr().unwrap().port()),
                srtp_parameters: Some(Box::new(SrtpParameters {
                    crypto_suite,
                    key_base64: Base64::encode_string(&key),
                })),
            })),
        );

        let their_key = Base64::decode_vec(&parameters.key_base64).unwrap();

        Remote::Plain {
            socket,
            rtcp_socket: None,
            srtp: Box::new(SrtpPeer::new(crypto_suite, &key, &their_key)),
            marks: Vec::new(),
        }
    }

    /// Creates a Producer whose id is that of its Transport preceded by 'p'.
    pub(super) fn produce(&mut self, transport: &str, bwe_feedback: &str) {
        self.ok(
            transport,
            Request::TransportProduce(Box::new(rtc::TransportProduceRequest {
                producer_id: format!("p{transport}"),
                kind: MediaKind::Video,
                rtp_parameters: rtp_parameters(PRODUCER_SSRC, bwe_feedback),
                rtp_mapping: Box::new(rtc::ProducerRtpMapping {
                    codecs: vec![
                        rtc::ProducerRtpCodecMapping {
                            payload_type: PAYLOAD_TYPE,
                            mapped_payload_type: PAYLOAD_TYPE,
                        },
                        rtc::ProducerRtpCodecMapping {
                            payload_type: PAYLOAD_TYPE + 1,
                            mapped_payload_type: PAYLOAD_TYPE + 1,
                        },
                    ],
                    encodings: vec![rtc::ProducerRtpEncodingMapping {
                        ssrc: Some(PRODUCER_SSRC),
                        mapped_ssrc: MAPPED_SSRC,
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            })),
        );
    }

    /// Creates a Consumer whose id is that of its Transport preceded by 'c'.
    pub(super) fn consume(
        &mut self,
        transport: &str,
        producer: &str,
        type_: RtpParametersType,
        bwe_feedback: &str,
    ) {
        self.ok(
            transport,
            Request::TransportConsume(Box::new(rtc::TransportConsumeRequest {
                consumer_id: format!("c{transport}"),
                producer_id: producer.to_owned(),
                kind: MediaKind::Video,
                rtp_parameters: rtp_parameters(CONSUMER_SSRC, bwe_feedback),
                type_,
                consumable_rtp_encodings: vec![RtpEncodingParameters {
                    ssrc: Some(MAPPED_SSRC),
                    ..Default::default()
                }],
                ..Default::default()
            })),
        );
    }

    /// Gives a packet to the Producer of the DirectTransport.
    pub(super) fn send_through_direct(&mut self, packet: &Packet) {
        self.notify(
            "pdirect",
            Notification::ProducerSend(Box::new(rtc::ProducerSendNotification {
                data: packet.data().to_vec(),
            })),
        );
    }

    /// RTCP packets sent through the DirectTransport since the last call.
    fn take_direct_rtcp(&mut self) -> Vec<rtcp::Packet> {
        self.take_notifications("direct")
            .into_iter()
            .flat_map(|body| match body {
                Notification::DirectTransportRtcp(body) => {
                    rtcp::CompoundPacket::parse(&body.data).unwrap().packets
                }
                body => panic!("unexpected notification: {body:?}"),
            })
            .collect()
    }

    pub(super) fn transport_base_dump(&mut self, id: &str) -> types::TransportBaseDump {
        match self.data(id, Request::TransportDump(Box::default())) {
            ResponseData::WebRtcTransportDump(dump) => dump.base,
            ResponseData::PlainTransportDump(dump) => dump.base,
            ResponseData::PipeTransportDump(dump) => dump.base,
            ResponseData::DirectTransportDump(dump) => *dump,
            other => panic!("not a dump: {other:?}"),
        }
    }
}

const REMOTES: [RemoteKind; 5] = [
    RemoteKind::WebRtc(Protocol::Udp),
    RemoteKind::WebRtc(Protocol::Tcp),
    RemoteKind::Plain { rtcp_mux: true },
    RemoteKind::Plain { rtcp_mux: false },
    RemoteKind::Pipe,
];

fn without_bwe() -> rtc::TransportOptions {
    rtc::TransportOptions {
        enable_bwe: false,
        ..Default::default()
    }
}

#[test]
fn sent_media_and_its_feedback() {
    for kind in REMOTES {
        let (mut tester, mut remote) = Tester::with_remote(kind, without_bwe());
        let type_ = match kind {
            RemoteKind::Pipe => RtpParametersType::Pipe,
            _ => RtpParametersType::Simple,
        };

        tester.produce("direct", "goog-remb");
        tester.consume("t", "pdirect", type_, "goog-remb");

        let sent: Vec<_> = (1..=3).map(|seq| key_frame(seq, 100)).collect();

        for packet in &sent {
            tester.send_through_direct(packet);
        }

        tester.run_until(|_| {
            remote.process();
            (remote.srtp().rtp.len() == 3).then_some(())
        });

        let received = std::mem::take(&mut remote.srtp().rtp);

        for (index, (packet, sent)) in received.iter().zip(&sent).enumerate() {
            assert_eq!(packet.ssrc(), CONSUMER_SSRC, "{kind:?}");
            assert_eq!(packet.payload_type(), PAYLOAD_TYPE);
            assert_eq!(packet.payload(), sent.payload());
            assert_eq!(
                packet.sequence_number(),
                received[0].sequence_number().wrapping_add(index as u16)
            );
        }

        // Lost packets are sent again.
        tester.take_sent();
        remote.send_rtcp(Nack {
            sender_ssrc: 1,
            media_ssrc: CONSUMER_SSRC,
            items: vec![NackItem {
                packet_id: received[1].sequence_number(),
                lost_packet_bitmask: 0,
            }],
        });
        tester.run_until(|_| {
            remote.process();
            (!remote.srtp().rtp.is_empty()).then_some(())
        });

        let rtx = remote.srtp().rtp.remove(0);

        assert_eq!(rtx.ssrc(), CONSUMER_RTX_SSRC);
        assert_eq!(
            rtx.payload(),
            [
                &received[1].sequence_number().to_be_bytes(),
                sent[1].payload()
            ]
            .concat()
        );

        // Key frames are asked to whoever sends the media.
        for (request, is_pli) in [
            (
                rtcp::Packet::from(Pli {
                    sender_ssrc: 1,
                    media_ssrc: CONSUMER_SSRC,
                }),
                true,
            ),
            (
                rtcp::Packet::from(Fir {
                    sender_ssrc: 1,
                    media_ssrc: 0,
                    items: vec![FirItem {
                        ssrc: CONSUMER_SSRC,
                        sequence_number: 1,
                    }],
                }),
                false,
            ),
        ] {
            tester.take_sent();
            remote.send_rtcp(request);

            let sent = tester.run_until(|this| {
                let packets = this.take_direct_rtcp();

                (!packets.is_empty()).then_some(packets)
            });

            // It is what the Producer supports, no matter what was received.
            assert!(
                matches!(&sent[..], [rtcp::Packet::Pli(pli)] if pli.media_ssrc == PRODUCER_SSRC),
                "{is_pli}: {sent:?}"
            );
            // So that the next one is also asked.
            tester.send_through_direct(&key_frame(4 + u16::from(is_pli), 100));
        }

        // A closed Consumer does not send anything else.
        let trailer_len = remote.srtp().send.rtp_trailer_len() as u64;
        let stats = tester.transport_stats("t");

        assert_eq!(
            stats.rtp_bytes_sent,
            5 * (received[0].len() as u64 + trailer_len)
        );
        assert_eq!(
            stats.retransmitted_rtp_bytes_sent,
            rtx.len() as u64 + trailer_len
        );

        let entry = |ssrc| types::DumpEntry {
            key: ssrc,
            value: "ct".to_owned(),
        };
        let dump = tester.transport_base_dump("t");

        assert_eq!(dump.consumer_ids, ["ct"]);
        assert_eq!(dump.map_ssrc_consumer_id, [entry(CONSUMER_SSRC)]);
        assert_eq!(dump.map_rtx_ssrc_consumer_id, [entry(CONSUMER_RTX_SSRC)]);

        let close = || {
            Request::TransportCloseConsumer(Box::new(rtc::TransportCloseConsumerRequest {
                consumer_id: "ct".to_owned(),
            }))
        };

        tester.ok("t", close());
        assert_error(
            tester.request("t", close()),
            ErrorKind::NotFound,
            "Consumer not found [method:transport.closeConsumer]",
        );

        let dump = tester.transport_base_dump("t");

        assert_eq!(dump.consumer_ids, [""; 0]);
        assert_eq!(dump.map_ssrc_consumer_id, []);
        assert_eq!(dump.map_rtx_ssrc_consumer_id, []);
        tester.send_through_direct(&key_frame(7, 100));
        assert_eq!(
            tester.transport_stats("t").rtp_bytes_sent,
            stats.rtp_bytes_sent
        );
    }
}

#[test]
fn received_media() {
    for kind in REMOTES {
        let (mut tester, mut remote) = Tester::with_remote(kind, without_bwe());

        tester.produce("t", "goog-remb");
        tester.consume("direct", "pt", RtpParametersType::Simple, "goog-remb");

        for seq in 1..=3 {
            remote.send_rtp(&key_frame(seq, 100));
        }

        let mut received = Vec::new();

        tester.run_until(|this| {
            received.extend(this.take_notifications("cdirect"));

            // NOTE: There are also scores. All packets must have arrived for the stats below.
            let num_packets = received
                .iter()
                .filter(|body| matches!(body, Notification::ConsumerRtp(_)))
                .count();

            (num_packets == 3).then_some(())
        });

        for (body, seq) in received.iter().zip(1..) {
            let Notification::ConsumerRtp(body) = body else {
                // The score is told as soon as it is known.
                assert!(matches!(body, Notification::ConsumerScore(_)), "{body:?}");

                continue;
            };
            let packet = Packet::parse(body.data.clone()).unwrap();

            assert_eq!(packet.ssrc(), CONSUMER_SSRC);
            assert_eq!(packet.payload_len(), 100);
            assert!(packet.payload()[4] <= seq);
        }

        // What cannot be used does not break what follows.
        let stats = tester.transport_stats("t");
        let mut tampered_rtp = remote.srtp().protect_rtp(key_frame(4, 100).data());
        let mut tampered_rtcp = remote.srtp().protect_rtcp(&[0x80, 201, 0, 1, 0, 0, 0, 1]);
        let too_long = vec![0; 2048];
        // It has more padding than payload.
        let wrong_rtp = remote
            .srtp()
            .protect_rtp(&[&[0xA0, 100, 0, 9][..], &[0; 8], &[255; 4]].concat());
        // Its length is wrong.
        let wrong_rtcp = remote.srtp().protect_rtcp(&[0x80, 201, 0, 9, 0, 0, 0, 1]);
        let unknown_ssrc = {
            let mut packet = key_frame(1, 10);

            packet.set_ssrc(99);
            packet.set_payload_type(99);
            remote.srtp().protect_rtp(packet.data())
        };

        *tampered_rtp.last_mut().unwrap() ^= 1;
        tampered_rtcp[6] ^= 1;

        let packets = [
            (
                tampered_rtp,
                "DecryptSrtp() failed [ssrc:1000, payloadType:100, seq:4]",
            ),
            (tampered_rtcp, "DecryptSrtcp() | failed"),
            (
                [&[0x80, 100][..], &too_long].concat(),
                "ignoring RTP packet exceeding maximum size",
            ),
            (
                [&[0x80, 201][..], &too_long].concat(),
                "ignoring RTCP packet exceeding maximum size",
            ),
            (wrong_rtp, "received data is not a valid RTP packet"),
            // Its header extension does not fit.
            (
                [&[0x90, 100, 0, 9][..], &[0; 8]].concat(),
                "DecryptSrtp() failed due to an invalid RTP packet",
            ),
            (
                wrong_rtcp,
                "received data is not a valid RTCP compound or single packet",
            ),
            (
                unknown_ssrc,
                "no suitable Producer for received RTP packet [ssrc:99, payloadType:99]",
            ),
        ];
        let num_packets = packets.len() as u64;

        for (packet, log) in packets {
            remote.send(&packet);
            tester.run_until_logged(log);
        }

        let new_stats = tester.transport_stats("t");

        assert_eq!(
            new_stats.packets_received,
            stats.packets_received + num_packets
        );
        assert_eq!(new_stats.rtp_bytes_received, stats.rtp_bytes_received);
        tester.take_sent();
        remote.send_rtp(&key_frame(4, 100));
        tester.run_until(|this| this.has_sent(|body| matches!(body, Notification::ConsumerRtp(_))));

        // The stream can start again from anywhere once closed.
        tester.ok(
            "t",
            Request::TransportCloseProducer(Box::new(rtc::TransportCloseProducerRequest {
                producer_id: "pt".to_owned(),
            })),
        );
        assert!(tester
            .take_notifications("cdirect")
            .iter()
            .any(|body| matches!(body, Notification::ConsumerProducerClose(_))));
        assert_eq!(tester.transport_base_dump("t").producer_ids, [""; 0]);
    }
}

#[test]
fn periodic_reports() {
    let (mut tester, mut remote) =
        Tester::with_remote(RemoteKind::WebRtc(Protocol::Udp), without_bwe());

    tester.produce("direct", "goog-remb");
    tester.consume("t", "pdirect", RtpParametersType::Simple, "goog-remb");
    tester.send_through_direct(&key_frame(1, 100));

    let reference_time = |ssrc| rtcp::Xr {
        ssrc,
        reports: vec![ExtendedReport::ReceiverReferenceTime(Ntp {
            seconds: 0x1234_5678,
            fractions: 0x9ABC_DEF0,
        })],
    };

    remote.send_rtcp(reference_time(55));
    remote.send_rtcp(reference_time(56));
    // It leaves, so there is no need to answer it.
    remote.send_rtcp(rtcp::Bye {
        ssrcs: vec![56],
        reason: None,
    });

    let report = tester.run_until(|_| {
        remote.process();
        remote.srtp().rtcp.iter().find_map(|packet| match packet {
            rtcp::Packet::SenderReport(report) => Some(report.clone()),
            _ => None,
        })
    });

    assert_eq!((report.ssrc, report.packet_count), (CONSUMER_SSRC, 1));

    let answers: Vec<_> = remote
        .srtp()
        .rtcp
        .iter()
        .filter_map(|packet| match packet {
            rtcp::Packet::Xr(xr) => Some(&xr.reports),
            _ => None,
        })
        .flatten()
        .filter_map(|report| match report {
            ExtendedReport::Dlrr(sub_blocks) => Some(sub_blocks),
            _ => None,
        })
        .flatten()
        .map(|sub_block| (sub_block.ssrc, sub_block.last_receiver_report))
        .collect();

    assert_eq!(answers, [(55, 0x5678_9ABC)]);

    // The round trip time is known once it answers. Being it a compound packet with several reports.
    assert_eq!(tester.transport_stats("t").round_trip_time, None);

    let block = |ssrc| rtcp::ReportBlock {
        ssrc,
        fraction_lost: 0,
        total_lost: 0,
        extended_highest_seq: 0,
        jitter: 0,
        last_sender_report: report.ntp.to_compact(),
        delay_since_last_sender_report: 0,
    };

    remote.send_rtcp(rtcp::ReceiverReport {
        ssrc: 1,
        report_blocks: vec![block(99), block(CONSUMER_RTX_SSRC), block(CONSUMER_SSRC)],
    });

    let round_trip_time = tester.run_until(|this| this.transport_stats("t").round_trip_time);

    assert!((0.001..2.0).contains(&round_trip_time), "{round_trip_time}");
    assert!(tester.has_logged("no Consumer found for received report block [ssrc:99]"));
}

#[test]
fn rtcp_through_a_direct_transport() {
    let (mut tester, mut remote) =
        Tester::with_remote(RemoteKind::Plain { rtcp_mux: true }, without_bwe());

    tester.produce("t", "goog-remb");
    tester.consume("direct", "pt", RtpParametersType::Simple, "goog-remb");
    remote.send_rtp(&key_frame(1, 100));
    tester.run_until(|this| this.has_sent(|body| matches!(body, Notification::ConsumerRtp(_))));

    let send_rtcp = |data: Vec<u8>| {
        Notification::TransportSendRtcp(Box::new(rtc::TransportSendRtcpNotification { data }))
    };
    let pli = [
        &[0x81, 206, 0, 2, 0, 0, 0, 1][..],
        &CONSUMER_SSRC.to_be_bytes(),
    ]
    .concat();
    let stats = tester.transport_stats("direct");

    for (id, data, log) in [
        ("t", pli.clone(), "unknown event"),
        (
            "direct",
            [&pli[..], &[0; 2048]].concat(),
            "ignoring RTCP packet exceeding maximum size",
        ),
        (
            "direct",
            vec![1, 2, 3],
            "received data is not a valid RTCP compound or single packet",
        ),
    ] {
        tester.logs.clear();
        tester.notify(id, send_rtcp(data));
        assert!(tester.has_logged(log), "{log}: {:?}", tester.logs);
    }

    assert_eq!(
        tester.transport_stats("direct").packets_received,
        stats.packets_received
    );
    remote.process();
    remote.srtp().rtcp.clear();
    tester.notify("direct", send_rtcp(pli));
    assert_eq!(
        tester.transport_stats("direct").packets_received,
        stats.packets_received + 1
    );
    tester.run_until(|_| {
        remote.process();
        remote
            .srtp()
            .rtcp
            .iter()
            .any(|packet| {
                matches!(packet, rtcp::Packet::Pli(pli) if pli.media_ssrc == PRODUCER_SSRC)
            })
            .then_some(())
    });
}
