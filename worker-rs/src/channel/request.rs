use super::methods::method_name;
use super::ChannelSocket;
use crate::error::{Error, ErrorKind, Result};
use crate::fbs::channel as fbs;
use std::cell::{Cell, RefCell};

/// What a request was replied with.
pub(crate) type Reply = Result<Option<fbs::ChannelRequestResponseBody>>;

/// Request received through the channel, which must be replied exactly once.
pub(crate) struct ChannelRequest<'a> {
    channel: &'a ChannelSocket,
    /// Where the reply is left instead of being sent, if any.
    captured: Option<&'a RefCell<Option<Reply>>>,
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
            captured: None,
            id: request.id()?,
            method: method_name(&body),
            body,
            handler_id: request.handler_id()?,
            replied: Cell::new(false),
        })
    }

    /// The reply is left there instead of being sent.
    pub(crate) fn capture_reply(&mut self, captured: &'a RefCell<Option<Reply>>) {
        self.captured = Some(captured);
    }

    pub(crate) fn accept(&self) {
        self.reply(Ok(None));
    }

    pub(crate) fn accept_with(&self, body: fbs::ChannelRequestResponseBody) {
        self.reply(Ok(Some(body)));
    }

    pub(crate) fn reject(&self, error: &Error) {
        self.reply(Err(error.clone()));
    }

    pub(crate) fn reply(&self, reply: Reply) {
        assert!(!self.replied.replace(true), "request already replied");

        if let Some(captured) = self.captured {
            *captured.borrow_mut() = Some(reply);

            return;
        }

        let (body, error) = match reply {
            Ok(body) => (body, None),
            Err(error) => (
                None,
                Some(Box::new(fbs::ChannelRequestError {
                    type_: match error.kind() {
                        ErrorKind::Generic => fbs::ChannelRequestErrorType::GenericError,
                        ErrorKind::Type => fbs::ChannelRequestErrorType::TypeError,
                        ErrorKind::NotFound => fbs::ChannelRequestErrorType::NotFoundError,
                    },
                    reason: error.to_string(),
                })),
            ),
        };

        self.channel
            .send(fbs::ChannelSocketMessageBody::ChannelRequestResponse(
                Box::new(fbs::ChannelRequestResponse {
                    id: self.id,
                    body,
                    error,
                }),
            ));
    }
}
