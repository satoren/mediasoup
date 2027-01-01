//! Distribution of what the owner of the Worker sends among the threads.

use super::{Worker, MAX_MESSAGES_AT_ONCE};
use crate::channel::{ChannelRequest, ChannelSocket, HandlerId};
use crate::error::Error;
use crate::logger::{ms_error, ms_warn_tag};
use crate::protocol::{
    OwnerMessage, OwnerMessageBody, OwnerNotification, RequestBody, ResponseData,
    WebRtcTransportListen, WorkerMessage,
};
use crate::rtc::router::Router;
use crate::sys;
use crate::threads::{
    LinkId, Message, ProducerCopy, ProducerKind, RemoteProducer, Threads, MAIN_THREAD,
};
use crate::types::DumpEntries;
use std::cell::Cell;
use std::collections::HashSet;
use std::mem;
use std::rc::Rc;

const MS_CLASS: &str = "Worker";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    Thread(usize),
    AllThreads,
}

/// What was requested to be closed, and the Routers that were requested to be created.
#[derive(Debug, Clone, Default)]
pub(super) struct Closing {
    /// Anything was closed.
    has_entities: bool,
    /// These are in all threads, which one after another are creating or closing them.
    has_web_rtc_servers: bool,
    router_ids: HashSet<String>,
}

impl Closing {
    pub(super) fn is_empty(&self) -> bool {
        !self.has_entities && !self.is_for_all_threads()
    }

    fn is_for_all_threads(&self) -> bool {
        self.has_web_rtc_servers || !self.router_ids.is_empty()
    }

    fn add(&mut self, message: &OwnerMessage) {
        use RequestBody as Body;

        match request_body(message) {
            Some(Body::WorkerCloseWebRtcServer(_)) => self.has_web_rtc_servers = true,
            Some(Body::WorkerCloseRouter(body)) => {
                self.router_ids.insert(body.router_id.clone());
            }
            Some(Body::WorkerCreateRouter(body)) => {
                self.router_ids.insert(body.router_id.clone());

                return;
            }
            Some(
                Body::RouterCloseTransport(_)
                | Body::TransportCloseProducer(_)
                | Body::TransportCloseDataProducer(_),
            ) => {}
            _ => return,
        }

        self.has_entities = true;
    }

    fn merge(&mut self, other: Self) {
        self.has_entities |= other.has_entities;
        self.has_web_rtc_servers |= other.has_web_rtc_servers;
        self.router_ids.extend(other.router_ids);
    }
}

/// Messages that wait for all threads, see [`Message::Barrier`].
pub(super) struct Waiting {
    closing: Closing,
    /// Each one with what was requested to be closed between the start of the wait and itself.
    messages: Vec<(OwnerMessage, Closing)>,
}

#[cfg(test)]
impl Waiting {
    pub(super) fn len(&self) -> usize {
        self.messages.len()
    }
}

impl Worker {
    /// Handles a message of the owner, or gives it to the thread that must do it.
    pub(super) fn dispatch_message(&mut self, message: OwnerMessage) {
        let shared = Rc::clone(&self.shared);
        let Some(threads) = shared.threads.threads() else {
            self.handle_message(message);

            return;
        };

        if let Some(after) = self.must_wait(&message, threads) {
            if let Some(waiting) = &mut self.waiting {
                waiting.messages.push((message, after));
            } else {
                self.start_waiting(vec![(message, Closing::default())]);
            }

            return;
        }

        self.closing.add(&message);

        match destination(&message, threads) {
            Destination::Thread(MAIN_THREAD) => self.handle_or_park_message(message),
            Destination::Thread(thread) => shared.threads.send(thread, Message::Owner(message)),
            Destination::AllThreads => self.handle_broadcast(message, None),
        }

        self.may_start_waiting();
        self.flush_threads();
    }

    /// Anything may be about a closed Router or WebRtcServer, so do not remember them forever.
    fn may_start_waiting(&mut self) {
        if self.waiting.is_none() && self.closing.is_for_all_threads() {
            self.start_waiting(Vec::new());
        }
    }

    fn start_waiting(&mut self, messages: Vec<(OwnerMessage, Closing)>) {
        self.waiting = Some(Waiting {
            closing: mem::take(&mut self.closing),
            messages,
        });
        // It must not overtake what was sent to other threads.
        self.flush_threads();
        self.shared.threads.send(MAIN_THREAD + 1, Message::Barrier);
        self.flush_threads();
    }

    /// The owner of the Worker does not wait for the reply when it closes something, so it expects that its
    /// id and its ports can be used from then on. And what it sends to something in several threads must
    /// not overtake the request that closes it.
    ///
    /// Returns what must be closed before handling the message, apart from what is already being waited
    /// for. `None` if it does not have to wait. What has nothing to do with it does not, since the other
    /// threads may be busy.
    fn must_wait(&self, message: &OwnerMessage, threads: &Threads) -> Option<Closing> {
        // NOTE: Everything is closed, so nothing else matters.
        if is_worker_close(message) || (self.waiting.is_none() && self.closing.is_empty()) {
            return None;
        }

        let uses_closed = self.uses_something_closed(message, threads);
        let router_id = if self.waiting.is_some() || !self.closing.router_ids.is_empty() {
            router_of(message, threads)
        } else {
            None
        };
        let is_related = |closing: &Closing| {
            (closing.has_entities && uses_closed)
                || (!is_for_all_threads(message)
                    && (closing.has_web_rtc_servers
                        || router_id
                            .as_ref()
                            .is_some_and(|id| closing.router_ids.contains(id))))
        };
        let must_wait = is_related(&self.closing)
            || self.waiting.as_ref().is_some_and(|waiting| {
                is_related(&waiting.closing)
                    // It would overtake them.
                    || uses_web_rtc_servers(message)
                    || (!waiting.messages.is_empty() && self.is_unknown(message, threads))
                    || waiting.messages.iter().any(|(other, _)| {
                        uses_web_rtc_servers(other)
                            || (router_id.is_some() && router_of(other, threads) == router_id)
                    })
            });

        must_wait.then(|| self.closing.clone())
    }

    /// Whether it is about something that does not exist, so a previous message may be about to create it.
    fn is_unknown(&self, message: &OwnerMessage, threads: &Threads) -> bool {
        let id = &message.handler_id;

        !id.is_empty()
            && threads.entity(id).is_none()
            && !self.routers.values().any(|router| router.id() == id)
    }

    /// Whether it is a request that may need the port or the id of something that is being closed, or that
    /// would show the Consumers that it has in other threads.
    fn uses_something_closed(&self, message: &OwnerMessage, threads: &Threads) -> bool {
        use RequestBody as Body;

        let (kind, id) = match request_body(message) {
            // Otherwise it uses a WebRtcServer.
            Some(Body::RouterCreateWebRtcTransport(body)) => {
                return matches!(body.listen, WebRtcTransportListen::Individual { .. });
            }
            Some(
                Body::WorkerCreateWebRtcServer(_)
                | Body::RouterCreatePlainTransport(_)
                | Body::RouterCreatePipeTransport(_)
                | Body::WorkerDump
                | Body::RouterDump
                | Body::TransportDump,
            ) => return true,
            // NOTE: The ids of other entities are never chosen by the application.
            Some(Body::TransportProduce(body)) => (ProducerKind::Media, &body.producer_id),
            Some(Body::TransportProduceData(body)) => (ProducerKind::Data, &body.data_producer_id),
            _ => return false,
        };

        threads.entity_thread(id).is_some()
            // This thread may not know yet that the copy that it has must be closed.
            || self
                .routers
                .values()
                .any(|router| router.has_producer(kind, id))
    }

    /// Handles some of what was sent by other threads. Returns `false` once there is nothing else.
    pub(super) fn handle_thread_messages(&mut self) -> bool {
        let shared = Rc::clone(&self.shared);
        let mut has_more = true;

        for _ in 0..MAX_MESSAGES_AT_ONCE {
            let Some(message) = shared.threads.next() else {
                has_more = false;

                break;
            };

            match message {
                Message::Output(message) => shared.channel.send(message),
                // Nothing else matters.
                _ if self.closed => {}
                Message::Link(id, message) => {
                    if let Some((router, transport)) = shared.threads.end(id) {
                        if let Some(router) = self.routers.get_mut(router) {
                            router.handle_link_message(transport, message, shared.clock.now_us());
                        }
                    }
                }
                Message::Owner(message) => {
                    self.handle_or_park_message(message);
                    // If it closed a Producer, the threads that have a copy must know it before its id is
                    // used again.
                    self.flush_threads();
                }
                Message::Broadcast { message, response } => {
                    self.handle_broadcast(message, Some(response));
                }
                Message::Barrier => self.handle_barrier(),
                Message::Undo { message, error } => {
                    self.undo(&message);
                    self.reject_broadcast(message, error);
                }
                Message::OpenLink { thread, producer } => self.open_link(thread, producer),
                Message::LinkOpened {
                    thread,
                    producer,
                    link,
                } => self.link_opened(thread, &producer, link),
                Message::Close | Message::Failed => self.close(),
            }
        }

        self.flush_threads();

        let dropped = self.shared.threads.take_dropped();

        if dropped > 0 {
            ms_warn_tag!(
                Rtp,
                "HandleThreadMessages",
                "other threads are too busy, {dropped} packets dropped"
            );
        }

        has_more
    }

    fn handle_barrier(&mut self) {
        let Some(threads) = self.shared.threads.threads() else {
            return;
        };
        let index = self.shared.threads.index();

        if index != MAIN_THREAD {
            let next = (index + 1) % threads.count();

            // So any thread has what was told to it before the main one goes on.
            self.flush_threads();
            self.shared.threads.send(next, Message::Barrier);

            return;
        }

        let Some(waiting) = self.waiting.take() else {
            return;
        };
        // NOTE: It was requested later than those that were waiting.
        let closing = mem::take(&mut self.closing);

        // NOTE: Any of them may make the following ones wait again.
        for (message, after) in waiting.messages {
            if self.closed {
                return;
            }

            self.closing.merge(after);
            self.dispatch_message(message);
        }

        self.closing.merge(closing);
        self.may_start_waiting();
    }

    /// Handles a message, unless something of other thread is needed first.
    fn handle_or_park_message(&mut self, message: OwnerMessage) {
        let Some((thread, producer)) = self.missing_producer(&message) else {
            self.handle_message(message);

            return;
        };

        if let Some(messages) = self.parked_messages.get_mut(&producer) {
            messages.push(message);

            return;
        }

        self.shared.threads.send(
            thread,
            Message::OpenLink {
                thread: self.shared.threads.index(),
                producer: producer.clone(),
            },
        );
        self.parked_messages.insert(producer, vec![message]);
    }

    /// Producer that a request needs and is in other thread, along with that thread.
    fn missing_producer(&self, message: &OwnerMessage) -> Option<(usize, RemoteProducer)> {
        let threads = self.shared.threads.threads()?;
        let (kind, id) = match request_body(message)? {
            RequestBody::TransportConsume(body) => (ProducerKind::Media, &body.producer_id),
            // NOTE: Removing it succeeds even if it was not added. And it must wait for the previous
            // ones.
            RequestBody::RtpObserverAddProducer(body)
            | RequestBody::RtpObserverRemoveProducer(body) => {
                (ProducerKind::Media, &body.producer_id)
            }
            RequestBody::TransportConsumeData(body) => (ProducerKind::Data, &body.data_producer_id),
            _ => return None,
        };
        let HandlerId::RouterEntity(router, _) =
            self.shared.registrator.handler(&message.handler_id)?
        else {
            return None;
        };
        let router = &self.routers[router];

        if router.has_producer(kind, id) {
            return None;
        }

        let entity = threads
            .entity(id)
            .filter(|entity| entity.thread != self.shared.threads.index())?;
        let producer = RemoteProducer {
            router_id: router.id().to_owned(),
            kind,
            id: id.clone(),
            serial: entity.serial,
        };

        Some((entity.thread, producer))
    }

    /// Other thread needs a Producer of this one.
    fn open_link(&mut self, thread: usize, producer: RemoteProducer) {
        // Otherwise it was closed, and that id is now the one of a newer Producer. A link with it may have been
        // requested too, and then there would be two copies.
        let is_current = self
            .shared
            .threads
            .threads()
            .and_then(|threads| threads.entity(&producer.id))
            .is_some_and(|entity| entity.serial == producer.serial);
        let link = self
            .router_mut(&producer.router_id)
            .filter(|_| is_current)
            .map_or(Ok(None), |router| {
                router.open_link(producer.kind, &producer.id, thread)
            })
            .unwrap_or_else(|error| {
                ms_error!("OpenLink", "cannot open link: {error}");

                None
            });

        self.shared.threads.send(
            thread,
            Message::LinkOpened {
                thread: self.shared.threads.index(),
                producer,
                link,
            },
        );
    }

    /// Now the requests that were waiting for it can be handled.
    fn link_opened(
        &mut self,
        thread: usize,
        producer: &RemoteProducer,
        link: Option<(LinkId, ProducerCopy)>,
    ) {
        let mut is_created = false;

        // NOTE: If the Router is not here anymore it is being closed in all threads.
        if let (Some((id, copy)), Some(router)) = (link, self.router_mut(&producer.router_id)) {
            match router.create_copy(id, thread, copy) {
                Ok(()) => is_created = true,
                Err(error) => ms_error!("LinkOpened", "cannot create copy of Producer: {error}"),
            }
        }

        // NOTE: Without the Producer they fail as if there were no threads.
        for message in self.parked_messages.remove(producer).unwrap_or_default() {
            if is_created {
                // The copy may have been closed because the previous ones do not use it anymore.
                self.handle_or_park_message(message);
            } else {
                self.handle_message(message);
            }
        }

        // They may have failed.
        if let Some(router) = self.router_mut(&producer.router_id) {
            router.may_close_copy(producer.kind, &producer.id);
        }
    }

    fn router_mut(&mut self, id: &str) -> Option<&mut Router> {
        self.routers.values_mut().find(|router| router.id() == id)
    }

    /// Handles a request that all threads must handle, and gives it to the next one.
    fn handle_broadcast(&mut self, message: OwnerMessage, previous_response: Option<ResponseData>) {
        let Some(result) = self.handle_captured_request(&message) else {
            return;
        };
        let threads = &self.shared.threads;
        let next = threads.index() + 1;

        match result {
            Ok(response) => {
                let response = merge_responses(previous_response, response);

                if threads
                    .threads()
                    .is_some_and(|threads| next < threads.count())
                {
                    threads.send(next, Message::Broadcast { message, response });
                } else {
                    self.reply_broadcast(&message, Ok(response));
                }
            }
            Err(error) => self.reject_broadcast(message, error),
        }
    }

    /// Returns what would be replied to the request. `None` if the message is not one.
    fn handle_captured_request(
        &mut self,
        message: &OwnerMessage,
    ) -> Option<Result<ResponseData, Error>> {
        let OwnerMessageBody::Request { id, body } = &message.body else {
            return None;
        };
        let reply = Rc::new(Cell::new(None));
        let channel = ChannelSocket::new({
            let reply = Rc::clone(&reply);

            move |message| {
                if let WorkerMessage::Response { result, .. } = message {
                    reply.set(Some(result));
                }
            }
        });
        let request = ChannelRequest::new(&channel, *id, body.method(), &message.handler_id);

        if let Err(error) = self.handle_request(&request, body.clone()) {
            request.reject(error);
        }

        reply.take()
    }

    fn reply_broadcast(&self, message: &OwnerMessage, result: Result<ResponseData, Error>) {
        if let OwnerMessageBody::Request { id, .. } = message.body {
            self.shared
                .channel
                .send(WorkerMessage::Response { id, result });
        }
    }

    /// The request failed in this thread, or this one has undone it. It is rejected once the previous ones
    /// have undone it too, since the owner of the Worker may try again with the same ports.
    fn reject_broadcast(&self, message: OwnerMessage, error: Error) {
        match self.shared.threads.index().checked_sub(1) {
            Some(previous) => self
                .shared
                .threads
                .send(previous, Message::Undo { message, error }),
            None => self.reply_broadcast(&message, Err(error)),
        }
    }

    /// A later thread failed to create what this one created.
    fn undo(&mut self, message: &OwnerMessage) {
        let result = match request_body(message) {
            Some(RequestBody::WorkerCreateRouter(body)) => {
                self.close_router(&body.router_id, "undo")
            }
            Some(RequestBody::WorkerCreateWebRtcServer(body)) => {
                self.close_web_rtc_server(&body.web_rtc_server_id, "undo")
            }
            _ => Ok(()),
        };

        if let Err(error) = result {
            ms_error!("Undo", "cannot undo request: {error}");
        }
    }
}

fn request_body(message: &OwnerMessage) -> Option<&RequestBody> {
    match &message.body {
        OwnerMessageBody::Request { body, .. } => Some(body),
        OwnerMessageBody::Notification(_) => None,
    }
}

/// Whether it is about the Worker rather than about something of a Router.
fn is_for_all_threads(message: &OwnerMessage) -> bool {
    use RequestBody as Body;

    match &message.body {
        OwnerMessageBody::Request { body, .. } => matches!(
            body,
            Body::WorkerDump
                | Body::WorkerGetResourceUsage
                | Body::WorkerUpdateSettings(_)
                | Body::WorkerCreateRouter(_)
                | Body::WorkerCloseRouter(_)
                | Body::WorkerCreateWebRtcServer(_)
                | Body::WorkerCloseWebRtcServer(_)
        ),
        OwnerMessageBody::Notification(_) => is_worker_close(message),
    }
}

fn is_worker_close(message: &OwnerMessage) -> bool {
    matches!(
        message.body,
        OwnerMessageBody::Notification(OwnerNotification::WorkerClose)
    )
}

fn uses_web_rtc_servers(message: &OwnerMessage) -> bool {
    matches!(
        request_body(message),
        Some(RequestBody::WorkerCreateWebRtcServer(_) | RequestBody::WorkerCloseWebRtcServer(_))
    )
}

/// Id of the Router that a message is about, if any.
fn router_of(message: &OwnerMessage, threads: &Threads) -> Option<String> {
    match request_body(message) {
        Some(RequestBody::WorkerCreateRouter(body) | RequestBody::WorkerCloseRouter(body)) => {
            Some(body.router_id.clone())
        }
        // NOTE: Otherwise it is the Router itself, or something that does not exist.
        _ => threads
            .router_of_entity(&message.handler_id)
            .or_else(|| Some(message.handler_id.clone()).filter(|id| !id.is_empty())),
    }
}

fn destination(message: &OwnerMessage, threads: &Threads) -> Destination {
    use RequestBody as Body;

    let handler_id = &message.handler_id;
    // NOTE: If nobody has it, the main thread will tell it.
    let thread_of =
        |id: &str| Destination::Thread(threads.entity_thread(id).unwrap_or(MAIN_THREAD));
    // NOTE: If the id is already used, the thread that has it rejects it.
    let place = |id: &str| Destination::Thread(threads.place_transport(handler_id, id));
    let body = match &message.body {
        OwnerMessageBody::Request { body, .. } => body,
        OwnerMessageBody::Notification(OwnerNotification::WorkerClose) => {
            return Destination::Thread(MAIN_THREAD);
        }
        OwnerMessageBody::Notification(_) => return thread_of(handler_id),
    };

    match body {
        Body::WorkerDump
        | Body::WorkerGetResourceUsage
        | Body::WorkerUpdateSettings(_)
        | Body::WorkerCreateRouter(_)
        | Body::WorkerCloseRouter(_)
        | Body::WorkerCreateWebRtcServer(_)
        | Body::WorkerCloseWebRtcServer(_) => Destination::AllThreads,
        // NOTE: It may be wrongly sent to something that is only in a thread.
        Body::RouterDump | Body::WebRtcServerDump => threads
            .entity_thread(handler_id)
            .map_or(Destination::AllThreads, Destination::Thread),
        Body::RouterCreateWebRtcTransport(body) => place(&body.transport_id),
        Body::RouterCreatePlainTransport(body) => place(&body.transport_id),
        Body::RouterCreatePipeTransport(body) => place(&body.transport_id),
        Body::RouterCreateDirectTransport(body) => place(&body.transport_id),
        Body::RouterCreateAudioLevelObserver(body) => thread_of(&body.rtp_observer_id),
        Body::RouterCreateActiveSpeakerObserver(body) => thread_of(&body.rtp_observer_id),
        Body::RouterCloseTransport(body) => thread_of(&body.transport_id),
        Body::RouterCloseRtpObserver(body) => thread_of(&body.rtp_observer_id),
        _ => thread_of(handler_id),
    }
}

/// If so, it counts as a Transport of the thread since it was given to it, see
/// [`Threads::place_transport()`].
pub(super) fn creates_transport(body: &RequestBody) -> bool {
    use RequestBody as Body;

    matches!(
        body,
        Body::RouterCreateWebRtcTransport(_)
            | Body::RouterCreatePlainTransport(_)
            | Body::RouterCreatePipeTransport(_)
            | Body::RouterCreateDirectTransport(_)
    )
}

/// Adds the response of a thread to the merged one of the previous threads.
fn merge_responses(previous: Option<ResponseData>, response: ResponseData) -> ResponseData {
    use ResponseData as Data;

    match (previous, response) {
        // NOTE: Routers and WebRtcServers are in all threads.
        (Some(Data::WorkerDump(mut dump)), Data::WorkerDump(other)) => {
            let handlers = &mut dump.channel_message_handlers;
            let others = other.channel_message_handlers;

            merge_unique(
                &mut handlers.channel_request_handlers,
                others.channel_request_handlers,
            );
            merge_unique(
                &mut handlers.channel_notification_handlers,
                others.channel_notification_handlers,
            );

            Data::WorkerDump(dump)
        }
        (Some(Data::WorkerResourceUsage(usage)), Data::WorkerResourceUsage(other)) => {
            Data::WorkerResourceUsage(Box::new(sys::merge_resource_usage(&usage, &other)))
        }
        (Some(Data::WebRtcServerDump(mut dump)), Data::WebRtcServerDump(other)) => {
            dump.udp_sockets.extend(other.udp_sockets);
            dump.tcp_servers.extend(other.tcp_servers);
            dump.webrtc_transport_ids.extend(other.webrtc_transport_ids);
            dump.local_ice_username_fragments
                .extend(other.local_ice_username_fragments);

            Data::WebRtcServerDump(dump)
        }
        (Some(Data::RouterDump(mut dump)), Data::RouterDump(other)) => {
            merge_entries(
                &mut dump.map_producer_id_consumer_ids,
                other.map_producer_id_consumer_ids,
            );
            merge_entries(
                &mut dump.map_producer_id_observer_ids,
                other.map_producer_id_observer_ids,
            );
            merge_entries(
                &mut dump.map_data_producer_id_data_consumer_ids,
                other.map_data_producer_id_data_consumer_ids,
            );
            dump.transport_ids.extend(other.transport_ids);
            dump.rtp_observer_ids.extend(other.rtp_observer_ids);
            dump.map_consumer_id_producer_id
                .extend(other.map_consumer_id_producer_id);
            dump.map_data_consumer_id_data_producer_id
                .extend(other.map_data_consumer_id_data_producer_id);

            Data::RouterDump(dump)
        }
        (_, response) => response,
    }
}

/// Copies of Producers have the same id.
fn merge_entries(
    entries: &mut Vec<DumpEntries<String, String>>,
    others: Vec<DumpEntries<String, String>>,
) {
    for other in others {
        match entries.iter_mut().find(|entry| entry.key == other.key) {
            Some(entry) => entry.values.extend(other.values),
            None => entries.push(other),
        }
    }
}

fn merge_unique(ids: &mut Vec<String>, others: Vec<String>) {
    let known: HashSet<_> = mem::take(ids).into_iter().chain(others).collect();

    ids.extend(known);
}
