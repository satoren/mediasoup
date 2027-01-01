//! Browser that receives the video of every sender.

use super::sender::FrameInfo;
use super::*;
use crate::rtc::bwe::transport_wide_cc_feedback_generator::TransportWideCcFeedbackGenerator;
use crate::rtc::nack_generator::{NackGenerator, NackGeneratorEvent};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::UdpSocket;

pub(super) const TIMER_INTERVAL_US: i64 = 10 * MS;
/// Those of libwebrtc, which requests a key frame if nothing is decoded for this time.
const MAX_WAIT_FOR_KEY_FRAME_US: i64 = 200 * MS;
const MAX_WAIT_FOR_FRAME_US: i64 = 3000 * MS;
/// Frames that are so late are not waited for.
const MAX_PENDING_FRAMES: u32 = 100;
const SSRC_INTERVAL: u32 = 10;

/// A frame that was shown.
#[derive(Debug, Clone, Copy)]
pub(super) struct Shown {
    pub(super) at_us: i64,
    pub(super) layer: u8,
    /// Since it was captured.
    pub(super) delay_us: i64,
}

pub(super) struct Video {
    ssrc: u32,
    nack_generator: NackGenerator,
    first_timestamp: Option<u32>,
    /// Packets received of each frame, by RTP timestamp since the first one. Frames of different layers
    /// may have the same number when the layer changes, but not the same timestamp.
    frames: BTreeMap<i32, (FrameInfo, HashSet<u8>)>,
    /// Number and layer of the decoded ones.
    decoded: BTreeSet<(u32, u8)>,
    last_decoded: Option<i32>,
    last_decoded_at_us: i64,
    last_key_frame_request_us: i64,
    last_key_frame_packet_us: Option<i64>,
    highest_seq: Option<i64>,
    num_received: i64,
    first_seq: i64,
    pub(super) shown: Vec<Shown>,
}

pub(super) struct Viewer {
    pub(super) id: String,
    socket: UdpSocket,
    wide_cc: TransportWideCcFeedbackGenerator,
    pub(super) videos: Vec<Video>,
    rtcp: Vec<rtcp::Packet>,
    next_report_us: i64,
}

impl Viewer {
    pub(super) fn new(
        index: ViewerId,
        tester: &mut Tester,
        senders: &[Sender],
        scenario: &Scenario,
    ) -> Self {
        let id = format!("viewer{index}");
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut request = plain_transport_request(TransportOptions::default());

        socket.set_nonblocking(true).unwrap();
        request.transport_id.clone_from(&id);
        tester
            .request(
                "router",
                Body::RouterCreatePlainTransport(Box::new(request)),
            )
            .unwrap();
        tester
            .request(
                &id,
                Body::PlainTransportConnect(PlainTransportConnectRequest {
                    ip: Some("127.0.0.1".to_owned()),
                    port: Some(socket.local_addr().unwrap().port()),
                    ..Default::default()
                }),
            )
            .unwrap();

        let num_layers = scenario.source.bitrates().len();
        let temporal_layers = if scenario.temporal_layers { 3 } else { 1 };
        let videos = senders
            .iter()
            .enumerate()
            .map(|(video, sender)| {
                let ssrc = CONSUMER_SSRC + video as u32 * SSRC_INTERVAL;
                let mut request = consume_request("video/VP8", num_layers);

                request.consumer_id = format!("consumer{index}-{video}");
                request.producer_id = sender.id();
                request.consumable_rtp_encodings = sender.consumable_encodings();
                request.rtp_parameters.mid = Some(video.to_string());
                request.rtp_parameters.encodings[0] = RtpEncodingParameters {
                    scalability_mode: Some(format!("L{num_layers}T{temporal_layers}")),
                    ..encoding(ssrc)
                };
                request.rtp_parameters.codecs[0]
                    .rtcp_feedback
                    .push(RtcpFeedback {
                        r#type: "transport-cc".to_owned(),
                        parameter: None,
                    });
                tester
                    .request(&id, Body::TransportConsume(Box::new(request)))
                    .unwrap();

                Video {
                    ssrc,
                    nack_generator: NackGenerator::new(0),
                    first_timestamp: None,
                    frames: BTreeMap::new(),
                    decoded: BTreeSet::new(),
                    last_decoded: None,
                    last_decoded_at_us: tester.now_us,
                    last_key_frame_request_us: tester.now_us,
                    last_key_frame_packet_us: None,
                    highest_seq: None,
                    num_received: 0,
                    first_seq: 0,
                    shown: Vec::new(),
                }
            })
            .collect();

        Self {
            id,
            socket,
            wide_cc: TransportWideCcFeedbackGenerator::new(1200, 1),
            videos,
            rtcp: Vec::new(),
            next_report_us: tester.now_us,
        }
    }

    /// Next packet that the Router sent, which did not go through the link yet.
    pub(super) fn sent_by_router(&self) -> Option<Vec<u8>> {
        let mut buffer = [0; 1500];
        let len = self.socket.recv(&mut buffer).ok()?;

        Some(buffer[..len].to_vec())
    }

    pub(super) fn take_rtcp(&mut self) -> Vec<rtcp::Packet> {
        std::mem::take(&mut self.rtcp)
    }

    pub(super) fn receive(&mut self, data: Vec<u8>, now_us: i64, elapsed_us: i64) {
        if !Packet::is_rtp(&data) {
            return;
        }

        let mut packet = Packet::parse(data).unwrap();

        if let Some(wide_seq) = packet.extension(mapped_extension_id::TRANSPORT_WIDE_CC_01) {
            let wide_seq = u16::from_be_bytes(wide_seq.try_into().unwrap());

            self.wide_cc
                .receive_packet(wide_seq, packet.ssrc(), packet.len(), now_us, now_us);
        }

        // Otherwise it is a probe.
        let Some(video) = self
            .videos
            .iter_mut()
            .find(|video| packet.ssrc() / SSRC_INTERVAL == video.ssrc / SSRC_INTERVAL)
        else {
            return;
        };
        let is_rtx = packet.ssrc() != video.ssrc;

        if is_rtx && !packet.rtx_decode(MAPPED_PAYLOAD_TYPE, video.ssrc) {
            return;
        }

        video.receive(&packet, is_rtx, now_us, elapsed_us);
        self.request_lost_packets(now_us);
    }

    pub(super) fn handle_timeout(&mut self, now_us: i64) {
        self.rtcp.extend(
            self.wide_cc
                .handle_timeout(now_us)
                .into_iter()
                .map(Into::into),
        );

        for video in &mut self.videos {
            if video
                .nack_generator
                .next_timeout()
                .is_some_and(|at_us| at_us <= now_us)
            {
                video.nack_generator.handle_timeout(now_us);
            }

            let max_wait_us = if video.last_decoded.is_none() {
                MAX_WAIT_FOR_KEY_FRAME_US
            } else {
                MAX_WAIT_FOR_FRAME_US
            };

            let is_receiving_key_frame = video
                .last_key_frame_packet_us
                .is_some_and(|last_us| now_us - last_us < MAX_WAIT_FOR_KEY_FRAME_US);

            if now_us
                - video
                    .last_decoded_at_us
                    .max(video.last_key_frame_request_us)
                > max_wait_us
                && !is_receiving_key_frame
            {
                video.last_key_frame_request_us = now_us;
                self.rtcp.push(pli(video.ssrc));
            }
        }

        self.request_lost_packets(now_us);

        if now_us >= self.next_report_us {
            self.next_report_us = now_us + 1000 * MS;
            self.rtcp.push(
                rtcp::ReceiverReport {
                    ssrc: 1,
                    report_blocks: self.videos.iter().filter_map(Video::report_block).collect(),
                }
                .into(),
            );
        }
    }

    fn request_lost_packets(&mut self, now_us: i64) {
        for video in &mut self.videos {
            while let Some(event) = video.nack_generator.poll_event() {
                match event {
                    NackGeneratorEvent::NackRequired(seqs) => self.rtcp.extend(
                        rtcp::Nack::from_sequence_numbers(1, video.ssrc, &seqs, 1200)
                            .into_iter()
                            .map(Into::into),
                    ),
                    NackGeneratorEvent::KeyFrameRequired => {
                        video.last_key_frame_request_us = now_us;
                        self.rtcp.push(pli(video.ssrc));
                    }
                }
            }
        }
    }
}

impl Video {
    fn receive(&mut self, packet: &Packet, is_rtx: bool, now_us: i64, elapsed_us: i64) {
        let info = FrameInfo::parse(packet.payload());
        let seq = packet.sequence_number();

        if info.is_key_frame {
            self.last_key_frame_packet_us = Some(now_us);
        }

        self.nack_generator.receive_packet(
            seq,
            info.is_key_frame && info.packet_index == 0,
            is_rtx,
            now_us,
        );

        if !is_rtx {
            let seq = match self.highest_seq {
                Some(highest) => highest + i64::from(seq.wrapping_sub(highest as u16) as i16),
                None => {
                    self.first_seq = seq.into();
                    seq.into()
                }
            };

            self.num_received += 1;
            self.highest_seq = self.highest_seq.max(Some(seq));
        }

        let first_timestamp = *self.first_timestamp.get_or_insert(packet.timestamp());
        let timestamp = packet.timestamp().wrapping_sub(first_timestamp) as i32;

        // Late ones are useless.
        if self.last_decoded.is_some_and(|last| timestamp <= last) {
            return;
        }

        self.frames
            .entry(timestamp)
            .or_insert_with(|| (info, HashSet::new()))
            .1
            .insert(info.packet_index);
        self.decode(now_us, elapsed_us);
    }

    fn decode(&mut self, now_us: i64, elapsed_us: i64) {
        while let Some((timestamp, info)) = self
            .frames
            .iter()
            .find(|(_, (info, packets))| {
                packets.len() == usize::from(info.num_packets)
                    && (info.is_key_frame || self.decoded.contains(&(info.reference, info.layer)))
            })
            .map(|(timestamp, (info, _))| (*timestamp, *info))
        {
            let captured_us = i64::from(info.number) * sender::FRAME_INTERVAL_US;

            self.decoded.insert((info.number, info.layer));
            self.decoded
                .retain(|(number, _)| number + MAX_PENDING_FRAMES > info.number);
            self.last_decoded = Some(timestamp);
            self.last_decoded_at_us = now_us;
            self.frames = self.frames.split_off(&(timestamp + 1));
            self.shown.push(Shown {
                at_us: now_us,
                layer: info.layer,
                delay_us: elapsed_us - captured_us,
            });
        }
    }

    fn report_block(&self) -> Option<rtcp::ReportBlock> {
        let highest_seq = self.highest_seq?;

        Some(rtcp::ReportBlock {
            ssrc: self.ssrc,
            fraction_lost: 0,
            total_lost: (highest_seq - self.first_seq + 1 - self.num_received) as i32,
            extended_highest_seq: highest_seq as u32,
            jitter: 0,
            last_sender_report: 0,
            delay_since_last_sender_report: 0,
        })
    }
}

fn pli(media_ssrc: u32) -> rtcp::Packet {
    rtcp::Pli {
        sender_ssrc: 1,
        media_ssrc,
    }
    .into()
}
