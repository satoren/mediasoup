//! Transmission Control Block: state of an association with a peer once their tags are known.

use super::capabilities::NegotiatedCapabilities;
use super::heartbeat::Heartbeat;
use super::output::Output;
use super::stream_reset::StreamReset;
use crate::logger::ms_debug_tag;
use crate::rtc::sctp::options::SctpOptions;
use crate::rtc::sctp::packet::chunk::{Chunk, DataChunk, SackChunk};
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::packet::PacketBuilder;
use crate::rtc::sctp::rx::data_tracker::DataTracker;
use crate::rtc::sctp::rx::reassembly_queue::ReassemblyQueue;
use crate::rtc::sctp::timer::BackoffTimer;
use crate::rtc::sctp::tx::retransmission_error_counter::RetransmissionErrorCounter;
use crate::rtc::sctp::tx::retransmission_queue::RetransmissionQueue;
use crate::rtc::sctp::tx::send_queue::SendQueue;
use crate::utils::number::SeqNumber;
use std::cmp::min;

const MS_CLASS: &str = "RTC::SCTP::TransmissionControlBlock";

/// See RFC 3758 section 3.5.
const MAX_FORWARD_TSN_DELAY_US: i64 = 200_000;

/// Things of the association that the TCB needs in order to handle anything.
pub(super) struct Context<'a> {
    pub(super) now_us: i64,
    pub(super) send_queue: &'a mut SendQueue,
    pub(super) output: &'a mut Output,
}

/// Values negotiated by both peers in the INIT, INIT-ACK and COOKIE-ECHO chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TcbParameters {
    /// It must be in the packets sent by the peer.
    pub(super) local_verification_tag: u32,
    /// It must be in the packets that we send.
    pub(super) remote_verification_tag: u32,
    pub(super) local_initial_tsn: u32,
    pub(super) remote_initial_tsn: u32,
    pub(super) remote_a_rwnd: u32,
    /// Nonce used to detect that the peer restarted the association.
    pub(super) tie_tag: u64,
    pub(super) capabilities: NegotiatedCapabilities,
}

#[derive(Debug, Clone)]
pub(super) struct TransmissionControlBlock {
    pub(super) options: SctpOptions,
    pub(super) parameters: TcbParameters,
    pub(super) tx_error_counter: RetransmissionErrorCounter,
    pub(super) data_tracker: DataTracker,
    pub(super) reassembly_queue: ReassemblyQueue,
    pub(super) retransmission_queue: RetransmissionQueue,
    pub(super) stream_reset: StreamReset,
    pub(super) heartbeat: Heartbeat,
    /// The last FORWARD-TSN cannot be sent again before this time.
    limit_forward_tsn_until_us: i64,
    last_sent_forward_tsn: u32,
    /// Set until the peer replies to the COOKIE-ECHO. Meanwhile there can only be one packet in
    /// flight, and its first chunk must be the COOKIE-ECHO.
    pub(super) remote_state_cookie: Option<Vec<u8>>,
}

impl TransmissionControlBlock {
    pub(super) fn new(
        options: &SctpOptions,
        parameters: TcbParameters,
        ctx: &mut Context<'_>,
    ) -> Self {
        let capabilities = &parameters.capabilities;
        let mut tcb = Self {
            options: options.clone(),
            tx_error_counter: RetransmissionErrorCounter::new(options.max_retransmissions),
            data_tracker: DataTracker::new(options, parameters.remote_initial_tsn),
            reassembly_queue: ReassemblyQueue::new(
                options.max_receiver_window_buffer_size,
                capabilities.message_interleaving,
            ),
            retransmission_queue: RetransmissionQueue::new(
                options,
                parameters.local_initial_tsn,
                parameters.remote_a_rwnd,
                capabilities.partial_reliability,
                capabilities.message_interleaving,
            ),
            stream_reset: StreamReset::new(
                parameters.local_initial_tsn,
                parameters.remote_initial_tsn,
            ),
            heartbeat: Heartbeat::new(options),
            limit_forward_tsn_until_us: i64::MIN,
            last_sent_forward_tsn: parameters.local_initial_tsn.wrapping_sub(1),
            remote_state_cookie: None,
            parameters,
        };

        ctx.send_queue
            .enable_message_interleaving(parameters.capabilities.message_interleaving);
        tcb.restart_heartbeat_timer(ctx.now_us);

        tcb
    }

    pub(super) fn rto_us(&self) -> i64 {
        self.retransmission_queue.rto().rto_us()
    }

    /// Creates a packet for the peer.
    pub(super) fn create_packet(&self) -> PacketBuilder {
        PacketBuilder::new(
            self.options.source_port,
            self.options.destination_port,
            self.parameters.remote_verification_tag,
            self.options.max_packet_len(),
        )
    }

    pub(super) fn send(&self, ctx: &mut Context<'_>, packet: PacketBuilder) {
        ctx.output.send(
            packet,
            /*write_checksum*/ !self.parameters.capabilities.zero_checksum,
        );
    }

    pub(super) fn observe_rtt_us(&mut self, rtt_us: i64) {
        self.retransmission_queue.observe_rtt_us(rtt_us);
        self.handle_new_rto();
    }

    fn handle_new_rto(&mut self) {
        let delayed_ack_timeout_us =
            min(self.rto_us() / 2, self.options.delayed_ack_max_timeout_us);

        self.data_tracker
            .delayed_ack_timer
            .set_base_timeout_us(delayed_ack_timeout_us);
    }

    /// Returns `false` if the SACK is ignored.
    pub(super) fn handle_sack(&mut self, ctx: &mut Context<'_>, sack: &SackChunk) -> bool {
        let Some(outcome) = self.retransmission_queue.handle_sack(
            ctx.now_us,
            sack,
            ctx.send_queue,
            &mut ctx.output.events,
        ) else {
            return false;
        };

        if outcome.has_new_rtt {
            self.handle_new_rto();
        }

        if outcome.must_clear_error_counter {
            self.tx_error_counter.clear();
        }

        true
    }

    pub(super) fn may_send_sack(&mut self, ctx: &mut Context<'_>) {
        if !self
            .data_tracker
            .should_send_ack(ctx.now_us, /*also_if_delayed*/ false)
        {
            return;
        }

        let mut packet = self.create_packet();

        packet.add(&self.create_sack());
        self.send(ctx, packet);
    }

    fn create_sack(&mut self) -> Chunk<'static> {
        Chunk::Sack(
            self.data_tracker
                .create_sack(self.reassembly_queue.remaining_bytes()),
        )
    }

    fn may_add_forward_tsn(&mut self, ctx: &mut Context<'_>, packet: &mut PacketBuilder) {
        if !self.retransmission_queue.should_send_forward_tsn(
            ctx.now_us,
            ctx.send_queue,
            &mut ctx.output.events,
        ) {
            return;
        }

        let forward_tsn = self
            .retransmission_queue
            .create_forward_tsn(packet.available_len());
        let new_cumulative_tsn = forward_tsn.new_cumulative_tsn;

        // RFC 3758 section 3.5: "An implementation may wish to limit the number of duplicate
        // FORWARD TSN chunks it sends by [...] waiting a full RTT before sending a duplicate". But
        // those that advance are sent right away, since they may unblock messages in the peer.
        //
        // NOTE: It may also go back, if there is less room in this packet than in the previous one.
        // Once the limit is over the last one must not be looked at, since it may be so old that TSNs
        // have wrapped.
        if ctx.now_us < self.limit_forward_tsn_until_us
            && !new_cumulative_tsn.is_higher_than(self.last_sent_forward_tsn)
        {
            return;
        }

        let chunk = if self.parameters.capabilities.message_interleaving {
            Chunk::IForwardTsn(forward_tsn)
        } else {
            Chunk::ForwardTsn(forward_tsn)
        };

        if packet.try_add(&chunk) {
            let delay_us = min(
                MAX_FORWARD_TSN_DELAY_US,
                self.retransmission_queue.rto().srtt_us(),
            );

            self.last_sent_forward_tsn = new_cumulative_tsn;
            self.limit_forward_tsn_until_us = ctx.now_us + delay_us;
        }
    }

    fn add_data_chunks(
        &self,
        packet: &mut PacketBuilder,
        chunks: &[(u32, UserData)],
        immediate_ack: bool,
    ) {
        for (tsn, data) in chunks {
            let chunk = DataChunk {
                tsn: *tsn,
                immediate_ack,
                user_data: data.as_borrowed(),
            };

            packet.add(&if self.parameters.capabilities.message_interleaving {
                Chunk::IData(chunk)
            } else {
                Chunk::Data(chunk)
            });
        }
    }

    pub(super) fn may_send_fast_retransmit(&mut self, ctx: &mut Context<'_>) {
        if !self
            .retransmission_queue
            .has_data_to_be_fast_retransmitted()
        {
            return;
        }

        let mut packet = self.create_packet();
        let chunks = self.retransmission_queue.take_chunks_for_fast_retransmit(
            ctx.now_us,
            packet.available_len(),
            ctx.send_queue,
            &mut ctx.output.events,
        );

        self.add_data_chunks(&mut packet, &chunks, /*immediate_ack*/ false);
        self.send(ctx, packet);
    }

    /// Sends as many packets as allowed by the congestion control, with pending control chunks and
    /// data. If there is a State Cookie to be echoed only one packet is sent.
    pub(super) fn send_buffered_packets(&mut self, ctx: &mut Context<'_>, add_cookie_ack: bool) {
        for packet_index in 0..self.options.max_burst {
            let mut packet = self.create_packet();

            // Control chunks only go in the first packet.
            if packet_index == 0 {
                self.add_control_chunks(ctx, &mut packet, add_cookie_ack);
            }

            let chunks = self.retransmission_queue.take_chunks_to_send(
                ctx.now_us,
                packet.available_len(),
                ctx.send_queue,
                &mut ctx.output.events,
            );

            if !chunks.is_empty() {
                // RFC 9260 section 8.3: the association is not idle.
                self.restart_heartbeat_timer(ctx.now_us);
            }

            let immediate_ack = self.retransmission_queue.cwnd()
                < self.options.immediate_sack_under_cwnd_mtus * self.options.mtu;

            self.add_data_chunks(&mut packet, &chunks, immediate_ack);

            if packet.is_empty() {
                break;
            }

            // RFC 9653 section 5.2: a packet with a COOKIE-ECHO must have the right checksum.
            let has_cookie_echo = self.remote_state_cookie.is_some();

            ctx.output.send(
                packet,
                /*write_checksum*/
                !self.parameters.capabilities.zero_checksum || has_cookie_echo,
            );

            // RFC 9260 section 5.1: "until the COOKIE ACK is returned the sender MUST NOT send any
            // other packets to the peer."
            if has_cookie_echo {
                break;
            }
        }
    }

    fn add_control_chunks(
        &mut self,
        ctx: &mut Context<'_>,
        packet: &mut PacketBuilder,
        add_cookie_ack: bool,
    ) {
        // Both of them must be the first chunk. There is no cookie to be echoed if the peer sent
        // us a COOKIE-ECHO.
        if let Some(cookie) = &self.remote_state_cookie {
            debug_assert!(!add_cookie_ack);
            packet.add(&Chunk::CookieEcho(cookie));
        } else if add_cookie_ack {
            packet.add(&Chunk::CookieAck);
        }

        // NOTE: Check the length first, because `should_send_ack()` assumes that it is sent.
        if self.data_tracker.sack_len() <= packet.available_len()
            && self
                .data_tracker
                .should_send_ack(ctx.now_us, /*also_if_delayed*/ true)
        {
            packet.add(&self.create_sack());
        }

        self.may_add_forward_tsn(ctx, packet);

        if self.should_send_stream_reset_request(ctx) {
            // If it does not fit it will be sent later.
            self.add_stream_reset_request(ctx, packet);
        }
    }

    pub(super) fn next_timeout(&self) -> Option<i64> {
        [
            &self.retransmission_queue.t3_rtx_timer,
            &self.data_tracker.delayed_ack_timer,
            &self.heartbeat.timeout_timer,
            &self.heartbeat.interval_timer,
            &self.stream_reset.timer,
        ]
        .into_iter()
        .filter_map(BackoffTimer::next_timeout)
        .min()
    }

    /// Returns `false` if there are too many errors, so the association must be closed.
    #[must_use]
    pub(super) fn handle_timeout(
        &mut self,
        ctx: &mut Context<'_>,
        is_association_established: bool,
    ) -> bool {
        let now_us = ctx.now_us;

        if self.retransmission_queue.t3_rtx_timer.expire(now_us) {
            if !self.handle_t3_rtx_timer(ctx) {
                return false;
            }

            self.retransmission_queue.t3_rtx_timer.restart(now_us);
        }

        if self.data_tracker.delayed_ack_timer.expire(now_us) {
            self.data_tracker.handle_delayed_ack_timer_expiry(now_us);
            self.may_send_sack(ctx);
            self.data_tracker.delayed_ack_timer.restart(now_us);
        }

        // NOTE: This goes before the interval timer, since the latter starts this one again.
        if self.heartbeat.timeout_timer.expire(now_us) {
            ms_debug_tag!(
                Sctp,
                "OnTimeoutTimer",
                "heartbeat timeout timer has expired"
            );

            if !self.tx_error_counter.increment("heartbeat timeout") {
                return false;
            }

            self.heartbeat.timeout_timer.restart(now_us);
        }

        if self.heartbeat.interval_timer.expire(now_us) {
            self.handle_heartbeat_interval_timer(ctx, is_association_established);
            self.heartbeat.interval_timer.restart(now_us);
        }

        if self.stream_reset.timer.expire(now_us) {
            if !self.handle_stream_reset_timer(ctx) {
                return false;
            }

            self.stream_reset.timer.restart(now_us);
        }

        true
    }

    fn handle_t3_rtx_timer(&mut self, ctx: &mut Context<'_>) -> bool {
        ms_debug_tag!(
            Sctp,
            "OnT3RtxTimer",
            "t3-rtx timer has expired [expirations:{}]",
            self.retransmission_queue.t3_rtx_timer.expiration_count()
        );

        // The COOKIE-ECHO, and the data in the same packet, is sent again by the T1-cookie timer.
        if self.remote_state_cookie.is_some() {
            return true;
        }

        if !self.tx_error_counter.increment("t3-rtx expired") {
            return false;
        }

        self.retransmission_queue.handle_t3_rtx_timer_expiry(
            ctx.now_us,
            ctx.send_queue,
            &mut ctx.output.events,
        );
        self.send_buffered_packets(ctx, /*add_cookie_ack*/ false);

        true
    }
}
