//! Stream resets (RFC 6525), which are how WebRTC closes data channels.
//!
//! Only outgoing streams can be reset, and there is just one ongoing request at a time. The peer
//! needs to receive everything sent in those streams before resetting them. If it did not yet, it
//! replies "in progress" and the request is sent again later.

use super::tcb::{Context, TransmissionControlBlock};
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::sctp::packet::chunk::Chunk;
use crate::rtc::sctp::packet::parameter::{
    OutgoingSsnResetRequest, Parameter, ReconfigurationResponse, ReconfigurationResult,
};
use crate::rtc::sctp::packet::{PacketBuilder, COMMON_HEADER_LEN};
use crate::rtc::sctp::timer::BackoffTimer;
use crate::rtc::sctp::types::{AssociationEvent, ErrorKind};

const MS_CLASS: &str = "RTC::SCTP::StreamResetHandler";

/// Length of the header of the RE-CONFIG chunk.
const RE_CONFIG_HEADER_LEN: usize = 4;

/// Request sent to the peer.
#[derive(Debug, Clone)]
struct CurrentRequest {
    request_seq: u32,
    /// Our last assigned TSN.
    sender_last_assigned_tsn: u32,
    stream_ids: Vec<u16>,
    /// The peer replied "in progress", so the next expiration of the timer is not an error.
    is_deferred: bool,
}

/// Request received from the peer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IncomingRequest {
    sender_last_assigned_tsn: u32,
    stream_ids: Vec<u16>,
}

#[derive(Debug, Clone)]
pub(super) struct StreamReset {
    pub(super) timer: BackoffTimer,
    next_outgoing_request_seq: u32,
    current_request: Option<CurrentRequest>,
    last_processed_request_seq: u32,
    last_processed_request_result: ReconfigurationResult,
    /// Request waiting for more data to be received.
    deferred_request: Option<IncomingRequest>,
    /// Previously deferred request that was already performed. The peer does not know it, so it
    /// will send it again with other sequence number.
    performed_deferred_request: Option<IncomingRequest>,
}

impl StreamReset {
    pub(super) fn new(local_initial_tsn: u32, remote_initial_tsn: u32) -> Self {
        Self {
            timer: BackoffTimer::exponential(0, None, None),
            next_outgoing_request_seq: local_initial_tsn,
            current_request: None,
            last_processed_request_seq: remote_initial_tsn.wrapping_sub(1),
            last_processed_request_result: ReconfigurationResult::SuccessNothingToDo,
            deferred_request: None,
            performed_deferred_request: None,
        }
    }

    /// Whether it is a retransmission of the last request, or `None` if it is neither it nor the
    /// next one.
    fn is_retransmission(&self, request_seq: u32) -> Option<bool> {
        match request_seq.wrapping_sub(self.last_processed_request_seq) {
            0 => Some(true),
            1 => Some(false),
            _ => {
                ms_warn_tag!(
                    Sctp,
                    "ValidateReqSeqNbr",
                    "bad request sequence number {request_seq}"
                );

                None
            }
        }
    }
}

impl TransmissionControlBlock {
    /// Queued messages in those streams are discarded, and the request is sent by calling
    /// `may_send_stream_reset_request()`.
    pub(super) fn reset_streams(&mut self, ctx: &mut Context<'_>, stream_ids: &[u16]) {
        for stream_id in stream_ids {
            ctx.send_queue
                .prepare_reset_stream(*stream_id, &mut ctx.output.events);
        }
    }

    pub(super) fn should_send_stream_reset_request(&self, ctx: &Context<'_>) -> bool {
        self.stream_reset.current_request.is_none()
            && ctx.send_queue.has_streams_ready_to_be_reset()
    }

    /// Returns `false` if the request does not fit in the packet, so it must be sent in other one.
    /// If it does not even fit in an empty one, the reset is cancelled.
    ///
    /// `should_send_stream_reset_request()` must be checked before.
    pub(super) fn add_stream_reset_request(
        &mut self,
        ctx: &mut Context<'_>,
        packet: &mut PacketBuilder,
    ) -> bool {
        let chunk_len = RE_CONFIG_HEADER_LEN
            + OutgoingSsnResetRequest::len_for(
                ctx.send_queue.number_of_streams_ready_to_be_reset(),
            );

        if chunk_len > packet.available_len() {
            if COMMON_HEADER_LEN + chunk_len > self.options.max_packet_len() {
                ms_warn_tag!(
                    Sctp,
                    "AddStreamResetRequest",
                    "stream reset request too large to be sent, cancelling it [len:{chunk_len}]"
                );

                let stream_ids = ctx.send_queue.begin_reset_streams();

                ctx.send_queue.rollback_reset_streams();
                ctx.output
                    .events
                    .push_back(AssociationEvent::StreamsResetFailed {
                        stream_ids,
                        message: "stream reset request too large to be sent",
                    });
            }

            return false;
        }

        let request_seq = self.stream_reset.next_outgoing_request_seq;

        self.stream_reset.next_outgoing_request_seq = request_seq.wrapping_add(1);
        self.stream_reset.current_request = Some(CurrentRequest {
            request_seq,
            sender_last_assigned_tsn: self.retransmission_queue.last_assigned_tsn(),
            stream_ids: ctx.send_queue.begin_reset_streams(),
            is_deferred: false,
        });
        self.retransmission_queue.begin_reset_streams();
        self.start_stream_reset_timer(ctx.now_us);
        self.add_current_request(packet);

        true
    }

    fn start_stream_reset_timer(&mut self, now_us: i64) {
        let rto_us = self.rto_us();

        self.stream_reset.timer.set_base_timeout_us(rto_us);
        self.stream_reset.timer.start(now_us);
    }

    fn add_current_request(&self, packet: &mut PacketBuilder) {
        let Some(request) = &self.stream_reset.current_request else {
            return;
        };

        packet.add(&Chunk::ReConfig(vec![Parameter::OutgoingSsnResetRequest(
            OutgoingSsnResetRequest {
                request_seq: request.request_seq,
                response_seq: request.request_seq,
                sender_last_assigned_tsn: request.sender_last_assigned_tsn,
                stream_ids: request.stream_ids.clone(),
            },
        )]));
    }

    pub(super) fn handle_re_config(&mut self, ctx: &mut Context<'_>, parameters: &[Parameter<'_>]) {
        if !are_valid_re_config_parameters(parameters) {
            ms_warn_tag!(
                Sctp,
                "HandleReceivedReConfigChunk",
                "invalid set of RE-CONFIG parameters"
            );
            ctx.output
                .error(ErrorKind::ParseFailed, "invalid RE-CONFIG command received");

            return;
        }

        let mut responses = Vec::new();

        for parameter in parameters {
            let (request_seq, result) = match parameter {
                Parameter::OutgoingSsnResetRequest(request) => {
                    let result = self.handle_outgoing_ssn_reset_request(ctx, request);

                    (request.request_seq, result)
                }
                Parameter::IncomingSsnResetRequest { request_seq, .. } => {
                    let result = self.handle_incoming_ssn_reset_request(*request_seq);

                    (*request_seq, result)
                }
                Parameter::ReconfigurationResponse(response) => {
                    self.handle_reconfiguration_response(ctx, response);

                    continue;
                }
                _ => continue,
            };

            responses.push(Parameter::ReconfigurationResponse(
                ReconfigurationResponse::new(request_seq, result),
            ));
        }

        if !responses.is_empty() {
            let mut packet = self.create_packet();

            packet.add(&Chunk::ReConfig(responses));
            self.send(ctx, packet);
        }
    }

    /// The peer wants to reset its outgoing streams. Returns the result to be sent.
    fn handle_outgoing_ssn_reset_request(
        &mut self,
        ctx: &mut Context<'_>,
        request: &OutgoingSsnResetRequest,
    ) -> ReconfigurationResult {
        let state = &mut self.stream_reset;
        let Some(is_retransmission) = state.is_retransmission(request.request_seq) else {
            return ReconfigurationResult::ErrorBadSequenceNumber;
        };
        let performed_deferred_request = state.performed_deferred_request.take();

        // The peer did not receive the response.
        if is_retransmission
            && state.last_processed_request_result != ReconfigurationResult::InProgress
        {
            return state.last_processed_request_result;
        }

        let incoming_request = IncomingRequest {
            sender_last_assigned_tsn: request.sender_last_assigned_tsn,
            stream_ids: request.stream_ids.clone(),
        };

        // Otherwise it is a new request, or one "in progress" sent again (with the same sequence
        // number or, wrongly, with a new one).
        state.last_processed_request_seq = request.request_seq;
        state.last_processed_request_result =
            if performed_deferred_request.as_ref() == Some(&incoming_request) {
                // Do not reset the streams again, there may be already data sent after the reset.
                ReconfigurationResult::SuccessPerformed
            } else if self
                .data_tracker
                .is_later_than_cumulative_acked_tsn(request.sender_last_assigned_tsn)
            {
                // RFC 6525 section 5.2.2: "If the Sender's Last Assigned TSN is greater than the
                // cumulative acknowledgment point, then the endpoint MUST enter 'deferred reset
                // processing'."
                self.reassembly_queue
                    .enter_deferred_reset(request.sender_last_assigned_tsn, &request.stream_ids);
                state.deferred_request.get_or_insert(incoming_request);

                ReconfigurationResult::InProgress
            } else {
                state.deferred_request = None;
                self.reassembly_queue
                    .reset_streams_and_leave_deferred_reset(&request.stream_ids);
                ctx.output
                    .events
                    .push_back(AssociationEvent::InboundStreamsReset(
                        incoming_request.stream_ids,
                    ));

                ReconfigurationResult::SuccessPerformed
            };

        state.last_processed_request_result
    }

    /// The peer wants us to reset our outgoing streams. This is not supported, but replies that
    /// there is nothing to do.
    fn handle_incoming_ssn_reset_request(&mut self, request_seq: u32) -> ReconfigurationResult {
        if self.stream_reset.is_retransmission(request_seq).is_none() {
            return ReconfigurationResult::ErrorBadSequenceNumber;
        }

        self.stream_reset.last_processed_request_seq = request_seq;
        self.stream_reset.last_processed_request_result = ReconfigurationResult::SuccessNothingToDo;

        ReconfigurationResult::SuccessNothingToDo
    }

    fn handle_reconfiguration_response(
        &mut self,
        ctx: &mut Context<'_>,
        response: &ReconfigurationResponse,
    ) {
        // The timer keeps running, so the request will be sent again.
        let Ok(result) = response.result else {
            ctx.output.error(
                ErrorKind::ParseFailed,
                "invalid Reconfiguration Response result",
            );

            return;
        };
        let Some(mut request) = self
            .stream_reset
            .current_request
            .take_if(|request| request.request_seq == response.response_seq)
        else {
            return;
        };

        self.stream_reset.timer.stop();

        match result {
            ReconfigurationResult::SuccessNothingToDo | ReconfigurationResult::SuccessPerformed => {
                ctx.send_queue.commit_reset_streams();
                ctx.output
                    .events
                    .push_back(AssociationEvent::StreamsResetPerformed(request.stream_ids));
            }
            ReconfigurationResult::InProgress => {
                // It will be sent again once the timer expires.
                request.is_deferred = true;
                self.stream_reset.current_request = Some(request);
                self.start_stream_reset_timer(ctx.now_us);
            }
            ReconfigurationResult::ErrorRequestAlreadyInProgress
            | ReconfigurationResult::Denied
            | ReconfigurationResult::ErrorWrongSsn
            | ReconfigurationResult::ErrorBadSequenceNumber => {
                ms_warn_tag!(
                    Sctp,
                    "HandleReceivedReconfigurationResponseParameter",
                    "reset stream error [requestSeq:{}, result:{}]",
                    request.request_seq,
                    result.as_str()
                );
                ctx.send_queue.rollback_reset_streams();
                ctx.output
                    .events
                    .push_back(AssociationEvent::StreamsResetFailed {
                        stream_ids: request.stream_ids,
                        message: result.as_str(),
                    });
            }
        }
    }

    /// Must be called after processing each packet. Performs the deferred reset, if any, once
    /// everything sent before it was received. If so, returns `true` and there may be messages to
    /// be delivered.
    pub(super) fn may_leave_deferred_reset(&mut self, ctx: &mut Context<'_>) -> bool {
        let Some(request) = self.stream_reset.deferred_request.take_if(|request| {
            !self
                .data_tracker
                .is_later_than_cumulative_acked_tsn(request.sender_last_assigned_tsn)
        }) else {
            return false;
        };

        self.reassembly_queue
            .reset_streams_and_leave_deferred_reset(&request.stream_ids);
        ctx.output
            .events
            .push_back(AssociationEvent::InboundStreamsReset(
                request.stream_ids.clone(),
            ));
        self.stream_reset.performed_deferred_request = Some(request);
        self.stream_reset.last_processed_request_result = ReconfigurationResult::SuccessPerformed;

        true
    }

    /// Returns `false` if there are too many errors, so the association must be closed.
    #[must_use]
    pub(super) fn handle_stream_reset_timer(&mut self, ctx: &mut Context<'_>) -> bool {
        ms_debug_tag!(
            Sctp,
            "OnReConfigTimer",
            "re-config timer has expired [expirations:{}]",
            self.stream_reset.timer.expiration_count()
        );

        let rto_us = self.rto_us();
        let Some(request) = &mut self.stream_reset.current_request else {
            return true;
        };

        if request.is_deferred {
            request.is_deferred = false;
        } else if !self.tx_error_counter.increment("RECONFIG timeout") {
            return false;
        }

        let mut packet = self.create_packet();

        self.add_current_request(&mut packet);
        self.send(ctx, packet);
        self.stream_reset.timer.set_base_timeout_us(rto_us);

        true
    }
}

/// See RFC 6525 section 3.1.
fn are_valid_re_config_parameters(parameters: &[Parameter<'_>]) -> bool {
    use Parameter::{
        AddIncomingStreamsRequest, AddOutgoingStreamsRequest, IncomingSsnResetRequest,
        OutgoingSsnResetRequest, SsnTsnResetRequest,
    };

    matches!(
        parameters,
        [OutgoingSsnResetRequest(_)
            | IncomingSsnResetRequest { .. }
            | SsnTsnResetRequest { .. }
            | AddOutgoingStreamsRequest { .. }
            | AddIncomingStreamsRequest { .. }
            | Parameter::ReconfigurationResponse(_)]
            | [OutgoingSsnResetRequest(_), IncomingSsnResetRequest { .. }]
            | [IncomingSsnResetRequest { .. }, OutgoingSsnResetRequest(_)]
            | [
                AddOutgoingStreamsRequest { .. },
                AddIncomingStreamsRequest { .. }
            ]
            | [
                AddIncomingStreamsRequest { .. },
                AddOutgoingStreamsRequest { .. }
            ]
            | [
                Parameter::ReconfigurationResponse(_),
                OutgoingSsnResetRequest(_)
            ]
            | [
                OutgoingSsnResetRequest(_),
                Parameter::ReconfigurationResponse(_)
            ]
            | [
                Parameter::ReconfigurationResponse(_),
                Parameter::ReconfigurationResponse(_)
            ]
    )
}
