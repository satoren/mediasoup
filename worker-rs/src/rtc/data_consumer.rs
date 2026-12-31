use crate::channel::Registration;
use crate::error::{ms_new_type_error, Result};
use crate::fbs::channel::ChannelNotificationBody;
use crate::fbs::rtc as fbs;
use crate::fbs::rtc::data_consumer_types::Type;
use crate::fbs::rtc::sctp::types::SctpState;
use crate::logger::ms_warn_tag;
use crate::rtc::data_message::{DataMessage, MessageFilter};
use crate::rtc::keys::{DataProducerKey, TransportKey};
use crate::rtc::sctp::SctpStreamParameters;
use crate::rtc::stats::Stats;
use crate::shared::Shared;
use mediasoup_types::{DataConsumerDump, DataConsumerStats, DataConsumerType};
use std::collections::BTreeSet;
use std::mem;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::DataConsumer";

pub(crate) struct DataConsumer {
    pub(crate) transport: TransportKey,
    pub(crate) producer: DataProducerKey,
    /// `None` if its type is direct.
    pub(crate) stream_parameters: Option<SctpStreamParameters>,
    pub(crate) paused: bool,
    pub(crate) subchannels: BTreeSet<u16>,
    registration: Registration,
    shared: Rc<Shared>,
    producer_id: String,
    label: String,
    protocol: String,
    /// Whether it belongs to a PipeTransport.
    pipe: bool,
    max_message_size: usize,
    producer_paused: bool,
    sctp_closed: bool,
    waiting_for_buffered_amount_low: bool,
    messages_sent: u64,
    bytes_sent: u64,
}

/// What DataConsumers need to know from the SCTP association to report about themselves.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SctpStreamInfo {
    pub(crate) state: Option<SctpState>,
    pub(crate) buffered_amount: u32,
    pub(crate) buffered_amount_low_threshold: u32,
}

impl DataConsumer {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        shared: &Rc<Shared>,
        registration: Registration,
        transport: TransportKey,
        producer: DataProducerKey,
        producer_paused: bool,
        data: fbs::TransportConsumeDataRequestRef<'_>,
        max_message_size: usize,
        pipe: bool,
    ) -> Result<Self> {
        let stream_parameters = match data.type_()? {
            Type::Sctp => {
                let parameters = data.sctp_stream_parameters()?.ok_or_else(|| {
                    ms_new_type_error!("DataConsumer", "missing sctpStreamParameters")
                })?;

                Some(SctpStreamParameters::from_fbs(parameters)?)
            }
            Type::Direct => None,
        };

        Ok(Self {
            transport,
            producer,
            stream_parameters,
            paused: data.paused()?,
            subchannels: data
                .subchannels()?
                .map(|subchannels| subchannels.iter().collect())
                .unwrap_or_default(),
            registration,
            shared: Rc::clone(shared),
            producer_id: data.data_producer_id()?.to_owned(),
            label: data.label()?.unwrap_or_default().to_owned(),
            protocol: data.protocol()?.unwrap_or_default().to_owned(),
            pipe,
            max_message_size,
            producer_paused,
            sctp_closed: false,
            waiting_for_buffered_amount_low: false,
            messages_sent: 0,
            bytes_sent: 0,
        })
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn stream_id(&self) -> Option<u16> {
        self.stream_parameters
            .map(|parameters| parameters.stream_id)
    }

    /// Fails if it is not of type SCTP.
    pub(crate) fn assert_sctp(&self) -> Result<()> {
        if self.stream_parameters.is_none() {
            return Err(ms_new_type_error!(
                "HandleRequest",
                "invalid DataConsumer type"
            ));
        }

        Ok(())
    }

    pub(crate) fn assert_message_size(&self, len: usize) -> Result<()> {
        if len > self.max_message_size {
            return Err(ms_new_type_error!(
                "HandleRequest",
                "given message exceeds maxMessageSize value [maxMessageSize:{}, len:{len}]",
                self.max_message_size
            ));
        }

        Ok(())
    }

    pub(crate) fn dump(&self, stream: SctpStreamInfo) -> DataConsumerDump {
        DataConsumerDump {
            id: self.id().to_owned(),
            data_producer_id: self.producer_id.clone(),
            r#type: match self.stream_parameters {
                Some(_) => DataConsumerType::Sctp,
                None => DataConsumerType::Direct,
            },
            sctp_stream_parameters: self.stream_parameters.map(SctpStreamParameters::dump),
            label: self.label.clone(),
            protocol: self.protocol.clone(),
            buffered_amount: stream.buffered_amount,
            buffered_amount_low_threshold: stream.buffered_amount_low_threshold,
            paused: self.paused,
            data_producer_paused: self.producer_paused,
            subchannels: self.subchannels_list(),
        }
    }

    pub(crate) fn subchannels_list(&self) -> Vec<u16> {
        self.subchannels.iter().copied().collect()
    }

    pub(crate) fn stats(&self, timestamp: i64, stream: SctpStreamInfo) -> Stats {
        Stats::DataConsumer(DataConsumerStats {
            id: format!("data-consumer-{}", self.id()),
            timestamp,
            label: self.label.clone(),
            protocol: self.protocol.clone(),
            sctp_stream_id: self.stream_id(),
            sctp_state: self.stream_parameters.and(stream.state).map(Into::into),
            messages_sent: self.messages_sent,
            bytes_sent: self.bytes_sent,
            buffered_amount: stream.buffered_amount,
        })
    }

    fn is_active(&self) -> bool {
        !self.paused && !self.producer_paused && !self.sctp_closed
    }

    /// Whether it must receive a message sent to the given subchannels.
    pub(crate) fn matches(&self, filter: &MessageFilter) -> bool {
        // If it is piped without subchannels, the other side will do it.
        if self.pipe && self.subchannels.is_empty() {
            return true;
        }

        if filter
            .required_subchannel
            .is_some_and(|subchannel| !self.subchannels.contains(&subchannel))
        {
            return false;
        }

        // NOTE: Not checked if it is piped on purpose. Otherwise a message generated by a peer and
        // forwarded to all peers in another host would not reach them.
        if !self.pipe
            && filter
                .ignored_subchannel
                .is_some_and(|subchannel| self.subchannels.contains(&subchannel))
        {
            return false;
        }

        filter.subchannels.is_empty()
            || filter
                .subchannels
                .iter()
                .any(|subchannel| self.subchannels.contains(subchannel))
    }

    /// Whether [`Self::prepare_message()`] would do something with it, to avoid useless clones.
    pub(crate) fn wants(&self, filter: &MessageFilter) -> bool {
        self.is_active() && self.matches(filter)
    }

    /// Returns the message to be sent or `None` if it is discarded. Once sent,
    /// [`Self::message_sent()`] must be called.
    pub(crate) fn prepare_message(
        &self,
        mut message: DataMessage,
        filter: &MessageFilter,
    ) -> Option<DataMessage> {
        if !self.is_active() {
            return None;
        }

        let len = message.payload.len();

        if len > self.max_message_size {
            ms_warn_tag!(
                Message,
                "SendMessage",
                "message exceeds maxMessageSize value [maxMessageSize:{}, len:{len}]",
                self.max_message_size
            );

            return None;
        }

        // The PipeTransport at the other side will apply the subchannels to its own DataConsumers.
        if self.pipe {
            let mut filter = filter.clone();

            // Without those that this one does not carry. Otherwise the message would be delivered to
            // whoever is subscribed to them.
            if !self.subchannels.is_empty() {
                filter
                    .subchannels
                    .retain(|subchannel| self.subchannels.contains(subchannel));
            }

            filter.encode(&mut message.payload);
        }

        Some(message)
    }

    /// `len` is the length of the payload given to [`Self::prepare_message()`].
    pub(crate) fn message_sent(&mut self, len: usize) {
        self.messages_sent += 1;
        self.bytes_sent += len as u64;
    }

    pub(crate) fn set_producer_paused(&mut self, paused: bool) {
        if mem::replace(&mut self.producer_paused, paused) == paused {
            return;
        }

        self.notify(if paused {
            ChannelNotificationBody::DataConsumerDataProducerPause(Box::new(
                fbs::DataConsumerDataProducerPauseNotification {},
            ))
        } else {
            ChannelNotificationBody::DataConsumerDataProducerResume(Box::new(
                fbs::DataConsumerDataProducerResumeNotification {},
            ))
        });
    }

    /// It must be closed after calling this.
    pub(crate) fn producer_closed(&self) {
        self.notify(ChannelNotificationBody::DataConsumerDataProducerClose(
            Box::new(fbs::DataConsumerDataProducerCloseNotification {}),
        ));
    }

    pub(crate) fn sctp_association_closed(&mut self) {
        self.sctp_closed = true;
    }

    pub(crate) fn is_waiting_for_buffered_amount_low(&self) -> bool {
        self.waiting_for_buffered_amount_low
    }

    pub(crate) fn buffered_amount_low(&mut self, buffered_amount: u32) {
        self.waiting_for_buffered_amount_low = false;
        self.notify(ChannelNotificationBody::DataConsumerBufferedAmountLow(
            Box::new(fbs::DataConsumerBufferedAmountLowNotification { buffered_amount }),
        ));
    }

    pub(crate) fn sctp_send_buffer_full(&mut self) {
        self.waiting_for_buffered_amount_low = true;
        self.notify(ChannelNotificationBody::DataConsumerSctpSendBufferFull(
            Box::new(fbs::DataConsumerSctpSendBufferFullNotification {}),
        ));
    }

    fn notify(&self, body: ChannelNotificationBody) {
        self.shared.channel.notify(self.id().to_owned(), body);
    }
}
