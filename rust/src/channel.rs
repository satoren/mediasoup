//! Channel between Rust and the worker.

use async_executor::Executor;
use atomic_take::AtomicTake;
use hash_hasher::HashedMap;
use log::{debug, error, warn};
use lru::LruCache;
use mediasoup_worker::protocol::{
    ErrorKind, OwnerMessage, OwnerMessageBody, OwnerNotification, RequestBody, ResponseData,
    WorkerMessage, WorkerNotification,
};
use mediasoup_worker::types::{NotificationError, RequestError, WorkerId};
use mediasoup_worker::{Waker, WorkerInput};
use nohash_hasher::IntMap;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fmt::Display;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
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

/// Removes a pending request unless its response arrives.
struct RequestDropGuard {
    id: u32,
    message: Arc<AtomicTake<OwnerMessage>>,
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
pub(crate) struct PendingRequest {
    id: u32,
    method: &'static str,
    result_receiver: async_oneshot::Receiver<ResponseResult>,
    drop_guard: RequestDropGuard,
}

#[derive(Default)]
struct Sents {
    next_id: u32,
    handlers: HashedMap<u32, async_oneshot::Sender<ResponseResult>>,
}

struct OutgoingMessageBuffer {
    waker: Option<Waker>,
    messages: VecDeque<Arc<AtomicTake<OwnerMessage>>>,
}

/// Gives the outgoing messages to the worker.
struct Input {
    outgoing_message_buffer: Arc<Mutex<OutgoingMessageBuffer>>,
}

impl WorkerInput for Input {
    fn next(&mut self, waker: &Waker) -> Option<OwnerMessage> {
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
    buffered_notifications_for: Arc<Mutex<HashedMap<SubscriptionTarget, Vec<WorkerNotification>>>>,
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
            Arc::<Mutex<HashedMap<SubscriptionTarget, Vec<WorkerNotification>>>>::default();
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
                    Self::resolve_request(&sents, id, result);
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

        let mut outgoing_message_buffer = self.inner.outgoing_message_buffer.lock();

        outgoing_message_buffer.messages.push_back(message);

        if let Some(waker) = &outgoing_message_buffer.waker {
            // Once the worker is closed only the notification that closes it goes through.
            if self.inner.worker_closed.load(Ordering::Acquire) && !is_close {
                return Err(NotificationError::ChannelClosed);
            }

            // Tell the worker that there is something to read.
            if !waker.wake() {
                error!("notify() | cannot wake the worker [event:{event}]");

                return Err(NotificationError::ChannelClosed);
            }
        }

        Ok(())
    }

    pub(crate) async fn request(
        &self,
        request: RequestBody,
        handler_id: impl Display,
    ) -> Result<ResponseData, RequestError> {
        let pending_request = self.send_request(request, handler_id);

        Self::wait_for_response(pending_request).await
    }

    pub(crate) fn send_request(
        &self,
        request: RequestBody,
        handler_id: impl Display,
    ) -> Result<PendingRequest, RequestError> {
        let method = request.method();

        debug!("request() [method:{method}]");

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

        let message = Arc::new(AtomicTake::new(OwnerMessage {
            handler_id: handler_id.to_string(),
            body: OwnerMessageBody::Request { id, body: request },
        }));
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
                    error!("request() | cannot wake the worker [method:{method}]");

                    return Err(RequestError::ChannelClosed);
                }
            }
        }

        Ok(PendingRequest {
            id,
            method,
            result_receiver,
            drop_guard,
        })
    }

    pub(crate) async fn wait_for_response(
        pending_request: Result<PendingRequest, RequestError>,
    ) -> Result<ResponseData, RequestError> {
        let PendingRequest {
            id,
            method,
            result_receiver,
            drop_guard,
        } = pending_request?;
        let result = result_receiver.await;

        drop_guard.remove();

        match result {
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
            Err(_closed) => Err(RequestError::ChannelClosed),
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

    fn resolve_request(sents: &Mutex<Sents>, id: u32, result: ResponseResult) {
        let Some(mut sender) = sents.lock().handlers.remove(&id) else {
            error!("received response does not match any sent request [id:{id}]");

            return;
        };

        let _ = sender.send(result);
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
