//! Data messages: what goes through DataProducers and DataConsumers.

use super::{unknown_method, Router, Work};
use crate::channel::{ChannelRequest, RouterEntity};
use crate::error::{ms_new_error, ms_new_not_found_error, Error, ErrorKind, Result};
use crate::fbs::channel::{
    ChannelNotificationBody, ChannelRequestBodyRef, ChannelRequestResponseBody,
};
use crate::fbs::rtc as fbs;
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::data_consumer::DataConsumer;
use crate::rtc::data_message::{DataMessage, MessageFilter};
use crate::rtc::data_producer::DataProducer;
use crate::rtc::keys::{DataConsumerKey, DataProducerKey, TransportKey};
use crate::rtc::sctp::{AssociationEvent, Message};
use crate::rtc::stats::stats_response;
use crate::rtc::transport::{entity_not_found, SendMessageStatus, Transport};
use crate::threads::LinkMessage;

const MS_CLASS: &str = "RTC::Router";

/// Creation, closure and requests.
impl Router {
    pub(super) fn create_data_producer(
        &mut self,
        transport_key: TransportKey,
        method: &str,
        body: fbs::TransportProduceDataRequestRef<'_>,
    ) -> Result<DataProducerKey> {
        let register = self.registrar(transport_key);
        let transport = &mut self.transports[transport_key];

        transport.assert_supports_data("")?;

        let id = body.data_producer_id()?;

        if self
            .data_producers
            .values()
            .any(|producer| producer.id() == id)
        {
            return Err(ms_new_error!(
                "CheckNoDataProducer",
                "a DataProducer with same dataProducerId already exists [method:{method}]"
            ));
        }

        let max_message_size = transport.max_receive_message_size;
        let key = self.data_producers.try_insert_with_key(|key| {
            let registration = register(id, RouterEntity::DataProducer(key))?;
            let producer = DataProducer::new(registration, transport_key, body, max_message_size)?;

            transport
                .assert_supports_data_type("DataProducer", producer.stream_parameters.is_some())?;

            if let (Some(sctp), Some(stream)) = (&mut transport.sctp, producer.stream_parameters) {
                sctp.add_data_producer(stream.stream_id, key)?;
            }

            Ok::<_, Error>(producer)
        })?;

        self.transports[transport_key].data_producers.push(key);

        Ok(key)
    }

    /// Closes it along with its DataConsumers.
    pub(super) fn close_data_producer(&mut self, key: DataProducerKey, now_us: i64) {
        let Some(producer) = self.data_producers.remove(key) else {
            return;
        };
        self.pending_work
            .extend(producer.links.iter().copied().map(Work::CloseLink));

        let transport = &mut self.transports[producer.transport];

        transport.data_producers.retain(|other| *other != key);

        if let (Some(sctp), Some(stream)) = (&mut transport.sctp, producer.stream_parameters) {
            sctp.stream_producers.remove(&stream.stream_id);

            // "Closing of a data channel MUST be signaled by resetting the corresponding outgoing
            // streams" (RFC 8831 section 6.7).
            if sctp.association.is_data_channel() {
                sctp.association.reset_streams(&[stream.stream_id], now_us);
                self.pending_work
                    .push_back(Work::FlushSctp(producer.transport));
            }
        }

        for consumer_key in &producer.consumers {
            if let Some(consumer) = self.data_consumers.remove(*consumer_key) {
                consumer.producer_closed();
                self.detach_data_consumer(*consumer_key, &consumer, now_us);
            }
        }
    }

    pub(super) fn create_data_consumer(
        &mut self,
        transport_key: TransportKey,
        method: &str,
        body: fbs::TransportConsumeDataRequestRef<'_>,
    ) -> Result<DataConsumerKey> {
        let register = self.registrar(transport_key);
        let transport = &mut self.transports[transport_key];

        transport.assert_supports_data("")?;

        let id = body.data_consumer_id()?;
        let producer_id = body.data_producer_id()?;

        if self
            .data_consumers
            .values()
            .any(|consumer| consumer.id() == id)
        {
            return Err(ms_new_error!(
                "CheckNoDataConsumer",
                "a DataConsumer with same dataConsumerId already exists [method:{method}]"
            ));
        }

        let (producer_key, producer) = self
            .data_producers
            .iter()
            .find(|(_, producer)| producer.id() == producer_id)
            .ok_or_else(|| {
                ms_new_not_found_error!(
                    "OnTransportNewDataConsumer",
                    "DataProducer not found [dataProducerId:{producer_id}]"
                )
            })?;
        let key = self.data_consumers.try_insert_with_key(|key| {
            let registration = register(id, RouterEntity::DataConsumer(key))?;
            let consumer = DataConsumer::new(
                registration,
                transport_key,
                producer_key,
                producer.paused,
                body,
                transport.max_send_message_size,
                transport.is_pipe(),
            )?;

            transport
                .assert_supports_data_type("DataConsumer", consumer.stream_parameters.is_some())?;

            if let (Some(sctp), Some(stream_id)) = (&mut transport.sctp, consumer.stream_id()) {
                if sctp.stream_consumers.contains_key(&stream_id) {
                    return Err(ms_new_error!(
                        "CheckNoSctpDataConsumer",
                        "an SCTP DataConsumer with same streamId {stream_id} already exists \
                         [method:{method}]"
                    ));
                }

                sctp.stream_consumers.insert(stream_id, key);
            }

            Ok::<_, Error>(consumer)
        })?;

        self.data_producers[producer_key].consumers.push(key);
        self.transports[transport_key].data_consumers.push(key);

        Ok(key)
    }

    pub(super) fn close_data_consumer(&mut self, key: DataConsumerKey, now_us: i64) {
        if let Some(consumer) = self.remove_data_consumer(key) {
            self.detach_data_consumer(key, &consumer, now_us);
        }
    }

    fn remove_data_consumer(&mut self, key: DataConsumerKey) -> Option<DataConsumer> {
        let consumer = self.data_consumers.remove(key)?;

        let producer = &mut self.data_producers[consumer.producer];

        producer.consumers.retain(|other| *other != key);
        self.pending_work
            .push_back(Work::MayCloseCopy(producer.transport));

        Some(consumer)
    }

    /// Closes the DataConsumers whose streams were reset by the remote side, which did it because it
    /// closed those data channels, so ours must be reset too.
    fn close_reset_data_consumers(&mut self, key: TransportKey, stream_ids: &[u16], now_us: i64) {
        let mut streams_to_reset = Vec::new();

        for stream_id in stream_ids {
            let consumer_key = self.transports[key]
                .sctp
                .as_mut()
                .and_then(|sctp| sctp.stream_consumers.remove(stream_id));

            if let Some(consumer_key) = consumer_key {
                self.remove_data_consumer(consumer_key);
                self.transports[key]
                    .data_consumers
                    .retain(|other| *other != consumer_key);
                streams_to_reset.push(*stream_id);
            }
        }

        if let (Some(sctp), false) = (&mut self.transports[key].sctp, streams_to_reset.is_empty()) {
            // NOTE: All at once, so that they go in the same request.
            sctp.association.reset_streams(&streams_to_reset, now_us);
        }
    }

    /// Removes a closed DataConsumer from its Transport.
    fn detach_data_consumer(&mut self, key: DataConsumerKey, consumer: &DataConsumer, now_us: i64) {
        let transport = &mut self.transports[consumer.transport];

        transport.data_consumers.retain(|other| *other != key);

        if let (Some(sctp), Some(stream_id)) = (&mut transport.sctp, consumer.stream_id()) {
            sctp.stream_consumers.remove(&stream_id);
            sctp.association.reset_streams(&[stream_id], now_us);
            self.pending_work
                .push_back(Work::FlushSctp(consumer.transport));
        }
    }

    pub(super) fn find_data_producer(
        &self,
        transport: TransportKey,
        id: &str,
        method: &str,
    ) -> Result<DataProducerKey> {
        self.transports[transport]
            .data_producers
            .iter()
            .copied()
            .find(|key| self.data_producers[*key].id() == id)
            .ok_or_else(|| entity_not_found("DataProducer", method))
    }

    pub(super) fn find_data_consumer(
        &self,
        transport: TransportKey,
        id: &str,
        method: &str,
    ) -> Result<DataConsumerKey> {
        self.transports[transport]
            .data_consumers
            .iter()
            .copied()
            .find(|key| self.data_consumers[*key].id() == id)
            .ok_or_else(|| entity_not_found("DataConsumer", method))
    }

    pub(super) fn dump_data_consumer(&self, key: DataConsumerKey) -> ChannelRequestResponseBody {
        let consumer = &self.data_consumers[key];
        let stream = self.transports[consumer.transport].sctp_stream_info(consumer.stream_id());

        ChannelRequestResponseBody::DataConsumerDump(Box::new(consumer.dump(stream)))
    }

    pub(super) fn handle_data_producer_request(
        &mut self,
        key: DataProducerKey,
        request: &ChannelRequest<'_>,
    ) -> Result<()> {
        let producer = &mut self.data_producers[key];

        match request.body {
            ChannelRequestBodyRef::DataProducerDump(_) => {
                request.accept_with(ChannelRequestResponseBody::DataProducerDump(Box::new(
                    producer.dump(),
                )));
            }
            ChannelRequestBodyRef::DataProducerGetStats(_) => {
                let state = self.transports[producer.transport]
                    .sctp_stream_info(None)
                    .state;
                let stats = producer.stats(self.shared.clock.epoch_ms(), state);

                request.accept_with(stats_response(vec![stats]));
            }
            ChannelRequestBodyRef::DataProducerPause(_)
            | ChannelRequestBodyRef::DataProducerResume(_) => {
                let paused = matches!(request.body, ChannelRequestBodyRef::DataProducerPause(_));

                self.set_data_producer_paused(key, paused);
                request.accept();
            }
            _ => return Err(unknown_method(request.method)),
        }

        Ok(())
    }

    pub(super) fn set_data_producer_paused(&mut self, key: DataProducerKey, paused: bool) {
        let producer = &mut self.data_producers[key];

        producer.paused = paused;

        for consumer_key in &producer.consumers {
            self.data_consumers[*consumer_key].set_producer_paused(paused);
        }

        self.tell_data_copies(key, || LinkMessage::Paused(paused));
    }

    pub(super) fn handle_data_consumer_request(
        &mut self,
        key: DataConsumerKey,
        request: &ChannelRequest<'_>,
        now_us: i64,
    ) -> Result<()> {
        let consumer = &mut self.data_consumers[key];
        let transport = &mut self.transports[consumer.transport];
        let stream = transport.sctp_stream_info(consumer.stream_id());

        match request.body {
            ChannelRequestBodyRef::DataConsumerDump(_) => {
                request.accept_with(self.dump_data_consumer(key));
            }
            ChannelRequestBodyRef::DataConsumerGetStats(_) => {
                let stats = consumer.stats(self.shared.clock.epoch_ms(), stream);

                request.accept_with(stats_response(vec![stats]));
            }
            ChannelRequestBodyRef::DataConsumerPause(_) => {
                consumer.paused = true;
                request.accept();
            }
            ChannelRequestBodyRef::DataConsumerResume(_) => {
                consumer.paused = false;
                request.accept();
            }
            ChannelRequestBodyRef::DataConsumerGetBufferedAmount(_) => {
                consumer.assert_sctp()?;
                request.accept_with(
                    ChannelRequestResponseBody::DataConsumerGetBufferedAmountResponse(Box::new(
                        fbs::DataConsumerGetBufferedAmountResponse {
                            buffered_amount: stream.buffered_amount,
                        },
                    )),
                );
            }
            ChannelRequestBodyRef::DataConsumerSetBufferedAmountLowThreshold(body) => {
                consumer.assert_sctp()?;

                if let (Some(sctp), Some(stream_id)) = (&mut transport.sctp, consumer.stream_id()) {
                    sctp.set_buffered_amount_low_threshold(stream_id, body.threshold()?)?;
                    self.pending_work
                        .push_back(Work::FlushSctp(consumer.transport));
                }

                request.accept();
            }
            ChannelRequestBodyRef::DataConsumerSend(body) => {
                let payload = body.data()?;

                consumer.assert_sctp()?;
                consumer.assert_message_size(payload.len())?;

                let message = DataMessage {
                    ppid: body.ppid()?,
                    payload: payload.to_vec(),
                };

                self.pending_work
                    .push_back(Work::FlushSctp(consumer.transport));

                let filter = MessageFilter::default();

                match send_message(consumer, transport, message, &filter, now_us) {
                    SendMessageStatus::Sent => {
                        let stream = transport.sctp_stream_info(consumer.stream_id());

                        request.accept_with(ChannelRequestResponseBody::DataConsumerSendResponse(
                            Box::new(fbs::DataConsumerSendResponse {
                                buffered_amount: stream.buffered_amount,
                            }),
                        ));
                    }
                    // NOTE: The other side of the channel checks these texts.
                    SendMessageStatus::SendBufferFull => {
                        request.reject(&Error::new(ErrorKind::Generic, "sctpsendbufferfull"));
                        consumer.sctp_send_buffer_full();
                    }
                    SendMessageStatus::Failed => {
                        return Err(Error::new(ErrorKind::Generic, "message send failed"));
                    }
                }
            }
            ChannelRequestBodyRef::DataConsumerSetSubchannels(body) => {
                consumer.subchannels = body.subchannels()?.iter().collect();
                request.accept_with(
                    ChannelRequestResponseBody::DataConsumerSetSubchannelsResponse(Box::new(
                        fbs::DataConsumerSetSubchannelsResponse {
                            subchannels: consumer.subchannels_list(),
                        },
                    )),
                );
            }
            ChannelRequestBodyRef::DataConsumerAddSubchannel(body) => {
                consumer.subchannels.insert(body.subchannel()?);
                request.accept_with(
                    ChannelRequestResponseBody::DataConsumerAddSubchannelResponse(Box::new(
                        fbs::DataConsumerAddSubchannelResponse {
                            subchannels: consumer.subchannels_list(),
                        },
                    )),
                );
            }
            ChannelRequestBodyRef::DataConsumerRemoveSubchannel(body) => {
                consumer.subchannels.remove(&body.subchannel()?);
                request.accept_with(
                    ChannelRequestResponseBody::DataConsumerRemoveSubchannelResponse(Box::new(
                        fbs::DataConsumerRemoveSubchannelResponse {
                            subchannels: consumer.subchannels_list(),
                        },
                    )),
                );
            }
            _ => return Err(unknown_method(request.method)),
        }

        Ok(())
    }

    /// Delivers a message received by a DataProducer to its DataConsumers.
    pub(super) fn receive_message(
        &mut self,
        key: DataProducerKey,
        message: DataMessage,
        filter: &MessageFilter,
        now_us: i64,
    ) {
        let producer = &mut self.data_producers[key];

        if !producer.receive_message(&message) {
            return;
        }

        self.tell_data_copies(key, || LinkMessage::Data(message.clone(), filter.clone()));

        let producer = &self.data_producers[key];

        // The last one takes the message itself, so there is no need to clone it for it.
        let mut pending = None;

        for consumer_key in &producer.consumers {
            if !self.data_consumers[*consumer_key].wants(filter) {
                continue;
            }

            if let Some(pending_key) = pending.replace(*consumer_key) {
                let consumer = &mut self.data_consumers[pending_key];
                let transport = &mut self.transports[consumer.transport];

                deliver_message(consumer, transport, message.clone(), filter, now_us);
                self.pending_work
                    .push_back(Work::FlushSctp(consumer.transport));
            }
        }

        if let Some(pending_key) = pending {
            let consumer = &mut self.data_consumers[pending_key];
            let transport = &mut self.transports[consumer.transport];

            deliver_message(consumer, transport, message, filter, now_us);
            self.pending_work
                .push_back(Work::FlushSctp(consumer.transport));
        }
    }

    /// Some messages of the DataProducer could not be given to its DataConsumers in this thread. Which
    /// of them wanted them is not known.
    pub(super) fn messages_lost(&mut self, key: DataProducerKey) {
        ms_warn_tag!(
            Message,
            "MessagesLost",
            "this thread is too busy, messages dropped"
        );

        for consumer_key in self.data_producers[key].consumers.clone() {
            let consumer = &mut self.data_consumers[consumer_key];

            if consumer.is_active() {
                let amount = match (
                    &self.transports[consumer.transport].sctp,
                    consumer.stream_id(),
                ) {
                    (Some(sctp), Some(stream_id)) => sctp.buffered_amount_if_low(stream_id),
                    _ => Some(0),
                };

                consumer.sctp_send_buffer_full();

                // What was full is the queue of this thread, which is not anymore. So nothing else would
                // tell it unless the stream is above its threshold.
                if let Some(amount) = amount {
                    consumer.buffered_amount_low(amount);
                }
            }
        }
    }
}

/// SCTP.
impl Router {
    /// NOTE: Not done if there are no DataProducers nor DataConsumers because the peer may have not
    /// started its SCTP stack, so the connection would fail after some time.
    pub(super) fn may_connect_sctp(&mut self, key: TransportKey, now_us: i64) {
        let transport = &mut self.transports[key];

        if !transport.is_connected()
            || (transport.data_producers.is_empty() && transport.data_consumers.is_empty())
        {
            return;
        }

        if let Some(sctp) = &mut transport.sctp {
            sctp.association.connect(now_us);
            self.pending_work.push_back(Work::FlushSctp(key));
        }
    }

    pub(super) fn receive_sctp(&mut self, key: TransportKey, data: &[u8], now_us: i64) {
        match &mut self.transports[key].sctp {
            Some(sctp) => {
                sctp.association.receive(data, now_us);
                self.flush_sctp(key, now_us);
            }
            None => ms_debug_tag!(
                Sctp,
                "ReceiveSctpData",
                "ignoring SCTP packet (SCTP not enabled)"
            ),
        }
    }

    /// Sends the packets of the association and handles its events.
    pub(super) fn flush_sctp(&mut self, key: TransportKey, now_us: i64) {
        while let Some(transport) = self.transports.get_mut(key) {
            let Some(sctp) = &mut transport.sctp else {
                return;
            };

            if let Some(data) = sctp.association.poll_transmit() {
                transport.send_sctp(&data, now_us);
            } else if let Some(event) = sctp.association.poll_event() {
                self.handle_sctp_event(key, event, now_us);
            } else {
                return;
            }
        }
    }

    fn handle_sctp_event(&mut self, key: TransportKey, event: AssociationEvent, now_us: i64) {
        const FUNC: &str = "OnAssociationEvent";

        let transport = &mut self.transports[key];
        let Some(sctp) = &mut transport.sctp else {
            return;
        };

        match event {
            AssociationEvent::Connecting => {
                transport.notify_sctp_state(fbs::sctp::types::SctpState::Connecting);
            }
            AssociationEvent::Connected => {
                let capabilities = sctp.association.negotiated_capabilities_to_fbs();

                transport.notify(
                    ChannelNotificationBody::TransportSctpNegotiatedCapabilities(Box::new(
                        fbs::TransportSctpNegotiatedCapabilitiesNotification {
                            negotiated_capabilities: Box::new(capabilities),
                        },
                    )),
                );
                transport.notify_sctp_state(fbs::sctp::types::SctpState::Connected);
            }
            AssociationEvent::Failed { kind, message } => {
                ms_warn_tag!(
                    Sctp,
                    FUNC,
                    "SCTP association failed [errorKind:{kind:?}, message:{message}]"
                );
                self.sctp_closed(key, fbs::sctp::types::SctpState::Failed);
            }
            AssociationEvent::Closed { kind, message } => {
                ms_debug_tag!(
                    Sctp,
                    FUNC,
                    "SCTP association closed [errorKind:{kind:?}, message:{message}]"
                );
                self.sctp_closed(key, fbs::sctp::types::SctpState::Closed);
            }
            AssociationEvent::Restarted => {
                ms_debug_tag!(Sctp, FUNC, "SCTP association restarted");
            }
            AssociationEvent::Error { kind, message } => ms_warn_tag!(
                Sctp,
                FUNC,
                "SCTP association error [errorKind:{kind:?}, message:{message}]"
            ),
            AssociationEvent::StreamsResetFailed { message, .. } => ms_warn_tag!(
                Sctp,
                FUNC,
                "SCTP association streams reset failed [message:{message}]"
            ),
            AssociationEvent::MessageReceived(message) => {
                self.receive_sctp_message(key, message, now_us);
            }
            AssociationEvent::InboundStreamsReset(stream_ids) => {
                if sctp.association.is_data_channel() {
                    self.close_reset_data_consumers(key, &stream_ids, now_us);
                }
            }
            AssociationEvent::StreamBufferedAmountLow(stream_id) => {
                if let Some(consumer) = sctp.stream_consumers.get(&stream_id) {
                    let amount = sctp.association.stream_buffered_amount(stream_id);

                    self.data_consumers[*consumer].buffered_amount_low(amount as u32);
                }
            }
            AssociationEvent::TotalBufferedAmountLow => {
                // The message of a DataConsumer may have been rejected because of others that were
                // filling the buffer. It must be told now that there is room, unless its own stream
                // is still above its threshold, since then it will be told later.
                for (stream_id, consumer) in &sctp.stream_consumers {
                    let consumer = &mut self.data_consumers[*consumer];

                    if !consumer.is_waiting_for_buffered_amount_low() {
                        continue;
                    }

                    if let Some(amount) = sctp.buffered_amount_if_low(*stream_id) {
                        consumer.buffered_amount_low(amount);
                    }
                }
            }
            AssociationEvent::StreamsResetPerformed(_)
            | AssociationEvent::LifecycleMessageFullySent(_)
            | AssociationEvent::LifecycleMessageExpired { .. }
            | AssociationEvent::LifecycleMessageDelivered(_)
            | AssociationEvent::LifecycleMessageEnd(_) => {}
        }
    }

    fn sctp_closed(&mut self, key: TransportKey, state: fbs::sctp::types::SctpState) {
        let transport = &self.transports[key];

        for consumer in &transport.data_consumers {
            let consumer = &mut self.data_consumers[*consumer];

            if consumer.stream_id().is_some() {
                consumer.sctp_association_closed();
            }
        }

        transport.notify_sctp_state(state);
    }

    fn receive_sctp_message(&mut self, key: TransportKey, message: Message, now_us: i64) {
        const FUNC: &str = "OnAssociationMessageReceived";

        let transport = &self.transports[key];
        let producer = transport
            .sctp
            .as_ref()
            .and_then(|sctp| sctp.stream_producers.get(&message.stream_id).copied());
        let Some(producer) = producer else {
            ms_warn_tag!(
                Sctp,
                FUNC,
                "no suitable DataProducer for received SCTP message [streamId:{}]",
                message.stream_id
            );

            return;
        };
        let mut message = DataMessage {
            ppid: message.ppid,
            payload: message.payload,
        };
        let mut filter = MessageFilter::default();

        if transport.is_pipe() {
            filter = MessageFilter::decode(&mut message.payload).unwrap_or_default();

            // NOTE: The association accepted it taking into account what has been removed now.
            if message.payload.len() > transport.max_receive_message_size {
                ms_warn_tag!(
                    Sctp,
                    FUNC,
                    "dropping too large received message [messageByteLength:{}, \
                     maxReceiveMessageSize:{}]",
                    message.payload.len(),
                    transport.max_receive_message_size
                );

                return;
            }
        }

        self.receive_message(producer, message, &filter, now_us);
    }
}

/// Same as [`send_message()`] but nobody waits for the result.
fn deliver_message(
    consumer: &mut DataConsumer,
    transport: &mut Transport,
    message: DataMessage,
    filter: &MessageFilter,
    now_us: i64,
) {
    if send_message(consumer, transport, message, filter, now_us)
        == SendMessageStatus::SendBufferFull
    {
        consumer.sctp_send_buffer_full();
    }
}

/// It fails if the DataConsumer discards the message.
fn send_message(
    consumer: &mut DataConsumer,
    transport: &mut Transport,
    message: DataMessage,
    filter: &MessageFilter,
    now_us: i64,
) -> SendMessageStatus {
    // NOTE: What is added by a PipeTransport does not count.
    let len = message.payload.len();
    let Some(message) = consumer.prepare_message(message, filter) else {
        return SendMessageStatus::Failed;
    };
    let status = transport.send_message(consumer, message, now_us);

    if status == SendMessageStatus::Sent {
        consumer.message_sent(len);
    }

    status
}
