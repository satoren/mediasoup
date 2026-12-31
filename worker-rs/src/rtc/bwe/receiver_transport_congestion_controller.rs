//! Congestion control of what a transport receives.

use super::ccfb_generator::CcfbGenerator;
use super::remb_generator::RembGenerator;
use super::remote_bitrate_estimator_abs_send_time::RemoteBitrateEstimatorAbsSendTime;
use super::transport_wide_cc_feedback_generator::TransportWideCcFeedbackGenerator;
use crate::rtc::ecn::Ecn;
use crate::rtc::rtcp;
use std::collections::VecDeque;

/// What matters of a received RTP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReceivedRtpPacket {
    pub(crate) ssrc: u32,
    pub(crate) sequence_number: u16,
    /// Usually set in the last packet of each frame.
    pub(crate) marker: bool,
    pub(crate) ecn: Ecn,
    /// Whether it belongs to a video stream. `false` if its stream is unknown.
    pub(crate) is_video: bool,
    /// Length of the whole packet.
    pub(crate) len: usize,
    /// Length of the payload, including the padding.
    pub(crate) payload_len: usize,
    /// Values of the header extensions, if present.
    pub(crate) wide_sequence_number: Option<u16>,
    pub(crate) abs_send_time: Option<u32>,
}

/// It tells the remote sender when its packets arrived (transport-cc or RFC 8888) or how much it may
/// send (REMB), depending on what is negotiated and on what each packet carries.
#[derive(Debug)]
pub(crate) struct ReceiverTransportCongestionController {
    /// `None` until RFC 8888 is negotiated.
    ccfb_generator: Option<CcfbGenerator>,
    transport_wide_cc_feedback_generator: TransportWideCcFeedbackGenerator,
    remote_bitrate_estimator: RemoteBitrateEstimatorAbsSendTime,
    remb_generator: RembGenerator,
    max_rtcp_packet_len: usize,
    rtcp_sender_ssrc: u32,
    packets: VecDeque<rtcp::Packet>,
}

impl ReceiverTransportCongestionController {
    pub(crate) fn new(max_rtcp_packet_len: usize, rtcp_sender_ssrc: u32) -> Self {
        Self {
            ccfb_generator: None,
            transport_wide_cc_feedback_generator: TransportWideCcFeedbackGenerator::new(
                max_rtcp_packet_len,
                rtcp_sender_ssrc,
            ),
            remote_bitrate_estimator: RemoteBitrateEstimatorAbsSendTime::default(),
            remb_generator: RembGenerator::new(rtcp_sender_ssrc),
            max_rtcp_packet_len,
            rtcp_sender_ssrc,
            packets: VecDeque::new(),
        }
    }

    /// Whether RFC 8888 is in use, which replaces the other mechanisms. `ntp_offset_us` is the
    /// difference between NTP time and the local clock.
    pub(crate) fn set_ccfb(&mut self, enabled: bool, ntp_offset_us: i64) {
        if !enabled {
            self.ccfb_generator = None;

            return;
        }

        self.ccfb_generator.get_or_insert_with(|| {
            CcfbGenerator::new(
                self.max_rtcp_packet_len,
                self.rtcp_sender_ssrc,
                ntp_offset_us,
            )
        });
    }

    pub(crate) fn receive_rtp_packet(
        &mut self,
        packet: &ReceivedRtpPacket,
        received_at_us: i64,
        now_us: i64,
    ) {
        if let Some(ccfb_generator) = &mut self.ccfb_generator {
            self.packets.extend(
                ccfb_generator
                    .receive_packet(packet, received_at_us, now_us)
                    .into_iter()
                    .map(rtcp::Packet::from),
            );
        } else if let Some(wide_sequence_number) = packet.wide_sequence_number {
            self.transport_wide_cc_feedback_generator.receive_packet(
                wide_sequence_number,
                packet.ssrc,
                packet.len,
                received_at_us,
                now_us,
            );
        } else if let Some(abs_send_time) = packet.abs_send_time.filter(|_| packet.is_video) {
            let remb = self
                .remote_bitrate_estimator
                .receive_packet(
                    packet.ssrc,
                    abs_send_time,
                    packet.payload_len,
                    received_at_us,
                    now_us,
                )
                .and_then(|update| {
                    self.remb_generator.on_receive_bitrate_changed(
                        update.ssrcs,
                        update.bitrate,
                        now_us,
                    )
                });

            self.packets.extend(remb.map(rtcp::Packet::from));
        }

        // The limit applies no matter what is negotiated.
        self.packets.extend(
            self.remb_generator
                .may_send_limitation_remb(now_us)
                .map(rtcp::Packet::from),
        );
    }

    pub(crate) fn on_rtt_update(&mut self, rtt_us: i64) {
        self.remote_bitrate_estimator.on_rtt_update(rtt_us);
    }

    pub(crate) fn remove_stream(&mut self, ssrc: u32) {
        self.remote_bitrate_estimator.remove_stream(ssrc);

        if let Some(ccfb_generator) = &mut self.ccfb_generator {
            ccfb_generator.remove_stream(ssrc);
        }
    }

    /// `None` to remove the limit.
    pub(crate) fn set_max_incoming_bitrate(&mut self, bitrate: Option<i64>, now_us: i64) {
        self.packets.extend(
            self.remb_generator
                .set_max_incoming_bitrate(bitrate, now_us)
                .map(rtcp::Packet::from),
        );
    }

    /// `None` with transport-cc or RFC 8888, since it is the remote sender who estimates it.
    pub(crate) fn available_bitrate(&self) -> Option<i64> {
        self.remote_bitrate_estimator.latest_estimate()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.ccfb_generator
            .as_ref()
            .and_then(CcfbGenerator::next_timeout)
            .into_iter()
            .chain(self.transport_wide_cc_feedback_generator.next_timeout())
            .min()
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        if let Some(ccfb_generator) = &mut self.ccfb_generator {
            self.packets.extend(
                ccfb_generator
                    .handle_timeout(now_us)
                    .into_iter()
                    .map(rtcp::Packet::from),
            );
        }

        self.packets.extend(
            self.transport_wide_cc_feedback_generator
                .handle_timeout(now_us)
                .into_iter()
                .map(rtcp::Packet::from),
        );
    }

    /// RTCP packet to be sent.
    pub(crate) fn poll_event(&mut self) -> Option<rtcp::Packet> {
        self.packets.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::time;

    const START_US: i64 = 1_000_000;
    const STEP_US: i64 = 10_000;

    fn controller() -> ReceiverTransportCongestionController {
        ReceiverTransportCongestionController::new(1200, 0)
    }

    fn transport_cc_packet(wide_sequence_number: u16, is_video: bool) -> ReceivedRtpPacket {
        ReceivedRtpPacket {
            ssrc: 1111,
            sequence_number: wide_sequence_number,
            marker: false,
            ecn: Ecn::NotEct,
            is_video,
            len: 1020,
            payload_len: 1000,
            wide_sequence_number: Some(wide_sequence_number),
            abs_send_time: None,
        }
    }

    fn remb_packet(ssrc: u32, sent_at_us: i64, is_video: bool) -> ReceivedRtpPacket {
        ReceivedRtpPacket {
            ssrc,
            wide_sequence_number: None,
            abs_send_time: Some(time::us_to_abs_send_time(sent_at_us)),
            ..transport_cc_packet(0, is_video)
        }
    }

    /// Bitrate and SSRCs of the REMBs, being `None` the transport-cc feedback.
    fn sent(
        controller: &mut ReceiverTransportCongestionController,
    ) -> Vec<Option<(i64, Vec<u32>)>> {
        std::iter::from_fn(|| controller.poll_event())
            .map(|packet| match packet {
                rtcp::Packet::Remb(remb) => Some((remb.bitrate, remb.ssrcs)),
                rtcp::Packet::TransportWideCc(_) => None,
                packet => panic!("{packet:?}"),
            })
            .collect()
    }

    #[test]
    fn transport_cc() {
        for is_video in [true, false] {
            let mut controller = controller();

            assert_eq!(controller.next_timeout(), None);

            for idx in 0..10 {
                let now_us = START_US + i64::from(idx) * STEP_US;

                controller.receive_rtp_packet(&transport_cc_packet(idx, is_video), now_us, now_us);
            }

            assert_eq!(sent(&mut controller), []);
            controller.handle_timeout(controller.next_timeout().unwrap());
            assert_eq!(sent(&mut controller), [None]);
            assert_eq!(controller.available_bitrate(), None);
        }
    }

    #[test]
    fn ccfb() {
        let mut controller = controller();
        let packet = ReceivedRtpPacket {
            // It prevails even if the packet has the extensions of the others.
            abs_send_time: Some(1),
            ecn: Ecn::Ce,
            ..transport_cc_packet(7, true)
        };

        controller.set_ccfb(true, 0);
        controller.receive_rtp_packet(&packet, START_US, START_US);
        controller.handle_timeout(controller.next_timeout().unwrap());

        let Some(rtcp::Packet::Ccfb(feedback)) = controller.poll_event() else {
            panic!();
        };

        assert_eq!(feedback.streams[0].packets().count(), 1);
        assert_eq!(controller.available_bitrate(), None);
        // It is not forgotten.
        controller.set_ccfb(true, 0);
        controller.receive_rtp_packet(
            &ReceivedRtpPacket {
                sequence_number: 9,
                ..packet
            },
            START_US,
            START_US,
        );
        controller.handle_timeout(START_US + 1_000_000);
        assert!(matches!(
            controller.poll_event(),
            Some(rtcp::Packet::Ccfb(feedback)) if feedback.streams[0].packets().count() == 2
        ));

        controller.set_ccfb(false, 0);
        controller.receive_rtp_packet(&transport_cc_packet(10, true), START_US, START_US);
        controller.handle_timeout(START_US + 2_000_000);
        assert_eq!(sent(&mut controller), [None]);
    }

    #[test]
    fn remb() {
        let mut controller = controller();
        let mut now_us = START_US;

        // Those with transport-cc do not take part in the estimation.
        for idx in 0..5 {
            now_us += STEP_US;
            controller.receive_rtp_packet(&transport_cc_packet(idx, true), now_us, now_us);
            controller.receive_rtp_packet(
                &remb_packet(1 + u32::from(idx % 2), now_us, true),
                now_us,
                now_us,
            );
        }

        let bitrate = controller.available_bitrate().unwrap();

        assert_eq!(sent(&mut controller), [Some((bitrate, vec![1, 2]))]);
        controller.remove_stream(2);
        now_us += 250_000;
        controller.receive_rtp_packet(&remb_packet(1, now_us, true), now_us, now_us);
        assert_eq!(sent(&mut controller)[0].as_ref().unwrap().1, [1]);
        controller.handle_timeout(now_us);
        assert_eq!(sent(&mut controller), [None]);
    }

    #[test]
    fn audio_is_not_estimated() {
        let mut controller = controller();

        for idx in 1..=5 {
            let now_us = START_US + idx * STEP_US;

            controller.receive_rtp_packet(&remb_packet(1, now_us, false), now_us, now_us);
        }

        assert_eq!(sent(&mut controller), []);
        assert_eq!(controller.available_bitrate(), None);
    }

    #[test]
    fn max_incoming_bitrate() {
        let mut controller = controller();

        controller.set_max_incoming_bitrate(Some(500_000), START_US);
        assert_eq!(sent(&mut controller), [Some((500_000, vec![]))]);
        controller.set_max_incoming_bitrate(None, START_US);
        assert_eq!(sent(&mut controller), [Some((0, vec![]))]);

        let now_us = START_US + 1_501_000;

        controller.receive_rtp_packet(&transport_cc_packet(0, true), now_us, now_us);
        assert_eq!(sent(&mut controller), [Some((0, vec![]))]);
    }
}
