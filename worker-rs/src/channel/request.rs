use super::methods::method_name;
use super::{ChannelSocket, ResponseData};
use crate::error::{Error, ErrorKind};
use crate::fbs::channel as fbs;
use std::cell::Cell;

/// Request received through the channel, which must be replied exactly once.
pub(crate) struct ChannelRequest<'a> {
    channel: &'a ChannelSocket,
    id: u32,
    pub(crate) body: fbs::ChannelRequestBodyRef<'a>,
    /// Name of the request, for logs.
    pub(crate) method: &'static str,
    pub(crate) handler_id: &'a str,
    replied: Cell<bool>,
}

impl<'a> ChannelRequest<'a> {
    pub(crate) fn new(
        channel: &'a ChannelSocket,
        request: fbs::ChannelRequestRef<'a>,
    ) -> planus::Result<Self> {
        let body = request.body()?;

        Ok(Self {
            channel,
            id: request.id()?,
            method: method_name(&body),
            body,
            handler_id: request.handler_id()?,
            replied: Cell::new(false),
        })
    }

    pub(crate) fn accept(&self) {
        self.reply(None, None);
    }

    pub(crate) fn accept_with(&self, body: fbs::ChannelRequestResponseBody) {
        self.reply(Some(body), None);
    }

    pub(crate) fn accept_with_data(&self, data: ResponseData) {
        self.set_replied();
        self.channel.respond(self.id, data);
    }

    pub(crate) fn reject(&self, error: &Error) {
        self.reply(
            None,
            Some(Box::new(fbs::ChannelRequestError {
                type_: match error.kind() {
                    ErrorKind::Generic => fbs::ChannelRequestErrorType::GenericError,
                    ErrorKind::Type => fbs::ChannelRequestErrorType::TypeError,
                    ErrorKind::NotFound => fbs::ChannelRequestErrorType::NotFoundError,
                },
                reason: error.to_string(),
            })),
        );
    }

    fn reply(
        &self,
        body: Option<fbs::ChannelRequestResponseBody>,
        error: Option<Box<fbs::ChannelRequestError>>,
    ) {
        self.set_replied();
        self.channel
            .send(fbs::ChannelSocketMessageBody::ChannelRequestResponse(
                Box::new(fbs::ChannelRequestResponse {
                    id: self.id,
                    body,
                    error,
                }),
            ));
    }

    fn set_replied(&self) {
        assert!(!self.replied.replace(true), "request already replied");
    }
}
