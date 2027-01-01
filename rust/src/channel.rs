//! Channel between Rust and the worker.

use async_executor::Executor;
use atomic_take::AtomicTake;
use hash_hasher::HashedMap;
use log::{debug, error, warn};
use lru::LruCache;
use mediasoup_worker::protocol::{
    ConsumerIdRequest, DataConsumerIdRequest, DataProducerIdRequest, ErrorKind, OwnerMessage,
    OwnerMessageBody, OwnerNotification, ProducerIdRequest, RequestBody, ResponseData,
    RouterIdRequest, RtpObserverIdRequest, TransportIdRequest, WebRtcServerIdRequest,
    WorkerMessage, WorkerNotification,
};
use mediasoup_worker::types::{NotificationError, RequestError, WorkerId};
use mediasoup_worker::{Waker, WorkerInput};
use nohash_hasher::IntMap;
use parking_lot::Mutex;
use std::any::Any;
use std::collections::VecDeque;
use std::fmt::Display;
use std::future::{poll_fn, Future};
use std::mem;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::{self, Poll};
use uuid::Uuid;

/// Takes the data out of the response to a request.
macro_rules! expect_response {
    ($response:expr, $pattern:pat => $data:expr) => {
        match $response {
            $pattern => $data,
            response => panic!("Wrong response from worker: {response:?}"),
        }
    };
}

pub(crate) use expect_response;

type NotificationCallback = Arc<dyn Fn(&WorkerNotification) + Send + Sync + 'static>;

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
        value: &WorkerNotification,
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

type ResponseResult = Result<ResponseData, mediasoup_worker::protocol::Error>;

/// Keeps the notifications for a target while the target is being created, and delivers them
/// when dropped, so that none is lost because it arrived before the target subscribed to them.
pub(crate) struct BufferMessagesGuard {
    target_id: SubscriptionTarget,
    buffered_notifications_for: Arc<Mutex<HashedMap<SubscriptionTarget, Vec<WorkerNotification>>>>,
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

/// The request that closes what the given one creates, if it creates something.
fn close_request(request: &RequestBody) -> Option<RequestBody> {
    let transport_id = match request {
        RequestBody::WorkerCreateRouter(request) => {
            return Some(RequestBody::WorkerCloseRouter(RouterIdRequest {
                router_id: request.router_id.clone(),
            }));
        }
        RequestBody::WorkerCreateWebRtcServer(request) => {
            return Some(RequestBody::WorkerCloseWebRtcServer(
                WebRtcServerIdRequest {
                    web_rtc_server_id: request.web_rtc_server_id.clone(),
                },
            ));
        }
        RequestBody::RouterCreateWebRtcTransport(request) => &request.transport_id,
        RequestBody::RouterCreatePlainTransport(request) => &request.transport_id,
        RequestBody::RouterCreatePipeTransport(request) => &request.transport_id,
        RequestBody::RouterCreateDirectTransport(request) => &request.transport_id,
        RequestBody::RouterCreateActiveSpeakerObserver(request) => {
            return Some(RequestBody::RouterCloseRtpObserver(RtpObserverIdRequest {
                rtp_observer_id: request.rtp_observer_id.clone(),
            }));
        }
        RequestBody::RouterCreateAudioLevelObserver(request) => {
            return Some(RequestBody::RouterCloseRtpObserver(RtpObserverIdRequest {
                rtp_observer_id: request.rtp_observer_id.clone(),
            }));
        }
        RequestBody::TransportProduce(request) => {
            return Some(RequestBody::TransportCloseProducer(ProducerIdRequest {
                producer_id: request.producer_id.clone(),
            }));
        }
        RequestBody::TransportConsume(request) => {
            return Some(RequestBody::TransportCloseConsumer(ConsumerIdRequest {
                consumer_id: request.consumer_id.clone(),
            }));
        }
        RequestBody::TransportProduceData(request) => {
            return Some(RequestBody::TransportCloseDataProducer(
                DataProducerIdRequest {
                    data_producer_id: request.data_producer_id.clone(),
                },
            ));
        }
        RequestBody::TransportConsumeData(request) => {
            return Some(RequestBody::TransportCloseDataConsumer(
                DataConsumerIdRequest {
                    data_consumer_id: request.data_consumer_id.clone(),
                },
            ));
        }
        _ => return None,
    };

    Some(RequestBody::RouterCloseTransport(TransportIdRequest {
        transport_id: transport_id.clone(),
    }))
}

/// What to do once the worker creates something that nobody waits for anymore.
struct Cleanup {
    /// Request that closes what was created, and the entity to which it is sent.
    close_request: Option<(RequestBody, String)>,
    /// What is in use by what was created. It must be dropped once the close request is sent.
    _held: Option<Box<dyn Any + Send>>,
}

enum ResponseHandler {
    /// With the waker of who waits for the response.
    Waiting(Option<task::Waker>),
    Received(ResponseResult),
    /// Nobody waits for the response.
    Cancelled(Cleanup),
}

/// Called with the data of the response, in the thread of the worker.
type OnSuccess = Box<dyn FnOnce(&ResponseData) + Send>;

#[derive(Default)]
struct Sents {
    next_id: u32,
    handlers: HashedMap<u32, ResponseHandler>,
    /// What to do when the requests succeed, even if nobody waits for their responses anymore.
    on_success: HashedMap<u32, OnSuccess>,
}

impl Drop for Sents {
    fn drop(&mut self) {
        // The worker is gone, so tell it to those that wait for a response.
        for (_, handler) in self.handlers.drain() {
            if let ResponseHandler::Waiting(Some(waker)) = handler {
                waker.wake();
            }
        }
    }
}

impl Sents {
    fn add(&mut self, handler: ResponseHandler) -> u32 {
        self.next_id = if self.next_id < u32::MAX {
            self.next_id + 1
        } else {
            1
        };

        self.handlers.insert(self.next_id, handler);

        self.next_id
    }
}

/// Request already written into the channel, waiting for its response.
///
/// If it is dropped before, whatever the worker creates because of it is closed.
pub(crate) struct PendingRequest {
    id: u32,
    method: &'static str,
    message: Arc<AtomicTake<OwnerMessage>>,
    /// Taken once the response arrives.
    cleanup: Option<Cleanup>,
    sents_weak: Weak<Mutex<Sents>>,
    outgoing: Arc<Outgoing>,
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        let Some(cleanup) = self.cleanup.take() else {
            return;
        };
        let Some(sents) = self.sents_weak.upgrade() else {
            return;
        };

        // The worker did not take it yet, so it never will.
        if self.message.take().is_some() {
            let mut sents_guard = sents.lock();
            let handler = sents_guard.handlers.remove(&self.id);
            let on_success = sents_guard.on_success.remove(&self.id);

            drop(sents_guard);
            drop((handler, on_success));

            return;
        }

        // NOTE: Handlers are dropped with the lock released, since dropping a waker may drop a
        // future that waits for another response.
        let mut sents_guard = sents.lock();

        match sents_guard.handlers.remove(&self.id) {
            Some(ResponseHandler::Received(result)) => {
                drop(sents_guard);

                Channel::clean_up(&sents, &self.outgoing, &result, cleanup);
            }
            handler => {
                sents_guard
                    .handlers
                    .insert(self.id, ResponseHandler::Cancelled(cleanup));

                drop(sents_guard);
                drop(handler);
            }
        }
    }
}

impl PendingRequest {
    fn poll_response(&mut self, cx: &task::Context<'_>) -> Poll<Result<ResponseResult, ()>> {
        let Some(sents) = self.sents_weak.upgrade() else {
            // The channel was closed.
            self.cleanup.take();

            return Poll::Ready(Err(()));
        };
        let mut sents_guard = sents.lock();

        match sents_guard.handlers.remove(&self.id) {
            Some(ResponseHandler::Received(result)) => {
                drop(sents_guard);

                self.cleanup.take();

                Poll::Ready(Ok(result))
            }
            handler => {
                sents_guard
                    .handlers
                    .insert(self.id, ResponseHandler::Waiting(Some(cx.waker().clone())));

                drop(sents_guard);
                drop(handler);

                Poll::Pending
            }
        }
    }
}

struct OutgoingMessageBuffer {
    waker: Option<Waker>,
    messages: VecDeque<Arc<AtomicTake<OwnerMessage>>>,
}

/// Messages for the worker.
struct Outgoing {
    message_buffer: Mutex<OutgoingMessageBuffer>,
    worker_closed: Arc<AtomicBool>,
}

impl Outgoing {
    /// Fails if the worker is closed, unless the message is the one that closes it.
    fn send(&self, message: Arc<AtomicTake<OwnerMessage>>, is_close: bool) -> Result<(), ()> {
        let mut message_buffer = self.message_buffer.lock();

        message_buffer.messages.push_back(message);

        if let Some(waker) = &message_buffer.waker {
            if self.worker_closed.load(Ordering::Acquire) && !is_close {
                return Err(());
            }

            // Tell the worker that there is something to read.
            if !waker.wake() {
                error!("send() | cannot wake the worker");

                return Err(());
            }
        }

        Ok(())
    }
}

/// Gives the outgoing messages to the worker.
struct Input {
    outgoing: Arc<Outgoing>,
}

impl WorkerInput for Input {
    fn next(&mut self, waker: &Waker) -> Option<OwnerMessage> {
        let mut message_buffer = self.outgoing.message_buffer.lock();

        if message_buffer.waker.is_none() {
            message_buffer.waker = Some(waker.clone());
        }

        while let Some(maybe_message) = message_buffer.messages.pop_front() {
            // The request may have been cancelled already.
            if let Some(message) = maybe_message.take() {
                return Some(message);
            }
        }

        None
    }
}

struct Inner {
    outgoing: Arc<Outgoing>,
    sents_weak: Weak<Mutex<Sents>>,
    buffered_notifications_for: Arc<Mutex<HashedMap<SubscriptionTarget, Vec<WorkerNotification>>>>,
    event_handlers_weak: WeakEventHandlers<NotificationCallback>,
    log_receiver: async_channel::Receiver<String>,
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
        let outgoing = Arc::new(Outgoing {
            message_buffer: Mutex::new(OutgoingMessageBuffer {
                waker: None,
                messages: VecDeque::with_capacity(10),
            }),
            worker_closed: Arc::clone(&worker_closed),
        });
        let sents = Arc::<Mutex<Sents>>::default();
        let sents_weak = Arc::downgrade(&sents);
        let buffered_notifications_for =
            Arc::<Mutex<HashedMap<SubscriptionTarget, Vec<WorkerNotification>>>>::default();
        let event_handlers = EventHandlers::new();
        let event_handlers_weak = event_handlers.downgrade();
        // Logs are processed in the executor, so the thread of the worker does not wait for them
        // to be written.
        let (log_sender, log_receiver) = async_channel::unbounded::<String>();

        executor
            .spawn({
                let log_receiver = log_receiver.clone();

                async move {
                    while let Ok(log) = log_receiver.recv().await {
                        Self::process_log(worker_id, &worker_closed, &log);
                    }
                }
            })
            .detach();

        let input = Input {
            outgoing: Arc::clone(&outgoing),
        };
        let on_message = {
            let outgoing = Arc::clone(&outgoing);
            let buffered_notifications_for = Arc::clone(&buffered_notifications_for);
            // Targets known not to buffer notifications, to avoid locking for them.
            let mut non_buffered_notifications = LruCache::<SubscriptionTarget, ()>::new(
                NonZeroUsize::new(1000).expect("Not zero; qed"),
            );

            move |message: WorkerMessage| match message {
                WorkerMessage::Response { id, result } => {
                    Self::resolve_request(&sents, &outgoing, id, result);
                }
                WorkerMessage::Notification { handler_id, body } => {
                    Self::process_notification(
                        &buffered_notifications_for,
                        &mut non_buffered_notifications,
                        &event_handlers,
                        handler_id,
                        body,
                    );
                }
                WorkerMessage::Log(log) => {
                    let _ = log_sender.try_send(log);
                }
            }
        };

        let inner = Arc::new(Inner {
            outgoing,
            sents_weak,
            buffered_notifications_for,
            event_handlers_weak,
            log_receiver,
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
        notification: OwnerNotification,
        handler_id: impl Display,
    ) -> Result<(), NotificationError> {
        let event = notification.event();
        let is_close = matches!(notification, OwnerNotification::WorkerClose);

        debug!("notify() [event:{event}]");

        let message = Arc::new(AtomicTake::new(OwnerMessage {
            handler_id: handler_id.to_string(),
            body: OwnerMessageBody::Notification(notification),
        }));

        self.inner
            .outgoing
            .send(message, is_close)
            .map_err(|()| NotificationError::ChannelClosed)
    }

    pub(crate) async fn request(
        &self,
        request: RequestBody,
        handler_id: impl Display,
    ) -> Result<ResponseData, RequestError> {
        let pending_request = self.send_request(request, handler_id);

        Self::wait_for_response(pending_request).await
    }

    /// Same as `request()`, but if it is cancelled `held` is not dropped until the worker closes
    /// what it created.
    pub(crate) async fn request_holding(
        &self,
        request: RequestBody,
        handler_id: impl Display,
        held: Option<Box<dyn Any + Send>>,
    ) -> Result<ResponseData, RequestError> {
        let pending_request = self.send_request_with(request, handler_id, held, None);

        Self::wait_for_response(pending_request).await
    }

    /// Same as `request()`, but `on_success` updates the state that changes in the worker because of
    /// the request, and what it returns is the result. The request is sent before this returns.
    ///
    /// `on_success` is called in the thread of the worker, in the order in which the worker sends
    /// responses and notifications, and even if the request is cancelled after the worker took it.
    /// If the state were updated by who waits for the response, it could end up being different from
    /// the one in the worker when there are requests from many threads. It must not block nor call
    /// the callbacks of the application, which could wait for the worker.
    pub(crate) fn request_updating<T: Send + 'static>(
        &self,
        request: RequestBody,
        handler_id: impl Display,
        on_success: impl FnOnce(&ResponseData) -> T + Send + 'static,
    ) -> impl Future<Output = Result<T, RequestError>> + Send + 'static {
        let output = Arc::new(Mutex::new(None));
        let pending_request = self.send_request_with(
            request,
            handler_id,
            None,
            Some(Box::new({
                let output = Arc::clone(&output);

                move |response| {
                    let value = on_success(response);

                    output.lock().replace(value);
                }
            })),
        );

        async move {
            Self::wait_for_response(pending_request).await?;

            let value = output.lock().take();

            Ok(value.expect("on_success is called before the response is delivered; qed"))
        }
    }

    pub(crate) fn send_request(
        &self,
        request: RequestBody,
        handler_id: impl Display,
    ) -> Result<PendingRequest, RequestError> {
        self.send_request_with(request, handler_id, None, None)
    }

    fn send_request_with(
        &self,
        request: RequestBody,
        handler_id: impl Display,
        held: Option<Box<dyn Any + Send>>,
        on_success: Option<OnSuccess>,
    ) -> Result<PendingRequest, RequestError> {
        let method = request.method();

        debug!("request() [method:{method}]");

        let Some(sents) = self.inner.sents_weak.upgrade() else {
            return Err(RequestError::ChannelClosed);
        };
        let handler_id = handler_id.to_string();
        let cleanup = Cleanup {
            close_request: close_request(&request).map(|request| (request, handler_id.clone())),
            _held: held,
        };
        let id = {
            let mut sents = sents.lock();
            let id = sents.add(ResponseHandler::Waiting(None));

            if let Some(on_success) = on_success {
                sents.on_success.insert(id, on_success);
            }

            id
        };
        let message = Arc::new(AtomicTake::new(OwnerMessage {
            handler_id,
            body: OwnerMessageBody::Request { id, body: request },
        }));
        let pending_request = PendingRequest {
            id,
            method,
            message: Arc::clone(&message),
            cleanup: Some(cleanup),
            sents_weak: self.inner.sents_weak.clone(),
            outgoing: Arc::clone(&self.inner.outgoing),
        };

        self.inner
            .outgoing
            .send(message, false)
            .map_err(|()| RequestError::ChannelClosed)?;

        Ok(pending_request)
    }

    pub(crate) async fn wait_for_response(
        pending_request: Result<PendingRequest, RequestError>,
    ) -> Result<ResponseData, RequestError> {
        let mut pending_request = pending_request?;
        let PendingRequest { id, method, .. } = pending_request;

        match poll_fn(|cx| pending_request.poll_response(cx)).await {
            Ok(Ok(data)) => {
                debug!("request succeeded [method:{method}, id:{id}]");

                Ok(data)
            }
            Ok(Err(error)) => {
                warn!("request failed [method:{method}, id:{id}]: {error}");

                let reason = error.to_string();

                Err(match error.kind() {
                    ErrorKind::Type => RequestError::TypeError { reason },
                    ErrorKind::NotFound => RequestError::NotFound { reason },
                    ErrorKind::Generic => RequestError::Response { reason },
                })
            }
            // Pending request aborted because the channel was closed.
            Err(()) => Err(RequestError::ChannelClosed),
        }
    }

    pub(crate) fn subscribe_to_notifications<F>(
        &self,
        target_id: SubscriptionTarget,
        callback: F,
    ) -> Option<SubscriptionHandler>
    where
        F: Fn(&WorkerNotification) + Send + Sync + 'static,
    {
        self.inner
            .event_handlers_weak
            .upgrade()
            .map(|event_handlers| event_handlers.add(target_id, Arc::new(callback)))
    }

    /// Simulates a notification of the worker.
    #[cfg(test)]
    pub(crate) fn emit_for_testing(
        &self,
        target_id: SubscriptionTarget,
        notification: &WorkerNotification,
    ) {
        if let Some(event_handlers) = self.inner.event_handlers_weak.upgrade() {
            event_handlers.call_callbacks_with_single_value(&target_id, notification);
        }
    }

    fn resolve_request(sents: &Mutex<Sents>, outgoing: &Outgoing, id: u32, result: ResponseResult) {
        let on_success = sents.lock().on_success.remove(&id);

        // NOTE: With the lock released, and before anybody knows that there is a response.
        if let (Some(on_success), Ok(data)) = (on_success, &result) {
            on_success(data);
        }

        let mut sents_guard = sents.lock();

        match sents_guard.handlers.get_mut(&id) {
            Some(handler @ ResponseHandler::Waiting(_)) => {
                let handler = mem::replace(handler, ResponseHandler::Received(result));

                drop(sents_guard);

                if let ResponseHandler::Waiting(Some(waker)) = handler {
                    waker.wake();
                }
            }
            Some(ResponseHandler::Cancelled(_)) => {
                let handler = sents_guard.handlers.remove(&id);

                drop(sents_guard);

                if let Some(ResponseHandler::Cancelled(cleanup)) = handler {
                    Self::clean_up(sents, outgoing, &result, cleanup);
                }
            }
            Some(ResponseHandler::Received(_)) | None => {
                error!("received response does not match any sent request [id:{id}]");
            }
        }
    }

    /// Closes what the worker created because of a request that was cancelled.
    ///
    /// This is not done until the response arrives because, if the request fails since there is
    /// already something with the same id, that must not be closed.
    fn clean_up(
        sents: &Mutex<Sents>,
        outgoing: &Outgoing,
        result: &ResponseResult,
        mut cleanup: Cleanup,
    ) {
        if result.is_err() {
            return;
        }

        let Some((request, handler_id)) = cleanup.close_request.take() else {
            return;
        };

        debug!("clean_up() [method:{}]", request.method());

        // Nobody waits for its response.
        let id = sents.lock().add(ResponseHandler::Cancelled(Cleanup {
            close_request: None,
            _held: None,
        }));
        let message = Arc::new(AtomicTake::new(OwnerMessage {
            handler_id,
            body: OwnerMessageBody::Request { id, body: request },
        }));

        // It fails if the worker is closed, and so is everything in it.
        let _ = outgoing.send(message, false);
    }

    fn process_notification(
        buffered_notifications_for: &Mutex<HashedMap<SubscriptionTarget, Vec<WorkerNotification>>>,
        non_buffered_notifications: &mut LruCache<SubscriptionTarget, ()>,
        event_handlers: &EventHandlers<NotificationCallback>,
        handler_id: String,
        notification: WorkerNotification,
    ) {
        // The handler id is either the PID of the process or a UUID.
        let target_id = match Uuid::parse_str(&handler_id) {
            Ok(uuid) => SubscriptionTarget::Uuid(uuid),
            Err(_) => SubscriptionTarget::String(handler_id),
        };

        if !non_buffered_notifications.contains(&target_id) {
            let mut buffered_notifications_for = buffered_notifications_for.lock();

            // Keep the notification if its target is still being created.
            if let Some(list) = buffered_notifications_for.get_mut(&target_id) {
                list.push(notification);

                return;
            }

            non_buffered_notifications.put(target_id.clone(), ());
        }

        event_handlers.call_callbacks_with_single_value(&target_id, &notification);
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
