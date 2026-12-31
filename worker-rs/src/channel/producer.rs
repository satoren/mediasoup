use crate::protocol::{WorkerMessage, WorkerNotification};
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

    pub(crate) fn notify(&self, handler_id: String, body: WorkerNotification) {
        self.send(WorkerMessage::Notification { handler_id, body });
    }

    pub(crate) fn send(&self, message: WorkerMessage) {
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
        let log = |text: &str| WorkerMessage::Log(text.to_owned());

        channel.send(log("sent"));
        channel.close();
        channel.send(log("late"));

        assert_eq!(*messages.borrow(), [log("sent")]);
    }
}
