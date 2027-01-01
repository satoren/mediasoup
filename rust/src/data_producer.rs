//! A data producer represents an endpoint capable of injecting data messages into a mediasoup
//! [`Router`](crate::router::Router).
//!
//! A data producer can use [SCTP](https://tools.ietf.org/html/rfc4960) (AKA DataChannel) to
//! deliver those messages, or can directly send them from the Rust application if the data
//! producer was created on top of a [`DirectTransport`](crate::direct_transport::DirectTransport).

#[cfg(test)]
mod tests;

use crate::channel::{expect_response, Channel, SubscriptionHandler};
use crate::pause_events::PauseEvents;
use crate::transport::TransportChildren;
use crate::utils::data_message_ppid_and_payload;
use async_executor::Executor;
use event_listener_primitives::{BagOnce, HandlerId};
use log::{debug, error};
use mediasoup_worker::protocol::*;
use mediasoup_worker::types::{
    AppData, DataMessage, DataProducerDump, DataProducerId, DataProducerStats, DataProducerType,
    NotificationError, RequestError, SctpStreamParameters, Stats, TransportId,
};
use parking_lot::Mutex;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

#[derive(Default)]
struct Handlers {
    pause_events: PauseEvents,
    remote_close: BagOnce<Box<dyn FnOnce() + Send>>,
    transport_close: BagOnce<Box<dyn FnOnce() + Send>>,
    close: BagOnce<Box<dyn FnOnce() + Send>>,
}

struct Inner {
    id: DataProducerId,
    r#type: DataProducerType,
    sctp_stream_parameters: Option<SctpStreamParameters>,
    label: String,
    protocol: String,
    paused: AtomicBool,
    direct: bool,
    executor: Arc<Executor<'static>>,
    channel: Channel,
    handlers: Arc<Handlers>,
    app_data: AppData,
    transport: Arc<dyn TransportChildren>,
    closed: AtomicBool,
    _subscription_handler: Mutex<Option<SubscriptionHandler>>,
    _on_transport_close_handler: Mutex<HandlerId>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        debug!("drop()");

        self.close(true);
    }
}

impl Inner {
    fn close(&self, close_request: bool) {
        self.close_with_event(close_request, || {});
    }

    /// Same as `close()`, but calls `emit_event` once it is closed and before the `close`
    /// handlers, so that the event that closes it sees it closed and comes first.
    fn close_with_event(&self, close_request: bool, emit_event: impl FnOnce()) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            debug!("close()");

            emit_event();

            self.handlers.close.call_simple();

            if close_request {
                let pending_request = self.channel.send_request(
                    RequestBody::TransportCloseDataProducer(DataProducerIdRequest {
                        data_producer_id: self.id.to_string(),
                    }),
                    self.transport.id(),
                );

                self.executor
                    .spawn(async move {
                        match Channel::wait_for_response(pending_request).await {
                            Err(RequestError::ChannelClosed) => {
                                debug!(
                                    "data producer closing failed on drop: Channel already closed"
                                );
                            }
                            Err(error) => {
                                error!("data producer closing failed on drop: {}", error);
                            }
                            Ok(_) => {}
                        }
                    })
                    .detach();
            }
        }
    }
}

/// Data producer created on transport other than
/// [`DirectTransport`](crate::direct_transport::DirectTransport).
#[derive(Clone)]
#[must_use = "Data producer will be closed on drop, make sure to keep it around for as long as needed"]
pub struct RegularDataProducer {
    inner: Arc<Inner>,
}

impl fmt::Debug for RegularDataProducer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegularDataProducer")
            .field("id", &self.inner.id)
            .field("type", &self.inner.r#type)
            .field("sctp_stream_parameters", &self.inner.sctp_stream_parameters)
            .field("label", &self.inner.label)
            .field("protocol", &self.inner.protocol)
            .field("paused", &self.inner.paused)
            .field("transport", &self.inner.transport)
            .field("closed", &self.inner.closed)
            .finish()
    }
}

impl From<RegularDataProducer> for DataProducer {
    fn from(data_producer: RegularDataProducer) -> Self {
        DataProducer::Regular(data_producer)
    }
}

/// Data producer created on [`DirectTransport`](crate::direct_transport::DirectTransport).
#[derive(Clone)]
#[must_use = "Data producer will be closed on drop, make sure to keep it around for as long as needed"]
pub struct DirectDataProducer {
    inner: Arc<Inner>,
}

impl fmt::Debug for DirectDataProducer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectDataProducer")
            .field("id", &self.inner.id)
            .field("type", &self.inner.r#type)
            .field("sctp_stream_parameters", &self.inner.sctp_stream_parameters)
            .field("label", &self.inner.label)
            .field("protocol", &self.inner.protocol)
            .field("paused", &self.inner.paused)
            .field("transport", &self.inner.transport)
            .field("closed", &self.inner.closed)
            .finish()
    }
}

impl From<DirectDataProducer> for DataProducer {
    fn from(data_producer: DirectDataProducer) -> Self {
        DataProducer::Direct(data_producer)
    }
}

/// A data producer represents an endpoint capable of injecting data messages into a mediasoup
/// [`Router`](crate::router::Router).
///
/// A data producer can use [SCTP](https://tools.ietf.org/html/rfc4960) (AKA DataChannel) to deliver
/// those messages, or can directly send them from the Rust application if the data producer was
/// created on top of a [`DirectTransport`](crate::direct_transport::DirectTransport).
#[derive(Clone)]
#[non_exhaustive]
#[must_use = "Data producer will be closed on drop, make sure to keep it around for as long as needed"]
pub enum DataProducer {
    /// Data producer created on transport other than
    /// [`DirectTransport`](crate::direct_transport::DirectTransport).
    Regular(RegularDataProducer),
    /// Data producer created on [`DirectTransport`](crate::direct_transport::DirectTransport).
    Direct(DirectDataProducer),
}

impl fmt::Debug for DataProducer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self {
            DataProducer::Regular(data_producer) => {
                f.debug_tuple("Regular").field(&data_producer).finish()
            }
            DataProducer::Direct(data_producer) => {
                f.debug_tuple("Direct").field(&data_producer).finish()
            }
        }
    }
}

impl DataProducer {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: DataProducerId,
        r#type: DataProducerType,
        sctp_stream_parameters: Option<SctpStreamParameters>,
        label: String,
        protocol: String,
        paused: bool,
        executor: Arc<Executor<'static>>,
        channel: Channel,
        app_data: AppData,
        transport: Arc<dyn TransportChildren>,
        direct: bool,
    ) -> Self {
        debug!("new()");

        let handlers = Arc::<Handlers>::default();

        let inner_weak = Arc::<Mutex<Option<Weak<Inner>>>>::default();
        let subscription_handler = channel.subscribe_to_notifications(id.into(), {
            let inner_weak = Arc::clone(&inner_weak);

            move |notification| match notification {
                WorkerNotification::DataProducerRemoteClose => {
                    let maybe_inner = inner_weak.lock().as_ref().and_then(Weak::upgrade);

                    if let Some(inner) = maybe_inner {
                        inner.close_with_event(false, || inner.handlers.remote_close.call_simple());
                    }
                }
                _ => {
                    error!("ignoring unknown notification");
                }
            }
        });
        let on_transport_close_handler = transport.on_children_close({
            let inner_weak = Arc::clone(&inner_weak);

            Box::new(move || {
                let maybe_inner = inner_weak.lock().as_ref().and_then(Weak::upgrade);
                if let Some(inner) = maybe_inner {
                    inner.close_with_event(false, || inner.handlers.transport_close.call_simple());
                }
            })
        });
        let inner = Arc::new(Inner {
            id,
            r#type,
            sctp_stream_parameters,
            label,
            protocol,
            paused: AtomicBool::new(paused),
            direct,
            executor,
            channel,
            handlers,
            app_data,
            transport,
            closed: AtomicBool::new(false),
            _subscription_handler: Mutex::new(subscription_handler),
            _on_transport_close_handler: Mutex::new(on_transport_close_handler),
        });

        inner_weak.lock().replace(Arc::downgrade(&inner));

        if direct {
            Self::Direct(DirectDataProducer { inner })
        } else {
            Self::Regular(RegularDataProducer { inner })
        }
    }

    pub(crate) fn transport_id(&self) -> TransportId {
        self.inner().transport.id()
    }

    /// Data producer identifier.
    #[must_use]
    pub fn id(&self) -> DataProducerId {
        self.inner().id
    }

    /// The type of the data producer.
    #[must_use]
    pub fn r#type(&self) -> DataProducerType {
        self.inner().r#type
    }

    /// The SCTP stream parameters (just if the data producer type is `Sctp`).
    #[must_use]
    pub fn sctp_stream_parameters(&self) -> Option<SctpStreamParameters> {
        self.inner().sctp_stream_parameters
    }

    /// Whether the DataProducer is paused.
    #[must_use]
    pub fn paused(&self) -> bool {
        self.inner().paused.load(Ordering::SeqCst)
    }

    /// The data producer label.
    #[must_use]
    pub fn label(&self) -> &String {
        &self.inner().label
    }

    /// The data producer sub-protocol.
    #[must_use]
    pub fn protocol(&self) -> &String {
        &self.inner().protocol
    }

    /// Custom application data.
    #[must_use]
    pub fn app_data(&self) -> &AppData {
        &self.inner().app_data
    }

    /// Whether the data producer is closed.
    #[must_use]
    pub fn closed(&self) -> bool {
        self.inner().closed.load(Ordering::SeqCst)
    }

    /// Dump DataProducer.
    #[doc(hidden)]
    pub async fn dump(&self) -> Result<DataProducerDump, RequestError> {
        debug!("dump()");

        let response = self
            .inner()
            .channel
            .request(RequestBody::DataProducerDump, self.id())
            .await?;

        Ok(*expect_response!(response, ResponseData::DataProducerDump(dump) => dump))
    }

    /// Returns current statistics of the data producer.
    ///
    /// Check the [RTC Statistics](https://mediasoup.org/documentation/v3/mediasoup/rtc-statistics/)
    /// section for more details (TypeScript-oriented, but concepts apply here as well).
    pub async fn get_stats(&self) -> Result<Vec<DataProducerStats>, RequestError> {
        debug!("get_stats()");

        let response = self
            .inner()
            .channel
            .request(RequestBody::DataProducerGetStats, self.id())
            .await?;

        Ok(
            expect_response!(response, ResponseData::Stats(stats) => stats)
                .into_iter()
                .map(|stats| match stats {
                    Stats::DataProducer(stats) => stats,
                    stats => panic!("Wrong stats from worker: {stats:?}"),
                })
                .collect(),
        )
    }

    /// Pauses the data producer (no message is sent to its associated data consumers).
    /// Calls [`DataConsumer::on_data_producer_pause`](crate::data_consumer::DataConsumer::on_data_producer_pause)
    /// callback on all its associated data consumers.
    pub async fn pause(&self) -> Result<(), RequestError> {
        debug!("pause()");

        let change = self
            .inner()
            .channel
            .request_updating(RequestBody::DataProducerPause, self.id(), {
                let inner = Arc::clone(self.inner());

                move |_| {
                    let changed = !inner.paused.swap(true, Ordering::SeqCst);

                    changed.then(|| inner.handlers.pause_events.add(true))
                }
            })
            .await?;

        if let Some(change) = change {
            self.inner().handlers.pause_events.emit(change);
        }

        Ok(())
    }

    /// Resumes the data producer (messages are sent to its associated data consumers).
    /// Calls [`DataConsumer::on_data_producer_resume`](crate::data_consumer::DataConsumer::on_data_producer_resume)
    /// callback on all its associated data consumers.
    pub async fn resume(&self) -> Result<(), RequestError> {
        debug!("resume()");

        let change = self
            .inner()
            .channel
            .request_updating(RequestBody::DataProducerResume, self.id(), {
                let inner = Arc::clone(self.inner());

                move |_| {
                    let changed = inner.paused.swap(false, Ordering::SeqCst);

                    changed.then(|| inner.handlers.pause_events.add(false))
                }
            })
            .await?;

        if let Some(change) = change {
            self.inner().handlers.pause_events.emit(change);
        }

        Ok(())
    }

    /// Callback is called when the transport this data producer belongs to is closed for whatever
    /// reason. The producer itself is also closed. A `on_data_producer_close` callback is called on
    /// all its associated consumers.
    pub fn on_transport_close<F: FnOnce() + Send + 'static>(&self, callback: F) -> HandlerId {
        self.inner()
            .handlers
            .transport_close
            .add(Box::new(callback))
    }

    /// Callback is called when the remote endpoint closes the data channel. The data producer itself
    /// is also closed. A `on_data_producer_close` callback is called on all its associated consumers.
    ///
    /// # Notes on usage
    /// Only applicable for producers of type `Sctp` created in a
    /// [`WebRtcTransport`](crate::webrtc_transport::WebRtcTransport).
    pub fn on_remote_close<F: FnOnce() + Send + 'static>(&self, callback: F) -> HandlerId {
        self.inner().handlers.remote_close.add(Box::new(callback))
    }

    /// Callback is called when the data producer is paused.
    ///
    /// If callbacks of `on_pause()` or `on_resume()` are running in another thread, `pause()` may
    /// complete before this one is called.
    pub fn on_pause<F: Fn() + Send + Sync + 'static>(&self, callback: F) -> HandlerId {
        self.inner()
            .handlers
            .pause_events
            .on_pause(Arc::new(callback))
    }

    /// Callback is called when the data producer is resumed.
    ///
    /// If callbacks of `on_pause()` or `on_resume()` are running in another thread, `resume()` may
    /// complete before this one is called.
    pub fn on_resume<F: Fn() + Send + Sync + 'static>(&self, callback: F) -> HandlerId {
        self.inner()
            .handlers
            .pause_events
            .on_resume(Arc::new(callback))
    }

    /// Callback is called when the producer is closed for whatever reason.
    ///
    /// NOTE: Callback will be called in place if data producer is already closed.
    pub fn on_close<F: FnOnce() + Send + 'static>(&self, callback: F) -> HandlerId {
        let handler_id = self.inner().handlers.close.add(Box::new(callback));
        if self.inner().closed.load(Ordering::Relaxed) {
            self.inner().handlers.close.call_simple();
        }
        handler_id
    }

    pub(super) fn close(&self) {
        self.inner().close(true);
    }

    /// Downgrade `DataProducer` to [`WeakDataProducer`] instance.
    #[must_use]
    pub fn downgrade(&self) -> WeakDataProducer {
        WeakDataProducer {
            inner: Arc::downgrade(self.inner()),
        }
    }

    fn inner(&self) -> &Arc<Inner> {
        match self {
            DataProducer::Regular(data_producer) => &data_producer.inner,
            DataProducer::Direct(data_producer) => &data_producer.inner,
        }
    }
}

impl DirectDataProducer {
    /// Sends direct messages from the Rust to the worker.
    ///
    /// If `ppid` is not given, the WebRTC DataChannel PPID for the message (string or binary,
    /// empty or not) is used.
    pub fn send<'a>(
        &self,
        message: impl DataMessage<'a>,
        ppid: Option<u32>,
        subchannels: Option<Vec<u16>>,
        required_subchannel: Option<u16>,
        ignored_subchannel: Option<u16>,
    ) -> Result<(), NotificationError> {
        let (ppid, payload) = data_message_ppid_and_payload(message, ppid);

        self.inner.channel.notify(
            OwnerNotification::DataProducerSend(DataProducerSendNotification {
                ppid,
                data: payload.into_owned(),
                subchannels: subchannels.unwrap_or_default(),
                required_subchannel,
                ignored_subchannel,
            }),
            self.inner.id,
        )
    }
}

/// Same as [`DataProducer`], but will not be closed when dropped.
///
/// Use [`NonClosingDataProducer::into_inner()`] method to get regular [`DataProducer`] instead and
/// restore regular behavior of [`Drop`] implementation.
pub struct NonClosingDataProducer {
    data_producer: DataProducer,
    on_drop: Option<Box<dyn FnOnce(DataProducer) + Send + 'static>>,
}

impl fmt::Debug for NonClosingDataProducer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NonClosingDataProducer")
            .field("data_producer", &self.data_producer)
            .finish()
    }
}

impl Drop for NonClosingDataProducer {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop(self.data_producer.clone())
        }
    }
}

impl NonClosingDataProducer {
    /// * `on_drop` - Callback that takes last `Producer` instance and must do something with it to
    ///   prevent dropping and thus closing
    pub(crate) fn new<F: FnOnce(DataProducer) + Send + 'static>(
        data_producer: DataProducer,
        on_drop: F,
    ) -> Self {
        Self {
            data_producer,
            on_drop: Some(Box::new(on_drop)),
        }
    }

    /// Get inner [`DataProducer`] (which will close on drop in contrast to
    /// `NonClosingDataProducer`).
    pub fn into_inner(mut self) -> DataProducer {
        self.on_drop.take();
        self.data_producer.clone()
    }
}

/// [`WeakDataProducer`] doesn't own data producer instance on mediasoup-worker and will not prevent
/// one from being destroyed once last instance of regular [`DataProducer`] is dropped.
///
/// [`WeakDataProducer`] vs [`DataProducer`] is similar to [`Weak`] vs [`Arc`].
#[derive(Clone)]
pub struct WeakDataProducer {
    inner: Weak<Inner>,
}

impl fmt::Debug for WeakDataProducer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakDataProducer").finish()
    }
}

impl WeakDataProducer {
    /// Attempts to upgrade `WeakDataProducer` to [`DataProducer`] if last instance of one wasn't
    /// dropped yet.
    #[must_use]
    pub fn upgrade(&self) -> Option<DataProducer> {
        let inner = self.inner.upgrade()?;

        let data_producer = if inner.direct {
            DataProducer::Direct(DirectDataProducer { inner })
        } else {
            DataProducer::Regular(RegularDataProducer { inner })
        };

        Some(data_producer)
    }
}
