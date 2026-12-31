//! Compound packets that a transport sends periodically.

use super::report::{
    MAX_REPORT_BLOCKS, RECEIVER_REPORT_HEADER_LEN, REPORT_BLOCK_LEN, SENDER_REPORT_HEADER_LEN,
};
use super::sdes::MAX_CHUNKS;
use super::xr::XR_HEADER_LEN;
use super::{
    CompoundPacket, DlrrSubBlock, ExtendedReport, Packet, ReceiverReport, ReportBlock, Sdes,
    SdesChunk, SenderReport, Xr, COMMON_HEADER_LEN,
};
use crate::rtc::consts::{
    MAX_RTCP_DELAY_SINCE_LAST_RECEIVER_REPORT_SUB_BLOCKS as MAX_DLRR_SUB_BLOCKS,
    OUTGOING_RTCP_PACKET_MAX_SIZE,
};
use crate::utils::time::Ntp;

#[derive(Debug, Default)]
pub(crate) struct CompoundReports {
    pub(crate) packets: Vec<CompoundPacket>,
    /// SSRCs whose Receiver Reference Time was answered, so it must not be answered again.
    pub(crate) answered_ssrcs: Vec<u32>,
}

/// Spreads Sender Reports and report blocks over as many compound packets as needed, each one
/// followed by its SDES and XR packets:
///
/// - The SDES has the CNAME of each reported sending stream, and the one of the transport if there
///   is a Receiver Report or XR.
/// - The XR has the Receiver Reference Time, if there are report blocks, and the answers to the
///   received ones (DLRR).
#[derive(Debug)]
pub(crate) struct CompoundReportBuilder {
    /// SSRC and CNAME of the transport.
    own_ssrc: u32,
    own_sdes_chunk: SdesChunk,
    now_ntp: Ntp,
    max_len: usize,
    /// Those not sent yet.
    dlrr_sub_blocks: Vec<DlrrSubBlock>,
    /// Reports of the current compound packet.
    current: Vec<Packet>,
    current_len: usize,
    /// Those of the Sender Reports.
    sdes_chunks: Vec<SdesChunk>,
    sdes_chunks_len: usize,
    has_report_blocks: bool,
    reports: CompoundReports,
}

impl CompoundReportBuilder {
    /// `dlrr_sub_blocks` are the answers to all Receiver Reference Times not answered yet.
    pub(crate) fn new(
        own_ssrc: u32,
        own_cname: &str,
        now_ntp: Ntp,
        dlrr_sub_blocks: Vec<DlrrSubBlock>,
    ) -> Self {
        Self {
            own_ssrc,
            own_sdes_chunk: SdesChunk::with_cname(own_ssrc, own_cname),
            now_ntp,
            max_len: OUTGOING_RTCP_PACKET_MAX_SIZE,
            dlrr_sub_blocks,
            current: Vec::new(),
            current_len: 0,
            sdes_chunks: Vec::new(),
            sdes_chunks_len: 0,
            has_report_blocks: false,
            reports: CompoundReports::default(),
        }
    }

    /// Sender Report of a sending stream with the given CNAME.
    pub(crate) fn add_sender_report(&mut self, sender_report: SenderReport, cname: &str) {
        let sdes_chunk = SdesChunk::with_cname(sender_report.ssrc, cname);
        let sdes_chunk_len = sdes_chunk.len();
        let required_len = SENDER_REPORT_HEADER_LEN
            + self.trailing_len(
                self.sdes_chunks_len + sdes_chunk_len,
                true,
                self.has_report_blocks,
            );
        let num_sdes_chunks = self.sdes_chunks.len()
            + usize::from(self.has_report_blocks || self.num_dlrr_sub_blocks() > 0);

        if num_sdes_chunks >= MAX_CHUNKS || self.current_len + required_len > self.max_len {
            self.finish_compound_packet();
        }

        self.current_len += SENDER_REPORT_HEADER_LEN;
        self.current.push(sender_report.into());
        self.sdes_chunks_len += sdes_chunk_len;
        self.sdes_chunks.push(sdes_chunk);
    }

    /// Report block of a receiving stream, or of its RTX stream.
    pub(crate) fn add_report_block(&mut self, report_block: ReportBlock) {
        let needs_receiver_report = |current: &[Packet]| {
            !matches!(
                current.last(),
                Some(Packet::ReceiverReport(report)) if report.report_blocks.len() < MAX_REPORT_BLOCKS
            )
        };
        let mut required_len =
            REPORT_BLOCK_LEN + self.trailing_len(self.sdes_chunks_len, false, true);

        if needs_receiver_report(&self.current) {
            required_len += RECEIVER_REPORT_HEADER_LEN;
        }

        // NOTE: The first report block needs the SDES chunk of the transport.
        if self.current_len + required_len > self.max_len || self.sdes_chunks.len() >= MAX_CHUNKS {
            self.finish_compound_packet();
        }

        if needs_receiver_report(&self.current) {
            self.add_empty_receiver_report();
        }

        if let Some(Packet::ReceiverReport(report)) = self.current.last_mut() {
            report.report_blocks.push(report_block);
        }

        self.current_len += REPORT_BLOCK_LEN;
        self.has_report_blocks = true;
    }

    /// Whether nothing has been added yet.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.current.is_empty()
    }

    /// To be used if it is time to report but there is nothing to report on, as in RFC 3550
    /// section 6.4.2.
    pub(crate) fn add_empty_receiver_report(&mut self) {
        self.current_len += RECEIVER_REPORT_HEADER_LEN;
        self.current.push(
            ReceiverReport {
                ssrc: self.own_ssrc,
                report_blocks: Vec::new(),
            }
            .into(),
        );
    }

    /// There are no packets if no reports were added.
    pub(crate) fn build(mut self) -> CompoundReports {
        self.finish_compound_packet();

        self.reports
    }

    /// Number of DLRR sub-blocks in the current compound packet.
    fn num_dlrr_sub_blocks(&self) -> usize {
        self.dlrr_sub_blocks.len().min(MAX_DLRR_SUB_BLOCKS)
    }

    /// Length of the SDES and XR packets that follow the reports.
    fn trailing_len(
        &self,
        sdes_chunks_len: usize,
        with_sender_reports: bool,
        with_report_blocks: bool,
    ) -> usize {
        let mut xr_len = 0;
        let mut len = 0;

        if with_report_blocks {
            xr_len += ExtendedReport::ReceiverReferenceTime(self.now_ntp).len();
        }

        if self.num_dlrr_sub_blocks() > 0 {
            xr_len += 4 + self.num_dlrr_sub_blocks() * super::xr::DLRR_SUB_BLOCK_LEN;
        }

        if xr_len > 0 {
            len += XR_HEADER_LEN + xr_len + self.own_sdes_chunk.len();
        }

        if with_sender_reports || xr_len > 0 {
            len += COMMON_HEADER_LEN + sdes_chunks_len;
        }

        len
    }

    fn finish_compound_packet(&mut self) {
        if self.current.is_empty() {
            return;
        }

        let mut packets = std::mem::take(&mut self.current);
        let mut chunks = std::mem::take(&mut self.sdes_chunks);
        let sub_blocks: Vec<_> = self
            .dlrr_sub_blocks
            .drain(..self.num_dlrr_sub_blocks())
            .collect();
        let has_receiver_report = packets
            .iter()
            .any(|packet| matches!(packet, Packet::ReceiverReport(_)));
        let mut extended_reports = Vec::new();

        if self.has_report_blocks {
            extended_reports.push(ExtendedReport::ReceiverReferenceTime(self.now_ntp));
        }

        if !sub_blocks.is_empty() {
            self.reports
                .answered_ssrcs
                .extend(sub_blocks.iter().map(|sub_block| sub_block.ssrc));
            extended_reports.push(ExtendedReport::Dlrr(sub_blocks));
        }

        if has_receiver_report || !extended_reports.is_empty() {
            chunks.insert(0, self.own_sdes_chunk.clone());
        }

        packets.push(Sdes { chunks }.into());

        if !extended_reports.is_empty() {
            packets.push(
                Xr {
                    ssrc: self.own_ssrc,
                    reports: extended_reports,
                }
                .into(),
            );
        }

        self.current_len = 0;
        self.sdes_chunks_len = 0;
        self.has_report_blocks = false;
        self.reports.packets.push(CompoundPacket { packets });
    }
}

#[cfg(test)]
mod tests {
    use super::super::sdes::CNAME;
    use super::*;

    const OWN_SSRC: u32 = 1;
    const NOW_NTP: Ntp = Ntp {
        seconds: 5,
        fractions: 6,
    };

    fn builder(num_dlrr_sub_blocks: u32) -> CompoundReportBuilder {
        CompoundReportBuilder::new(
            OWN_SSRC,
            "own",
            NOW_NTP,
            (0..num_dlrr_sub_blocks)
                .map(|idx| DlrrSubBlock {
                    ssrc: 9000 + idx,
                    last_receiver_report: 1,
                    delay_since_last_receiver_report: 2,
                })
                .collect(),
        )
    }

    fn sender_report(ssrc: u32) -> SenderReport {
        SenderReport {
            ssrc,
            ..Default::default()
        }
    }

    fn report_block(ssrc: u32) -> ReportBlock {
        ReportBlock {
            ssrc,
            ..Default::default()
        }
    }

    #[test]
    fn single_compound_packet() {
        let mut builder = builder(1);

        assert!(builder.is_empty());
        builder.add_sender_report(sender_report(10), "foo");
        builder.add_report_block(report_block(20));
        builder.add_report_block(report_block(21));

        let CompoundReports {
            packets,
            answered_ssrcs,
        } = builder.build();

        assert_eq!(answered_ssrcs, [9000]);
        assert_eq!(packets.len(), 1);
        assert_eq!(
            packets[0].packets,
            [
                sender_report(10).into(),
                ReceiverReport {
                    ssrc: OWN_SSRC,
                    report_blocks: vec![report_block(20), report_block(21)]
                }
                .into(),
                Sdes {
                    chunks: vec![
                        SdesChunk::with_cname(OWN_SSRC, "own"),
                        SdesChunk::with_cname(10, "foo")
                    ]
                }
                .into(),
                Xr {
                    ssrc: OWN_SSRC,
                    reports: vec![
                        ExtendedReport::ReceiverReferenceTime(NOW_NTP),
                        ExtendedReport::Dlrr(vec![DlrrSubBlock {
                            ssrc: 9000,
                            last_receiver_report: 1,
                            delay_since_last_receiver_report: 2
                        }])
                    ]
                }
                .into(),
            ]
        );
    }

    #[test]
    fn nothing_to_report() {
        let reports = builder(1).build();

        assert!(reports.packets.is_empty() && reports.answered_ssrcs.is_empty());

        let mut builder = builder(0);

        builder.add_empty_receiver_report();
        assert_eq!(
            builder.build().packets[0].packets,
            [
                ReceiverReport {
                    ssrc: OWN_SSRC,
                    report_blocks: Vec::new()
                }
                .into(),
                Sdes {
                    chunks: vec![SdesChunk::with_cname(OWN_SSRC, "own")]
                }
                .into(),
            ]
        );

        // Just a Sender Report.
        let mut builder = super::tests::builder(0);

        builder.add_sender_report(sender_report(10), "foo");
        assert_eq!(
            builder.build().packets[0].packets,
            [
                sender_report(10).into(),
                Sdes {
                    chunks: vec![SdesChunk::with_cname(10, "foo")]
                }
                .into(),
            ]
        );
    }

    #[test]
    fn several_compound_packets() {
        let long_cname = "a".repeat(255);

        for num_dlrr in [0, 1, 50, 120] {
            for num_senders in [0, 1, 30, 31, 32, 100] {
                for num_blocks in [0, 1, 31, 32, 100] {
                    for cname in ["", "foo", &long_cname] {
                        let mut builder = builder(num_dlrr);

                        for ssrc in 0..num_senders {
                            builder.add_sender_report(sender_report(ssrc), cname);
                        }

                        for ssrc in 0..num_blocks {
                            builder.add_report_block(report_block(ssrc));
                        }

                        let reports = builder.build();
                        let mut senders = 0;
                        let mut blocks = 0;
                        let mut sub_blocks = 0;

                        for compound in &reports.packets {
                            let data = compound.to_vec();

                            assert!(data.len() <= OUTGOING_RTCP_PACKET_MAX_SIZE);
                            assert_eq!(CompoundPacket::parse(&data).as_ref(), Some(compound));

                            for packet in &compound.packets {
                                match packet {
                                    Packet::SenderReport(_) => senders += 1,
                                    Packet::ReceiverReport(rr) => blocks += rr.report_blocks.len(),
                                    Packet::Sdes(sdes) => {
                                        assert!(sdes.chunks.len() <= MAX_CHUNKS);
                                        assert_eq!(sdes.chunks[0].items[0].item_type, CNAME);
                                    }
                                    Packet::Xr(xr) => {
                                        for report in &xr.reports {
                                            if let ExtendedReport::Dlrr(blocks) = report {
                                                sub_blocks += blocks.len();
                                            }
                                        }
                                    }
                                    _ => panic!("unexpected packet"),
                                }
                            }
                        }

                        assert_eq!((senders, blocks), (num_senders, num_blocks as usize));
                        assert_eq!(reports.answered_ssrcs.len(), sub_blocks);
                    }
                }
            }
        }
    }

    #[test]
    fn reports_are_split() {
        /// Number of Sender Reports, of report blocks of each Receiver Report and of SDES chunks,
        /// and whether there are a chunk of the transport, a Receiver Reference Time and a DLRR.
        type Expected = (usize, &'static [usize], usize, bool, bool, bool);

        /// Number of DLRR sub-blocks and of Sender Reports, their CNAME, whether there is also a
        /// probator, and number of report blocks.
        type Case = (u32, u32, &'static str, bool, u32, &'static [Expected]);

        const PROBATOR_CNAME: &str = "probator";

        let cases: [Case; 7] = [
            // The probator goes last.
            (
                0,
                31,
                "c",
                true,
                0,
                &[
                    (31, &[], 31, false, false, false),
                    (1, &[], 1, false, false, false),
                ],
            ),
            (1, 0, "c", true, 0, &[(1, &[], 2, true, false, true)]),
            (0, 0, "c", false, 32, &[(0, &[31, 1], 1, true, true, false)]),
            // Its length is what limits it.
            (
                0,
                22,
                "a-long-stream-cname",
                false,
                0,
                &[
                    (21, &[], 21, false, false, false),
                    (1, &[], 1, false, false, false),
                ],
            ),
            // The report block needs the SDES chunk of the transport.
            (
                0,
                31,
                "c",
                false,
                1,
                &[
                    (31, &[], 31, false, false, false),
                    (0, &[1], 1, true, true, false),
                ],
            ),
            // And so does the DLRR.
            (
                1,
                31,
                "c",
                false,
                0,
                &[
                    (30, &[], 31, true, false, true),
                    (1, &[], 1, false, false, false),
                ],
            ),
            (0, 0, "c", false, 0, &[]),
        ];

        for (num_dlrr, num_senders, cname, with_probator, num_blocks, expected) in cases {
            let mut builder = builder(num_dlrr);

            builder.own_sdes_chunk = SdesChunk::with_cname(OWN_SSRC, "abcdefghijklmnopqrs");

            for ssrc in 0..num_senders {
                builder.add_sender_report(sender_report(1000 + ssrc), cname);
            }

            if with_probator {
                builder.add_sender_report(sender_report(1234), PROBATOR_CNAME);
            }

            for ssrc in 0..num_blocks {
                builder.add_report_block(report_block(ssrc));
            }

            let reports = builder.build();

            assert_eq!(reports.packets.len(), expected.len());

            for (compound, expected) in reports.packets.iter().zip(expected) {
                let mut num_senders = 0;
                let mut blocks = Vec::new();
                let mut num_chunks = 0;
                let mut has_own_chunk = false;
                let mut has_rrt = false;
                let mut has_dlrr = false;

                for packet in &compound.packets {
                    match packet {
                        Packet::SenderReport(_) => num_senders += 1,
                        Packet::ReceiverReport(report) => blocks.push(report.report_blocks.len()),
                        Packet::Sdes(sdes) => {
                            num_chunks = sdes.chunks.len();
                            has_own_chunk = sdes.chunks[0].ssrc == OWN_SSRC;
                        }
                        Packet::Xr(xr) => {
                            for report in &xr.reports {
                                match report {
                                    ExtendedReport::ReceiverReferenceTime(_) => has_rrt = true,
                                    ExtendedReport::Dlrr(_) => has_dlrr = true,
                                    _ => panic!("unexpected report"),
                                }
                            }
                        }
                        _ => panic!("unexpected packet"),
                    }
                }

                assert_eq!(
                    (
                        num_senders,
                        &blocks[..],
                        num_chunks,
                        has_own_chunk,
                        has_rrt,
                        has_dlrr
                    ),
                    *expected
                );
            }
        }
    }
}
