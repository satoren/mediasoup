//! Heartbeats are sent on idle associations to check that the peer is reachable and to measure the
//! RTT (RFC 9260 section 8.3).

use super::tcb::{Context, TransmissionControlBlock};
use crate::logger::ms_warn_tag;
use crate::rtc::sctp::options::SctpOptions;
use crate::rtc::sctp::packet::chunk::{find_heartbeat_info, Chunk};
use crate::rtc::sctp::packet::parameter::Parameter;
use crate::rtc::sctp::timer::BackoffTimer;
use crate::rtc::sctp::types::ErrorKind;

const MS_CLASS: &str = "RTC::SCTP::HeartbeatHandler";

#[derive(Debug, Clone)]
pub(super) struct Heartbeat {
    interval_us: i64,
    interval_includes_rtt: bool,
    /// It is always running while there is a TCB, unless heartbeats are disabled.
    pub(super) interval_timer: BackoffTimer,
    /// Running while waiting for a HEARTBEAT-ACK.
    pub(super) timeout_timer: BackoffTimer,
}

impl Heartbeat {
    pub(super) fn new(options: &SctpOptions) -> Self {
        Self {
            interval_us: options.heartbeat_interval_us,
            interval_includes_rtt: options.heartbeat_interval_include_rtt,
            interval_timer: BackoffTimer::fixed(options.heartbeat_interval_us),
            timeout_timer: BackoffTimer::exponential(options.initial_rto_us, None, Some(0)),
        }
    }
}

impl TransmissionControlBlock {
    /// Must be called when data is sent, since the association is not idle.
    pub(super) fn restart_heartbeat_timer(&mut self, now_us: i64) {
        let rto_us = self.rto_us();
        let heartbeat = &mut self.heartbeat;

        if heartbeat.interval_us == 0 {
            return;
        }

        let rtt_us = if heartbeat.interval_includes_rtt {
            rto_us
        } else {
            0
        };

        heartbeat
            .interval_timer
            .set_base_timeout_us(heartbeat.interval_us.saturating_add(rtt_us));
        heartbeat.interval_timer.start(now_us);
    }

    pub(super) fn handle_heartbeat_request(&mut self, ctx: &mut Context<'_>, parameters: &[u8]) {
        let mut packet = self.create_packet();

        if packet.try_add(&Chunk::HeartbeatAck(parameters)) {
            self.send(ctx, packet);
        } else {
            ms_warn_tag!(
                Sctp,
                "HandleReceivedHeartbeatRequestChunk",
                "not replying to HEARTBEAT chunk too large to be echoed [len:{}]",
                parameters.len()
            );
        }
    }

    pub(super) fn handle_heartbeat_ack(&mut self, ctx: &mut Context<'_>, parameters: &[u8]) {
        self.heartbeat.timeout_timer.stop();

        let Some(info) = find_heartbeat_info(parameters) else {
            ctx.output.error(
                ErrorKind::ParseFailed,
                "ignoring HEARTBEAT-ACK chunk without Heartbeat Info parameter",
            );

            return;
        };
        let Ok(created_at_us) = info.try_into().map(i64::from_be_bytes) else {
            ctx.output.error(
                ErrorKind::ParseFailed,
                "ignoring Heartbeat Info parameter with wrong length",
            );

            return;
        };

        // The peer echoes what we sent, so it cannot be trusted.
        if (1..=ctx.now_us).contains(&created_at_us) {
            self.observe_rtt_us(ctx.now_us - created_at_us);
        }

        // RFC 9260 section 8.1: "When a HEARTBEAT ACK chunk is received from the peer endpoint, the
        // counter SHOULD also be reset."
        self.tx_error_counter.clear();
    }

    pub(super) fn handle_heartbeat_interval_timer(
        &mut self,
        ctx: &mut Context<'_>,
        is_association_established: bool,
    ) {
        if !is_association_established {
            return;
        }

        let rto_us = self.rto_us();

        self.heartbeat.timeout_timer.set_base_timeout_us(rto_us);
        self.heartbeat.timeout_timer.start(ctx.now_us);

        let parameter = Parameter::HeartbeatInfo(&ctx.now_us.to_be_bytes()).to_bytes();
        let mut packet = self.create_packet();

        packet.add(&Chunk::HeartbeatRequest(&parameter));
        self.send(ctx, packet);
    }
}
