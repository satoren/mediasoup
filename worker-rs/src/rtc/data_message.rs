//! Messages sent from a DataProducer to its DataConsumers.

/// Selection of the DataConsumers that receive a message.
pub(crate) use crate::rtc::subchannels_codec::Subchannels as MessageFilter;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DataMessage {
    pub(crate) ppid: u32,
    pub(crate) payload: Vec<u8>,
}
