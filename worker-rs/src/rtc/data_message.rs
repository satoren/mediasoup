//! Messages sent from a DataProducer to its DataConsumers.

use crate::error::{ms_new_type_error, Result};
use crate::fbs::rtc::sctp::types as fbs;

const MS_CLASS: &str = "RTC::SCTP::Types";

const MAX_STREAM_ID: u16 = 65534;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DataMessage {
    pub(crate) ppid: u32,
    pub(crate) payload: Vec<u8>,
}

/// Selection of the DataConsumers that receive a message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct MessageFilter {
    pub(crate) subchannels: Vec<u16>,
    pub(crate) required_subchannel: Option<u16>,
    pub(crate) ignored_subchannel: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SctpStreamParameters {
    pub(crate) stream_id: u16,
    pub(crate) ordered: bool,
    pub(crate) max_packet_life_time: Option<u16>,
    pub(crate) max_retransmits: Option<u16>,
}

impl SctpStreamParameters {
    pub(crate) fn from_fbs(data: fbs::SctpStreamParametersRef<'_>) -> Result<Self> {
        const FUNC: &str = "SctpStreamParameters";

        let stream_id = data.stream_id()?;
        let ordered = data.ordered()?;
        let max_packet_life_time = data.max_packet_life_time()?;
        let max_retransmits = data.max_retransmits()?;
        let partially_reliable = max_packet_life_time.is_some() || max_retransmits.is_some();

        if stream_id > MAX_STREAM_ID {
            return Err(ms_new_type_error!(
                FUNC,
                "streamId must not be greater than {MAX_STREAM_ID}"
            ));
        }

        if max_packet_life_time.is_some() && max_retransmits.is_some() {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot provide both maxPacketLifeTime and maxRetransmits"
            ));
        }

        if ordered == Some(true) && partially_reliable {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot be ordered with maxPacketLifeTime or maxRetransmits"
            ));
        }

        Ok(Self {
            stream_id,
            ordered: ordered.unwrap_or(!partially_reliable),
            max_packet_life_time,
            max_retransmits,
        })
    }

    pub(crate) fn to_fbs(self) -> fbs::SctpStreamParameters {
        fbs::SctpStreamParameters {
            stream_id: self.stream_id,
            ordered: Some(self.ordered),
            max_packet_life_time: self.max_packet_life_time,
            max_retransmits: self.max_retransmits,
        }
    }
}
