//! Estimation of the bandwidth of the incoming link, for senders without transport-cc.

use super::aimd_rate_control::AimdRateControl;
use super::inter_arrival::InterArrival;
use super::overuse_detector::OveruseDetector;
use super::overuse_estimator::OveruseEstimator;
use super::types::{BandwidthUsage, RateControlInput};
use crate::rtc::rate_calculator::{RateCalculator, DEFAULT_BPS_SCALE};
use crate::utils::time;
use std::collections::{BTreeMap, VecDeque};

/// Packets closer than this left together.
const MIN_CLUSTER_DELTA_US: i64 = 1000;
/// How long bursts are looked for even if there is an estimate.
const INITIAL_PROBING_INTERVAL_US: i64 = 2_000_000;
const TIMESTAMP_GROUP_LENGTH_MS: u64 = 5;
/// abs-send-time has 24 bits, being 18 of them the fraction. It is shifted to fill 32 bits so that it
/// wraps around as any other timestamp.
const ABS_SEND_TIME_UPSHIFT: u32 = 8;
const TICKS_PER_SECOND: u32 = 1 << (18 + ABS_SEND_TIME_UPSHIFT);
const TICK_US: f64 = 1_000_000.0 / TICKS_PER_SECOND as f64;
const MIN_CLUSTER_SIZE: i64 = 4;
const MAX_PROBE_PACKETS: usize = 15;
/// Bound of the probes while there are too few clusters to discard them.
const MAX_PENDING_PROBE_PACKETS: usize = 1000;
/// Number of clusters after which the probes are discarded.
const EXPECTED_NUM_PROBES: usize = 3;
/// Smaller packets are likely audio, which is not paced.
const MIN_PROBE_PACKET_SIZE: usize = 200;
const STREAM_TIMEOUT_US: i64 = 2_000_000;
const INCOMING_BITRATE_WINDOW_US: i64 = 1_000_000;
/// One per millisecond.
const INCOMING_BITRATE_WINDOW_ITEMS: u16 = 1000;
const MAX_CLUSTER_DEVIATION_US: i64 = 2500;
/// How much longer or shorter the arrival deltas may be than the send deltas in a valid burst.
const MAX_RECEIVE_DELTA_EXCESS_US: i64 = 2000;
const MAX_SEND_DELTA_EXCESS_US: i64 = 5000;

/// Packet that may belong to a burst.
#[derive(Debug, Clone, Copy)]
struct Probe {
    /// In the remote clock.
    send_time_us: i64,
    receive_time_us: i64,
    size: usize,
}

/// Run of probes with similar send deltas. All values but the last two are sums while it is being
/// built, and means afterwards.
#[derive(Debug, Clone, Copy, Default)]
struct Cluster {
    send_delta_us: i64,
    receive_delta_us: i64,
    size: i64,
    count: i64,
    num_above_min_delta: i64,
}

impl Cluster {
    fn is_within_bounds(&self, send_delta_us: i64) -> bool {
        self.count == 0
            || (send_delta_us - self.send_delta_us / self.count).abs() < MAX_CLUSTER_DEVIATION_US
    }

    /// Computes the means. `None` if it cannot be a burst.
    fn finish(self) -> Option<Self> {
        (self.count >= MIN_CLUSTER_SIZE && self.send_delta_us > 0 && self.receive_delta_us > 0)
            .then(|| Self {
                send_delta_us: self.send_delta_us / self.count,
                receive_delta_us: self.receive_delta_us / self.count,
                size: self.size / self.count,
                ..self
            })
    }

    /// Lowest of the send and receive bitrates.
    fn bitrate(&self) -> i64 {
        self.size * 8 * 1_000_000 / self.send_delta_us.max(self.receive_delta_us).max(1)
    }

    fn is_valid_burst(&self) -> bool {
        self.num_above_min_delta > self.count / 2
            && self.receive_delta_us - self.send_delta_us <= MAX_RECEIVE_DELTA_EXCESS_US
            && self.send_delta_us - self.receive_delta_us <= MAX_SEND_DELTA_EXCESS_US
    }
}

/// New estimate, which must be notified to the remote senders of the given streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteBitrate {
    pub(crate) bitrate: i64,
    /// Those that have sent something recently.
    pub(crate) ssrcs: Vec<u32>,
}

/// Delay based estimation over all the incoming streams, using the time at which each packet says
/// that it was sent. Bursts of packets give an estimate from the beginning.
#[derive(Debug, Clone)]
pub(crate) struct RemoteBitrateEstimatorAbsSendTime {
    inter_arrival: InterArrival,
    overuse_estimator: OveruseEstimator,
    overuse_detector: OveruseDetector,
    incoming_rate: RateCalculator,
    /// Whether the rate had a value.
    incoming_rate_initialized: bool,
    probes: VecDeque<Probe>,
    first_packet_us: Option<i64>,
    last_update_us: Option<i64>,
    /// When the last packet of each stream was received.
    ssrcs: BTreeMap<u32, i64>,
    rate_control: AimdRateControl,
}

fn new_inter_arrival() -> InterArrival {
    InterArrival::new(
        (TIMESTAMP_GROUP_LENGTH_MS * u64::from(TICKS_PER_SECOND) / 1000) as u32,
        TICK_US,
    )
}

impl Default for RemoteBitrateEstimatorAbsSendTime {
    fn default() -> Self {
        Self {
            inter_arrival: new_inter_arrival(),
            overuse_estimator: OveruseEstimator::default(),
            overuse_detector: OveruseDetector::default(),
            incoming_rate: RateCalculator::new(
                INCOMING_BITRATE_WINDOW_US,
                DEFAULT_BPS_SCALE,
                INCOMING_BITRATE_WINDOW_ITEMS,
            ),
            incoming_rate_initialized: false,
            probes: VecDeque::new(),
            first_packet_us: None,
            last_update_us: None,
            ssrcs: BTreeMap::new(),
            rate_control: AimdRateControl::default(),
        }
    }
}

impl RemoteBitrateEstimatorAbsSendTime {
    /// `abs_send_time` is the 24 bits value of the header extension, and `payload_len` includes the
    /// padding.
    pub(crate) fn receive_packet(
        &mut self,
        ssrc: u32,
        abs_send_time: u32,
        payload_len: usize,
        arrival_time_us: i64,
        now_us: i64,
    ) -> Option<RemoteBitrate> {
        let timestamp = abs_send_time << ABS_SEND_TIME_UPSHIFT;
        // NOTE: Truncated on purpose. Otherwise bursts whose packets were sent one millisecond apart
        // would not have enough deltas of a millisecond.
        let send_time_us = (f64::from(timestamp) * TICK_US) as i64;
        // Truncated to milliseconds.
        let arrival_time_ms_us = arrival_time_us / 1000 * 1000;

        if self.incoming_rate.rate(arrival_time_ms_us).is_some() {
            self.incoming_rate_initialized = true;
        } else if self.incoming_rate_initialized {
            self.incoming_rate.reset();
            self.incoming_rate_initialized = false;
        }

        self.incoming_rate.update(payload_len, arrival_time_ms_us);

        let first_packet_us = *self.first_packet_us.get_or_insert(now_us);

        self.timeout_streams(now_us);
        self.ssrcs.insert(ssrc, now_us);

        let mut update_estimate = false;

        if payload_len > MIN_PROBE_PACKET_SIZE
            && (!self.rate_control.is_valid_estimate()
                || now_us - first_packet_us < INITIAL_PROBING_INTERVAL_US)
        {
            self.probes.push_back(Probe {
                send_time_us,
                receive_time_us: arrival_time_us,
                size: payload_len,
            });

            update_estimate = self.process_clusters(now_us);
        }

        if let Some(deltas) =
            self.inter_arrival
                .compute_deltas(timestamp, arrival_time_us, now_us, payload_len)
        {
            let send_delta_ms =
                1000.0 * f64::from(deltas.timestamp_delta) / f64::from(TICKS_PER_SECOND);

            self.overuse_estimator.update(
                deltas.arrival_delta_us as f64 / 1000.0,
                send_delta_ms,
                deltas.size_delta,
                self.overuse_detector.state(),
            );
            self.overuse_detector.detect(
                self.overuse_estimator.offset_ms(),
                send_delta_ms,
                self.overuse_estimator.num_deltas(),
                arrival_time_us,
            );
        }

        let usage = self.overuse_detector.state();

        if !update_estimate {
            // Compared in milliseconds since packets do not arrive on whole ones.
            let is_periodic_update = self.last_update_us.is_none_or(|last_update_us| {
                time::us_to_ms(now_us) - time::us_to_ms(last_update_us)
                    > time::us_to_ms(self.rate_control.feedback_interval_us())
            });

            update_estimate = is_periodic_update
                || (usage == BandwidthUsage::Overusing
                    && self
                        .incoming_rate
                        .rate(arrival_time_ms_us)
                        .is_some_and(|rate| {
                            self.rate_control.is_time_to_reduce_further(now_us, rate)
                        }));
        }

        if !update_estimate {
            return None;
        }

        let bitrate = self.rate_control.update(
            RateControlInput {
                bandwidth_usage: usage,
                estimated_throughput: self.incoming_rate.rate(arrival_time_ms_us),
            },
            now_us,
        );

        if !self.rate_control.is_valid_estimate() {
            return None;
        }

        self.last_update_us = Some(now_us);

        Some(RemoteBitrate {
            bitrate,
            ssrcs: self.ssrcs.keys().copied().collect(),
        })
    }

    /// The RTT limits how often the estimate may be reduced.
    pub(crate) fn on_rtt_update(&mut self, rtt_us: i64) {
        self.rate_control.set_rtt_us(rtt_us);
    }

    pub(crate) fn remove_stream(&mut self, ssrc: u32) {
        self.ssrcs.remove(&ssrc);
    }

    /// `None` if there is no estimate or no active stream.
    pub(crate) fn latest_estimate(&self) -> Option<i64> {
        (self.rate_control.is_valid_estimate() && !self.ssrcs.is_empty())
            .then(|| self.rate_control.latest_estimate())
    }

    /// Groups the probes into runs with similar send deltas.
    fn compute_clusters(&self) -> Vec<Cluster> {
        let mut clusters = Vec::new();
        let mut current = Cluster::default();

        for (previous, probe) in self.probes.iter().zip(self.probes.iter().skip(1)) {
            let send_delta_us = probe.send_time_us - previous.send_time_us;
            let receive_delta_us = probe.receive_time_us - previous.receive_time_us;

            // NOTE: As in C++, it is counted in the previous cluster if this one starts another.
            if send_delta_us >= MIN_CLUSTER_DELTA_US && receive_delta_us >= MIN_CLUSTER_DELTA_US {
                current.num_above_min_delta += 1;
            }

            if !current.is_within_bounds(send_delta_us) {
                clusters.extend(std::mem::take(&mut current).finish());
            }

            current.send_delta_us += send_delta_us;
            current.receive_delta_us += receive_delta_us;
            current.size += probe.size as i64;
            current.count += 1;
        }

        clusters.extend(current.finish());

        clusters
    }

    /// Takes the bitrate of the best burst as the estimate if it is higher. Returns whether it did.
    fn process_clusters(&mut self, now_us: i64) -> bool {
        let clusters = self.compute_clusters();

        if clusters.is_empty() {
            if self.probes.len() >= MAX_PROBE_PACKETS {
                self.probes.pop_front();
            }

            return false;
        }

        // Later clusters are not valid once one of them is not.
        let best_bitrate = clusters
            .iter()
            .filter(|cluster| cluster.send_delta_us != 0 && cluster.receive_delta_us != 0)
            .take_while(|cluster| cluster.is_valid_burst())
            .map(Cluster::bitrate)
            .max()
            .unwrap_or(0);
        let current_bitrate = if self.rate_control.is_valid_estimate() {
            self.rate_control.latest_estimate()
        } else {
            0
        };

        if best_bitrate > current_bitrate {
            self.rate_control.set_estimate(best_bitrate, now_us);

            return true;
        }

        if clusters.len() >= EXPECTED_NUM_PROBES {
            self.probes.clear();
        } else if self.probes.len() >= MAX_PENDING_PROBE_PACKETS {
            self.probes.pop_front();
        }

        false
    }

    /// Forgets silent streams, and the detection starts again if there are none left.
    fn timeout_streams(&mut self, now_us: i64) {
        self.ssrcs
            .retain(|_, last_seen_us| now_us - *last_seen_us <= STREAM_TIMEOUT_US);

        if self.ssrcs.is_empty() {
            self.inter_arrival = new_inter_arrival();
            self.overuse_estimator = OveruseEstimator::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::link_simulator::LinkSimulator;
    use super::*;

    const SSRC: u32 = 1111;
    const MTU: usize = 1200;

    #[derive(Default)]
    struct Tester {
        estimator: RemoteBitrateEstimatorAbsSendTime,
        now_us: i64,
        arrival_offset_us: i64,
        updated: bool,
        bitrate: i64,
    }

    /// In units of abs-send-time.
    fn abs_send_time(time: i64, denominator: i64) -> u32 {
        ((((time as u64) << 18) + (denominator as u64 >> 1)) / denominator as u64) as u32
            & 0x00FF_FFFF
    }

    impl Tester {
        fn new() -> Self {
            Self {
                now_us: 100_000_000,
                ..Default::default()
            }
        }

        fn receive(&mut self, ssrc: u32, len: usize, arrival_time_us: i64, abs_send_time: u32) {
            if let Some(update) = self.estimator.receive_packet(
                ssrc,
                abs_send_time & 0x00FF_FFFF,
                len,
                arrival_time_us + self.arrival_offset_us,
                self.now_us,
            ) {
                assert!(update.ssrcs.contains(&ssrc));
                self.updated = true;
                self.bitrate = update.bitrate;
            }
        }

        fn receive_now(&mut self, len: usize, abs_send_time: u32) {
            self.receive(SSRC, len, time::us_to_ms(self.now_us) * 1000, abs_send_time);
        }

        /// Returns whether the estimate is lower than the given bitrate.
        fn frame(&mut self, link: &mut LinkSimulator, num_streams: u32, bitrate: i64) -> bool {
            let mut next_sequence_number = 0;
            let mut overuse = false;

            link.set_bitrate(bitrate);

            let (packets, next_us) = link.generate_frame(self.now_us, &mut next_sequence_number);

            for packet in packets {
                self.updated = false;
                self.now_us = packet.receive_time_us;
                self.receive(
                    SSRC + packet.sent_packet.sequence_number as u32 % num_streams,
                    packet.sent_packet.size,
                    (packet.receive_time_us + 500) / 1000 * 1000,
                    abs_send_time(packet.sent_packet.send_time_us, 1_000_000),
                );
                overuse |= self.updated && self.bitrate < bitrate;
            }

            self.now_us = next_us;

            overuse
        }
    }

    #[test]
    fn bursts() {
        // Bursts of 5 packets, being each one its length and its send and arrival deltas, and the
        // expected bitrates.
        for (bursts, expected) in [
            (
                &[(1000, 10_000, 10_000), (1000, 5000, 5000)][..],
                Some(1_500_000..i64::MAX),
            ),
            // Dispersed by the network.
            (
                &[(1000, 10_000, 10_000), (1000, 5000, 8000)],
                Some(790_000..810_001),
            ),
            (&[(1000, 10_000, 5000)], Some(800_001..i64::MAX)),
            // Too fast to be true.
            (&[(1000, 10_000, 1000)], None),
            (&[(1000, 5000, 7000)], Some(1_130_000..1_150_001)),
            (&[(1000, 1000, 2000)], Some(3_990_000..4_010_001)),
            // Too small.
            (&[(200, 10_000, 10_000)], None),
            (
                &[(200, 10_000, 10_000), (1000, 10_000, 10_000)],
                Some(790_000..810_001),
            ),
        ] {
            let mut tester = Tester::new();
            let mut send_time_us = 1_000_000;

            tester.now_us = 1_000_000;

            for (len, send_delta_us, arrival_delta_us) in bursts {
                for _ in 0..5 {
                    tester.now_us += arrival_delta_us;
                    send_time_us += send_delta_us;
                    tester.receive(
                        SSRC,
                        *len,
                        tester.now_us,
                        time::us_to_abs_send_time(send_time_us),
                    );
                }
            }

            assert_eq!(tester.updated, expected.is_some(), "{bursts:?}");
            assert!(
                expected.is_none_or(|expected| expected.contains(&tester.bitrate)),
                "{bursts:?} {}",
                tester.bitrate
            );
        }
    }

    #[test]
    fn burst_with_unpaced_packets() {
        let mut tester = Tester::new();

        for _ in 0..5 {
            tester.now_us += 5000;

            let sent_us = tester.now_us;

            tester.receive(SSRC, 1000, sent_us, time::us_to_abs_send_time(sent_us));
            tester.now_us += 5000;
            tester.receive(SSRC, 100, sent_us, time::us_to_abs_send_time(sent_us));
        }

        assert!(tester.updated && tester.bitrate > 800_000);
    }

    #[test]
    fn initial_estimate_and_reordering() {
        let mut tester = Tester::new();
        let interval = abs_send_time(1, 50);
        let mut send_time = 0u32;

        tester.now_us += 2_000_000;

        for idx in 0..253 {
            if idx == 2 {
                assert_eq!(tester.estimator.latest_estimate(), None);
                assert!(!tester.updated);
            }

            tester.receive_now(MTU, send_time);
            tester.now_us += 20_000;
            send_time = send_time.wrapping_add(interval);
        }

        assert!((tester.bitrate - 674_840).abs() <= 50_000);
        assert_eq!(tester.estimator.latest_estimate(), Some(tester.bitrate));

        for _ in 0..10 {
            tester.now_us += 40_000;
            send_time = send_time.wrapping_add(2 * interval);
            tester.receive_now(1000, send_time);
            tester.receive_now(1000, send_time.wrapping_sub(interval));
        }

        assert!((tester.bitrate - 674_840).abs() <= 50_000);
        tester.estimator.remove_stream(SSRC);
        assert_eq!(tester.estimator.latest_estimate(), None);
    }

    #[test]
    fn ramp_up() {
        let mut tester = Tester::new();
        let mut link = LinkSimulator::new(1_000_000, tester.now_us);
        let mut bitrate = 30_000;
        let mut iterations = 0;

        link.add_stream(30, 300_000);

        while bitrate < 500_000 {
            if tester.frame(&mut link, 1, bitrate) {
                assert!(tester.bitrate > bitrate);
            }

            if tester.updated {
                bitrate = tester.bitrate;
                tester.updated = false;
            }

            iterations += 1;
            assert!(iterations <= 1237);
        }

        assert_eq!(iterations, 1237);
    }

    #[test]
    fn capacity_drop() {
        const START_BITRATE: i64 = 900_000;
        const CAPACITY: i64 = 1_000_000;

        // Number of streams, time until it is noticed and jump of the clock.
        for (num_streams, drop_ms, clock_offset_ms) in [
            (1, 633, 0),
            (1, 267, 30_000),
            (1, 267, -30_000),
            (2, 700, 0),
            (3, 633, 0),
            (13, 667, 0),
            (19, 667, 0),
            (30, 667, 0),
        ] {
            let mut tester = Tester::new();
            let mut link = LinkSimulator::new(CAPACITY, tester.now_us);
            let mut bitrate = START_BITRATE;
            let mut overused = false;

            if num_streams == 1 {
                link.add_stream(30, 300_000);
            } else {
                let denominator = num_streams * (num_streams - 1);

                link.add_stream(30, START_BITRATE / 2);

                for idx in 1..num_streams {
                    link.add_stream(30, (START_BITRATE * idx + denominator / 2) / denominator);
                }
            }

            for _ in 0..10 * num_streams * 30 {
                if tester.frame(&mut link, num_streams as u32, bitrate) {
                    assert!((800_001..1_100_000).contains(&tester.bitrate));
                    bitrate = tester.bitrate;
                    overused = true;
                } else if tester.updated {
                    bitrate = tester.bitrate;
                    tester.updated = false;
                }

                if overused && bitrate > CAPACITY {
                    break;
                }
            }

            assert!(overused);
            assert!((850_000..=1_050_000).contains(&bitrate), "{bitrate}");

            // Now the capacity drops.
            let start_ms = time::us_to_ms(tester.now_us);
            let mut drop_time_ms = None;

            tester.updated = false;
            tester.arrival_offset_us += clock_offset_ms * 1000;
            link.set_capacity(CAPACITY / 2);

            for _ in 0..100 * num_streams {
                tester.frame(&mut link, num_streams as u32, bitrate);

                if tester.bitrate <= CAPACITY / 2 {
                    drop_time_ms.get_or_insert(time::us_to_ms(tester.now_us));
                }

                if tester.updated {
                    bitrate = tester.bitrate;
                }
            }

            assert!(
                (drop_time_ms.unwrap() - start_ms - drop_ms).abs() <= 33,
                "{num_streams} {clock_offset_ms} {}",
                drop_time_ms.unwrap() - start_ms
            );
            assert_eq!(tester.estimator.latest_estimate(), Some(bitrate));
        }
    }

    #[test]
    fn packets_sent_together_are_grouped() {
        const GROUP_LENGTH: u32 = 15;

        let mut tester = Tester::new();
        let interval = abs_send_time(1, 50);
        let tick = abs_send_time(1, 90_000);
        let mut send_time = 0u32.wrapping_sub(50 * interval);

        for _ in 0..=300 {
            tester.receive_now(1000, send_time);
            tester.now_us += 20_000;
            send_time = send_time.wrapping_add(interval);
        }

        assert!(tester.updated && tester.bitrate >= 400_000);

        for _ in 0..100 {
            // Their arrival is more and more delayed.
            for _ in 0..GROUP_LENGTH {
                tester.receive_now(100, send_time);
                tester.now_us += 1000;
                send_time = send_time.wrapping_add(tick);
            }

            tester.now_us += 10_000;
            send_time = send_time
                .wrapping_add(interval)
                .wrapping_sub(abs_send_time(i64::from(GROUP_LENGTH), 90_000));
        }

        assert!(tester.bitrate < 400_000);
    }

    #[test]
    fn silence() {
        // Being the second one a multiple of the period in which abs-send-time wraps.
        for silence_s in [35, 640] {
            let mut tester = Tester::new();
            let interval = abs_send_time(1, 100);
            let mut send_time = 0u32;

            for _ in 0..3000 {
                tester.receive_now(1000, send_time);
                tester.now_us += 10_000;
                send_time = send_time.wrapping_add(interval);
            }

            let before = tester.estimator.latest_estimate();

            tester.now_us += silence_s * 1_000_000;
            send_time = send_time.wrapping_add(abs_send_time(silence_s, 1));

            for _ in 0..21 {
                tester.receive_now(1000, send_time);
                tester.now_us += 20_000;
                send_time = send_time.wrapping_add(interval);
            }

            assert!(tester.estimator.latest_estimate() < before);
        }
    }

    #[test]
    fn random_input() {
        let mut estimator = RemoteBitrateEstimatorAbsSendTime::default();
        let mut random = 1u32;

        for idx in 0..20_000 {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            estimator.receive_packet(
                random >> 30,
                random >> 8,
                (random >> 16) as usize % 1500,
                idx * 700 + i64::from(random >> 12),
                idx * 700,
            );
        }

        assert!(estimator.probes.len() <= MAX_PENDING_PROBE_PACKETS);
    }

    /// The send time does not change for a while, which makes a group so big that rounding errors break
    /// the covariance matrix of the overuse estimator.
    #[test]
    fn huge_groups() {
        for extra in 0..20 {
            let mut estimator = RemoteBitrateEstimatorAbsSendTime::default();
            let mut now_us = 100_000_000;
            let mut receive = |count: i64, send_step: u32, step_us: i64, send_time: &mut u32| {
                for _ in 0..count {
                    estimator.receive_packet(1, *send_time, 1200, now_us, now_us);
                    *send_time = send_time.wrapping_add(send_step) & 0xFF_FFFF;
                    now_us += step_us;
                }

                estimator.latest_estimate()
            };
            let mut send_time = 0;
            let step = abs_send_time(1, 100);

            receive(200, step, 10_000, &mut send_time);
            receive(58_000 + extra * 7, 0, 96, &mut send_time);
            assert!(receive(1000, step, 10_000, &mut send_time).is_some());
        }
    }

    #[test]
    fn pending_probes_are_bounded() {
        let mut estimator = RemoteBitrateEstimatorAbsSendTime::default();

        // Too close to be measured, so they are a single useless cluster.
        for idx in 0..20_000i64 {
            let now_us = idx * 200;

            estimator.receive_packet(1, abs_send_time(idx, 5000), 1200, now_us, now_us);
            assert!(estimator.probes.len() <= MAX_PENDING_PROBE_PACKETS);
        }

        // The oldest one is discarded once the bound is reached.
        assert_eq!(estimator.probes.len(), MAX_PENDING_PROBE_PACKETS - 1);
    }
}
