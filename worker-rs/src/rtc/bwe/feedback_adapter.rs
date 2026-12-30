//! Conversion of transport-cc feedback into results of the sent packets.

use super::send_packet_history::SendPacketHistory;
use super::types::{PacketResult, TransportPacketsFeedback};
use crate::logger::ms_debug_tag;
use crate::rtc::rtcp::TransportWideCc;

const MS_CLASS: &str = "RTC::BWE::FeedbackAdapter";

/// Arrival times come from the remote clock and their base time wraps. The first feedback is anchored
/// to the time at which it was received, and the others advance that anchor.
#[derive(Debug, Clone, Default)]
pub(crate) struct FeedbackAdapter {
    current_offset_us: i64,
    last_base_time_us: Option<i64>,
}

impl FeedbackAdapter {
    /// `None` if none of its packets is in the history or if it has no receive deltas.
    pub(crate) fn process(
        &mut self,
        feedback: &TransportWideCc,
        history: &mut SendPacketHistory,
        received_at_us: i64,
    ) -> Option<TransportPacketsFeedback> {
        if feedback.packet_status_count() == 0 || !feedback.has_deltas() {
            ms_debug_tag!(
                Bwe,
                "ProcessTransportWideCcFeedback",
                "feedback without packets or receive deltas"
            );

            return None;
        }

        self.current_offset_us = match self.last_base_time_us {
            None => received_at_us,
            Some(last_base_time_us) => {
                let base_delta_us = feedback.base_delta_us(last_base_time_us);

                if base_delta_us < -self.current_offset_us {
                    ms_debug_tag!(
                        Bwe,
                        "ProcessTransportWideCcFeedback",
                        "base time of the feedback moved too far back, anchoring it again [baseDelta:{base_delta_us} us]"
                    );

                    received_at_us
                } else {
                    self.current_offset_us + base_delta_us
                }
            }
        };
        self.last_base_time_us = Some(feedback.base_time_us());

        let packets: Vec<_> = feedback
            .packets()
            .filter_map(|(wire_sequence_number, since_base_us)| {
                let sequence_number = history.unwrap_sequence_number(wire_sequence_number);

                Some(PacketResult {
                    sent_packet: history
                        .retrieve_packet(sequence_number, since_base_us.is_some())?,
                    receive_time_us: since_base_us
                        .map(|since_base_us| self.current_offset_us + since_base_us),
                })
            })
            .collect();

        if packets.len() < usize::from(feedback.packet_status_count()) {
            ms_debug_tag!(
                Bwe,
                "ProcessTransportWideCcFeedback",
                "could not resolve {} of the {} reported packets, packets reordered or history too small",
                usize::from(feedback.packet_status_count()) - packets.len(),
                feedback.packet_status_count()
            );
        }

        (!packets.is_empty()).then_some(TransportPacketsFeedback {
            feedback_time_us: received_at_us,
            packets,
        })
    }
}
