//! Browser that sends VP8.

use super::scenario::Source;
use super::*;
use crate::rtc::rtp::codecs::test_utils::Random;

pub(super) const FRAME_INTERVAL_US: i64 = 50 * MS;
/// Time that packets take between a sender and the Router.
pub(super) const DELAY_US: i64 = 20 * MS;
/// Requests are ignored by libwebrtc for this time after one of them.
const MIN_KEY_FRAME_INTERVAL_US: i64 = 300 * MS;
const MAX_PAYLOAD_LEN: usize = 1150;
/// Time between packets of the same frame.
const PACKET_INTERVAL_US: i64 = 300;
const DESCRIPTOR_LEN: usize = 7;

/// What viewers need to know of a frame, which is at the end of each of its packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FrameInfo {
    pub(super) layer: u8,
    pub(super) is_key_frame: bool,
    /// By capture, so it is the same one in all the layers.
    pub(super) number: u32,
    /// Number of the frame that it needs, unless it is a key frame.
    pub(super) reference: u32,
    pub(super) packet_index: u8,
    pub(super) num_packets: u8,
}

impl FrameInfo {
    pub(super) const LEN: usize = 12;

    fn to_bytes(self) -> [u8; Self::LEN] {
        let mut bytes = [0; Self::LEN];

        bytes[0] = self.layer;
        bytes[1] = self.is_key_frame.into();
        bytes[2..6].copy_from_slice(&self.number.to_be_bytes());
        bytes[6..10].copy_from_slice(&self.reference.to_be_bytes());
        bytes[10] = self.packet_index;
        bytes[11] = self.num_packets;
        bytes
    }

    pub(super) fn parse(payload: &[u8]) -> Self {
        let bytes = payload.last_chunk::<{ Self::LEN }>().unwrap();

        Self {
            layer: bytes[0],
            is_key_frame: bytes[1] != 0,
            number: u32::from_be_bytes(bytes[2..6].try_into().unwrap()),
            reference: u32::from_be_bytes(bytes[6..10].try_into().unwrap()),
            packet_index: bytes[10],
            num_packets: bytes[11],
        }
    }
}

struct Layer {
    seq: u16,
    /// Bytes sent in excess, mostly because of key frames, that the next frames compensate.
    debt: f64,
}

pub(super) struct Sender {
    index: usize,
    source: Source,
    temporal_layers: bool,
    random: Random,
    layers: Vec<Layer>,
    next_frame: u32,
    /// Number of the last key frame.
    last_key_frame: u32,
    tl0_picture_index: u8,
    key_frame_requested: bool,
    last_key_frame_request_us: Option<i64>,
    pub(super) num_key_frames: usize,
}

impl Sender {
    pub(super) fn new(index: usize, scenario: &Scenario) -> Self {
        Self {
            index,
            source: scenario.source,
            temporal_layers: scenario.temporal_layers,
            random: Random(scenario.seed * 1000 + index as u64 + 1),
            layers: scenario
                .source
                .bitrates()
                .iter()
                .map(|_| Layer { seq: 0, debt: 0.0 })
                .collect(),
            next_frame: 0,
            last_key_frame: 0,
            tl0_picture_index: 0,
            key_frame_requested: true,
            last_key_frame_request_us: None,
            num_key_frames: 0,
        }
    }

    pub(super) fn id(&self) -> String {
        format!("producer{}", self.index)
    }

    fn ssrc(&self, layer: usize) -> u32 {
        100_000 + self.index as u32 * 1000 + layer as u32 * 10
    }

    fn mapped_ssrc(&self, layer: usize) -> u32 {
        200_000 + self.ssrc(layer)
    }

    fn encoding(&self, ssrc: u32) -> RtpEncodingParameters {
        let scalability_mode = if self.temporal_layers { "L1T3" } else { "L1T1" };

        RtpEncodingParameters {
            scalability_mode: Some(scalability_mode.to_owned()),
            ..encoding(ssrc)
        }
    }

    pub(super) fn produce_request(&self) -> TransportProduceRequest {
        let encodings = (0..self.layers.len())
            .map(|layer| self.encoding(self.ssrc(layer)))
            .collect();
        let mut request = produce_request("video/VP8", encodings);

        request.producer_id = self.id();
        request.rtp_parameters.mid = Some(format!("mid{}", self.index));

        for (layer, encoding) in request.rtp_mapping.encodings.iter_mut().enumerate() {
            encoding.mapped_ssrc = self.mapped_ssrc(layer);
        }

        request
    }

    pub(super) fn consumable_encodings(&self) -> Vec<RtpEncodingParameters> {
        (0..self.layers.len())
            .map(|layer| self.encoding(self.mapped_ssrc(layer)))
            .collect()
    }

    /// As libwebrtc does, a request for any stream gets a key frame of all of them.
    pub(super) fn request_key_frame(&mut self, ssrc: u32, now_us: i64) {
        let is_early = self
            .last_key_frame_request_us
            .is_some_and(|last_us| now_us - last_us < MIN_KEY_FRAME_INTERVAL_US);

        if !is_early && (0..self.layers.len()).any(|layer| self.ssrc(layer) == ssrc) {
            self.last_key_frame_request_us = Some(now_us);
            self.key_frame_requested = true;
        }
    }

    pub(super) fn reports(&self, elapsed_us: i64) -> Vec<rtcp::SenderReport> {
        (0..self.layers.len())
            .map(|layer| {
                sender_report(
                    self.ssrc(layer),
                    10_000_000 + elapsed_us / MS,
                    timestamp(elapsed_us),
                )
            })
            .collect()
    }

    /// Packets of a frame of every layer, along with the time that each one takes to reach the Router.
    pub(super) fn capture(&mut self, elapsed_us: i64) -> Vec<(i64, Vec<u8>)> {
        let number = self.next_frame;
        let is_key_frame = std::mem::take(&mut self.key_frame_requested);

        self.next_frame += 1;

        if is_key_frame {
            self.num_key_frames += 1;
            self.last_key_frame = number;
        }

        // L1T3: each group has frames of temporal layers 0, 2, 1 and 2.
        let (temporal_layer, distance, weight) = if !self.temporal_layers {
            (0, 1, 1.0)
        } else {
            match (number - self.last_key_frame) % 4 {
                0 => (0, 4, 1.6),
                2 => (1, 2, 0.8),
                _ => (2, 1, 0.8),
            }
        };

        if temporal_layer == 0 {
            self.tl0_picture_index = self.tl0_picture_index.wrapping_add(1);
        }

        let mut packets = Vec::new();
        let mut delay_us = DELAY_US;

        for (index, bitrate) in self.source.bitrates().iter().enumerate() {
            let average = *bitrate as f64 * FRAME_INTERVAL_US as f64 / 8_000_000.0;
            let noise = 0.7 + self.random.below(600) as f64 / 1000.0;
            let (ssrc, layer) = (self.ssrc(index), &mut self.layers[index]);
            let len = if is_key_frame {
                average * self.source.key_frame_factor()
            } else {
                (average * weight * noise - layer.debt * 0.2).max(average * 0.3)
            };

            layer.debt += len - average;

            let num_packets = (len as usize).div_ceil(MAX_PAYLOAD_LEN).max(1);

            for packet_index in 0..num_packets {
                let info = FrameInfo {
                    layer: index as u8,
                    is_key_frame,
                    number,
                    reference: number.saturating_sub(distance),
                    packet_index: packet_index as u8,
                    num_packets: num_packets as u8,
                };
                let len = (len as usize / num_packets).max(DESCRIPTOR_LEN + FrameInfo::LEN);
                let mut payload = vec![0; len];
                let picture_id = (number as u16 & 0x7FFF).to_be_bytes();

                payload[..DESCRIPTOR_LEN].copy_from_slice(&[
                    if packet_index == 0 { 0x90 } else { 0x80 },
                    0xE0,
                    0x80 | picture_id[0],
                    picture_id[1],
                    self.tl0_picture_index,
                    // Any frame only needs ones of lower temporal layers.
                    temporal_layer << 6 | 0x20,
                    u8::from(!is_key_frame),
                ]);
                payload[len - FrameInfo::LEN..].copy_from_slice(&info.to_bytes());
                layer.seq = layer.seq.wrapping_add(1);

                let mut packet = packet(ssrc, layer.seq, &payload);

                packet.set_timestamp(timestamp(elapsed_us));
                packet.set_marker(packet_index + 1 == num_packets);
                packets.push((delay_us, packet.data().to_vec()));
                delay_us += PACKET_INTERVAL_US;
            }
        }

        packets
    }
}

/// RTP timestamp, which is the same one in all the layers.
fn timestamp(elapsed_us: i64) -> u32 {
    (90_000 + elapsed_us * 9 / 100) as u32
}
