use super::{ResponseData, WorkerMessage};
use crate::fbs::channel as fbs;
use crate::logger::ms_error_std;
use planus::Builder;
use std::cell::{Cell, RefCell};

const MS_CLASS: &str = "Channel::ChannelSocket";

const MESSAGE_MAX_LEN: usize = 8_388_604;

type OnMessage = Box<dyn FnMut(WorkerMessage<'_>)>;

struct Inner {
    on_message: OnMessage,
    /// Reused by all messages.
    builder: Builder,
}

/// Writing side of the channel.
pub(crate) struct ChannelSocket {
    inner: RefCell<Inner>,
    closed: Cell<bool>,
}

impl ChannelSocket {
    /// `on_message` is called with each message.
    pub(crate) fn new(on_message: impl FnMut(WorkerMessage<'_>) + 'static) -> Self {
        Self {
            inner: RefCell::new(Inner {
                on_message: Box::new(on_message),
                builder: Builder::new(),
            }),
            closed: Cell::new(false),
        }
    }

    pub(crate) fn notify(&self, handler_id: String, body: fbs::ChannelNotificationBody) {
        self.send(fbs::ChannelSocketMessageBody::ChannelNotification(
            Box::new(fbs::ChannelNotification { handler_id, body }),
        ));
    }

    pub(crate) fn send_log(&self, log: String) {
        self.send(fbs::ChannelSocketMessageBody::ChannelSocketLog(Box::new(
            fbs::ChannelSocketLog { data: log },
        )));
    }

    pub(crate) fn send(&self, data: fbs::ChannelSocketMessageBody) {
        if self.closed.get() {
            return;
        }

        let Inner {
            on_message,
            builder,
        } = &mut *self.inner.borrow_mut();

        builder.clear();

        let message = builder.finish(fbs::ChannelSocketMessage { data }, None);

        if message.len() > MESSAGE_MAX_LEN {
            ms_error_std!("Send", "message too big");

            return;
        }

        on_message(WorkerMessage::Serialized(message));
    }

    pub(crate) fn respond(&self, id: u32, data: ResponseData) {
        if !self.closed.get() {
            (self.inner.borrow_mut().on_message)(WorkerMessage::Response { id, data });
        }
    }

    /// Nothing else is sent.
    pub(crate) fn close(&self) {
        self.closed.set(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use planus::ReadAsRoot;
    use std::rc::Rc;

    #[test]
    fn too_big_messages_are_dropped_and_nothing_is_sent_once_closed() {
        let logs = Rc::new(RefCell::new(Vec::new()));
        let channel = ChannelSocket::new({
            let logs = Rc::clone(&logs);

            move |message| {
                let WorkerMessage::Serialized(message) = message else {
                    panic!("unexpected response");
                };
                let message = fbs::ChannelSocketMessageRef::read_as_root(message).unwrap();
                let Ok(fbs::ChannelSocketMessageBodyRef::ChannelSocketLog(log)) = message.data()
                else {
                    panic!("not a log");
                };

                logs.borrow_mut().push(log.data().unwrap().to_owned());
            }
        });

        channel.send_log("x".repeat(MESSAGE_MAX_LEN));
        channel.send_log("next".to_owned());
        channel.close();
        channel.send_log("late".to_owned());

        assert_eq!(*logs.borrow(), ["next"]);
    }
}
