//! RTX stream that a Producer receives along with a media stream.

use super::rtp_stream::{ReceptionLoss, SenderReportTiming, SeqUpdate, SequenceNumbers};
use crate::logger::ms_warn_tag;
use crate::rtc::consts::RTCP_REPORT_BLOCK_TIMEOUT_US;
use crate::rtc::rtcp::{ReportBlock, SenderReport};
use crate::rtc::rtp::packet::Packet;

const MS_CLASS: &str = "RTC::RTP::RtxStreamRecv";

#[derive(Debug)]
pub(super) struct RtxStreamRecv {
    ssrc: u32,
    seqs: SequenceNumbers,
    loss: ReceptionLoss,
    packets: u64,
    /// Without headers and padding, but including the original sequence numbers.
    payload_bytes: u64,
    /// Headers and padding.
    header_bytes: u64,
    packets_discarded: u64,
    sender_report_timing: Option<SenderReportTiming>,
    last_packet_at_us: Option<i64>,
}

impl RtxStreamRecv {
    pub(super) fn new(ssrc: u32) -> Self {
        Self {
            ssrc,
            seqs: SequenceNumbers::default(),
            loss: ReceptionLoss::default(),
            packets: 0,
            payload_bytes: 0,
            header_bytes: 0,
            packets_discarded: 0,
            sender_report_timing: None,
            last_packet_at_us: None,
        }
    }

    pub(super) fn packets(&self) -> u64 {
        self.packets
    }

    pub(super) fn payload_bytes(&self) -> u64 {
        self.payload_bytes
    }

    pub(super) fn header_bytes(&self) -> u64 {
        self.header_bytes
    }

    pub(super) fn packets_discarded(&self) -> u64 {
        self.packets_discarded
    }

    /// Returns `false` if the packet must be ignored.
    pub(super) fn receive_packet(&mut self, packet: &Packet, now_us: i64) -> bool {
        const FUNC: &str = "ReceivePacket";

        let (ssrc, seq) = (packet.ssrc(), packet.sequence_number());

        match self.seqs.update(seq) {
            SeqUpdate::Bad => {
                ms_warn_tag!(
                    Rtx,
                    FUNC,
                    "bad sequence number, ignoring packet [ssrc:{ssrc}, seq:{seq}]"
                );
                self.packets_discarded += 1;

                return false;
            }
            SeqUpdate::Restarted => {
                ms_warn_tag!(
                    Rtx,
                    FUNC,
                    "too bad sequence number, re-syncing RTP [ssrc:{ssrc}, seq:{seq}]"
                );
            }
            SeqUpdate::First | SeqUpdate::InOrder | SeqUpdate::Misordered => (),
        }

        self.packets += 1;
        self.payload_bytes += packet.payload_len() as u64;
        self.header_bytes += (packet.len() - packet.payload_len()) as u64;
        self.last_packet_at_us = Some(now_us);

        true
    }

    pub(super) fn has_report_block(&self, now_us: i64) -> bool {
        self.last_packet_at_us
            .is_some_and(|at_us| now_us - at_us < RTCP_REPORT_BLOCK_TIMEOUT_US)
    }

    /// Closes the current interval, so whatever it returns must be sent. `None` if no packet was
    /// received recently.
    pub(super) fn report_block(&mut self, now_us: i64) -> Option<ReportBlock> {
        if !self.has_report_block(now_us) {
            return None;
        }

        self.loss.update(self.seqs.expected_packets(), self.packets);

        let (last_sender_report, delay_since_last_sender_report) =
            SenderReportTiming::answer(self.sender_report_timing, now_us);

        Some(ReportBlock {
            ssrc: self.ssrc,
            fraction_lost: self.loss.fraction_lost,
            total_lost: self.loss.packets_lost,
            extended_highest_seq: self.seqs.extended_highest(),
            // It is not computed.
            jitter: 0,
            last_sender_report,
            delay_since_last_sender_report,
        })
    }

    pub(super) fn receive_sender_report(&mut self, report: &SenderReport, now_us: i64) {
        if let Some(timing) = SenderReportTiming::new(report, now_us) {
            self.sender_report_timing = Some(timing);
        }
    }

    /// The sender left, so stop reporting about it (RFC 3550 section 6.3.7). If it sends packets
    /// anyway it is reported again.
    pub(super) fn receive_bye(&mut self) {
        self.last_packet_at_us = None;
        self.sender_report_timing = None;
    }
}
