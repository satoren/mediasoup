//! Channel between Rust and the worker.

use async_executor::Executor;
use atomic_take::AtomicTake;
use hash_hasher::HashedMap;
use log::{debug, error, warn};
use lru::LruCache;
use mediasoup_worker::fbs;
use mediasoup_worker::fbs::channel::{
    ChannelNotificationBody as NotificationBody, ChannelRequestBody as RequestBody,
    ChannelRequestResponseBody as ResponseBody,
};
use mediasoup_worker::types::{
    ConsumerDump, DataConsumerDump, DataProducerDump, DirectTransportDump, NotificationError,
    PipeTransportDump, PlainTransportDump, ProducerDump, RequestError, RouterDump, Stats,
    WebRtcServerDump, WebRtcTransportDump, WorkerDump, WorkerId,
};
use mediasoup_worker::{InputMessage, Response, ResponseData, Waker, WorkerInput, WorkerMessage};
use nohash_hasher::IntMap;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fmt::Display;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use uuid::Uuid;

/// A request to the worker.
pub(crate) trait ChannelRequest: Sized {
    /// Name of the request, for logs.
    const METHOD: &'static str;

    /// What the worker responds.
    type Response;

    fn into_body(self) -> RequestBody;

    /// `None` if it is that of another request.
    fn response(response: Response) -> Option<Self::Response>;
}

type NotificationCallback = Arc<dyn Fn(&NotificationBody) + Send + Sync + 'static>;

struct EventHandlersList<F> {
    index: usize,
    callbacks: IntMap<usize, F>,
}

impl<F> Default for EventHandlersList<F> {
    fn default() -> Self {
        Self {
            index: 0,
            callbacks: IntMap::default(),
        }
    }
}

#[derive(Clone)]
struct EventHandlers<F> {
    handlers: Arc<Mutex<HashedMap<SubscriptionTarget, EventHandlersList<F>>>>,
}

impl<F: Sized + Send + Sync + 'static> EventHandlers<F> {
    fn new() -> Self {
        let handlers = Arc::<Mutex<HashedMap<SubscriptionTarget, EventHandlersList<F>>>>::default();
        Self { handlers }
    }

    fn add(&self, target_id: SubscriptionTarget, callback: F) -> SubscriptionHandler {
        let index;
        {
            let mut event_handlers = self.handlers.lock();
            let list = event_handlers.entry(target_id.clone()).or_default();
            index = list.index;
            list.index += 1;
            list.callbacks.insert(index, callback);
            drop(event_handlers);
        }

        SubscriptionHandler::new({
            let event_handlers_weak = Arc::downgrade(&self.handlers);

            Box::new(move || {
                if let Some(event_handlers) = event_handlers_weak.upgrade() {
                    // We store removed handler here in order to drop after `event_handlers` lock is
                    // released, otherwise handler will be dropped on removal from callbacks
                    // immediately and if it happens to hold another entity that held subscription
                    // handler, we may arrive here again trying to acquire lock that we didn't
                    // release yet. By dropping callback only when lock is released we avoid
                    // deadlocking.
                    let removed_handler;
                    {
                        let mut handlers = event_handlers.lock();
                        let is_empty = {
                            let list = handlers.get_mut(&target_id).unwrap();
                            removed_handler = list.callbacks.remove(&index);
                            list.callbacks.is_empty()
                        };
                        if is_empty {
                            handlers.remove(&target_id);
                        }
                    }
                    drop(removed_handler);
                }
            })
        })
    }

    fn downgrade(&self) -> WeakEventHandlers<F> {
        WeakEventHandlers {
            handlers: Arc::downgrade(&self.handlers),
        }
    }
}

impl EventHandlers<NotificationCallback> {
    fn call_callbacks_with_single_value(
        &self,
        target_id: &SubscriptionTarget,
        value: &NotificationBody,
    ) {
        // The callbacks are called with the lock released, so that a callback can drop the last
        // reference to anything subscribed to the Channel (removing its subscription takes this
        // lock) without deadlocking. The first one is kept apart so that no `Vec` is allocated in
        // the usual case of a single callback.
        let (first_callback, other_callbacks) = {
            let handlers = self.handlers.lock();

            match handlers.get(target_id) {
                Some(list) => {
                    let mut callbacks = list.callbacks.values();
                    let first_callback = callbacks.next().cloned();
                    let other_callbacks = callbacks.cloned().collect::<Vec<_>>();

                    (first_callback, other_callbacks)
                }
                None => (None, Vec::new()),
            }
        };

        if let Some(first_callback) = first_callback {
            first_callback(value);
        }

        for callback in other_callbacks {
            callback(value);
        }
    }
}

#[derive(Clone)]
struct WeakEventHandlers<F> {
    handlers: Weak<Mutex<HashedMap<SubscriptionTarget, EventHandlersList<F>>>>,
}

impl<F> WeakEventHandlers<F> {
    fn upgrade(&self) -> Option<EventHandlers<F>> {
        self.handlers
            .upgrade()
            .map(|handlers| EventHandlers { handlers })
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub(crate) enum SubscriptionTarget {
    Uuid(Uuid),
    String(String),
}

macro_rules! impl_subscription_target_from_id {
    ($($id:ty),+ $(,)?) => {
        $(
            impl From<$id> for SubscriptionTarget {
                fn from(id: $id) -> Self {
                    Self::Uuid(id.into())
                }
            }
        )+
    };
}

impl_subscription_target_from_id!(
    mediasoup_worker::types::WorkerId,
    mediasoup_worker::types::RouterId,
    mediasoup_worker::types::WebRtcServerId,
    mediasoup_worker::types::TransportId,
    mediasoup_worker::types::RtpObserverId,
    mediasoup_worker::types::ProducerId,
    mediasoup_worker::types::ConsumerId,
    mediasoup_worker::types::DataProducerId,
    mediasoup_worker::types::DataConsumerId,
);

/// Subscription handler, will remove corresponding subscription when dropped
pub(crate) struct SubscriptionHandler {
    remove_callback: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl SubscriptionHandler {
    fn new(remove_callback: Box<dyn FnOnce() + Send + Sync>) -> Self {
        Self {
            remove_callback: Some(remove_callback),
        }
    }
}

impl Drop for SubscriptionHandler {
    fn drop(&mut self) {
        let remove_callback = self.remove_callback.take().unwrap();
        remove_callback();
    }
}

type ResponseResult = Result<Response, RequestError>;

/// Keeps the notifications for a target while the target is being created, and delivers them
/// when dropped, so that none is lost because it arrived before the target subscribed to them.
pub(crate) struct BufferMessagesGuard {
    target_id: SubscriptionTarget,
    buffered_notifications_for: Arc<Mutex<HashedMap<SubscriptionTarget, Vec<NotificationBody>>>>,
    event_handlers_weak: WeakEventHandlers<NotificationCallback>,
}

impl Drop for BufferMessagesGuard {
    fn drop(&mut self) {
        let mut buffered_notifications_for = self.buffered_notifications_for.lock();

        let Some(notifications) = buffered_notifications_for.remove(&self.target_id) else {
            return;
        };
        let Some(event_handlers) = self.event_handlers_weak.upgrade() else {
            return;
        };

        for notification in notifications {
            event_handlers.call_callbacks_with_single_value(&self.target_id, &notification);
        }
    }
}

/// Removes a pending request unless its response arrives.
struct RequestDropGuard {
    id: u32,
    message: Arc<AtomicTake<InputMessage>>,
    sents_weak: Weak<Mutex<Sents>>,
    removed: bool,
}

impl Drop for RequestDropGuard {
    fn drop(&mut self) {
        if self.removed {
            return;
        }

        self.message.take();

        if let Some(sents) = self.sents_weak.upgrade() {
            sents.lock().handlers.remove(&self.id);
        }
    }
}

impl RequestDropGuard {
    fn remove(mut self) {
        self.removed = true;
    }
}

/// Request already written into the channel, waiting for its response.
pub(crate) struct PendingRequest<R> {
    id: u32,
    result_receiver: async_oneshot::Receiver<ResponseResult>,
    drop_guard: RequestDropGuard,
    request: PhantomData<fn() -> R>,
}

#[derive(Default)]
struct Sents {
    next_id: u32,
    handlers: HashedMap<u32, async_oneshot::Sender<ResponseResult>>,
}

struct OutgoingMessageBuffer {
    waker: Option<Waker>,
    messages: VecDeque<Arc<AtomicTake<InputMessage>>>,
}

/// Gives the outgoing messages to the worker.
struct Input {
    outgoing_message_buffer: Arc<Mutex<OutgoingMessageBuffer>>,
}

impl WorkerInput for Input {
    fn next(&mut self, waker: &Waker) -> Option<InputMessage> {
        let mut outgoing_message_buffer = self.outgoing_message_buffer.lock();

        if outgoing_message_buffer.waker.is_none() {
            outgoing_message_buffer.waker = Some(waker.clone());
        }

        while let Some(maybe_message) = outgoing_message_buffer.messages.pop_front() {
            // The request may have been cancelled already.
            if let Some(message) = maybe_message.take() {
                return Some(message);
            }
        }

        None
    }
}

struct Inner {
    outgoing_message_buffer: Arc<Mutex<OutgoingMessageBuffer>>,
    sents_weak: Weak<Mutex<Sents>>,
    buffered_notifications_for: Arc<Mutex<HashedMap<SubscriptionTarget, Vec<NotificationBody>>>>,
    event_handlers_weak: WeakEventHandlers<NotificationCallback>,
    log_receiver: async_channel::Receiver<String>,
    worker_closed: Arc<AtomicBool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Ends the task that processes the logs.
        self.log_receiver.close();
    }
}

#[derive(Clone)]
pub(crate) struct Channel {
    inner: Arc<Inner>,
}

impl Channel {
    pub(crate) fn new(
        executor: &Executor<'static>,
        worker_id: WorkerId,
        worker_closed: Arc<AtomicBool>,
    ) -> (Self, impl WorkerInput, impl FnMut(WorkerMessage) + Send) {
        let outgoing_message_buffer = Arc::new(Mutex::new(OutgoingMessageBuffer {
            waker: None,
            messages: VecDeque::with_capacity(10),
        }));
        let sents = Arc::<Mutex<Sents>>::default();
        let sents_weak = Arc::downgrade(&sents);
        let buffered_notifications_for =
            Arc::<Mutex<HashedMap<SubscriptionTarget, Vec<NotificationBody>>>>::default();
        let event_handlers = EventHandlers::new();
        let event_handlers_weak = event_handlers.downgrade();
        // Logs are processed in the executor, so the thread of the worker does not wait for them
        // to be written.
        let (log_sender, log_receiver) = async_channel::unbounded::<String>();

        executor
            .spawn({
                let log_receiver = log_receiver.clone();
                let worker_closed = Arc::clone(&worker_closed);

                async move {
                    while let Ok(log) = log_receiver.recv().await {
                        Self::process_log(worker_id, &worker_closed, &log);
                    }
                }
            })
            .detach();

        let input = Input {
            outgoing_message_buffer: Arc::clone(&outgoing_message_buffer),
        };
        let on_message = {
            let buffered_notifications_for = Arc::clone(&buffered_notifications_for);
            // Targets known not to buffer notifications, to avoid locking for them.
            let mut non_buffered_notifications = LruCache::<SubscriptionTarget, ()>::new(
                NonZeroUsize::new(1000).expect("Not zero; qed"),
            );

            move |message: WorkerMessage| match message {
                WorkerMessage::Response { id, result } => {
                    Self::process_response(&sents, id, result);
                }
                WorkerMessage::Notification(notification) => Self::process_notification(
                    &buffered_notifications_for,
                    &mut non_buffered_notifications,
                    &event_handlers,
                    notification,
                ),
                WorkerMessage::Log(log) => {
                    let _ = log_sender.try_send(log);
                }
            }
        };

        let inner = Arc::new(Inner {
            outgoing_message_buffer,
            sents_weak,
            buffered_notifications_for,
            event_handlers_weak,
            log_receiver,
            worker_closed,
        });

        (Self { inner }, input, on_message)
    }

    /// Enable buffering of notifications for a target while the target itself is being created.
    /// This avoids missing notifications due to race conditions.
    pub(crate) fn buffer_messages_for(&self, target_id: SubscriptionTarget) -> BufferMessagesGuard {
        let buffered_notifications_for = Arc::clone(&self.inner.buffered_notifications_for);
        let event_handlers_weak = self.inner.event_handlers_weak.clone();

        buffered_notifications_for
            .lock()
            .entry(target_id.clone())
            .or_default();

        BufferMessagesGuard {
            target_id,
            buffered_notifications_for,
            event_handlers_weak,
        }
    }

    pub(crate) fn notify(
        &self,
        notification: NotificationBody,
        handler_id: impl Display,
    ) -> Result<(), NotificationError> {
        let closes_worker = matches!(notification, NotificationBody::WorkerClose(_));

        debug!("notify() [handler_id:{handler_id}]");

        let message = InputMessage::Notification(fbs::channel::ChannelNotification {
            handler_id: handler_id.to_string(),
            body: notification,
        });

        let mut outgoing_message_buffer = self.inner.outgoing_message_buffer.lock();

        outgoing_message_buffer
            .messages
            .push_back(Arc::new(AtomicTake::new(message)));

        if let Some(waker) = &outgoing_message_buffer.waker {
            // Once the worker is closed only the notification that closes it goes through.
            if self.inner.worker_closed.load(Ordering::Acquire) && !closes_worker {
                return Err(NotificationError::ChannelClosed);
            }

            // Tell the worker that there is something to read.
            if !waker.wake() {
                error!("notify() | cannot wake the worker");

                return Err(NotificationError::ChannelClosed);
            }
        }

        Ok(())
    }

    pub(crate) async fn request<R: ChannelRequest>(
        &self,
        request: R,
        handler_id: impl Display,
    ) -> Result<R::Response, RequestError> {
        let pending_request = self.send_request(request, handler_id);

        Self::wait_for_response(pending_request).await
    }

    pub(crate) fn send_request<R: ChannelRequest>(
        &self,
        request: R,
        handler_id: impl Display,
    ) -> Result<PendingRequest<R>, RequestError> {
        debug!("request() [method:{}]", R::METHOD);

        let Some(sents) = self.inner.sents_weak.upgrade() else {
            return Err(RequestError::ChannelClosed);
        };
        let (result_sender, result_receiver) = async_oneshot::oneshot();

        let id = {
            let mut sents = sents.lock();

            sents.next_id = if sents.next_id < u32::MAX {
                sents.next_id + 1
            } else {
                1
            };

            let id = sents.next_id;

            sents.handlers.insert(id, result_sender);

            id
        };

        drop(sents);

        let message = Arc::new(AtomicTake::new(InputMessage::Request(
            fbs::channel::ChannelRequest {
                id,
                handler_id: handler_id.to_string(),
                body: request.into_body(),
            },
        )));
        // Removes the request from `Sents` and from the outgoing messages if this function fails or
        // the response is not awaited until it arrives.
        let drop_guard = RequestDropGuard {
            id,
            message: Arc::clone(&message),
            sents_weak: self.inner.sents_weak.clone(),
            removed: false,
        };

        {
            let mut outgoing_message_buffer = self.inner.outgoing_message_buffer.lock();

            outgoing_message_buffer.messages.push_back(message);

            if let Some(waker) = &outgoing_message_buffer.waker {
                if self.inner.worker_closed.load(Ordering::Acquire) {
                    return Err(RequestError::ChannelClosed);
                }

                // Tell the worker that there is something to read.
                if !waker.wake() {
                    error!("request() | cannot wake the worker [method:{}]", R::METHOD);

                    return Err(RequestError::ChannelClosed);
                }
            }
        }

        Ok(PendingRequest {
            id,
            result_receiver,
            drop_guard,
            request: PhantomData,
        })
    }

    pub(crate) async fn wait_for_response<R: ChannelRequest>(
        pending_request: Result<PendingRequest<R>, RequestError>,
    ) -> Result<R::Response, RequestError> {
        let PendingRequest {
            id,
            result_receiver,
            drop_guard,
            ..
        } = pending_request?;
        let result = result_receiver.await;

        drop_guard.remove();

        match result {
            Ok(Ok(response)) => {
                debug!("request succeeded [method:{}, id:{id}]", R::METHOD);

                R::response(response).ok_or_else(|| {
                    RequestError::ResponseConversion(
                        format!("wrong response [method:{}]", R::METHOD).into(),
                    )
                })
            }
            Ok(Err(error)) => {
                warn!("request failed [method:{}, id:{id}]: {error}", R::METHOD);

                Err(error)
            }
            // Pending request aborted because the channel was closed.
            Err(_closed) => Err(RequestError::ChannelClosed),
        }
    }

    pub(crate) fn subscribe_to_notifications<F>(
        &self,
        target_id: SubscriptionTarget,
        callback: F,
    ) -> Option<SubscriptionHandler>
    where
        F: Fn(&NotificationBody) + Send + Sync + 'static,
    {
        self.inner
            .event_handlers_weak
            .upgrade()
            .map(|event_handlers| event_handlers.add(target_id, Arc::new(callback)))
    }

    fn process_response(
        sents: &Mutex<Sents>,
        id: u32,
        result: Result<Response, fbs::channel::ChannelRequestError>,
    ) {
        use fbs::channel::ChannelRequestErrorType;

        let result = result.map_err(|error| {
            let reason = error.reason;

            match error.type_ {
                ChannelRequestErrorType::GenericError => RequestError::Response { reason },
                ChannelRequestErrorType::TypeError => RequestError::TypeError { reason },
                ChannelRequestErrorType::NotFoundError => RequestError::NotFound { reason },
            }
        });

        let Some(mut sender) = sents.lock().handlers.remove(&id) else {
            error!("received response does not match any sent request [id:{id}]");

            return;
        };

        let _ = sender.send(result);
    }

    fn process_notification(
        buffered_notifications_for: &Mutex<HashedMap<SubscriptionTarget, Vec<NotificationBody>>>,
        non_buffered_notifications: &mut LruCache<SubscriptionTarget, ()>,
        event_handlers: &EventHandlers<NotificationCallback>,
        notification: fbs::channel::ChannelNotification,
    ) {
        let fbs::channel::ChannelNotification { handler_id, body } = notification;

        // The handler id is either the PID of the process or a UUID.
        let target_id = match Uuid::parse_str(&handler_id) {
            Ok(uuid) => SubscriptionTarget::Uuid(uuid),
            Err(_) => SubscriptionTarget::String(handler_id),
        };

        if !non_buffered_notifications.contains(&target_id) {
            let mut buffered_notifications_for = buffered_notifications_for.lock();

            // Keep the notification if its target is still being created.
            if let Some(list) = buffered_notifications_for.get_mut(&target_id) {
                list.push(body);

                return;
            }

            non_buffered_notifications.put(target_id.clone(), ());
        }

        event_handlers.call_callbacks_with_single_value(&target_id, &body);
    }

    fn process_log(worker_id: WorkerId, worker_closed: &AtomicBool, log: &str) {
        let Some(kind) = log.chars().next() else {
            return;
        };
        let text = &log[kind.len_utf8()..];

        match kind {
            // A debug log.
            'D' => debug!("[id:{worker_id}] {text}"),
            // A warn log.
            'W' => warn!("[id:{worker_id}] {text}"),
            // An error log.
            'E' => {
                if !worker_closed.load(Ordering::SeqCst) {
                    error!("[id:{worker_id}] {text}");
                }
            }
            // A dump log.
            'X' => eprintln!("{text}"),
            _ => {}
        }
    }
}

/// Each request along with its content in the body of the channel, and what its response has.
macro_rules! channel_requests {
    ($($request:ty => $method:ident -> $response:ty { $pattern:pat => $value:expr })+) => {
        $(
            impl ChannelRequest for $request {
                const METHOD: &'static str = stringify!($method);

                type Response = $response;

                fn into_body(self) -> RequestBody {
                    RequestBody::$method(Box::new(self))
                }

                fn response(response: Response) -> Option<Self::Response> {
                    match response {
                        $pattern => Some($value),
                        _ => None,
                    }
                }
            }
        )+
    };
}

// In the order of `ChannelRequestBody`.
channel_requests! {
    fbs::WorkerDumpRequest => WorkerDump -> Box<WorkerDump> { Response::Data(ResponseData::WorkerDump(data)) => data }
    fbs::WorkerUpdateSettingsRequest => WorkerUpdateSettings -> () { Response::Empty => () }
    fbs::WorkerCreateRouterRequest => WorkerCreateRouter -> () { Response::Empty => () }
    fbs::WorkerCloseRouterRequest => WorkerCloseRouter -> () { Response::Empty => () }
    fbs::WorkerCreateWebRtcServerRequest => WorkerCreateWebRtcServer -> () { Response::Empty => () }
    fbs::WorkerCloseWebRtcServerRequest => WorkerCloseWebRtcServer -> () { Response::Empty => () }
    fbs::rtc::RouterDumpRequest => RouterDump -> Box<RouterDump> { Response::Data(ResponseData::RouterDump(data)) => data }
    fbs::rtc::RouterCreateWebRtcTransportRequest => RouterCreateWebRtcTransport -> Box<WebRtcTransportDump> { Response::Data(ResponseData::WebRtcTransportDump(data)) => data }
    fbs::rtc::RouterCreatePlainTransportRequest => RouterCreatePlainTransport -> Box<PlainTransportDump> { Response::Data(ResponseData::PlainTransportDump(data)) => data }
    fbs::rtc::RouterCreatePipeTransportRequest => RouterCreatePipeTransport -> Box<PipeTransportDump> { Response::Data(ResponseData::PipeTransportDump(data)) => data }
    fbs::rtc::RouterCreateDirectTransportRequest => RouterCreateDirectTransport -> Box<DirectTransportDump> { Response::Data(ResponseData::DirectTransportDump(data)) => data }
    fbs::rtc::RouterCloseTransportRequest => RouterCloseTransport -> () { Response::Empty => () }
    fbs::rtc::RouterCreateAudioLevelObserverRequest => RouterCreateAudioLevelObserver -> () { Response::Empty => () }
    fbs::rtc::RouterCreateActiveSpeakerObserverRequest => RouterCreateActiveSpeakerObserver -> () { Response::Empty => () }
    fbs::rtc::RouterCloseRtpObserverRequest => RouterCloseRtpObserver -> () { Response::Empty => () }
    fbs::rtc::WebRtcServerDumpRequest => WebRtcServerDump -> Box<WebRtcServerDump> { Response::Data(ResponseData::WebRtcServerDump(data)) => data }
    fbs::rtc::TransportDumpRequest => TransportDump -> ResponseData { Response::Data(data) => data }
    fbs::rtc::TransportGetStatsRequest => TransportGetStats -> Vec<Stats> { Response::Data(ResponseData::Stats(data)) => data }
    fbs::rtc::TransportSetMaxIncomingBitrateRequest => TransportSetMaxIncomingBitrate -> () { Response::Empty => () }
    fbs::rtc::TransportSetMaxOutgoingBitrateRequest => TransportSetMaxOutgoingBitrate -> () { Response::Empty => () }
    fbs::rtc::TransportSetMinOutgoingBitrateRequest => TransportSetMinOutgoingBitrate -> () { Response::Empty => () }
    fbs::rtc::TransportProduceRequest => TransportProduce -> Box<fbs::rtc::TransportProduceResponse> { Response::Body(ResponseBody::TransportProduceResponse(body)) => body }
    fbs::rtc::TransportProduceDataRequest => TransportProduceData -> Box<DataProducerDump> { Response::Data(ResponseData::DataProducerDump(data)) => data }
    fbs::rtc::TransportConsumeRequest => TransportConsume -> Box<fbs::rtc::TransportConsumeResponse> { Response::Body(ResponseBody::TransportConsumeResponse(body)) => body }
    fbs::rtc::TransportConsumeDataRequest => TransportConsumeData -> Box<DataConsumerDump> { Response::Data(ResponseData::DataConsumerDump(data)) => data }
    fbs::rtc::TransportEnableTraceEventRequest => TransportEnableTraceEvent -> () { Response::Empty => () }
    fbs::rtc::TransportCloseProducerRequest => TransportCloseProducer -> () { Response::Empty => () }
    fbs::rtc::TransportCloseConsumerRequest => TransportCloseConsumer -> () { Response::Empty => () }
    fbs::rtc::TransportCloseDataProducerRequest => TransportCloseDataProducer -> () { Response::Empty => () }
    fbs::rtc::TransportCloseDataConsumerRequest => TransportCloseDataConsumer -> () { Response::Empty => () }
    fbs::rtc::WebRtcTransportConnectRequest => WebRtcTransportConnect -> Box<fbs::rtc::WebRtcTransportConnectResponse> { Response::Body(ResponseBody::WebRtcTransportConnectResponse(body)) => body }
    fbs::rtc::WebRtcTransportRestartIceRequest => WebRtcTransportRestartIce -> Box<fbs::rtc::WebRtcTransportRestartIceResponse> { Response::Body(ResponseBody::WebRtcTransportRestartIceResponse(body)) => body }
    fbs::rtc::PlainTransportConnectRequest => PlainTransportConnect -> Box<fbs::rtc::PlainTransportConnectResponse> { Response::Body(ResponseBody::PlainTransportConnectResponse(body)) => body }
    fbs::rtc::PipeTransportConnectRequest => PipeTransportConnect -> Box<fbs::rtc::PipeTransportConnectResponse> { Response::Body(ResponseBody::PipeTransportConnectResponse(body)) => body }
    fbs::rtc::RtpObserverPauseRequest => RtpObserverPause -> () { Response::Empty => () }
    fbs::rtc::RtpObserverResumeRequest => RtpObserverResume -> () { Response::Empty => () }
    fbs::rtc::RtpObserverAddProducerRequest => RtpObserverAddProducer -> () { Response::Empty => () }
    fbs::rtc::RtpObserverRemoveProducerRequest => RtpObserverRemoveProducer -> () { Response::Empty => () }
    fbs::rtc::ProducerDumpRequest => ProducerDump -> Box<ProducerDump> { Response::Data(ResponseData::ProducerDump(data)) => data }
    fbs::rtc::ProducerGetStatsRequest => ProducerGetStats -> Vec<Stats> { Response::Data(ResponseData::Stats(data)) => data }
    fbs::rtc::ProducerPauseRequest => ProducerPause -> () { Response::Empty => () }
    fbs::rtc::ProducerResumeRequest => ProducerResume -> () { Response::Empty => () }
    fbs::rtc::ProducerEnableTraceEventRequest => ProducerEnableTraceEvent -> () { Response::Empty => () }
    fbs::rtc::ConsumerDumpRequest => ConsumerDump -> Box<ConsumerDump> { Response::Data(ResponseData::ConsumerDump(data)) => data }
    fbs::rtc::ConsumerGetStatsRequest => ConsumerGetStats -> Vec<Stats> { Response::Data(ResponseData::Stats(data)) => data }
    fbs::rtc::ConsumerPauseRequest => ConsumerPause -> () { Response::Empty => () }
    fbs::rtc::ConsumerResumeRequest => ConsumerResume -> () { Response::Empty => () }
    fbs::rtc::ConsumerSetPreferredLayersRequest => ConsumerSetPreferredLayers -> Box<fbs::rtc::ConsumerSetPreferredLayersResponse> { Response::Body(ResponseBody::ConsumerSetPreferredLayersResponse(body)) => body }
    fbs::rtc::ConsumerSetPriorityRequest => ConsumerSetPriority -> Box<fbs::rtc::ConsumerSetPriorityResponse> { Response::Body(ResponseBody::ConsumerSetPriorityResponse(body)) => body }
    fbs::rtc::ConsumerRequestKeyFrameRequest => ConsumerRequestKeyFrame -> () { Response::Empty => () }
    fbs::rtc::ConsumerEnableTraceEventRequest => ConsumerEnableTraceEvent -> () { Response::Empty => () }
    fbs::rtc::DataProducerDumpRequest => DataProducerDump -> Box<DataProducerDump> { Response::Data(ResponseData::DataProducerDump(data)) => data }
    fbs::rtc::DataProducerGetStatsRequest => DataProducerGetStats -> Vec<Stats> { Response::Data(ResponseData::Stats(data)) => data }
    fbs::rtc::DataProducerPauseRequest => DataProducerPause -> () { Response::Empty => () }
    fbs::rtc::DataProducerResumeRequest => DataProducerResume -> () { Response::Empty => () }
    fbs::rtc::DataConsumerDumpRequest => DataConsumerDump -> Box<DataConsumerDump> { Response::Data(ResponseData::DataConsumerDump(data)) => data }
    fbs::rtc::DataConsumerGetStatsRequest => DataConsumerGetStats -> Vec<Stats> { Response::Data(ResponseData::Stats(data)) => data }
    fbs::rtc::DataConsumerPauseRequest => DataConsumerPause -> () { Response::Empty => () }
    fbs::rtc::DataConsumerResumeRequest => DataConsumerResume -> () { Response::Empty => () }
    fbs::rtc::DataConsumerGetBufferedAmountRequest => DataConsumerGetBufferedAmount -> Box<fbs::rtc::DataConsumerGetBufferedAmountResponse> { Response::Body(ResponseBody::DataConsumerGetBufferedAmountResponse(body)) => body }
    fbs::rtc::DataConsumerSetBufferedAmountLowThresholdRequest => DataConsumerSetBufferedAmountLowThreshold -> () { Response::Empty => () }
    fbs::rtc::DataConsumerSendRequest => DataConsumerSend -> Box<fbs::rtc::DataConsumerSendResponse> { Response::Body(ResponseBody::DataConsumerSendResponse(body)) => body }
    fbs::rtc::DataConsumerSetSubchannelsRequest => DataConsumerSetSubchannels -> Box<fbs::rtc::DataConsumerSetSubchannelsResponse> { Response::Body(ResponseBody::DataConsumerSetSubchannelsResponse(body)) => body }
    fbs::rtc::DataConsumerAddSubchannelRequest => DataConsumerAddSubchannel -> Box<fbs::rtc::DataConsumerAddSubchannelResponse> { Response::Body(ResponseBody::DataConsumerAddSubchannelResponse(body)) => body }
    fbs::rtc::DataConsumerRemoveSubchannelRequest => DataConsumerRemoveSubchannel -> Box<fbs::rtc::DataConsumerRemoveSubchannelResponse> { Response::Body(ResponseBody::DataConsumerRemoveSubchannelResponse(body)) => body }
}
