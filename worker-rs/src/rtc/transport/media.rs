use crate::rtc::consts::{MAX_NUMBER_OF_RTCP_RECEIVER_REFERENCE_TIMES, MAX_VIDEO_RTCP_INTERVAL_US};
use crate::rtc::keys::ConsumerKey;
use crate::rtc::remote_capture_time_estimator::RemoteCaptureTimeEstimator;
use crate::rtc::rtcp;
use crate::rtc::rtp::rtp_rate_calculator::{RtpRateCalculator, DEFAULT_WINDOW_US};
use crate::rtc::rtt_calculator::RttCalculator;
use crate::utils::crypto::{random_index, random_string, random_u32};
use crate::utils::time::Ntp;
use mediasoup_types::TransportStats;
use std::collections::HashMap;

const RTX_WINDOW_US: i64 = 1_000_000;
const PROBATION_WINDOW_US: i64 = 100_000;
const RTCP_CNAME_LEN: usize = 19;

/// Receiver Reference Time sent by the remote side and not answered yet.
struct ReferenceTime {
    ssrc: u32,
    compact_ntp: u32,
    received_at_us: i64,
}

/// State of a Transport about its Producers and Consumers.
pub(crate) struct Media {
    /// SSRC and CNAME of the RTCP packets sent by the Transport itself.
    pub(crate) rtcp_ssrc: u32,
    pub(crate) rtcp_cname: String,
    pub(crate) ssrc_consumers: HashMap<u32, ConsumerKey>,
    pub(crate) rtx_ssrc_consumers: HashMap<u32, ConsumerKey>,
    /// By CNAME, since streams with the same one share the clock.
    pub(crate) capture_time_estimators: HashMap<String, RemoteCaptureTimeEstimator>,
    pub(crate) rtt_calculator: RttCalculator,
    /// When to send the periodic RTCP packets. `None` while not connected.
    pub(crate) next_rtcp_at_us: Option<i64>,
    pub(crate) received: RtpRateCalculator,
    pub(crate) sent: RtpRateCalculator,
    pub(crate) received_rtx: RtpRateCalculator,
    pub(crate) sent_rtx: RtpRateCalculator,
    pub(crate) sent_probation: RtpRateCalculator,
    /// Oldest first.
    reference_times: Vec<ReferenceTime>,
}

impl Media {
    pub(super) fn new() -> Self {
        Self {
            rtcp_ssrc: random_u32(),
            rtcp_cname: random_string(RTCP_CNAME_LEN),
            ssrc_consumers: HashMap::new(),
            rtx_ssrc_consumers: HashMap::new(),
            capture_time_estimators: HashMap::new(),
            rtt_calculator: RttCalculator::default(),
            next_rtcp_at_us: None,
            received: RtpRateCalculator::new(false, DEFAULT_WINDOW_US),
            sent: RtpRateCalculator::new(false, DEFAULT_WINDOW_US),
            received_rtx: RtpRateCalculator::new(false, RTX_WINDOW_US),
            sent_rtx: RtpRateCalculator::new(false, RTX_WINDOW_US),
            sent_probation: RtpRateCalculator::new(false, PROBATION_WINDOW_US),
            reference_times: Vec::new(),
        }
    }

    pub(crate) fn schedule_first_rtcp(&mut self, now_us: i64) {
        self.next_rtcp_at_us = Some(now_us + MAX_VIDEO_RTCP_INTERVAL_US / 2);
    }

    /// The interval is varied randomly between 1 and 1.5 times to avoid unintended synchronization
    /// of all participants.
    pub(crate) fn schedule_next_rtcp(&mut self, now_us: i64) {
        self.next_rtcp_at_us =
            Some(now_us + MAX_VIDEO_RTCP_INTERVAL_US * i64::from(10 + random_index(6)) / 10);
    }

    /// Returns `false` if there are too many ones stored.
    pub(crate) fn add_reference_time(&mut self, ssrc: u32, ntp: Ntp, now_us: i64) -> bool {
        self.remove_reference_time(ssrc);

        if self.reference_times.len() >= MAX_NUMBER_OF_RTCP_RECEIVER_REFERENCE_TIMES {
            return false;
        }

        self.reference_times.push(ReferenceTime {
            ssrc,
            compact_ntp: ntp.to_compact(),
            received_at_us: now_us,
        });

        true
    }

    pub(crate) fn remove_reference_time(&mut self, ssrc: u32) {
        self.reference_times.retain(|time| time.ssrc != ssrc);
    }

    /// Answers to the received Receiver Reference Times.
    pub(crate) fn dlrr_sub_blocks(&self, now_us: i64) -> Vec<rtcp::DlrrSubBlock> {
        self.reference_times
            .iter()
            .map(|time| rtcp::DlrrSubBlock {
                ssrc: time.ssrc,
                last_receiver_report: time.compact_ntp,
                delay_since_last_receiver_report: rtcp::delay_since_last_report(
                    now_us - time.received_at_us,
                ),
            })
            .collect()
    }

    pub(super) fn fill_stats(&mut self, stats: &mut TransportStats, now_us: i64) {
        let take = |calculator: &mut RtpRateCalculator| {
            (
                calculator.bytes(),
                super::to_bitrate(calculator.bitrate(now_us)),
            )
        };

        (stats.rtp_bytes_received, stats.recv_rtp_bitrate) = take(&mut self.received);
        (stats.rtp_bytes_sent, stats.send_rtp_bitrate) = take(&mut self.sent);
        (
            stats.retransmitted_rtp_bytes_received,
            stats.recv_retransmitted_rtp_bitrate,
        ) = take(&mut self.received_rtx);
        (
            stats.retransmitted_rtp_bytes_sent,
            stats.send_retransmitted_rtp_bitrate,
        ) = take(&mut self.sent_rtx);
        (
            stats.probation_rtp_bytes_sent,
            stats.send_probation_rtp_bitrate,
        ) = take(&mut self.sent_probation);
        stats.round_trip_time = self
            .rtt_calculator
            .last_rtt_ms()
            .map(|rtt_ms| rtt_ms as f64 / 1000.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_times_are_answered() {
        let mut media = Media::new();
        let ntp = Ntp {
            seconds: 0x0001_0002,
            fractions: 0x0003_0004,
        };

        for ssrc in 0..MAX_NUMBER_OF_RTCP_RECEIVER_REFERENCE_TIMES as u32 {
            assert!(media.add_reference_time(ssrc, Ntp::from_time_us(0), 0));
        }

        assert!(!media.add_reference_time(1000, ntp, 0));
        // The one of a known source is replaced.
        assert!(media.add_reference_time(5, ntp, 500_000));

        let sub_blocks = media.dlrr_sub_blocks(1_000_000);

        assert_eq!(
            sub_blocks.last(),
            Some(&rtcp::DlrrSubBlock {
                ssrc: 5,
                last_receiver_report: 0x0002_0003,
                delay_since_last_receiver_report: 32768,
            })
        );
        assert_eq!(
            sub_blocks.len(),
            MAX_NUMBER_OF_RTCP_RECEIVER_REFERENCE_TIMES
        );
    }
}
