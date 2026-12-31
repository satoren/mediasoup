use super::ChannelSocket;
use crate::protocol::{Error, ResponseData, WorkerMessage};
use std::cell::Cell;

/// Request received through the channel, which must be replied exactly once. Its body goes apart.
pub(crate) struct ChannelRequest<'a> {
    channel: &'a ChannelSocket,
    id: u32,
    /// Name of the request, for error messages.
    pub(crate) method: &'static str,
    pub(crate) handler_id: &'a str,
    replied: Cell<bool>,
}

impl<'a> ChannelRequest<'a> {
    pub(crate) fn new(
        channel: &'a ChannelSocket,
        id: u32,
        method: &'static str,
        handler_id: &'a str,
    ) -> Self {
        Self {
            channel,
            id,
            method,
            handler_id,
            replied: Cell::new(false),
        }
    }

    pub(crate) fn accept(&self) {
        self.accept_with(ResponseData::Empty);
    }

    pub(crate) fn accept_with(&self, data: ResponseData) {
        self.reply(Ok(data));
    }

    pub(crate) fn reject(&self, error: Error) {
        self.reply(Err(error));
    }

    fn reply(&self, result: Result<ResponseData, Error>) {
        assert!(!self.replied.replace(true), "request already replied");
        self.channel.send(WorkerMessage::Response {
            id: self.id,
            result,
        });
    }
}
