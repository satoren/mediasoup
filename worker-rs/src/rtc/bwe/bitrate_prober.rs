//! Pace of the packets of the probing bursts.

use super::types::{bytes_in, ProbeCluster, ProbeClusterConfig};
use std::collections::VecDeque;

/// How long a burst that did not start is kept.
const PROBE_CLUSTER_TIMEOUT_US: i64 = 5_000_000;
const MAX_PENDING_PROBE_CLUSTERS: usize = 5;

#[derive(Debug, Clone, Copy)]
struct Cluster {
    probe_cluster: ProbeCluster,
    send_bitrate: i64,
    min_probe_delta_us: i64,
    requested_at_us: i64,
    started_at_us: Option<i64>,
    sent_probes: i64,
    sent_bytes: i64,
}

impl Cluster {
    /// Computed from the start of the burst, so that a late packet does not reduce its bitrate.
    fn next_probe_time_us(&self, started_at_us: i64) -> i64 {
        started_at_us
            .saturating_add(self.sent_bytes.saturating_mul(8_000_000) / self.send_bitrate.max(1))
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BitrateProberOptions {
    /// How late a packet may be sent. Otherwise the burst is discarded.
    pub(crate) max_probe_delay_us: i64,
    /// Size of the packet needed to start a burst.
    pub(crate) min_packet_size: usize,
    /// Whether a burst may start without waiting for a packet.
    pub(crate) allow_start_probing_immediately: bool,
}

impl Default for BitrateProberOptions {
    fn default() -> Self {
        Self {
            max_probe_delay_us: 10_000,
            min_packet_size: 200,
            allow_start_probing_immediately: false,
        }
    }
}

/// Tells when each packet of the current burst must be sent and its size.
#[derive(Debug, Clone, Default)]
pub(crate) struct BitrateProber {
    options: BitrateProberOptions,
    is_active: bool,
    /// The first one is the current one.
    clusters: VecDeque<Cluster>,
    /// `None` if the next packet must be sent right away.
    next_probe_time_us: Option<i64>,
}

impl BitrateProber {
    pub(crate) fn new(options: BitrateProberOptions) -> Self {
        Self {
            options,
            ..Default::default()
        }
    }

    /// Whether a burst is being sent.
    pub(crate) fn is_probing(&self) -> bool {
        self.is_active
    }

    pub(crate) fn create_probe_cluster(&mut self, config: &ProbeClusterConfig) {
        while self.clusters.front().is_some_and(|cluster| {
            config.at_us - cluster.requested_at_us > PROBE_CLUSTER_TIMEOUT_US
                || self.clusters.len() > MAX_PENDING_PROBE_CLUSTERS
        }) {
            self.clusters.pop_front();
        }

        self.clusters.push_back(Cluster {
            probe_cluster: ProbeCluster {
                id: config.id,
                min_probes: config.target_probe_count,
                min_bytes: bytes_in(config.target_bitrate, config.target_duration_us),
                is_probe: true,
            },
            send_bitrate: config.target_bitrate,
            min_probe_delta_us: config.min_probe_delta_us,
            requested_at_us: config.at_us,
            started_at_us: None,
            sent_probes: 0,
            sent_bytes: 0,
        });
        self.maybe_set_active(0);
    }

    /// Discards all bursts but the one being sent, if any.
    pub(crate) fn stop_probing(&mut self) {
        if self.is_active {
            self.clusters.truncate(1);
        } else {
            self.clusters.clear();
            self.next_probe_time_us = None;
        }
    }

    /// When the next packet must be sent, or `None` if there is nothing to send.
    pub(crate) fn next_probe_time_us(&self, now_us: i64) -> Option<i64> {
        (self.is_active && !self.clusters.is_empty())
            .then(|| self.next_probe_time_us.unwrap_or(now_us))
    }

    /// Current burst and how many of its bytes were sent. If it is too late it is discarded.
    pub(crate) fn current_cluster(&mut self, now_us: i64) -> Option<(ProbeCluster, i64)> {
        if !self.is_active {
            return None;
        }

        if self
            .next_probe_time_us
            .is_some_and(|next_us| now_us - next_us > self.options.max_probe_delay_us)
        {
            self.clusters.pop_front();

            if self.clusters.is_empty() {
                self.is_active = false;
            }
        }

        self.clusters
            .front()
            .map(|cluster| (cluster.probe_cluster, cluster.sent_bytes))
    }

    /// The one for the media sent between the first and the last shots of a burst.
    pub(crate) fn cluster_for_media(&self) -> Option<ProbeCluster> {
        self.clusters
            .front()
            .filter(|cluster| cluster.started_at_us.is_some())
            .map(|cluster| ProbeCluster {
                is_probe: false,
                ..cluster.probe_cluster
            })
    }

    /// Bytes to be sent in the next shot, in one or more packets. 0 if there is no burst.
    pub(crate) fn recommended_min_probe_size(&self) -> usize {
        self.clusters.front().map_or(0, |cluster| {
            bytes_in(cluster.send_bitrate, cluster.min_probe_delta_us) as usize
        })
    }

    /// A shot of the given size was sent.
    pub(crate) fn probe_sent(&mut self, size: usize, now_us: i64) {
        let Some(cluster) = self.clusters.front_mut().filter(|_| self.is_active) else {
            return;
        };
        let started_at_us = *cluster.started_at_us.get_or_insert(now_us);

        cluster.sent_bytes += size as i64;
        cluster.sent_probes += 1;
        self.next_probe_time_us = Some(cluster.next_probe_time_us(started_at_us));

        if cluster.sent_bytes >= cluster.probe_cluster.min_bytes
            && cluster.sent_probes >= cluster.probe_cluster.min_probes
        {
            self.clusters.pop_front();
        }

        if self.clusters.is_empty() {
            self.is_active = false;
        }
    }

    /// A packet that is not part of a burst was sent, which may start the pending one.
    #[cfg(test)]
    pub(crate) fn on_incoming_packet(&mut self, size: usize) {
        self.maybe_set_active(size);
    }

    fn maybe_set_active(&mut self, packet_size: usize) {
        // Do not start with a tiny packet, unless the shots of the burst are.
        let min_size = self
            .recommended_min_probe_size()
            .min(self.options.min_packet_size);

        if !self.is_active
            && !self.clusters.is_empty()
            && (self.options.allow_start_probing_immediately || packet_size >= min_size)
        {
            self.next_probe_time_us = None;
            self.is_active = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_US: i64 = 100_000_000;
    const PACKET_SIZE: usize = 1000;

    fn config(id: i64, target_bitrate: i64) -> ProbeClusterConfig {
        ProbeClusterConfig {
            id,
            at_us: NOW_US,
            target_bitrate,
            target_duration_us: 15_000,
            min_probe_delta_us: 2000,
            target_probe_count: 5,
        }
    }

    fn without_min_packet_size() -> BitrateProber {
        BitrateProber::new(BitrateProberOptions {
            min_packet_size: 0,
            ..Default::default()
        })
    }

    fn current_id(prober: &mut BitrateProber, now_us: i64) -> Option<i64> {
        prober
            .current_cluster(now_us)
            .map(|(cluster, _)| cluster.id)
    }

    #[test]
    fn bursts_have_the_expected_bitrate() {
        let mut prober = BitrateProber::default();
        let mut now_us = NOW_US;

        assert_eq!(prober.next_probe_time_us(now_us), None);
        prober.create_probe_cluster(&config(0, 900_000));
        prober.create_probe_cluster(&config(1, 1_800_000));
        assert!(!prober.is_probing());
        prober.on_incoming_packet(PACKET_SIZE);
        assert!(prober.is_probing());
        assert_eq!(prober.next_probe_time_us(now_us), Some(now_us));

        for (id, bitrate) in [(0, 900_000), (1, 1_800_000)] {
            now_us = now_us.max(prober.next_probe_time_us(now_us).unwrap());

            let start_us = now_us;

            for _ in 0..5 {
                now_us = now_us.max(prober.next_probe_time_us(now_us).unwrap());
                assert_eq!(current_id(&mut prober, now_us), Some(id));
                prober.probe_sent(PACKET_SIZE, now_us);
            }

            let measured = PACKET_SIZE as i64 * 4 * 8_000_000 / (now_us - start_us);

            assert!(now_us - start_us >= 15_000);
            assert!((measured - bitrate).abs() < bitrate / 10);
        }

        assert!(!prober.is_probing());
        assert_eq!(prober.next_probe_time_us(now_us), None);
    }

    #[test]
    fn late_bursts_are_discarded() {
        let mut prober = BitrateProber::new(BitrateProberOptions {
            max_probe_delay_us: 3000,
            ..Default::default()
        });

        prober.create_probe_cluster(&config(0, 900_000));
        prober.on_incoming_packet(PACKET_SIZE);
        prober.probe_sent(PACKET_SIZE, NOW_US);

        let next_us = prober.next_probe_time_us(NOW_US).unwrap();

        assert!(next_us > NOW_US);
        assert_eq!(current_id(&mut prober, next_us + 3000), Some(0));
        assert_eq!(current_id(&mut prober, next_us + 4000), None);
        assert!(!prober.is_probing());
    }

    #[test]
    fn pending_bursts_are_limited() {
        let mut prober = BitrateProber::default();
        let mut now_us = NOW_US;

        for id in 0..11 {
            prober.create_probe_cluster(&config(id, 900_000));
            prober.on_incoming_packet(PACKET_SIZE);
        }

        assert!(current_id(&mut prober, now_us).unwrap() >= 5);

        while let Some(next_us) = prober.next_probe_time_us(now_us) {
            now_us = now_us.max(next_us);
            prober.probe_sent(PACKET_SIZE, now_us);
            assert!(now_us < NOW_US + 1_000_000);
        }
    }

    #[test]
    fn min_packet_size() {
        let mut prober = BitrateProber::default();

        prober.create_probe_cluster(&config(0, 1_000_000));
        prober.on_incoming_packet(100);
        assert!(!prober.is_probing());

        let mut prober = without_min_packet_size();

        prober.create_probe_cluster(&config(0, 1_000_000));
        assert!(prober.is_probing());
    }

    #[test]
    fn shot_sizes() {
        let mut prober = BitrateProber::default();

        prober.create_probe_cluster(&ProbeClusterConfig {
            min_probe_delta_us: 20_000,
            ..config(0, 10_000_000)
        });
        assert_eq!(prober.recommended_min_probe_size(), 25_000);
        prober.on_incoming_packet(PACKET_SIZE);
        prober.probe_sent(25_000, NOW_US);
        assert_eq!(prober.next_probe_time_us(NOW_US), Some(NOW_US + 20_000));
    }

    #[test]
    fn min_packets_and_bytes() {
        for (bitrate, packets) in [(100_000, 5), (10_000_000, 19), (1_000_000_000, 1875)] {
            let mut prober = BitrateProber::default();

            prober.create_probe_cluster(&config(0, bitrate));
            prober.on_incoming_packet(PACKET_SIZE);

            for _ in 0..packets {
                assert!(prober.is_probing());
                prober.probe_sent(PACKET_SIZE, NOW_US);
            }

            assert!(!prober.is_probing());
        }
    }

    #[test]
    fn old_bursts_are_discarded() {
        let mut prober = BitrateProber::default();

        for (id, bitrate, elapsed_us) in [
            (0, 300_000, 0),
            (1, 30_000, 5_000_000),
            (2, 30_000, 5_001_000),
        ] {
            prober.create_probe_cluster(&ProbeClusterConfig {
                at_us: NOW_US + elapsed_us,
                ..config(id, bitrate)
            });
            prober.on_incoming_packet(20);
            // The first one needs bigger packets.
            assert_eq!(prober.is_probing(), id == 2);
        }

        for _ in 0..10 {
            assert!(prober.is_probing());
            prober.probe_sent(20, NOW_US);
        }

        assert!(!prober.is_probing());
    }

    #[test]
    fn stop_probing() {
        let mut prober = without_min_packet_size();

        prober.create_probe_cluster(&config(0, 300_000));
        prober.create_probe_cluster(&config(1, 300_000));
        prober.stop_probing();

        for _ in 0..5 {
            assert!(prober.is_probing());
            prober.probe_sent(PACKET_SIZE, NOW_US);
        }

        assert!(!prober.is_probing());

        // It did not start.
        let mut prober = BitrateProber::default();

        prober.create_probe_cluster(&config(0, 300_000));
        prober.stop_probing();
        prober.on_incoming_packet(PACKET_SIZE);
        assert!(!prober.is_probing());
    }

    #[test]
    fn new_burst_after_the_previous_one() {
        let mut prober = without_min_packet_size();
        let config = |id, at_us| ProbeClusterConfig {
            at_us,
            target_probe_count: 1,
            ..config(id, 300_000)
        };

        prober.create_probe_cluster(&config(1, NOW_US));
        assert!(prober.is_probing());
        // Those of 15 ms.
        prober.probe_sent(563, NOW_US + 1000);
        assert!(!prober.is_probing());
        prober.create_probe_cluster(&config(2, NOW_US + 100_000));
        assert!(prober.is_probing());
    }
}
