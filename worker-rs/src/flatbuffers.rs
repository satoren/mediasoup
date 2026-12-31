//! Messages of the channel serialized as FlatBuffers, for the owners that are not written in Rust.

use crate::channel::{InputMessage, Response, ResponseData, WorkerMessage};
use crate::fbs::channel as fbs;
use planus::{Builder, ReadAsRoot};

/// Parses a [`ChannelSocketMessage`](fbs::ChannelSocketMessage) for a Worker.
///
/// # Errors
/// If it is wrong it returns what the owner must be told instead of giving it to the Worker: the
/// response, if it is known to be a request, or a log.
pub fn parse(message: &[u8]) -> Result<InputMessage, WorkerMessage> {
    match fbs::ChannelSocketMessageRef::read_as_root(message).and_then(|message| message.data()) {
        Ok(fbs::ChannelSocketMessageBodyRef::ChannelRequest(request)) => request
            .try_into()
            .map(InputMessage::Request)
            .map_err(|error: planus::Error| match request.id() {
                Ok(id) => WorkerMessage::Response {
                    id,
                    result: Err(fbs::ChannelRequestError {
                        type_: fbs::ChannelRequestErrorType::GenericError,
                        reason: format!("invalid message received through the channel: {error}"),
                    }),
                },
                Err(_) => discarded(&error.to_string()),
            }),
        Ok(fbs::ChannelSocketMessageBodyRef::ChannelNotification(notification)) => notification
            .try_into()
            .map(InputMessage::Notification)
            .map_err(|error: planus::Error| discarded(&error.to_string())),
        Ok(_) => Err(discarded("neither a request nor a notification")),
        Err(error) => Err(discarded(&error.to_string())),
    }
}

fn discarded(error: &str) -> WorkerMessage {
    WorkerMessage::Log(format!(
        "Eflatbuffers::parse() | discarding wrong message: {error}"
    ))
}

/// What the owner must be given.
#[derive(Debug, PartialEq)]
pub enum Serialized<'a> {
    /// A [`ChannelSocketMessage`](fbs::ChannelSocketMessage).
    Message(&'a [u8]),
    /// Successful response to the request with the given id, which is not in the schemas.
    Data { id: u32, data: ResponseData },
}

/// Serializes the messages of a Worker.
#[derive(Default)]
pub struct Serializer {
    /// Reused by all messages.
    builder: Builder,
}

impl Serializer {
    pub fn serialize(&mut self, message: WorkerMessage) -> Serialized<'_> {
        let data =
            match message {
                WorkerMessage::Response { id, result } => {
                    let (body, error) = match result {
                        Ok(Response::Data(data)) => return Serialized::Data { id, data },
                        Ok(Response::Body(body)) => (Some(body), None),
                        Ok(Response::Empty) => (None, None),
                        Err(error) => (None, Some(Box::new(error))),
                    };

                    fbs::ChannelSocketMessageBody::ChannelRequestResponse(Box::new(
                        fbs::ChannelRequestResponse { id, body, error },
                    ))
                }
                WorkerMessage::Notification(notification) => {
                    fbs::ChannelSocketMessageBody::ChannelNotification(Box::new(notification))
                }
                WorkerMessage::Log(data) => fbs::ChannelSocketMessageBody::ChannelSocketLog(
                    Box::new(fbs::ChannelSocketLog { data }),
                ),
            };

        self.builder.clear();

        Serialized::Message(
            self.builder
                .finish(fbs::ChannelSocketMessage { data }, None),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serialize(data: fbs::ChannelSocketMessageBody) -> Vec<u8> {
        Builder::new()
            .finish(fbs::ChannelSocketMessage { data }, None)
            .to_vec()
    }

    fn request() -> fbs::ChannelRequest {
        fbs::ChannelRequest {
            id: 7,
            handler_id: "router".to_owned(),
            body: fbs::ChannelRequestBody::RouterDump(Box::default()),
        }
    }

    fn notification() -> fbs::ChannelNotification {
        fbs::ChannelNotification {
            handler_id: "producer".to_owned(),
            body: fbs::ChannelNotificationBody::ProducerSend(Box::new(
                crate::fbs::rtc::ProducerSendNotification {
                    data: vec![1, 2, 3],
                },
            )),
        }
    }

    #[test]
    fn requests_and_notifications_are_parsed() {
        assert_eq!(
            parse(&serialize(fbs::ChannelSocketMessageBody::ChannelRequest(
                Box::new(request())
            ))),
            Ok(InputMessage::Request(request()))
        );
        assert_eq!(
            parse(&serialize(
                fbs::ChannelSocketMessageBody::ChannelNotification(Box::new(notification()))
            )),
            Ok(InputMessage::Notification(notification()))
        );
    }

    #[test]
    fn wrong_messages_are_logged() {
        let log = serialize(fbs::ChannelSocketMessageBody::ChannelSocketLog(Box::new(
            fbs::ChannelSocketLog {
                data: "log".to_owned(),
            },
        )));

        for message in [&[][..], &[1; 64], &log] {
            assert!(
                matches!(parse(message), Err(WorkerMessage::Log(log)) if log.starts_with('E')),
                "{message:?}"
            );
        }
    }

    #[test]
    fn wrong_requests_are_replied() {
        let mut message = serialize(fbs::ChannelSocketMessageBody::ChannelRequest(Box::new(
            request(),
        )));
        let handler_id = message
            .windows(6)
            .position(|bytes| bytes == b"router")
            .unwrap();

        // It is not UTF-8.
        message[handler_id] = 0xFF;

        assert!(matches!(
            parse(&message),
            Err(WorkerMessage::Response { id: 7, result: Err(error) })
                if error.reason.contains("invalid message")
        ));
    }

    #[test]
    fn everything_but_data_is_serialized() {
        let error = fbs::ChannelRequestError {
            type_: fbs::ChannelRequestErrorType::NotFoundError,
            reason: "not found".to_owned(),
        };
        let body = fbs::ChannelRequestResponseBody::TransportProduceResponse(Box::default());
        let response = |body, error| {
            fbs::ChannelSocketMessageBody::ChannelRequestResponse(Box::new(
                fbs::ChannelRequestResponse { id: 7, body, error },
            ))
        };
        let mut serializer = Serializer::default();

        for (message, expected) in [
            (
                WorkerMessage::Response {
                    id: 7,
                    result: Ok(Response::Empty),
                },
                response(None, None),
            ),
            (
                WorkerMessage::Response {
                    id: 7,
                    result: Ok(Response::Body(body.clone())),
                },
                response(Some(body), None),
            ),
            (
                WorkerMessage::Response {
                    id: 7,
                    result: Err(error.clone()),
                },
                response(None, Some(Box::new(error))),
            ),
            (
                WorkerMessage::Notification(notification()),
                fbs::ChannelSocketMessageBody::ChannelNotification(Box::new(notification())),
            ),
            (
                WorkerMessage::Log("log".to_owned()),
                fbs::ChannelSocketMessageBody::ChannelSocketLog(Box::new(fbs::ChannelSocketLog {
                    data: "log".to_owned(),
                })),
            ),
        ] {
            assert_eq!(
                serializer.serialize(message),
                Serialized::Message(&serialize(expected))
            );
        }

        assert_eq!(
            serializer.serialize(WorkerMessage::Response {
                id: 7,
                result: Ok(Response::Data(ResponseData::Stats(Vec::new()))),
            }),
            Serialized::Data {
                id: 7,
                data: ResponseData::Stats(Vec::new())
            }
        );
    }
}
