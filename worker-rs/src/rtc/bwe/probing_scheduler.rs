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

    /// See [`BitrateProber::cluster_for_media()`].
    pub(crate) fn cluster_for_media(&self) -> Option<ProbeCluster> {
        self.bitrate_prober.cluster_for_media()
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

#[cfg(test)]
mod tests {
    use super::*;

    const START_US: i64 = 100_000_000;
    const BITRATE: i64 = 900_000;
    /// Those of 15 ms.
    const MIN_BYTES: usize = 1688;

    fn config(id: i64, min_probe_delta_us: i64) -> ProbeClusterConfig {
        ProbeClusterConfig {
            id,
            at_us: START_US,
            target_bitrate: BITRATE,
            target_duration_us: 15_000,
            min_probe_delta_us,
            target_probe_count: 5,
        }
    }

    /// Lengths and cluster ids of the packets of the next shot, if any.
    fn next_shot(scheduler: &mut ProbingScheduler) -> Option<Vec<(usize, i64)>> {
        let now_us = scheduler.next_timeout()?;

        Some(
            scheduler
                .handle_timeout(now_us)
                .into_iter()
                .map(|(packet, cluster)| (packet.len, cluster.id))
                .collect(),
        )
    }

    fn all_shots(scheduler: &mut ProbingScheduler) -> Vec<Vec<(usize, i64)>> {
        std::iter::from_fn(|| next_shot(scheduler)).collect()
    }

    #[test]
    fn burst() {
        let mut scheduler = ProbingScheduler::default();

        assert!(!scheduler.is_probing());
        assert_eq!(scheduler.next_timeout(), None);
        scheduler.create_probe_clusters(&[], START_US);
        assert_eq!(scheduler.next_timeout(), None);
        scheduler.create_probe_clusters(&[config(0, 2000)], START_US);
        assert_eq!(scheduler.next_timeout(), Some(START_US));
        assert!(scheduler.handle_timeout(START_US - 1).is_empty());

        let shots = all_shots(&mut scheduler);
        let bytes: usize = shots.iter().flatten().map(|(len, _)| len).sum();

        assert!(shots.len() >= 5);
        assert!(bytes >= MIN_BYTES);
        assert!(!scheduler.is_probing());
    }

    #[test]
    fn pace() {
        let mut scheduler = ProbingScheduler::default();

        scheduler.create_probe_clusters(&[config(0, 10_000)], START_US);

        let shot = next_shot(&mut scheduler).unwrap();
        let bytes: usize = shot.iter().map(|(len, _)| len).sum();
        let expected_us = START_US + bytes as i64 * 8_000_000 / BITRATE;
        let next_us = scheduler.next_timeout().unwrap();

        assert!((0..1000).contains(&(expected_us - next_us)));

        // Those delayed are sent together.
        let mut scheduler = ProbingScheduler::default();

        scheduler.create_probe_clusters(&[config(0, 2000)], START_US);
        scheduler.handle_timeout(START_US);
        assert!(scheduler.handle_timeout(START_US + 6000).len() > 1);
    }

    #[test]
    fn several_bursts() {
        for stop in [false, true] {
            let mut scheduler = ProbingScheduler::default();

            scheduler.create_probe_clusters(&[config(0, 2000), config(1, 2000)], START_US);

            let mut shots = vec![next_shot(&mut scheduler).unwrap()];

            // Only the current one ends.
            if stop {
                scheduler.stop_probing();
            }

            shots.extend(all_shots(&mut scheduler));

            let ids: Vec<_> = shots.iter().flatten().map(|(_, id)| *id).collect();

            assert!(ids.is_sorted());
            assert_eq!(ids[0], 0);

            let bytes: usize = shots.iter().flatten().map(|(len, _)| len).sum();

            assert!(bytes >= if stop { MIN_BYTES } else { 2 * MIN_BYTES });
            assert_eq!(ids.last(), Some(&i64::from(!stop)));
            assert!(!scheduler.is_probing());

            scheduler.create_probe_clusters(&[config(2, 2000)], START_US + 1_000_000);
            assert!(all_shots(&mut scheduler)
                .iter()
                .flatten()
                .all(|(_, id)| *id == 2));
        }
    }
}
