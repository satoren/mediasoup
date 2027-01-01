use crate::error::{ms_new_error, Error, Result};
use crate::protocol::WorkerNotification;
use crate::rtc::keys::{
    ConsumerKey, DataConsumerKey, DataProducerKey, ProducerKey, RouterKey, RtpObserverKey,
    TransportKey, WebRtcServerKey,
};
use crate::shared::Shared;
use crate::types::WorkerDumpChannelMessageHandlers;
use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::rc::Rc;

const MS_CLASS: &str = "Channel::ChannelMessageRegistrator";

/// Tells the entity that handles the messages sent to a given id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandlerId {
    WebRtcServer(WebRtcServerKey),
    Router(RouterKey),
    RouterEntity(RouterKey, RouterEntity),
}

/// Entity owned by a Router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum RouterEntity {
    Transport(TransportKey),
    Producer(ProducerKey),
    Consumer(ConsumerKey),
    DataProducer(DataProducerKey),
    DataConsumer(DataConsumerKey),
    RtpObserver(RtpObserverKey),
}

impl HandlerId {
    fn handles_notifications(self) -> bool {
        matches!(
            self,
            Self::RouterEntity(
                _,
                RouterEntity::Transport(_)
                    | RouterEntity::Producer(_)
                    | RouterEntity::DataProducer(_)
            )
        )
    }
}

/// Registry of the entities to which messages can be sent.
///
/// NOTE: Unlike the C++ one, it does not hold the handlers but the path to find them from the
/// Worker, which is their only owner.
#[derive(Default)]
pub(crate) struct ChannelMessageRegistrator {
    handlers: RefCell<HashMap<String, HandlerId>>,
}

impl ChannelMessageRegistrator {
    pub(crate) fn dump(&self) -> WorkerDumpChannelMessageHandlers {
        let handlers = self.handlers.borrow();

        WorkerDumpChannelMessageHandlers {
            channel_request_handlers: handlers.keys().cloned().collect(),
            channel_notification_handlers: handlers
                .iter()
                .filter(|(_, handler)| handler.handles_notifications())
                .map(|(id, _)| id.clone())
                .collect(),
        }
    }

    fn register(&self, id: &str, handler: HandlerId) -> Result<()> {
        match self.handlers.borrow_mut().entry(id.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(handler);

                Ok(())
            }
            Entry::Occupied(_) => Err(already_exists(id)),
        }
    }

    pub(crate) fn handler(&self, id: &str) -> Option<HandlerId> {
        self.handlers.borrow().get(id).copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The other side of the channel does not know it, so there are no messages to nor from it.
    Internal,
    /// All threads have their own one, see [`crate::threads`].
    Thread,
    /// It is only in this thread, and the others know it.
    Worker,
}

/// Registration of an entity, which lasts until it is dropped.
pub(crate) struct Registration {
    id: String,
    shared: Rc<Shared>,
    scope: Scope,
}

impl Registration {
    pub(crate) fn new_router(shared: &Rc<Shared>, id: &str, key: RouterKey) -> Result<Self> {
        Self::new_in_all_threads(shared, id, HandlerId::Router(key))
    }

    pub(crate) fn new_web_rtc_server(
        shared: &Rc<Shared>,
        id: &str,
        key: WebRtcServerKey,
    ) -> Result<Self> {
        Self::new_in_all_threads(shared, id, HandlerId::WebRtcServer(key))
    }

    fn new_in_all_threads(shared: &Rc<Shared>, id: &str, handler: HandlerId) -> Result<Self> {
        shared.registrator.register(id, handler)?;

        Ok(Self {
            id: id.to_owned(),
            shared: Rc::clone(shared),
            scope: Scope::Thread,
        })
    }

    /// For something of the given Router.
    pub(crate) fn new_entity(
        shared: &Rc<Shared>,
        id: &str,
        (router_id, router_key): (&str, RouterKey),
        entity: RouterEntity,
    ) -> Result<Self> {
        if !shared.threads.add_entity(router_id, id) {
            return Err(already_exists(id));
        }

        let handler = HandlerId::RouterEntity(router_key, entity);

        if let Err(error) = shared.registrator.register(id, handler) {
            shared.threads.remove_entity(id);

            return Err(error);
        }

        Ok(Self {
            id: id.to_owned(),
            shared: Rc::clone(shared),
            scope: Scope::Worker,
        })
    }

    /// For something that is just used to communicate threads.
    pub(crate) fn new_internal(shared: &Rc<Shared>, id: &str) -> Self {
        Self {
            id: id.to_owned(),
            shared: Rc::clone(shared),
            scope: Scope::Internal,
        }
    }

    pub(crate) fn notify(&self, body: WorkerNotification) {
        if self.scope != Scope::Internal {
            self.shared.channel.notify(self.id.clone(), body);
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if self.scope == Scope::Internal {
            return;
        }

        self.shared
            .registrator
            .handlers
            .borrow_mut()
            .remove(&self.id);

        if self.scope == Scope::Worker {
            self.shared.threads.remove_entity(&self.id);
        }
    }
}

fn already_exists(id: &str) -> Error {
    ms_new_error!("RegisterHandler", "an entity with ID {id} already exists")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicated_ids_are_rejected() {
        let shared = Rc::new(Shared::new_for_tests());
        let router = HandlerId::Router(RouterKey::default());
        let register_producer = || {
            Registration::new_entity(
                &shared,
                "a",
                ("router", RouterKey::default()),
                RouterEntity::Producer(ProducerKey::default()),
            )
        };
        let registration = Registration::new_router(&shared, "a", RouterKey::default()).unwrap();

        assert!(register_producer().is_err());
        assert_eq!(shared.registrator.handler("a"), Some(router));
        assert_eq!(shared.registrator.dump().channel_request_handlers, ["a"]);
        assert!(shared
            .registrator
            .dump()
            .channel_notification_handlers
            .is_empty());

        drop(registration);
        assert_eq!(shared.registrator.handler("a"), None);

        let _registration = register_producer().unwrap();

        assert_eq!(
            shared.registrator.dump().channel_notification_handlers,
            ["a"]
        );
    }
}
