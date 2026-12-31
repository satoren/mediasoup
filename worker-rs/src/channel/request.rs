use super::methods::method_name;
use super::{ChannelSocket, Response, ResponseData};
use crate::error::{Error, ErrorKind};
use crate::fbs::channel as fbs;
use std::cell::Cell;

/// Request received through the channel, which must be replied exactly once. Its body goes apart, so
/// that whoever handles the request can take it.
pub(crate) struct ChannelRequest<'a> {
    channel: &'a ChannelSocket,
    id: u32,
    /// Name of the request, for logs.
    pub(crate) method: &'static str,
    replied: Cell<bool>,
}

impl<'a> ChannelRequest<'a> {
    pub(crate) fn new(channel: &'a ChannelSocket, id: u32, body: &fbs::ChannelRequestBody) -> Self {
        Self {
            channel,
            id,
            method: method_name(body),
            replied: Cell::new(false),
        }
    }

    pub(crate) fn accept(&self) {
        self.reply(Ok(Response::Empty));
    }

    pub(crate) fn accept_with(&self, body: fbs::ChannelRequestResponseBody) {
        self.reply(Ok(Response::Body(body)));
    }

    pub(crate) fn accept_with_data(&self, data: ResponseData) {
        self.reply(Ok(Response::Data(data)));
    }

    pub(crate) fn reject(&self, error: &Error) {
        self.reply(Err(fbs::ChannelRequestError {
            type_: match error.kind() {
                ErrorKind::Generic => fbs::ChannelRequestErrorType::GenericError,
                ErrorKind::Type => fbs::ChannelRequestErrorType::TypeError,
                ErrorKind::NotFound => fbs::ChannelRequestErrorType::NotFoundError,
            },
            reason: error.to_string(),
        }));
    }

    fn reply(&self, result: Result<Response, fbs::ChannelRequestError>) {
        assert!(!self.replied.replace(true), "request already replied");
        self.channel.respond(self.id, result);
    }
}
