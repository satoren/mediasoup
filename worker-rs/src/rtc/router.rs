mod data;
mod links;
mod media;
mod observers;
mod tracked;

use crate::channel::{ChannelRequest, Registration, RouterEntity};
use crate::error::{ms_new_error, ms_new_not_found_error, Error, Result};
use crate::logger::ms_warn_tag;
use crate::net::NetEvent;
use crate::protocol::{OwnerNotification, RequestBody, ResponseData, TransportOptions};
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
use crate::rtc::rtp::packet_pool::PacketPool;
use crate::rtc::rtp_observer::RtpObserver;
use crate::rtc::stats::stats_response;
use crate::rtc::transport::{
    ConnectRequest, EntityIds, PlainTransport, Transport, TransportEvent, TransportKind,
    WebRtcTransport,
};
use crate::shared::{Shared, SocketOwner};
use crate::types::{DumpEntries, DumpEntry, RouterDump};
use media::trace_events;
use observers::RegisteredRtpObserver;
use slotmap::SlotMap;
use std::collections::VecDeque;
use std::mem;
use std::rc::Rc;
use tracked::Tracked;

const MS_CLASS: &str = "RTC::Router";

/// Something that must be done once the Router is finished with what it is doing.
#[derive(Debug, Clone, Copy)]
enum LinkWork {
    /// The Producer that goes through it has been closed.
    Close(TransportKey),
    /// Close it if nobody uses the copy of the Producer that comes through it.
    MayCloseCopy(TransportKey),
}

/// Owns all its entities, since it moves media and data from the Transport of a Producer to those
/// of its Consumers.
pub(crate) struct Router {
    key: RouterKey,
    registration: Registration,
    shared: Rc<Shared>,
    transports: Tracked<TransportKey, Transport>,
    producers: Tracked<ProducerKey, Producer>,
    consumers: Tracked<ConsumerKey, Consumer>,
    data_producers: SlotMap<DataProducerKey, DataProducer>,
    data_consumers: SlotMap<DataConsumerKey, DataConsumer>,
    rtp_observers: SlotMap<RtpObserverKey, RegisteredRtpObserver>,
    packet_pool: PacketPool,
    pending_link_work: VecDeque<LinkWork>,
}

impl Router {
    pub(crate) fn new(shared: &Rc<Shared>, key: RouterKey, id: &str) -> Result<Self> {
        Ok(Self {
            key,
            registration: Registration::new_router(shared, id, key)?,
            shared: Rc::clone(shared),
            transports: Tracked::default(),
            producers: Tracked::default(),
            consumers: Tracked::default(),
            data_producers: SlotMap::default(),
            data_consumers: SlotMap::default(),
            rtp_observers: SlotMap::default(),
            packet_pool: PacketPool::default(),
            pending_link_work: VecDeque::new(),
        })
    }

    /// Including the ones of the links with other threads.
    /// Of its Producers, being each one the only one of its sender.
    #[cfg(test)]
    pub(crate) fn capture_time_sources(
        &self,
    ) -> Vec<Option<crate::rtc::remote_capture_time_estimator::CaptureTimeSource>> {
        self.transports
            .values()
            .flat_map(|transport| transport.media.capture_time_estimators.values())
            .map(|estimator| estimator.source())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn num_transports(&self) -> usize {
        self.transports.values().count()
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn handle_request(
        &mut self,
        request: &ChannelRequest<'_>,
        body: RequestBody,
    ) -> Result<()> {
        let method = request.method;
        let now_us = self.shared.clock.now_us();

        match body {
            RequestBody::RouterDump => {
                request.accept_with(ResponseData::RouterDump(Box::new(self.dump())));
            }
            RequestBody::RouterCreateDirectTransport(body) => {
                let key = self.create_transport(Some(&body.transport_id), &body.base, |_| {
                    Ok(TransportKind::Direct)
                })?;

                request.accept_with(self.dump_transport(key));
            }
            RequestBody::RouterCreatePlainTransport(body) => {
                let shared = Rc::clone(&self.shared);
                let key = self.create_transport(Some(&body.transport_id), &body.base, |owner| {
                    PlainTransport::new_plain(&shared, owner, &body)
                        .map(|plain| TransportKind::Plain(Box::new(plain)))
                })?;

                request.accept_with(self.dump_transport(key));
            }
            RequestBody::RouterCreatePipeTransport(body) => {
                let shared = Rc::clone(&self.shared);
                let key = self.create_transport(Some(&body.transport_id), &body.base, |owner| {
                    PlainTransport::new_pipe(&shared, owner, &body)
                        .map(|plain| TransportKind::Plain(Box::new(plain)))
                })?;

                request.accept_with(self.dump_transport(key));
            }
            RequestBody::RouterCreateActiveSpeakerObserver(body) => {
                self.create_rtp_observer(&body.rtp_observer_id, || {
                    Ok(RtpObserver::new_active_speaker(body.interval, now_us))
                })?;
                request.accept();
            }
            RequestBody::RouterCreateAudioLevelObserver(body) => {
                self.create_rtp_observer(&body.rtp_observer_id, || {
                    RtpObserver::new_audio_level(
                        body.max_entries,
                        body.threshold,
                        body.interval,
                        now_us,
                    )
                })?;
                request.accept();
            }
            RequestBody::RouterCreateWebRtcTransport(body) => {
                let shared = Rc::clone(&self.shared);
                let router_key = self.key;
                let key = self.create_transport(Some(&body.transport_id), &body.base, |owner| {
                    let SocketOwner::Transport(_, key) = owner else {
                        unreachable!("Transports own their sockets");
                    };

                    WebRtcTransport::new(&shared, (router_key, key), &body, now_us)
                        .map(|web_rtc| TransportKind::WebRtc(Box::new(web_rtc)))
                })?;

                request.accept_with(self.dump_transport(key));
            }
            RequestBody::RouterCloseTransport(body) => {
                let key = self
                    .transports
                    .iter()
                    .find(|(_, transport)| {
                        transport.link().is_none() && transport.id() == body.transport_id
                    })
                    .map(|(key, _)| key)
                    .ok_or_else(|| {
                        ms_new_not_found_error!(
                            "AssertAndGetTransportById",
                            "Transport not found [method:{method}]"
                        )
                    })?;

                self.close_transport(key, now_us);
                request.accept();
            }
            RequestBody::RouterCloseRtpObserver(body) => {
                self.close_rtp_observer(method, &body.rtp_observer_id)?;
                request.accept();
            }
            _ => return Err(unknown_method(method)),
        }

        self.settle(now_us);

        Ok(())
    }

    /// Handles a request sent to one of its entities.
    pub(crate) fn handle_entity_request(
        &mut self,
        entity: RouterEntity,
        request: &ChannelRequest<'_>,
        body: RequestBody,
    ) -> Result<()> {
        let now_us = self.shared.clock.now_us();
        let result = match entity {
            RouterEntity::Transport(key) => {
                self.handle_transport_request(key, request, body, now_us)
            }
            RouterEntity::Producer(key) => self.handle_producer_request(key, request, body, now_us),
            RouterEntity::Consumer(key) => self.handle_consumer_request(key, request, body, now_us),
            RouterEntity::DataProducer(key) => {
                self.handle_data_producer_request(key, request, &body)
            }
            RouterEntity::DataConsumer(key) => {
                self.handle_data_consumer_request(key, request, body, now_us)
            }
            RouterEntity::RtpObserver(key) => {
                self.handle_rtp_observer_request(key, request, &body, now_us)
            }
        };

        self.settle(now_us);

        result
    }

    pub(crate) fn handle_entity_notification(
        &mut self,
        entity: RouterEntity,
        body: OwnerNotification,
    ) -> Result<()> {
        let now_us = self.shared.clock.now_us();

        match (entity, body) {
            (RouterEntity::DataProducer(key), OwnerNotification::DataProducerSend(body)) => {
                let producer = &self.data_producers[key];
                let transport = producer.transport;
                let (message, filter) = producer.message_to_send(body)?;
                let len = message.payload.len();

                self.receive_message(key, message, &filter, now_us);
                self.transports[transport].data_received(len, now_us);
            }
            (RouterEntity::Producer(key), OwnerNotification::ProducerSend { data }) => {
                self.send_through_producer(key, &data, now_us);
            }
            (RouterEntity::Transport(key), OwnerNotification::TransportSendRtcp { data })
                if self.transports[key].is_direct() =>
            {
                self.send_rtcp_through_transport(key, &data, now_us);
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

    /// Flushes the entities that were modified. It must be called at the end of whatever the Router is
    /// told.
    fn settle(&mut self, now_us: i64) {
        // NOTE: Flushing one of them may modify others.
        loop {
            if let Some(key) = self.producers.pop_pending() {
                self.flush_producer(key, now_us);
            } else if let Some(key) = self.consumers.pop_pending() {
                self.flush_consumer(key, now_us);
            } else if let Some(key) = self.transports.pop_pending() {
                self.flush_transport(key, now_us);
            } else if let Some(work) = self.pending_link_work.pop_front() {
                match work {
                    // It may have been closed in the meantime.
                    LinkWork::Close(key) => {
                        if self.transports.contains_key(key) {
                            self.close_transport(key, now_us);
                        }
                    }
                    LinkWork::MayCloseCopy(key) => self.close_copy_if_unused(key, now_us),
                }
            } else {
                break;
            }
        }
    }

    fn dump(&self) -> RouterDump {
        RouterDump {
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
                .map(|producer| DumpEntries {
                    key: producer.id().to_owned(),
                    values: producer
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
                .map(|consumer| DumpEntry {
                    key: consumer.id().to_owned(),
                    value: self.producers[consumer.producer].id().to_owned(),
                })
                .collect(),
            map_producer_id_observer_ids: self
                .producers
                .values()
                .map(|producer| DumpEntries {
                    key: producer.id().to_owned(),
                    values: producer
                        .observers
                        .iter()
                        .map(|key| self.rtp_observers[*key].registration.id().to_owned())
                        .collect(),
                })
                .collect(),
            map_data_producer_id_data_consumer_ids: self
                .data_producers
                .values()
                .map(|producer| DumpEntries {
                    key: producer.id().to_owned(),
                    values: producer
                        .consumers
                        .iter()
                        .map(|key| self.data_consumers[*key].id().to_owned())
                        .collect(),
                })
                .collect(),
            map_data_consumer_id_data_producer_id: self
                .data_consumers
                .values()
                .map(|consumer| DumpEntry {
                    key: consumer.id().to_owned(),
                    value: self.data_producers[consumer.producer].id().to_owned(),
                })
                .collect(),
        }
    }
}

/// Transports.
impl Router {
    /// `id` is `None` if it is the one of a link.
    fn create_transport(
        &mut self,
        id: Option<&str>,
        options: &TransportOptions,
        create_kind: impl FnOnce(SocketOwner) -> Result<TransportKind>,
    ) -> Result<TransportKey> {
        let (shared, router_key) = (Rc::clone(&self.shared), self.key);

        let key = self.transports.try_insert_with_key(|key| {
            // NOTE: First of all, so no sockets are created if the id already exists.
            let registration = match id {
                Some(id) => Registration::new_entity(
                    &shared,
                    id,
                    (self.registration.id(), router_key),
                    RouterEntity::Transport(key),
                )?,
                None => Registration::new_internal(&shared, links::LINK_ID),
            };
            let kind = create_kind(SocketOwner::Transport(router_key, key))?;

            Transport::new(&shared, registration, options, kind)
        })?;

        if self.transports[key].is_connected() {
            self.transport_connected_changed(key, true, self.shared.clock.now_us());
        }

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

        for transport in self.transports.values_mut_unmarked() {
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
            self.close_consumer(key, now_us);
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

    fn dump_transport(&self, key: TransportKey) -> ResponseData {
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
        body: ConnectRequest,
    ) -> Result<()> {
        let now_us = self.shared.clock.now_us();
        let response = self.transports[key].connect(body, now_us)?;

        request.accept_with(response);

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
            NetEvent::Packet {
                source, ecn, data, ..
            } => {
                transport.handle_packet(&source, ecn, data, now_us);
            }
            NetEvent::TcpConnectionClosed { socket_id, .. } => {
                transport.handle_connection_closed(socket_id, now_us);
            }
        }

        self.settle(now_us);
    }

    fn handle_transport_timeout(&mut self, key: TransportKey, now_us: i64) {
        let Some(transport) = self.transports.get_mut(key) else {
            return;
        };

        transport.handle_connection_timeout(now_us);

        if let Some(sctp) = &mut transport.sctp {
            sctp.association.handle_timeout(now_us);
        }

        // NOTE: Before the periodic RTCP, since it may have been disconnected.
        self.flush_transport(key, now_us);

        self.handle_media_timeout(key, now_us);
        self.may_update_desired_bitrate(key, now_us);
        let transport = &mut self.transports[key];

        transport.bwe.handle_timeout(now_us);
        transport.bitrate_distribution_needed |= transport.bwe.allocator.handle_timeout(now_us);
    }

    /// Sends the packets of a Transport and handles its events.
    fn flush_transport(&mut self, key: TransportKey, now_us: i64) {
        self.transports.unmark(key);
        self.flush_sctp(key, now_us);
        self.handle_transport_events(key, now_us);
        self.flush_bwe(key, now_us);
        self.flush_pacer(key, now_us);

        let transport = self.transports.get_mut_unmarked(key);

        if mem::take(&mut transport.bitrate_distribution_needed)
            || transport.bwe.must_check_congestion(now_us)
        {
            self.distribute_bitrate(key, now_us);
        }

        self.schedule_transport(key);
    }

    fn schedule_transport(&self, key: TransportKey) {
        self.schedule(
            RouterEntity::Transport(key),
            self.transports[key].next_timeout(),
        );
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
    }

    fn handle_transport_events(&mut self, key: TransportKey, now_us: i64) {
        // NOTE: Handling them may generate others.
        let mut events = VecDeque::from(self.transports.get_mut_unmarked(key).take_events());

        while let Some(event) = events.pop_front() {
            match event {
                TransportEvent::PacketReceived(len) => {
                    self.transports
                        .get_mut_unmarked(key)
                        .data_received(len, now_us);
                }
                TransportEvent::Connected => {
                    self.transport_connected_changed(key, true, now_us);
                    self.may_connect_sctp(key, now_us);
                }
                TransportEvent::Disconnected => {
                    self.transport_connected_changed(key, false, now_us);
                }
                TransportEvent::PacketSent(len) => {
                    self.transports.get_mut_unmarked(key).data_sent(len, now_us);
                }
                TransportEvent::PacketOverheadChanged => {
                    self.transports[key].packet_overhead_changed();
                }
                TransportEvent::PathChanged => {
                    let transport = &mut self.transports[key];

                    transport.packet_overhead_changed();
                    transport.bwe.path_changed(now_us);
                }
                TransportEvent::Rtp { packet, ecn } => {
                    self.receive_rtp_packet(key, packet, ecn, now_us);
                }
                TransportEvent::RtpDecryptionFailed { ssrc } => {
                    self.receive_rtp_packet_failed_decryption(key, ssrc);
                }
                TransportEvent::Rtcp(packet) => self.receive_rtcp_packets(key, packet, now_us),
                TransportEvent::Sctp(data) => self.receive_sctp(key, &data, now_us),
            }

            events.extend(self.transports.get_mut_unmarked(key).take_events());
        }
    }

    fn handle_transport_request(
        &mut self,
        key: TransportKey,
        request: &ChannelRequest<'_>,
        body: RequestBody,
        now_us: i64,
    ) -> Result<()> {
        let method = request.method;

        match body {
            RequestBody::TransportDump => {
                request.accept_with(self.dump_transport(key));
            }
            RequestBody::TransportGetStats => {
                request.accept_with(stats_response(self.transports[key].stats(now_us)));
            }
            RequestBody::PlainTransportConnect(body) => {
                self.connect_transport(key, request, ConnectRequest::Plain(body))?;
            }
            RequestBody::PipeTransportConnect(body) => {
                self.connect_transport(key, request, ConnectRequest::Pipe(body))?;
            }
            RequestBody::WebRtcTransportConnect(body) => {
                self.connect_transport(key, request, ConnectRequest::WebRtc(body))?;
            }
            RequestBody::WebRtcTransportRestartIce => {
                self.connect_transport(key, request, ConnectRequest::RestartIce)?;
            }
            RequestBody::TransportSetMaxIncomingBitrate(body) => {
                self.transports[key]
                    .bwe
                    .set_max_incoming_bitrate(body.bitrate, now_us);
                request.accept();
            }
            RequestBody::TransportSetMaxOutgoingBitrate(body) => {
                let transport = &mut self.transports[key];

                transport.bwe.set_max_outgoing_bitrate(body.bitrate, now_us);
                // What is sent may be above it even if the available bitrate is not.
                transport.bitrate_distribution_needed = true;
                request.accept();
            }
            RequestBody::TransportSetMinOutgoingBitrate(body) => {
                self.transports[key]
                    .bwe
                    .set_min_outgoing_bitrate(body.bitrate, now_us);
                request.accept();
            }
            RequestBody::TransportEnableTraceEvent(body) => {
                self.transports[key].set_trace_events(trace_events(body.events));
                request.accept();
            }
            RequestBody::TransportProduce(body) => {
                let producer_key = self.create_producer(key, *body, now_us)?;
                let producer = &self.producers[producer_key];

                request.accept_with(ResponseData::TransportProduce {
                    r#type: producer.r#type(),
                    wanted_layers: producer.wanted_layers(),
                });
            }
            RequestBody::TransportConsume(body) => {
                let consumer_key = self.create_consumer(key, *body)?;
                let consumer = &self.consumers[consumer_key];
                let response = consumer.consume_response(&self.producers[consumer.producer]);

                request.accept_with(ResponseData::TransportConsume(response));
                self.may_connect_consumer(consumer_key, now_us);
                self.update_wanted_layers(self.consumers[consumer_key].producer, now_us);
            }
            RequestBody::TransportCloseProducer(body) => {
                let producer = self.find_producer(key, &body.producer_id, method)?;

                self.close_producer(producer, now_us);
                request.accept();
            }
            RequestBody::TransportCloseConsumer(body) => {
                let consumer = self.find_consumer(key, &body.consumer_id, method)?;

                self.close_consumer(consumer, now_us);
                request.accept();
            }
            RequestBody::TransportProduceData(body) => {
                let producer = self.create_data_producer(key, *body)?;

                request.accept_with(ResponseData::DataProducerDump(Box::new(
                    self.data_producers[producer].dump(),
                )));
                self.may_connect_sctp(key, now_us);
            }
            RequestBody::TransportConsumeData(body) => {
                let consumer = self.create_data_consumer(key, method, *body)?;

                request.accept_with(self.dump_data_consumer(consumer));
                self.may_connect_sctp(key, now_us);
            }
            RequestBody::TransportCloseDataProducer(body) => {
                self.transports[key].assert_supports_data("cannot close DataProducer, ")?;

                let producer = self.find_data_producer(key, &body.data_producer_id, method)?;

                self.close_data_producer(producer, now_us);
                request.accept();
            }
            RequestBody::TransportCloseDataConsumer(body) => {
                self.transports[key].assert_supports_data("cannot close DataConsumer, ")?;

                let consumer = self.find_data_consumer(key, &body.data_consumer_id, method)?;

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
