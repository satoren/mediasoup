use mediasoup_types::{
    ConsumerDump, DataConsumerDump, DataProducerDump, DirectTransportDump, PipeTransportDump,
    PlainTransportDump, ProducerDump, RouterDump, Stats, WebRtcServerDump, WebRtcTransportDump,
    WorkerDump,
};
use serde::Serialize;

/// What a Worker sends to its owner.
#[derive(Debug)]
pub enum WorkerMessage<'a> {
    /// Notification, log or response to a request, serialized as a
    /// [`ChannelSocketMessage`](crate::fbs::channel::ChannelSocketMessage).
    Serialized(&'a [u8]),
    /// Successful response to the request with the given id, for those that get a [`ResponseData`].
    Response { id: u32, data: ResponseData },
}

/// Response given to the owner as is rather than serialized.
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
