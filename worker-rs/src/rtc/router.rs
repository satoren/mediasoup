mod data;
mod links;
mod media;
mod observers;

use crate::channel::{ChannelRequest, HandlerId, Registration, RouterEntity};
use crate::error::{ms_new_error, ms_new_not_found_error, Error, Result};
use crate::fbs::channel::{
    ChannelNotificationBodyRef, ChannelRequestBodyRef, ChannelRequestResponseBody,
};
use crate::fbs::rtc as fbs;
use crate::logger::ms_warn_tag;
use crate::net::NetEvent;
use crate::rtc::consts::INCOMING_RTCP_PACKET_MAX_SIZE;
use crate::rtc::consumer::Consumer;
use crate::rtc::data_consumer::DataConsumer;
use crate::rtc::data_producer::DataProducer;
use crate::rtc::keys::{
    ConsumerKey, DataConsumerKey, DataProducerKey, ProducerKey, RouterKey, RtpObserverKey,
    TransportKey,
};
use crate::rtc::producer::Producer;
use crate::rtc::rtcp;
use crate::rtc::rtp_observer::RtpObserver;
use crate::rtc::stats::stats_response;
use crate::rtc::transport::{
    ConnectRequest, EntityIds, PlainTransport, Transport, TransportEvent, TransportKind,
    WebRtcTransport,
};
use crate::shared::{Shared, SocketOwner};
use media::trace_events;
use observers::RegisteredRtpObserver;
use slotmap::SlotMap;
use std::collections::VecDeque;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Router";

/// Something that an entity asked for and must be done once it is finished with what it is doing.
#[derive(Debug, Clone, Copy)]
enum Work {
    /// Handle its events.
    FlushProducer(ProducerKey),
    /// Send the packets of its association and handle its events.
    FlushSctp(TransportKey),
    /// Distribute the available bitrate among its Consumers.
    DistributeBitrate(TransportKey),
    /// Handle the events of its bandwidth estimation.
    FlushBwe(TransportKey),
    /// Close the link, since the Producer that goes through it has been closed.
    CloseLink(TransportKey),
    /// Close the link if nobody uses the copy of the Producer that comes through it.
    MayCloseCopy(TransportKey),
}

/// Owns all its entities, since it moves media and data from the Transport of a Producer to those
/// of its Consumers.
pub(crate) struct Router {
    key: RouterKey,
    registration: Registration,
    shared: Rc<Shared>,
    transports: SlotMap<TransportKey, Transport>,
    producers: SlotMap<ProducerKey, Producer>,
    consumers: SlotMap<ConsumerKey, Consumer>,
    data_producers: SlotMap<DataProducerKey, DataProducer>,
    data_consumers: SlotMap<DataConsumerKey, DataConsumer>,
    rtp_observers: SlotMap<RtpObserverKey, RegisteredRtpObserver>,
    pending_work: VecDeque<Work>,
}

impl Router {
    pub(crate) fn new(shared: &Rc<Shared>, key: RouterKey, id: &str) -> Result<Self> {
        Ok(Self {
            key,
            registration: Registration::new(shared, id, HandlerId::Router(key))?,
            shared: Rc::clone(shared),
            transports: SlotMap::default(),
            producers: SlotMap::default(),
            consumers: SlotMap::default(),
            data_producers: SlotMap::default(),
            data_consumers: SlotMap::default(),
            rtp_observers: SlotMap::default(),
            pending_work: VecDeque::new(),
        })
    }

    /// Including the ones of the links with other threads.
    #[cfg(test)]
    pub(crate) fn num_transports(&self) -> usize {
        self.transports.len()
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn handle_request(&mut self, request: &ChannelRequest<'_>) -> Result<()> {
        let method = request.method;
        let now_us = self.shared.clock.now_us();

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
            ChannelRequestBodyRef::RouterCreateActiveSpeakerObserver(body) => {
                self.create_rtp_observer(method, body.rtp_observer_id()?, || {
                    let options = body.options()?.try_into()?;

                    Ok(RtpObserver::new_active_speaker(&options, now_us))
                })?;
                request.accept();
            }
            ChannelRequestBodyRef::RouterCreateAudioLevelObserver(body) => {
                self.create_rtp_observer(method, body.rtp_observer_id()?, || {
                    RtpObserver::new_audio_level(&body.options()?.try_into()?, now_us)
                })?;
                request.accept();
            }
            ChannelRequestBodyRef::RouterCreateWebRtcTransport(body) => {
                let (id, options) = (body.transport_id()?, body.options()?);
                let shared = Rc::clone(&self.shared);
                let router_key = self.key;
                let key = self.create_transport(method, id, options.base()?, |owner| {
                    let SocketOwner::Transport(_, key) = owner else {
                        unreachable!("Transports own their sockets");
                    };

                    WebRtcTransport::new(&shared, id, (router_key, key), options, now_us)
                        .map(|web_rtc| TransportKind::WebRtc(Box::new(web_rtc)))
                })?;

                request.accept_with(self.dump_transport(key));
            }
            ChannelRequestBodyRef::RouterCloseTransport(body) => {
                let id = body.transport_id()?;
                let key = self
                    .transports
                    .iter()
                    .find(|(_, transport)| transport.link().is_none() && transport.id() == id)
                    .map(|(key, _)| key)
                    .ok_or_else(|| {
                        ms_new_not_found_error!(
                            "AssertAndGetTransportById",
                            "Transport not found [method:{method}]"
                        )
                    })?;

                self.close_transport(key, now_us);
                self.settle(now_us);
                request.accept();
            }
            ChannelRequestBodyRef::RouterCloseRtpObserver(body) => {
                self.close_rtp_observer(method, body.rtp_observer_id()?)?;
                request.accept();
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
        let now_us = self.shared.clock.now_us();
        let result = match entity {
            RouterEntity::Transport(key) => self.handle_transport_request(key, request, now_us),
            RouterEntity::Producer(key) => self.handle_producer_request(key, request, now_us),
            RouterEntity::Consumer(key) => self.handle_consumer_request(key, request, now_us),
            RouterEntity::DataProducer(key) => self.handle_data_producer_request(key, request),
            RouterEntity::DataConsumer(key) => {
                self.handle_data_consumer_request(key, request, now_us)
            }
            RouterEntity::RtpObserver(key) => {
                self.handle_rtp_observer_request(key, request, now_us)
            }
        };

        self.settle(now_us);

        result
    }

    pub(crate) fn handle_entity_notification(
        &mut self,
        entity: RouterEntity,
        body: ChannelNotificationBodyRef<'_>,
    ) -> Result<()> {
        let now_us = self.shared.clock.now_us();

        match (entity, body) {
            (
                RouterEntity::DataProducer(key),
                ChannelNotificationBodyRef::DataProducerSend(body),
            ) => {
                let producer = &self.data_producers[key];
                let transport = producer.transport;
                let (message, filter) = producer.message_to_send(body)?;
                let len = message.payload.len();

                self.receive_message(key, message, &filter, now_us);
                self.transports[transport].data_received(len, now_us);
            }
            (RouterEntity::Producer(key), ChannelNotificationBodyRef::ProducerSend(body)) => {
                self.send_through_producer(key, body.data()?, now_us);
            }
            (RouterEntity::Transport(key), ChannelNotificationBodyRef::TransportSendRtcp(body))
                if self.transports[key].is_direct() =>
            {
                self.send_rtcp_through_transport(key, body.data()?, now_us);
            }
            _ => return Err(ms_new_error!("HandleNotification", "unknown event")),
        }

        self.settle(now_us);

        Ok(())
    }

    /// Tells an entity that its time has come.
    pub(crate) fn handle_entity_timeout(&mut self, entity: RouterEntity, now_us: i64) {
        // NOTE: They may be already closed.
        match entity {
            RouterEntity::Transport(key) => self.handle_transport_timeout(key, now_us),
            RouterEntity::Producer(key) => self.handle_producer_timeout(key, now_us),
            RouterEntity::Consumer(key) => self.handle_consumer_timeout(key, now_us),
            RouterEntity::RtpObserver(key) => self.handle_rtp_observer_timeout(key, now_us),
            RouterEntity::DataProducer(_) | RouterEntity::DataConsumer(_) => {}
        }

        self.settle(now_us);
    }

    fn schedule(&self, entity: RouterEntity, deadline_us: Option<i64>) {
        self.shared
            .timers
            .borrow_mut()
            .schedule((self.key, entity), deadline_us);
    }

    /// Does all pending work. It must be called at the end of whatever the Router is told.
    fn settle(&mut self, now_us: i64) {
        // NOTE: Entities may have been closed in the meantime.
        while let Some(work) = self.pending_work.pop_front() {
            match work {
                Work::FlushProducer(key) => {
                    if self.producers.contains_key(key) {
                        self.flush_producer(key, now_us);
                    }
                }
                Work::FlushSctp(key) => {
                    self.flush_sctp(key, now_us);

                    if self.transports.contains_key(key) {
                        self.handle_transport_events(key, now_us);
                    }
                }
                Work::DistributeBitrate(key) => {
                    if self.transports.contains_key(key) {
                        self.distribute_bitrate(key, now_us);
                        self.flush_transport(key, now_us);
                    }
                }
                Work::FlushBwe(key) => {
                    if self.transports.contains_key(key) {
                        self.flush_transport(key, now_us);
                    }
                }
                Work::CloseLink(key) => {
                    if self.transports.contains_key(key) {
                        self.close_transport(key, now_us);
                    }
                }
                Work::MayCloseCopy(key) => self.close_copy_if_unused(key, now_us),
            }
        }
    }

    fn dump(&self) -> fbs::RouterDump {
        fbs::RouterDump {
            id: self.id().to_owned(),
            transport_ids: self
                .transports
                .values()
                // NOTE: Links are internal.
                .filter(|transport| transport.link().is_none())
                .map(|transport| transport.id().to_owned())
                .collect(),
            rtp_observer_ids: self
                .rtp_observers
                .values()
                .map(|observer| observer.registration.id().to_owned())
                .collect(),
            map_producer_id_consumer_ids: self
                .producers
                .values()
                .map(|producer| fbs::RouterProducerIdConsumerIdsEntry {
                    producer_id: producer.id().to_owned(),
                    consumer_ids: producer
                        .consumers
                        .iter()
                        .map(|key| &self.consumers[*key])
                        .filter(|consumer| !self.is_link(consumer.transport))
                        .map(|consumer| consumer.id().to_owned())
                        .collect(),
                })
                .collect(),
            map_consumer_id_producer_id: self
                .consumers
                .values()
                .filter(|consumer| !self.is_link(consumer.transport))
                .map(|consumer| fbs::RouterConsumerIdProducerIdEntry {
                    consumer_id: consumer.id().to_owned(),
                    producer_id: self.producers[consumer.producer].id().to_owned(),
                })
                .collect(),
            map_producer_id_observer_ids: self
                .producers
                .values()
                .map(|producer| fbs::RouterProducerIdObserverIdsEntry {
                    producer_id: producer.id().to_owned(),
                    observer_ids: producer
                        .observers
                        .iter()
                        .map(|key| self.rtp_observers[*key].registration.id().to_owned())
                        .collect(),
                })
                .collect(),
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
            .any(|transport| transport.link().is_none() && transport.id() == id)
        {
            return Err(ms_new_error!(
                "CheckNoTransport",
                "a Transport with same id already exists [method:{method}]"
            ));
        }

        let (shared, router_key) = (Rc::clone(&self.shared), self.key);

        let key = self.transports.try_insert_with_key(|key| {
            let kind = create_kind(SocketOwner::Transport(router_key, key))?;
            let registration = if matches!(kind, TransportKind::Link(_)) {
                Registration::new_internal(&shared, id)
            } else {
                Registration::new(
                    &shared,
                    id,
                    HandlerId::RouterEntity(router_key, RouterEntity::Transport(key)),
                )?
            };

            Transport::new(&shared, registration, options, kind)
        })?;

        if self.transports[key].is_connected() {
            self.transport_connected_changed(key, true, self.shared.clock.now_us());
        }

        self.schedule_transport(key);

        Ok(key)
    }

    fn transport_removed(&self, transport: &Transport) {
        if let (Some(threads), None) = (self.shared.threads.threads(), transport.link()) {
            threads.transport_removed(self.id(), self.shared.threads.index());
        }
    }

    /// To be called when its WebRtcServer is being closed.
    pub(crate) fn listen_server_closed(&mut self, key: TransportKey) {
        let now_us = self.shared.clock.now_us();

        if self.transports.contains_key(key) {
            self.close_transport(key, now_us);
            self.settle(now_us);
        }
    }

    /// It cannot be used once closed.
    pub(crate) fn close(&mut self) {
        let now_us = self.shared.clock.now_us();

        for transport in self.transports.values_mut() {
            transport.close(now_us);
        }

        for transport in self.transports.values() {
            self.transport_removed(transport);
        }
    }

    /// Socket from which packets of the given PlainTransport are expected.
    #[cfg(fuzzing)]
    pub(crate) fn plain_socket_id_for_fuzzing(&self, key: TransportKey) -> crate::net::SocketId {
        match &self.transports[key].kind {
            TransportKind::Plain(plain) => plain.socket_id(),
            _ => unreachable!("not a PlainTransport"),
        }
    }

    fn close_transport(&mut self, key: TransportKey, now_us: i64) {
        let transport = &mut self.transports[key];

        // Tell the remote side while everything still works.
        transport.close(now_us);

        // NOTE: Some of them may be closed along with others of the same Transport.
        for key in transport.producers.clone() {
            self.close_producer(key, now_us);
        }

        for key in self.transports[key].consumers.clone() {
            self.close_consumer(key);
        }

        for key in self.transports[key].data_producers.clone() {
            self.close_data_producer(key, now_us);
        }

        for key in self.transports[key].data_consumers.clone() {
            self.close_data_consumer(key, now_us);
        }

        for producer in self.data_producers.values_mut() {
            producer.links.retain(|link| *link != key);
        }

        if let Some(transport) = self.transports.remove(key) {
            self.transport_removed(&transport);
        }

        self.schedule(RouterEntity::Transport(key), None);
    }

    fn dump_transport(&self, key: TransportKey) -> ChannelRequestResponseBody {
        let transport = &self.transports[key];

        transport.dump(
            EntityIds {
                producers: transport
                    .producers
                    .iter()
                    .map(|key| self.producers[*key].id().to_owned())
                    .collect(),
                consumers: transport
                    .consumers
                    .iter()
                    .map(|key| self.consumers[*key].id().to_owned())
                    .collect(),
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
            },
            |key| self.producers[key].id().to_owned(),
            |key| self.consumers[key].id().to_owned(),
            |key| self.data_producers[key].id().to_owned(),
        )
    }

    fn connect_transport(
        &mut self,
        key: TransportKey,
        request: &ChannelRequest<'_>,
        body: ConnectRequest<'_>,
    ) -> Result<()> {
        let now_us = self.shared.clock.now_us();
        let response = self.transports[key].connect(body, now_us)?;

        request.accept_with(response);
        self.handle_transport_events(key, now_us);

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

        match event {
            NetEvent::Packet { source, data, .. } => {
                transport.handle_packet(&source, data, now_us);
            }
            NetEvent::TcpConnectionClosed { socket_id, .. } => {
                transport.handle_connection_closed(socket_id, now_us);
            }
        }

        self.handle_transport_events(key, now_us);
        self.settle(now_us);
    }

    fn handle_transport_timeout(&mut self, key: TransportKey, now_us: i64) {
        let Some(transport) = self.transports.get_mut(key) else {
            return;
        };

        transport.handle_connection_timeout(now_us);

        if let Some(sctp) = &mut transport.sctp {
            sctp.association.handle_timeout(now_us);
            self.flush_sctp(key, now_us);
        }

        self.handle_transport_events(key, now_us);

        self.handle_media_timeout(key, now_us);
        self.transports[key].bwe.handle_timeout(now_us);
        self.flush_transport(key, now_us);
    }

    fn flush_transport(&mut self, key: TransportKey, now_us: i64) {
        self.flush_bwe(key, now_us);
        self.schedule_transport(key);
    }

    fn schedule_transport(&self, key: TransportKey) {
        if let Some(transport) = self.transports.get(key) {
            self.schedule(RouterEntity::Transport(key), transport.next_timeout());
        }
    }

    /// Takes RTCP that the other side of the channel sends through a DirectTransport.
    fn send_rtcp_through_transport(&mut self, key: TransportKey, data: &[u8], now_us: i64) {
        const FUNC: &str = "HandleNotification";

        if data.len() > INCOMING_RTCP_PACKET_MAX_SIZE {
            ms_warn_tag!(
                Rtcp,
                FUNC,
                "ignoring RTCP packet exceeding maximum size [len:{}, max \
                 len:{INCOMING_RTCP_PACKET_MAX_SIZE}]",
                data.len()
            );

            return;
        }

        let Some(packet) = rtcp::CompoundPacket::parse(data) else {
            ms_warn_tag!(
                Rtcp,
                FUNC,
                "received data is not a valid RTCP compound or single packet"
            );

            return;
        };

        self.transports[key].data_received(data.len(), now_us);
        self.receive_rtcp_packets(key, packet, now_us);
        self.flush_transport(key, now_us);
    }

    fn handle_transport_events(&mut self, key: TransportKey, now_us: i64) {
        // NOTE: Handling them may generate others.
        let mut events = VecDeque::from(self.transports[key].take_events());

        while let Some(event) = events.pop_front() {
            match event {
                TransportEvent::PacketReceived(len) => {
                    self.transports[key].data_received(len, now_us);
                }
                TransportEvent::Connected => {
                    self.transport_connected_changed(key, true, now_us);
                    self.may_connect_sctp(key, now_us);
                }
                TransportEvent::Disconnected => {
                    self.transport_connected_changed(key, false, now_us);
                }
                TransportEvent::PacketSent(len) => self.transports[key].data_sent(len, now_us),
                TransportEvent::PacketOverheadChanged => {
                    self.transports[key].packet_overhead_changed();
                }
                TransportEvent::Rtp(packet) => self.receive_rtp_packet(key, packet, now_us),
                TransportEvent::RtpDecryptionFailed { ssrc } => {
                    self.receive_rtp_packet_failed_decryption(key, ssrc);
                }
                TransportEvent::Rtcp(packet) => self.receive_rtcp_packets(key, packet, now_us),
                TransportEvent::Sctp(data) => self.receive_sctp(key, &data, now_us),
            }

            events.extend(self.transports[key].take_events());
        }

        self.flush_transport(key, now_us);
    }

    fn handle_transport_request(
        &mut self,
        key: TransportKey,
        request: &ChannelRequest<'_>,
        now_us: i64,
    ) -> Result<()> {
        let method = request.method;

        match request.body {
            ChannelRequestBodyRef::TransportDump(_) => {
                request.accept_with(self.dump_transport(key));
            }
            ChannelRequestBodyRef::TransportGetStats(_) => {
                request.accept_with(stats_response(self.transports[key].stats(now_us)));
            }
            ChannelRequestBodyRef::PlainTransportConnect(body) => {
                self.connect_transport(key, request, ConnectRequest::Plain(body))?;
            }
            ChannelRequestBodyRef::PipeTransportConnect(body) => {
                self.connect_transport(key, request, ConnectRequest::Pipe(body))?;
            }
            ChannelRequestBodyRef::WebRtcTransportConnect(body) => {
                self.connect_transport(key, request, ConnectRequest::WebRtc(body))?;
            }
            ChannelRequestBodyRef::WebRtcTransportRestartIce(_) => {
                self.connect_transport(key, request, ConnectRequest::RestartIce)?;
            }
            ChannelRequestBodyRef::TransportSetMaxIncomingBitrate(body) => {
                self.transports[key]
                    .bwe
                    .set_max_incoming_bitrate(body.max_incoming_bitrate()?, now_us);
                self.flush_transport(key, now_us);
                request.accept();
            }
            ChannelRequestBodyRef::TransportSetMaxOutgoingBitrate(body) => {
                self.transports[key]
                    .bwe
                    .set_max_outgoing_bitrate(body.max_outgoing_bitrate()?, now_us);
                self.flush_transport(key, now_us);
                request.accept();
            }
            ChannelRequestBodyRef::TransportSetMinOutgoingBitrate(body) => {
                self.transports[key]
                    .bwe
                    .set_min_outgoing_bitrate(body.min_outgoing_bitrate()?, now_us);
                self.flush_transport(key, now_us);
                request.accept();
            }
            ChannelRequestBodyRef::TransportEnableTraceEvent(body) => {
                self.transports[key].set_trace_events(trace_events(body.events()?.iter())?);
                request.accept();
            }
            ChannelRequestBodyRef::TransportProduce(body) => {
                let producer = self.create_producer(key, method, body)?;

                request.accept_with(ChannelRequestResponseBody::TransportProduceResponse(
                    Box::new(fbs::TransportProduceResponse {
                        type_: self.producers[producer].type_,
                    }),
                ));
            }
            ChannelRequestBodyRef::TransportConsume(body) => {
                let consumer_key = self.create_consumer(key, method, body)?;
                let consumer = &self.consumers[consumer_key];
                let response = consumer.consume_response(&self.producers[consumer.producer]);

                request.accept_with(ChannelRequestResponseBody::TransportConsumeResponse(
                    Box::new(response),
                ));
                self.may_connect_consumer(consumer_key, now_us);
            }
            ChannelRequestBodyRef::TransportCloseProducer(body) => {
                let producer = self.find_producer(key, body.producer_id()?, method)?;

                self.close_producer(producer, now_us);
                request.accept();
            }
            ChannelRequestBodyRef::TransportCloseConsumer(body) => {
                let consumer = self.find_consumer(key, body.consumer_id()?, method)?;

                self.close_consumer(consumer);
                request.accept();
            }
            ChannelRequestBodyRef::TransportProduceData(body) => {
                let producer = self.create_data_producer(key, method, body)?;

                request.accept_with(ChannelRequestResponseBody::DataProducerDump(Box::new(
                    self.data_producers[producer].dump(),
                )));
                self.may_connect_sctp(key, now_us);
            }
            ChannelRequestBodyRef::TransportConsumeData(body) => {
                let consumer = self.create_data_consumer(key, method, body)?;

                request.accept_with(self.dump_data_consumer(consumer));
                self.may_connect_sctp(key, now_us);
            }
            ChannelRequestBodyRef::TransportCloseDataProducer(body) => {
                self.transports[key].assert_supports_data("cannot close DataProducer, ")?;

                let producer = self.find_data_producer(key, body.data_producer_id()?, method)?;

                self.close_data_producer(producer, now_us);
                request.accept();
            }
            ChannelRequestBodyRef::TransportCloseDataConsumer(body) => {
                self.transports[key].assert_supports_data("cannot close DataConsumer, ")?;

                let consumer = self.find_data_consumer(key, body.data_consumer_id()?, method)?;

                self.close_data_consumer(consumer, now_us);
                request.accept();
            }
            _ => return Err(unknown_method(method)),
        }

        Ok(())
    }
}

fn unknown_method(method: &str) -> Error {
    ms_new_error!("HandleRequest", "unknown method '{method}'")
}
