//! What received and sent RTP streams have in common.

use crate::fbs::rtc::rtp as fbs;
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::rtcp::{self, SenderReport};
use crate::rtc::rtp::packet::Packet;
use crate::rtc::rtp::parameters::CodecMimeType;
use crate::utils::number::SeqNumber;
use crate::utils::time::Ntp;
use std::collections::VecDeque;

const MS_CLASS: &str = "RTC::RTP::RtpStream";

/// Largest jump forward in sequence number taken as a gap rather than as a restart of the stream.
const MAX_DROPOUT: u16 = 3000;
/// How far back a sequence number may be to be taken as reordered rather than as a restart.
const MAX_MISORDER: u16 = 1500;
/// Largest distance ahead of the highest sequence number that is not taken as reordered.
const MISORDER_START: u16 = u16::MAX - MAX_MISORDER + 1;
const RTP_SEQ_MOD: u32 = 1 << 16;
const SCORE_HISTOGRAM_LENGTH: usize = 24;

pub(crate) const MAX_SCORE: u8 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RtpStreamParams {
    pub(crate) encoding_idx: usize,
    pub(crate) ssrc: u32,
    pub(crate) payload_type: u8,
    pub(crate) mime_type: CodecMimeType,
    /// It cannot be 0.
    pub(crate) clock_rate: u32,
    /// Empty if there is not.
    pub(crate) rid: String,
    pub(crate) cname: String,
    /// Sender SSRC of the RTCP feedback about this stream (NACK, PLI and FIR).
    pub(crate) rtcp_sender_ssrc: u32,
    pub(crate) use_nack: bool,
    pub(crate) use_pli: bool,
    pub(crate) use_fir: bool,
    pub(crate) use_in_band_fec: bool,
    pub(crate) use_dtx: bool,
    pub(crate) spatial_layers: u8,
    pub(crate) temporal_layers: u8,
    /// Whether spatial layers only predict from each other on key frames, so each of them can be
    /// decoded without the ones below it.
    pub(crate) ksvc: bool,
}

impl RtpStreamParams {
    pub(crate) fn new(
        ssrc: u32,
        payload_type: u8,
        mime_type: CodecMimeType,
        clock_rate: u32,
    ) -> Self {
        Self {
            encoding_idx: 0,
            ssrc,
            payload_type,
            mime_type,
            clock_rate,
            rid: String::new(),
            cname: String::new(),
            rtcp_sender_ssrc: 0,
            use_nack: false,
            use_pli: false,
            use_fir: false,
            use_in_band_fec: false,
            use_dtx: false,
            spatial_layers: 1,
            temporal_layers: 1,
            ksvc: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RtxParams {
    pub(crate) payload_type: u8,
    pub(crate) ssrc: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScoreChange {
    pub(crate) score: u8,
    pub(crate) previous_score: u8,
}

/// Correspondence between wall clock and RTP timeline carried by a Sender Report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SenderReportMapping {
    pub(crate) ntp_us: i64,
    pub(crate) ts: u32,
}

/// Result of [`SequenceNumbers::update()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SeqUpdate {
    First,
    /// It is the new highest one, or the same one again.
    InOrder,
    Misordered,
    /// The other side restarted without telling it.
    Restarted,
    /// The packet must be ignored.
    Bad,
}

/// Sequence number state, as in RFC 3550 appendix A.1.
#[derive(Debug, Default)]
pub(super) struct SequenceNumbers {
    started: bool,
    max: u16,
    /// Shifted count of cycles.
    cycles: u32,
    base: u32,
    /// Packets expected before the last re-sync, so that the count goes on across it.
    expected_before_reset: u32,
    /// Last bad sequence number + 1.
    bad: Option<u16>,
}

impl SequenceNumbers {
    pub(super) fn update(&mut self, seq: u16) -> SeqUpdate {
        if !self.started {
            self.started = true;
            self.init(seq);

            return SeqUpdate::First;
        }

        let delta = seq.wrapping_sub(self.max);

        if delta < MAX_DROPOUT {
            if seq < self.max {
                self.cycles = self.cycles.wrapping_add(RTP_SEQ_MOD);
            }

            self.max = seq;

            SeqUpdate::InOrder
        } else if delta > MISORDER_START {
            SeqUpdate::Misordered
        } else if self.bad == Some(seq) {
            // Two sequential packets, so re-sync as if this was the first packet, without taking the
            // jump as packets lost.
            self.expected_before_reset = self.expected_packets();
            self.init(seq);

            SeqUpdate::Restarted
        } else {
            self.bad = Some(seq.wrapping_add(1));

            SeqUpdate::Bad
        }
    }

    fn init(&mut self, seq: u16) {
        self.base = u32::from(seq);
        self.max = seq;
        self.bad = None;
        self.cycles = 0;
    }

    /// Whether it is behind the highest one, and as far as to be taken as a bad one.
    pub(super) fn is_too_old(&self, seq: u16) -> bool {
        let delta = seq.wrapping_sub(self.max);

        self.is_behind(seq) && delta <= MISORDER_START
    }

    fn is_behind(&self, seq: u16) -> bool {
        seq.wrapping_sub(self.max) > 1 << 15
    }

    /// Whether it may be the one of a requested retransmission, however old, that is, whether it is
    /// not too far ahead.
    fn is_valid_recovered(&self, seq: u16) -> bool {
        seq.wrapping_sub(self.max) < MAX_DROPOUT || self.is_behind(seq)
    }

    pub(super) fn extended_highest(&self) -> u32 {
        self.cycles.wrapping_add(u32::from(self.max))
    }

    /// It wraps.
    pub(super) fn expected_packets(&self) -> u32 {
        self.expected_before_reset
            .wrapping_add(self.extended_highest())
            .wrapping_sub(self.base)
            .wrapping_add(1)
    }
}

/// Packets lost by a received stream, computed every time it is reported.
#[derive(Debug, Default)]
pub(super) struct ReceptionLoss {
    pub(super) packets_lost: i32,
    /// In the last interval, in units of 1/256.
    pub(super) fraction_lost: u8,
    expected_prior: u32,
    received_prior: u64,
}

impl ReceptionLoss {
    /// Closes the current interval and returns the number of packets that were expected in it, which
    /// may be negative.
    pub(super) fn update(&mut self, expected: u32, received: u64) -> i64 {
        // NOTE: The expected count wraps, so the received one is truncated to be compared with it. It
        // may be higher than the maximum of its type if the sender skips sequence numbers on purpose.
        self.packets_lost =
            i32::try_from(expected.saturating_sub(received as u32)).unwrap_or(i32::MAX);

        let expected_interval = i64::from(expected.wrapping_sub(self.expected_prior) as i32);
        let received_interval = received.wrapping_sub(self.received_prior) as i64;
        let lost_interval = expected_interval.saturating_sub(received_interval);

        self.expected_prior = expected;
        self.received_prior = received;
        self.fraction_lost = fraction_lost(lost_interval, expected_interval);

        expected_interval
    }
}

/// In units of 1/256.
pub(super) fn fraction_lost(lost: i64, expected: i64) -> u8 {
    if expected <= 0 || lost <= 0 {
        return 0;
    }

    // NOTE: A whole interval lost is 256, which does not fit.
    (lost.saturating_mul(256) / expected).min(255) as u8
}

/// What is needed from a received Sender Report to answer it in a report block.
#[derive(Debug, Clone, Copy)]
pub(super) struct SenderReportTiming {
    compact_ntp: u32,
    pub(super) received_at_us: i64,
}

impl SenderReportTiming {
    /// `None` if the sender has no wall clock.
    pub(super) fn new(report: &SenderReport, now_us: i64) -> Option<Self> {
        (report.ntp != Ntp::default()).then(|| Self {
            compact_ntp: report.ntp.to_compact(),
            received_at_us: now_us,
        })
    }

    /// LSR and DLSR.
    pub(super) fn answer(timing: Option<Self>, now_us: i64) -> (u32, u32) {
        timing.map_or((0, 0), |timing| {
            (
                timing.compact_ntp,
                rtcp::delay_since_last_report(now_us - timing.received_at_us),
            )
        })
    }
}

/// Round trip times measured in a stream.
#[derive(Debug, Default)]
pub(super) struct RttStats {
    last_us: Option<i64>,
    total_us: i64,
    measurements: u64,
}

impl RttStats {
    pub(super) fn add(&mut self, rtt_us: i64) {
        self.last_us = Some(rtt_us);
        self.total_us = self.total_us.saturating_add(rtt_us);
        self.measurements += 1;
    }

    /// In seconds.
    pub(super) fn last_secs(&self) -> Option<f64> {
        self.last_us.map(us_to_secs)
    }

    /// In seconds.
    pub(super) fn total_secs(&self) -> Option<f64> {
        self.measurements().map(|_| us_to_secs(self.total_us))
    }

    pub(super) fn measurements(&self) -> Option<u64> {
        Some(self.measurements).filter(|measurements| *measurements > 0)
    }
}

fn us_to_secs(time_us: i64) -> f64 {
    time_us as f64 / 1_000_000.0
}

/// Packets that still count as lost once the repaired ones are discounted. The more packets were
/// repaired and the more retransmissions were needed, the less they are discounted.
pub(super) fn discount_repaired(
    lost: u64,
    repaired: u64,
    retransmitted: u64,
    expected: u64,
) -> u64 {
    let repaired_ratio = repaired as f32 / expected as f32;
    let mut weight = f64::from(1.0 / (repaired_ratio + 1.0)).powf(4.0);

    if retransmitted > 0 {
        weight *= f64::from(repaired as f32 / retransmitted as f32);
    }

    (lost as f64 - repaired as f64 * weight) as u64
}

/// Score given the number of expected packets, which cannot be 0, and how many of them were lost.
pub(super) fn compute_score(lost: u64, expected: u64) -> u8 {
    let delivered_ratio = expected.saturating_sub(lost) as f32 / expected as f32;

    (f64::from(delivered_ratio).powf(4.0) * f64::from(MAX_SCORE)).round() as u8
}

/// Result of [`RtpStream::receive_packet()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AcceptedPacket {
    /// Whether it raises the highest sequence number seen, or is the first one. Late packets (reordered
    /// or retransmitted) do not, so they say nothing about the current state of the stream.
    pub(super) moves_stream_forward: bool,
    /// Whether the sequence numbers were re-synced to it.
    pub(super) restarted: bool,
}

/// Common state of [`super::rtp_stream_recv::RtpStreamRecv`] and
/// [`super::rtp_stream_send::RtpStreamSend`], which give read access to it.
#[derive(Debug)]
pub(crate) struct RtpStream {
    pub(super) params: RtpStreamParams,
    pub(super) rtx: Option<RtxParams>,
    pub(super) seqs: SequenceNumbers,
    /// Highest timestamp seen.
    pub(super) max_packet_ts: u32,
    /// When the packet with highest timestamp was seen.
    pub(super) max_packet_at_us: i64,
    /// When the media in such a packet was captured. Never known in received streams, since it is the
    /// Producer that tells it once the stream has processed the packet.
    pub(super) max_packet_capture_at_us: Option<i64>,
    /// In RTP timestamp units.
    pub(super) jitter: f32,
    pub(super) packets_discarded: u64,
    pub(super) nack_count: u64,
    pub(super) pli_count: u64,
    pub(super) fir_count: u64,
    pub(super) sender_report_mapping: Option<SenderReportMapping>,
    pub(super) rtt: RttStats,
    /// Of the last packet that carried it.
    pub(super) voice_activity: Option<bool>,
    score: u8,
    /// Last ones, being the newest at the end.
    scores: VecDeque<u8>,
}

impl RtpStream {
    pub(super) fn new(params: RtpStreamParams) -> Self {
        Self {
            params,
            rtx: None,
            seqs: SequenceNumbers::default(),
            max_packet_ts: 0,
            max_packet_at_us: 0,
            max_packet_capture_at_us: None,
            jitter: 0.0,
            packets_discarded: 0,
            nack_count: 0,
            pli_count: 0,
            fir_count: 0,
            sender_report_mapping: None,
            rtt: RttStats::default(),
            voice_activity: None,
            score: MAX_SCORE,
            scores: VecDeque::new(),
        }
    }

    pub(crate) fn dump(&self) -> fbs::RtpStreamDump {
        let params = &self.params;

        fbs::RtpStreamDump {
            params: Box::new(fbs::RtpStreamParams {
                encoding_idx: params.encoding_idx as u32,
                ssrc: params.ssrc,
                payload_type: params.payload_type,
                mime_type: params.mime_type.to_string(),
                clock_rate: params.clock_rate,
                rid: self.fbs_rid(),
                cname: params.cname.clone(),
                rtx_ssrc: self.rtx_ssrc(),
                rtx_payload_type: self.rtx_payload_type(),
                use_nack: params.use_nack,
                use_pli: params.use_pli,
                use_fir: params.use_fir,
                use_in_band_fec: params.use_in_band_fec,
                use_dtx: params.use_dtx,
                spatial_layers: params.spatial_layers,
                temporal_layers: params.temporal_layers,
            }),
            score: self.score,
        }
    }

    pub(crate) fn params(&self) -> &RtpStreamParams {
        &self.params
    }

    pub(crate) fn encoding_idx(&self) -> usize {
        self.params.encoding_idx
    }

    pub(crate) fn ssrc(&self) -> u32 {
        self.params.ssrc
    }

    pub(crate) fn payload_type(&self) -> u8 {
        self.params.payload_type
    }

    pub(crate) fn mime_type(&self) -> CodecMimeType {
        self.params.mime_type
    }

    pub(crate) fn clock_rate(&self) -> u32 {
        self.params.clock_rate
    }

    /// Empty if there is not.
    pub(crate) fn rid(&self) -> &str {
        &self.params.rid
    }

    pub(crate) fn cname(&self) -> &str {
        &self.params.cname
    }

    pub(crate) fn has_rtx(&self) -> bool {
        self.rtx.is_some()
    }

    pub(crate) fn rtx_ssrc(&self) -> Option<u32> {
        self.rtx.map(|rtx| rtx.ssrc)
    }

    pub(crate) fn rtx_payload_type(&self) -> Option<u8> {
        self.rtx.map(|rtx| rtx.payload_type)
    }

    pub(crate) fn spatial_layers(&self) -> u8 {
        self.params.spatial_layers
    }

    pub(crate) fn temporal_layers(&self) -> u8 {
        self.params.temporal_layers
    }

    pub(crate) fn packets_discarded(&self) -> u64 {
        self.packets_discarded
    }

    pub(crate) fn pli_count(&self) -> u64 {
        self.pli_count
    }

    pub(crate) fn fir_count(&self) -> u64 {
        self.fir_count
    }

    /// Last round trip time measured in this stream.
    pub(crate) fn rtt_us(&self) -> Option<i64> {
        self.rtt.last_us
    }

    /// Highest timestamp seen.
    pub(crate) fn max_packet_ts(&self) -> u32 {
        self.max_packet_ts
    }

    /// The one of the last Sender Report.
    pub(crate) fn sender_report_mapping(&self) -> Option<SenderReportMapping> {
        self.sender_report_mapping
    }

    pub(crate) fn score(&self) -> u8 {
        self.score
    }

    pub(super) fn fbs_rid(&self) -> Option<String> {
        Some(self.params.rid.clone()).filter(|rid| !rid.is_empty())
    }

    /// In seconds.
    pub(super) fn jitter_secs(&self) -> f64 {
        f64::from(self.jitter) / f64::from(self.params.clock_rate.max(1))
    }

    pub(super) fn set_rtx(&mut self, payload_type: u8, ssrc: u32) {
        debug_assert!(self.rtx.is_none(), "RTX already set");

        self.rtx = Some(RtxParams { payload_type, ssrc });
    }

    /// `None` if the packet must be ignored. If it is a requested retransmission it is validated as
    /// the ones recovered by RTX, since it may be far older than the allowed misorder but it is not
    /// the start of a restarted stream.
    pub(super) fn receive_packet(
        &mut self,
        packet: &Packet,
        is_requested_retransmission: bool,
        now_us: i64,
    ) -> Option<AcceptedPacket> {
        const FUNC: &str = "ReceiveStreamPacket";

        let (seq, ts) = (packet.sequence_number(), packet.timestamp());
        let previous_highest = self.seqs.extended_highest();
        let update = if is_requested_retransmission && self.seqs.started {
            if !self.validate_recovered_packet(packet) {
                return None;
            }

            SeqUpdate::Misordered
        } else {
            self.seqs.update(seq)
        };
        let must_update_ts = match update {
            SeqUpdate::First => true,
            // Likely caused by a prolonged inactivity of the Producer.
            SeqUpdate::InOrder if ts.is_lower_than(self.max_packet_ts) => {
                ms_debug_tag!(
                    Rtp,
                    FUNC,
                    "timestamp moved backwards, updating [ssrc:{}, seq:{seq}, old maxPacketTs:{}, new maxPacketTs:{ts}]",
                    packet.ssrc(),
                    self.max_packet_ts
                );

                true
            }
            SeqUpdate::InOrder | SeqUpdate::Misordered => ts.is_higher_than(self.max_packet_ts),
            SeqUpdate::Restarted => {
                ms_warn_tag!(
                    Rtp,
                    FUNC,
                    "too bad sequence number, re-syncing RTP [ssrc:{}, seq:{seq}]",
                    packet.ssrc()
                );

                true
            }
            SeqUpdate::Bad => {
                ms_warn_tag!(
                    Rtp,
                    FUNC,
                    "bad sequence number, ignoring packet [ssrc:{}, seq:{seq}]",
                    packet.ssrc()
                );
                self.packets_discarded += 1;

                return None;
            }
        };

        if must_update_ts {
            self.max_packet_ts = ts;
            self.max_packet_at_us = now_us;
            self.max_packet_capture_at_us = packet.capture_at_us();
        }

        let moves_stream_forward =
            update == SeqUpdate::First || self.seqs.extended_highest() != previous_highest;

        if moves_stream_forward {
            if let Some(level) = packet.ssrc_audio_level() {
                self.voice_activity = Some(level.voice);
            }
        }

        Some(AcceptedPacket {
            moves_stream_forward,
            restarted: update == SeqUpdate::Restarted,
        })
    }

    /// Returns whether the sequence number may be the one of a requested packet. It does not change the
    /// state of the sequence numbers, which only tells about the packets received in this SSRC.
    pub(super) fn validate_recovered_packet(&mut self, packet: &Packet) -> bool {
        let valid = self.seqs.is_valid_recovered(packet.sequence_number());

        if !valid {
            ms_warn_tag!(
                Rtx,
                "UpdateRecoveredSeq",
                "invalid packet [ssrc:{}, seq:{}]",
                packet.ssrc(),
                packet.sequence_number()
            );
            self.packets_discarded += 1;
        }

        valid
    }

    /// Also forgets the previous scores.
    pub(super) fn reset_score(&mut self, score: u8) -> Option<ScoreChange> {
        self.scores.clear();

        self.set_score(score)
    }

    /// The new effective score is the average of the last ones, whose weight goes from 1 for the oldest
    /// one up to their number for the newest one.
    pub(super) fn update_score(&mut self, score: u8) -> Option<ScoreChange> {
        if self.scores.len() == SCORE_HISTOGRAM_LENGTH {
            self.scores.pop_front();
        }

        self.scores.push_back(score);

        let (total, weights) =
            (1u32..)
                .zip(&self.scores)
                .fold((0, 0), |(total, weights), (weight, score)| {
                    (total + weight * u32::from(*score), weights + weight)
                });
        let change = self.set_score((f64::from(total) / f64::from(weights)).round() as u8);

        if let Some(change) = change {
            ms_debug_tag!(
                Score,
                "UpdateScore",
                "[added score:{score}, previous computed score:{}, new computed score:{}]",
                change.previous_score,
                change.score
            );
        }

        change
    }

    fn set_score(&mut self, score: u8) -> Option<ScoreChange> {
        let previous_score = std::mem::replace(&mut self.score, score);

        (score != previous_score).then_some(ScoreChange {
            score,
            previous_score,
        })
    }
}
