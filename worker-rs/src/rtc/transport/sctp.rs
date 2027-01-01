use crate::error::{ms_new_error, ms_new_type_error, Result};
use crate::protocol::TransportOptions;
use crate::rtc::consts::{OUTGOING_SCTP_PACKET_MAX_SIZE, SCTP_RECEIVER_WINDOW_BUFFER_MIN_SIZE};
use crate::rtc::data_consumer::SctpStreamInfo;
use crate::rtc::data_message::DataMessage;
use crate::rtc::keys::{DataConsumerKey, DataProducerKey};
use crate::rtc::sctp::{
    Association, AssociationState, Message, SctpOptions, SctpStreamParameters, SendMessageOptions,
};
use crate::types::{
    DumpEntry, SctpListenerDump, SctpNegotiatedCapabilities, SctpTransportStats, TransportBaseDump,
};
use std::collections::{HashMap, HashSet};

const MS_CLASS: &str = "RTC::Transport";

/// Identifies the messages of the Data Channel Establishment Protocol.
pub(crate) const DCEP_PPID: u32 = 50;
const DCEP_DATA_CHANNEL_ACK: u8 = 0x02;
const DCEP_DATA_CHANNEL_OPEN: u8 = 0x03;

/// What depends on the kind of Transport.
#[derive(Debug, Clone, Copy)]
pub(super) struct SctpSecurity {
    /// Needed unless the packets are protected by DTLS.
    pub(super) require_authenticated_cookie: bool,
    /// Length of what is prepended to messages.
    pub(super) max_message_overhead: usize,
}

/// SCTP association of a Transport along with who uses each one of its streams.
pub(crate) struct Sctp {
    pub(crate) association: Association,
    pub(crate) stream_producers: HashMap<u16, DataProducerKey>,
    pub(crate) stream_consumers: HashMap<u16, DataConsumerKey>,
    /// Streams of the data channels that the remote side opened in-band and whose side of the Worker has
    /// not been closed yet.
    in_band_streams: HashSet<u16>,
    per_stream_send_queue_limit: u32,
}

impl Sctp {
    pub(super) fn new(options: &TransportOptions, security: SctpSecurity) -> Result<Self> {
        const FUNC: &str = "Transport";

        let receiver_window = options.sctp_max_receiver_window_buffer_size as usize;
        let send_buffer_size = options.sctp_send_buffer_size;
        let per_stream_send_queue_limit = options.sctp_per_stream_send_queue_limit;
        let low_threshold = options.sctp_default_stream_buffered_amount_low_threshold;

        if receiver_window < SCTP_RECEIVER_WINDOW_BUFFER_MIN_SIZE {
            return Err(ms_new_type_error!(
                FUNC,
                "sctpMaxReceiverWindowBufferSize must be at least \
                 {SCTP_RECEIVER_WINDOW_BUFFER_MIN_SIZE}"
            ));
        }

        if send_buffer_size == 0 {
            return Err(ms_new_type_error!(
                FUNC,
                "sctpSendBufferSize must be greater than 0"
            ));
        }

        if per_stream_send_queue_limit == 0 {
            return Err(ms_new_type_error!(
                FUNC,
                "sctpPerStreamSendQueueLimit must be greater than 0"
            ));
        }

        // A stream whose message is rejected because of its own queue limit must have its buffered
        // amount above its threshold. Otherwise it would never be told that it is low.
        if low_threshold >= per_stream_send_queue_limit {
            return Err(ms_new_type_error!(
                FUNC,
                "sctpDefaultStreamBufferedAmountLowThreshold ({low_threshold}) must be lower than \
                 sctpPerStreamSendQueueLimit ({per_stream_send_queue_limit})"
            ));
        }

        let is_data_channel = options.is_data_channel;
        let options = SctpOptions {
            mtu: OUTGOING_SCTP_PACKET_MAX_SIZE,
            max_send_message_size: options.max_send_message_size as usize,
            max_send_buffer_size: send_buffer_size as usize,
            per_stream_send_queue_limit: per_stream_send_queue_limit as usize,
            max_receive_message_size: options.max_receive_message_size as usize,
            max_message_overhead: security.max_message_overhead,
            max_receiver_window_buffer_size: receiver_window,
            default_stream_buffered_amount_low_threshold: low_threshold as usize,
            total_buffered_amount_low_threshold: (u64::from(send_buffer_size) * 9 / 10) as usize,
            zero_checksum_method: options.sctp_zero_checksum.into(),
            require_authenticated_cookie: security.require_authenticated_cookie,
            ..SctpOptions::default()
        };

        Ok(Self {
            association: Association::new(options, is_data_channel),
            stream_producers: HashMap::new(),
            stream_consumers: HashMap::new(),
            in_band_streams: HashSet::new(),
            per_stream_send_queue_limit,
        })
    }

    pub(crate) fn add_data_producer(&mut self, stream_id: u16, key: DataProducerKey) -> Result<()> {
        if self.stream_producers.contains_key(&stream_id) {
            return Err(ms_new_error!(
                "AddDataProducer",
                "streamId already exists in SCTP listener [streamId:{stream_id}]"
            ));
        }

        self.stream_producers.insert(stream_id, key);

        Ok(())
    }

    /// Handles a message of the Data Channel Establishment Protocol (RFC 8832).
    ///
    /// NOTE: DataProducers and DataConsumers are only created by the application, so there is nothing
    /// to do with the parameters of the channel. However, until it is acknowledged the remote side must
    /// send everything in order.
    pub(crate) fn receive_dcep_message(&mut self, stream_id: u16, payload: &[u8], now_us: i64) {
        if payload.first() != Some(&DCEP_DATA_CHANNEL_OPEN) {
            return;
        }

        self.in_band_streams.insert(stream_id);
        self.association.send_message(
            Message {
                stream_id,
                ppid: DCEP_PPID,
                payload: vec![DCEP_DATA_CHANNEL_ACK],
            },
            &SendMessageOptions::default(),
            now_us,
        );
    }

    pub(crate) fn is_in_band_stream(&self, stream_id: u16) -> bool {
        self.in_band_streams.contains(&stream_id)
    }

    /// Closes our side of the given data channels, without which the remote one cannot reuse the streams.
    pub(crate) fn reset_streams(&mut self, stream_ids: &[u16], now_us: i64) {
        for stream_id in stream_ids {
            self.in_band_streams.remove(stream_id);
        }

        self.association.reset_streams(stream_ids, now_us);
    }

    pub(super) fn stream_info(&self, stream_id: Option<u16>) -> SctpStreamInfo {
        let to_u32 = |amount| u32::try_from(amount).unwrap_or(u32::MAX);
        let association = &self.association;

        SctpStreamInfo {
            state: Some(association.association_state().dump()),
            buffered_amount: stream_id
                .map_or(0, |id| to_u32(association.stream_buffered_amount(id))),
            buffered_amount_low_threshold: stream_id.map_or(0, |id| {
                to_u32(association.stream_buffered_amount_low_threshold(id))
            }),
        }
    }

    pub(crate) fn set_buffered_amount_low_threshold(
        &mut self,
        stream_id: u16,
        threshold: u32,
    ) -> Result<()> {
        if threshold >= self.per_stream_send_queue_limit {
            return Err(ms_new_type_error!(
                "OnDataConsumerSetBufferedAmountLowThreshold",
                "threshold ({threshold}) must be lower than sctpPerStreamSendQueueLimit ({})",
                self.per_stream_send_queue_limit
            ));
        }

        self.association
            .set_stream_buffered_amount_low_threshold(stream_id, threshold as usize);

        Ok(())
    }

    /// Bytes waiting to be sent in the stream, unless they are above its threshold.
    pub(crate) fn buffered_amount_if_low(&self, stream_id: u16) -> Option<u32> {
        let amount = self.association.stream_buffered_amount(stream_id);
        let threshold = self
            .association
            .stream_buffered_amount_low_threshold(stream_id);

        (amount <= threshold).then_some(amount as u32)
    }

    pub(super) fn send_message(
        &mut self,
        stream: SctpStreamParameters,
        message: DataMessage,
        now_us: i64,
    ) -> crate::rtc::sctp::SendMessageStatus {
        let unordered = !stream.ordered;

        self.association.send_message(
            Message {
                stream_id: stream.stream_id,
                ppid: message.ppid,
                payload: message.payload,
            },
            &SendMessageOptions {
                unordered,
                lifetime_us: stream
                    .max_packet_life_time
                    .filter(|_| unordered)
                    .map(|life_time_ms| i64::from(life_time_ms) * 1000),
                max_retransmissions: stream.max_retransmits.filter(|_| unordered),
                lifecycle_id: None,
            },
            now_us,
        )
    }

    /// `producer_id` translates the keys of the DataProducers.
    pub(super) fn fill_dump(
        &self,
        dump: &mut TransportBaseDump,
        producer_id: impl Fn(DataProducerKey) -> String,
    ) {
        dump.sctp_parameters = Some(self.association.dump_parameters());
        dump.sctp_state = Some(self.association.association_state().dump());
        dump.sctp_negotiated_capabilities = Some(SctpNegotiatedCapabilities {
            negotiated_max_outbound_streams: self.association.negotiated_max_outbound_streams(),
            negotiated_max_inbound_streams: self.association.negotiated_max_inbound_streams(),
        });
        dump.sctp_listener = Some(SctpListenerDump {
            stream_id_table: self
                .stream_producers
                .iter()
                .map(|(stream_id, producer)| DumpEntry {
                    key: *stream_id,
                    value: producer_id(*producer),
                })
                .collect(),
        });
    }

    /// `None` unless it is connected.
    pub(super) fn stats(
        &self,
        timestamp: i64,
        transport_id: &str,
        transport_stats_id: &str,
    ) -> Option<SctpTransportStats> {
        let state = self.association.association_state();
        let metrics = self
            .association
            .metrics()
            .filter(|_| state == AssociationState::Connected)?;

        Some(SctpTransportStats {
            id: format!("sctp-transport-{transport_id}"),
            timestamp,
            transport_id: transport_stats_id.to_owned(),
            state: state.dump(),
            smoothed_round_trip_time: metrics.srtt_ms.map(|srtt_ms| srtt_ms as f64 / 1000.0),
            congestion_window: metrics.cwnd_bytes as u64,
            receiver_window: metrics.peer_rwnd_bytes,
            mtu: OUTGOING_SCTP_PACKET_MAX_SIZE as u32,
            unack_data: metrics.unack_data_count as u64,
            packets_sent: metrics.tx_packets_count,
            packets_received: metrics.rx_packets_count,
            messages_sent: metrics.tx_messages_count,
            messages_received: metrics.rx_messages_count,
            retransmitted_packets_sent: metrics.rtx_packets_count,
            retransmitted_bytes_sent: metrics.rtx_bytes_count,
        })
    }
}
