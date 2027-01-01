//! Sends data chunks, fast or normally retransmits them when lost, and does congestion control
//! (RFC 9260 sections 6 and 7).

use super::outstanding_data::{ItemOptions, OutstandingData};
use super::retransmission_timeout::RetransmissionTimeout;
use super::send_queue::SendQueue;
use crate::logger::ms_debug_tag;
use crate::rtc::sctp::options::SctpOptions;
use crate::rtc::sctp::packet::chunk::{
    data_chunk_header_len, data_chunk_len, ForwardTsnChunk, SackChunk,
};
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::timer::BackoffTimer;
use crate::rtc::sctp::types::AssociationEvent;
use crate::rtc::sctp::Events;
use crate::utils::unwrapped_sequence_number::Unwrapper;
use std::cmp::{max, min};

const MS_CLASS: &str = "RTC::SCTP::RetransmissionQueue";

/// What the TCB must do after handling a SACK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SackOutcome {
    /// A RTT was measured, so the RTO changed.
    pub(crate) has_new_rtt: bool,
    /// Something was acknowledged, so the peer is reachable.
    pub(crate) must_clear_error_counter: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RetransmissionQueue {
    mtu: usize,
    min_cwnd_mtus: usize,
    use_partial_reliability: bool,
    use_message_interleaving: bool,
    pub(crate) t3_rtx_timer: BackoffTimer,
    rto: RetransmissionTimeout,
    tsn_unwrapper: Unwrapper<u32>,
    /// Congestion window: bytes that can be in flight.
    cwnd: usize,
    /// Receiver window: bytes that the peer can buffer.
    rwnd: usize,
    /// Slow start threshold.
    ssthresh: usize,
    partial_bytes_acked: usize,
    rtx_packets_count: u64,
    rtx_bytes_count: u64,
    /// If set, the association is in fast recovery until this TSN is acked.
    fast_recovery_exit_tsn: Option<i64>,
    outstanding_data: OutstandingData,
}

impl RetransmissionQueue {
    pub(crate) fn new(
        options: &SctpOptions,
        local_initial_tsn: u32,
        remote_a_rwnd: u32,
        use_partial_reliability: bool,
        use_message_interleaving: bool,
    ) -> Self {
        let mut tsn_unwrapper = Unwrapper::<u32>::default();
        let last_cumulative_tsn_ack = tsn_unwrapper.unwrap(local_initial_tsn.wrapping_sub(1));

        Self {
            mtu: options.mtu,
            min_cwnd_mtus: options.min_cwnd_mtus,
            use_partial_reliability,
            use_message_interleaving,
            t3_rtx_timer: BackoffTimer::exponential(
                options.initial_rto_us,
                options.timer_max_backoff_timeout_us,
                None,
            ),
            rto: RetransmissionTimeout::new(options),
            tsn_unwrapper,
            cwnd: options.initial_cwnd_mtus * options.mtu,
            rwnd: remote_a_rwnd as usize,
            // RFC 9260 section 7.2.1 allows it to be the receiver window.
            ssthresh: remote_a_rwnd as usize,
            partial_bytes_acked: 0,
            rtx_packets_count: 0,
            rtx_bytes_count: 0,
            fast_recovery_exit_tsn: None,
            outstanding_data: OutstandingData::new(
                use_message_interleaving,
                last_cumulative_tsn_ack,
            ),
        }
    }

    /// Returns `None` if the SACK is discarded, most probably because it arrived out of order.
    pub(crate) fn handle_sack(
        &mut self,
        now_us: i64,
        sack: &SackChunk,
        send_queue: &mut SendQueue,
        events: &mut Events,
    ) -> Option<SackOutcome> {
        if !self.is_sack_valid(sack) {
            return None;
        }

        let previous_cumulative_tsn_ack = self.outstanding_data.last_cumulative_tsn_ack();
        let previous_unacked_packet_bytes = self.outstanding_data.unacked_packet_bytes();
        let cumulative_tsn_ack = self.tsn_unwrapper.unwrap(sack.cumulative_tsn_ack);
        let gap_ack_blocks = sack.validated_gap_ack_blocks();

        // NOTE: The measured RTT is higher than the real one if the peer delayed the SACK.
        let rtt_us = self
            .outstanding_data
            .measure_rtt_us(now_us, cumulative_tsn_ack)
            .filter(|_| gap_ack_blocks.is_empty());

        if let Some(rtt_us) = rtt_us {
            self.observe_rtt_us(rtt_us);
        }

        // Do this before processing the SACK, since it can report new losses that make the
        // association enter fast recovery again.
        self.fast_recovery_exit_tsn
            .take_if(|exit_tsn| cumulative_tsn_ack >= *exit_tsn);

        let ack_info = self.outstanding_data.handle_sack(
            now_us,
            cumulative_tsn_ack,
            &gap_ack_blocks,
            self.fast_recovery_exit_tsn.is_some(),
            &mut |stream_id, message_id| send_queue.discard(stream_id, message_id, events),
        );

        for lifecycle_id in ack_info.acked_lifecycle_ids {
            events.push_back(AssociationEvent::LifecycleMessageDelivered(lifecycle_id));
            events.push_back(AssociationEvent::LifecycleMessageEnd(lifecycle_id));
        }

        for lifecycle_id in ack_info.abandoned_lifecycle_ids {
            events.push_back(AssociationEvent::LifecycleMessageExpired {
                lifecycle_id,
                maybe_delivered: true,
            });
            events.push_back(AssociationEvent::LifecycleMessageEnd(lifecycle_id));
        }

        self.rwnd =
            (sack.a_rwnd as usize).saturating_sub(self.outstanding_data.unacked_payload_bytes());

        if cumulative_tsn_ack > previous_cumulative_tsn_ack {
            // The timer is restarted below if there is still outstanding data (RFC 9260 section
            // 6.3.2).
            self.t3_rtx_timer.stop();
            self.handle_increased_cumulative_tsn_ack(
                previous_unacked_packet_bytes,
                ack_info.bytes_acked,
            );
        }

        if ack_info.has_packet_loss {
            self.handle_packet_loss();
        }

        if !self.outstanding_data.is_empty() {
            self.ensure_t3_rtx_timer_is_running(now_us);
        }

        Some(SackOutcome {
            has_new_rtt: rtt_us.is_some(),
            must_clear_error_counter: ack_info.bytes_acked > 0,
        })
    }

    /// NOTE: SACKs with the same cumulative TSN as a previous one are fine, as the gap ack blocks
    /// can be different.
    fn is_sack_valid(&self, sack: &SackChunk) -> bool {
        let cumulative_tsn_ack = self.tsn_unwrapper.peek_unwrap(sack.cumulative_tsn_ack);
        let highest_outstanding_tsn = self.outstanding_data.highest_outstanding_tsn();

        (self.outstanding_data.last_cumulative_tsn_ack()..=highest_outstanding_tsn)
            .contains(&cumulative_tsn_ack)
            && sack
                .gap_ack_blocks
                .iter()
                .all(|block| cumulative_tsn_ack + i64::from(block.end) <= highest_outstanding_tsn)
    }

    fn handle_increased_cumulative_tsn_ack(
        &mut self,
        previous_unacked_packet_bytes: usize,
        bytes_acked: usize,
    ) {
        // Leave some margin, as small packets may have not been sent.
        let is_fully_utilized = previous_unacked_packet_bytes + self.mtu >= self.cwnd;

        // Slow start (RFC 9260 section 7.2.1).
        if self.cwnd <= self.ssthresh {
            if is_fully_utilized && self.fast_recovery_exit_tsn.is_none() {
                self.cwnd += min(bytes_acked, self.mtu);
            }

            return;
        }

        // Congestion avoidance (RFC 9260 section 7.2.2 and RFC 8540 section 3.12).
        self.partial_bytes_acked += bytes_acked;

        if self.partial_bytes_acked >= self.cwnd && is_fully_utilized {
            self.partial_bytes_acked -= self.cwnd;
            self.cwnd += self.mtu;
        }
    }

    fn handle_packet_loss(&mut self) {
        // While in fast recovery the congestion window is not reduced again.
        if self.fast_recovery_exit_tsn.is_some() {
            return;
        }

        self.ssthresh = max(self.cwnd / 2, self.min_cwnd_mtus * self.mtu);
        self.cwnd = self.ssthresh;
        self.partial_bytes_acked = 0;
        self.fast_recovery_exit_tsn = Some(self.outstanding_data.highest_outstanding_tsn());
    }

    /// See RFC 9260 section 6.3.3. The caller must restart the timer and send data.
    pub(crate) fn handle_t3_rtx_timer_expiry(
        &mut self,
        now_us: i64,
        send_queue: &mut SendQueue,
        events: &mut Events,
    ) {
        let previous_cwnd = self.cwnd;

        self.ssthresh = max(self.cwnd / 2, 4 * self.mtu);
        self.cwnd = self.mtu;
        // RFC 8540 section 3.11.
        self.partial_bytes_acked = 0;
        self.outstanding_data
            .nack_all(now_us, &mut |stream_id, message_id| {
                send_queue.discard(stream_id, message_id, events)
            });

        ms_debug_tag!(
            Sctp,
            "HandleT3RtxTimerExpiry",
            "t3-rtx timer has expired [cwnd:{}, previousCwnd:{previous_cwnd}, ssthresh:{}]",
            self.cwnd,
            self.ssthresh
        );
    }

    /// Takes the chunks to be fast retransmitted that fit in `max_len`, regardless of the
    /// congestion window (RFC 9260 section 7.2.4).
    pub(crate) fn take_chunks_for_fast_retransmit(
        &mut self,
        now_us: i64,
        max_len: usize,
        send_queue: &mut SendQueue,
        events: &mut Events,
    ) -> Vec<(u32, UserData)> {
        let chunks = self.outstanding_data.take_chunks_to_be_fast_retransmitted(
            now_us,
            max_len,
            &mut |stream_id, message_id| send_queue.discard(stream_id, message_id, events),
        );
        let Some((first_tsn, _)) = chunks.first() else {
            return chunks;
        };

        // "Restart the T3-rtx timer only if [...] the endpoint is retransmitting the first
        // outstanding DATA chunk sent to that address."
        if *first_tsn == (self.outstanding_data.last_cumulative_tsn_ack() + 1) as u32 {
            self.t3_rtx_timer.stop();
        }

        self.ensure_t3_rtx_timer_is_running(now_us);
        self.rtx_packets_count += 1;
        self.rtx_bytes_count += self.chunks_len(&chunks) as u64;

        chunks
    }

    /// Takes the chunks, both retransmitted and new ones, that fit in `max_len` and are allowed by
    /// the congestion and receiver windows.
    ///
    /// `should_send_forward_tsn()` must be called before in order to abandon expired chunks.
    pub(crate) fn take_chunks_to_send(
        &mut self,
        now_us: i64,
        max_len: usize,
        send_queue: &mut SendQueue,
        events: &mut Events,
    ) -> Vec<(u32, UserData)> {
        let allowed_by_cwnd = self
            .cwnd
            .saturating_sub(self.outstanding_data.unacked_packet_bytes());
        // Regardless of the receiver window, there can always be one chunk in flight (RFC 9260
        // section 6.1).
        let allowed_by_rwnd = if self.outstanding_data.unacked_items() == 0 {
            self.mtu
        } else {
            data_chunk_len(self.use_message_interleaving, self.rwnd)
        };
        let mut max_len = min(max_len, min(allowed_by_cwnd, allowed_by_rwnd)) / 4 * 4;
        let mut chunks = self.outstanding_data.take_chunks_to_be_retransmitted(
            now_us,
            max_len,
            &mut |stream_id, message_id| send_queue.discard(stream_id, message_id, events),
        );

        if !chunks.is_empty() {
            let len = self.chunks_len(&chunks);

            max_len = max_len.saturating_sub(len);
            self.rtx_packets_count += 1;
            self.rtx_bytes_count += len as u64;
        }

        let header_len = data_chunk_header_len(self.use_message_interleaving);

        while max_len > header_len {
            let Some(data_to_send) = send_queue.produce(now_us, max_len - header_len, events)
            else {
                break;
            };
            let data = data_to_send.data;
            let payload_len = data.payload.len();

            max_len =
                max_len.saturating_sub(data_chunk_len(self.use_message_interleaving, payload_len));
            self.rwnd = self.rwnd.saturating_sub(payload_len);

            let tsn = self.outstanding_data.insert(
                data.clone(),
                ItemOptions {
                    outgoing_message_id: data_to_send.outgoing_message_id,
                    max_retransmissions: data_to_send
                        .max_retransmissions
                        .filter(|_| self.use_partial_reliability),
                    expires_at_us: data_to_send
                        .expires_at_us
                        .filter(|_| self.use_partial_reliability),
                    lifecycle_id: data_to_send.lifecycle_id,
                },
                now_us,
                &mut |stream_id, message_id| send_queue.discard(stream_id, message_id, events),
            );

            if let Some(tsn) = tsn {
                if let Some(lifecycle_id) = data_to_send.lifecycle_id {
                    events.push_back(AssociationEvent::LifecycleMessageFullySent(lifecycle_id));
                }

                chunks.push((tsn as u32, data));
            }
        }

        if !chunks.is_empty() {
            self.ensure_t3_rtx_timer_is_running(now_us);
        }

        chunks
    }

    /// Abandons expired chunks and returns whether a FORWARD-TSN should be sent.
    pub(crate) fn should_send_forward_tsn(
        &mut self,
        now_us: i64,
        send_queue: &mut SendQueue,
        events: &mut Events,
    ) -> bool {
        if !self.use_partial_reliability {
            return false;
        }

        self.outstanding_data
            .expire_outstanding_chunks(now_us, &mut |stream_id, message_id| {
                send_queue.discard(stream_id, message_id, events)
            });

        self.outstanding_data.should_send_forward_tsn()
    }

    pub(crate) fn create_forward_tsn(&self, max_len: usize) -> ForwardTsnChunk {
        self.outstanding_data.create_forward_tsn(max_len)
    }

    /// Must be called when a request to reset streams is sent.
    pub(crate) fn begin_reset_streams(&mut self) {
        self.outstanding_data.begin_reset_streams();
    }

    /// Updates the RTO.
    pub(crate) fn observe_rtt_us(&mut self, rtt_us: i64) {
        self.rto.observe_rtt_us(rtt_us);
        self.t3_rtx_timer.set_base_timeout_us(self.rto.rto_us());
    }

    pub(crate) fn rto(&self) -> &RetransmissionTimeout {
        &self.rto
    }

    pub(crate) fn has_data_to_be_fast_retransmitted(&self) -> bool {
        self.outstanding_data.has_data_to_be_fast_retransmitted()
    }

    pub(crate) fn last_assigned_tsn(&self) -> u32 {
        self.outstanding_data.highest_outstanding_tsn() as u32
    }

    pub(crate) fn unacked_items(&self) -> usize {
        self.outstanding_data.unacked_items()
    }

    pub(crate) fn cwnd(&self) -> usize {
        self.cwnd
    }

    pub(crate) fn rwnd(&self) -> usize {
        self.rwnd
    }

    pub(crate) fn rtx_packets_count(&self) -> u64 {
        self.rtx_packets_count
    }

    pub(crate) fn rtx_bytes_count(&self) -> u64 {
        self.rtx_bytes_count
    }

    fn chunks_len(&self, chunks: &[(u32, UserData)]) -> usize {
        chunks
            .iter()
            .map(|(_, data)| data_chunk_len(self.use_message_interleaving, data.payload.len()))
            .sum()
    }

    fn ensure_t3_rtx_timer_is_running(&mut self, now_us: i64) {
        if !self.t3_rtx_timer.is_running() {
            self.t3_rtx_timer.start(now_us);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::sctp::options::SendMessageOptions;
    use crate::rtc::sctp::packet::chunk::{GapAckBlock, DATA_HEADER_LEN};
    use crate::rtc::sctp::types::Message;

    const A_RWND: u32 = 100_000;
    const MTU: usize = 1191;
    const RTO_US: i64 = 500_000;
    /// Room for chunks in a packet.
    const PACKET_LEN: usize = 1176;
    /// Payload that fills a packet.
    const FULL_LEN: usize = PACKET_LEN - DATA_HEADER_LEN;

    struct Test {
        queue: RetransmissionQueue,
        send_queue: SendQueue,
        events: Events,
        now_us: i64,
    }

    impl Test {
        fn new() -> Self {
            Self::with_options(&options(), A_RWND, true)
        }

        fn with_options(options: &SctpOptions, a_rwnd: u32, use_partial_reliability: bool) -> Self {
            let use_message_interleaving = options.enable_message_interleaving;
            let mut send_queue = SendQueue::new(options);

            send_queue.enable_message_interleaving(use_message_interleaving);

            Self {
                queue: RetransmissionQueue::new(
                    options,
                    /*local_initial_tsn*/ 10,
                    a_rwnd,
                    use_partial_reliability,
                    use_message_interleaving,
                ),
                send_queue,
                events: Events::new(),
                now_us: 0,
            }
        }

        fn add(&mut self, len: usize, max_retransmissions: Option<u16>) {
            self.send_queue.add_message(
                self.now_us,
                Message::new(1, 53, vec![0; len]),
                &SendMessageOptions {
                    max_retransmissions,
                    ..Default::default()
                },
            );
        }

        fn add_many(&mut self, count: usize, len: usize) {
            for _ in 0..count {
                self.add(len, None);
            }
        }

        /// Sends just the first fragment of a new message.
        fn send_first_fragment(&mut self, stream_id: u16, options: &SendMessageOptions) {
            // Shorter than the previous ones, so that it goes before the end of them.
            let len = 1000 - 100 * usize::from(stream_id);
            let message = Message::new(stream_id, 53, vec![0; len]);

            self.send_queue.add_message(self.now_us, message, options);

            let max_len = data_chunk_len(self.queue.use_message_interleaving, 4);

            assert_eq!(self.send_with_max_len(max_len).len(), 1);
        }

        fn send_with_max_len(&mut self, max_len: usize) -> Vec<u32> {
            tsns(&self.queue.take_chunks_to_send(
                self.now_us,
                max_len,
                &mut self.send_queue,
                &mut self.events,
            ))
        }

        fn should_send_forward_tsn(&mut self) -> bool {
            self.queue
                .should_send_forward_tsn(self.now_us, &mut self.send_queue, &mut self.events)
        }

        /// TSNs sent in the next packet.
        fn send(&mut self) -> Vec<u32> {
            self.should_send_forward_tsn();
            self.send_with_max_len(PACKET_LEN)
        }

        /// TSNs sent in as many packets as allowed.
        fn send_all(&mut self) -> Vec<u32> {
            std::iter::from_fn(|| Some(self.send()).filter(|tsns| !tsns.is_empty()))
                .flatten()
                .collect()
        }

        fn fast_retransmit(&mut self) -> Vec<u32> {
            tsns(&self.queue.take_chunks_for_fast_retransmit(
                self.now_us,
                PACKET_LEN,
                &mut self.send_queue,
                &mut self.events,
            ))
        }

        fn sack(&mut self, cumulative_tsn_ack: u32, blocks: &[(u16, u16)]) -> Option<SackOutcome> {
            self.sack_with_window(cumulative_tsn_ack, blocks, A_RWND)
        }

        fn sack_with_window(
            &mut self,
            cumulative_tsn_ack: u32,
            blocks: &[(u16, u16)],
            a_rwnd: u32,
        ) -> Option<SackOutcome> {
            let sack = SackChunk {
                cumulative_tsn_ack,
                a_rwnd,
                gap_ack_blocks: blocks
                    .iter()
                    .map(|&(start, end)| GapAckBlock { start, end })
                    .collect(),
                duplicate_tsns: vec![],
            };

            self.queue
                .handle_sack(self.now_us, &sack, &mut self.send_queue, &mut self.events)
        }

        fn expire_t3_rtx_timer(&mut self) {
            self.now_us = self.queue.t3_rtx_timer.next_timeout().unwrap();
            assert!(self.queue.t3_rtx_timer.expire(self.now_us));
            self.queue.handle_t3_rtx_timer_expiry(
                self.now_us,
                &mut self.send_queue,
                &mut self.events,
            );
            self.queue.t3_rtx_timer.restart(self.now_us);
        }
    }

    fn options() -> SctpOptions {
        SctpOptions {
            enable_message_interleaving: false,
            ..Default::default()
        }
    }

    fn tsns(chunks: &[(u32, UserData)]) -> Vec<u32> {
        chunks.iter().map(|(tsn, _)| *tsn).collect()
    }

    #[test]
    fn send_and_ack() {
        let mut test = Test::new();

        assert_eq!(test.send(), []);
        assert_eq!(test.queue.last_assigned_tsn(), 9);
        test.add_many(3, 10);
        assert_eq!(test.send(), [10, 11, 12]);
        assert_eq!(test.queue.unacked_items(), 3);
        assert!(test.queue.t3_rtx_timer.is_running());

        test.now_us += 123;
        assert_eq!(
            test.sack(12, &[]),
            Some(SackOutcome {
                has_new_rtt: true,
                must_clear_error_counter: true
            })
        );
        assert_eq!(test.queue.rto().srtt_us(), 123);
        assert_eq!(test.queue.unacked_items(), 0);
        assert!(!test.queue.t3_rtx_timer.is_running());
        // The same one is processed but without effect.
        assert_eq!(
            test.sack(12, &[]),
            Some(SackOutcome {
                has_new_rtt: false,
                must_clear_error_counter: false
            })
        );
    }

    #[test]
    fn wrong_sacks_are_ignored() {
        let mut test = Test::new();

        assert!(test.sack(9, &[]).is_some());
        assert_eq!(test.sack(8, &[]), None);
        assert_eq!(test.sack(10, &[]), None);
        assert_eq!(test.sack(9, &[(3, 4)]), None);

        test.add_many(8, 10);
        test.send();
        for (cumulative_tsn_ack, blocks) in [
            (8, &[][..]),
            (18, &[]),
            (10_u32.wrapping_add(1 << 31), &[]),
            (12, &[(3, 9)]),
            (9, &[(2, 65535)]),
            (9, &[(11, 16)]),
        ] {
            assert_eq!(test.sack(cumulative_tsn_ack, blocks), None);
        }
        assert_eq!(test.queue.unacked_items(), 8);

        // RFC 9260 section 3.3.4.
        assert!(test.sack(12, &[(2, 3), (5, 5)]).is_some());
        assert_eq!(test.queue.unacked_items(), 2);
    }

    #[test]
    fn fast_retransmit() {
        let mut test = Test::new();

        test.add_many(8, FULL_LEN);
        assert_eq!(test.send_all(), (10..18).collect::<Vec<_>>());

        // TSNs 13 and 14 are lost.
        test.now_us += 100_000;
        for blocks in [&[(3, 3)][..], &[(3, 4)], &[(3, 5)]] {
            assert!(!test.queue.has_data_to_be_fast_retransmitted());
            test.sack(12, blocks);
        }
        assert!(test.queue.has_data_to_be_fast_retransmitted());
        // The window is halved.
        assert_eq!(test.queue.cwnd(), 5955);

        // Only one packet is sent now, and since it is the first missing one the timer is restarted.
        test.now_us += 1000;
        assert_eq!(test.fast_retransmit(), [13]);
        assert!(!test.queue.has_data_to_be_fast_retransmitted());
        assert_eq!(
            test.queue.t3_rtx_timer.next_timeout(),
            Some(test.now_us + RTO_US)
        );
        assert_eq!(test.send_all(), [14]);
        assert_eq!(test.queue.rtx_packets_count(), 2);
        assert_eq!(test.queue.rtx_bytes_count(), 2 * PACKET_LEN as u64);

        // Other loss while in fast recovery. The window is not reduced again.
        test.add_many(5, FULL_LEN);
        let sent = test.send_all();

        assert_eq!(sent[0], 18);

        // TSN 15 to 17 are acked, and 18 is lost.
        let previous_cwnd = test.queue.cwnd();

        test.sack(14, &[(1, 3)]);
        assert_eq!(test.queue.cwnd(), previous_cwnd);
    }

    #[test]
    fn t3_rtx_expiry() {
        let mut test = Test::new();

        test.add_many(5, FULL_LEN);
        assert_eq!(test.send_all(), [10, 11, 12, 13, 14]);
        test.expire_t3_rtx_timer();
        assert_eq!(test.now_us, RTO_US);
        assert_eq!(test.queue.unacked_items(), 0);
        // Only one packet is allowed. Retransmissions go before new data.
        assert_eq!(test.queue.cwnd(), MTU);
        test.add(10, None);
        assert_eq!(test.send_all(), [10]);
        // The timeout is doubled.
        assert_eq!(
            test.queue.t3_rtx_timer.next_timeout(),
            Some(RTO_US + 2 * RTO_US)
        );
        // The window grows as data is acked. No RTT is measured with retransmissions.
        assert!(!test.sack(10, &[]).unwrap().has_new_rtt);
        assert_eq!(test.queue.cwnd(), MTU + PACKET_LEN);
        assert_eq!(test.send_all(), [11, 12]);
        test.sack(12, &[]);
        assert_eq!(test.send_all(), [13, 14, 15]);
        test.sack(15, &[]);
        assert!(!test.queue.t3_rtx_timer.is_running());
    }

    #[test]
    fn limited_retransmissions() {
        // They are only limited if the peer supports partial reliability.
        for (use_partial_reliability, max_retransmissions, retransmissions) in
            [(true, 0, 0), (true, 1, 1), (true, 3, 3), (false, 0, 5)]
        {
            let mut test = Test::with_options(&options(), A_RWND, use_partial_reliability);

            test.add(10, Some(max_retransmissions));
            assert_eq!(test.send_all(), [10]);
            for _ in 0..retransmissions {
                test.expire_t3_rtx_timer();
                assert_eq!(test.send_all(), [10]);
            }
            if use_partial_reliability {
                test.expire_t3_rtx_timer();
                assert_eq!(test.send_all(), []);
                assert!(test.queue.should_send_forward_tsn(
                    test.now_us,
                    &mut test.send_queue,
                    &mut test.events
                ));
                assert_eq!(
                    test.queue.create_forward_tsn(usize::MAX).new_cumulative_tsn,
                    10
                );
                test.sack(10, &[]);
                assert!(!test.queue.should_send_forward_tsn(
                    test.now_us,
                    &mut test.send_queue,
                    &mut test.events
                ));
            }
        }
    }

    #[test]
    fn congestion_window() {
        let mut test = Test::new();
        let initial_cwnd = 10 * MTU;

        test.add_many(10, FULL_LEN);
        assert_eq!(test.queue.cwnd(), initial_cwnd);
        assert_eq!(test.send_all().len(), 10);
        // Slow start.
        test.sack(11, &[]);
        assert_eq!(test.queue.cwnd(), initial_cwnd + MTU);

        // Not used in full, so it does not grow.
        let mut test = Test::new();

        test.add(10, None);
        test.send_all();
        test.sack(10, &[]);
        assert_eq!(test.queue.cwnd(), initial_cwnd);

        // Congestion avoidance: it grows by a MTU per window.
        let mut test = Test::with_options(&options(), 20 * MTU as u32, true);
        test.queue.ssthresh = 0;
        test.add_many(10, FULL_LEN);
        assert_eq!(test.send_all().len(), 10);
        test.sack(14, &[]);
        assert_eq!(test.queue.cwnd(), initial_cwnd);
        test.add_many(5, FULL_LEN);
        test.send_all();
        test.sack(20, &[]);
        assert_eq!(test.queue.cwnd(), initial_cwnd + MTU);
    }

    #[test]
    fn receiver_window() {
        // There can always be one packet in flight.
        let mut test = Test::with_options(&options(), 0, true);

        test.add_many(3, FULL_LEN);
        assert_eq!(test.send_all(), [10]);
        assert_eq!(test.queue.rwnd(), 0);
        test.sack_with_window(10, &[], 0);
        assert_eq!(test.send_all(), [11]);
        test.sack_with_window(11, &[], 1000);
        assert_eq!(test.queue.rwnd(), 1000);
        assert_eq!(test.send_all(), [12]);

        // Data in flight is subtracted from it.
        let mut test = Test::new();

        test.add_many(3, FULL_LEN);
        test.send_all();
        test.sack_with_window(10, &[], 5000);
        assert_eq!(test.queue.rwnd(), 5000 - 2 * FULL_LEN);
    }

    #[test]
    fn it_fits_in_the_available_length() {
        let mut test = Test::new();

        test.add(100, None);

        let mut send = |max_len| {
            let chunks =
                test.queue
                    .take_chunks_to_send(0, max_len, &mut test.send_queue, &mut test.events);

            chunks
                .iter()
                .map(|(_, data)| data.payload.len())
                .collect::<Vec<_>>()
        };

        for (max_len, payload_lens) in [
            (0, &[][..]),
            (16, &[]),
            (19, &[]),
            (20, &[4]),
            (47, &[28]),
            (1000, &[68]),
            (1000, &[]),
        ] {
            assert_eq!(send(max_len), payload_lens, "{max_len}");
        }
    }

    #[test]
    fn fast_retransmit_several_chunks_at_once() {
        let mut test = Test::new();

        test.add_many(8, 4);
        assert_eq!(test.send(), (10..18).collect::<Vec<_>>());

        for (tsn, last_block) in [(18, (5, 6)), (19, (5, 7)), (20, (5, 8))] {
            test.add(4, None);
            assert_eq!(test.send(), [tsn]);
            assert!(!test.queue.has_data_to_be_fast_retransmitted());
            test.sack(12, &[(2, 3), last_block]);
        }

        assert_eq!(test.queue.unacked_items(), 0);
        assert_eq!(test.fast_retransmit(), [13, 16]);
        assert_eq!(test.queue.unacked_items(), 2);
    }

    #[test]
    fn fast_retransmit_of_the_first_outstanding_chunk_restarts_the_timer() {
        // If chunk 11 is not acked, 13 is not the first outstanding one.
        for (cumulative_tsn_ack, start) in [(12, 2), (10, 4)] {
            let mut test = Test::new();

            test.add_many(7, 4);
            assert_eq!(test.send(), (10..17).collect::<Vec<_>>());
            test.sack(10, &[]);

            let next_timeout = test.queue.t3_rtx_timer.next_timeout();

            for end in 0..3 {
                test.now_us += 100_000;

                if start == 4 {
                    test.sack(cumulative_tsn_ack, &[(2, 2), (4, 4 + end)]);
                } else {
                    test.sack(cumulative_tsn_ack, &[(2, 2 + end)]);
                }
            }

            assert!(test.queue.has_data_to_be_fast_retransmitted());
            assert_eq!(
                test.fast_retransmit(),
                if start == 4 { vec![11, 13] } else { vec![13] }
            );
            assert_ne!(test.queue.t3_rtx_timer.next_timeout(), next_timeout);
            assert_eq!(
                test.queue.t3_rtx_timer.next_timeout(),
                Some(test.now_us + test.queue.rto().rto_us())
            );
        }
    }

    #[test]
    fn loss_detected_while_in_fast_recovery() {
        let mut test = Test::new();

        test.add_many(8, 4);
        assert_eq!(test.send().len(), 8);

        for end in 2..=4 {
            test.sack(9, &[(2, end)]);
        }
        assert_eq!(test.fast_retransmit(), [10]);
        assert!(test.queue.fast_recovery_exit_tsn.is_some());

        let cwnd = test.queue.cwnd();

        assert!(cwnd < 10 * MTU);

        // TSN 14 is lost too.
        for end in 6..=8 {
            test.sack(9, &[(2, 4), (6, end)]);
        }
        assert!(test.queue.fast_recovery_exit_tsn.is_some());
        assert_eq!(test.fast_retransmit(), [14]);
        assert_eq!(test.queue.cwnd(), cwnd);

        // It ends once everything sent before it is acked.
        test.sack(16, &[]);
        assert!(test.queue.fast_recovery_exit_tsn.is_some());
        test.sack(17, &[]);
        assert!(test.queue.fast_recovery_exit_tsn.is_none());
    }

    #[test]
    fn abandoned_after_being_nacked_nine_times() {
        let mut test = Test::new();

        test.add(4, Some(2));
        test.add_many(3, 4);
        assert_eq!(test.send(), [10, 11, 12, 13]);

        for first_end in [2, 5, 8] {
            for end in first_end..first_end + 3 {
                assert!(!test.queue.has_data_to_be_fast_retransmitted());
                assert!(!test.should_send_forward_tsn());
                test.sack(9, &[(2, end)]);
            }
            if first_end < 8 {
                assert_eq!(test.fast_retransmit(), [10]);
                test.add_many(3, 4);
                assert_eq!(test.send().len(), 3);
            }
        }

        assert!(!test.queue.has_data_to_be_fast_retransmitted());
        assert_eq!(test.send(), []);
        assert!(test.should_send_forward_tsn());
        assert_eq!(
            test.queue.create_forward_tsn(usize::MAX).new_cumulative_tsn,
            10
        );
    }

    #[test]
    fn messages_that_expire_while_being_sent() {
        let mut test = Test::new();
        let lifetime = SendMessageOptions {
            lifetime_us: Some(10_000),
            ..Default::default()
        };

        // Two whole messages that are in flight, and a partially sent one.
        for _ in 0..2 {
            let message = Message::new(1, 53, vec![0; 4]);

            test.send_queue.add_message(test.now_us, message, &lifetime);
        }
        assert_eq!(test.send(), [10, 11]);
        test.send_first_fragment(1, &lifetime);
        test.now_us += 100_000;
        assert_eq!(test.send_with_max_len(DATA_HEADER_LEN + 8), []);

        // Messages in flight are not affected. The other one has a sent fragment, an expired one and
        // a placeholder.
        assert_eq!(test.queue.unacked_items(), 2);
        assert_eq!(test.queue.last_assigned_tsn(), 14);
        assert!(!test.should_send_forward_tsn());
        test.sack(11, &[]);
        assert!(test.should_send_forward_tsn());
        assert_eq!(
            test.queue.create_forward_tsn(usize::MAX).new_cumulative_tsn,
            14
        );
        assert_eq!(test.send_queue.total_buffered_amount(), 0);
    }

    #[test]
    fn forward_tsn_with_partially_sent_messages() {
        for use_message_interleaving in [false, true] {
            let options = SctpOptions {
                enable_message_interleaving: use_message_interleaving,
                ..Default::default()
            };
            let mut test = Test::with_options(&options, A_RWND, true);
            let limit = |unordered| SendMessageOptions {
                unordered,
                max_retransmissions: Some(0),
                ..Default::default()
            };

            if !use_message_interleaving {
                test.send_first_fragment(1, &limit(false));
                test.expire_t3_rtx_timer();
                assert!(test.should_send_forward_tsn());

                let forward_tsn = test.queue.create_forward_tsn(usize::MAX);

                // The end of the message has its own TSN.
                assert_eq!(forward_tsn.new_cumulative_tsn, 11);
                assert_eq!(forward_tsn.skipped_streams.len(), 1);
                assert_eq!(test.send(), []);
                continue;
            }

            for (stream_id, unordered) in [(1, false), (2, true), (3, false), (4, false)] {
                test.send_first_fragment(stream_id, &limit(unordered));
            }

            test.sack(9, &[(4, 4)]);
            test.expire_t3_rtx_timer();
            assert!(test.should_send_forward_tsn());

            let skipped = |test: &Test| {
                let forward_tsn = test.queue.create_forward_tsn(usize::MAX);

                (
                    forward_tsn.new_cumulative_tsn,
                    forward_tsn
                        .skipped_streams
                        .iter()
                        .map(|stream| (stream.unordered, stream.stream_id, stream.mid))
                        .collect::<Vec<_>>(),
                )
            };
            let streams = vec![(false, 1, 0), (false, 3, 0), (true, 2, 0)];

            assert_eq!(skipped(&test), (12, streams.clone()));
            test.sack(12, &[]);
            assert!(!test.should_send_forward_tsn());
            test.sack(13, &[]);
            assert!(test.should_send_forward_tsn());
            // Those are the ends of the messages.
            assert_eq!(skipped(&test), (16, streams));
        }
    }

    #[test]
    fn one_packet_in_flight_with_zero_window() {
        let mut test = Test::new();

        test.add_many(5, FULL_LEN);
        assert_eq!(test.send_all(), [10, 11, 12, 13, 14]);
        test.sack_with_window(9, &[(3, 3)], 0);
        test.expire_t3_rtx_timer();
        assert_eq!(test.send_all(), [10]);
        test.sack_with_window(9, &[(3, 3)], 0);
        assert_eq!(test.send_all(), []);
        test.sack_with_window(10, &[(2, 2)], 0);
        assert_eq!(test.send_all(), [11]);
        test.sack_with_window(12, &[], 5 * 1188);
        assert_eq!(test.send(), [13]);
        assert_eq!(test.send(), [14]);
        assert_eq!(test.send(), []);
    }

    #[test]
    fn receiver_window_counts_payloads() {
        let mut test = Test::new();

        test.add_many(3, 4);
        assert_eq!(test.queue.rwnd(), 100_000);
        test.send();
        assert_eq!(test.queue.rwnd(), 100_000 - 12);
        test.sack_with_window(10, &[], 1000);
        assert_eq!(test.queue.rwnd(), 1000 - 8);
        test.sack_with_window(12, &[], 2000);
        assert_eq!(test.queue.rwnd(), 2000);

        // It never wraps around.
        test.sack_with_window(12, &[], 0);
        test.add_many(2, 4);
        assert_eq!(test.send_with_max_len(20), [13]);
        assert_eq!(test.queue.rwnd(), 0);
        assert_eq!(test.send(), []);
    }

    #[test]
    fn chunks_are_padded() {
        let mut test = Test::new();

        // Exactly the available length: 200 bytes with padding, and 976.
        test.add(183, None);
        test.add(957, None);
        assert_eq!(test.send(), [10, 11]);
        assert_eq!(test.send_queue.total_buffered_amount(), 0);

        test.add(183, None);
        test.add(961, None);
        assert_eq!(test.send(), [12, 13]);
        assert_eq!(test.send_queue.total_buffered_amount(), 1);
    }
}
