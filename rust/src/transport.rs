//! A transport connects an endpoint with a mediasoup router and enables transmission of media
//! in both directions by means of [`Producer`], [`Consumer`], [`DataProducer`] and
//! [`DataConsumer`] instances created on it.
//!
//! mediasoup implements the following transports:
//! * [`WebRtcTransport`](crate::webrtc_transport::WebRtcTransport)
//! * [`PlainTransport`](crate::plain_transport::PlainTransport)
//! * [`PipeTransport`](crate::pipe_transport::PipeTransport)
//! * [`DirectTransport`](crate::direct_transport::DirectTransport)

use crate::channel::{expect_response, Channel, SubscriptionHandler};
use crate::consumer::Consumer;
use crate::data_consumer::DataConsumer;
use crate::data_producer::DataProducer;
use crate::producer::Producer;
use crate::protocol_conversions;
use crate::router::Router;
use crate::utils::generate_cname;
use crate::webrtc_server::WebRtcServer;
use async_executor::Executor;
use async_trait::async_trait;
use event_listener_primitives::{Bag, BagOnce, HandlerId};
use log::{debug, error, warn};
use mediasoup_worker::ortc;
use mediasoup_worker::protocol::*;
use mediasoup_worker::types::{
    AppData, ConsumeDataError, ConsumeError, ConsumerId, ConsumerOptions, ConsumerType,
    DataConsumerId, DataConsumerOptions, DataConsumerType, DataProducerId, DataProducerOptions,
    DataProducerType, MediaKind, ProduceDataError, ProduceError, ProducerId, ProducerOptions,
    RequestError, RtpEncodingParameters, SctpNegotiatedCapabilities, SctpParameters, SctpState,
    SctpStreamParameters, Stats, TransportId, TransportTraceEventData, TransportTraceEventType,
    TransportType,
};
use parking_lot::Mutex;
use std::any::Any;
use std::fmt::{self, Debug};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

/// A transport connects an endpoint with a mediasoup router and enables transmission of media in
/// both directions by means of [`Producer`], [`Consumer`], [`DataProducer`] and [`DataConsumer`]
/// instances created on it.
///
/// mediasoup implements the following transports:
/// * [`WebRtcTransport`](crate::webrtc_transport::WebRtcTransport)
/// * [`PlainTransport`](crate::plain_transport::PlainTransport)
/// * [`PipeTransport`](crate::pipe_transport::PipeTransport)
/// * [`DirectTransport`](crate::direct_transport::DirectTransport)
///
/// For additional methods see [`TransportGeneric`].
#[async_trait]
pub trait Transport: Debug + Send + Sync {
    /// Transport id.
    #[must_use]
    fn id(&self) -> TransportId;

    /// Custom application data.
    #[must_use]
    fn app_data(&self) -> &AppData;

    /// Whether the transport is closed.
    #[must_use]
    fn closed(&self) -> bool;

    /// Returns current stats of the transport.
    async fn get_stats(&self) -> Result<Vec<Stats>, RequestError>;

    /// Instructs the router to receive audio or video RTP (or SRTP depending on the transport).
    /// This is the way to inject media into mediasoup.
    ///
    /// Transport will be kept alive as long as at least one producer instance is alive.
    ///
    /// # Notes on usage
    /// Check the [RTP Parameters and Capabilities](https://mediasoup.org/documentation/v3/mediasoup/rtp-parameters-and-capabilities/)
    /// section for more details (TypeScript-oriented, but concepts apply here as well).
    async fn produce(&self, producer_options: ProducerOptions) -> Result<Producer, ProduceError>;

    /// Instructs the router to receive data messages. Those messages can be delivered by an
    /// endpoint via SCTP protocol (AKA [`DataChannel`](https://developer.mozilla.org/en-US/docs/Web/API/RTCDataChannel)
    /// in WebRTC) or can be directly sent from the Rust application if the transport is a
    /// [`DirectTransport`](crate::direct_transport::DirectTransport).
    ///
    /// Transport will be kept alive as long as at least one data producer instance is alive.
    async fn produce_data(
        &self,
        data_producer_options: DataProducerOptions,
    ) -> Result<DataProducer, ProduceDataError>;

    /// Instructs the router to send data messages to the endpoint via SCTP protocol (AKA
    /// [`DataChannel`](https://developer.mozilla.org/en-US/docs/Web/API/RTCDataChannel) in WebRTC)
    /// or directly to the Rust process if the transport is a
    /// [`DirectTransport`](crate::direct_transport::DirectTransport).
    ///
    /// Transport will be kept alive as long as at least one data consumer instance is alive.
    async fn consume_data(
        &self,
        data_consumer_options: DataConsumerOptions,
    ) -> Result<DataConsumer, ConsumeDataError>;

    /// Instructs the transport to emit "trace" events. For monitoring purposes. Use with caution.
    async fn enable_trace_event(
        &self,
        types: Vec<TransportTraceEventType>,
    ) -> Result<(), RequestError>;

    /// Callback is called when a new producer is created.
    fn on_new_producer(
        &self,
        callback: Arc<dyn Fn(&Producer) + Send + Sync + 'static>,
    ) -> HandlerId;

    /// Callback is called when a new consumer is created.
    fn on_new_consumer(
        &self,
        callback: Arc<dyn Fn(&Consumer) + Send + Sync + 'static>,
    ) -> HandlerId;

    /// Callback is called when a new data producer is created.
    fn on_new_data_producer(
        &self,
        callback: Arc<dyn Fn(&DataProducer) + Send + Sync + 'static>,
    ) -> HandlerId;

    /// Callback is called when a new data consumer is created.
    fn on_new_data_consumer(
        &self,
        callback: Arc<dyn Fn(&DataConsumer) + Send + Sync + 'static>,
    ) -> HandlerId;

    /// See [`Transport::enable_trace_event()`]
    fn on_trace(
        &self,
        callback: Arc<dyn Fn(&TransportTraceEventData) + Send + Sync + 'static>,
    ) -> HandlerId;

    /// Callback is called when the router this transport belongs to is closed for whatever reason.
    /// The transport itself is also closed. `on_transport_close` callbacks are also called on all
    /// its producers and consumers.
    fn on_router_close(&self, callback: Box<dyn FnOnce() + Send + 'static>) -> HandlerId;

    /// Callback is called when the router is closed for whatever reason.
    ///
    /// NOTE: Callback will be called in place if transport is already closed.
    fn on_close(&self, callback: Box<dyn FnOnce() + Send + 'static>) -> HandlerId;
}

/// Transport methods used by the Producers, Consumers, DataProducers and DataConsumers of the
/// transport.
pub(crate) trait TransportChildren: Transport {
    /// Callback is called when the transport is closed for whatever reason, before the
    /// `router_close`, `webrtc_server_close` and `close` callbacks. It is used by the Producers,
    /// Consumers, DataProducers and DataConsumers of the transport to close themselves.
    ///
    /// NOTE: Callback will be called in place if transport is already closed.
    fn on_children_close(&self, callback: Box<dyn FnOnce() + Send + 'static>) -> HandlerId;
}

/// Generic transport trait with methods available on all transports in addition to [`Transport`].
#[async_trait]
pub trait TransportGeneric: Transport + Clone + 'static {
    /// Dump data structure specific to each transport.
    #[doc(hidden)]
    type Dump: Debug + 'static;

    /// Dump Transport.
    async fn dump(&self) -> Result<Self::Dump, RequestError>;
}

/// SCTP stream id in use by a data consumer, which is released when dropped.
pub(crate) struct SctpStreamId {
    id: u16,
    used: Arc<Mutex<Vec<bool>>>,
}

impl Drop for SctpStreamId {
    fn drop(&mut self) {
        if let Some(used) = self.used.lock().get_mut(usize::from(self.id)) {
            *used = false;
        }
    }
}

/// Callbacks that all transports have.
#[derive(Default)]
#[allow(clippy::type_complexity)]
pub(crate) struct Handlers {
    new_producer: Bag<Arc<dyn Fn(&Producer) + Send + Sync>, Producer>,
    new_consumer: Bag<Arc<dyn Fn(&Consumer) + Send + Sync>, Consumer>,
    new_data_producer: Bag<Arc<dyn Fn(&DataProducer) + Send + Sync>, DataProducer>,
    new_data_consumer: Bag<Arc<dyn Fn(&DataConsumer) + Send + Sync>, DataConsumer>,
    pub(crate) sctp_state_change: Bag<Arc<dyn Fn(SctpState) + Send + Sync>>,
    trace: Bag<Arc<dyn Fn(&TransportTraceEventData) + Send + Sync>, TransportTraceEventData>,
    router_close: BagOnce<Box<dyn FnOnce() + Send>>,
    /// Closes the Producers, Consumers, DataProducers and DataConsumers of the transport, before
    /// the user is notified.
    children_close: BagOnce<Box<dyn FnOnce() + Send>>,
    close: BagOnce<Box<dyn FnOnce() + Send>>,
}

/// SCTP data of a transport, as received when it was created and updated by later notifications.
pub(crate) struct SctpData {
    pub(crate) parameters: Option<SctpParameters>,
    pub(crate) state: Mutex<Option<SctpState>>,
    /// Only known once the SCTP association is connected.
    pub(crate) negotiated_capabilities: Mutex<Option<SctpNegotiatedCapabilities>>,
}

impl SctpData {
    pub(crate) fn new(parameters: Option<SctpParameters>, state: Option<SctpState>) -> Self {
        Self {
            parameters,
            state: Mutex::new(state),
            negotiated_capabilities: Mutex::new(None),
        }
    }
}

/// What is specific of each type of transport.
pub(crate) trait TransportState: Send + Sync + 'static {
    const TYPE: TransportType;

    /// Handles a notification that not all transports have. Returns false if it is unknown.
    fn handle_notification(&self, notification: &WorkerNotification) -> bool;

    /// Called when the transport is closed, before closing its children.
    fn handle_closed(&self) {}
}

/// What the notifications of the worker update.
pub(crate) struct Shared<S> {
    pub(crate) handlers: Handlers,
    pub(crate) sctp: SctpData,
    pub(crate) state: S,
}

impl<S: TransportState> Shared<S> {
    fn handle_notification(&self, notification: &WorkerNotification) {
        match notification {
            WorkerNotification::TransportSctpStateChange { sctp_state } => {
                self.sctp.state.lock().replace(*sctp_state);

                self.handlers.sctp_state_change.call(|callback| {
                    callback(*sctp_state);
                });
            }
            WorkerNotification::TransportSctpNegotiatedCapabilities {
                negotiated_capabilities,
            } => {
                self.sctp
                    .negotiated_capabilities
                    .lock()
                    .replace(*negotiated_capabilities);
            }
            WorkerNotification::TransportTrace(trace) => {
                self.handlers.trace.call_simple(trace);
            }
            notification => {
                if !self.state.handle_notification(notification) {
                    error!("ignoring unknown notification");
                }
            }
        }
    }
}

/// Options to create the [`Inner`] of a transport.
pub(crate) struct InnerOptions<S> {
    pub(crate) id: TransportId,
    pub(crate) executor: Arc<Executor<'static>>,
    pub(crate) channel: Channel,
    pub(crate) enable_bwe: bool,
    pub(crate) app_data: AppData,
    pub(crate) webrtc_server: Option<WebRtcServer>,
    pub(crate) router: Router,
    pub(crate) sctp: SctpData,
    pub(crate) state: S,
}

pub(crate) struct Inner<S: TransportState> {
    pub(crate) id: TransportId,
    next_mid_for_consumers: AtomicUsize,
    pub(crate) used_sctp_stream_ids: Arc<Mutex<Vec<bool>>>,
    next_sctp_stream_id: Mutex<u16>,
    cname_for_producers: Mutex<Option<String>>,
    executor: Arc<Executor<'static>>,
    pub(crate) channel: Channel,
    pub(crate) shared: Arc<Shared<S>>,
    enable_bwe: bool,
    app_data: AppData,
    /// Make sure WebRTC server is not dropped until this transport is not dropped. Just used by
    /// WebRTC transports.
    pub(crate) webrtc_server: Option<WebRtcServer>,
    /// Make sure router is not dropped until this transport is not dropped
    router: Router,
    closed: AtomicBool,
    /// Drop subscription to transport-specific notifications when transport itself is dropped
    _subscription_handler: Mutex<Option<SubscriptionHandler>>,
    /// Subscriptions to the closure of the parents of this transport.
    parent_close_handlers: Mutex<Vec<HandlerId>>,
}

impl<S: TransportState> Drop for Inner<S> {
    fn drop(&mut self) {
        debug!("drop()");

        self.close(true);
    }
}

impl<S: TransportState> Inner<S> {
    pub(crate) fn new(options: InnerOptions<S>) -> Arc<Self> {
        debug!("new()");

        let InnerOptions {
            id,
            executor,
            channel,
            enable_bwe,
            app_data,
            webrtc_server,
            router,
            sctp,
            state,
        } = options;
        let shared = Arc::new(Shared {
            handlers: Handlers::default(),
            sctp,
            state,
        });
        let subscription_handler = channel.subscribe_to_notifications(id.into(), {
            let shared = Arc::clone(&shared);

            move |notification| shared.handle_notification(notification)
        });
        // NOTE: 65535 is the maximum number of streams in a SCTP association. A direct transport
        // never consumes data over SCTP, so it has none.
        let num_sctp_streams = if S::TYPE == TransportType::Direct {
            0
        } else {
            65535
        };
        let inner = Arc::new(Self {
            id,
            next_mid_for_consumers: AtomicUsize::default(),
            used_sctp_stream_ids: Arc::new(Mutex::new(vec![false; num_sctp_streams])),
            next_sctp_stream_id: Mutex::new(0),
            cname_for_producers: Mutex::new(None),
            executor,
            channel,
            shared,
            enable_bwe,
            app_data,
            webrtc_server,
            router,
            closed: AtomicBool::new(false),
            _subscription_handler: Mutex::new(subscription_handler),
            parent_close_handlers: Mutex::default(),
        });

        // NOTE: The callback is called in place if the router is already closed.
        let on_router_close_handler = inner.router.on_children_close({
            let inner_weak = Arc::downgrade(&inner);

            move || {
                if let Some(inner) = inner_weak.upgrade() {
                    inner.close_with_event(false, || {
                        inner.shared.handlers.router_close.call_simple();
                    });
                }
            }
        });

        inner.keep_parent_close_handler(on_router_close_handler);

        inner
    }

    /// Keeps the subscription to the closure of a parent until this transport is dropped.
    pub(crate) fn keep_parent_close_handler(&self, handler_id: HandlerId) {
        self.parent_close_handlers.lock().push(handler_id);
    }

    pub(crate) fn close(&self, close_request: bool) {
        self.close_with_event(close_request, || {});
    }

    /// Same as `close()`, but calls `emit_event` once it is closed, after closing its children
    /// and before the `close` handlers, so that the event that closes it sees it and its
    /// children closed and comes first.
    pub(crate) fn close_with_event(&self, close_request: bool, emit_event: impl FnOnce()) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            debug!("close()");

            let Shared {
                handlers,
                sctp,
                state,
            } = &*self.shared;

            state.handle_closed();

            if let Some(sctp_state) = sctp.state.lock().as_mut() {
                *sctp_state = SctpState::Closed;
            }

            handlers.children_close.call_simple();

            emit_event();

            handlers.close.call_simple();

            if close_request {
                let pending_request = self.channel.send_request(
                    RequestBody::RouterCloseTransport(TransportIdRequest {
                        transport_id: self.id.to_string(),
                    }),
                    self.router.id(),
                );

                self.executor
                    .spawn(async move {
                        match Channel::wait_for_response(pending_request).await {
                            Err(RequestError::ChannelClosed) => {
                                debug!("transport closing failed on drop: Channel already closed");
                            }
                            Err(error) => {
                                error!("transport closing failed on drop: {}", error);
                            }
                            Ok(_) => {}
                        }
                    })
                    .detach();
            }
        }
    }

    /// To implement `Debug` in the transport with the given name.
    pub(crate) fn fmt(&self, name: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(name)
            .field("id", &self.id)
            .field("next_mid_for_consumers", &self.next_mid_for_consumers)
            .field("cname_for_producers", &self.cname_for_producers)
            .field("router", &self.router)
            .field("closed", &self.closed)
            .finish()
    }
}

#[async_trait]
impl<T: TransportImpl> Transport for T {
    fn id(&self) -> TransportId {
        self.inner().id
    }

    fn app_data(&self) -> &AppData {
        &self.inner().app_data
    }

    fn closed(&self) -> bool {
        self.inner().closed.load(Ordering::SeqCst)
    }

    async fn get_stats(&self) -> Result<Vec<Stats>, RequestError> {
        debug!("get_stats()");

        self.get_stats_impl().await
    }

    async fn produce(&self, producer_options: ProducerOptions) -> Result<Producer, ProduceError> {
        debug!("produce()");

        let producer = self.produce_impl(producer_options).await?;

        self.handlers().new_producer.call_simple(&producer);

        Ok(producer)
    }

    async fn produce_data(
        &self,
        data_producer_options: DataProducerOptions,
    ) -> Result<DataProducer, ProduceDataError> {
        debug!("produce_data()");

        let data_producer = self.produce_data_impl(data_producer_options).await?;

        self.handlers()
            .new_data_producer
            .call_simple(&data_producer);

        Ok(data_producer)
    }

    async fn consume_data(
        &self,
        data_consumer_options: DataConsumerOptions,
    ) -> Result<DataConsumer, ConsumeDataError> {
        debug!("consume_data()");

        let data_consumer = self.consume_data_impl(data_consumer_options).await?;

        self.handlers()
            .new_data_consumer
            .call_simple(&data_consumer);

        Ok(data_consumer)
    }

    async fn enable_trace_event(
        &self,
        types: Vec<TransportTraceEventType>,
    ) -> Result<(), RequestError> {
        debug!("enable_trace_event()");

        self.enable_trace_event_impl(types).await
    }

    fn on_new_producer(
        &self,
        callback: Arc<dyn Fn(&Producer) + Send + Sync + 'static>,
    ) -> HandlerId {
        self.handlers().new_producer.add(callback)
    }

    fn on_new_consumer(
        &self,
        callback: Arc<dyn Fn(&Consumer) + Send + Sync + 'static>,
    ) -> HandlerId {
        self.handlers().new_consumer.add(callback)
    }

    fn on_new_data_producer(
        &self,
        callback: Arc<dyn Fn(&DataProducer) + Send + Sync + 'static>,
    ) -> HandlerId {
        self.handlers().new_data_producer.add(callback)
    }

    fn on_new_data_consumer(
        &self,
        callback: Arc<dyn Fn(&DataConsumer) + Send + Sync + 'static>,
    ) -> HandlerId {
        self.handlers().new_data_consumer.add(callback)
    }

    fn on_trace(
        &self,
        callback: Arc<dyn Fn(&TransportTraceEventData) + Send + Sync + 'static>,
    ) -> HandlerId {
        self.handlers().trace.add(callback)
    }

    fn on_router_close(&self, callback: Box<dyn FnOnce() + Send + 'static>) -> HandlerId {
        self.handlers().router_close.add(callback)
    }

    fn on_close(&self, callback: Box<dyn FnOnce() + Send + 'static>) -> HandlerId {
        let handler_id = self.handlers().close.add(callback);
        if self.inner().closed.load(Ordering::Relaxed) {
            self.handlers().close.call_simple();
        }
        handler_id
    }
}

impl<T: TransportImpl> TransportChildren for T {
    fn on_children_close(&self, callback: Box<dyn FnOnce() + Send + 'static>) -> HandlerId {
        let handler_id = self.handlers().children_close.add(callback);
        if self.inner().closed.load(Ordering::Relaxed) {
            self.handlers().children_close.call_simple();
        }
        handler_id
    }
}

/// Implemented by each transport, whose [`Transport`] implementation is the same one.
#[async_trait]
pub(crate) trait TransportImpl: Debug + Clone + Send + Sync + 'static {
    type State: TransportState;

    fn inner(&self) -> &Arc<Inner<Self::State>>;

    fn handlers(&self) -> &Handlers {
        &self.inner().shared.handlers
    }

    fn router(&self) -> &Router {
        &self.inner().router
    }

    fn channel(&self) -> &Channel {
        &self.inner().channel
    }

    fn executor(&self) -> &Arc<Executor<'static>> {
        &self.inner().executor
    }

    fn allocate_sctp_stream_id(&self) -> Option<SctpStreamId> {
        // The remote side may use the same connection for its data producers, and a WebRTC data channel
        // takes the stream in both directions.
        let producer_stream_ids = self
            .router()
            .transport_data_producers(self.id())
            .into_iter()
            .filter_map(|data_producer| Some(data_producer.sctp_stream_parameters()?.stream_id))
            .collect::<Vec<_>>();
        let mut used = self.inner().used_sctp_stream_ids.lock();
        let mut next_guard = self.inner().next_sctp_stream_id.lock();

        let negotiated_capabilities = *self.inner().shared.sctp.negotiated_capabilities.lock();

        // Do not exceed the negotiated limit.
        if let Some(max) = negotiated_capabilities.map(|caps| caps.negotiated_max_outbound_streams)
        {
            if *next_guard >= max {
                warn!(
                    "SCTP next stream id exceeds negotiated max outbound streams, resetting to 0"
                );
                *next_guard = 0;
            }
        }

        let len = used.len();
        let start = *next_guard as usize;

        for i in 0..len {
            let candidate = (start + i) % len;
            if let Some(is_used) = used.get_mut(candidate) {
                let candidate = candidate as u16;

                if !*is_used && !producer_stream_ids.contains(&candidate) {
                    *is_used = true;

                    *next_guard = candidate.wrapping_add(1);

                    return Some(SctpStreamId {
                        id: candidate,
                        used: Arc::clone(&self.inner().used_sctp_stream_ids),
                    });
                }
            }
        }

        None
    }

    async fn dump_impl(&self) -> Result<ResponseData, RequestError> {
        self.channel()
            .request(RequestBody::TransportDump, self.id())
            .await
    }

    async fn get_stats_impl(&self) -> Result<Vec<Stats>, RequestError> {
        let response = self
            .channel()
            .request(RequestBody::TransportGetStats, self.id())
            .await?;

        Ok(expect_response!(response, ResponseData::Stats(stats) => stats))
    }

    async fn set_max_incoming_bitrate_impl(&self, bitrate: u64) -> Result<(), RequestError> {
        self.channel()
            .request(
                RequestBody::TransportSetMaxIncomingBitrate(BitrateRequest { bitrate }),
                self.id(),
            )
            .await?;

        Ok(())
    }

    async fn set_max_outgoing_bitrate_impl(&self, bitrate: u64) -> Result<(), RequestError> {
        self.channel()
            .request(
                RequestBody::TransportSetMaxOutgoingBitrate(BitrateRequest { bitrate }),
                self.id(),
            )
            .await?;

        Ok(())
    }

    async fn enable_trace_event_impl(
        &self,
        types: Vec<TransportTraceEventType>,
    ) -> Result<(), RequestError> {
        self.channel()
            .request(
                RequestBody::TransportEnableTraceEvent(EnableTraceEventRequest { events: types }),
                self.id(),
            )
            .await?;

        Ok(())
    }

    async fn set_min_outgoing_bitrate_impl(&self, bitrate: u64) -> Result<(), RequestError> {
        self.channel()
            .request(
                RequestBody::TransportSetMinOutgoingBitrate(BitrateRequest { bitrate }),
                self.id(),
            )
            .await?;

        Ok(())
    }

    async fn produce_impl(
        &self,
        producer_options: ProducerOptions,
    ) -> Result<Producer, ProduceError> {
        if let Some(id) = &producer_options.id {
            if self.router().has_producer(id) {
                return Err(ProduceError::AlreadyExists(*id));
            }
        }

        let ProducerOptions {
            id,
            kind,
            mut rtp_parameters,
            paused,
            key_frame_request_delay,
            enable_mediasoup_packet_id_header_extension,
            app_data,
            ..
        } = producer_options;

        ortc::validate_and_normalize_rtp_parameters(&mut rtp_parameters)
            .map_err(ProduceError::IncorrectRtpParameters)?;

        if rtp_parameters.encodings.is_empty() {
            rtp_parameters
                .encodings
                .push(RtpEncodingParameters::default());
        }

        // A transport that doesn't run bandwidth estimation must not negotiate it, so whatever was
        // given for it is dropped rather than honoured.
        if !self.inner().enable_bwe {
            ortc::disable_bwe_in_rtp_parameters(&mut rtp_parameters);
        }

        // Don't do this in PipeTransports since there we must keep CNAME value in each Producer.
        if Self::State::TYPE != TransportType::Pipe {
            let mut cname_for_producers = self.inner().cname_for_producers.lock();
            if let Some(cname_for_producers) = cname_for_producers.as_ref() {
                rtp_parameters.rtcp.cname = Some(cname_for_producers.clone());
            } else if let Some(cname) = rtp_parameters.rtcp.cname.as_ref() {
                // If CNAME is given and we don't have yet a CNAME for Producers in this
                // Transport, take it.
                cname_for_producers.replace(cname.clone());
            } else {
                // Otherwise if we don't have yet a CNAME for Producers and the RTP parameters
                // do not include CNAME, create a random one.
                let cname = generate_cname();
                cname_for_producers.replace(cname.clone());

                // Override Producer's CNAME.
                rtp_parameters.rtcp.cname = Some(cname);
            }
        }
        // In a PipeTransport, give a random CNAME to a Producer that comes without one. Its own
        // one, since a CNAME shared with the other Producers without CNAME would tell the worker
        // that they all come from a same sender and share its clock.
        else if rtp_parameters.rtcp.cname.is_none() {
            rtp_parameters.rtcp.cname = Some(generate_cname());
        }

        let router_rtp_capabilities = self.router().rtp_capabilities();

        let rtp_mapping = ortc::get_producer_rtp_parameters_mapping(
            &mut rtp_parameters,
            &router_rtp_capabilities,
        )
        .map_err(ProduceError::FailedRtpParametersMapping)?;

        let consumable_rtp_parameters = ortc::get_consumable_rtp_parameters(
            kind,
            &rtp_parameters,
            &router_rtp_capabilities,
            &rtp_mapping,
        );

        let producer_id = id.unwrap_or_else(ProducerId::new);

        let _buffer_guard = self.channel().buffer_messages_for(producer_id.into());

        let response = self
            .channel()
            .request(
                RequestBody::TransportProduce(Box::new(TransportProduceRequest {
                    producer_id: producer_id.to_string(),
                    kind,
                    rtp_parameters: protocol_conversions::rtp_parameters(&rtp_parameters),
                    rtp_mapping,
                    paused,
                    key_frame_request_delay,
                    enable_mediasoup_packet_id_header_extension,
                })),
                self.id(),
            )
            .await
            .map_err(ProduceError::Request)?;
        let r#type =
            expect_response!(response, ResponseData::TransportProduce { r#type } => r#type);

        let producer_fut = Producer::new(
            producer_id,
            kind,
            r#type,
            rtp_parameters,
            consumable_rtp_parameters,
            paused,
            Arc::clone(self.executor()),
            self.channel().clone(),
            app_data,
            Arc::new(self.clone()),
            Self::State::TYPE == TransportType::Direct,
        );

        Ok(producer_fut.await)
    }

    async fn consume_impl(
        &self,
        consumer_options: ConsumerOptions,
        rtx: bool,
    ) -> Result<Consumer, ConsumeError> {
        let ConsumerOptions {
            producer_id,
            rtp_capabilities,
            paused,
            mid,
            preferred_layers,
            enable_rtx,
            ignore_dtx,
            pipe,
            app_data,
            ..
        } = consumer_options;
        ortc::validate_rtp_capabilities(&rtp_capabilities)
            .map_err(ConsumeError::FailedRtpCapabilitiesValidation)?;

        let producer = match self.router().get_producer(&producer_id) {
            Some(producer) => producer,
            None => {
                return Err(ConsumeError::ProducerNotFound(producer_id));
            }
        };

        let enable_rtx = enable_rtx.unwrap_or(producer.kind() == MediaKind::Video);

        let rtp_parameters = if Self::State::TYPE == TransportType::Pipe {
            ortc::get_pipe_consumer_rtp_parameters(producer.consumable_rtp_parameters(), rtx)
        } else {
            let mid = mid.filter(|mid| !mid.is_empty());
            let enable_mid = !pipe || mid.is_some();
            let mut rtp_parameters = ortc::get_consumer_rtp_parameters(
                producer.consumable_rtp_parameters(),
                &rtp_capabilities,
                pipe,
                enable_mid,
                enable_rtx,
                self.inner().enable_bwe,
            )
            .map_err(ConsumeError::BadConsumerRtpParameters)?;

            // Set MID. A pipe consumer only gets one if given.
            rtp_parameters.mid = mid.or_else(|| {
                if !enable_mid {
                    return None;
                }

                // The remote side may use the same connection for its producers.
                let used_mids = self
                    .router()
                    .transport_producers(self.id())
                    .into_iter()
                    .filter_map(|producer| producer.rtp_parameters().mid.clone())
                    .collect::<Vec<_>>();

                loop {
                    // We use up to 8 bytes for MID (string).
                    let next_mid_for_consumers = self
                        .inner()
                        .next_mid_for_consumers
                        .fetch_add(1, Ordering::Relaxed);
                    let mid = format!("{}", next_mid_for_consumers % 100_000_000);

                    if !used_mids.contains(&mid) {
                        return Some(mid);
                    }
                }
            });

            rtp_parameters
        };

        let codecs_mapping = if Self::State::TYPE == TransportType::Pipe {
            Vec::new()
        } else {
            ortc::get_consumer_rtp_codecs_mapping(
                producer.consumable_rtp_parameters(),
                &rtp_capabilities,
            )
        };
        let consumer_id = ConsumerId::new();

        let r#type = if Self::State::TYPE == TransportType::Pipe || pipe {
            ConsumerType::Pipe
        } else {
            producer.r#type().into()
        };

        let _buffer_guard = self.channel().buffer_messages_for(consumer_id.into());

        let response = self
            .channel()
            .request(
                RequestBody::TransportConsume(Box::new(TransportConsumeRequest {
                    consumer_id: consumer_id.to_string(),
                    producer_id: producer.id().to_string(),
                    kind: producer.kind(),
                    rtp_parameters: protocol_conversions::rtp_parameters(&rtp_parameters),
                    r#type,
                    consumable_rtp_encodings: producer
                        .consumable_rtp_parameters()
                        .encodings
                        .clone(),
                    paused,
                    preferred_layers,
                    ignore_dtx,
                    codecs_mapping,
                })),
                self.id(),
            )
            .await
            .map_err(ConsumeError::Request)?;
        let TransportConsumeResponse {
            paused,
            producer_paused,
            score,
            preferred_layers,
        } = expect_response!(response, ResponseData::TransportConsume(response) => response);

        let consumer = Consumer::new(
            consumer_id,
            producer,
            r#type,
            rtp_parameters,
            paused,
            Arc::clone(self.executor()),
            self.channel().clone(),
            producer_paused,
            score,
            preferred_layers,
            app_data,
            Arc::new(self.clone()),
        );

        self.handlers().new_consumer.call_simple(&consumer);

        Ok(consumer)
    }

    async fn produce_data_impl(
        &self,
        data_producer_options: DataProducerOptions,
    ) -> Result<DataProducer, ProduceDataError> {
        if let Some(id) = &data_producer_options.id {
            if self.router().has_data_producer(id) {
                return Err(ProduceDataError::AlreadyExists(*id));
            }
        }

        let r#type = if Self::State::TYPE == TransportType::Direct {
            DataProducerType::Direct
        } else {
            DataProducerType::Sctp
        };

        match r#type {
            DataProducerType::Sctp => {
                if data_producer_options.sctp_stream_parameters.is_none() {
                    return Err(ProduceDataError::SctpStreamParametersRequired);
                }
            }
            DataProducerType::Direct => {
                if data_producer_options.sctp_stream_parameters.is_some() {
                    warn!(
                        "sctp_stream_parameters are ignored when producing data on a DirectTransport",
                    );
                }
            }
        }

        let DataProducerOptions {
            id,
            sctp_stream_parameters,
            label,
            protocol,
            paused,
            app_data,
            ..
        } = data_producer_options;

        let data_producer_id = id.unwrap_or_else(DataProducerId::new);

        let _buffer_guard = self.channel().buffer_messages_for(data_producer_id.into());

        let response = self
            .channel()
            .request(
                RequestBody::TransportProduceData(Box::new(TransportProduceDataRequest {
                    data_producer_id: data_producer_id.to_string(),
                    r#type,
                    sctp_stream_parameters: sctp_stream_parameters
                        .map(protocol_conversions::sctp_stream_parameters),
                    label,
                    protocol,
                    paused,
                })),
                self.id(),
            )
            .await
            .map_err(ProduceDataError::Request)?;
        let dump = expect_response!(response, ResponseData::DataProducerDump(dump) => dump);

        Ok(DataProducer::new(
            data_producer_id,
            dump.r#type,
            dump.sctp_stream_parameters,
            dump.label,
            dump.protocol,
            dump.paused,
            Arc::clone(self.executor()),
            self.channel().clone(),
            app_data,
            Arc::new(self.clone()),
            Self::State::TYPE == TransportType::Direct,
        ))
    }

    async fn consume_data_impl(
        &self,
        data_consumer_options: DataConsumerOptions,
    ) -> Result<DataConsumer, ConsumeDataError> {
        let DataConsumerOptions {
            data_producer_id,
            ordered,
            max_packet_life_time,
            max_retransmits,
            paused,
            subchannels,
            app_data,
            ..
        } = data_consumer_options;

        let data_producer = match self.router().get_data_producer(&data_producer_id) {
            Some(data_producer) => data_producer,
            None => {
                return Err(ConsumeDataError::DataProducerNotFound(data_producer_id));
            }
        };

        let r#type = if Self::State::TYPE == TransportType::Direct {
            DataConsumerType::Direct
        } else {
            DataConsumerType::Sctp
        };
        let sctp_stream_id = match r#type {
            DataConsumerType::Sctp => Some(Arc::new(
                self.allocate_sctp_stream_id()
                    .ok_or(ConsumeDataError::NoSctpStreamId)?,
            )),
            DataConsumerType::Direct => None,
        };
        let sctp_stream_parameters = match &sctp_stream_id {
            Some(sctp_stream_id) => {
                let stream_id = sctp_stream_id.id;
                let mut sctp_stream_parameters = data_producer.sctp_stream_parameters().map_or(
                    SctpStreamParameters {
                        stream_id,
                        ordered: true,
                        max_packet_life_time: None,
                        max_retransmits: None,
                    },
                    |mut sctp_parameters| {
                        sctp_parameters.stream_id = stream_id;

                        sctp_parameters
                    },
                );
                if let Some(ordered) = ordered {
                    sctp_stream_parameters.ordered = ordered;

                    if ordered {
                        sctp_stream_parameters.max_packet_life_time = None;
                        sctp_stream_parameters.max_retransmits = None;
                    }
                }
                if ordered != Some(true)
                    && (max_packet_life_time.is_some() || max_retransmits.is_some())
                {
                    sctp_stream_parameters.ordered = false;
                    sctp_stream_parameters.max_packet_life_time = max_packet_life_time;
                    sctp_stream_parameters.max_retransmits = max_retransmits;
                }

                Some(sctp_stream_parameters)
            }
            None => {
                if ordered.is_some() || max_packet_life_time.is_some() || max_retransmits.is_some()
                {
                    warn!("ordered, max_packet_life_time and max_retransmits are ignored when consuming data on a DirectTransport");
                }
                None
            }
        };

        let data_consumer_id = DataConsumerId::new();

        let _buffer_guard = self.channel().buffer_messages_for(data_consumer_id.into());

        let response = self
            .channel()
            .request_holding(
                RequestBody::TransportConsumeData(Box::new(TransportConsumeDataRequest {
                    data_consumer_id: data_consumer_id.to_string(),
                    data_producer_id: data_producer.id().to_string(),
                    r#type,
                    sctp_stream_parameters: sctp_stream_parameters
                        .map(protocol_conversions::sctp_stream_parameters),
                    label: data_producer.label().clone(),
                    protocol: data_producer.protocol().clone(),
                    paused,
                    subchannels: subchannels.unwrap_or_default(),
                })),
                self.id(),
                // If this is cancelled, the SCTP stream id cannot be used again until the worker
                // closes the data consumer.
                sctp_stream_id
                    .clone()
                    .map(|sctp_stream_id| Box::new(sctp_stream_id) as Box<dyn Any + Send>),
            )
            .await
            .map_err(ConsumeDataError::Request)?;
        let dump = expect_response!(response, ResponseData::DataConsumerDump(dump) => dump);

        let data_consumer = DataConsumer::new(
            data_consumer_id,
            dump.r#type,
            dump.sctp_stream_parameters,
            dump.label,
            dump.protocol,
            dump.paused,
            data_producer,
            Arc::clone(self.executor()),
            self.channel().clone(),
            dump.data_producer_paused,
            dump.subchannels,
            app_data,
            Arc::new(self.clone()),
            Self::State::TYPE == TransportType::Direct,
        );

        if let Some(sctp_stream_id) = sctp_stream_id {
            data_consumer
                .on_close(move || drop(sctp_stream_id))
                .detach();
        }

        Ok(data_consumer)
    }
}
