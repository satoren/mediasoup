//! Bitrate achieved by a probe.

use super::types::{apply_bitrate_factor, bitrate_of, ReceivedPacket};
use std::collections::HashMap;

/// Fraction of the packets and bytes of a burst that must come back.
const MIN_RECEIVED_PROBES_RATIO: f64 = 0.80;
const MIN_RECEIVED_BYTES_RATIO: f64 = 0.80;
/// Highest received over sent rate. Above it, the burst measures the sender and not the link.
const MAX_VALID_RATIO: f64 = 2.0;
/// Below this ratio the burst found the capacity of the link.
const MIN_RATIO_FOR_UNSATURATED_LINK: f64 = 0.9;
/// Fraction of the capacity to use so that it is not overused right away.
const TARGET_UTILIZATION_FRACTION: f64 = 0.95;
const MAX_CLUSTER_HISTORY_US: i64 = 1_000_000;
/// Longest span of send or receive times of a burst.
const MAX_PROBE_INTERVAL_US: i64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
struct AggregatedCluster {
    num_probes: i64,
    /// Just of the packets generated for the burst.
    probes_size: i64,
    first_send_time_us: i64,
    last_send_time_us: i64,
    first_receive_time_us: i64,
    last_receive_time_us: i64,
    /// Sizes not covered by the spans of send and receive times.
    size_last_send: i64,
    size_first_receive: i64,
    size_total: i64,
}

/// Gathers the feedback of each burst.
#[derive(Debug, Clone, Default)]
pub(crate) struct ProbeBitrateEstimator {
    clusters: HashMap<i64, AggregatedCluster>,
    estimated_bitrate: Option<i64>,
}

impl ProbeBitrateEstimator {
    /// Returns the bitrate achieved by the probe that the packet belongs to, or `None` if it cannot
    /// be trusted or if the packet is not part of any.
    pub(crate) fn handle_probe(&mut self, packet: &ReceivedPacket) -> Option<i64> {
        let probe_cluster = packet.sent_packet.probe_cluster?;
        let receive_time_us = packet.receive_time_us;
        let send_time_us = packet.sent_packet.send_time_us;
        let size = packet.sent_packet.size as i64;

        self.clusters.retain(|_, cluster| {
            cluster.last_receive_time_us + MAX_CLUSTER_HISTORY_US >= receive_time_us
        });

        let cluster = self
            .clusters
            .entry(probe_cluster.id)
            .or_insert(AggregatedCluster {
                num_probes: 0,
                probes_size: 0,
                first_send_time_us: send_time_us,
                last_send_time_us: send_time_us,
                first_receive_time_us: receive_time_us,
                last_receive_time_us: receive_time_us,
                size_last_send: size,
                size_first_receive: size,
                size_total: 0,
            });

        cluster.first_send_time_us = cluster.first_send_time_us.min(send_time_us);
        cluster.last_receive_time_us = cluster.last_receive_time_us.max(receive_time_us);

        if send_time_us > cluster.last_send_time_us {
            cluster.last_send_time_us = send_time_us;
            cluster.size_last_send = size;
        }

        if receive_time_us < cluster.first_receive_time_us {
            cluster.first_receive_time_us = receive_time_us;
            cluster.size_first_receive = size;
        }

        // NOTE: Without the media this would measure what it leaves rather than the capacity of the link.
        cluster.size_total += size;

        if probe_cluster.is_probe {
            cluster.probes_size += size;
            cluster.num_probes += 1;
        }

        let min_probes = (probe_cluster.min_probes as f64 * MIN_RECEIVED_PROBES_RATIO) as i64;
        let min_size = (probe_cluster.min_bytes as f64 * MIN_RECEIVED_BYTES_RATIO).round() as i64;

        if cluster.num_probes < min_probes || cluster.probes_size < min_size {
            return None;
        }

        let send_interval_us = cluster.last_send_time_us - cluster.first_send_time_us;
        let receive_interval_us = cluster.last_receive_time_us - cluster.first_receive_time_us;
        let valid_intervals = 1..=MAX_PROBE_INTERVAL_US;

        if !valid_intervals.contains(&send_interval_us)
            || !valid_intervals.contains(&receive_interval_us)
        {
            return None;
        }

        let send_bitrate = bitrate_of(
            cluster.size_total - cluster.size_last_send,
            send_interval_us,
        );
        let receive_bitrate = bitrate_of(
            cluster.size_total - cluster.size_first_receive,
            receive_interval_us,
        );

        if receive_bitrate as f64 / send_bitrate as f64 > MAX_VALID_RATIO {
            return None;
        }

        let bitrate = if receive_bitrate
            < apply_bitrate_factor(send_bitrate, MIN_RATIO_FOR_UNSATURATED_LINK)
        {
            apply_bitrate_factor(receive_bitrate, TARGET_UTILIZATION_FRACTION)
        } else {
            send_bitrate.min(receive_bitrate)
        };

        self.estimated_bitrate = Some(bitrate);

        self.estimated_bitrate
    }

    /// Takes the latest measured bitrate, so that it is not used twice.
    pub(crate) fn take_last_estimated_bitrate(&mut self) -> Option<i64> {
        self.estimated_bitrate.take()
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::{ProbeCluster, SentPacket};
    use super::*;

    /// (cluster ID, size, send time in ms, receive time in ms)
    type Packet = (i64, usize, i64, i64);

    fn feed(
        estimator: &mut ProbeBitrateEstimator,
        packets: &[Packet],
        min_probes: i64,
        min_bytes: i64,
    ) -> Option<i64> {
        let mut bitrate = None;

        for (id, size, send_ms, receive_ms) in packets {
            bitrate = estimator.handle_probe(&ReceivedPacket {
                sent_packet: SentPacket {
                    send_time_us: 1_000_000_000 + send_ms * 1000,
                    size: *size,
                    probe_cluster: Some(ProbeCluster {
                        id: *id,
                        min_probes,
                        min_bytes,
                        is_probe: true,
                    }),
                    ..Default::default()
                },
                receive_time_us: 1_000_000_000 + receive_ms * 1000,
            });
        }

        bitrate
    }

    #[test]
    fn bitrates() {
        let evenly = |count: i64, size, interval_ms, delay_ms| -> Vec<Packet> {
            (0..count)
                .map(|i| (0, size, i * interval_ms, i * interval_ms + delay_ms))
                .collect()
        };
        let sized = |times_ms: &[(i64, i64)]| -> Vec<Packet> {
            times_ms.iter().map(|(s, r)| (0, 1000, *s, *r)).collect()
        };

        for (packets, min_probes, min_bytes, bitrate) in [
            (evenly(4, 1000, 10, 10), 5, 5000, Some(800_000)),
            // Too few packets and bytes.
            (evenly(3, 2000, 10, 10), 5, 5000, None),
            (evenly(5, 800, 10, 10), 5, 6000, None),
            (evenly(6, 150, 10, 10), 5, 1000, Some(120_000)),
            (evenly(25, 12_500, 1, 5), 30, 312_500, Some(100_000_000)),
            // Received faster than sent, and much faster.
            (
                sized(&[(0, 15), (10, 30), (20, 35), (30, 40)]),
                5,
                5000,
                Some(800_000),
            ),
            (
                sized(&[(0, 19), (10, 22), (20, 25), (40, 27)]),
                5,
                5000,
                None,
            ),
            // Received slower than sent.
            (
                sized(&[(0, 10), (10, 40), (20, 70), (30, 85)]),
                5,
                5000,
                Some(304_000),
            ),
            // Received at once.
            (
                sized(&[(0, 50), (10, 50), (20, 50), (40, 50)]),
                5,
                5000,
                None,
            ),
            // The sizes of the last sent and first received packets do not matter.
            (
                [evenly(4, 1000, 10, 10), vec![(0, 1500, 40, 50)]].concat(),
                5,
                5000,
                Some(800_000),
            ),
            (
                [
                    vec![(0, 1500, 0, 10)],
                    evenly(4, 1000, 10, 10)[1..].to_vec(),
                ]
                .concat(),
                5,
                5000,
                Some(760_000),
            ),
        ] {
            let mut estimator = ProbeBitrateEstimator::default();

            assert_eq!(estimator.take_last_estimated_bitrate(), None);
            assert_eq!(
                feed(&mut estimator, &packets, min_probes, min_bytes),
                bitrate,
                "{packets:?}"
            );
            assert_eq!(estimator.take_last_estimated_bitrate(), bitrate);
            assert_eq!(estimator.take_last_estimated_bitrate(), None);
        }
    }

    #[test]
    fn several_clusters() {
        let mut estimator = ProbeBitrateEstimator::default();
        let first = [(0, 1000, 0, 10), (0, 1000, 10, 20), (0, 1000, 20, 30)];
        let second = [
            (1, 1000, 60, 70),
            (1, 1000, 65, 77),
            (1, 1000, 70, 84),
            (1, 1000, 75, 90),
        ];
        let mut feed = |packets: &[Packet]| feed(&mut estimator, packets, 5, 5000);

        assert_eq!(feed(&first), None);
        assert_eq!(feed(&[(0, 1000, 40, 60)]), Some(456_000));
        assert_eq!(feed(&[(0, 1000, 50, 60)]), Some(640_000));
        assert_eq!(feed(&second), Some(1_140_000));
        // The first one was already forgotten.
        assert_eq!(feed(&[(0, 1000, 6040, 6060)]), None);
    }

    /// Two thirds of the link are used by media sent along with the burst.
    #[test]
    fn media_counts_but_is_not_enough() {
        let mut estimator = ProbeBitrateEstimator::default();
        let mut handle = |index: i64, is_probe| {
            estimator.handle_probe(&ReceivedPacket {
                sent_packet: SentPacket {
                    send_time_us: 1_000_000_000 + index * 1000,
                    size: 1000,
                    probe_cluster: Some(ProbeCluster {
                        id: 0,
                        min_probes: 5,
                        min_bytes: 5000,
                        is_probe,
                    }),
                    ..Default::default()
                },
                receive_time_us: 1_000_000_000 + index * 1000,
            })
        };

        assert_eq!(handle(0, true), None);

        for index in 1..=20 {
            assert_eq!(handle(index, false), None);
        }

        assert_eq!(handle(21, true), None);
        assert_eq!(handle(22, true), None);
        assert_eq!(handle(23, true), Some(8_000_000));
    }
}
