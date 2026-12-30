use crate::error::{ms_new_error, Result};
use crate::fbs::channel::ChannelMessageRegistratorDump;
use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::HashMap;

const MS_CLASS: &str = "Channel::ChannelMessageRegistrator";

/// Tells the entity that handles the messages sent to a given id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandlerId {
    Router(String),
    WebRtcServer(String),
}

/// Registry of the entities to which messages can be sent.
///
/// NOTE: Unlike the C++ one, it does not hold the handlers but the path to find them from the
/// Worker, which is their only owner.
#[derive(Default)]
pub(crate) struct ChannelMessageRegistrator {
    request_handlers: RefCell<HashMap<String, HandlerId>>,
}

impl ChannelMessageRegistrator {
    pub(crate) fn dump(&self) -> ChannelMessageRegistratorDump {
        ChannelMessageRegistratorDump {
            channel_request_handlers: self.request_handlers.borrow().keys().cloned().collect(),
            // No entity handling notifications has been ported yet.
            channel_notification_handlers: Vec::new(),
        }
    }

    pub(crate) fn register_request_handler(&self, id: &str, handler: HandlerId) -> Result<()> {
        match self.request_handlers.borrow_mut().entry(id.to_owned()) {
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

    pub(crate) fn unregister_handler(&self, id: &str) {
        self.request_handlers.borrow_mut().remove(id);
    }

    pub(crate) fn request_handler(&self, id: &str) -> Option<HandlerId> {
        self.request_handlers.borrow().get(id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicated_ids_are_rejected() {
        let registrator = ChannelMessageRegistrator::default();
        let router = HandlerId::Router("a".to_owned());
        let web_rtc_server = HandlerId::WebRtcServer("a".to_owned());

        registrator
            .register_request_handler("a", router.clone())
            .unwrap();
        registrator
            .register_request_handler("a", web_rtc_server.clone())
            .unwrap_err();
        assert_eq!(registrator.request_handler("a"), Some(router));
        assert_eq!(registrator.dump().channel_request_handlers, ["a"]);

        registrator.unregister_handler("a");
        assert_eq!(registrator.request_handler("a"), None);
        registrator
            .register_request_handler("a", web_rtc_server)
            .unwrap();
    }
}
