use crate::fbs::channel::{
    ChannelNotification, ChannelRequest, ChannelRequestError, ChannelRequestResponseBody,
};
use crate::types::{
    ConsumerDump, DataConsumerDump, DataProducerDump, DirectTransportDump, PipeTransportDump,
    PlainTransportDump, ProducerDump, RouterDump, Stats, WebRtcServerDump, WebRtcTransportDump,
    WorkerDump,
};
use serde::Serialize;

/// What the owner of a Worker sends to it.
///
/// NOTE: These are the types generated from the schemas, but they are never serialized unless the
/// owner needs it, see [`flatbuffers`](crate::flatbuffers).
#[derive(Debug, Clone, PartialEq)]
pub enum InputMessage {
    /// It gets a [`WorkerMessage::Response`] with the same id.
    Request(ChannelRequest),
    Notification(ChannelNotification),
}

/// What a Worker sends to its owner.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkerMessage {
    Response {
        /// That of the request.
        id: u32,
        result: Result<Response, ChannelRequestError>,
    },
    Notification(ChannelNotification),
    /// Its first character tells the level.
    Log(String),
}

/// Successful response to a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    Empty,
    Body(ChannelRequestResponseBody),
    Data(ResponseData),
}

/// Response that does not come from the schemas. It is given as JSON to the owners that need it
/// serialized.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ResponseData {
    Stats(Vec<Stats>),
    WorkerDump(Box<WorkerDump>),
    WebRtcServerDump(Box<WebRtcServerDump>),
    RouterDump(Box<RouterDump>),
    WebRtcTransportDump(Box<WebRtcTransportDump>),
    PlainTransportDump(Box<PlainTransportDump>),
    PipeTransportDump(Box<PipeTransportDump>),
    DirectTransportDump(Box<DirectTransportDump>),
    ProducerDump(Box<ProducerDump>),
    ConsumerDump(Box<ConsumerDump>),
    DataProducerDump(Box<DataProducerDump>),
    DataConsumerDump(Box<DataConsumerDump>),
}
