use crate::error::{ms_new_error, Result};
use crate::fbs::channel::ChannelMessageRegistratorDump;
use crate::rtc::keys::{
    ConsumerKey, DataConsumerKey, DataProducerKey, ProducerKey, RouterKey, RtpObserverKey,
    TransportKey, WebRtcServerKey,
};
use crate::shared::Shared;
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
// NOTE: Remove it once all are used.
#[allow(dead_code)]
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
    pub(crate) fn dump(&self) -> ChannelMessageRegistratorDump {
        let handlers = self.handlers.borrow();

        ChannelMessageRegistratorDump {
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
            Entry::Occupied(_) => Err(ms_new_error!(
                "RegisterHandler",
                "Channel request handler with ID {id} already exists"
            )),
        }
    }

    pub(crate) fn handler(&self, id: &str) -> Option<HandlerId> {
        self.handlers.borrow().get(id).copied()
    }
}

/// Registration of an entity, which lasts until it is dropped.
pub(crate) struct Registration {
    id: String,
    shared: Rc<Shared>,
}

impl Registration {
    pub(crate) fn new(shared: &Rc<Shared>, id: &str, handler: HandlerId) -> Result<Self> {
        shared.registrator.register(id, handler)?;

        Ok(Self {
            id: id.to_owned(),
            shared: Rc::clone(shared),
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.shared
            .registrator
            .handlers
            .borrow_mut()
            .remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicated_ids_are_rejected() {
        let shared = Rc::new(Shared::new_for_tests());
        let router = HandlerId::Router(RouterKey::default());
        let producer = HandlerId::RouterEntity(
            RouterKey::default(),
            RouterEntity::Producer(ProducerKey::default()),
        );
        let registration = Registration::new(&shared, "a", router).unwrap();

        assert!(Registration::new(&shared, "a", producer).is_err());
        assert_eq!(shared.registrator.handler("a"), Some(router));
        assert_eq!(shared.registrator.dump().channel_request_handlers, ["a"]);
        assert!(shared
            .registrator
            .dump()
            .channel_notification_handlers
            .is_empty());

        drop(registration);
        assert_eq!(shared.registrator.handler("a"), None);

        let _registration = Registration::new(&shared, "a", producer).unwrap();

        assert_eq!(
            shared.registrator.dump().channel_notification_handlers,
            ["a"]
        );
    }
}
