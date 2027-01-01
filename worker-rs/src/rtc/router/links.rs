//! Links with the same Router in other threads, see [`crate::threads`].

use super::{LinkWork, Router};
use crate::channel::{Registration, RouterEntity};
use crate::error::Result;
use crate::protocol::TransportOptions;
use crate::rtc::keys::{DataProducerKey, ProducerKey, TransportKey};
use crate::rtc::transport::{LinkTransport, TransportKind};
use crate::shared::SocketOwner;
use crate::threads::{LinkId, LinkMessage, ProducerCopy, ProducerKind};
use std::rc::Rc;

/// Those of links are internal, so it does not need to be unique.
pub(super) const LINK_ID: &str = "\0link";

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
        let now_us = self.shared.clock.now_us();
        let transport = self.create_link_transport(Some(link_id), thread)?;
        let result = match copy {
            ProducerCopy::Media {
                request,
                scores,
                active_encodings,
            } => self
                .create_producer(transport, *request, now_us)
                .map(|key| {
                    self.producers[key].become_copy(scores, &active_encodings, now_us);
                }),
            ProducerCopy::Data(request) => self.create_data_producer(transport, *request).map(drop),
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

            self.pending_link_work
                .push_back(LinkWork::MayCloseCopy(transport));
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
        let router_id = self.id().to_owned();
        let is_link = self.is_link(transport);

        move |id, entity| {
            if is_link {
                Ok(Registration::new_internal(&shared, id))
            } else {
                Registration::new_entity(&shared, id, (&router_id, router_key), entity)
            }
        }
    }

    fn create_link_transport(
        &mut self,
        link_id: Option<LinkId>,
        thread: usize,
    ) -> Result<TransportKey> {
        let shared = Rc::clone(&self.shared);

        self.create_transport(None, &TransportOptions::default(), |owner| {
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
            active_encodings: producer.active_encodings(),
        };
        let request = producer.consume_request_for_copy(LINK_ID);
        let consumer = self.create_consumer(transport, request)?;

        // So the copy has the same streams as the Producer. Otherwise its Consumers could neither choose
        // layers nor request key frames until the first one comes. They request just those that they need.
        self.consumers[consumer].ignore_key_frames();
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
        let Some(transport) = self.transports.get(key) else {
            return;
        };
        let producer = transport.producers.first().copied();
        let data_producer = transport.data_producers.first().copied();

        match message {
            LinkMessage::Packet(data) => self.transports[key].handle_link_packet(data),
            LinkMessage::Data(message, filter) => {
                if let Some(producer) = data_producer {
                    self.receive_message(producer, message, &filter, now_us);
                }
            }
            LinkMessage::DataLost => {
                if let Some(producer) = data_producer {
                    self.messages_lost(producer);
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
                }
            }
            LinkMessage::WantedLayer(spatial_layer) => {
                let consumer = transport.consumers.first().copied();

                if let Some(link) = transport.link() {
                    link.set_wanted_layer(spatial_layer);
                }

                if let Some(key) = consumer {
                    self.update_wanted_layers(self.consumers[key].producer, now_us);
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
