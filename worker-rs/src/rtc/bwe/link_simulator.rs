//! Simulation of a link with limited capacity, used by the tests.

use super::types::{ReceivedPacket, SentPacket};

const MTU: i64 = 1200;
const SEND_SIDE_OFFSET_US: i64 = 1_000_000;

/// Stream that sends frames at the given bitrate.
#[derive(Debug, Clone)]
struct Stream {
    fps: i64,
    bitrate: i64,
    next_frame_us: i64,
}

#[derive(Debug, Clone)]
pub(super) struct LinkSimulator {
    streams: Vec<Stream>,
    capacity: i64,
    previous_arrival_us: i64,
}

impl LinkSimulator {
    pub(super) fn new(capacity: i64, now_us: i64) -> Self {
        Self {
            streams: Vec::new(),
            capacity,
            previous_arrival_us: now_us,
        }
    }

    pub(super) fn add_stream(&mut self, fps: i64, bitrate: i64) {
        self.streams.push(Stream {
            fps,
            bitrate,
            next_frame_us: 0,
        });
    }

    pub(super) fn set_capacity(&mut self, capacity: i64) {
        self.capacity = capacity;
    }

    /// Distributes the bitrate among the streams, keeping their proportions.
    pub(super) fn set_bitrate(&mut self, bitrate: i64) {
        let total_before: i64 = self.streams.iter().map(|stream| stream.bitrate).sum();
        let mut before = 0;
        let mut total_after = 0;

        for stream in &mut self.streams {
            before += stream.bitrate;
            stream.bitrate = (before * bitrate + total_before / 2) / total_before - total_after;
            total_after += stream.bitrate;
        }
    }

    fn next_stream(&mut self) -> &mut Stream {
        self.streams
            .iter_mut()
            .min_by_key(|stream| stream.next_frame_us)
            .unwrap()
    }

    /// Returns the packets of the next frame and when the following one must be generated.
    pub(super) fn generate_frame(
        &mut self,
        now_us: i64,
        next_sequence_number: &mut i64,
    ) -> (Vec<ReceivedPacket>, i64) {
        let capacity_kbps = self.capacity / 1000;
        let mut previous_arrival_us = self.previous_arrival_us;
        let stream = self.next_stream();
        let mut packets = Vec::new();

        if now_us >= stream.next_frame_us {
            let bits = (stream.bitrate + stream.fps / 2) / stream.fps;
            let num_packets = ((bits + 4 * MTU) / (8 * MTU)).max(1);
            let size = (bits + 4 * num_packets) / (8 * num_packets);
            let network_time_us = (8000 * size + capacity_kbps / 2) / capacity_kbps;

            stream.next_frame_us = now_us + (1_000_000 + stream.fps / 2) / stream.fps;

            for _ in 0..num_packets {
                previous_arrival_us = now_us.max(previous_arrival_us) + network_time_us;
                packets.push(ReceivedPacket {
                    sent_packet: SentPacket {
                        sequence_number: *next_sequence_number,
                        send_time_us: now_us + SEND_SIDE_OFFSET_US,
                        size: size as usize,
                        ..Default::default()
                    },
                    receive_time_us: previous_arrival_us,
                });
                *next_sequence_number += 1;
            }
        }

        self.previous_arrival_us = previous_arrival_us;

        (packets, self.next_stream().next_frame_us.max(now_us))
    }
}
