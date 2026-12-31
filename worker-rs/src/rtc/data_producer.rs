use crate::channel::Registration;
use crate::error::{ms_new_type_error, Result};
use crate::fbs::rtc as fbs;
use crate::fbs::rtc::data_producer_types::Type;
use crate::fbs::rtc::sctp::types::SctpState;
use crate::rtc::data_message::{DataMessage, MessageFilter};
use crate::rtc::keys::{DataConsumerKey, TransportKey};
use crate::rtc::sctp::SctpStreamParameters;
use crate::rtc::stats::Stats;

const MS_CLASS: &str = "RTC::DataProducer";

pub(crate) struct DataProducer {
    pub(crate) transport: TransportKey,
    pub(crate) consumers: Vec<DataConsumerKey>,
    /// Transports of the links with the threads that have a copy of it.
    pub(crate) links: Vec<TransportKey>,
    /// `None` if its type is direct.
    pub(crate) stream_parameters: Option<SctpStreamParameters>,
    pub(crate) paused: bool,
    registration: Registration,
    label: String,
    protocol: String,
    max_message_size: usize,
    messages_received: u64,
    bytes_received: u64,
}

impl DataProducer {
    pub(crate) fn new(
        registration: Registration,
        transport: TransportKey,
        data: fbs::TransportProduceDataRequestRef<'_>,
        max_message_size: usize,
    ) -> Result<Self> {
        let stream_parameters = match data.type_()? {
            Type::Sctp => {
                let parameters = data.sctp_stream_parameters()?.ok_or_else(|| {
                    ms_new_type_error!("DataProducer", "missing sctpStreamParameters")
                })?;

                Some(SctpStreamParameters::from_fbs(parameters)?)
            }
            Type::Direct => None,
        };

        Ok(Self {
            transport,
            consumers: Vec::new(),
            links: Vec::new(),
            stream_parameters,
            paused: data.paused()?,
            registration,
            label: data.label()?.unwrap_or_default().to_owned(),
            protocol: data.protocol()?.unwrap_or_default().to_owned(),
            max_message_size,
            messages_received: 0,
            bytes_received: 0,
        })
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    /// Request that creates a copy of it in other thread.
    pub(crate) fn copy_request(&self) -> fbs::TransportProduceDataRequest {
        fbs::TransportProduceDataRequest {
            data_producer_id: self.id().to_owned(),
            type_: Type::Direct,
            sctp_stream_parameters: None,
            label: Some(self.label.clone()),
            protocol: Some(self.protocol.clone()),
            paused: self.paused,
        }
    }

    pub(crate) fn dump(&self) -> fbs::DataProducerDump {
        fbs::DataProducerDump {
            id: self.id().to_owned(),
            type_: match self.stream_parameters {
                Some(_) => Type::Sctp,
                None => Type::Direct,
            },
            sctp_stream_parameters: self
                .stream_parameters
                .map(|parameters| Box::new(parameters.to_fbs())),
            label: self.label.clone(),
            protocol: self.protocol.clone(),
            paused: self.paused,
        }
    }

    pub(crate) fn stats(&self, timestamp: i64, sctp_state: Option<SctpState>) -> Stats {
        Stats::DataProducerStats(Box::new(fbs::DataProducerStats {
            id: format!("data-producer-{}", self.id()),
            timestamp,
            label: self.label.clone(),
            protocol: self.protocol.clone(),
            sctp_stream_id: self
                .stream_parameters
                .map(|parameters| parameters.stream_id),
            sctp_state: sctp_state.filter(|_| self.stream_parameters.is_some()),
            messages_received: self.messages_received,
            bytes_received: self.bytes_received,
        }))
    }

    /// Takes the message that the other side of the channel wants to send.
    pub(crate) fn message_to_send(
        &self,
        data: fbs::DataProducerSendNotificationRef<'_>,
    ) -> Result<(DataMessage, MessageFilter)> {
        const FUNC: &str = "HandleNotification";
        const MAX_SUBCHANNELS: usize = 0xFFFF;

        let payload = data.data()?;

        if payload.len() > self.max_message_size {
            return Err(ms_new_type_error!(
                FUNC,
                "given message exceeds maxMessageSize value [maxMessageSize:{}, len:{}]",
                self.max_message_size,
                payload.len()
            ));
        }

        let subchannels: Vec<_> = data
            .subchannels()?
            .map(|subchannels| subchannels.iter().collect())
            .unwrap_or_default();

        if subchannels.len() > MAX_SUBCHANNELS {
            return Err(ms_new_type_error!(
                FUNC,
                "too many subchannels [count:{}]",
                subchannels.len()
            ));
        }

        Ok((
            DataMessage {
                ppid: data.ppid()?,
                payload: payload.to_vec(),
            },
            MessageFilter {
                subchannels,
                required_subchannel: data.required_subchannel()?,
                ignored_subchannel: data.ignored_subchannel()?,
            },
        ))
    }

    /// Returns whether the message must be sent to the DataConsumers.
    pub(crate) fn receive_message(&mut self, message: &DataMessage) -> bool {
        self.messages_received += 1;
        self.bytes_received += message.payload.len() as u64;

        !self.paused
    }
}
