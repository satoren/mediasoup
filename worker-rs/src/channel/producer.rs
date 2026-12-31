use super::{Response, WorkerMessage};
use crate::fbs::channel as fbs;
use std::cell::{Cell, RefCell};

type OnMessage = Box<dyn FnMut(WorkerMessage)>;

/// Writing side of the channel.
pub(crate) struct ChannelSocket {
    on_message: RefCell<OnMessage>,
    closed: Cell<bool>,
}

impl ChannelSocket {
    /// `on_message` is called with each message.
    pub(crate) fn new(on_message: impl FnMut(WorkerMessage) + 'static) -> Self {
        Self {
            on_message: RefCell::new(Box::new(on_message)),
            closed: Cell::new(false),
        }
    }

    pub(crate) fn notify(&self, handler_id: String, body: fbs::ChannelNotificationBody) {
        self.send(WorkerMessage::Notification(fbs::ChannelNotification {
            handler_id,
            body,
        }));
    }

    pub(crate) fn send_log(&self, log: String) {
        self.send(WorkerMessage::Log(log));
    }

    pub(crate) fn respond(&self, id: u32, result: Result<Response, fbs::ChannelRequestError>) {
        self.send(WorkerMessage::Response { id, result });
    }

    fn send(&self, message: WorkerMessage) {
        if !self.closed.get() {
            (self.on_message.borrow_mut())(message);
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
    use std::rc::Rc;

    #[test]
    fn nothing_is_sent_once_closed() {
        let messages = Rc::new(RefCell::new(Vec::new()));
        let channel = ChannelSocket::new({
            let messages = Rc::clone(&messages);

            move |message| messages.borrow_mut().push(message)
        });

        channel.send_log("log".to_owned());
        channel.close();
        channel.send_log("late".to_owned());

        assert_eq!(*messages.borrow(), [WorkerMessage::Log("log".to_owned())]);
    }
}
