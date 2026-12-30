//! Emission of the probing bursts.

use super::bitrate_prober::{BitrateProber, BitrateProberOptions};
use super::probe_packet_generator::{ProbePacket, ProbePacketGenerator, MIN_PACKET_LEN};
use super::types::{ProbeCluster, ProbeClusterConfig};

/// How long before it is due a shot may be sent. Otherwise bursts would be slower than expected since
/// timers count milliseconds.
const MAX_EARLY_PROBE_PROCESSING_US: i64 = 1000;

/// Generates the packets of the bursts at the pace they were asked for. Media is not paced.
#[derive(Debug, Clone)]
pub(crate) struct ProbingScheduler {
    bitrate_prober: BitrateProber,
    probe_packet_generator: ProbePacketGenerator,
    next_probe_us: Option<i64>,
    packet_overhead: usize,
}

impl Default for ProbingScheduler {
    fn default() -> Self {
        Self {
            bitrate_prober: BitrateProber::new(BitrateProberOptions {
                allow_start_probing_immediately: true,
                ..Default::default()
            }),
            probe_packet_generator: ProbePacketGenerator::default(),
            next_probe_us: None,
            packet_overhead: 0,
        }
    }
}

impl ProbingScheduler {
    /// The first packets are given by the next [`Self::handle_timeout()`], which is due now.
    pub(crate) fn create_probe_clusters(&mut self, configs: &[ProbeClusterConfig], now_us: i64) {
        if configs.is_empty() {
            return;
        }

        for config in configs {
            self.bitrate_prober.create_probe_cluster(config);
        }

        self.next_probe_us = Some(now_us);
    }

    /// Discards pending bursts, but not the one being sent.
    pub(crate) fn stop_probing(&mut self) {
        self.bitrate_prober.stop_probing();

        if !self.is_probing() {
            self.next_probe_us = None;
        }
    }

    /// Bytes that every packet takes in the network besides its length.
    pub(crate) fn set_packet_overhead(&mut self, packet_overhead: usize) {
        self.packet_overhead = packet_overhead;
    }

    pub(crate) fn is_probing(&self) -> bool {
        self.bitrate_prober.is_probing()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.next_probe_us
    }

    /// Returns the packets to be sent now.
    pub(crate) fn handle_timeout(&mut self, now_us: i64) -> Vec<(ProbePacket, ProbeCluster)> {
        let mut packets = Vec::new();

        if self.next_probe_us.is_none_or(|next_us| next_us > now_us) {
            return packets;
        }

        self.next_probe_us = None;

        // Send all shots that are due, otherwise the burst would be slower than expected. It ends
        // since each shot delays the next one.
        while let Some((probe_cluster, sent_bytes)) = self.bitrate_prober.current_cluster(now_us) {
            let next_us = self
                .bitrate_prober
                .next_probe_time_us(now_us)
                .unwrap_or(now_us);

            if now_us + MAX_EARLY_PROBE_PROCESSING_US < next_us {
                // Truncated to milliseconds so that it is not late.
                self.next_probe_us = Some(now_us + (next_us - now_us) / 1000 * 1000);

                break;
            }

            let size = self.bitrate_prober.recommended_min_probe_size();
            let mut shot_size = 0;
            let mut generate = |size: usize| {
                for packet in self.probe_packet_generator.generate_packets(size, now_us) {
                    shot_size += packet.len + self.packet_overhead;
                    packets.push((packet, probe_cluster));
                }
            };

            // Too low bitrate.
            if size == 0 {
                break;
            }

            // Start with the smallest packet since the size of the first one is not measured.
            if sent_bytes == 0 {
                generate(MIN_PACKET_LEN);
                generate(size.saturating_sub(MIN_PACKET_LEN + self.packet_overhead));
            } else {
                generate(size);
            }

            self.bitrate_prober.probe_sent(shot_size, now_us);
        }

        packets
    }
}
