//! What all kinds of Transports have in common.

mod bwe;
mod link;
mod media;
mod plain;
pub(crate) mod sctp;
mod srtp_endpoint;
mod web_rtc;

use crate::channel::Registration;
use crate::error::{ms_new_error, ms_new_not_found_error, ms_new_type_error, Error, Result};
use crate::logger::ms_warn_tag;
use crate::net::{PacketSource, SocketId};
use crate::protocol::{
    PipeTransportConnectRequest, PlainTransportConnectRequest, ResponseData, TransportOptions,
    WebRtcTransportConnectRequest, WorkerNotification,
};
use crate::rtc::bwe::probe_packet_generator::ProbePacket;
use crate::rtc::bwe::retransmission_limiter::RetransmissionLimiter;
use crate::rtc::bwe::sender_transport_congestion_controller::PacketToBeSent;
use crate::rtc::consumer::Consumer;
use crate::rtc::data_consumer::{DataConsumer, SctpStreamInfo};
use crate::rtc::data_message::DataMessage;
use crate::rtc::ecn::Ecn;
use crate::rtc::keys::{ConsumerKey, DataConsumerKey, DataProducerKey, ProducerKey};
use crate::rtc::rate_calculator::{RateCalculator, DEFAULT_WINDOW_US};
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::rtp::parameters::{ExtensionMapping, MediaKind};
use crate::rtc::rtp_listener::RtpListener;
use crate::rtc::sctp::SendMessageStatus as SctpSendMessageStatus;
use crate::rtc::stats::Stats;
use crate::rtc::subchannels_codec;
use crate::rtc::transport_tuple::TransportTuple;
use crate::shared::Shared;
use crate::threads::LinkMessage;
use crate::types::{
    DumpEntry, SctpState, TransportBaseDump, TransportBweTraceInfo, TransportStats,
    TransportTraceEventData, TransportTraceEventDirection, TransportTraceEventType,
};
use std::collections::HashMap;
use std::mem;
use std::rc::Rc;

pub(crate) use bwe::PacedPacket;
pub(crate) use bwe::{Bwe, BweSupport, TransportState};
pub(crate) use link::LinkTransport;
pub(crate) use media::Media;
pub(crate) use plain::PlainTransport;
pub(crate) use sctp::Sctp;
pub(crate) use web_rtc::WebRtcTransport;

use sctp::SctpSecurity;

const MS_CLASS: &str = "RTC::Transport";

/// Something that happened in the connection with the remote side.
#[derive(Debug)]
pub(crate) enum TransportEvent {
    /// Received data of any kind, for the statistics.
    PacketReceived(usize),
    PacketSent(usize),
    Connected,
    Disconnected,
    /// The bytes that packets carry on top of their own length may have changed.
    PacketOverheadChanged,
    /// Packets are sent through another path, so the above may also have changed.
    PathChanged,
    Rtp {
        packet: Packet,
        ecn: Ecn,
    },
    RtpDecryptionFailed {
        ssrc: u32,
    },
    Rtcp(rtcp::CompoundPacket),
    Sctp(Vec<u8>),
}

/// What happened with a packet given to be sent, along with its length once protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendOutcome {
    Sent(usize),
    /// The socket dropped it.
    SocketFailed(usize),
    NotConnected,
    EncryptionFailed,
}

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
    pub(crate) producers: Vec<String>,
    pub(crate) consumers: Vec<String>,
    pub(crate) data_producers: Vec<String>,
    pub(crate) data_consumers: Vec<String>,
}

/// What is specific of each kind of Transport: how it talks with the remote side.
pub(crate) enum TransportKind {
    /// Its remote side is the one that owns the Worker, and it is always connected.
    Direct,
    /// Its remote side is a Router in other thread.
    Link(LinkTransport),
    /// It is also a PipeTransport.
    Plain(Box<PlainTransport>),
    WebRtc(Box<WebRtcTransport>),
}

/// NOTE: The Router owns the Producers, Consumers, DataProducers and DataConsumers of its
/// Transports, which just know their keys.
pub(crate) struct Transport {
    pub(crate) producers: Vec<ProducerKey>,
    pub(crate) consumers: Vec<ConsumerKey>,
    pub(crate) data_producers: Vec<DataProducerKey>,
    pub(crate) data_consumers: Vec<DataConsumerKey>,
    pub(crate) rtp_listener: RtpListener,
    pub(crate) recv_extension_mapping: ExtensionMapping,
    /// Header extension ids of the probe packets, which must be the ones that the remote side gave to
    /// its Consumers. `None` if they are the ones of the Router.
    pub(crate) probe_extension_mapping: Option<ExtensionMapping>,
    pub(crate) max_send_message_size: usize,
    pub(crate) max_receive_message_size: usize,
    pub(crate) kind: TransportKind,
    pub(crate) media: Media,
    pub(crate) sctp: Option<Sctp>,
    pub(crate) bwe: Bwe,
    /// Whether the available bitrate must be distributed among its Consumers once it is flushed.
    pub(crate) bitrate_distribution_needed: bool,
    registration: Registration,
    shared: Rc<Shared>,
    trace_events: Vec<TransportTraceEventType>,
    traffic: Traffic,
}

/// Everything sent and received, even if it is not media.
struct Traffic {
    packets_received: u64,
    packets_sent: u64,
    received: RateCalculator,
    sent: RateCalculator,
}

impl Transport {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        registration: Registration,
        options: &TransportOptions,
        kind: TransportKind,
    ) -> Result<Self> {
        let sctp = if options.enable_sctp {
            let security = match &kind {
                TransportKind::Direct | TransportKind::Link(_) => {
                    return Err(ms_new_type_error!(
                        "Transport",
                        "cannot enable SCTP in a direct Transport"
                    ));
                }
                TransportKind::Plain(plain) => SctpSecurity {
                    require_authenticated_cookie: true,
                    max_message_overhead: if plain.is_pipe() {
                        subchannels_codec::MAX_HEADER_LEN
                    } else {
                        0
                    },
                },
                // It goes over DTLS.
                TransportKind::WebRtc(_) => SctpSecurity {
                    require_authenticated_cookie: false,
                    max_message_overhead: 0,
                },
            };

            Some(Sctp::new(options, security)?)
        } else {
            None
        };

        let congestion_control_supported = match &kind {
            TransportKind::Direct | TransportKind::Link(_) => false,
            TransportKind::Plain(plain) => !plain.is_pipe(),
            TransportKind::WebRtc(_) => true,
        };
        let bwe = Bwe::new(options, congestion_control_supported);

        Ok(Self {
            producers: Vec::new(),
            consumers: Vec::new(),
            data_producers: Vec::new(),
            data_consumers: Vec::new(),
            rtp_listener: RtpListener::default(),
            recv_extension_mapping: ExtensionMapping::default(),
            probe_extension_mapping: None,
            max_send_message_size: options.max_send_message_size as usize,
            max_receive_message_size: options.max_receive_message_size as usize,
            kind,
            media: Media::new(),
            sctp,
            bwe,
            bitrate_distribution_needed: false,
            registration,
            shared: Rc::clone(shared),
            trace_events: Vec::new(),
            traffic: Traffic {
                packets_received: 0,
                packets_sent: 0,
                received: RateCalculator::with_window(DEFAULT_WINDOW_US),
                sent: RateCalculator::with_window(DEFAULT_WINDOW_US),
            },
        })
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn stats_id(&self) -> String {
        format!("transport-{}", self.id())
    }

    pub(crate) fn is_direct(&self) -> bool {
        matches!(self.kind, TransportKind::Direct)
    }

    pub(crate) fn is_pipe(&self) -> bool {
        matches!(&self.kind, TransportKind::Plain(plain) if plain.is_pipe())
    }

    /// Whether it is an end of a link with other thread.
    pub(crate) fn link(&self) -> Option<&LinkTransport> {
        match &self.kind {
            TransportKind::Link(link) => Some(link),
            _ => None,
        }
    }

    pub(crate) fn is_connected(&self) -> bool {
        match &self.kind {
            TransportKind::Direct | TransportKind::Link(_) => true,
            TransportKind::Plain(plain) => plain.is_connected(),
            TransportKind::WebRtc(web_rtc) => web_rtc.is_connected(),
        }
    }

    pub(crate) fn assert_supports_data(&self, action: &str) -> Result<()> {
        if self.sctp.is_none() && !self.is_direct() && self.link().is_none() {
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

        if sctp && self.sctp.is_none() {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot create a {entity} of type 'sctp', SCTP not enabled in this Transport"
            ));
        }

        if !sctp && !self.is_direct() && self.link().is_none() {
            return Err(ms_new_type_error!(
                FUNC,
                "cannot create a {entity} of type 'direct', not a direct Transport"
            ));
        }

        Ok(())
    }

    pub(crate) fn set_trace_events(&mut self, events: Vec<TransportTraceEventType>) {
        self.trace_events = events;
    }

    /// Closures translate the keys into ids.
    pub(crate) fn dump(
        &self,
        ids: EntityIds,
        producer_id: impl Fn(ProducerKey) -> String,
        consumer_id: impl Fn(ConsumerKey) -> String,
        data_producer_id: impl Fn(DataProducerKey) -> String,
    ) -> ResponseData {
        let ssrc_consumers = |consumers: &HashMap<u32, ConsumerKey>| {
            consumers
                .iter()
                .map(|(ssrc, consumer)| DumpEntry {
                    key: *ssrc,
                    value: consumer_id(*consumer),
                })
                .collect()
        };
        let mut base = TransportBaseDump {
            id: self.id().to_owned(),
            producer_ids: ids.producers,
            consumer_ids: ids.consumers,
            map_ssrc_consumer_id: ssrc_consumers(&self.media.ssrc_consumers),
            map_rtx_ssrc_consumer_id: ssrc_consumers(&self.media.rtx_ssrc_consumers),
            data_producer_ids: ids.data_producers,
            data_consumer_ids: ids.data_consumers,
            recv_rtp_extension_mapping: self.recv_extension_mapping.dump(),
            rtp_listener: self.rtp_listener.dump(producer_id),
            max_send_message_size: self.max_send_message_size as u32,
            max_receive_message_size: self.max_receive_message_size as u32,
            sctp_parameters: None,
            sctp_state: None,
            sctp_negotiated_capabilities: None,
            sctp_listener: None,
            trace_event_types: self.trace_events.clone(),
        };

        if let Some(sctp) = &self.sctp {
            sctp.fill_dump(&mut base, data_producer_id);
        }

        match &self.kind {
            // NOTE: Links are never dumped.
            TransportKind::Direct | TransportKind::Link(_) => {
                ResponseData::DirectTransportDump(Box::new(base))
            }
            TransportKind::Plain(plain) => plain.dump(base),
            TransportKind::WebRtc(web_rtc) => web_rtc.dump(base),
        }
    }

    pub(crate) fn stats(&mut self, now_us: i64) -> Vec<Stats> {
        let timestamp = self.shared.clock.epoch_ms();
        let id = self.stats_id();
        let mut transport_stats = TransportStats {
            id: id.clone(),
            timestamp,
            packets_received: self.traffic.packets_received,
            packets_sent: self.traffic.packets_sent,
            bytes_received: self.traffic.received.bytes(),
            bytes_sent: self.traffic.sent.bytes(),
            recv_bitrate: to_bitrate(self.traffic.received.rate(now_us)),
            send_bitrate: to_bitrate(self.traffic.sent.rate(now_us)),
            ..Default::default()
        };
        let mut others = Vec::new();

        self.media.fill_stats(&mut transport_stats, now_us);
        self.bwe.fill_stats(&mut transport_stats);

        if let Some(sctp) = &self.sctp {
            transport_stats.sctp_state = sctp.stream_info(None).state;
        }

        match &self.kind {
            TransportKind::Direct | TransportKind::Link(_) => {}
            TransportKind::Plain(plain) => {
                transport_stats.srtp_cipher = plain
                    .crypto_suite_in_use()
                    .map(|crypto_suite| crypto_suite.into());
                others.extend(
                    plain
                        .tuple_stats(timestamp, &id)
                        .into_iter()
                        .map(Stats::Tuple),
                );
            }
            TransportKind::WebRtc(web_rtc) => {
                web_rtc.fill_stats(&mut transport_stats);
                others.extend(web_rtc.stats(timestamp, &id));
            }
        }

        let mut stats = vec![Stats::Transport(transport_stats)];

        stats.append(&mut others);

        if let Some(sctp_stats) = self
            .sctp
            .as_ref()
            .and_then(|sctp| sctp.stats(timestamp, self.id(), &id))
        {
            stats.push(Stats::SctpTransport(sctp_stats));
        }

        stats
    }

    pub(crate) fn sctp_stream_info(&self, stream_id: Option<u16>) -> SctpStreamInfo {
        self.sctp
            .as_ref()
            .map(|sctp| sctp.stream_info(stream_id))
            .unwrap_or_default()
    }

    /// Bytes added to each RTP packet by SRTP.
    pub(crate) fn rtp_trailer_len(&self) -> usize {
        match &self.kind {
            TransportKind::Direct | TransportKind::Link(_) => 0,
            TransportKind::Plain(plain) => plain.rtp_trailer_len(),
            TransportKind::WebRtc(web_rtc) => web_rtc.rtp_trailer_len(),
        }
    }

    /// Nobody took a RTP packet with the given SSRC, so its stream is not kept.
    pub(crate) fn recv_rtp_stream_ignored(&mut self, ssrc: u32) {
        match &mut self.kind {
            TransportKind::Direct | TransportKind::Link(_) => {}
            TransportKind::Plain(plain) => plain.recv_rtp_stream_ignored(ssrc),
            TransportKind::WebRtc(web_rtc) => web_rtc.recv_rtp_stream_ignored(ssrc),
        }
    }

    pub(crate) fn recv_stream_closed(&mut self, ssrc: u32) {
        match &mut self.kind {
            TransportKind::Direct | TransportKind::Link(_) => {}
            TransportKind::Plain(plain) => plain.recv_stream_closed(ssrc),
            TransportKind::WebRtc(web_rtc) => web_rtc.recv_stream_closed(ssrc),
        }
    }

    pub(crate) fn send_stream_closed(&mut self, ssrc: u32) {
        match &mut self.kind {
            TransportKind::Direct | TransportKind::Link(_) => {}
            TransportKind::Plain(plain) => plain.send_stream_closed(ssrc),
            TransportKind::WebRtc(web_rtc) => web_rtc.send_stream_closed(ssrc),
        }
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        [
            self.media.next_rtcp_at_us,
            self.media.rtt_calculator.next_timeout(),
            self.bwe.next_timeout(),
            self.sctp
                .as_ref()
                .and_then(|sctp| sctp.association.next_timeout()),
            match &self.kind {
                TransportKind::WebRtc(web_rtc) => web_rtc.next_timeout(),
                _ => None,
            },
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Bytes that RTP packets carry on top of their own length.
    pub(crate) fn packet_overhead(&self) -> usize {
        match &self.kind {
            TransportKind::Direct | TransportKind::Link(_) => 0,
            TransportKind::Plain(plain) => plain.packet_overhead(),
            TransportKind::WebRtc(web_rtc) => web_rtc.packet_overhead(),
        }
    }

    /// The one of the headers of the network. The one above also has what SRTP adds.
    fn network_overhead(&self) -> usize {
        self.packet_overhead()
            .saturating_sub(self.rtp_trailer_len())
    }

    pub(crate) fn packet_overhead_changed(&mut self) {
        let packet_overhead = self.packet_overhead();

        if let Some(sender) = &mut self.bwe.sender {
            sender.controller.set_packet_overhead(packet_overhead);
        }
    }

    pub(crate) fn state_for_bwe(&self) -> TransportState {
        TransportState {
            connected: self.is_connected(),
            has_consumers: !self.consumers.is_empty(),
            packet_overhead: self.packet_overhead(),
            rtcp_ssrc: self.media.rtcp_ssrc,
            ntp_offset_us: self.shared.clock.ntp_offset_us(),
        }
    }

    /// Sends a packet of a probing burst.
    pub(crate) fn send_probe_packet(
        &mut self,
        description: ProbePacket,
        extensions: PacketToBeSent,
        now_us: i64,
    ) {
        let Some(packet) = bwe::create_probe_packet(
            description,
            extensions,
            self.probe_extension_mapping.as_ref(),
        ) else {
            return;
        };

        if let Some(sender) = &mut self.bwe.sender {
            // NOTE: They are always sent, no matter whether they count in its statistics.
            let _ = sender
                .probator
                .receive_packet(&packet, &packet, /*encoder*/ None, now_us);
        }

        if self
            .trace_events
            .contains(&TransportTraceEventType::Probation)
        {
            self.trace(TransportTraceEventData::Probation {
                timestamp: self.trace_timestamp(),
                direction: TransportTraceEventDirection::Out,
                info: packet.dump(),
            });
        }

        let len = packet.len();
        let payload_len = packet.payload_len();
        let mut data = packet.data().to_vec();
        let outcome = match &mut self.kind {
            TransportKind::Direct => SendOutcome::NotConnected,
            TransportKind::Link(link) => link.send_packet(data),
            TransportKind::Plain(plain) => plain.send_rtp(extensions.ecn, &mut data),
            TransportKind::WebRtc(web_rtc) => web_rtc.send_rtp(extensions.ecn, &mut data),
        };

        self.account_outcome(outcome, now_us);
        self.bwe
            .packet_sent(extensions.sequence_number, len, outcome, now_us);

        if let SendOutcome::Sent(_) = outcome {
            self.media
                .sent_probation
                .update(len + self.rtp_trailer_len(), payload_len, now_us);
        }
    }

    pub(crate) fn trace_bwe(&self) {
        let (Some(sender), true) = (
            &self.bwe.sender,
            self.trace_events.contains(&TransportTraceEventType::Bwe),
        ) else {
            return;
        };

        self.trace(TransportTraceEventData::Bwe {
            timestamp: self.trace_timestamp(),
            direction: TransportTraceEventDirection::Out,
            info: TransportBweTraceInfo {
                desired_bitrate: to_bitrate(Some(self.bwe.outgoing_desired_bitrate)),
                min_bitrate: to_bitrate(Some(self.bwe.min_outgoing_bitrate)),
                max_bitrate: to_bitrate(Some(self.bwe.max_outgoing_bitrate)),
                available_bitrate: to_bitrate(Some(sender.controller.available_bitrate())),
            },
        });
    }

    fn trace(&self, data: TransportTraceEventData) {
        self.notify(WorkerNotification::TransportTrace(Box::new(data)));
    }

    fn trace_timestamp(&self) -> u64 {
        self.shared.clock.epoch_ms().unsigned_abs()
    }

    pub(crate) fn data_received(&mut self, len: usize, now_us: i64) {
        self.traffic.packets_received += 1;
        self.traffic.received.update(len, now_us);
    }

    pub(crate) fn data_sent(&mut self, len: usize, now_us: i64) {
        self.account_sent(len, now_us);

        let packet_overhead = self.network_overhead();

        if let Some(limiter) = self.bwe.retransmission_limiter(packet_overhead, now_us) {
            limiter.packet_sent(len);
        }
    }

    /// Just in the statistics.
    fn account_sent(&mut self, len: usize, now_us: i64) {
        self.traffic.packets_sent += 1;
        self.traffic.sent.update(len, now_us);
    }

    fn account_outcome(&mut self, outcome: SendOutcome, now_us: i64) {
        // NOTE: As in C++, what the socket fails to send is also taken into account.
        if let SendOutcome::Sent(len) | SendOutcome::SocketFailed(len) = outcome {
            self.data_sent(len, now_us);
        }
    }

    /// Handles a request which is specific of the kind of Transport.
    ///
    /// What happens in this and in the following methods must be taken with [`Self::take_events()`].
    pub(crate) fn connect(&mut self, body: ConnectRequest, now_us: i64) -> Result<ResponseData> {
        match (&mut self.kind, body) {
            (TransportKind::Plain(plain), ConnectRequest::Plain(body)) => plain.connect_plain(body),
            (TransportKind::Plain(plain), ConnectRequest::Pipe(body)) => plain.connect_pipe(body),
            (TransportKind::WebRtc(web_rtc), ConnectRequest::WebRtc(body)) => {
                web_rtc.connect(body, now_us)
            }
            (TransportKind::WebRtc(web_rtc), ConnectRequest::RestartIce) => {
                Ok(web_rtc.restart_ice(now_us))
            }
            _ => Err(ms_new_error!("HandleRequest", "unknown method")),
        }
    }

    pub(crate) fn handle_packet(
        &mut self,
        source: &PacketSource,
        ecn: Ecn,
        data: &[u8],
        now_us: i64,
    ) {
        match &mut self.kind {
            TransportKind::Direct | TransportKind::Link(_) => {}
            TransportKind::Plain(plain) => plain.handle_packet(source, ecn, data),
            TransportKind::WebRtc(web_rtc) => web_rtc.handle_packet(source, ecn, data, now_us),
        }
    }

    /// Takes a packet sent by a Router in other thread.
    pub(crate) fn handle_link_packet(&mut self, data: Vec<u8>) {
        if let TransportKind::Link(link) = &mut self.kind {
            link.handle_packet(data);
        }
    }

    pub(crate) fn handle_connection_closed(&mut self, socket_id: SocketId, now_us: i64) {
        if let TransportKind::WebRtc(web_rtc) = &mut self.kind {
            web_rtc.handle_connection_closed(socket_id, now_us);
        }
    }

    /// Only for what is specific of the kind of Transport.
    pub(crate) fn handle_connection_timeout(&mut self, now_us: i64) {
        if let TransportKind::WebRtc(web_rtc) = &mut self.kind {
            web_rtc.handle_timeout(now_us);
        }
    }

    pub(crate) fn take_events(&mut self) -> Vec<TransportEvent> {
        match &mut self.kind {
            TransportKind::Direct => Vec::new(),
            TransportKind::Link(link) => link.take_events(),
            TransportKind::Plain(plain) => plain.take_events(),
            TransportKind::WebRtc(web_rtc) => web_rtc.take_events(),
        }
    }

    /// Sends a RTCP packet, which must be a compound one unless reduced-size RTCP is supported.
    pub(crate) fn send_rtcp(&mut self, data: Vec<u8>, now_us: i64) {
        let outcome = match &mut self.kind {
            TransportKind::Direct => {
                let len = data.len();

                self.shared.channel.notify(
                    self.registration.id().to_owned(),
                    WorkerNotification::DirectTransportRtcp { data },
                );

                SendOutcome::Sent(len)
            }
            TransportKind::Link(link) => link.send_packet(data),
            TransportKind::Plain(plain) => plain.send_rtcp(data),
            TransportKind::WebRtc(web_rtc) => web_rtc.send_rtcp(data),
        };

        self.account_outcome(outcome, now_us);
    }

    /// Sends a packet of a Consumer, which must not be used afterwards since it is encrypted in place.
    pub(crate) fn send_consumer_packet(
        &mut self,
        consumer: &Consumer,
        packet: &mut Packet,
        is_retransmission: bool,
        now_us: i64,
    ) -> SendOutcome {
        let (sequence_number, ecn) = self.bwe.prepare_packet(
            packet,
            consumer.kind == MediaKind::Audio,
            is_retransmission,
            now_us,
        );

        consumer.trace_packet(packet);

        let packet_len = packet.len();
        let len = packet_len + self.rtp_trailer_len();
        let payload_len = packet.payload_len();
        let outcome = match &mut self.kind {
            TransportKind::Direct => {
                self.shared.channel.notify(
                    consumer.id().to_owned(),
                    WorkerNotification::ConsumerRtp {
                        data: mem::take(packet.buffer_mut()),
                    },
                );

                SendOutcome::Sent(len)
            }
            TransportKind::Link(link) => link.send_packet(mem::take(packet.buffer_mut())),
            TransportKind::Plain(plain) => plain.send_rtp(ecn, packet.buffer_mut()),
            TransportKind::WebRtc(web_rtc) => web_rtc.send_rtp(ecn, packet.buffer_mut()),
        };

        if is_retransmission && consumer.kind == MediaKind::Video {
            // The limiter already took it into account.
            if let SendOutcome::Sent(len) | SendOutcome::SocketFailed(len) = outcome {
                self.account_sent(len, now_us);
            }
        } else {
            self.account_outcome(outcome, now_us);
        }

        self.bwe
            .packet_sent(sequence_number, packet_len, outcome, now_us);

        if let SendOutcome::Sent(_) = outcome {
            let calculator = if is_retransmission {
                &mut self.media.sent_rtx
            } else {
                &mut self.media.sent
            };

            calculator.update(len, payload_len, now_us);
        }

        outcome
    }

    /// `None` if the retransmissions of that kind of media are not limited.
    pub(crate) fn retransmission_limiter(
        &mut self,
        kind: MediaKind,
        now_us: i64,
    ) -> Option<&mut RetransmissionLimiter> {
        // Audio takes too little to be worth it.
        if kind == MediaKind::Audio {
            return None;
        }

        self.bwe
            .retransmission_limiter(self.packet_overhead(), now_us)
    }

    /// Tells the remote side that it is being closed.
    pub(crate) fn close(&mut self, now_us: i64) {
        // NOTE: There is no chance to complete a graceful shutdown.
        if let Some(sctp) = &mut self.sctp {
            sctp.association.close();
        }

        while let Some(data) = self
            .sctp
            .as_mut()
            .and_then(|sctp| sctp.association.poll_transmit())
        {
            self.send_sctp(&data, now_us);
        }

        match &mut self.kind {
            TransportKind::Direct | TransportKind::Plain(_) => {}
            TransportKind::Link(link) => link.send(LinkMessage::Closed),
            TransportKind::WebRtc(web_rtc) => web_rtc.close(now_us),
        }
    }

    pub(crate) fn send_sctp(&mut self, data: &[u8], now_us: i64) {
        let outcome = match &mut self.kind {
            TransportKind::Direct | TransportKind::Link(_) => SendOutcome::NotConnected,
            TransportKind::Plain(plain) => plain.send_sctp(data),
            // NOTE: It tells what it sends by means of events.
            TransportKind::WebRtc(web_rtc) => return web_rtc.send_sctp(data, now_us),
        };

        self.account_outcome(outcome, now_us);
    }

    /// Sends a message to the remote side of a DataConsumer.
    pub(crate) fn send_message(
        &mut self,
        consumer: &DataConsumer,
        message: DataMessage,
        now_us: i64,
    ) -> SendMessageStatus {
        const FUNC: &str = "SendSctpMessage";

        if let Some(stream) = consumer.stream_parameters {
            let Some(sctp) = &mut self.sctp else {
                return SendMessageStatus::Failed;
            };

            return match sctp.send_message(stream, message, now_us) {
                SctpSendMessageStatus::Success => SendMessageStatus::Sent,
                status => {
                    ms_warn_tag!(
                        Sctp,
                        FUNC,
                        "failed to send SCTP message [sendStatus:{status:?}]"
                    );

                    if status == SctpSendMessageStatus::ErrorResourceExhaustion {
                        SendMessageStatus::SendBufferFull
                    } else {
                        SendMessageStatus::Failed
                    }
                }
            };
        }

        let len = message.payload.len();

        self.shared.channel.notify(
            consumer.id().to_owned(),
            WorkerNotification::DataConsumerMessage {
                ppid: message.ppid,
                data: message.payload,
            },
        );
        self.data_sent(len, now_us);

        SendMessageStatus::Sent
    }

    pub(crate) fn notify_sctp_state(&self, sctp_state: SctpState) {
        self.notify(WorkerNotification::TransportSctpStateChange { sctp_state });
    }

    pub(crate) fn notify(&self, body: WorkerNotification) {
        self.registration.notify(body);
    }
}

/// Request that establishes the connection with the remote side.
pub(crate) enum ConnectRequest {
    Plain(PlainTransportConnectRequest),
    Pipe(PipeTransportConnectRequest),
    WebRtc(WebRtcTransportConnectRequest),
    /// It is not really a connect request.
    RestartIce,
}

fn send(shared: &Shared, tuple: &TransportTuple, ecn: Ecn, data: &[u8]) -> SendOutcome {
    if shared
        .net
        .send(tuple.socket_id(), tuple.remote_address(), ecn, data)
    {
        SendOutcome::Sent(data.len())
    } else {
        SendOutcome::SocketFailed(data.len())
    }
}

fn to_bitrate(rate: Option<i64>) -> u64 {
    rate.and_then(|rate| u64::try_from(rate).ok()).unwrap_or(0)
}

/// Error of a request sent to an entity which is not in the Transport.
pub(crate) fn entity_not_found(entity: &str, method: &str) -> Error {
    ms_new_not_found_error!(
        &format!("AssertAndGet{entity}ById"),
        "{entity} not found [method:{method}]"
    )
}
