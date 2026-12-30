//! What all kinds of Transports have in common.

pub(crate) mod direct;

use crate::channel::Registration;
use crate::error::{ms_new_error, ms_new_not_found_error, ms_new_type_error, Result};
use crate::fbs::channel::{ChannelNotificationBody, ChannelRequestResponseBody};
use crate::fbs::rtc as fbs;
use crate::fbs::rtc::transport_types::TraceEventType;
use crate::rtc::data_consumer::SctpStreamInfo;
use crate::rtc::data_message::DataMessage;
use crate::rtc::keys::{DataConsumerKey, DataProducerKey, ProducerKey};
use crate::rtc::rtp::parameters::ExtensionMapping;
use crate::rtc::stats::Stats;
use crate::shared::Shared;
use direct::DirectTransport;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Transport";

/// Result of sending a message through a Transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendMessageStatus {
    Sent,
    SendBufferFull,
    Failed,
}

/// Ids of the entities of a Transport, for its dump.
#[derive(Debug, Default)]
pub(crate) struct EntityIds {
    pub(crate) data_producers: Vec<(String, Option<u16>)>,
    pub(crate) data_consumers: Vec<String>,
}

/// What is specific of each kind of Transport: how it talks with the remote side.
pub(crate) enum TransportKind {
    Direct(DirectTransport),
}

/// NOTE: The Router owns the Producers, Consumers, DataProducers and DataConsumers of its
/// Transports, which just know their keys.
pub(crate) struct Transport {
    pub(crate) producers: Vec<ProducerKey>,
    pub(crate) data_producers: Vec<DataProducerKey>,
    pub(crate) data_consumers: Vec<DataConsumerKey>,
    pub(crate) max_send_message_size: usize,
    pub(crate) max_receive_message_size: usize,
    registration: Registration,
    shared: Rc<Shared>,
    kind: TransportKind,
    recv_extension_mapping: ExtensionMapping,
    trace_events: Vec<TraceEventType>,
    traffic: Traffic,
}

/// Everything sent and received, even if it is not media.
#[derive(Debug, Default)]
struct Traffic {
    packets_received: u64,
    packets_sent: u64,
    bytes_received: u64,
    bytes_sent: u64,
}

impl Transport {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        registration: Registration,
        options: fbs::TransportOptionsRef<'_>,
        kind: TransportKind,
    ) -> Result<Self> {
        const FUNC: &str = "Transport";

        if options.enable_sctp()? {
            if options.direct()? {
                return Err(ms_new_type_error!(
                    FUNC,
                    "cannot enable SCTP in a direct Transport"
                ));
            }

            return Err(ms_new_error!(
                FUNC,
                "SCTP not supported by the Rust worker yet"
            ));
        }

        Ok(Self {
            producers: Vec::new(),
            data_producers: Vec::new(),
            data_consumers: Vec::new(),
            max_send_message_size: options.max_send_message_size()? as usize,
            max_receive_message_size: options.max_receive_message_size()? as usize,
            registration,
            shared: Rc::clone(shared),
            kind,
            recv_extension_mapping: ExtensionMapping::default(),
            trace_events: Vec::new(),
            traffic: Traffic::default(),
        })
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn is_direct(&self) -> bool {
        matches!(self.kind, TransportKind::Direct(_))
    }

    pub(crate) fn is_pipe(&self) -> bool {
        false
    }

    pub(crate) fn assert_supports_data(&self, action: &str) -> Result<()> {
        if !self.is_direct() {
            return Err(ms_new_error!(
                "HandleRequest",
                "{action}SCTP not enabled and not a direct Transport"
            ));
        }

        Ok(())
    }

    /// Checks that a DataProducer or DataConsumer of the given type can be created in it.
    pub(crate) fn assert_supports_data_type(&self, entity: &str, sctp: bool) -> Result<()> {
        const FUNC: &str = "HandleRequest";

        if sctp {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot create a {entity} of type 'sctp', SCTP not enabled in this Transport"
            ));
        }

        if !self.is_direct() {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot create a {entity} of type 'direct', not a direct Transport"
            ));
        }

        Ok(())
    }

    pub(crate) fn set_trace_events(&mut self, events: Vec<TraceEventType>) {
        self.trace_events = events;
    }

    pub(crate) fn dump(&self, ids: EntityIds) -> ChannelRequestResponseBody {
        let base = Box::new(self.dump_base(ids));

        match &self.kind {
            TransportKind::Direct(_) => ChannelRequestResponseBody::DirectTransportDump(Box::new(
                fbs::DirectTransportDump { base },
            )),
        }
    }

    fn dump_base(&self, ids: EntityIds) -> fbs::TransportBaseDump {
        fbs::TransportBaseDump {
            id: self.id().to_owned(),
            direct: self.is_direct(),
            producer_ids: Vec::new(),
            consumer_ids: Vec::new(),
            map_ssrc_consumer_id: Vec::new(),
            map_rtx_ssrc_consumer_id: Vec::new(),
            data_producer_ids: ids.data_producers.into_iter().map(|(id, _)| id).collect(),
            data_consumer_ids: ids.data_consumers,
            recv_rtp_extension_mapping: Box::new(self.recv_extension_mapping.to_fbs()),
            rtp_listener: Box::new(fbs::RtpListenerDump {
                ssrc_table: Vec::new(),
                mid_table: Vec::new(),
                rid_table: Vec::new(),
            }),
            max_send_message_size: self.max_send_message_size as u32,
            max_receive_message_size: self.max_receive_message_size as u32,
            sctp_parameters: None,
            sctp_state: None,
            sctp_negotiated_capabilities: None,
            sctp_listener: None,
            trace_event_types: self.trace_events.clone(),
        }
    }

    pub(crate) fn stats(&self) -> Vec<Stats> {
        vec![Stats::TransportStats(Box::new(fbs::TransportStats {
            id: format!("transport-{}", self.id()),
            timestamp: self.shared.clock.epoch_ms(),
            packets_received: self.traffic.packets_received,
            packets_sent: self.traffic.packets_sent,
            bytes_received: self.traffic.bytes_received,
            bytes_sent: self.traffic.bytes_sent,
            ..Default::default()
        }))]
    }

    pub(crate) fn sctp_stream_info(&self, _stream_id: Option<u16>) -> SctpStreamInfo {
        SctpStreamInfo::default()
    }

    pub(crate) fn data_received(&mut self, len: usize) {
        self.traffic.packets_received += 1;
        self.traffic.bytes_received += len as u64;
    }

    fn data_sent(&mut self, len: usize) {
        self.traffic.packets_sent += 1;
        self.traffic.bytes_sent += len as u64;
    }

    /// Sends a message to the remote side of a DataConsumer.
    pub(crate) fn send_message(
        &mut self,
        data_consumer_id: &str,
        message: DataMessage,
    ) -> SendMessageStatus {
        match &self.kind {
            TransportKind::Direct(_) => {
                let len = message.payload.len();

                self.shared.channel.notify(
                    data_consumer_id.to_owned(),
                    ChannelNotificationBody::DataConsumerMessage(Box::new(
                        fbs::DataConsumerMessageNotification {
                            ppid: message.ppid,
                            data: message.payload,
                        },
                    )),
                );
                self.data_sent(len);

                SendMessageStatus::Sent
            }
        }
    }
}

/// Error of a request sent to an entity which is not in the Transport.
pub(crate) fn entity_not_found(entity: &str, method: &str) -> crate::error::Error {
    ms_new_not_found_error!(
        &format!("AssertAndGet{entity}ById"),
        "{entity} not found [method:{method}]"
    )
}
