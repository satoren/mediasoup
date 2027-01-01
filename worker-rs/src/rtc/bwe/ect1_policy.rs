//! Decision of whether to send packets marked as ECT(1), which gives them the treatment of L4S
//! (RFC 9331) in the routers that support it.
//!
//! Port of `Ect1Policy` of libwebrtc.

use super::types::PacketResult;
use crate::logger::ms_debug_tag;
use crate::rtc::ecn::Ecn;

const MS_CLASS: &str = "RTC::BWE::Ect1Policy";

/// Time sending marked packets without getting feedback after which the path is supposed to drop
/// them. It is shorter if none of them was ever acknowledged. The other one gives time to ICE for
/// finding another path if this one is broken.
const FEEDBACK_TIMEOUT_BEFORE_ACK_US: i64 = 500_000;
const FEEDBACK_TIMEOUT_AFTER_ACK_US: i64 = 5_000_000;
/// Maximum time between two packets that counts as time sending.
const MAX_SEND_GAP_US: i64 = 200_000;

/// Marked packets are sent unless the path removes the mark or drops them, until the path changes.
///
/// Feedback may be missing for other reasons, so once it is back they are tried again, once.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ect1Policy {
    /// Packets sent before went through another path.
    path_changed_us: Option<i64>,
    /// Whether the path removes the mark.
    bleached: bool,
    /// Whether the path drops marked packets.
    dropped: bool,
    retried: bool,
    /// Whether some packet arrived with its mark.
    acknowledged: bool,
    without_feedback_us: i64,
    last_sent_us: Option<i64>,
}

impl Ect1Policy {
    pub(crate) fn path_changed(&mut self, now_us: i64) {
        *self = Self {
            path_changed_us: Some(now_us),
            ..Default::default()
        };
    }

    pub(crate) fn must_mark(&self) -> bool {
        !self.bleached && !self.dropped
    }

    pub(crate) fn packet_sent(&mut self, ecn: Ecn, now_us: i64) {
        let last_sent_us = self.last_sent_us.replace(now_us);

        if ecn != Ecn::Ect1 {
            return;
        }

        if let Some(last_sent_us) = last_sent_us {
            self.without_feedback_us += (now_us - last_sent_us).clamp(0, MAX_SEND_GAP_US);
        }

        let timeout_us = if self.acknowledged {
            FEEDBACK_TIMEOUT_AFTER_ACK_US
        } else {
            FEEDBACK_TIMEOUT_BEFORE_ACK_US
        };

        if !self.dropped && self.without_feedback_us > timeout_us {
            ms_debug_tag!(
                Bwe,
                "PacketSent",
                "no feedback about ECT(1) packets, not sending them anymore"
            );
            self.dropped = true;
        }
    }

    pub(crate) fn feedback_received(&mut self, packets: &[PacketResult]) {
        // Something arrives, so the path is not dropping everything.
        self.without_feedback_us = 0;

        let mut acknowledged = false;

        for packet in packets {
            // NOTE: If there are several copies of a packet it is unknown which one is reported.
            if packet.sent_packet.ecn != Ecn::Ect1
                || !packet.received
                || packet.receive_time_us.is_none()
                || self
                    .path_changed_us
                    .is_some_and(|changed_us| packet.sent_packet.send_time_us < changed_us)
            {
                continue;
            }

            match packet.ecn {
                Ecn::Ect1 | Ecn::Ce => acknowledged = true,
                // NOTE: Unlike libwebrtc, ECT(0) is also wrong. The path would be asking routers for
                // the classic marks, which mean something else.
                Ecn::NotEct | Ecn::Ect0 => {
                    if !self.bleached {
                        ms_debug_tag!(
                            Bwe,
                            "FeedbackReceived",
                            "the path does not preserve ECT(1), not sending it anymore"
                        );
                    }

                    self.bleached = true;
                }
            }
        }

        if acknowledged {
            self.acknowledged = true;
            self.dropped = false;
            self.retried = false;
        } else if self.dropped && !self.retried {
            self.dropped = false;
            self.retried = true;
            // If it fails again it must not take that long to notice.
            self.acknowledged = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::SentPacket;
    use super::*;

    const START_US: i64 = 100_000_000;
    const INTERVAL_US: i64 = 20_000;

    /// Packet sent at the given time as ECT(1), and how it arrived.
    fn result(send_time_us: i64, ecn: Ecn) -> PacketResult {
        PacketResult {
            sent_packet: SentPacket {
                send_time_us,
                ecn: Ecn::Ect1,
                ..Default::default()
            },
            received: true,
            receive_time_us: Some(send_time_us + 1),
            ecn,
        }
    }

    /// Sends packets without feedback, and returns how long until they are not marked anymore.
    fn send_until_unmarked(policy: &mut Ect1Policy, now_us: &mut i64, interval_us: i64) -> i64 {
        let start_us = *now_us;

        while policy.must_mark() {
            assert!(*now_us - start_us < 60_000_000);
            policy.packet_sent(Ecn::Ect1, *now_us);
            *now_us += interval_us;
        }

        *now_us - start_us
    }

    #[test]
    fn bleaching() {
        for (ecn, must_mark) in [
            (Ecn::Ect1, true),
            (Ecn::Ce, true),
            (Ecn::NotEct, false),
            (Ecn::Ect0, false),
        ] {
            let mut policy = Ect1Policy::default();

            assert!(policy.must_mark());
            policy.feedback_received(&[result(START_US, ecn)]);
            assert_eq!(policy.must_mark(), must_mark, "{ecn:?}");
            // It is forever.
            policy.feedback_received(&[result(START_US, Ecn::Ect1)]);
            assert_eq!(policy.must_mark(), must_mark);

            // Until the path changes, no matter what is told about the previous one.
            policy.path_changed(START_US + 1);
            policy.feedback_received(&[result(START_US, Ecn::NotEct)]);
            assert!(policy.must_mark());
            policy.feedback_received(&[result(START_US + 1, Ecn::NotEct)]);
            assert!(!policy.must_mark());
        }
    }

    #[test]
    fn unmarked_and_lost_packets_do_not_matter() {
        let mut policy = Ect1Policy::default();
        let not_marked = PacketResult {
            sent_packet: SentPacket::default(),
            ..result(START_US, Ecn::NotEct)
        };
        let lost = PacketResult {
            received: false,
            receive_time_us: None,
            ..result(START_US, Ecn::NotEct)
        };

        policy.feedback_received(&[not_marked, lost]);
        assert!(policy.must_mark());
    }

    #[test]
    fn drops() {
        let mut policy = Ect1Policy::default();
        let mut now_us = START_US;
        let mut elapsed_us = Vec::new();

        elapsed_us.push(send_until_unmarked(&mut policy, &mut now_us, INTERVAL_US));
        // It is tried again just once.
        policy.feedback_received(&[]);
        elapsed_us.push(send_until_unmarked(&mut policy, &mut now_us, INTERVAL_US));
        policy.feedback_received(&[]);
        assert!(!policy.must_mark());
        // Unless it is known to work.
        policy.feedback_received(&[result(now_us, Ecn::Ce)]);
        elapsed_us.push(send_until_unmarked(&mut policy, &mut now_us, INTERVAL_US));
        policy.feedback_received(&[]);
        elapsed_us.push(send_until_unmarked(&mut policy, &mut now_us, INTERVAL_US));

        for (elapsed_us, expected_us) in elapsed_us
            .into_iter()
            .zip([500_000, 500_000, 5_000_000, 500_000])
        {
            assert!((expected_us..=expected_us + 3 * INTERVAL_US).contains(&elapsed_us));
        }
    }

    #[test]
    fn silence_is_not_a_drop() {
        let mut policy = Ect1Policy::default();
        let mut now_us = START_US;

        // 3 gaps of 200 ms are needed.
        assert_eq!(
            send_until_unmarked(&mut policy, &mut now_us, 10_000_000),
            40_000_000
        );
    }
}
