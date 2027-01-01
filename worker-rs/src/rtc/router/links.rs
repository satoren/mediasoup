//! Links with the same Router in other threads, see [`crate::threads`].

use super::{Router, Work};
use crate::channel::{HandlerId, Registration, RouterEntity};
use crate::error::{Error, Result};
use crate::fbs::rtc as fbs;
use crate::rtc::keys::{DataProducerKey, ProducerKey, TransportKey};
use crate::rtc::transport::{LinkTransport, TransportKind};
use crate::shared::SocketOwner;
use crate::threads::{LinkId, LinkMessage, ProducerCopy, ProducerKind};
use planus::{ReadAsRoot, WriteAsOffset};
use std::rc::Rc;

/// Those of links are internal, so it does not need to be unique.
const LINK_ID: &str = "\0link";

impl Router {
    /// Whether it is in this thread, even if it is a copy.
    pub(crate) fn has_producer(&self, kind: ProducerKind, id: &str) -> bool {
        self.producer_transport(kind, id).is_some()
    }

    fn producer_transport(&self, kind: ProducerKind, id: &str) -> Option<TransportKey> {
        match kind {
            ProducerKind::Media => self
                .producers
                .values()
                .find(|producer| producer.id() == id)
                .map(|producer| producer.transport),
            ProducerKind::Data => self
                .data_producers
                .values()
                .find(|producer| producer.id() == id)
                .map(|producer| producer.transport),
        }
    }

    /// Creates a link through which other thread receives a Producer of this one. `None` if there is no
    /// such Producer.
    pub(crate) fn open_link(
        &mut self,
        kind: ProducerKind,
        producer_id: &str,
        thread: usize,
    ) -> Result<Option<(LinkId, ProducerCopy)>> {
        // NOTE: Copies are never copied.
        if self
            .producer_transport(kind, producer_id)
            .is_none_or(|transport| self.is_link(transport))
        {
            return Ok(None);
        }

        let now_us = self.shared.clock.now_us();
        let transport = self.create_link_transport(None, thread)?;
        let result = match kind {
            ProducerKind::Media => self.consume_for_link(transport, producer_id, now_us),
            ProducerKind::Data => Ok(self.consume_data_for_link(transport, producer_id)),
        };

        if !matches!(result, Ok(Some(_))) {
            self.close_transport(transport, now_us);
        }

        self.settle(now_us);

        let copy = result?;
        let link = self.transports.get(transport).and_then(|it| it.link());

        Ok(link.map(LinkTransport::id).zip(copy))
    }

    /// Creates the copy of a Producer that comes from other thread.
    pub(crate) fn create_copy(
        &mut self,
        link_id: LinkId,
        thread: usize,
        copy: ProducerCopy,
    ) -> Result<()> {
        const METHOD: &str = "link";

        let now_us = self.shared.clock.now_us();
        let transport = self.create_link_transport(Some(link_id), thread)?;
        let result = match copy {
            ProducerCopy::Media { request, scores } => {
                let request = serialize(*request);

                fbs::TransportProduceRequestRef::read_as_root(&request)
                    .map_err(Error::from)
                    .and_then(|request| self.create_producer(transport, METHOD, request))
                    .map(|key| {
                        self.producers[key].set_remote_scores(scores, now_us);
                        // Nobody consumes it yet, so there is nobody to be told about these ones.
                        self.flush_producer(key, now_us);
                    })
            }
            ProducerCopy::Data(request) => {
                let request = serialize(*request);

                fbs::TransportProduceDataRequestRef::read_as_root(&request)
                    .map_err(Error::from)
                    .and_then(|request| self.create_data_producer(transport, METHOD, request))
                    .map(drop)
            }
        };

        if result.is_err() {
            self.close_transport(transport, now_us);
        }

        self.settle(now_us);

        result
    }

    /// Closes the copy of a Producer unless something uses it.
    pub(crate) fn may_close_copy(&mut self, kind: ProducerKind, producer_id: &str) {
        if let Some(transport) = self.producer_transport(kind, producer_id) {
            let now_us = self.shared.clock.now_us();

            self.pending_work.push_back(Work::MayCloseCopy(transport));
            self.settle(now_us);
        }
    }

    /// It does nothing if it is not the Transport of a copy.
    pub(super) fn close_copy_if_unused(&mut self, key: TransportKey, now_us: i64) {
        let Some(transport) = self.transports.get(key) else {
            return;
        };
        let in_use = transport.producers.iter().any(|key| {
            let producer = &self.producers[*key];

            !producer.consumers.is_empty() || !producer.observers.is_empty()
        }) || transport
            .data_producers
            .iter()
            .any(|key| !self.data_producers[*key].consumers.is_empty());

        if transport.link().is_some() && !in_use {
            self.close_transport(key, now_us);
        }
    }

    pub(super) fn is_link(&self, key: TransportKey) -> bool {
        self.transports[key].link().is_some()
    }

    /// Returns what registers the entities of the given Transport.
    pub(super) fn registrar(
        &self,
        transport: TransportKey,
    ) -> impl Fn(&str, RouterEntity) -> Result<Registration> + 'static {
        let (shared, router_key) = (Rc::clone(&self.shared), self.key);
        let is_link = self.is_link(transport);

        move |id, entity| {
            if is_link {
                Ok(Registration::new_internal(&shared, id))
            } else {
                Registration::new(&shared, id, HandlerId::RouterEntity(router_key, entity))
            }
        }
    }

    fn create_link_transport(
        &mut self,
        link_id: Option<LinkId>,
        thread: usize,
    ) -> Result<TransportKey> {
        let shared = Rc::clone(&self.shared);

        let options = serialize(fbs::TransportOptions::default());
        let options = fbs::TransportOptionsRef::read_as_root(&options)?;

        self.create_transport("link", LINK_ID, options, |owner| {
            let SocketOwner::Transport(router, transport) = owner else {
                unreachable!("Transports own their sockets");
            };

            LinkTransport::new(&shared, link_id, thread, (router, transport))
                .map(TransportKind::Link)
        })
    }

    fn consume_for_link(
        &mut self,
        transport: TransportKey,
        producer_id: &str,
        now_us: i64,
    ) -> Result<Option<ProducerCopy>> {
        let Some(producer) = self.producers.values().find(|it| it.id() == producer_id) else {
            return Ok(None);
        };
        let copy = ProducerCopy::Media {
            request: Box::new(producer.copy_request()),
            scores: producer.scores().to_vec(),
        };
        let request = serialize(producer.consume_request_for_copy(LINK_ID));
        let request = fbs::TransportConsumeRequestRef::read_as_root(&request)?;
        let consumer = self.create_consumer(transport, "link", request)?;

        self.may_connect_consumer(consumer, now_us);

        Ok(Some(copy))
    }

    fn consume_data_for_link(
        &mut self,
        transport: TransportKey,
        producer_id: &str,
    ) -> Option<ProducerCopy> {
        let producer = self
            .data_producers
            .values_mut()
            .find(|producer| producer.id() == producer_id)?;

        producer.links.push(transport);

        Some(ProducerCopy::Data(Box::new(producer.copy_request())))
    }

    pub(crate) fn handle_link_message(
        &mut self,
        key: TransportKey,
        message: LinkMessage,
        now_us: i64,
    ) {
        // It may have been closed by a previous message.
        let Some(transport) = self.transports.get_mut(key) else {
            return;
        };
        let producer = transport.producers.first().copied();
        let data_producer = transport.data_producers.first().copied();

        match message {
            LinkMessage::Packet(data) => {
                transport.handle_link_packet(data);
                self.handle_transport_events(key, now_us);
            }
            LinkMessage::Data(message, filter) => {
                if let Some(producer) = data_producer {
                    self.receive_message(producer, message, &filter, now_us);
                }
            }
            LinkMessage::DataLost(filter) => {
                if let Some(producer) = data_producer {
                    self.message_lost(producer, &filter);
                }
            }
            LinkMessage::Paused(paused) => {
                if let Some(producer) = producer {
                    self.set_producer_paused(producer, paused, now_us);
                } else if let Some(producer) = data_producer {
                    self.set_data_producer_paused(producer, paused);
                }
            }
            LinkMessage::Scores(scores) => {
                if let Some(key) = producer {
                    self.producers[key].set_remote_scores(scores, now_us);
                    self.flush_producer(key, now_us);
                }
            }
            LinkMessage::Closed => self.close_transport(key, now_us),
        }

        self.settle(now_us);
    }

    /// Tells something about a Producer to the threads that have a copy.
    pub(super) fn tell_copies(&self, key: ProducerKey, message: impl Fn() -> LinkMessage) {
        if self.shared.threads.threads().is_none() {
            return;
        }

        for consumer in &self.producers[key].consumers {
            if let Some(link) = self.transports[self.consumers[*consumer].transport].link() {
                link.send(message());
            }
        }
    }

    pub(super) fn tell_data_copies(&self, key: DataProducerKey, message: impl Fn() -> LinkMessage) {
        for transport in &self.data_producers[key].links {
            if let Some(link) = self.transports[*transport].link() {
                link.send(message());
            }
        }
    }

    pub(super) fn tell_scores_to_copies(&self, key: ProducerKey) {
        self.tell_copies(key, || {
            LinkMessage::Scores(self.producers[key].scores().to_vec())
        });
    }
}

/// Requests are given serialized to the code that handles them.
fn serialize<T: WriteAsOffset<T>>(request: T) -> Vec<u8> {
    planus::Builder::new().finish(request, None).to_vec()
}
