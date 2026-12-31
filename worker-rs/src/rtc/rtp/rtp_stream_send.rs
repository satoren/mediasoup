//! RTP stream sent by a Consumer.

use super::consumer_mapping::ConsumerMapping;
use super::retransmission_buffer::{Item, RetransmissionBuffer, RetransmissionBufferParams};
use super::rtp_rate_calculator::{self, RtpRateCalculator};
use super::rtp_stream::{
    compute_score, discount_repaired, fraction_lost, RtpStream, RtpStreamParams, ScoreChange,
    SenderReportMapping, MAX_SCORE,
};
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::bwe::retransmission_limiter::RetransmissionLimiter;
use crate::rtc::rtcp::{self, Nack, ReportBlock, SenderReport};
use crate::rtc::rtp::codecs::Encoder;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::rtp::parameters::MediaKind;
use crate::rtc::stats::Stats;
use crate::types::{OutboundRtpStats, RemoteInboundRtpStats};
use crate::utils::crypto;
use crate::utils::time::{self, Ntp};
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::ops::Deref;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::RTP::RtpStreamSend";

pub(crate) const MAX_RETRANSMISSION_DELAY_FOR_VIDEO_US: i64 = 4_000_000;
pub(crate) const MAX_RETRANSMISSION_DELAY_FOR_AUDIO_US: i64 = 2_000_000;
const RETRANSMISSION_BUFFER_MAX_ITEMS: usize = 3000;
const RETRANSMISSION_BUFFER_ABSOLUTE_MAX_ITEMS: usize = 9600;
const RETRANSMISSION_BUFFER_MIN_RETENTION_US: i64 = 1_000_000;
const DEFAULT_RTT_US: i64 = 100_000;
const RETRANSMISSION_INTERVAL_US: i64 = 10_000;
const MAX_RETRANSMITTED_PACKETS_PER_ITERATION: usize = 2;
/// How old the last sent packet may be to still send Sender Reports. It is longer than the interval
/// between packets of any stream that has not stopped, such as screen sharing at 1 fps.
const MAX_SENDER_REPORT_REFERENCE_AGE_US: i64 = 2_000_000;
/// How many sequence numbers never sent are remembered. They are only removed by Receiver Reports,
/// which may never come. It is close to 4 seconds of a 5 Mbps video.
const MAX_UNSENT_SEQS: usize = 2000;

/// Packets lost and expected in the interval between the previous report and this one, counting only
/// what this link is responsible for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Loss {
    /// Between 0 and the expected ones. In the RTX stream it is negative if packets already counted as
    /// lost arrived later.
    pub(crate) lost_packets: i64,
    /// Without those that were never sent.
    pub(crate) expected_packets: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ReceiverReportResult {
    /// `None` if the report does not measure any interval.
    pub(crate) loss: Option<Loss>,
    /// Round trip time just measured, if any.
    pub(crate) rtt_us: Option<i64>,
    pub(crate) score_change: Option<ScoreChange>,
}

/// Packets and bytes with and without headers and padding.
#[derive(Debug, Default)]
struct Traffic {
    packets: u64,
    payload_bytes: u64,
    header_bytes: u64,
}

impl Traffic {
    fn add(&mut self, packet: &Packet) {
        self.packets += 1;
        self.payload_bytes += packet.payload_len() as u64;
        self.header_bytes += (packet.len() - packet.payload_len()) as u64;
    }
}

/// What is needed to measure the loss of the packets sent.
#[derive(Debug)]
struct SendLoss {
    /// Sequence numbers are unwrapped, so that they can be compared with the ones in the reports.
    unwrapper: Unwrapper<u16>,
    /// Those that were skipped and will never be sent, since the Producer did not receive them.
    unsent_seqs: BTreeSet<i64>,
    /// Highest one sent, and the highest one in the previous report. The latter starts at the one before
    /// the first one sent.
    seqs: Option<(i64, i64)>,
    /// The one in the previous report. `None` if the numbering was restarted since then: the remote
    /// endpoint counts them over the whole session, so the next report can only be the new reference.
    total_lost: Option<i32>,
}

impl SendLoss {
    fn new() -> Self {
        Self {
            unwrapper: Unwrapper::default(),
            unsent_seqs: BTreeSet::new(),
            seqs: None,
            total_lost: Some(0),
        }
    }

    fn reset(&mut self) {
        *self = Self {
            total_lost: None,
            ..Self::new()
        };
    }

    fn packet_sent(&mut self, seq: u16) {
        let seq = self.unwrapper.unwrap(seq);
        let Some((highest_seq, _)) = &mut self.seqs else {
            self.seqs = Some((seq, seq - 1));

            return;
        };

        // It arrived late.
        if seq <= *highest_seq {
            self.unsent_seqs.remove(&seq);

            return;
        }

        // Whatever was skipped was lost before reaching this stream. Take just the newest ones.
        self.unsent_seqs
            .extend((*highest_seq + 1).max(seq - MAX_UNSENT_SEQS as i64)..seq);
        *highest_seq = seq;

        while self.unsent_seqs.len() > MAX_UNSENT_SEQS {
            self.unsent_seqs.pop_first();
        }
    }

    /// `None` if the report does not measure any interval.
    fn receive_report_block(&mut self, report_block: &ReportBlock) -> Option<Loss> {
        let (highest_seq, last_seq) = self.seqs?;
        // NOTE: The remote endpoint counts cycles since the first packet that it received, so only the
        // 16 bits in the packets can be used.
        let seq = self
            .unwrapper
            .peek_unwrap(report_block.extended_highest_seq as u16);
        // NOTE: Duplicated packets make it negative.
        let total_lost = report_block.total_lost.max(0);

        // Ignore reordered reports, and those about packets that were never sent, which would make the
        // following ones look like reordered.
        if seq <= last_seq || seq > highest_seq {
            return None;
        }

        // The remote endpoint also counts as lost those never sent.
        let unsent = self.unsent_seqs.range(last_seq + 1..=seq).count() as i64;

        self.unsent_seqs = self.unsent_seqs.split_off(&(seq + 1));
        self.seqs = Some((highest_seq, seq));

        let last_total_lost = self.total_lost.replace(total_lost)?;
        let expected_packets = seq - last_seq - unsent;
        let lost_packets = i64::from(total_lost) - i64::from(last_total_lost) - unsent;

        Some(Loss {
            // NOTE: It is negative if packets already counted as lost arrived later. They may have been
            // lost before reaching this stream, so ignore them.
            lost_packets: lost_packets.clamp(0, expected_packets),
            expected_packets,
        })
    }
}

/// What is needed to measure the loss of the RTX packets sent.
#[derive(Debug, Default)]
struct RtxSendLoss {
    unwrapper: Unwrapper<u16>,
    /// Highest one in the previous report, unwrapped. It starts at the one before the first one sent.
    last_seq: Option<i64>,
    total_lost: i32,
}

impl RtxSendLoss {
    fn packet_sent(&mut self, seq: u16) {
        let seq = self.unwrapper.unwrap(seq);

        self.last_seq.get_or_insert(seq - 1);
    }

    fn receive_report_block(&mut self, report_block: &ReportBlock) -> Option<Loss> {
        let last_seq = self.last_seq?;
        let seq = self
            .unwrapper
            .peek_unwrap(report_block.extended_highest_seq as u16);

        // Ignore reordered reports.
        if seq <= last_seq {
            return None;
        }

        let expected_packets = seq - last_seq;
        let lost_packets = i64::from(report_block.total_lost) - i64::from(self.total_lost);

        self.last_seq = Some(seq);
        self.total_lost = report_block.total_lost;

        Some(Loss {
            lost_packets: lost_packets.min(expected_packets),
            expected_packets,
        })
    }
}

/// Packets that are retransmitted on request.
#[derive(Debug)]
struct Retransmitter {
    buffer: RetransmissionBuffer,
    /// Sequence numbers requested and not retransmitted yet.
    pending: VecDeque<u16>,
    /// Same ones, to find them.
    pending_set: HashSet<u16>,
    timer_us: Option<i64>,
}

impl Retransmitter {
    fn new(kind: MediaKind, ssrc: u32, clock_rate: u32) -> Self {
        Self {
            buffer: RetransmissionBuffer::new(RetransmissionBufferParams {
                ssrc,
                max_items: RETRANSMISSION_BUFFER_MAX_ITEMS,
                absolute_max_items: RETRANSMISSION_BUFFER_ABSOLUTE_MAX_ITEMS,
                min_retention_us: RETRANSMISSION_BUFFER_MIN_RETENTION_US,
                max_retransmission_delay_us: match kind {
                    MediaKind::Video => MAX_RETRANSMISSION_DELAY_FOR_VIDEO_US,
                    MediaKind::Audio => MAX_RETRANSMISSION_DELAY_FOR_AUDIO_US,
                },
                clock_rate,
            }),
            pending: VecDeque::new(),
            pending_set: HashSet::new(),
            timer_us: None,
        }
    }

    fn clear(&mut self) {
        self.buffer.clear();
        self.pending.clear();
        self.pending_set.clear();
        self.timer_us = None;
    }

    fn request(&mut self, seq: u16) {
        if self.pending_set.insert(seq) {
            self.pending.push_back(seq);
        }
    }

    /// Takes pending retransmissions until finding one that must be done. Returns the packet, whose RTX
    /// encoding is up to the caller, and whether it is its first retransmission.
    fn next(
        &mut self,
        rtt_us: i64,
        limiter: &mut Option<&mut RetransmissionLimiter>,
        now_us: i64,
    ) -> Option<(Packet, bool)> {
        while let Some(seq) = self.pending.pop_front() {
            self.pending_set.remove(&seq);

            // It may have been requested again before the previous retransmission arrived.
            if self
                .buffer
                .resent_at_us(seq)
                .is_some_and(|resent_at_us| now_us - resent_at_us <= rtt_us)
            {
                ms_debug_tag!(
                    Rtx,
                    "RetransmitPendingPackets",
                    "ignoring retransmission for a packet already resent in the last RTT ms [seq:{seq}, rtt:{} ms]",
                    rtt_us / 1000
                );

                continue;
            }

            let Some(len) = self.buffer.packet_len(seq, now_us) else {
                continue;
            };

            // It will be requested again if it is still useful by then.
            if limiter
                .as_mut()
                .is_some_and(|limiter| !limiter.try_retransmit(len))
            {
                continue;
            }

            if let Some(retransmission) = self.buffer.resend(seq, now_us) {
                return Some(retransmission);
            }
        }

        None
    }
}

#[derive(Debug)]
pub(crate) struct RtpStreamSend {
    stream: RtpStream,
    /// Empty if there is not.
    mid: String,
    mapping: Option<Rc<ConsumerMapping>>,
    /// `None` if NACK is not used.
    retransmitter: Option<Retransmitter>,
    /// Last one sent.
    rtx_seq: u16,
    /// Retransmissions not included.
    traffic: Traffic,
    transmission: RtpRateCalculator,
    /// Retransmissions, sent in the RTX stream or in this one if there is no RTX. In the former case the
    /// payload includes the original sequence number.
    retransmissions: Traffic,
    /// Packets retransmitted at least once.
    packets_repaired: u64,
    /// Packets that the socket did not take, retransmissions included.
    discarded_on_send: Traffic,
    /// When the last packet was sent, whether it was a retransmission or not.
    last_packet_at_us: Option<i64>,
    /// Values in the last computation of the score.
    prior_retransmitted: u64,
    prior_repaired: u64,
    send_loss: SendLoss,
    rtx_send_loss: RtxSendLoss,
    packets_lost: i32,
    fraction_lost: u8,
    remote_packets_received: u64,
    receiver_reports_count: u64,
}

/// Read access to what it has in common with the received streams.
impl Deref for RtpStreamSend {
    type Target = RtpStream;

    fn deref(&self) -> &RtpStream {
        &self.stream
    }
}

impl RtpStreamSend {
    /// `mid` and `mapping` are applied to retransmitted packets. The Consumer does it with the remaining
    /// ones.
    pub(crate) fn new(
        params: RtpStreamParams,
        mid: Option<&str>,
        mapping: Option<Rc<ConsumerMapping>>,
    ) -> Self {
        Self {
            retransmitter: params.use_nack.then(|| {
                Retransmitter::new(params.mime_type.kind(), params.ssrc, params.clock_rate)
            }),
            stream: RtpStream::new(params),
            mid: mid.unwrap_or_default().to_owned(),
            mapping,
            rtx_seq: 0,
            traffic: Traffic::default(),
            transmission: RtpRateCalculator::new(true, rtp_rate_calculator::DEFAULT_WINDOW_US),
            retransmissions: Traffic::default(),
            packets_repaired: 0,
            discarded_on_send: Traffic::default(),
            last_packet_at_us: None,
            prior_retransmitted: 0,
            prior_repaired: 0,
            send_loss: SendLoss::new(),
            rtx_send_loss: RtxSendLoss::default(),
            packets_lost: 0,
            fraction_lost: 0,
            remote_packets_received: 0,
            receiver_reports_count: 0,
        }
    }

    /// It must be called once at most.
    pub(crate) fn set_rtx(&mut self, payload_type: u8, ssrc: u32) {
        self.stream.set_rtx(payload_type, ssrc);
        self.rtx_seq = crypto::random_u32() as u16;
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.retransmitter.as_ref()?.timer_us
    }

    /// Returns the packets to be sent.
    #[must_use]
    /// `limiter` is `None` if there is no estimation of the bandwidth.
    pub(crate) fn handle_timeout(
        &mut self,
        limiter: Option<&mut RetransmissionLimiter>,
        now_us: i64,
    ) -> Vec<Packet> {
        match &mut self.retransmitter {
            Some(retransmitter) if retransmitter.timer_us.is_some_and(|it| it <= now_us) => {
                retransmitter.timer_us = None;

                self.retransmit_pending_packets(limiter, now_us)
            }
            _ => Vec::new(),
        }
    }

    /// Takes a packet that is about to be sent, along with the one received by the Producer and how the
    /// payload of the latter was rewritten, to be able to retransmit it. Returns `false` if it must not
    /// be sent.
    #[must_use]
    pub(crate) fn receive_packet(
        &mut self,
        packet: &Packet,
        original: &Rc<Packet>,
        encoder: Option<Encoder>,
        now_us: i64,
    ) -> bool {
        debug_assert_eq!(packet.ssrc(), self.ssrc());

        let Some(accepted) = self.stream.receive_packet(packet, false, now_us) else {
            return false;
        };

        if accepted.restarted {
            self.sequence_number_reset();
        }

        self.send_loss.packet_sent(packet.sequence_number());

        if let Some(retransmitter) = &mut self.retransmitter {
            // Do not send it again, since the receiver would fail to decrypt it. It would then be
            // considered as not received in the transport feedback, which affects the BWE.
            if retransmitter.buffer.contains(packet.sequence_number()) {
                return false;
            }

            // NOTE: It is sent even if it cannot be stored.
            retransmitter
                .buffer
                .insert(Item::new(packet, original, encoder, now_us));
        }

        self.traffic.add(packet);
        self.transmission
            .update(packet.len(), packet.payload_len(), now_us);
        self.last_packet_at_us = Some(now_us);

        true
    }

    /// The socket did not take a packet of this stream or a retransmission, whose payload has the given
    /// length.
    pub(crate) fn packet_discarded_on_send(&mut self, payload_len: usize) {
        self.discarded_on_send.packets += 1;
        self.discarded_on_send.payload_bytes += payload_len as u64;
    }

    /// Returns the packets to be sent.
    #[must_use]
    /// See [`Self::handle_timeout()`] about `limiter`.
    pub(crate) fn receive_nack(
        &mut self,
        nack: &Nack,
        limiter: Option<&mut RetransmissionLimiter>,
        now_us: i64,
    ) -> Vec<Packet> {
        self.stream.nack_count += 1;

        let Some(retransmitter) = &mut self.retransmitter else {
            ms_warn_tag!(Rtx, "ReceiveRtcpNackPacket", "NACK not supported");

            return Vec::new();
        };

        for seq in nack.items.iter().flat_map(|item| item.sequence_numbers()) {
            retransmitter.request(seq);
        }

        // Otherwise the next iteration is already scheduled.
        if retransmitter.timer_us.is_some() {
            return Vec::new();
        }

        self.retransmit_pending_packets(limiter, now_us)
    }

    /// Retransmits some of the pending packets and schedules the next iteration if there are more.
    fn retransmit_pending_packets(
        &mut self,
        mut limiter: Option<&mut RetransmissionLimiter>,
        now_us: i64,
    ) -> Vec<Packet> {
        let rtt_us = self.rtt_us().unwrap_or(DEFAULT_RTT_US);
        let mut packets = Vec::new();

        while packets.len() < MAX_RETRANSMITTED_PACKETS_PER_ITERATION {
            let Some((mut packet, is_first)) = self
                .retransmitter
                .as_mut()
                .and_then(|retransmitter| retransmitter.next(rtt_us, &mut limiter, now_us))
            else {
                break;
            };

            if let Some(mapping) = &self.mapping {
                mapping.apply(&mut packet);
            }

            if !self.mid.is_empty() {
                packet.update_mid(&self.mid);
            }

            if let Some(rtx) = self.stream.rtx {
                let rtx_seq = self.rtx_seq.wrapping_add(1);

                // NOTE: It always fits, since the Producer discards packets for which it would not.
                if !packet.rtx_encode(rtx.payload_type, rtx.ssrc, rtx_seq) {
                    continue;
                }

                self.rtx_seq = rtx_seq;
                self.rtx_send_loss.packet_sent(rtx_seq);
            }

            self.retransmissions.add(&packet);
            self.packets_repaired += u64::from(is_first);
            self.last_packet_at_us = Some(now_us);
            packets.push(packet);
        }

        if let Some(retransmitter) = &mut self.retransmitter {
            if !retransmitter.pending.is_empty() {
                retransmitter.timer_us = Some(now_us + RETRANSMISSION_INTERVAL_US);
            }
        }

        packets
    }

    pub(crate) fn receive_pli(&mut self) {
        self.stream.pli_count += 1;
    }

    pub(crate) fn receive_fir(&mut self) {
        self.stream.fir_count += 1;
    }

    pub(crate) fn receive_report_block(
        &mut self,
        report_block: &ReportBlock,
        now_us: i64,
        ntp_offset_us: i64,
    ) -> ReceiverReportResult {
        let rtt_us = rtcp::round_trip_time_us(
            Ntp::from_time_us(now_us + ntp_offset_us),
            report_block.last_sender_report,
            report_block.delay_since_last_sender_report,
        );

        if let Some(rtt_us) = rtt_us {
            self.stream.rtt.add(rtt_us);
        }

        self.stream.jitter = report_block.jitter as f32;
        self.receiver_reports_count += 1;

        let loss = self.send_loss.receive_report_block(report_block);

        if let Some(loss) = loss {
            self.packets_lost = i64::from(self.packets_lost)
                .saturating_add(loss.lost_packets)
                .min(i64::from(i32::MAX)) as i32;
            self.fraction_lost = fraction_lost(loss.lost_packets, loss.expected_packets);
            self.remote_packets_received +=
                (loss.expected_packets - loss.lost_packets).unsigned_abs();
        }

        ReceiverReportResult {
            loss,
            rtt_us,
            score_change: self.update_score(loss),
        }
    }

    /// Returns what the RTX stream lost since the previous report about it, or `None` if it does not
    /// measure any interval.
    pub(crate) fn receive_rtx_report_block(&mut self, report_block: &ReportBlock) -> Option<Loss> {
        self.rtx_send_loss.receive_report_block(report_block)
    }

    /// Whether any packet was sent recently enough to tell where the RTP timeline is now.
    pub(crate) fn has_sender_report(&self, now_us: i64) -> bool {
        self.traffic.packets > 0
            && now_us - self.stream.max_packet_at_us <= MAX_SENDER_REPORT_REFERENCE_AGE_US
    }

    /// `None` if [`Self::has_sender_report()`] is not satisfied. Its SDES chunk must have
    /// [`RtpStream::cname()`].
    pub(crate) fn sender_report(
        &mut self,
        now_us: i64,
        ntp_offset_us: i64,
    ) -> Option<SenderReport> {
        if !self.has_sender_report(now_us) {
            return None;
        }

        let stream = &self.stream;
        let ntp_us = now_us + ntp_offset_us;
        // Based on when the media was captured, if known. It is an estimation, so it may be ahead of now.
        let reference_us = stream
            .max_packet_capture_at_us
            .unwrap_or(stream.max_packet_at_us);
        let diff_us = now_us.saturating_sub(reference_us).max(0);
        let diff_ts = i128::from(diff_us) * i128::from(stream.clock_rate()) / 1_000_000;
        let rtp_timestamp = stream.max_packet_ts.wrapping_add(diff_ts as u32);
        let (mut packets, mut octets) = (self.traffic.packets, self.traffic.payload_bytes);

        // Otherwise they are sent in other stream.
        if !stream.has_rtx() {
            packets += self.retransmissions.packets;
            octets += self.retransmissions.payload_bytes;
        }

        let report = SenderReport {
            ssrc: stream.ssrc(),
            ntp: Ntp::from_time_us(ntp_us),
            rtp_timestamp,
            // NOTE: They are meant to wrap.
            packet_count: packets as u32,
            octet_count: octets as u32,
            report_blocks: Vec::new(),
        };

        self.stream.sender_report_mapping = Some(SenderReportMapping {
            ntp_us,
            ts: rtp_timestamp,
        });

        Some(report)
    }

    pub(crate) fn pause(&mut self) {
        if let Some(retransmitter) = &mut self.retransmitter {
            retransmitter.clear();
        }

        // NOTE: The numbering goes on once it is resumed, so keep what the next Receiver Report is
        // compared with.
        self.stream.jitter = 0.0;
        self.fraction_lost = 0;
    }

    /// Forgets everything related with the previous numbering.
    fn sequence_number_reset(&mut self) {
        if let Some(retransmitter) = &mut self.retransmitter {
            retransmitter.clear();
        }

        self.send_loss.reset();
        // NOTE: The total of packets lost is a count over the whole life of the stream.
        self.fraction_lost = 0;
    }

    /// Of everything sent, retransmissions not included.
    pub(crate) fn bitrate(&mut self, now_us: i64) -> i64 {
        self.transmission.bitrate(now_us).unwrap_or(0)
    }

    /// In the interval of the last Receiver Report, in units of 1/256.
    pub(crate) fn fraction_lost(&self) -> u8 {
        self.fraction_lost
    }

    #[cfg(test)]
    pub(crate) fn packets_lost(&self) -> i32 {
        self.packets_lost
    }

    /// Used when the Consumer switches to other stream, which has nothing to do with the previous
    /// scores.
    pub(crate) fn reset_score(&mut self, score: u8) -> Option<ScoreChange> {
        self.stream.reset_score(score)
    }

    fn update_score(&mut self, loss: Option<Loss>) -> Option<ScoreChange> {
        let retransmitted = self.retransmissions.packets - self.prior_retransmitted;
        let repaired = self.packets_repaired - self.prior_repaired;

        // NOTE: Even if there is no loss to tell, so that the next interval is not longer than its loss.
        self.prior_retransmitted = self.retransmissions.packets;
        self.prior_repaired = self.packets_repaired;

        let loss = loss?;
        let expected = loss.expected_packets.unsigned_abs();
        let mut lost = loss.lost_packets.unsigned_abs();
        let score = if expected == 0 {
            MAX_SCORE
        } else {
            // Without RTX the remote endpoint counts repaired packets as received.
            if self.has_rtx() {
                lost = discount_repaired(lost, repaired.min(lost), retransmitted, expected);
            }

            compute_score(lost, expected)
        };

        self.stream.update_score(score)
    }

    /// Returns the outbound-rtp stats and, once a Receiver Report has been received, the
    /// remote-inbound-rtp ones.
    ///
    /// `timestamp` are milliseconds since the Unix epoch, `active` whether the Consumer is sending the
    /// stream, and `scalability_mode` the one of its encoding, which is ignored in audio streams.
    pub(crate) fn stats(
        &mut self,
        now_us: i64,
        timestamp: i64,
        transport_stats_id: &str,
        codec_stats_id: &str,
        active: bool,
        scalability_mode: &str,
    ) -> Vec<Stats> {
        let send_bitrate = self.bitrate(now_us).unsigned_abs();
        let ssrc = self.ssrc();
        let kind = self.mime_type().kind();
        let outbound_id = format!("outbound-rtp-{ssrc}");
        let remote_inbound_id = format!("remote-inbound-rtp-{ssrc}");
        let remote_inbound = (self.receiver_reports_count > 0).then(|| RemoteInboundRtpStats {
            id: remote_inbound_id.clone(),
            timestamp,
            transport_id: transport_stats_id.to_owned(),
            codec_id: codec_stats_id.to_owned(),
            ssrc,
            kind,
            local_id: outbound_id.clone(),
            packets_received: self.remote_packets_received,
            packets_lost: self.packets_lost.into(),
            fraction_lost: f64::from(self.fraction_lost) / 256.0,
            reports_received: self.receiver_reports_count,
            jitter: self.jitter_secs(),
            round_trip_time: self.stream.rtt.last_secs(),
            total_round_trip_time: self.stream.rtt.total_secs(),
            round_trip_time_measurements: self.stream.rtt.measurements(),
        });
        let outbound = OutboundRtpStats {
            id: outbound_id,
            timestamp,
            transport_id: transport_stats_id.to_owned(),
            codec_id: codec_stats_id.to_owned(),
            ssrc,
            kind,
            remote_id: remote_inbound.is_some().then_some(remote_inbound_id),
            mid: Some(self.mid.clone()).filter(|mid| !mid.is_empty()),
            rid: self.rid_to_expose(),
            rtx_ssrc: self.rtx_ssrc(),
            active,
            scalability_mode: (kind != MediaKind::Audio).then(|| scalability_mode.to_owned()),
            last_packet_sent_timestamp: self
                .last_packet_at_us
                .map(|at_us| timestamp - time::us_to_ms(now_us - at_us)),
            voice_activity_flag: self.stream.voice_activity,
            packets_sent: self.traffic.packets + self.retransmissions.packets,
            bytes_sent: self.traffic.payload_bytes + self.retransmissions.payload_bytes,
            header_bytes_sent: self.traffic.header_bytes + self.retransmissions.header_bytes,
            retransmitted_packets_sent: self.retransmissions.packets,
            retransmitted_bytes_sent: self.retransmissions.payload_bytes,
            packets_discarded_on_send: self.discarded_on_send.packets,
            bytes_discarded_on_send: self.discarded_on_send.payload_bytes,
            nack_count: self.stream.nack_count,
            pli_count: self.pli_count(),
            fir_count: self.fir_count(),
            score: self.score(),
            send_bitrate,
        };

        std::iter::once(Stats::OutboundRtp(outbound))
            .chain(remote_inbound.map(Stats::RemoteInboundRtp))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::rtcp::NackItem;
    use crate::rtc::rtp::codecs::test_utils::L1T2_KEY_FRAME;
    use crate::rtc::rtp::codecs::{
        CodecKind, EncodingContext, EncodingContextParams, ParsingContext,
    };
    use crate::rtc::rtp::packet::Extension;
    use crate::rtc::rtp::parameters::RtpHeaderExtensionUri;

    const NOW_US: i64 = 1_000_000;
    const SSRC: u32 = 1111;
    const RTX_SSRC: u32 = 2222;
    const TS: u32 = 1_533_790_901;

    fn params() -> RtpStreamParams {
        RtpStreamParams {
            use_nack: true,
            ..RtpStreamParams::new(SSRC, 123, "video/VP8".parse().unwrap(), 90000)
        }
    }

    fn packet(seq: u16, timestamp: u32) -> Packet {
        let mut packet = Packet::new();

        packet.set_payload_type(123);
        packet.set_ssrc(SSRC);
        packet.set_sequence_number(seq);
        packet.set_timestamp(timestamp);
        packet
    }

    fn nack(items: &[(u16, u16)]) -> Nack {
        Nack {
            sender_ssrc: 0,
            media_ssrc: SSRC,
            items: items
                .iter()
                .map(|(packet_id, lost_packet_bitmask)| NackItem {
                    packet_id: *packet_id,
                    lost_packet_bitmask: *lost_packet_bitmask,
                })
                .collect(),
        }
    }

    struct TestStream {
        stream: RtpStreamSend,
        now_us: i64,
    }

    impl TestStream {
        fn new(params: RtpStreamParams) -> Self {
            Self {
                stream: RtpStreamSend::new(params, None, None),
                now_us: NOW_US,
            }
        }

        fn with_rtx() -> Self {
            let mut stream = Self::new(params());

            stream.stream.set_rtx(96, RTX_SSRC);
            stream
        }

        fn send(&mut self, packet: &Packet) -> bool {
            self.stream
                .receive_packet(packet, &Rc::new(packet.clone()), None, self.now_us)
        }

        fn send_all(&mut self, seqs: impl IntoIterator<Item = u16>) {
            for seq in seqs {
                self.send(&packet(seq, 1000));
            }
        }

        /// Sequence numbers sent right away and in each following iteration.
        fn retransmissions(&mut self, items: &[(u16, u16)]) -> Vec<Vec<u16>> {
            let mut packets = self.stream.receive_nack(&nack(items), None, self.now_us);
            let mut iterations = Vec::new();

            loop {
                iterations.push(packets.iter().map(Packet::sequence_number).collect());

                let Some(timeout_us) = self.stream.next_timeout() else {
                    return iterations;
                };

                assert_eq!(timeout_us, self.now_us + 10_000);
                assert!(self.stream.handle_timeout(None, timeout_us - 1).is_empty());
                self.now_us = timeout_us;
                packets = self.stream.handle_timeout(None, timeout_us);
            }
        }

        fn receive_report(&mut self, highest_seq: u16, total_lost: i32) -> Option<(i64, i64)> {
            self.stream
                .receive_report_block(&report_block(highest_seq, total_lost), self.now_us, 0)
                .loss
                .map(|loss| (loss.lost_packets, loss.expected_packets))
        }

        fn receive_rtx_report(&mut self, highest_seq: u16, total_lost: i32) -> Option<(i64, i64)> {
            self.stream
                .receive_rtx_report_block(&report_block(highest_seq, total_lost))
                .map(|loss| (loss.lost_packets, loss.expected_packets))
        }

        fn sender_report(&mut self) -> SenderReport {
            self.stream.sender_report(self.now_us, 0).unwrap()
        }
    }

    fn report_block(highest_seq: u16, total_lost: i32) -> ReportBlock {
        ReportBlock {
            ssrc: SSRC,
            total_lost,
            // The cycles are not related with ours.
            extended_highest_seq: 0x0007_0000 | u32::from(highest_seq),
            ..Default::default()
        }
    }

    #[test]
    fn retransmissions_are_the_packets_sent() {
        let mut stream = TestStream::new(params());
        let packets = [
            packet(21006, TS),
            packet(21007, TS),
            packet(21008, TS + 3000),
            packet(21009, TS + 3000),
            packet(21010, TS + 6000),
        ]
        .map(|mut packet| {
            packet.set_marker(packet.sequence_number() % 2 == 1);
            packet
        });

        for (index, is_sent) in [
            (0, true),
            (2, true),
            (1, true),
            (2, false),
            (3, true),
            (4, true),
            (4, false),
        ] {
            assert_eq!(stream.send(&packets[index]), is_sent);
        }

        let mut retransmitted = stream
            .stream
            .receive_nack(&nack(&[(21006, 0b1111)]), None, NOW_US);

        assert_eq!(retransmitted.len(), 2);
        // It is already scheduled.
        assert!(stream
            .stream
            .receive_nack(&nack(&[(21008, 0)]), None, NOW_US)
            .is_empty());

        for count in [2, 1] {
            let timeout_us = stream.stream.next_timeout().unwrap();
            let packets = stream.stream.handle_timeout(None, timeout_us);

            assert_eq!(packets.len(), count);
            retransmitted.extend(packets);
        }

        assert_eq!(stream.stream.next_timeout(), None);
        assert!(packets
            .iter()
            .zip(&retransmitted)
            .all(|(sent, retransmitted)| sent.data() == retransmitted.data()));
        assert!(retransmitted.iter().all(|packet| !packet.is_rtx()));
    }

    #[test]
    fn requests_without_nack() {
        let mut stream = TestStream::new(RtpStreamParams {
            use_nack: false,
            ..params()
        });

        stream.send_all(1..=5);
        // Duplicated ones are not detected.
        assert!(stream.send(&packet(5, 1000)));
        assert_eq!(stream.retransmissions(&[(1, 0b1111)]), [[0; 0]]);
    }

    #[test]
    fn requested_packets_are_queued_once() {
        let mut stream = TestStream::new(params());

        stream.send_all([1, 3, 4, 5]);
        // Those not found do not count.
        assert_eq!(
            stream.retransmissions(&[(1, 0b111)]),
            [&[1, 3][..], &[4][..]]
        );

        let mut stream = TestStream::new(params());

        stream.send_all(1..=5);
        assert_eq!(
            stream.retransmissions(&[(3, 0b11), (1, 0b100)]),
            [[3, 4], [5, 1]]
        );
    }

    #[test]
    fn old_packets_are_not_retransmitted() {
        const MAX_DIFF_TS: u32 = 4 * 90000;

        for (timestamps, expected) in [
            (&[TS, TS + MAX_DIFF_TS - 1][..], &[1, 2][..]),
            (&[TS, TS + MAX_DIFF_TS + 100, TS + MAX_DIFF_TS * 2], &[2]),
        ] {
            let mut stream = TestStream::new(params());

            for (seq, timestamp) in (1..).zip(timestamps) {
                stream.send(&packet(seq, *timestamp));
            }

            assert_eq!(stream.retransmissions(&[(1, 0b1)]), [expected]);
        }

        // Stored too long ago, even if there are no newer ones.
        let mut stream = TestStream::new(params());

        stream.send_all([1]);
        stream.now_us += 1000;
        stream.send_all([2]);
        stream.now_us += MAX_RETRANSMISSION_DELAY_FOR_VIDEO_US;
        assert_eq!(stream.retransmissions(&[(1, 0b1)]), [[2]]);
    }

    #[test]
    fn packets_are_not_retransmitted_twice_within_the_rtt() {
        let mut stream = TestStream::new(params());

        stream.send_all([1]);
        assert_eq!(stream.retransmissions(&[(1, 0)]), [[1]]);
        stream.now_us += DEFAULT_RTT_US;
        assert_eq!(stream.retransmissions(&[(1, 0)]), [[0; 0]]);
        stream.now_us += 1;
        assert_eq!(stream.retransmissions(&[(1, 0)]), [[1]]);
        assert_eq!(stream.stream.packets_repaired, 1);
    }

    #[test]
    fn pending_retransmissions_are_discarded() {
        let resets: [fn(&mut TestStream); 2] = [
            |stream| stream.stream.pause(),
            // Two consecutive packets with other numbering.
            |stream| {
                assert!(!stream.send(&packet(40004, 1000)));
                assert!(stream.send(&packet(40005, 1000)));
            },
        ];

        for reset in resets {
            let mut stream = TestStream::new(params());

            stream.send_all(50001..=50003);
            assert_eq!(
                stream
                    .stream
                    .receive_nack(&nack(&[(50001, 0b11)]), None, NOW_US)
                    .len(),
                2
            );
            assert!(stream.stream.next_timeout().is_some());
            reset(&mut stream);
            assert_eq!(stream.stream.next_timeout(), None);
            stream.now_us += 1_000_000;
            assert_eq!(stream.retransmissions(&[(50001, 0b11)]), [[0; 0]]);
        }
    }

    /// https://github.com/versatica/mediasoup/issues/2000
    #[test]
    fn timestamp_goes_back() {
        let mut stream = TestStream::new(params());

        for seq in 1000..1010 {
            assert!(stream.send(&packet(seq, 1_000_000_000 + u32::from(seq))));
        }

        for (seq, timestamp) in (1010..=u16::MAX).chain(0..=1000).zip(100_000_000..) {
            assert!(stream.send(&packet(seq, timestamp)), "{seq}");
        }

        assert!(stream
            .stream
            .retransmitter
            .as_ref()
            .unwrap()
            .buffer
            .contains(1000));
    }

    fn extensions<'a>(mid: &'a [u8], dependency_descriptor: &'a [u8]) -> [Extension<'a>; 2] {
        [
            Extension {
                uri: RtpHeaderExtensionUri::Mid,
                id: 1,
                value: mid,
            },
            Extension {
                uri: RtpHeaderExtensionUri::DependencyDescriptor,
                id: 2,
                value: dependency_descriptor,
            },
        ]
    }

    /// Every Consumer retransmits a packet as it sent it, even if the received one is shared.
    #[test]
    fn retransmissions_are_rewritten() {
        for (codec, prefer_dependency_descriptor) in [
            (CodecKind::Vp8, false),
            (CodecKind::Vp8, true),
            (CodecKind::Av1, false),
            (CodecKind::Av1, true),
        ] {
            let mut parsing_context = ParsingContext::default();
            let mut received = [1, 2, 3].map(|number| {
                let mut packet = packet(number, 1);
                let mut dependency_descriptor = L1T2_KEY_FRAME;

                dependency_descriptor[2] = number as u8;
                assert!(packet.set_extensions(&extensions(b"received", &dependency_descriptor)));
                // Key frame in temporal layer 0.
                assert!(packet.set_payload(&[
                    0x90,
                    0xE0,
                    0x80,
                    number as u8,
                    number as u8,
                    0x20,
                    0
                ]));
                assert!(packet.parse_payload(codec, &mut parsing_context));
                packet
            });
            let last = Rc::new(received[2].clone());

            for (first, rtx) in [(0, false), (2, true)] {
                let mut context = EncodingContext::new(
                    codec,
                    EncodingContextParams {
                        temporal_layers: 2,
                        prefer_dependency_descriptor,
                        ..Default::default()
                    },
                );
                let mut stream = RtpStreamSend::new(params(), Some("sent"), None);

                if rtx {
                    stream.set_rtx(96, RTX_SSRC);
                }

                context.sync_required();
                context.set_target_spatial_layer(Some(0));
                context.set_target_temporal_layer(Some(first as u8 / 2));

                let mut sent = Packet::clone(&last);
                let mut encoder = None;

                for packet in &mut received[first..] {
                    sent = packet.clone();
                    encoder = sent.process_payload(&mut context).unwrap().encoder;
                }

                assert!(encoder.is_some());
                sent.set_sequence_number(77);
                sent.set_timestamp(88);
                sent.set_marker(true);
                assert!(sent.update_mid("sent"));
                assert!(stream.receive_packet(&sent, &last, encoder, NOW_US));

                let mut packets = stream.receive_nack(&nack(&[(77, 0)]), None, NOW_US);

                assert_eq!(packets.len(), 1);

                if rtx {
                    assert_eq!(packets[0].ssrc(), RTX_SSRC);
                    assert_eq!(packets[0].payload_type(), 96);
                    assert_eq!(packets[0].media_ssrc(), SSRC);
                    assert!(packets[0].rtx_decode(123, SSRC));
                }

                assert_eq!(packets[0].data(), sent.data());
                assert_ne!(packets[0].data(), last.data());
            }
        }
    }

    #[test]
    fn sender_report_timestamp() {
        for (capture_at_us, diff_ms) in [
            (None, 1000),
            (Some(NOW_US - 500_000), 1500),
            // It may be ahead of now.
            (Some(NOW_US + 3_000_000), 0),
            (Some(i64::MIN), i64::MAX),
        ] {
            let mut stream = TestStream::new(params());
            let mut packet = packet(21006, TS);

            if let Some(capture_at_us) = capture_at_us {
                packet.set_capture_at_us(capture_at_us);
            }

            stream.send(&packet);

            let now_us = NOW_US + 1_000_000;
            let report = stream.stream.sender_report(now_us, 5_000_000).unwrap();

            assert_eq!(report.ntp, Ntp::from_time_us(now_us + 5_000_000));
            assert_eq!(
                stream.stream.sender_report_mapping(),
                Some(SenderReportMapping {
                    ntp_us: now_us + 5_000_000,
                    ts: report.rtp_timestamp
                })
            );

            if diff_ms != i64::MAX {
                assert_eq!(report.rtp_timestamp, TS + diff_ms as u32 * 90);
            }
        }
    }

    #[test]
    fn stopped_streams_have_no_sender_report() {
        let mut stream = TestStream::new(params()).stream;
        let last_us = NOW_US + MAX_SENDER_REPORT_REFERENCE_AGE_US;

        assert_eq!(stream.sender_report(NOW_US, 0), None);
        assert_eq!(stream.sender_report_mapping(), None);

        let packet = packet(1, TS);

        assert!(stream.receive_packet(&packet, &Rc::new(packet.clone()), None, NOW_US));
        assert!(stream.sender_report(last_us, 0).is_some());
        assert!(!stream.has_sender_report(last_us + 1));
        assert_eq!(stream.sender_report(last_us + 1, 0), None);
    }

    #[test]
    fn sender_report_counters() {
        let mut stream = TestStream::new(params());

        for (seq, payload_len, padding_len) in [(1, 10, 4), (2, 20, 0), (3, 0, 8)] {
            let mut packet = packet(seq, TS);

            assert!(packet.set_payload(&vec![0; payload_len]));
            assert!(packet.set_padding_len(padding_len));
            stream.send(&packet);
        }

        let report = stream.sender_report();

        assert_eq!((report.packet_count, report.octet_count), (3, 30));

        // Retransmissions are only counted if they are sent in this stream.
        for (mut stream, packets) in [(TestStream::new(params()), 6), (TestStream::with_rtx(), 4)] {
            for seq in 1..=4 {
                let mut packet = packet(seq, 1000);

                assert!(packet.set_payload(&[0; 10]));
                stream.send(&packet);
            }

            assert_eq!(stream.retransmissions(&[(1, 0b1)])[0].len(), 2);

            let report = stream.sender_report();

            assert_eq!(
                (report.packet_count, report.octet_count),
                (packets, packets * 10)
            );
        }
    }

    #[test]
    fn rtt() {
        let mut stream = TestStream::new(params()).stream;
        let mut receive = |now_us, last_sender_report, delay_since_last_sender_report| {
            let report_block = ReportBlock {
                last_sender_report,
                delay_since_last_sender_report,
                ..Default::default()
            };
            let result = stream.receive_report_block(&report_block, now_us, 0);

            (result.rtt_us, stream.rtt_us())
        };
        // Compact NTP timestamps wrap.
        let wrap_us = 65536 * 1_000_000;

        assert_eq!(
            receive(wrap_us, 0xFFFF_0000, 0x8000),
            (Some(500_000), Some(500_000))
        );
        assert_eq!(receive(wrap_us, 0, 0), (None, Some(500_000)));
        // Negative.
        assert_eq!(
            receive(20_000_000, 0x0014_0000, 0x8000),
            (Some(1000), Some(1000))
        );
    }

    /// Sequence numbers never sent are not lost by this link.
    #[test]
    fn unsent_packets_are_not_lost() {
        const FORGOTTEN: i32 = 499;

        let mut stream = TestStream::new(RtpStreamParams {
            use_nack: false,
            ..params()
        });
        let validate = |stream: &TestStream, lost: u32, expected: u32, total_lost| {
            assert_eq!(
                u32::from(stream.stream.fraction_lost()),
                lost * 256 / expected
            );
            assert_eq!(stream.stream.packets_lost(), total_lost);
        };

        stream.send_all(1..=10);
        assert_eq!(stream.receive_report(10, 0), Some((0, 10)));

        stream.send_all((11..=20).filter(|seq| !(15..=16).contains(seq)));
        assert_eq!(stream.receive_report(20, 2), Some((0, 8)));
        validate(&stream, 0, 8, 0);
        assert_eq!(stream.stream.score(), 10);

        // One was not sent and two were lost.
        stream.send_all((21..=30).filter(|seq| *seq != 25));
        assert_eq!(stream.receive_report(30, 5), Some((2, 9)));
        validate(&stream, 2, 9, 2);
        assert!(stream.stream.score() < 10);

        // Sent late.
        stream.send_all((31..=40).filter(|seq| *seq != 35).chain([35]));
        assert_eq!(stream.receive_report(40, 6), Some((1, 10)));
        validate(&stream, 1, 10, 3);

        // Reordered report.
        let score = stream.stream.score();

        assert_eq!(stream.receive_report(35, 100), None);
        validate(&stream, 1, 10, 3);
        assert_eq!(stream.stream.score(), score);

        // More than those remembered.
        let far_seq = 42 + MAX_UNSENT_SEQS as u16 + FORGOTTEN as u16;

        stream.send_all([41, far_seq]);
        stream.receive_report(far_seq, 6 + i32::from(far_seq - 42));
        validate(
            &stream,
            FORGOTTEN as u32,
            FORGOTTEN as u32 + 2,
            3 + FORGOTTEN,
        );

        // Restart of the numbering. The first report is just a reference.
        stream.send_all(5998..=6009);
        validate(&stream, 0, 1, 3 + FORGOTTEN);
        assert_eq!(stream.receive_report(6009, 10000), None);
        validate(&stream, 0, 1, 3 + FORGOTTEN);
        stream.send_all(6010..=6019);
        assert_eq!(stream.receive_report(6019, 10002), Some((2, 10)));
        validate(&stream, 2, 10, 5 + FORGOTTEN);

        // The numbering goes on after a pause.
        stream.stream.pause();
        validate(&stream, 0, 1, 5 + FORGOTTEN);
        stream.send_all(6020..=6029);
        assert_eq!(stream.receive_report(6029, 10003), Some((1, 10)));
        validate(&stream, 1, 10, 6 + FORGOTTEN);

        // Packets already counted as lost arrived.
        stream.send_all(6030..=6039);
        assert_eq!(stream.receive_report(6039, 10001), Some((0, 10)));
        validate(&stream, 0, 10, 6 + FORGOTTEN);
    }

    #[test]
    fn reports_about_packets_never_sent_are_ignored() {
        let mut stream = TestStream::new(params());

        assert_eq!(stream.receive_report(10, 0), None);
        stream.send_all(1..=10);
        assert!(stream.receive_report(10, 0).is_some());
        stream.send_all(11..=20);
        assert_eq!(stream.receive_report(5000, 0), None);
        assert_eq!(stream.receive_report(20, 2), Some((2, 10)));
    }

    #[test]
    fn repaired_packets_are_discounted_with_rtx() {
        for (mut stream, bitmask, retransmitted, score) in [
            // The remote endpoint does not count the repaired ones: round(0.7^4 * 10)
            (TestStream::new(params()), 0b1111, 5, 2),
            // round(0.9^4 * 10)
            (TestStream::with_rtx(), 0b11, 3, 7),
        ] {
            stream.send_all(1..=10);
            assert_eq!(
                stream.retransmissions(&[(1, bitmask)]).concat().len(),
                retransmitted
            );
            stream.receive_report(10, 3);
            assert_eq!(stream.stream.score(), score);
        }
    }

    #[test]
    fn rtx_loss() {
        let mut stream = TestStream::with_rtx();

        assert_eq!(stream.receive_rtx_report(1000, 0), None);
        stream.send_all(1..=10);

        let seqs = stream.retransmissions(&[(1, 0b1111)]).concat();

        assert_eq!(seqs.len(), 5);
        assert!(seqs.windows(2).all(|it| it[1] == it[0].wrapping_add(1)));
        assert_eq!(stream.receive_rtx_report(seqs[4], 2), Some((2, 5)));
        assert_eq!(stream.receive_rtx_report(seqs[0], 1), None);
        // The media stream is not affected.
        assert_eq!(
            (stream.stream.packets_lost(), stream.stream.score()),
            (0, 10)
        );

        let seqs = stream.retransmissions(&[(6, 0b1111)]).concat();

        // One of those lost arrived late.
        assert_eq!(stream.receive_rtx_report(seqs[4], 1), Some((-1, 5)));
        assert_eq!(stream.receive_rtx_report(seqs[4], 3), None);
    }

    #[test]
    fn stats() {
        let mut stream = TestStream::with_rtx();

        for seq in 1..=4 {
            let mut packet = packet(seq, 1000);

            assert!(packet.set_payload(&[0; 10]));
            stream.send(&packet);
        }

        stream.retransmissions(&[(1, 0)]);
        stream.stream.packet_discarded_on_send(10);
        stream.stream.receive_pli();
        stream.stream.receive_fir();
        assert_eq!(
            stream
                .stream
                .stats(NOW_US, 5000, "transport", "codec", true, "L1T3")
                .len(),
            1
        );
        stream.receive_report(4, 1);

        let stats = stream
            .stream
            .stats(NOW_US + 100_000, 5000, "transport", "codec", true, "L1T3");
        let [Stats::OutboundRtp(outbound), Stats::RemoteInboundRtp(remote)] = &stats[..] else {
            panic!("wrong stats");
        };

        assert_eq!(outbound.id, "outbound-rtp-1111");
        assert_eq!(outbound.remote_id.as_ref(), Some(&remote.id));
        assert_eq!(remote.local_id, outbound.id);
        assert_eq!(
            (outbound.mid.as_ref(), outbound.rtx_ssrc),
            (None, Some(RTX_SSRC))
        );
        assert_eq!(outbound.scalability_mode.as_deref(), Some("L1T3"));
        assert_eq!(outbound.last_packet_sent_timestamp, Some(4900));
        assert_eq!((outbound.packets_sent, outbound.bytes_sent), (5, 40 + 12));
        assert_eq!(outbound.header_bytes_sent, 12 * 5);
        assert_eq!(outbound.retransmitted_packets_sent, 1);
        assert_eq!(outbound.retransmitted_bytes_sent, 12);
        assert_eq!(
            (
                outbound.packets_discarded_on_send,
                outbound.bytes_discarded_on_send
            ),
            (1, 10)
        );
        assert_eq!(
            (outbound.nack_count, outbound.pli_count, outbound.fir_count),
            (1, 1, 1)
        );
        assert_eq!((remote.packets_received, remote.packets_lost), (3, 1));
        assert!((remote.fraction_lost - 0.25).abs() < f64::EPSILON);
        assert_eq!((remote.reports_received, remote.round_trip_time), (1, None));
    }
}
