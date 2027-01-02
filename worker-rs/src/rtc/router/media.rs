//! RTP and RTCP: what goes through Producers, Consumers and RtpObservers.

use super::{unknown_method, LinkWork, Router};
use crate::channel::{ChannelRequest, RouterEntity};
use crate::error::{ms_new_not_found_error, Error, Result};
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::protocol::{
    RequestBody, ResponseData, TransportConsumeRequest, TransportProduceRequest,
};
use crate::rtc::bwe::bitrate_allocator::AllocationCandidate;
use crate::rtc::bwe::sender_transport_congestion_controller::SenderTransportCongestionControllerEvent;
use crate::rtc::consts::{BWE_PROBE_RTP_SSRC, INCOMING_RTP_PACKET_MAX_SIZE};
use crate::rtc::consumer::{Consumer, ConsumerEvent};
use crate::rtc::ecn::Ecn;
use crate::rtc::keys::{ConsumerKey, ProducerKey, TransportKey};
use crate::rtc::producer::{Producer, ProducerEvent, ReceiveResult};
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::rtp::packet_pool::PacketPool;
use crate::rtc::rtp::parameters::{MediaKind, RtpHeaderExtensionUri};
use crate::rtc::rtp::rtp_stream_send::Loss;
use crate::rtc::stats::stats_response;
use crate::rtc::transport::{entity_not_found, Bwe, PacedPacket, SendOutcome, Transport};
use crate::threads::LinkMessage;
use crate::utils::time::Ntp;
use std::mem;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Router";

/// If the bitrate being sent is this many times the one of the link, almost nothing goes through the latter.
const OUTAGE_BITRATE_RATIO: i64 = 10;

/// Packets reported by the remote side.
#[derive(Debug, Default)]
struct LossTotals {
    lost_packets: i64,
    expected_packets: i64,
}

impl LossTotals {
    fn add(&mut self, loss: Option<Loss>) {
        if let Some(loss) = loss {
            self.lost_packets += loss.lost_packets;
            self.expected_packets += loss.expected_packets;
        }
    }
}

/// Creation and closure.
impl Router {
    pub(super) fn create_producer(
        &mut self,
        transport_key: TransportKey,
        body: TransportProduceRequest,
        now_us: i64,
    ) -> Result<ProducerKey> {
        use RtpHeaderExtensionUri as Uri;

        /// Extensions that must be known before giving a received packet to its Producer.
        const RECEIVED_EXTENSIONS: [Uri; 8] = [
            Uri::Mid,
            Uri::RtpStreamId,
            Uri::RepairRtpStreamId,
            Uri::AbsSendTime,
            Uri::TransportWideCcDraft01,
            Uri::DependencyDescriptor,
            Uri::AbsCaptureTime,
            Uri::SsrcAudioLevel,
        ];

        let register = self.registrar(transport_key);
        let transport = &mut self.transports[transport_key];
        let shared = Rc::clone(&self.shared);
        let key = self.producers.try_insert_with_key(|key| {
            let registration = register(&body.producer_id, RouterEntity::Producer(key))?;
            let producer = Producer::new(
                &shared,
                registration,
                transport_key,
                transport.stats_id(),
                transport.media.rtcp_ssrc,
                body,
                now_us,
            )?;

            transport
                .rtp_listener
                .add_producer(key, &producer.rtp_parameters)?;

            Ok::<_, Error>(producer)
        })?;
        let producer = &self.producers[key];

        for uri in RECEIVED_EXTENSIONS {
            let id = producer.extension_mapping.id(uri);

            if id != 0 {
                transport.recv_extension_mapping.set(uri, id);
            }
        }

        // NOTE: The other Producers of the sender are in other links, so a copy cannot know whether they have
        // it. The Sender Reports of the link already have the capture time told by the chosen source.
        let has_abs_capture_time =
            producer.extension_mapping.id(Uri::AbsCaptureTime) != 0 && transport.link().is_none();

        transport
            .media
            .capture_time_estimators
            .entry(producer.rtp_parameters.rtcp.cname.clone())
            .or_default()
            .update_source(has_abs_capture_time);
        transport.producers.push(key);

        let state = transport.state_for_bwe();

        transport
            .bwe
            .producer_added(producer.bwe_support(), state, now_us);

        Ok(key)
    }

    /// Closes it along with its Consumers.
    pub(super) fn close_producer(&mut self, key: ProducerKey, now_us: i64) {
        let Some(producer) = self.producers.remove(key) else {
            return;
        };

        for consumer_key in &producer.consumers {
            if let Some(consumer) = self.consumers.remove(*consumer_key) {
                consumer.producer_closed();
                self.detach_consumer(*consumer_key, &consumer);

                if self.is_link(consumer.transport) {
                    self.pending_link_work
                        .push_back(LinkWork::Close(consumer.transport));
                }
            }
        }

        for observer_key in &producer.observers {
            let observer = &mut self.rtp_observers[*observer_key];

            if let Some(body) = observer.inner.remove_producer(key, now_us) {
                observer.registration.notify(body);
            }
        }

        let transport = &mut self.transports[producer.transport];

        transport.producers.retain(|other| *other != key);
        transport.rtp_listener.remove_producer(key);

        let state = transport.state_for_bwe();

        transport
            .bwe
            .producer_removed(producer.bwe_support(), state);

        for ssrc in producer.received_ssrcs() {
            transport.recv_stream_closed(ssrc);

            if let Some(receiver) = &mut transport.bwe.receiver {
                receiver.remove_stream(ssrc);
            }
        }

        let cname = &producer.rtp_parameters.rtcp.cname;

        if !transport
            .producers
            .iter()
            .any(|key| self.producers[*key].rtp_parameters.rtcp.cname == *cname)
        {
            transport.media.capture_time_estimators.remove(cname);
        }
    }

    pub(super) fn create_consumer(
        &mut self,
        transport_key: TransportKey,
        body: TransportConsumeRequest,
    ) -> Result<ConsumerKey> {
        let (producer_key, producer) = self
            .producers
            .iter()
            .find(|(_, producer)| producer.id() == body.producer_id)
            .ok_or_else(|| {
                ms_new_not_found_error!(
                    "OnTransportNewConsumer",
                    "Producer not found [producerId:{}]",
                    body.producer_id
                )
            })?;
        let register = self.registrar(transport_key);
        let transport = &mut self.transports[transport_key];
        let shared = Rc::clone(&self.shared);
        let key = self.consumers.try_insert_with_key(|key| {
            let registration = register(&body.consumer_id, RouterEntity::Consumer(key))?;

            Consumer::new(
                &shared,
                registration,
                transport_key,
                transport.stats_id(),
                producer_key,
                producer,
                body,
            )
        })?;
        let consumer = &self.consumers[key];

        for ssrc in consumer.media_ssrcs() {
            transport.media.ssrc_consumers.insert(ssrc, key);
        }

        for ssrc in consumer.rtx_ssrcs() {
            transport.media.rtx_ssrc_consumers.insert(ssrc, key);
        }

        transport.consumers.push(key);
        transport.bwe.consumer_added(consumer.bwe_support());

        if let Some(mapping) = consumer.replaced_extension_mapping() {
            transport.probe_extension_mapping = Some(mapping);
        }

        self.producers[producer_key].consumers.push(key);

        Ok(key)
    }

    /// Tells a just created Consumer the state of its Transport.
    pub(super) fn may_connect_consumer(&mut self, key: ConsumerKey, now_us: i64) {
        let transport_key = self.consumers[key].transport;

        self.may_create_bwe_sender(transport_key, now_us);
        self.transports[transport_key].bitrate_distribution_needed = true;

        if self.transports[self.consumers[key].transport].is_connected() {
            self.with_consumer(key, now_us, |consumer, producer| {
                consumer.set_transport_connected(producer, true, now_us);
            });
        }
    }

    pub(super) fn close_consumer(&mut self, key: ConsumerKey, now_us: i64) {
        let Some(consumer) = self.consumers.remove(key) else {
            return;
        };

        let producer = &mut self.producers[consumer.producer];

        producer.consumers.retain(|other| *other != key);
        self.pending_link_work
            .push_back(LinkWork::MayCloseCopy(producer.transport));
        self.detach_consumer(key, &consumer);
        self.update_wanted_layers(consumer.producer, now_us);
    }

    /// To be called when what any of the Consumers of the Producer wants may have changed.
    pub(super) fn update_wanted_layers(&mut self, key: ProducerKey, now_us: i64) {
        let producer = &self.producers[key];
        let spatial_layer = producer
            .consumers
            .iter()
            .filter_map(|key| {
                let consumer = &self.consumers[*key];

                match self.transports[consumer.transport].link() {
                    Some(link) => link.wanted_layer(),
                    None => consumer.wanted_spatial_layer(),
                }
            })
            .max();

        // It is a copy, so it is up to the Producer.
        if let Some(link) = self.transports[producer.transport].link() {
            if producer.kind == MediaKind::Video {
                link.send_wanted_layer(spatial_layer);
            }

            return;
        }

        self.producers[key].set_wanted_spatial_layer(spatial_layer, now_us);
    }

    /// Removes a closed Consumer from its Transport.
    fn detach_consumer(&mut self, key: ConsumerKey, consumer: &Consumer) {
        let transport = &mut self.transports[consumer.transport];

        transport.consumers.retain(|other| *other != key);
        transport.bwe.consumer_removed(consumer.bwe_support());

        // NOTE: Another Consumer may be using the same SSRC.
        for ssrc in consumer.media_ssrcs() {
            transport
                .media
                .ssrc_consumers
                .retain(|other_ssrc, other| *other_ssrc != ssrc || *other != key);
            transport.send_stream_closed(ssrc);
        }

        for ssrc in consumer.rtx_ssrcs() {
            transport
                .media
                .rtx_ssrc_consumers
                .retain(|other_ssrc, other| *other_ssrc != ssrc || *other != key);
            transport.send_stream_closed(ssrc);
        }

        // What it was sending can be used by others.
        transport.bitrate_distribution_needed = true;
    }

    pub(super) fn find_producer(
        &self,
        transport: TransportKey,
        id: &str,
        method: &str,
    ) -> Result<ProducerKey> {
        self.transports[transport]
            .producers
            .iter()
            .copied()
            .find(|key| self.producers[*key].id() == id)
            .ok_or_else(|| entity_not_found("Producer", method))
    }

    pub(super) fn find_consumer(
        &self,
        transport: TransportKey,
        id: &str,
        method: &str,
    ) -> Result<ConsumerKey> {
        self.transports[transport]
            .consumers
            .iter()
            .copied()
            .find(|key| self.consumers[*key].id() == id)
            .ok_or_else(|| entity_not_found("Consumer", method))
    }
}

/// Requests.
impl Router {
    pub(super) fn handle_producer_request(
        &mut self,
        key: ProducerKey,
        request: &ChannelRequest<'_>,
        body: RequestBody,
        now_us: i64,
    ) -> Result<()> {
        let producer = &mut self.producers[key];

        match body {
            RequestBody::ProducerDump => {
                request.accept_with(ResponseData::ProducerDump(Box::new(producer.dump())));
            }
            RequestBody::ProducerGetStats => {
                request.accept_with(stats_response(producer.stats(now_us)));
            }
            RequestBody::ProducerPause => {
                self.set_producer_paused(key, true, now_us);
                request.accept();
            }
            RequestBody::ProducerResume => {
                self.set_producer_paused(key, false, now_us);
                request.accept();
            }
            RequestBody::ProducerEnableTraceEvent(body) => {
                producer.set_trace_events(trace_events(body.events));
                request.accept();
            }
            _ => return Err(unknown_method(request.method)),
        }

        Ok(())
    }

    pub(super) fn set_producer_paused(&mut self, key: ProducerKey, paused: bool, now_us: i64) {
        let producer = &mut self.producers[key];

        if paused {
            if producer.pause() {
                self.producer_paused_changed(key, true, now_us);
            }
        } else if producer.resume(now_us) {
            self.producer_paused_changed(key, false, now_us);
            self.producers[key].request_key_frames_after_resumed(now_us);
        }
    }

    fn producer_paused_changed(&mut self, key: ProducerKey, paused: bool, now_us: i64) {
        self.tell_copies(key, || LinkMessage::Paused(paused));
        self.with_consumers_of(key, now_us, |consumer, producer| {
            consumer.set_producer_paused(producer, paused, now_us);
        });

        let producer = &self.producers[key];

        for observer_key in &producer.observers {
            let observer = &mut self.rtp_observers[*observer_key].inner;

            if paused {
                observer.producer_paused(key);
            } else {
                observer.producer_resumed(key, producer.id());
            }
        }
    }

    pub(super) fn handle_consumer_request(
        &mut self,
        key: ConsumerKey,
        request: &ChannelRequest<'_>,
        body: RequestBody,
        now_us: i64,
    ) -> Result<()> {
        let consumer = &mut self.consumers[key];
        let producer_key = consumer.producer;
        let producer = &self.producers[producer_key];

        match body {
            RequestBody::ConsumerDump => {
                request.accept_with(ResponseData::ConsumerDump(Box::new(consumer.dump())));
            }
            RequestBody::ConsumerGetStats => {
                request.accept_with(stats_response(consumer.stats(now_us)));
            }
            RequestBody::ConsumerPause => {
                consumer.pause(producer, now_us);
                request.accept();
                self.update_wanted_layers(producer_key, now_us);
            }
            RequestBody::ConsumerResume => {
                consumer.resume(producer, now_us);
                request.accept();
                self.update_wanted_layers(producer_key, now_us);
            }
            RequestBody::ConsumerSetPreferredLayers(layers) => {
                let layers = consumer.set_preferred_layers(producer, layers, now_us)?;

                request.accept_with(ResponseData::ConsumerPreferredLayers(layers));
                self.update_wanted_layers(producer_key, now_us);
            }
            RequestBody::ConsumerSetPriority(body) => {
                consumer.set_priority(body.priority)?;
                request.accept_with(ResponseData::ConsumerPriority(body.priority));
            }
            RequestBody::ConsumerRequestKeyFrame => {
                consumer.request_key_frame(producer, now_us);
                request.accept();
            }
            RequestBody::ConsumerEnableTraceEvent(body) => {
                consumer.set_trace_events(trace_events(body.events));
                request.accept();
            }
            _ => return Err(unknown_method(request.method)),
        }

        Ok(())
    }
}

/// Events.
impl Router {
    /// NOTE: It is flushed right away, so that the ones of a Producer do not have to keep the packets
    /// that they are going to send at the same time.
    fn with_consumer(
        &mut self,
        key: ConsumerKey,
        now_us: i64,
        f: impl FnOnce(&mut Consumer, &Producer),
    ) {
        let consumer = &mut self.consumers[key];

        f(consumer, &self.producers[consumer.producer]);
        self.flush_consumer(key, now_us);
    }

    fn with_consumers_of(
        &mut self,
        key: ProducerKey,
        now_us: i64,
        mut f: impl FnMut(&mut Consumer, &Producer),
    ) {
        // NOTE: None of them is closed in the meantime.
        for index in 0..self.producers[key].consumers.len() {
            let consumer_key = self.producers[key].consumers[index];

            self.with_consumer(consumer_key, now_us, &mut f);
        }
    }

    /// Handles the events of a Producer.
    pub(super) fn flush_producer(&mut self, key: ProducerKey, now_us: i64) {
        self.producers.unmark(key);

        while let Some(event) = self.producers.get_mut_unmarked(key).poll_event() {
            match event {
                ProducerEvent::NewRtpStream { mapped_ssrc } => {
                    self.tell_scores_to_copies(key);
                    self.with_consumers_of(key, now_us, |consumer, producer| {
                        consumer.producer_new_rtp_stream(producer, mapped_ssrc, now_us);
                    });
                }
                ProducerEvent::RtpStreamScore {
                    mapped_ssrc,
                    score,
                    previous_score,
                } => {
                    self.tell_scores_to_copies(key);
                    self.with_consumers_of(key, now_us, |consumer, producer| {
                        consumer.producer_rtp_stream_score(
                            producer,
                            mapped_ssrc,
                            score,
                            previous_score,
                            now_us,
                        );
                    });
                }
                ProducerEvent::LayerBitratesChanged => {
                    self.with_consumers_of(key, now_us, |consumer, producer| {
                        consumer.producer_layer_bitrates_changed(producer, now_us);
                    });
                }
                ProducerEvent::SendRtcpPacket(packet) => {
                    let mut compound = rtcp::CompoundPacket::default();

                    compound.push(packet);
                    self.transports[self.producers[key].transport]
                        .send_rtcp(compound.to_vec(), now_us);
                }
            }
        }

        self.schedule(
            RouterEntity::Producer(key),
            self.producers[key].next_timeout(),
        );
    }

    /// Sends the packets of a Consumer and handles its events.
    pub(super) fn flush_consumer(&mut self, key: ConsumerKey, now_us: i64) {
        self.consumers.unmark(key);

        let consumer = self.consumers.get_mut_unmarked(key);
        let transport_key = consumer.transport;
        // NOTE: Sending RTP packets does not require to flush it. If they are paced it is scheduled below.
        let transport = self.transports.get_mut_unmarked(transport_key);
        let packet_overhead = transport.packet_overhead();
        let mut has_paced_packets = false;
        let mut bitrate_distribution_needed = false;

        while let Some(event) = consumer.poll_event() {
            match event {
                ConsumerEvent::SendRtpPacket {
                    packet,
                    stream_index,
                    is_retransmission,
                } => {
                    let paced = PacedPacket {
                        consumer: key,
                        packet,
                        stream_index,
                        is_retransmission,
                    };

                    match transport.bwe.pace(
                        paced,
                        consumer.kind == MediaKind::Audio,
                        packet_overhead,
                        now_us,
                    ) {
                        Some(packet) => send_consumer_packet(
                            transport,
                            consumer,
                            packet,
                            &mut self.shared.packet_pool.borrow_mut(),
                            now_us,
                        ),
                        None => has_paced_packets = true,
                    }
                }
                ConsumerEvent::KeyFrameRequested { mapped_ssrc } => {
                    if transport.is_connected() {
                        self.producers[consumer.producer].request_key_frame(mapped_ssrc, now_us);
                    } else {
                        ms_warn_tag!(
                            Rtcp,
                            "OnConsumerKeyFrameRequested",
                            "ignoring key frame request (transport not connected)"
                        );
                    }
                }
                ConsumerEvent::NeedBitrateChange => bitrate_distribution_needed = true,
            }
        }

        if bitrate_distribution_needed {
            self.transports[transport_key].bitrate_distribution_needed = true;
        }

        let deadline_us = consumer.next_timeout();
        let was_scheduled = mem::replace(&mut consumer.is_scheduled, deadline_us.is_some());

        // NOTE: This runs for each packet sent, and there is nearly never something to wait for.
        if was_scheduled || deadline_us.is_some() {
            self.schedule(RouterEntity::Consumer(key), deadline_us);
        }

        if has_paced_packets {
            self.flush_pacer(transport_key, now_us);
            self.schedule_transport(transport_key);
        }
    }

    /// Sends the packets that were waiting for their time.
    pub(super) fn flush_pacer(&mut self, key: TransportKey, now_us: i64) {
        let transport = self.transports.get_mut_unmarked(key);

        while let Some(paced) = transport.bwe.poll_paced_packet(now_us) {
            // It may be already closed.
            if self.consumers.contains_key(paced.consumer) {
                // NOTE: Sending packets does not make it have events nor another deadline.
                let consumer = self.consumers.get_mut_unmarked(paced.consumer);

                send_consumer_packet(
                    transport,
                    consumer,
                    paced,
                    &mut self.shared.packet_pool.borrow_mut(),
                    now_us,
                );
            } else {
                self.shared.packet_pool.borrow_mut().recycle(paced.packet);
            }
        }
    }

    pub(super) fn transport_connected_changed(
        &mut self,
        key: TransportKey,
        connected: bool,
        now_us: i64,
    ) {
        if connected {
            // NOTE: Consumers are about to ask for bitrate.
            self.may_create_bwe_sender(key, now_us);

            let transport = &mut self.transports[key];
            let state = transport.state_for_bwe();

            transport.bwe.may_create_receiver(state, now_us);
        }

        for consumer_key in self.transports[key].consumers.clone() {
            self.with_consumer(consumer_key, now_us, |consumer, producer| {
                consumer.set_transport_connected(producer, connected, now_us);
            });
        }

        let transport = &mut self.transports[key];

        if connected {
            transport.media.schedule_first_rtcp(now_us);
            transport.bitrate_distribution_needed = true;
        } else {
            transport.media.next_rtcp_at_us = None;
            transport.bwe.disconnected(now_us);
        }
    }

    pub(super) fn handle_producer_timeout(&mut self, key: ProducerKey, now_us: i64) {
        if let Some(producer) = self.producers.get_mut(key) {
            producer.handle_timeout(now_us);
        }
    }

    pub(super) fn handle_consumer_timeout(&mut self, key: ConsumerKey, now_us: i64) {
        if let Some(consumer) = self.consumers.get_mut(key) {
            let transport = self.transports.get_mut_unmarked(consumer.transport);

            consumer.handle_timeout(
                transport.retransmission_limiter(consumer.kind, now_us),
                now_us,
            );
        }
    }
}

/// RTP.
impl Router {
    /// Takes a packet that the other side of the channel sends through a Producer.
    pub(super) fn send_through_producer(&mut self, key: ProducerKey, data: &[u8], now_us: i64) {
        const FUNC: &str = "HandleNotification";

        if data.len() > INCOMING_RTP_PACKET_MAX_SIZE {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "ignoring RTP packet exceeding maximum size [len:{}, max \
                 len:{INCOMING_RTP_PACKET_MAX_SIZE}]",
                data.len()
            );

            return;
        }

        let Some(packet) = Packet::parse(Packet::copy_received(data)) else {
            ms_warn_tag!(Rtp, FUNC, "received data is not a valid RTP packet");

            return;
        };
        let transport_key = self.producers[key].transport;

        self.transports[transport_key].data_received(data.len(), now_us);
        self.receive_rtp_packet(transport_key, packet, Ecn::NotEct, now_us);
    }

    pub(super) fn receive_rtp_packet(
        &mut self,
        transport_key: TransportKey,
        mut packet: Packet,
        ecn: Ecn,
        now_us: i64,
    ) {
        // NOTE: It is already being flushed or, if it is a DirectTransport, has nothing to be flushed.
        let transport = self.transports.get_mut_unmarked(transport_key);
        let ssrc = packet.ssrc();

        packet.set_extension_mapping(transport.recv_extension_mapping);

        let key = transport.rtp_listener.producer_for_packet(&packet);

        // NOTE: Its arrival must be reported even if there is no Producer, since otherwise the remote
        // side would think that the link lost it.
        transport.bwe.receive_rtp_packet(
            &packet,
            ecn,
            key.map(|key| self.producers[key].kind),
            now_us,
        );

        let Some(key) = key else {
            ms_warn_tag!(
                Rtp,
                "ReceiveRtpPacket",
                "no suitable Producer for received RTP packet [ssrc:{ssrc}, payloadType:{}]",
                packet.payload_type()
            );
            transport.recv_rtp_stream_ignored(ssrc);

            return;
        };
        let producer = &mut self.producers[key];
        // NOTE: The Producer modifies the packet.
        let len = packet.len() + transport.rtp_trailer_len();
        let payload_len = packet.payload_len();
        let estimator = transport
            .media
            .capture_time_estimators
            .get_mut(&producer.rtp_parameters.rtcp.cname);
        let (result, packet) = producer.receive_rtp_packet(packet, estimator, now_us);

        match result {
            ReceiveResult::Media => transport.media.received.update(len, payload_len, now_us),
            ReceiveResult::Retransmission => {
                transport
                    .media
                    .received_rtx
                    .update(len, payload_len, now_us);
            }
            ReceiveResult::StreamNotFound => {
                // A remote peer must not be able to make the table grow without bound.
                transport
                    .rtp_listener
                    .remove_ssrc(ssrc, &producer.rtp_parameters);
                transport.recv_rtp_stream_ignored(ssrc);
            }
        }

        // The Consumers must know about it before they are given the packet, and the events about key
        // frames refer to the current one.
        self.flush_producer(key, now_us);
        self.producers.get_mut_unmarked(key).clear_current_packet();

        if let Some(packet) = packet {
            self.forward_rtp_packet(key, packet, now_us);
        }
    }

    /// Gives the packet to the Consumers and RtpObservers of the Producer.
    fn forward_rtp_packet(&mut self, key: ProducerKey, packet: Packet, now_us: i64) {
        let packet = Rc::new(packet);

        // NOTE: None of them is closed in the meantime.
        for index in 0..self.producers[key].consumers.len() {
            let producer = &self.producers[key];
            let consumer_key = producer.consumers[index];

            self.consumers[consumer_key].send_rtp_packet(
                producer,
                &packet,
                &mut self.shared.packet_pool.borrow_mut(),
                now_us,
            );
            self.flush_consumer(consumer_key, now_us);
        }

        let producer = &self.producers[key];
        let clock_rate = producer.clock_rate(packet.ssrc());

        for observer_key in &producer.observers {
            self.rtp_observers[*observer_key]
                .inner
                .receive_packet(key, &packet, clock_rate, now_us);
        }
    }

    pub(super) fn receive_rtp_packet_failed_decryption(&mut self, key: TransportKey, ssrc: u32) {
        if let Some(producer) = self.transports[key].rtp_listener.producer_for_ssrc(ssrc) {
            self.producers[producer].receive_rtp_packet_failed_decryption(ssrc);
        }
    }
}

/// RTCP.
impl Router {
    pub(super) fn receive_rtcp_packets(
        &mut self,
        key: TransportKey,
        compound: rtcp::CompoundPacket,
        now_us: i64,
    ) {
        for packet in compound.packets {
            self.receive_rtcp_packet(key, packet, now_us);
        }
    }

    fn receive_rtcp_packet(&mut self, key: TransportKey, packet: rtcp::Packet, now_us: i64) {
        const FUNC: &str = "HandleRtcpPacket";

        match packet {
            rtcp::Packet::ReceiverReport(report) => {
                self.receive_report_blocks(key, &report.report_blocks, now_us);
            }
            rtcp::Packet::SenderReport(report) => {
                self.receive_sender_report(key, &report, now_us);

                // It also reports about the streams that we send.
                if !report.report_blocks.is_empty() {
                    self.receive_report_blocks(key, &report.report_blocks, now_us);
                }
            }
            rtcp::Packet::Pli(pli) => {
                self.receive_key_frame_request(key, pli.media_ssrc, true, now_us);
            }
            rtcp::Packet::Fir(fir) => {
                for item in fir.items {
                    self.receive_key_frame_request(key, item.ssrc, false, now_us);
                }
            }
            rtcp::Packet::Nack(nack) => {
                if let Some(consumer) = self.consumer_for_feedback(key, nack.media_ssrc) {
                    let transport = self.transports.get_mut_unmarked(key);
                    let entity = &mut self.consumers[consumer];
                    let limiter = transport.retransmission_limiter(entity.kind, now_us);

                    entity.receive_nack(&nack, limiter, now_us);
                    self.flush_consumer(consumer, now_us);
                }
            }
            rtcp::Packet::Remb(_) | rtcp::Packet::TransportWideCc(_) | rtcp::Packet::Ccfb(_) => {
                let transport = &mut self.transports[key];
                let limits =
                    |bwe: &Bwe| (bwe.max_bitrate_to_send(), bwe.is_bitrate_measured(now_us));
                let previous_limits = limits(&transport.bwe);

                transport.bwe.receive_feedback(&packet, now_us);
                // What is sent may be above them even if the available bitrate is the same.
                transport.bitrate_distribution_needed |= limits(&transport.bwe) != previous_limits;
            }
            rtcp::Packet::Bye(bye) => {
                for ssrc in bye.ssrcs {
                    let transport = &mut self.transports[key];

                    // A source that leaves expects no answer.
                    transport.media.remove_reference_time(ssrc);

                    if let Some(producer) = transport.rtp_listener.producer_for_ssrc(ssrc) {
                        self.producers[producer].receive_bye(ssrc, now_us);
                    }
                }
            }
            rtcp::Packet::Xr(xr) => self.receive_extended_reports(key, &xr, now_us),
            // NOTE: There is nothing to do with it.
            rtcp::Packet::Sdes(_) => {}
            rtcp::Packet::UnknownFeedback(_) | rtcp::Packet::Unknown(_) => {
                ms_debug_tag!(Rtcp, FUNC, "ignoring unsupported RTCP packet");
            }
        }
    }

    /// Consumer sending the media stream to which the feedback refers.
    fn consumer_for_feedback(&self, key: TransportKey, ssrc: u32) -> Option<ConsumerKey> {
        let consumer = self.transports[key].media.ssrc_consumers.get(&ssrc);

        // Those about the probation stream are legitimate.
        if consumer.is_none() && ssrc != BWE_PROBE_RTP_SSRC {
            ms_debug_tag!(
                Rtcp,
                "HandleRtcpPacket",
                "no Consumer found for received feedback packet [media ssrc:{ssrc}]"
            );
        }

        consumer.copied()
    }

    fn receive_key_frame_request(
        &mut self,
        key: TransportKey,
        ssrc: u32,
        is_pli: bool,
        now_us: i64,
    ) {
        let is_link = self.is_link(key);

        if let Some(consumer) = self.consumer_for_feedback(key, ssrc) {
            self.with_consumer(consumer, now_us, |consumer, producer| {
                consumer.receive_key_frame_request(producer, ssrc, is_pli, is_link, now_us);
            });
        }
    }

    fn receive_sender_report(
        &mut self,
        key: TransportKey,
        report: &rtcp::SenderReport,
        now_us: i64,
    ) {
        let transport = &mut self.transports[key];
        let Some(producer_key) = transport.rtp_listener.producer_for_ssrc(report.ssrc) else {
            ms_debug_tag!(
                Rtcp,
                "HandleRtcpPacket",
                "no Producer found for received Sender Report [ssrc:{}]",
                report.ssrc
            );

            return;
        };
        let producer = &mut self.producers[producer_key];
        let estimator = transport
            .media
            .capture_time_estimators
            .get_mut(&producer.rtp_parameters.rtcp.cname);

        if let Some(first) = producer.receive_sender_report(report, estimator, now_us) {
            self.with_consumers_of(producer_key, now_us, |consumer, producer| {
                consumer.producer_sender_report(producer, first, now_us);
            });
        }
    }

    fn receive_report_blocks(
        &mut self,
        key: TransportKey,
        blocks: &[rtcp::ReportBlock],
        now_us: i64,
    ) {
        let mut totals = LossTotals::default();

        for block in blocks {
            let media = &self.transports[key].media;

            if let Some(consumer) = media.ssrc_consumers.get(&block.ssrc).copied() {
                let consumer = &mut self.consumers[consumer];
                let result = consumer.receive_report_block(
                    &self.producers[consumer.producer],
                    block,
                    now_us,
                );

                totals.add(result.loss);

                if let Some(rtt_us) = result.rtt_us {
                    self.add_rtt(key, rtt_us, now_us);
                }
            } else if block.ssrc == BWE_PROBE_RTP_SSRC {
                let ntp_offset_us = self.shared.clock.ntp_offset_us();

                if let Some(sender) = &mut self.transports[key].bwe.sender {
                    let result = sender
                        .probator
                        .receive_report_block(block, now_us, ntp_offset_us);

                    totals.add(result.loss);

                    if let Some(rtt_us) = result.rtt_us {
                        self.add_rtt(key, rtt_us, now_us);
                    }
                }
            } else if let Some(consumer) = media.rtx_ssrc_consumers.get(&block.ssrc).copied() {
                totals.add(self.consumers[consumer].receive_rtx_report_block(block));
            } else {
                ms_debug_tag!(
                    Rtcp,
                    "HandleRtcpReportBlocks",
                    "no Consumer found for received report block [ssrc:{}]",
                    block.ssrc
                );
            }
        }

        if let Some(sender) = &mut self.transports[key].bwe.sender {
            sender.controller.handle_receiver_report(
                totals.lost_packets,
                totals.expected_packets,
                now_us,
            );
        }
    }

    fn receive_extended_reports(&mut self, key: TransportKey, xr: &rtcp::Xr, now_us: i64) {
        for report in &xr.reports {
            let transport = &mut self.transports[key];

            match report {
                rtcp::ExtendedReport::ReceiverReferenceTime(ntp) => {
                    if !transport.media.add_reference_time(xr.ssrc, *ntp, now_us) {
                        ms_warn_tag!(
                            Rtcp,
                            "HandleRtcpPacket",
                            "discarding received Receiver Reference Time, too many stored \
                             [ssrc:{}]",
                            xr.ssrc
                        );
                    }
                }
                rtcp::ExtendedReport::Dlrr(sub_blocks) => {
                    let own_ssrc = transport.media.rtcp_ssrc;

                    // Others answer to someone else.
                    for sub_block in sub_blocks.iter().filter(|block| block.ssrc == own_ssrc) {
                        let producer = self.transports[key].rtp_listener.producer_for_ssrc(xr.ssrc);
                        let rtt_us = match producer {
                            Some(producer) => self.producers[producer]
                                .receive_dlrr_sub_block(xr.ssrc, sub_block, now_us),
                            // The remote side may use a SSRC just for RTCP.
                            None => rtcp::round_trip_time_us(
                                Ntp::from_time_us(now_us + self.shared.clock.ntp_offset_us()),
                                sub_block.last_receiver_report,
                                sub_block.delay_since_last_receiver_report,
                            ),
                        };

                        if let Some(rtt_us) = rtt_us {
                            self.add_rtt(key, rtt_us, now_us);
                        }
                    }
                }
                rtcp::ExtendedReport::Unknown { .. } => {}
            }
        }
    }

    fn add_rtt(&mut self, key: TransportKey, rtt_us: i64, now_us: i64) {
        let calculator = &mut self.transports[key].media.rtt_calculator;

        if let Some(update) = calculator.add_rtt(rtt_us / 1000, now_us) {
            self.rtt_updated(key, update);
        }
    }

    /// Whatever stream it was measured on, it is the one of the path that all of them go through.
    fn rtt_updated(&mut self, key: TransportKey, update: crate::rtc::rtt_calculator::RttUpdate) {
        for producer in &self.transports[key].producers {
            self.producers[*producer].update_rtt(update.max_rtt_ms * 1000);
        }

        let bwe = &mut self.transports[key].bwe;
        let rtt_us = update.avg_rtt_ms * 1000;

        if let Some(sender) = &mut bwe.sender {
            sender.controller.on_rtt_update(rtt_us);
        }

        if let Some(receiver) = &mut bwe.receiver {
            receiver.on_rtt_update(rtt_us);
        }
    }

    pub(super) fn handle_media_timeout(&mut self, key: TransportKey, now_us: i64) {
        let media = &mut self.transports[key].media;
        let expired = |deadline: Option<i64>| deadline.is_some_and(|deadline| deadline <= now_us);

        if expired(media.rtt_calculator.next_timeout()) {
            if let Some(update) = media.rtt_calculator.handle_timeout(now_us) {
                self.rtt_updated(key, update);
            }
        }

        if expired(self.transports[key].media.next_rtcp_at_us) {
            self.send_periodic_rtcp(key, now_us);
            self.transports[key].media.schedule_next_rtcp(now_us);
        }
    }

    /// Reports about all streams of a Transport whose time to report has come.
    fn send_periodic_rtcp(&mut self, key: TransportKey, now_us: i64) {
        let transport = &mut self.transports[key];
        let ntp = Ntp::from_time_us(now_us + self.shared.clock.ntp_offset_us());
        let mut builder = rtcp::CompoundReportBuilder::new(
            transport.media.rtcp_ssrc,
            &transport.media.rtcp_cname,
            ntp,
            transport.media.dlrr_sub_blocks(now_us),
        );
        let mut due = false;
        let mut empty = true;

        for consumer_key in &transport.consumers {
            let consumer = &mut self.consumers[*consumer_key];

            if consumer.is_rtcp_due(now_us) {
                due = true;
                empty &= !consumer.add_sender_reports(&mut builder, now_us);
            }
        }

        if let Some(sender) = &mut transport.bwe.sender {
            let probator = &mut sender.probator;

            if probator.has_sender_report(now_us) {
                if let Some(report) =
                    probator.sender_report(now_us, self.shared.clock.ntp_offset_us())
                {
                    builder.add_sender_report(report, probator.cname());
                    empty = false;
                }
            }
        }

        for producer_key in &transport.producers {
            let producer = &mut self.producers[*producer_key];

            if !producer.is_rtcp_due(now_us) {
                continue;
            }

            let consumers = &self.consumers;

            due = true;

            for block in producer.report_blocks(now_us, |key, mapped_ssrc| {
                consumers[key].remote_fraction_lost(mapped_ssrc)
            }) {
                builder.add_report_block(block);
                empty = false;
            }
        }

        if due && empty {
            builder.add_empty_receiver_report();
        }

        let reports = builder.build();

        for ssrc in reports.answered_ssrcs {
            transport.media.remove_reference_time(ssrc);
        }

        for packet in reports.packets {
            transport.send_rtcp(packet.to_vec(), now_us);
        }
    }
}

/// Bandwidth estimation.
impl Router {
    fn may_create_bwe_sender(&mut self, key: TransportKey, now_us: i64) {
        let transport = &mut self.transports[key];
        let state = transport.state_for_bwe();

        transport.bwe.may_create_or_update_sender(state, now_us);

        // From now on they ask for bitrate instead of helping themselves.
        if transport.bwe.sender.is_some() {
            for consumer in &transport.consumers {
                self.consumers[*consumer].set_bwe_managed();
            }
        }
    }

    /// Sends the packets of the controllers and applies the bitrate they come up with.
    pub(super) fn flush_bwe(&mut self, key: TransportKey, now_us: i64) {
        loop {
            let transport = self.transports.get_mut_unmarked(key);

            if let Some(packet) = transport.bwe.poll_feedback() {
                let mut compound = rtcp::CompoundPacket::default();

                compound.push(packet);
                transport.send_rtcp(compound.to_vec(), now_us);

                continue;
            }

            let Some(event) = transport
                .bwe
                .sender
                .as_mut()
                .and_then(|sender| sender.controller.poll_event())
            else {
                break;
            };

            match event {
                SenderTransportCongestionControllerEvent::TargetBitrate(bitrate) => {
                    ms_debug_tag!(
                        Bwe,
                        "OnTargetBitrate",
                        "outgoing available bitrate [targetBitrate:{bitrate}]"
                    );
                    self.distribute_bitrate(key, now_us);
                    self.transports[key].trace_bwe();
                }
                SenderTransportCongestionControllerEvent::CongestedLink(bitrate) => {
                    self.stop_layers_that_do_not_fit(key, bitrate, now_us);
                }
                SenderTransportCongestionControllerEvent::SendProbePacket {
                    packet,
                    extensions,
                } => {
                    transport.send_probe_packet(packet, extensions, now_us);
                }
            }
        }
    }

    /// Tells the Consumers of a Transport whether its available bitrate is measured.
    fn update_bitrate_measured(&mut self, key: TransportKey, now_us: i64) {
        let transport = &self.transports[key];
        let measured = transport.bwe.is_bitrate_measured(now_us);
        let outdated: Vec<_> = transport
            .consumers
            .iter()
            .copied()
            .filter(|key| self.consumers[*key].is_bitrate_measured() != measured)
            .collect();

        for key in outdated {
            self.with_consumer(key, now_us, |consumer, producer| {
                consumer.set_bitrate_measured(producer, measured, now_us);
            });
        }
    }

    /// Distributes the available bitrate among the Consumers of a Transport.
    pub(super) fn distribute_bitrate(&mut self, key: TransportKey, now_us: i64) {
        self.update_bitrate_measured(key, now_us);

        let transport = self.transports.get_mut_unmarked(key);
        let Some(sender) = &transport.bwe.sender else {
            return;
        };
        let is_link_full = sender.controller.is_link_full(now_us);
        let may_send_more = sender.controller.may_send_more(now_us);
        let max_bitrate = transport.bwe.max_bitrate_to_send();
        // NOTE: The available bitrate includes the overhead, so the one of the streams must do it too.
        let packet_overhead = transport.packet_overhead();
        let options: Vec<_> = transport
            .consumers
            .iter()
            .map(|key| {
                let consumer = &self.consumers[*key];
                let producer = &self.producers[consumer.producer];
                let options = consumer.bitrate_options(producer, packet_overhead, now_us);
                let bitrates: Vec<_> = options
                    .options
                    .iter()
                    .map(|option| option.bitrate)
                    .collect();

                (*key, options, bitrates)
            })
            .collect();
        let candidates: Vec<_> = options
            .iter()
            .map(|(key, options, bitrates)| AllocationCandidate {
                id: self.consumers[*key].id(),
                weight: self.consumers[*key].bitrate_weight(),
                options: bitrates,
                current_option: options.current_option,
                is_sending: options.is_sending,
                can_keep_sending: options.can_keep_sending,
                must_keep_sending: options.is_all_or_nothing
                    && !options.is_stopped
                    && !is_link_full,
                may_resume: options.is_stopped && may_send_more,
                is_all_or_nothing: options.is_all_or_nothing,
            })
            .collect();
        let changes = transport.bwe.allocator.distribute(
            sender.controller.available_bitrate(),
            sender.controller.estimated_bitrate(),
            max_bitrate,
            &candidates,
            now_us,
        );

        for (candidate, option) in changes {
            let (consumer, options, _) = &options[candidate];
            let option = options.options[option];

            self.with_consumer(*consumer, now_us, |consumer, producer| {
                consumer.set_bitrate_option(producer, option, now_us);
            });
        }

        self.update_desired_bitrate(key, now_us);
    }

    /// A Consumer that must switch to a lower spatial layer sends the current one until there is a key
    /// frame of the other. If the capacity of the link falls, that keeps its queue full, so the key
    /// frames are also lost and the switch takes seconds. Meanwhile nothing can be watched, so it is
    /// better not to send it.
    fn stop_layers_that_do_not_fit(&mut self, key: TransportKey, link_bitrate: i64, now_us: i64) {
        let transport = &self.transports[key];
        let packet_overhead = transport.packet_overhead();
        let mut bitrate = 0;
        let mut kept_bitrate = 0;
        let mut switching = Vec::new();

        for key in &transport.consumers {
            let consumer = &self.consumers[*key];
            let producer = &self.producers[consumer.producer];

            if let Some(layer_bitrate) =
                consumer.bitrate_until_switch(producer, packet_overhead, now_us)
            {
                bitrate += layer_bitrate;
                switching.push(*key);
            } else {
                let options = consumer.bitrate_options(producer, packet_overhead, now_us);
                let layer_bitrate = options
                    .current_option
                    .map_or(0, |option| options.options[option].bitrate);

                bitrate += layer_bitrate;

                if transport.bwe.allocator.is_kept(consumer.id()) {
                    kept_bitrate = layer_bitrate;
                }
            }
        }

        // Nothing goes through, not even the key frames, so there is nothing to gain. Once it is over the
        // current layers can go on.
        let is_outage = link_bitrate < bitrate / OUTAGE_BITRATE_RATIO;

        if bitrate <= link_bitrate || is_outage || switching.is_empty() {
            return;
        }

        // What is taken in excess goes first.
        if kept_bitrate > 0 {
            let transport = self.transports.get_mut_unmarked(key);

            transport.bwe.allocator.stop_keeping(now_us);
            transport.bitrate_distribution_needed = true;
        }

        if bitrate - kept_bitrate > link_bitrate {
            for key in switching {
                self.consumers.get_mut_unmarked(key).stop_until_switch();
            }
        }
    }

    /// The desired bitrate is otherwise updated only along with the available one or if some Consumer
    /// asks for it, so it may be the one before any media was sent. That is 0, which does not limit the
    /// probing at all.
    pub(super) fn may_update_desired_bitrate(&mut self, key: TransportKey, now_us: i64) {
        if self.transports[key]
            .bwe
            .sender
            .as_ref()
            .is_some_and(|sender| sender.controller.is_time_for_alr_probe(now_us))
        {
            self.update_desired_bitrate(key, now_us);
        }
    }

    fn update_desired_bitrate(&mut self, key: TransportKey, now_us: i64) {
        let packet_overhead = self.transports[key].packet_overhead();
        let desired_bitrate = self.transports[key]
            .consumers
            .iter()
            .map(|key| {
                let consumer = &self.consumers[*key];

                consumer.desired_bitrate(
                    &self.producers[consumer.producer],
                    packet_overhead,
                    now_us,
                )
            })
            .sum();
        let bwe = &mut self.transports[key].bwe;

        bwe.outgoing_desired_bitrate = desired_bitrate;

        if let Some(sender) = &mut bwe.sender {
            sender
                .controller
                .set_desired_bitrate(desired_bitrate, now_us);
        }
    }
}

fn send_consumer_packet(
    transport: &mut Transport,
    consumer: &mut Consumer,
    mut paced: PacedPacket,
    pool: &mut PacketPool,
    now_us: i64,
) {
    let payload_len = paced.packet.payload_len();
    let outcome = transport.send_consumer_packet(
        consumer,
        &mut paced.packet,
        paced.is_retransmission,
        now_us,
    );

    pool.recycle(paced.packet);

    if matches!(outcome, SendOutcome::SocketFailed(_)) {
        consumer.packet_discarded_on_send(paced.stream_index, payload_len);
    }
}

/// Event types given by an `enableTraceEvent()` request, without the repeated ones.
pub(super) fn trace_events<T: PartialEq>(events: Vec<T>) -> Vec<T> {
    let mut unique_events = Vec::new();

    for event in events {
        if !unique_events.contains(&event) {
            unique_events.push(event);
        }
    }

    unique_events
}

#[cfg(test)]
mod tests;
