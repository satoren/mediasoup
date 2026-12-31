//! SCTP association: handshake, shutdown and dispatching of the received chunks.

mod capabilities;
mod heartbeat;
mod output;
mod state_cookie;
mod stream_reset;
mod tcb;
#[cfg(test)]
mod tests;

use super::options::{SctpOptions, SendMessageOptions};
use super::packet::chunk::{
    chunk_type, Chunk, DataChunk, ForwardTsnChunk, InitChunk, SackChunk, UnknownChunk,
    DATA_HEADER_LEN,
};
use super::packet::error_cause::ErrorCause;
use super::packet::parameter::Parameter;
use super::packet::{Packet, PacketBuilder, COMMON_HEADER_LEN};
use super::rx::reassembly_queue::min_max_len_for;
use super::timer::BackoffTimer;
use super::tx::send_queue::SendQueue;
use super::types::{
    AssociationEvent, AssociationMetrics, AssociationState, ErrorKind, Message, ResetStreamsStatus,
    SctpImplementation, SendMessageStatus, ZeroChecksumMethod,
};
use crate::fbs::rtc::sctp::types as fbs;
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::utils::crypto::{random_bytes, random_u32};
use crate::utils::time::us_to_ms;
use capabilities::{Capabilities, NegotiatedCapabilities};
use mediasoup_types::SctpParameters;
use output::Output;
use state_cookie::{determine_sctp_implementation, Secret, StateCookie, VALID_COOKIE_LIFE_US};
use std::borrow::Cow;
use std::mem;
use tcb::{Context, TcbParameters, TransmissionControlBlock};

const MS_CLASS: &str = "RTC::SCTP::Association";

/// States in RFC 9260 section 4. There is a TCB since `CookieEchoed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    New,
    Closed,
    CookieWait,
    CookieEchoed,
    Established,
    ShutdownPending,
    ShutdownSent,
    ShutdownReceived,
    ShutdownAckSent,
}

/// See the documentation of the `sctp` module.
#[derive(Debug)]
pub(crate) struct Association {
    options: SctpOptions,
    is_data_channel: bool,
    /// Whether to connect when something is received, which only tests disable.
    connect_on_received_data: bool,
    state: State,
    output: Output,
    send_queue: SendQueue,
    /// Our verification tag and initial TSN since the INIT is sent.
    local_init: (u32, u32),
    tcb: Option<Box<TransmissionControlBlock>>,
    t1_init_timer: BackoffTimer,
    t1_cookie_timer: BackoffTimer,
    t2_shutdown_timer: BackoffTimer,
    /// Used to authenticate our State Cookies, if enabled.
    state_cookie_secret: Option<Secret>,
    tx_messages_count: u64,
    rx_packets_count: u64,
    rx_messages_count: u64,
    peer_implementation: SctpImplementation,
}

impl Association {
    pub(crate) fn new(mut options: SctpOptions, is_data_channel: bool) -> Self {
        let min_window_size =
            min_max_len_for(options.max_receive_message_size + options.max_message_overhead);

        if options.max_receiver_window_buffer_size < min_window_size {
            ms_debug_tag!(
                Sctp,
                "Association",
                "raising maxReceiverWindowBufferSize {} to {min_window_size}",
                options.max_receiver_window_buffer_size
            );

            options.max_receiver_window_buffer_size = min_window_size;
        }

        let new_timer = |base_timeout_us, max_restarts| {
            BackoffTimer::exponential(
                base_timeout_us,
                options.timer_max_backoff_timeout_us,
                max_restarts,
            )
        };

        Self {
            is_data_channel,
            connect_on_received_data: true,
            state: State::New,
            output: Output::default(),
            send_queue: SendQueue::new(&options),
            local_init: (0, 0),
            tcb: None,
            t1_init_timer: new_timer(options.t1_init_timeout_us, options.max_init_retransmissions),
            t1_cookie_timer: new_timer(
                options.t1_cookie_timeout_us,
                options.max_init_retransmissions,
            ),
            t2_shutdown_timer: new_timer(
                options.t2_shutdown_timeout_us,
                options.max_retransmissions,
            ),
            state_cookie_secret: options.require_authenticated_cookie.then(random_bytes),
            tx_messages_count: 0,
            rx_packets_count: 0,
            rx_messages_count: 0,
            peer_implementation: SctpImplementation::Unknown,
            options,
        }
    }

    /// Starts the association by sending an INIT, unless it was already started or closed.
    pub(crate) fn connect(&mut self, now_us: i64) {
        if self.state != State::New {
            return;
        }

        self.local_init = (random_verification_tag(), random_u32());
        self.send_init();
        self.t1_init_timer.start(now_us);
        self.set_state(State::CookieWait, "connect() called");
        self.output.events.push_back(AssociationEvent::Connecting);
        self.assert_is_consistent();
    }

    /// Closes the association once all the data is sent, so it takes some time.
    ///
    /// NOTE: The C++ worker never uses it, neither does libwebrtc.
    // NOTE: Transports use `close()` since they cannot wait for the peer.
    #[allow(dead_code)]
    pub(crate) fn shutdown(&mut self, now_us: i64) {
        if matches!(self.state, State::New | State::Closed) || self.is_shutting_down() {
            return;
        }

        if self.tcb.is_some() {
            // NOTE: The T1-cookie timer, if running, must go on since nothing else sends the
            // COOKIE-ECHO again.
            self.t1_init_timer.stop();
            self.set_state(State::ShutdownPending, "shutdown() called");
            self.may_send_shutdown_or_shutdown_ack(now_us);
        } else {
            self.internal_close(ErrorKind::Success, "");
        }

        self.assert_is_consistent();
    }

    /// Closes the association right now, by sending an ABORT if there is a peer.
    pub(crate) fn close(&mut self) {
        if matches!(self.state, State::New | State::Closed) {
            return;
        }

        self.send_abort(ErrorCause::UserInitiatedAbort(b"close() called"));
        self.internal_close(ErrorKind::Success, "");
        self.assert_is_consistent();
    }

    /// Queues a message. It is allowed before the association is established.
    pub(crate) fn send_message(
        &mut self,
        message: Message,
        options: &SendMessageOptions,
        now_us: i64,
    ) -> SendMessageStatus {
        let status = self.queue_message(message, options, now_us);

        if status == SendMessageStatus::Success {
            self.send_buffered_packets(now_us, /*add_cookie_ack*/ false);
        }

        self.assert_is_consistent();

        status
    }

    /// Same as `send_message()` but it may send many messages in a single packet.
    #[cfg(test)]
    pub(crate) fn send_many_messages(
        &mut self,
        messages: impl IntoIterator<Item = Message>,
        options: &SendMessageOptions,
        now_us: i64,
    ) -> Vec<SendMessageStatus> {
        let statuses = messages
            .into_iter()
            .map(|message| self.queue_message(message, options, now_us))
            .collect();

        self.send_buffered_packets(now_us, /*add_cookie_ack*/ false);
        self.assert_is_consistent();

        statuses
    }

    fn queue_message(
        &mut self,
        message: Message,
        options: &SendMessageOptions,
        now_us: i64,
    ) -> SendMessageStatus {
        let len = message.payload.len();
        let (status, kind, error) = if len == 0 {
            (
                SendMessageStatus::ErrorMessageEmpty,
                ErrorKind::ProtocolViolation,
                "cannot send empty message",
            )
        } else if len > self.options.max_send_message_size + self.options.max_message_overhead {
            (
                SendMessageStatus::ErrorMessageTooLarge,
                ErrorKind::ProtocolViolation,
                "cannot send too large message",
            )
        } else if self.is_shutting_down() {
            // RFC 9260 section 9.2: "An endpoint SHOULD reject any new data request from its upper
            // layer if it is in the SHUTDOWN-PENDING, SHUTDOWN-SENT, SHUTDOWN-RECEIVED, or
            // SHUTDOWN-ACK-SENT state."
            (
                SendMessageStatus::ErrorShuttingDown,
                ErrorKind::WrongSequence,
                "cannot send message as the association is shutting down",
            )
        } else if self.send_queue.total_buffered_amount() >= self.options.max_send_buffer_size
            || self.send_queue.stream_buffered_amount(message.stream_id)
                >= self.options.per_stream_send_queue_limit
        {
            (
                SendMessageStatus::ErrorResourceExhaustion,
                ErrorKind::ResourceExhaustion,
                "cannot send message as the send queue is full",
            )
        } else {
            self.tx_messages_count += 1;
            self.send_queue.add_message(now_us, message, options);

            return SendMessageStatus::Success;
        };

        if let Some(lifecycle_id) = options.lifecycle_id {
            self.output
                .events
                .push_back(AssociationEvent::LifecycleMessageEnd(lifecycle_id));
        }

        self.output.error(kind, error);

        status
    }

    /// Resets the given outgoing streams. Their queued messages are discarded, unless already
    /// partially sent. The result is reported by an event.
    pub(crate) fn reset_streams(&mut self, stream_ids: &[u16], now_us: i64) -> ResetStreamsStatus {
        let Some((tcb, mut ctx)) = self.tcb(now_us) else {
            return ResetStreamsStatus::NotConnected;
        };

        if !tcb.parameters.capabilities.re_config {
            return ResetStreamsStatus::NotSupported;
        }

        tcb.reset_streams(&mut ctx, stream_ids);
        self.may_send_stream_reset_request(now_us);
        self.assert_is_consistent();

        ResetStreamsStatus::Performed
    }

    /// Next packet to be sent to the peer. It must be called until it returns `None` after calling
    /// any other method that takes the time, and after `close()`.
    pub(crate) fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.output.packets.pop_front()
    }

    /// Next event. It must be called in the same cases as `poll_transmit()`.
    pub(crate) fn poll_event(&mut self) -> Option<AssociationEvent> {
        self.output.events.pop_front()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        [
            self.t1_init_timer.next_timeout(),
            self.t1_cookie_timer.next_timeout(),
            self.t2_shutdown_timer.next_timeout(),
            self.tcb.as_ref().and_then(|tcb| tcb.next_timeout()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        if self.t1_init_timer.expire(now_us) {
            self.handle_t1_init_timer();
            self.t1_init_timer.restart(now_us);
        }

        if self.t1_cookie_timer.expire(now_us) {
            self.handle_t1_cookie_timer(now_us);
            self.t1_cookie_timer.restart(now_us);
        }

        if self.t2_shutdown_timer.expire(now_us) {
            self.handle_t2_shutdown_timer();
            self.t2_shutdown_timer.restart(now_us);
        }

        let is_established = self.state == State::Established;

        if let Some((tcb, mut ctx)) = self.tcb(now_us) {
            if !tcb.handle_timeout(&mut ctx, is_established) {
                self.internal_close(ErrorKind::TooManyRetries, "too many transmission errors");
            }
        }

        self.assert_is_consistent();
    }

    fn handle_t1_init_timer(&mut self) {
        ms_debug_tag!(
            Sctp,
            "OnT1InitTimer",
            "t1-init timer has expired [expirations:{}]",
            self.t1_init_timer.expiration_count()
        );

        if self.t1_init_timer.is_running() {
            self.send_init();
        } else {
            self.internal_close(ErrorKind::TooManyRetries, "no INIT-ACK chunk received");
        }
    }

    fn handle_t1_cookie_timer(&mut self, now_us: i64) {
        ms_debug_tag!(
            Sctp,
            "OnT1CookieTimer",
            "t1-cookie timer has expired [expirations:{}]",
            self.t1_cookie_timer.expiration_count()
        );

        if self.t1_cookie_timer.is_running() {
            self.send_buffered_packets(now_us, /*add_cookie_ack*/ false);
        } else {
            self.internal_close(ErrorKind::TooManyRetries, "no COOKIE-ACK chunk received");
        }
    }

    fn handle_t2_shutdown_timer(&mut self) {
        ms_debug_tag!(
            Sctp,
            "OnT2ShutdownTimer",
            "t2-shutdown timer has expired [expirations:{}]",
            self.t2_shutdown_timer.expiration_count()
        );

        if !self.t2_shutdown_timer.is_running() {
            self.send_abort(ErrorCause::UserInitiatedAbort(
                b"too many retransmissions of SHUTDOWN chunk",
            ));
            self.internal_close(ErrorKind::TooManyRetries, "no SHUTDOWN-ACK chunk received");

            return;
        }

        if self.state == State::ShutdownAckSent {
            self.send_to_peer(&[Chunk::ShutdownAck]);
        } else {
            self.send_shutdown();
        }

        if let Some(tcb) = &self.tcb {
            self.t2_shutdown_timer.set_base_timeout_us(tcb.rto_us());
        }
    }

    /// Handles data received from the peer. It starts the association if it was not already.
    pub(crate) fn receive(&mut self, data: &[u8], now_us: i64) {
        self.rx_packets_count += 1;

        if self.connect_on_received_data {
            self.connect(now_us);
        }

        let Some(packet) = Packet::parse(data) else {
            self.output.error(
                ErrorKind::ParseFailed,
                "failed to parse received SCTP packet",
            );

            return;
        };

        if let Err(error) = self.validate_packet(&packet) {
            ms_warn_tag!(Sctp, "ReceiveSctpData", "{error}, packet discarded");
            self.output.error(ErrorKind::ParseFailed, error);

            return;
        }

        self.may_send_shutdown_on_packet_received(&packet, now_us);

        for chunk in &packet.chunks {
            if !self.handle_chunk(&packet, chunk, now_us) {
                break;
            }
        }

        if let Some((tcb, mut ctx)) = self.tcb(now_us) {
            // NOTE: Do this before sending the SACK, so that the receiver window in it is updated.
            if tcb.may_leave_deferred_reset(&mut ctx) {
                self.may_deliver_messages();
            }
        }

        if let Some((tcb, mut ctx)) = self.tcb(now_us) {
            tcb.data_tracker.observe_packet_end(now_us);
            tcb.may_send_sack(&mut ctx);
        }

        self.assert_is_consistent();
    }

    /// See RFC 9260 section 8.5.
    fn validate_packet(&self, packet: &Packet<'_>) -> Result<(), &'static str> {
        // RFC 9653 section 5.3: if we announced a method, "in addition to SCTP packets containing
        // the correct CRC32c checksum value it MUST accept SCTP packets that have an incorrect
        // checksum value of zero".
        let accepts_zero_checksum = self.options.zero_checksum_method != ZeroChecksumMethod::None;

        if !(accepts_zero_checksum && packet.checksum == 0) && !packet.has_valid_checksum() {
            return Err("invalid CRC32c checksum");
        }

        let tag = packet.verification_tag;

        if tag == 0 {
            return match packet.chunks[..] {
                [Chunk::Init(_)] => Ok(()),
                _ => Err("packet with verification tag 0 must have a single chunk and it must be an INIT chunk"),
            };
        }

        let tags = self.tcb.as_ref().map(|tcb| {
            (
                tcb.parameters.local_verification_tag,
                tcb.parameters.remote_verification_tag,
            )
        });
        let is_local_tag = tag == tags.map_or(0, |(local, _)| local);
        // If the flag T is set the peer reflects our own tag. It cannot be checked without a TCB.
        let is_reflected_tag = tags.is_none_or(|(_, remote)| tag == remote);
        let (is_valid, error) = match packet.chunks[..] {
            [Chunk::Abort { t, .. }] => (
                if t { is_reflected_tag } else { is_local_tag },
                "received packet with ABORT chunk has invalid verification tag",
            ),
            [Chunk::ShutdownComplete { t }] => (
                if t { is_reflected_tag } else { is_local_tag },
                "received packet with SHUTDOWN-COMPLETE chunk has invalid verification tag",
            ),
            [Chunk::InitAck(_), ..] => (
                tag == self.local_init.0,
                "received packet with INIT-ACK chunk has invalid verification tag",
            ),
            // It is checked when handling the chunk.
            [Chunk::CookieEcho(_), ..] => (true, ""),
            _ => (is_local_tag, "packet has invalid verification tag"),
        };

        if is_valid {
            Ok(())
        } else {
            Err(error)
        }
    }

    /// Returns `false` if the remaining chunks in the packet must not be processed.
    fn handle_chunk(&mut self, packet: &Packet<'_>, chunk: &Chunk<'_>, now_us: i64) -> bool {
        match chunk {
            Chunk::Init(chunk) => self.handle_init(chunk, now_us),
            Chunk::InitAck(chunk) => self.handle_init_ack(chunk, now_us),
            Chunk::CookieEcho(cookie) => {
                return self.handle_cookie_echo(packet.verification_tag, cookie, now_us)
            }
            Chunk::CookieAck => self.handle_cookie_ack(now_us),
            Chunk::Shutdown { .. } => self.handle_shutdown(now_us),
            Chunk::ShutdownAck => self.handle_shutdown_ack(packet.verification_tag),
            Chunk::ShutdownComplete { .. } => {
                if self.state == State::ShutdownAckSent {
                    self.internal_close(ErrorKind::Success, "");
                }
            }
            Chunk::OperationError(error_causes) => self.handle_operation_error(error_causes),
            Chunk::Abort { error_causes, .. } => self.handle_abort(error_causes),
            Chunk::Unknown(chunk) => return self.handle_unknown_chunk(*chunk, now_us),
            // Those that need a TCB.
            Chunk::Data(_)
            | Chunk::IData(_)
            | Chunk::Sack(_)
            | Chunk::HeartbeatRequest(_)
            | Chunk::HeartbeatAck(_)
            | Chunk::ReConfig(_)
            | Chunk::ForwardTsn(_)
            | Chunk::IForwardTsn(_) => {
                let Some((tcb, mut ctx)) = self.tcb(now_us) else {
                    self.output.error(
                        ErrorKind::NotConnected,
                        "received unexpected commands on association that is not connected",
                    );

                    return true;
                };

                match chunk {
                    Chunk::HeartbeatRequest(parameters) => {
                        tcb.handle_heartbeat_request(&mut ctx, parameters);
                    }
                    Chunk::HeartbeatAck(parameters) => {
                        tcb.handle_heartbeat_ack(&mut ctx, parameters);
                    }
                    Chunk::ReConfig(parameters) => {
                        tcb.handle_re_config(&mut ctx, parameters);
                        // The previous request may have ended, so there may be more streams to be
                        // reset, resumed streams with data to be sent, and data to be delivered.
                        self.may_send_stream_reset_request(now_us);
                        self.send_buffered_packets(now_us, /*add_cookie_ack*/ false);
                        self.may_deliver_messages();
                    }
                    Chunk::Data(chunk) | Chunk::IData(chunk) => self.handle_data(chunk, now_us),
                    Chunk::Sack(chunk) => self.handle_sack(chunk, now_us),
                    Chunk::ForwardTsn(chunk) | Chunk::IForwardTsn(chunk) => {
                        self.handle_forward_tsn(chunk, now_us);
                    }
                    _ => (),
                }
            }
        }

        true
    }

    fn handle_init(&mut self, chunk: &InitChunk<'_>, now_us: i64) {
        const FUNC: &str = "HandleReceivedInitChunk";

        if self.state == State::Closed {
            ms_warn_tag!(Sctp, FUNC, "ignoring INIT chunk received in CLOSED state");

            return;
        }

        // RFC 9260 section 3.3.2: "If the value of the Initiate Tag in a received INIT chunk is
        // found to be 0, the receiver MUST silently discard the packet."
        if chunk.initiate_tag == 0 {
            ms_warn_tag!(
                Sctp,
                FUNC,
                "invalid value 0 in Initiate Tag in received INIT chunk, packet discarded"
            );

            return;
        }

        // RFC 9260 section 3.3.2: "A receiver of an INIT chunk with the OS value set to 0 MUST
        // discard the packet, SHOULD send a packet in response containing an ABORT chunk and using
        // the Initiate Tag as the Verification Tag." Same for MIS.
        if chunk.number_of_outbound_streams == 0 || chunk.number_of_inbound_streams == 0 {
            ms_warn_tag!(
                Sctp,
                FUNC,
                "invalid number of streams in received INIT chunk, packet discarded"
            );
            self.send_with_tag(
                chunk.initiate_tag,
                &[Chunk::Abort {
                    t: false,
                    error_causes: vec![ErrorCause::ProtocolViolation(
                        b"invalid value 0 in number of outbound streams or number of inbound streams in received INIT chunk",
                    )],
                }],
            );

            return;
        }

        // RFC 9260 section 9.2: in this state "it SHOULD discard the INIT chunk and retransmit the
        // SHUTDOWN ACK chunk".
        if self.state == State::ShutdownAckSent {
            self.send_to_peer(&[Chunk::ShutdownAck]);

            return;
        }

        let ((local_verification_tag, local_initial_tsn), tie_tag) = match self.state {
            // Both peers are connecting at the same time. RFC 9260 section 5.2.1: "an endpoint MUST
            // respond with an INIT ACK chunk using the same parameters it sent in its original INIT
            // chunk (including its Initiate Tag, unchanged)."
            State::CookieWait | State::CookieEchoed => (self.local_init, 0),
            // The peer probably restarted, see RFC 9260 section 5.2.2.
            _ => (
                (random_verification_tag(), random_u32()),
                self.tcb.as_ref().map_or(0, |tcb| tcb.parameters.tie_tag),
            ),
        };
        let remote_capabilities = Capabilities::from_init_chunk(chunk);
        let negotiated_capabilities =
            NegotiatedCapabilities::new(&self.options, &remote_capabilities);
        let cookie = StateCookie {
            local_verification_tag,
            remote_verification_tag: chunk.initiate_tag,
            local_initial_tsn,
            remote_initial_tsn: chunk.initial_tsn,
            remote_a_rwnd: chunk.a_rwnd,
            tie_tag,
            remote_capabilities,
            created_at_us: now_us,
        }
        .write(self.state_cookie_secret.as_ref());
        let mut packet = self.create_packet(chunk.initiate_tag);

        packet.add(&Chunk::InitAck(self.create_init_chunk(
            local_verification_tag,
            local_initial_tsn,
            Some(&cookie),
        )));
        self.output.send(
            packet,
            /*write_checksum*/ !negotiated_capabilities.zero_checksum,
        );
    }

    fn handle_init_ack(&mut self, chunk: &InitChunk<'_>, now_us: i64) {
        // RFC 9260 section 5.2.3.
        if self.state != State::CookieWait {
            ms_debug_tag!(
                Sctp,
                "HandleReceivedInitAckChunk",
                "ignoring INIT-ACK chunk when not in COOKIE_WAIT state"
            );

            return;
        }

        // RFC 9260 section 3.3.3: "If the value of the Initiate Tag in a received INIT ACK chunk is
        // found to be 0, the receiver MUST destroy the association".
        if chunk.initiate_tag == 0 {
            self.abort_due_to_wrong_init_ack(
                b"INIT-ACK with Initiate Tag 0",
                "received INIT-ACK chunk has invalid value 0 in Initiate Tag",
            );

            return;
        }

        let cookie = chunk
            .parameters
            .iter()
            .find_map(|parameter| match parameter {
                Parameter::StateCookie(cookie) => Some(*cookie),
                _ => None,
            })
            .unwrap_or_default();

        if cookie.is_empty() {
            self.abort_due_to_wrong_init_ack(
                b"INIT-ACK without State Cookie parameter or without cookie",
                "received INIT-ACK chunk doesn't contain a cookie",
            );

            return;
        }

        // The cookie must fit in the COOKIE-ECHO.
        if !self
            .create_packet(chunk.initiate_tag)
            .try_add(&Chunk::CookieEcho(cookie))
        {
            self.abort_due_to_wrong_init_ack(
                b"INIT-ACK with State Cookie too large",
                "received INIT-ACK chunk has a cookie too large",
            );

            return;
        }

        let (local_verification_tag, local_initial_tsn) = self.local_init;

        self.peer_implementation = determine_sctp_implementation(cookie);
        self.t1_init_timer.stop();
        self.create_tcb(
            TcbParameters {
                local_verification_tag,
                remote_verification_tag: chunk.initiate_tag,
                local_initial_tsn,
                remote_initial_tsn: chunk.initial_tsn,
                remote_a_rwnd: chunk.a_rwnd,
                tie_tag: random_tie_tag(),
                capabilities: NegotiatedCapabilities::new(
                    &self.options,
                    &Capabilities::from_init_chunk(chunk),
                ),
            },
            Some(cookie.to_vec()),
            now_us,
        );
        self.set_state(State::CookieEchoed, "INIT-ACK received");
        self.send_buffered_packets(now_us, /*add_cookie_ack*/ false);
        self.t1_cookie_timer.start(now_us);
    }

    fn abort_due_to_wrong_init_ack(&mut self, reason: &[u8], error: &'static str) {
        ms_warn_tag!(Sctp, "HandleReceivedInitAckChunk", "{error}");
        // NOTE: The packet has our own verification tag, so T must be set.
        self.send_with_tag(
            self.local_init.0,
            &[Chunk::Abort {
                t: true,
                error_causes: vec![ErrorCause::ProtocolViolation(reason)],
            }],
        );
        self.internal_close(ErrorKind::ProtocolViolation, error);
    }

    /// Returns `false` if the COOKIE-ECHO is rejected. In such a case the other chunks in the
    /// packet must be ignored, as its verification tag was not validated.
    fn handle_cookie_echo(&mut self, verification_tag: u32, cookie: &[u8], now_us: i64) -> bool {
        if self.state == State::Closed {
            ms_warn_tag!(
                Sctp,
                "HandleReceivedCookieEchoChunk",
                "ignoring COOKIE-ECHO chunk received in CLOSED state"
            );

            return false;
        }

        let Some(cookie_content) = StateCookie::parse(cookie) else {
            self.output.error(
                ErrorKind::ParseFailed,
                "received COOKIE-ECHO chunk with invalid cookie",
            );

            return false;
        };

        if !self.verify_cookie(cookie, &cookie_content, now_us) {
            return false;
        }

        if self.tcb.is_some() {
            if !self.handle_cookie_echo_with_tcb(verification_tag, &cookie_content) {
                return false;
            }
        } else if verification_tag != cookie_content.local_verification_tag {
            self.output.error(
                ErrorKind::ParseFailed,
                "received COOKIE-ECHO chunk with invalid verification tag",
            );

            return false;
        }

        self.t1_init_timer.stop();
        self.t1_cookie_timer.stop();

        // NOTE: If there is still a TCB the cookie matches it, and it must not change the state
        // unless the handshake was in progress.
        if self.state != State::Established
            && (self.tcb.is_none() || self.state == State::CookieEchoed)
        {
            self.set_state(State::Established, "COOKIE-ECHO received");
            self.output.events.push_back(AssociationEvent::Connected);
        }

        if let Some(tcb) = &mut self.tcb {
            // The peer has our tags, so there is no need to send its cookie.
            tcb.remote_state_cookie = None;
        } else {
            self.create_tcb(
                TcbParameters {
                    local_verification_tag: cookie_content.local_verification_tag,
                    remote_verification_tag: cookie_content.remote_verification_tag,
                    local_initial_tsn: cookie_content.local_initial_tsn,
                    remote_initial_tsn: cookie_content.remote_initial_tsn,
                    remote_a_rwnd: cookie_content.remote_a_rwnd,
                    tie_tag: random_tie_tag(),
                    capabilities: NegotiatedCapabilities::new(
                        &self.options,
                        &cookie_content.remote_capabilities,
                    ),
                },
                None,
                now_us,
            );
        }

        self.send_buffered_packets(now_us, /*add_cookie_ack*/ true);
        // It may have been waiting for the handshake.
        self.may_send_shutdown_or_shutdown_ack(now_us);

        true
    }

    /// See RFC 9260 section 5.2.4. Returns `false` if the COOKIE-ECHO must be ignored. If the
    /// association must be created again, the TCB is removed.
    fn handle_cookie_echo_with_tcb(&mut self, verification_tag: u32, cookie: &StateCookie) -> bool {
        const FUNC: &str = "HandleReceivedCookieEchoChunkWithTcb";

        let Some(tcb) = &self.tcb else {
            return true;
        };
        let is_local_tag = verification_tag == tcb.parameters.local_verification_tag;
        let is_remote_tag =
            cookie.remote_verification_tag == tcb.parameters.remote_verification_tag;

        match (is_local_tag, is_remote_tag) {
            // A) The peer restarted.
            // B) Both peers started the association at the same time.
            (false, false) | (true, false)
                if is_local_tag || cookie.tie_tag == tcb.parameters.tie_tag =>
            {
                // It "MUST NOT set up a new association but instead resend the SHUTDOWN ACK chunk
                // and send an ERROR chunk with a 'Cookie Received While Shutting Down' error cause
                // to its peer". Do it in any other shutdown state too, as otherwise the association
                // would become established with the shutdown timer running.
                if self.is_shutting_down() {
                    self.send_cookie_received_while_shutting_down(cookie.remote_verification_tag);

                    return false;
                }

                self.tcb = None;

                if !is_local_tag {
                    self.output.events.push_back(AssociationEvent::Restarted);
                }

                true
            }
            // C) Our cookie arrived late.
            (false, true) if cookie.tie_tag == 0 => {
                ms_debug_tag!(Sctp, FUNC, "late COOKIE-ECHO received, discarding");

                false
            }
            // D) The peer did not receive our COOKIE-ACK.
            (true, true) => true,
            _ => {
                ms_warn_tag!(
                    Sctp,
                    FUNC,
                    "received COOKIE-ECHO chunk matching no known case, discarding"
                );

                false
            }
        }
    }

    /// If enabled, verifies that we generated the cookie and that it is not stale (RFC 9260 section
    /// 5.1.4).
    fn verify_cookie(&mut self, cookie: &[u8], content: &StateCookie, now_us: i64) -> bool {
        let Some(secret) = &self.state_cookie_secret else {
            return true;
        };

        if !StateCookie::has_valid_mac(cookie, secret) {
            self.output.error(
                ErrorKind::ParseFailed,
                "received COOKIE-ECHO chunk with unauthenticated State Cookie",
            );

            return false;
        }

        let staleness_us = now_us - content.created_at_us - VALID_COOKIE_LIFE_US;

        if staleness_us > 0 {
            self.send_with_tag(
                content.remote_verification_tag,
                &[Chunk::OperationError(vec![ErrorCause::StaleCookie(
                    u32::try_from(staleness_us).unwrap_or(u32::MAX),
                )])],
            );
            self.output.error(
                ErrorKind::WrongSequence,
                "received COOKIE-ECHO chunk with stale State Cookie",
            );

            return false;
        }

        true
    }

    fn send_cookie_received_while_shutting_down(&mut self, verification_tag: u32) {
        let mut chunks = vec![Chunk::OperationError(vec![
            ErrorCause::CookieReceivedWhileShuttingDown,
        ])];

        if self.state == State::ShutdownAckSent {
            chunks.insert(0, Chunk::ShutdownAck);
        }

        self.send_with_tag(verification_tag, &chunks);
        self.output.error(
            ErrorKind::WrongSequence,
            "received COOKIE-ECHO while shutting down",
        );
    }

    /// Whether a COOKIE-ECHO was sent and the peer has not replied yet. It is so in COOKIE-ECHOED
    /// state, and in SHUTDOWN-PENDING if `shutdown()` was called in the former.
    fn is_waiting_for_cookie_ack(&self) -> bool {
        self.tcb
            .as_ref()
            .is_some_and(|tcb| tcb.remote_state_cookie.is_some())
    }

    fn handle_cookie_ack(&mut self, now_us: i64) {
        // RFC 9260 section 5.2.5: "At any state other than COOKIE_ECHOED, an endpoint SHOULD
        // silently discard a received COOKIE ACK chunk."
        if !self.is_waiting_for_cookie_ack() {
            return;
        }

        if let Some(tcb) = &mut self.tcb {
            tcb.remote_state_cookie = None;
        }

        self.t1_cookie_timer.stop();

        if self.state == State::CookieEchoed {
            self.set_state(State::Established, "COOKIE-ACK received");
            self.send_buffered_packets(now_us, /*add_cookie_ack*/ false);
            self.output.events.push_back(AssociationEvent::Connected);
        } else {
            self.send_buffered_packets(now_us, /*add_cookie_ack*/ false);
            self.may_send_shutdown_or_shutdown_ack(now_us);
        }
    }

    /// See RFC 9260 section 9.2.
    fn handle_shutdown(&mut self, now_us: i64) {
        // The COOKIE-ACK was lost. The peer will repeat both of them.
        if self.is_waiting_for_cookie_ack() {
            return;
        }

        match self.state {
            State::New
            | State::Closed
            | State::CookieWait
            | State::CookieEchoed
            | State::ShutdownReceived => (),
            State::ShutdownSent | State::ShutdownAckSent => {
                self.send_to_peer(&[Chunk::ShutdownAck]);
                self.start_t2_shutdown_timer(now_us);
                self.set_state(State::ShutdownAckSent, "SHUTDOWN received");
            }
            State::Established | State::ShutdownPending => {
                self.set_state(State::ShutdownReceived, "SHUTDOWN received");
                self.may_send_shutdown_or_shutdown_ack(now_us);
            }
        }
    }

    fn handle_shutdown_ack(&mut self, verification_tag: u32) {
        match self.state {
            State::ShutdownSent | State::ShutdownAckSent => {
                self.send_to_peer(&[Chunk::ShutdownComplete { t: false }]);
                self.internal_close(ErrorKind::Success, "");
            }
            // RFC 9260 sections 8.4 and 8.5.1: reply with the same tag and the T bit set.
            _ => self.send_with_tag(verification_tag, &[Chunk::ShutdownComplete { t: true }]),
        }
    }

    fn handle_operation_error(&mut self, error_causes: &[ErrorCause<'_>]) {
        let message = ErrorCause::join(error_causes);

        ms_debug_tag!(
            Sctp,
            "HandleReceivedOperationErrorChunk",
            "received OPERATION-ERROR chunk: {message}"
        );

        if self.tcb.is_some() {
            self.output.error(ErrorKind::PeerReported, message);
        }
    }

    fn handle_abort(&mut self, error_causes: &[ErrorCause<'_>]) {
        let message = ErrorCause::join(error_causes);

        ms_debug_tag!(
            Sctp,
            "HandleReceivedAbortAssociationChunk",
            "received ABORT chunk: {message}"
        );

        // RFC 9260 section 3.3.7: "If an endpoint receives an ABORT with a format error or no TCB
        // is found, it MUST silently discard it."
        if self.tcb.is_some() {
            self.internal_close(ErrorKind::PeerReported, message);
        }
    }

    fn handle_unknown_chunk(&mut self, chunk: UnknownChunk<'_>, now_us: i64) -> bool {
        ms_warn_tag!(
            Sctp,
            "HandleReceivedUnknownChunk",
            "chunk with unknown type {} received [canSkip:{}]",
            chunk.chunk_type(),
            chunk.can_skip()
        );

        if chunk.must_report() {
            self.output.error(
                ErrorKind::ParseFailed,
                "unknown chunk with type indicating it should be reported",
            );

            if let Some((tcb, ctx)) = self.tcb(now_us) {
                let mut packet = tcb.create_packet();

                // The whole chunk is sent back, so it may not fit.
                if packet.try_add(&Chunk::OperationError(vec![
                    ErrorCause::UnrecognizedChunkType(chunk.data()),
                ])) {
                    ctx.output.send(packet, /*write_checksum*/ true);
                }
            }
        }

        chunk.can_skip()
    }

    fn handle_data(&mut self, chunk: &DataChunk<'_>, now_us: i64) {
        const FUNC: &str = "HandleReceivedAnyDataChunk";

        let Some((tcb, _)) = self.tcb(now_us) else {
            return;
        };
        let tsn = chunk.tsn;

        if chunk.user_data.payload.is_empty() {
            self.send_to_peer(&[Chunk::OperationError(vec![ErrorCause::NoUserData(tsn)])]);
            self.output.error(
                ErrorKind::ProtocolViolation,
                "received DATA or I-DATA chunk with no user data",
            );

            return;
        }

        if tcb.reassembly_queue.is_full() {
            if tcb.reassembly_queue.has_messages() {
                ms_warn_tag!(
                    Sctp,
                    FUNC,
                    "received data rejected because reassembly queue is full"
                );

                return;
            }

            // Nothing can be delivered. We have been trying to fill the gaps since the watermark
            // was reached, so give up.
            self.send_abort(ErrorCause::OutOfResource);
            self.internal_close(
                ErrorKind::ResourceExhaustion,
                "reassembly queue is exhausted",
            );

            return;
        }

        // Only accept data that fills a gap, so that messages can be delivered.
        if tcb.reassembly_queue.is_above_watermark()
            && !tcb.data_tracker.will_increase_cumulative_acked_tsn(tsn)
        {
            ms_warn_tag!(
                Sctp,
                FUNC,
                "rejecting received data because reassembly queue is above watermark"
            );
            tcb.data_tracker.force_immediate_sack();

            return;
        }

        if !tcb.data_tracker.is_tsn_valid(tsn) {
            ms_warn_tag!(
                Sctp,
                FUNC,
                "rejecting received data because of failing TSN validity"
            );

            return;
        }

        if tcb.data_tracker.observe(now_us, tsn, chunk.immediate_ack) {
            tcb.reassembly_queue
                .add_data(tsn, chunk.user_data.to_owned_payload());
            self.may_deliver_messages();
        }
    }

    fn handle_sack(&mut self, chunk: &SackChunk, now_us: i64) {
        let Some((tcb, mut ctx)) = self.tcb(now_us) else {
            return;
        };

        if !tcb.handle_sack(&mut ctx, chunk) {
            return;
        }

        self.may_send_shutdown_or_shutdown_ack(now_us);

        if let Some((tcb, mut ctx)) = self.tcb(now_us) {
            // There may be packet loss, and now there may be room in the congestion window.
            tcb.may_send_fast_retransmit(&mut ctx);
            tcb.send_buffered_packets(&mut ctx, /*add_cookie_ack*/ false);
        }
    }

    fn handle_forward_tsn(&mut self, chunk: &ForwardTsnChunk, now_us: i64) {
        let Some((tcb, _)) = self.tcb(now_us) else {
            return;
        };

        if !tcb.parameters.capabilities.partial_reliability {
            self.send_abort(ErrorCause::ProtocolViolation(
                b"FORWARD-TSN or I-FORWARD-TSN chunk received but partial reliability is not negotiated",
            ));
            self.internal_close(
                ErrorKind::ProtocolViolation,
                "received FORWARD-TSN or I-FORWARD-TSN chunk but partial reliability is not negotiated",
            );

            return;
        }

        if tcb
            .data_tracker
            .handle_forward_tsn(now_us, chunk.new_cumulative_tsn)
        {
            tcb.reassembly_queue
                .handle_forward_tsn(chunk.new_cumulative_tsn, &chunk.skipped_streams);
        }

        // Skipping messages may allow others to be delivered.
        self.may_deliver_messages();
    }

    fn may_deliver_messages(&mut self) {
        let Some(tcb) = &mut self.tcb else {
            return;
        };

        while let Some(message) = tcb.reassembly_queue.next_message() {
            self.rx_messages_count += 1;

            if message.payload.len()
                > self.options.max_receive_message_size + self.options.max_message_overhead
            {
                ms_warn_tag!(
                    Sctp,
                    "MayDeliverMessages",
                    "dropping too large received message [len:{}, maxReceiveMessageSize:{}, maxMessageOverhead:{}]",
                    message.payload.len(),
                    self.options.max_receive_message_size,
                    self.options.max_message_overhead
                );

                continue;
            }

            self.output
                .events
                .push_back(AssociationEvent::MessageReceived(message));
        }
    }

    fn may_send_stream_reset_request(&mut self, now_us: i64) {
        let Some((tcb, mut ctx)) = self.tcb(now_us) else {
            return;
        };

        if tcb.should_send_stream_reset_request(&ctx) {
            let mut packet = tcb.create_packet();

            tcb.add_stream_reset_request(&mut ctx, &mut packet);
            ctx.output.send(packet, /*write_checksum*/ true);
        }
    }

    fn send_buffered_packets(&mut self, now_us: i64, add_cookie_ack: bool) {
        if let Some((tcb, mut ctx)) = self.tcb(now_us) {
            tcb.send_buffered_packets(&mut ctx, add_cookie_ack);
        }
    }

    /// Continues with the shutdown if all data was acknowledged (RFC 9260 section 9.2).
    fn may_send_shutdown_or_shutdown_ack(&mut self, now_us: i64) {
        // RFC 9260 section 5.1: "until the COOKIE ACK is returned the sender MUST NOT send any other
        // packets to the peer."
        if self.is_waiting_for_cookie_ack() {
            return;
        }

        if self
            .tcb
            .as_ref()
            .is_none_or(|tcb| tcb.retransmission_queue.unacked_items() > 0)
        {
            return;
        }

        match self.state {
            State::ShutdownPending => {
                self.send_shutdown();
                self.start_t2_shutdown_timer(now_us);
                self.set_state(State::ShutdownSent, "no more outstanding data");
            }
            State::ShutdownReceived => {
                self.send_to_peer(&[Chunk::ShutdownAck]);
                self.start_t2_shutdown_timer(now_us);
                self.set_state(State::ShutdownAckSent, "no more outstanding data");
            }
            _ => (),
        }
    }

    /// RFC 9260 section 9.2: "While in the SHUTDOWN-SENT state, the SHUTDOWN chunk sender MUST
    /// immediately respond to each received packet containing one or more DATA chunks with a
    /// SHUTDOWN chunk and restart the T2-shutdown timer."
    fn may_send_shutdown_on_packet_received(&mut self, packet: &Packet<'_>, now_us: i64) {
        if self.state == State::ShutdownSent
            && packet
                .chunks
                .iter()
                .any(|chunk| matches!(chunk, Chunk::Data(_) | Chunk::IData(_)))
        {
            self.send_shutdown();
            self.start_t2_shutdown_timer(now_us);
        }
    }

    fn start_t2_shutdown_timer(&mut self, now_us: i64) {
        if let Some(tcb) = &self.tcb {
            self.t2_shutdown_timer.set_base_timeout_us(tcb.rto_us());
        }

        self.t2_shutdown_timer.start(now_us);
    }

    fn internal_close(&mut self, kind: ErrorKind, message: impl Into<Cow<'static, str>>) {
        if self.state == State::Closed {
            return;
        }

        let message = message.into();
        let was_connecting = matches!(self.state, State::CookieWait | State::CookieEchoed);

        self.t1_init_timer.stop();
        self.t1_cookie_timer.stop();
        self.t2_shutdown_timer.stop();
        self.tcb = None;
        self.set_state(State::Closed, &message);
        self.output
            .events
            .push_back(if was_connecting && kind != ErrorKind::Success {
                AssociationEvent::Failed { kind, message }
            } else {
                AssociationEvent::Closed { kind, message }
            });
    }

    fn set_state(&mut self, state: State, reason: &str) {
        let previous_state = mem::replace(&mut self.state, state);

        if state != previous_state {
            ms_debug_tag!(
                Sctp,
                "SetState",
                "SCTP association internal state changed from {previous_state:?} to {state:?} (message:\"{reason}\")"
            );
        }
    }

    fn create_tcb(
        &mut self,
        parameters: TcbParameters,
        remote_state_cookie: Option<Vec<u8>>,
        now_us: i64,
    ) {
        // If the association was restarted, partially sent messages must be sent again.
        self.send_queue.reset();

        let mut tcb = TransmissionControlBlock::new(
            &self.options,
            parameters,
            &mut Context {
                now_us,
                send_queue: &mut self.send_queue,
                output: &mut self.output,
            },
        );

        tcb.remote_state_cookie = remote_state_cookie;
        self.tcb = Some(Box::new(tcb));
    }

    /// Returns the TCB, if there is one, and what its methods need.
    fn tcb(&mut self, now_us: i64) -> Option<(&mut TransmissionControlBlock, Context<'_>)> {
        self.tcb.as_deref_mut().map(|tcb| {
            (
                tcb,
                Context {
                    now_us,
                    send_queue: &mut self.send_queue,
                    output: &mut self.output,
                },
            )
        })
    }

    /// Creates an INIT chunk, or an INIT-ACK one if there is a cookie.
    fn create_init_chunk<'a>(
        &self,
        initiate_tag: u32,
        initial_tsn: u32,
        cookie: Option<&'a [u8]>,
    ) -> InitChunk<'a> {
        const ALL_EXTENSIONS: &[u8] = &[
            chunk_type::RE_CONFIG,
            chunk_type::FORWARD_TSN,
            chunk_type::I_DATA,
            chunk_type::I_FORWARD_TSN,
        ];

        let options = &self.options;
        let extensions = match (
            options.enable_partial_reliability,
            options.enable_message_interleaving,
        ) {
            (true, true) => ALL_EXTENSIONS,
            (true, false) => &ALL_EXTENSIONS[..2],
            (false, true) => &[
                chunk_type::RE_CONFIG,
                chunk_type::I_DATA,
                chunk_type::I_FORWARD_TSN,
            ],
            (false, false) => &ALL_EXTENSIONS[..1],
        };
        let mut parameters = Vec::new();

        parameters.extend(cookie.map(Parameter::StateCookie));
        parameters.push(Parameter::SupportedExtensions(extensions));

        if options.enable_partial_reliability {
            parameters.push(Parameter::ForwardTsnSupported);
        }

        if options.zero_checksum_method != ZeroChecksumMethod::None {
            parameters.push(Parameter::ZeroChecksumAcceptable(
                options.zero_checksum_method,
            ));
        }

        InitChunk {
            initiate_tag,
            a_rwnd: u32::try_from(options.max_receiver_window_buffer_size).unwrap_or(u32::MAX),
            number_of_outbound_streams: options.announced_max_outbound_streams,
            number_of_inbound_streams: options.announced_max_inbound_streams,
            initial_tsn,
            parameters,
        }
    }

    fn create_packet(&self, verification_tag: u32) -> PacketBuilder {
        PacketBuilder::new(
            self.options.source_port,
            self.options.destination_port,
            verification_tag,
            self.options.max_packet_len(),
        )
    }

    /// Sends the chunks in a packet with checksum.
    fn send_with_tag(&mut self, verification_tag: u32, chunks: &[Chunk<'_>]) {
        let mut packet = self.create_packet(verification_tag);

        for chunk in chunks {
            packet.add(chunk);
        }

        self.output.send(packet, /*write_checksum*/ true);
    }

    /// Same as `send_with_tag()` but does nothing if there is no TCB.
    fn send_to_peer(&mut self, chunks: &[Chunk<'_>]) {
        if let Some(tcb) = &self.tcb {
            self.send_with_tag(tcb.parameters.remote_verification_tag, chunks);
        }
    }

    fn send_init(&mut self) {
        let (verification_tag, initial_tsn) = self.local_init;
        let chunk = self.create_init_chunk(verification_tag, initial_tsn, None);

        self.send_with_tag(0, &[Chunk::Init(chunk)]);
    }

    fn send_shutdown(&mut self) {
        if let Some(tcb) = &self.tcb {
            let cumulative_tsn = tcb.data_tracker.last_cumulative_acked_tsn();

            self.send_to_peer(&[Chunk::Shutdown { cumulative_tsn }]);
        }
    }

    fn send_abort(&mut self, error_cause: ErrorCause<'_>) {
        self.send_to_peer(&[Chunk::Abort {
            t: false,
            error_causes: vec![error_cause],
        }]);
    }

    fn is_shutting_down(&self) -> bool {
        self.association_state() == AssociationState::ShuttingDown
    }

    pub(crate) fn association_state(&self) -> AssociationState {
        match self.state {
            State::New => AssociationState::New,
            State::Closed => AssociationState::Closed,
            State::CookieWait | State::CookieEchoed => AssociationState::Connecting,
            State::Established => AssociationState::Connected,
            State::ShutdownPending
            | State::ShutdownSent
            | State::ShutdownReceived
            | State::ShutdownAckSent => AssociationState::ShuttingDown,
        }
    }

    pub(crate) fn is_data_channel(&self) -> bool {
        self.is_data_channel
    }

    /// `None` if there is no TCB, so always while the association is connected there are metrics.
    pub(crate) fn metrics(&self) -> Option<AssociationMetrics> {
        let tcb = self.tcb.as_ref()?;
        let queue = &tcb.retransmission_queue;
        let capabilities = &tcb.parameters.capabilities;
        let packet_payload_len = self
            .options
            .mtu
            .saturating_sub(COMMON_HEADER_LEN + DATA_HEADER_LEN)
            .max(1);

        Some(AssociationMetrics {
            tx_packets_count: self.output.packets_count,
            tx_messages_count: self.tx_messages_count,
            rx_packets_count: self.rx_packets_count,
            rx_messages_count: self.rx_messages_count,
            rtx_packets_count: queue.rtx_packets_count(),
            rtx_bytes_count: queue.rtx_bytes_count(),
            cwnd_bytes: queue.cwnd(),
            srtt_ms: queue
                .rto()
                .has_rtt_measurement()
                .then(|| us_to_ms(queue.rto().srtt_us())),
            unack_data_count: queue.unacked_items()
                + self
                    .send_queue
                    .total_buffered_amount()
                    .div_ceil(packet_payload_len),
            peer_rwnd_bytes: queue.rwnd() as u32,
            peer_implementation: self.peer_implementation,
            negotiated_max_outbound_streams: capabilities.max_outbound_streams,
            negotiated_max_inbound_streams: capabilities.max_inbound_streams,
            uses_partial_reliability: capabilities.partial_reliability,
            uses_message_interleaving: capabilities.message_interleaving,
            uses_re_config: capabilities.re_config,
            uses_zero_checksum: capabilities.zero_checksum,
        })
    }

    /// 0 if there is no TCB.
    pub(crate) fn negotiated_max_outbound_streams(&self) -> u16 {
        self.tcb
            .as_ref()
            .map_or(0, |tcb| tcb.parameters.capabilities.max_outbound_streams)
    }

    /// 0 if there is no TCB.
    pub(crate) fn negotiated_max_inbound_streams(&self) -> u16 {
        self.tcb
            .as_ref()
            .map_or(0, |tcb| tcb.parameters.capabilities.max_inbound_streams)
    }

    #[cfg(test)]
    pub(crate) fn stream_priority(&self, stream_id: u16) -> u16 {
        self.send_queue.stream_priority(stream_id)
    }

    #[cfg(test)]
    pub(crate) fn set_stream_priority(&mut self, stream_id: u16, priority: u16) {
        self.send_queue.set_stream_priority(stream_id, priority);
    }

    /// Bytes queued but not sent yet, in all streams.
    #[cfg(test)]
    pub(crate) fn total_buffered_amount(&self) -> usize {
        self.send_queue.total_buffered_amount()
    }

    /// Bytes queued but not sent yet.
    pub(crate) fn stream_buffered_amount(&self, stream_id: u16) -> usize {
        self.send_queue.stream_buffered_amount(stream_id)
    }

    pub(crate) fn stream_buffered_amount_low_threshold(&self, stream_id: u16) -> usize {
        self.send_queue
            .stream_buffered_amount_low_threshold(stream_id)
    }

    /// It may generate a `StreamBufferedAmountLow` event.
    pub(crate) fn set_stream_buffered_amount_low_threshold(
        &mut self,
        stream_id: u16,
        bytes: usize,
    ) {
        self.send_queue.set_stream_buffered_amount_low_threshold(
            stream_id,
            bytes,
            &mut self.output.events,
        );
    }

    /// Parameters for the dump of the Transport.
    pub(crate) fn dump_parameters(&self) -> SctpParameters {
        let to_u32 = |size| u32::try_from(size).unwrap_or(u32::MAX);
        let options = &self.options;

        SctpParameters {
            port: options.source_port,
            max_send_message_size: to_u32(options.max_send_message_size),
            max_receive_message_size: to_u32(options.max_receive_message_size),
            send_buffer_size: to_u32(options.max_send_buffer_size),
            per_stream_send_queue_limit: to_u32(options.per_stream_send_queue_limit),
            max_receiver_window_buffer_size: to_u32(options.max_receiver_window_buffer_size),
            is_data_channel: self.is_data_channel,
        }
    }

    pub(crate) fn negotiated_capabilities_to_fbs(&self) -> fbs::SctpNegotiatedCapabilities {
        fbs::SctpNegotiatedCapabilities {
            negotiated_max_outbound_streams: self.negotiated_max_outbound_streams(),
            negotiated_max_inbound_streams: self.negotiated_max_inbound_streams(),
        }
    }

    /// Checks that there is a TCB and that each timer is running only when they must.
    fn assert_is_consistent(&self) {
        #[cfg(test)]
        {
            assert_eq!(
                (
                    self.tcb.is_some(),
                    self.t1_init_timer.is_running(),
                    self.t1_cookie_timer.is_running(),
                    self.t2_shutdown_timer.is_running(),
                ),
                match self.state {
                    State::New | State::Closed => (false, false, false, false),
                    State::CookieWait => (false, true, false, false),
                    State::CookieEchoed => (true, false, true, false),
                    State::ShutdownPending =>
                        (true, false, self.is_waiting_for_cookie_ack(), false),
                    State::Established | State::ShutdownReceived => (true, false, false, false),
                    State::ShutdownSent | State::ShutdownAckSent => (true, false, false, true),
                },
                "{:?}",
                self.state
            );
        }
    }
}

/// The value 0 is reserved.
fn random_verification_tag() -> u32 {
    random_u32().max(1)
}

fn random_tie_tag() -> u64 {
    u64::from_be_bytes(random_bytes())
}
