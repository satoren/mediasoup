use crate::channel::{ChannelRequest, HandlerId, Registration, RouterEntity};
use crate::error::{
    ms_new_error, ms_new_not_found_error, ms_new_type_error, Error, ErrorKind, Result,
};
use crate::fbs::channel::{
    ChannelNotificationBodyRef, ChannelRequestBodyRef, ChannelRequestResponseBody,
};
use crate::fbs::rtc as fbs;
use crate::net::NetEvent;
use crate::rtc::data_consumer::DataConsumer;
use crate::rtc::data_message::{DataMessage, MessageFilter};
use crate::rtc::data_producer::DataProducer;
use crate::rtc::keys::{DataConsumerKey, DataProducerKey, RouterKey, TransportKey};
use crate::rtc::stats::stats_response;
use crate::rtc::transport::{
    entity_not_found, ConnectRequest, EntityIds, PlainTransport, SendMessageStatus, Transport,
    TransportEvent, TransportKind,
};
use crate::shared::{Shared, SocketOwner};
use slotmap::SlotMap;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Router";

/// Owns all its entities, since it moves media and data from the Transport of a Producer to those
/// of its Consumers.
pub(crate) struct Router {
    key: RouterKey,
    registration: Registration,
    shared: Rc<Shared>,
    transports: SlotMap<TransportKey, Transport>,
    data_producers: SlotMap<DataProducerKey, DataProducer>,
    data_consumers: SlotMap<DataConsumerKey, DataConsumer>,
}

impl Router {
    pub(crate) fn new(shared: &Rc<Shared>, key: RouterKey, id: &str) -> Result<Self> {
        Ok(Self {
            key,
            registration: Registration::new(shared, id, HandlerId::Router(key))?,
            shared: Rc::clone(shared),
            transports: SlotMap::default(),
            data_producers: SlotMap::default(),
            data_consumers: SlotMap::default(),
        })
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn handle_request(&mut self, request: &ChannelRequest<'_>) -> Result<()> {
        const FUNC: &str = "HandleRequest";

        let method = request.method;

        match request.body {
            ChannelRequestBodyRef::RouterDump(_) => {
                request.accept_with(ChannelRequestResponseBody::RouterDump(Box::new(
                    self.dump(),
                )));
            }
            ChannelRequestBodyRef::RouterCreateDirectTransport(body) => {
                let base = body.options()?.base()?;
                let key = self.create_transport(method, body.transport_id()?, base, |_| {
                    Ok(TransportKind::Direct)
                })?;

                request.accept_with(self.dump_transport(key));
            }
            ChannelRequestBodyRef::RouterCreatePlainTransport(body) => {
                let (id, options) = (body.transport_id()?, body.options()?);
                let shared = Rc::clone(&self.shared);
                let key = self.create_transport(method, id, options.base()?, |owner| {
                    PlainTransport::new_plain(&shared, id, owner, options)
                        .map(|plain| TransportKind::Plain(Box::new(plain)))
                })?;

                request.accept_with(self.dump_transport(key));
            }
            ChannelRequestBodyRef::RouterCreatePipeTransport(body) => {
                let (id, options) = (body.transport_id()?, body.options()?);
                let shared = Rc::clone(&self.shared);
                let key = self.create_transport(method, id, options.base()?, |owner| {
                    PlainTransport::new_pipe(&shared, id, owner, options)
                        .map(|plain| TransportKind::Plain(Box::new(plain)))
                })?;

                request.accept_with(self.dump_transport(key));
            }
            ChannelRequestBodyRef::RouterCreateWebRtcTransport(_)
            | ChannelRequestBodyRef::RouterCreateActiveSpeakerObserver(_)
            | ChannelRequestBodyRef::RouterCreateAudioLevelObserver(_) => {
                return Err(ms_new_error!(
                    FUNC,
                    "method '{method}' not supported by the Rust worker yet"
                ));
            }
            ChannelRequestBodyRef::RouterCloseTransport(body) => {
                let id = body.transport_id()?;
                let key = self
                    .transports
                    .iter()
                    .find(|(_, transport)| transport.id() == id)
                    .map(|(key, _)| key)
                    .ok_or_else(|| {
                        ms_new_not_found_error!(
                            "AssertAndGetTransportById",
                            "Transport not found [method:{method}]"
                        )
                    })?;

                self.close_transport(key);
                request.accept();
            }
            ChannelRequestBodyRef::RouterCloseRtpObserver(_) => {
                return Err(ms_new_not_found_error!(
                    "AssertAndGetRtpObserverById",
                    "RtpObserver not found [method:{method}]"
                ));
            }
            _ => return Err(unknown_method(method)),
        }

        Ok(())
    }

    /// Handles a request sent to one of its entities.
    pub(crate) fn handle_entity_request(
        &mut self,
        entity: RouterEntity,
        request: &ChannelRequest<'_>,
    ) -> Result<()> {
        match entity {
            RouterEntity::Transport(key) => self.handle_transport_request(key, request),
            RouterEntity::DataProducer(key) => self.handle_data_producer_request(key, request),
            RouterEntity::DataConsumer(key) => self.handle_data_consumer_request(key, request),
            RouterEntity::Producer(_)
            | RouterEntity::Consumer(_)
            | RouterEntity::RtpObserver(_) => Err(unknown_method(request.method)),
        }
    }

    pub(crate) fn handle_entity_notification(
        &mut self,
        entity: RouterEntity,
        body: ChannelNotificationBodyRef<'_>,
    ) -> Result<()> {
        match (entity, body) {
            (
                RouterEntity::DataProducer(key),
                ChannelNotificationBodyRef::DataProducerSend(body),
            ) => {
                let producer = &self.data_producers[key];
                let transport = producer.transport;
                let (message, filter) = producer.message_to_send(body)?;
                let len = message.payload.len();
                let now_us = self.shared.clock.now_us();

                self.receive_message(key, message, &filter, now_us);
                self.transports[transport].data_received(len, now_us);

                Ok(())
            }
            _ => Err(ms_new_error!("HandleNotification", "unknown event")),
        }
    }

    fn dump(&self) -> fbs::RouterDump {
        fbs::RouterDump {
            id: self.id().to_owned(),
            transport_ids: self
                .transports
                .values()
                .map(|transport| transport.id().to_owned())
                .collect(),
            rtp_observer_ids: Vec::new(),
            map_producer_id_consumer_ids: Vec::new(),
            map_consumer_id_producer_id: Vec::new(),
            map_producer_id_observer_ids: Vec::new(),
            map_data_producer_id_data_consumer_ids: self
                .data_producers
                .values()
                .map(|producer| fbs::RouterDataProducerIdDataConsumerIdsEntry {
                    data_producer_id: producer.id().to_owned(),
                    data_consumer_ids: producer
                        .consumers
                        .iter()
                        .map(|key| self.data_consumers[*key].id().to_owned())
                        .collect(),
                })
                .collect(),
            map_data_consumer_id_data_producer_id: self
                .data_consumers
                .values()
                .map(|consumer| fbs::RouterDataConsumerIdDataProducerIdEntry {
                    data_consumer_id: consumer.id().to_owned(),
                    data_producer_id: self.data_producers[consumer.producer].id().to_owned(),
                })
                .collect(),
        }
    }
}

/// Transports.
impl Router {
    fn create_transport(
        &mut self,
        method: &str,
        id: &str,
        options: fbs::TransportOptionsRef<'_>,
        create_kind: impl FnOnce(SocketOwner) -> Result<TransportKind>,
    ) -> Result<TransportKey> {
        if self
            .transports
            .values()
            .any(|transport| transport.id() == id)
        {
            return Err(ms_new_error!(
                "CheckNoTransport",
                "a Transport with same id already exists [method:{method}]"
            ));
        }

        let (shared, router_key) = (Rc::clone(&self.shared), self.key);

        self.transports.try_insert_with_key(|key| {
            let kind = create_kind(SocketOwner::Transport(router_key, key))?;
            let registration = Registration::new(
                &shared,
                id,
                HandlerId::RouterEntity(router_key, RouterEntity::Transport(key)),
            )?;

            Transport::new(&shared, registration, options, kind)
        })
    }

    fn close_transport(&mut self, key: TransportKey) {
        let transport = &self.transports[key];
        let (data_producers, data_consumers) = (
            transport.data_producers.clone(),
            transport.data_consumers.clone(),
        );

        for key in data_producers {
            self.close_data_producer(key);
        }

        for key in data_consumers {
            // It may be already closed if it was consuming from the same Transport.
            if self.data_consumers.contains_key(key) {
                self.close_data_consumer(key);
            }
        }

        self.transports.remove(key);
    }

    fn dump_transport(&self, key: TransportKey) -> ChannelRequestResponseBody {
        let transport = &self.transports[key];

        transport.dump(
            EntityIds {
                data_producers: transport
                    .data_producers
                    .iter()
                    .map(|key| self.data_producers[*key].id().to_owned())
                    .collect(),
                data_consumers: transport
                    .data_consumers
                    .iter()
                    .map(|key| self.data_consumers[*key].id().to_owned())
                    .collect(),
                ..EntityIds::default()
            },
            |_| unreachable!("there are no Producers yet"),
        )
    }

    fn connect_transport(
        &mut self,
        key: TransportKey,
        request: &ChannelRequest<'_>,
        body: ConnectRequest<'_>,
    ) -> Result<()> {
        let mut events = Vec::new();
        let response = self.transports[key].connect(body, &mut events)?;

        request.accept_with(response);
        self.handle_transport_events(key, events, self.shared.clock.now_us());

        Ok(())
    }

    /// Handles something received through a socket of a Transport.
    pub(crate) fn handle_net_event(
        &mut self,
        key: TransportKey,
        event: NetEvent<'_, SocketOwner>,
        now_us: i64,
    ) {
        // It may have been closed by a previous event.
        let Some(transport) = self.transports.get_mut(key) else {
            return;
        };
        let mut events = Vec::new();

        match event {
            NetEvent::Packet { source, data, .. } => {
                transport.handle_packet(&source, data, &mut events);
            }
            NetEvent::TcpConnectionClosed { socket_id, .. } => {
                transport.handle_connection_closed(socket_id);
            }
        }

        self.handle_transport_events(key, events, now_us);
    }

    fn handle_transport_events(
        &mut self,
        key: TransportKey,
        events: Vec<TransportEvent>,
        now_us: i64,
    ) {
        for event in events {
            match event {
                TransportEvent::PacketReceived(len) => {
                    self.transports[key].data_received(len, now_us);
                }
                // NOTE: There are no Producers, Consumers nor SCTP yet.
                TransportEvent::Connected
                | TransportEvent::PacketOverheadChanged
                | TransportEvent::Rtp(_)
                | TransportEvent::RtpDecryptionFailed { .. }
                | TransportEvent::Rtcp(_)
                | TransportEvent::Sctp(_) => {}
            }
        }
    }

    fn handle_transport_request(
        &mut self,
        key: TransportKey,
        request: &ChannelRequest<'_>,
    ) -> Result<()> {
        let method = request.method;

        match request.body {
            ChannelRequestBodyRef::TransportDump(_) => {
                request.accept_with(self.dump_transport(key));
            }
            ChannelRequestBodyRef::TransportGetStats(_) => {
                let now_us = self.shared.clock.now_us();

                request.accept_with(stats_response(self.transports[key].stats(now_us)));
            }
            ChannelRequestBodyRef::PlainTransportConnect(body) => {
                self.connect_transport(key, request, ConnectRequest::Plain(body))?;
            }
            ChannelRequestBodyRef::PipeTransportConnect(body) => {
                self.connect_transport(key, request, ConnectRequest::Pipe(body))?;
            }
            ChannelRequestBodyRef::TransportEnableTraceEvent(body) => {
                let events = body
                    .events()?
                    .iter()
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|_| ms_new_type_error!("HandleRequest", "invalid trace event type"))?;

                self.transports[key].set_trace_events(events);
                request.accept();
            }
            ChannelRequestBodyRef::TransportProduceData(body) => {
                let producer_key = self.create_data_producer(key, method, body)?;

                request.accept_with(ChannelRequestResponseBody::DataProducerDump(Box::new(
                    self.data_producers[producer_key].dump(),
                )));
            }
            ChannelRequestBodyRef::TransportConsumeData(body) => {
                let consumer_key = self.create_data_consumer(key, method, body)?;

                request.accept_with(self.dump_data_consumer(consumer_key));
            }
            ChannelRequestBodyRef::TransportCloseDataProducer(body) => {
                let transport = &self.transports[key];

                transport.assert_supports_data("cannot close DataProducer, ")?;

                let id = body.data_producer_id()?;
                let producer_key = transport
                    .data_producers
                    .iter()
                    .copied()
                    .find(|key| self.data_producers[*key].id() == id)
                    .ok_or_else(|| entity_not_found("DataProducer", method))?;

                self.close_data_producer(producer_key);
                request.accept();
            }
            ChannelRequestBodyRef::TransportCloseDataConsumer(body) => {
                let transport = &self.transports[key];

                transport.assert_supports_data("cannot close DataConsumer, ")?;

                let id = body.data_consumer_id()?;
                let consumer_key = transport
                    .data_consumers
                    .iter()
                    .copied()
                    .find(|key| self.data_consumers[*key].id() == id)
                    .ok_or_else(|| entity_not_found("DataConsumer", method))?;

                self.close_data_consumer(consumer_key);
                request.accept();
            }
            _ => return Err(unknown_method(method)),
        }

        Ok(())
    }
}

/// Data.
impl Router {
    fn create_data_producer(
        &mut self,
        transport_key: TransportKey,
        method: &str,
        body: fbs::TransportProduceDataRequestRef<'_>,
    ) -> Result<DataProducerKey> {
        let transport = &self.transports[transport_key];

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
        let (shared, router_key) = (Rc::clone(&self.shared), self.key);
        let key = self.data_producers.try_insert_with_key(|key| {
            let registration = Registration::new(
                &shared,
                id,
                HandlerId::RouterEntity(router_key, RouterEntity::DataProducer(key)),
            )?;
            let producer = DataProducer::new(registration, transport_key, body, max_message_size)?;

            transport
                .assert_supports_data_type("DataProducer", producer.stream_parameters.is_some())?;

            Ok::<_, Error>(producer)
        })?;

        self.transports[transport_key].data_producers.push(key);

        Ok(key)
    }

    /// Closes it along with its DataConsumers.
    fn close_data_producer(&mut self, key: DataProducerKey) {
        let Some(producer) = self.data_producers.remove(key) else {
            return;
        };

        for consumer_key in &producer.consumers {
            if let Some(consumer) = self.data_consumers.remove(*consumer_key) {
                consumer.producer_closed();
                self.transports[consumer.transport]
                    .data_consumers
                    .retain(|key| key != consumer_key);
            }
        }

        self.transports[producer.transport]
            .data_producers
            .retain(|other| *other != key);
    }

    fn create_data_consumer(
        &mut self,
        transport_key: TransportKey,
        method: &str,
        body: fbs::TransportConsumeDataRequestRef<'_>,
    ) -> Result<DataConsumerKey> {
        let transport = &self.transports[transport_key];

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
        let (shared, router_key) = (Rc::clone(&self.shared), self.key);
        let key = self.data_consumers.try_insert_with_key(|key| {
            let registration = Registration::new(
                &shared,
                id,
                HandlerId::RouterEntity(router_key, RouterEntity::DataConsumer(key)),
            )?;
            let consumer = DataConsumer::new(
                &shared,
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

            Ok::<_, Error>(consumer)
        })?;

        self.data_producers[producer_key].consumers.push(key);
        self.transports[transport_key].data_consumers.push(key);

        Ok(key)
    }

    fn close_data_consumer(&mut self, key: DataConsumerKey) {
        let Some(consumer) = self.data_consumers.remove(key) else {
            return;
        };

        self.data_producers[consumer.producer]
            .consumers
            .retain(|other| *other != key);
        self.transports[consumer.transport]
            .data_consumers
            .retain(|other| *other != key);
    }

    fn dump_data_consumer(&self, key: DataConsumerKey) -> ChannelRequestResponseBody {
        let consumer = &self.data_consumers[key];
        let stream = self.transports[consumer.transport].sctp_stream_info(consumer.stream_id());

        ChannelRequestResponseBody::DataConsumerDump(Box::new(consumer.dump(stream)))
    }

    fn handle_data_producer_request(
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
                producer.paused =
                    matches!(request.body, ChannelRequestBodyRef::DataProducerPause(_));

                for consumer_key in &producer.consumers {
                    self.data_consumers[*consumer_key].set_producer_paused(producer.paused);
                }

                request.accept();
            }
            _ => return Err(unknown_method(request.method)),
        }

        Ok(())
    }

    fn handle_data_consumer_request(
        &mut self,
        key: DataConsumerKey,
        request: &ChannelRequest<'_>,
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
            ChannelRequestBodyRef::DataConsumerSetBufferedAmountLowThreshold(_) => {
                consumer.assert_sctp()?;

                // It cannot be of type SCTP yet.
                return Err(unknown_method(request.method));
            }
            ChannelRequestBodyRef::DataConsumerSend(body) => {
                let payload = body.data()?;

                consumer.assert_sctp()?;
                consumer.assert_message_size(payload.len())?;

                let message = DataMessage {
                    ppid: body.ppid()?,
                    payload: payload.to_vec(),
                };

                let now_us = self.shared.clock.now_us();

                match send_message(
                    consumer,
                    transport,
                    message,
                    &MessageFilter::default(),
                    now_us,
                ) {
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
                        return Err(Error::new(ErrorKind::Generic, "sctpsendbufferfull"));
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
    fn receive_message(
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

        // The last one takes the message itself, so there is no need to clone it for it.
        let mut pending = None;

        for consumer_key in &producer.consumers {
            if !self.data_consumers[*consumer_key].wants(filter) {
                continue;
            }

            if let Some(pending_key) = pending.replace(*consumer_key) {
                let consumer = &mut self.data_consumers[pending_key];
                let transport = &mut self.transports[consumer.transport];

                send_message(consumer, transport, message.clone(), filter, now_us);
            }
        }

        if let Some(pending_key) = pending {
            let consumer = &mut self.data_consumers[pending_key];
            let transport = &mut self.transports[consumer.transport];

            send_message(consumer, transport, message, filter, now_us);
        }
    }
}

fn send_message(
    consumer: &mut DataConsumer,
    transport: &mut Transport,
    message: DataMessage,
    filter: &MessageFilter,
    now_us: i64,
) -> SendMessageStatus {
    let Some(message) = consumer.prepare_message(message, filter) else {
        return SendMessageStatus::Failed;
    };
    let status = transport.send_message(consumer.id(), message, now_us);

    if status == SendMessageStatus::SendBufferFull {
        consumer.sctp_send_buffer_full();
    }

    status
}

fn unknown_method(method: &str) -> Error {
    ms_new_error!("HandleRequest", "unknown method '{method}'")
}
