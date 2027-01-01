//! Distribution of what the owner of the Worker sends among the threads.

use super::Worker;
use crate::channel::{ChannelRequest, HandlerId, Reply};
use crate::error::{Error, Result};
use crate::fbs::channel::{
    ChannelNotificationBodyRef, ChannelRequestBodyRef, ChannelRequestRef,
    ChannelRequestResponseBody, ChannelSocketMessageBodyRef, ChannelSocketMessageRef,
};
use crate::fbs::rtc::WebRtcTransportListenRef;
use crate::logger::{ms_error, ms_warn_tag};
use crate::rtc::router::Router;
use crate::threads::{
    LinkId, Message, ProducerCopy, ProducerKind, RemoteProducer, Threads, MAIN_THREAD,
};
use planus::ReadAsRoot;
use std::cell::RefCell;
use std::collections::HashSet;
use std::mem;
use std::rc::Rc;

const MS_CLASS: &str = "Worker";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    Thread(usize),
    AllThreads,
}

impl Worker {
    /// Handles a message received through the channel, or gives it to the thread that must do it.
    pub(super) fn dispatch_message(&mut self, message: &[u8]) {
        if let Some(messages) = &mut self.waiting_messages {
            messages.push(message.to_vec());

            return;
        }

        if let Some(threads) = self.shared.threads.threads() {
            // The owner of the Worker does not wait for the reply when it closes something, so it expects
            // that its id and its ports can be used from then on.
            let must_wait = (self.is_closing_entities && uses_something_closed(message, threads))
                // It would overtake the previous one.
                || (self.is_closing_in_all_threads && !is_for_all_threads(message));

            if must_wait {
                self.is_closing_entities = false;
                self.is_closing_in_all_threads = false;
                self.waiting_messages = Some(vec![message.to_vec()]);
                self.shared.threads.send(MAIN_THREAD + 1, Message::Barrier);
                self.flush_threads();

                return;
            }

            if closes_something(message) {
                self.is_closing_entities = true;
                self.is_closing_in_all_threads |= is_for_all_threads(message);
            }
        }

        let destination = match self.shared.threads.threads() {
            // NOTE: Wrong messages are reported by the main thread.
            Some(threads) => {
                destination(message, threads).unwrap_or(Destination::Thread(MAIN_THREAD))
            }
            None => Destination::Thread(MAIN_THREAD),
        };

        match destination {
            Destination::Thread(MAIN_THREAD) => self.handle_or_park_message(message),
            Destination::Thread(thread) => {
                self.shared
                    .threads
                    .send(thread, Message::Channel(message.to_vec()));
            }
            Destination::AllThreads => self.handle_broadcast(message.to_vec(), None),
        }

        self.flush_threads();
    }

    /// Handles what was sent by other threads.
    pub(super) fn handle_thread_messages(&mut self) {
        let shared = Rc::clone(&self.shared);
        let now_us = shared.clock.now_us();
        let mut messages = shared.threads.take().into_iter().peekable();

        while let Some(message) = messages.next() {
            match message {
                Message::Output(message) => shared.channel.write(&message),
                // Nothing else matters.
                _ if self.closed => {}
                Message::Link(id, message) => shared.net.batched(|| {
                    let mut next = Some((id, message));

                    while let Some((id, message)) = next {
                        if let Some((router, transport)) = shared.threads.end(id) {
                            if let Some(router) = self.routers.get_mut(router) {
                                router.handle_link_message(transport, message, now_us);
                            }
                        }

                        next = match messages.next_if(|next| matches!(next, Message::Link(..))) {
                            Some(Message::Link(id, message)) => Some((id, message)),
                            _ => None,
                        };
                    }
                }),
                Message::Channel(message) => {
                    self.handle_or_park_message(&message);
                    // If it closed a Producer, the threads that have a copy must know it before its id is
                    // used again.
                    self.flush_threads();
                }
                Message::Broadcast { message, response } => {
                    self.handle_broadcast(message, response);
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

        // NOTE: Any of them may make the following ones wait again.
        for message in self.waiting_messages.take().unwrap_or_default() {
            if self.closed {
                return;
            }

            self.dispatch_message(&message);
        }
    }

    /// Handles a message, unless something of other thread is needed first.
    fn handle_or_park_message(&mut self, message: &[u8]) {
        let Some((thread, producer)) = self.missing_producer(message) else {
            self.handle_message(message);

            return;
        };

        if let Some(messages) = self.parked_messages.get_mut(&producer) {
            messages.push(message.to_vec());

            return;
        }

        self.shared.threads.send(
            thread,
            Message::OpenLink {
                thread: self.shared.threads.index(),
                producer: producer.clone(),
            },
        );
        self.parked_messages
            .insert(producer, vec![message.to_vec()]);
    }

    /// Producer that a request needs and is in other thread, along with that thread.
    fn missing_producer(&self, message: &[u8]) -> Option<(usize, RemoteProducer)> {
        let threads = self.shared.threads.threads()?;

        let request = parse_request(message)?;
        let (kind, id) = match request.body().ok()? {
            ChannelRequestBodyRef::TransportConsume(body) => {
                (ProducerKind::Media, body.producer_id().ok()?)
            }
            ChannelRequestBodyRef::RtpObserverAddProducer(body) => {
                (ProducerKind::Media, body.producer_id().ok()?)
            }
            // NOTE: It succeeds even if it was not added. And it must wait for the previous ones.
            ChannelRequestBodyRef::RtpObserverRemoveProducer(body) => {
                (ProducerKind::Media, body.producer_id().ok()?)
            }
            ChannelRequestBodyRef::TransportConsumeData(body) => {
                (ProducerKind::Data, body.data_producer_id().ok()?)
            }
            _ => return None,
        };
        let HandlerId::RouterEntity(router, _) = self
            .shared
            .registrator
            .handler(request.handler_id().ok()?)?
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
            id: id.to_owned(),
            serial: entity.serial,
        };

        Some((entity.thread, producer))
    }

    /// Other thread needs a Producer of this one.
    fn open_link(&mut self, thread: usize, producer: RemoteProducer) {
        let link = self
            .router_mut(&producer.router_id)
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
                self.handle_or_park_message(&message);
            } else {
                self.handle_message(&message);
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
    fn handle_broadcast(
        &mut self,
        message: Vec<u8>,
        previous_response: Option<ChannelRequestResponseBody>,
    ) {
        let shared = Rc::clone(&self.shared);
        let index = shared.threads.index();
        let num_threads = shared
            .threads
            .threads()
            .map_or(1, |threads| threads.count());
        let request = || {
            parse_request(&message)
                .and_then(|request| ChannelRequest::new(&shared.channel, request).ok())
        };
        let captured = RefCell::new(None);
        let (Some(request), Some(mut captured_request)) = (request(), request()) else {
            return;
        };

        captured_request.capture_reply(&captured);

        if let Err(error) = self.handle_request(&captured_request) {
            captured_request.reject(&error);
        }

        let reply: Reply = match captured.take() {
            Some(Ok(response)) => Ok(merge_responses(previous_response, response)),
            Some(Err(error)) => {
                self.reject_broadcast(message, error);

                return;
            }
            None => return,
        };

        match reply {
            Ok(response) if index + 1 < num_threads => {
                shared.threads.send(
                    index + 1,
                    Message::Broadcast {
                        message: message.clone(),
                        response,
                    },
                );
            }
            reply => request.reply(reply),
        }
    }

    /// The request failed in this thread, or this one has undone it. It is rejected once the previous ones
    /// have undone it too, since the owner of the Worker may try again with the same ports.
    fn reject_broadcast(&self, message: Vec<u8>, error: Error) {
        match self.shared.threads.index().checked_sub(1) {
            Some(previous) => self
                .shared
                .threads
                .send(previous, Message::Undo { message, error }),
            None => {
                if let Some(request) = parse_request(&message)
                    .and_then(|request| ChannelRequest::new(&self.shared.channel, request).ok())
                {
                    request.reply(Err(error));
                }
            }
        }
    }

    /// A later thread failed to create what this one created.
    fn undo(&mut self, message: &[u8]) {
        let Some(Ok(body)) = parse_request(message).map(|request| request.body()) else {
            return;
        };
        let result = match body {
            ChannelRequestBodyRef::WorkerCreateRouter(body) => body
                .router_id()
                .map_err(Into::into)
                .and_then(|id| self.close_router(id, "undo")),
            ChannelRequestBodyRef::WorkerCreateWebRtcServer(body) => body
                .web_rtc_server_id()
                .map_err(Into::into)
                .and_then(|id| self.close_web_rtc_server(id, "undo")),
            _ => Ok(()),
        };

        if let Err(error) = result {
            ms_error!("Undo", "cannot undo request: {error}");
        }
    }
}

fn parse_request(message: &[u8]) -> Option<ChannelRequestRef<'_>> {
    match ChannelSocketMessageRef::read_as_root(message)
        .and_then(|message| message.data())
        .ok()?
    {
        ChannelSocketMessageBodyRef::ChannelRequest(request) => Some(request),
        _ => None,
    }
}

/// Whether it is a request that may need the port or the id of something that is being closed.
fn uses_something_closed(message: &[u8], threads: &Threads) -> bool {
    use ChannelRequestBodyRef as Body;

    let Some(Ok(body)) = parse_request(message).map(|request| request.body()) else {
        return false;
    };
    let id = match &body {
        Body::RouterCreateWebRtcTransport(body) => {
            let listens = body.options().and_then(|options| options.listen());

            // Otherwise it uses a WebRtcServer.
            return matches!(
                listens,
                Ok(WebRtcTransportListenRef::WebRtcTransportListenIndividual(_))
            );
        }
        Body::WorkerCreateWebRtcServer(_)
        | Body::RouterCreatePlainTransport(_)
        | Body::RouterCreatePipeTransport(_) => return true,
        // NOTE: The ids of other entities are never chosen by the application.
        Body::TransportProduce(body) => body.producer_id(),
        Body::TransportProduceData(body) => body.data_producer_id(),
        _ => return false,
    };

    id.is_ok_and(|id| threads.entity_thread(id).is_some())
}

/// Whether it is about the Worker rather than about something of a Router.
fn is_for_all_threads(message: &[u8]) -> bool {
    use ChannelRequestBodyRef as Body;

    let Ok(message) = ChannelSocketMessageRef::read_as_root(message).and_then(|it| it.data())
    else {
        return false;
    };

    match message {
        ChannelSocketMessageBodyRef::ChannelRequest(request) => matches!(
            request.body(),
            Ok(Body::WorkerDump(_)
                | Body::WorkerGetResourceUsage(_)
                | Body::WorkerUpdateSettings(_)
                | Body::WorkerCreateRouter(_)
                | Body::WorkerCloseRouter(_)
                | Body::WorkerCreateWebRtcServer(_)
                | Body::WorkerCloseWebRtcServer(_))
        ),
        ChannelSocketMessageBodyRef::ChannelNotification(notification) => matches!(
            notification.body(),
            Ok(ChannelNotificationBodyRef::WorkerClose(_))
        ),
        _ => false,
    }
}

fn closes_something(message: &[u8]) -> bool {
    use ChannelRequestBodyRef as Body;

    matches!(
        parse_request(message).map(|request| request.body()),
        Some(Ok(Body::WorkerCloseWebRtcServer(_)
            | Body::WorkerCloseRouter(_)
            | Body::RouterCloseTransport(_)
            | Body::TransportCloseProducer(_)
            | Body::TransportCloseDataProducer(_)))
    )
}

/// Fails if the message is wrong.
fn destination(message: &[u8], threads: &Threads) -> Result<Destination> {
    use ChannelRequestBodyRef as Body;

    // NOTE: If nobody has it, the main thread will tell it.
    let thread_of = |id| Destination::Thread(threads.entity_thread(id).unwrap_or(MAIN_THREAD));

    let message = ChannelSocketMessageRef::read_as_root(message)?.data()?;
    let place = |id: &str| -> Result<_> {
        let ChannelSocketMessageBodyRef::ChannelRequest(request) = &message else {
            unreachable!("it is a request");
        };

        Ok(Destination::Thread(
            threads.place_transport(request.handler_id()?, id),
        ))
    };

    Ok(match &message {
        ChannelSocketMessageBodyRef::ChannelRequest(request) => match request.body()? {
            Body::WorkerDump(_)
            | Body::WorkerUpdateSettings(_)
            | Body::WorkerCreateRouter(_)
            | Body::WorkerCloseRouter(_)
            | Body::WorkerCreateWebRtcServer(_)
            | Body::WorkerCloseWebRtcServer(_) => Destination::AllThreads,
            // NOTE: It may be wrongly sent to something that is only in a thread.
            Body::RouterDump(_) | Body::WebRtcServerDump(_) => threads
                .entity_thread(request.handler_id()?)
                .map_or(Destination::AllThreads, Destination::Thread),
            // NOTE: It is the one of the process.
            Body::WorkerGetResourceUsage(_) => Destination::Thread(MAIN_THREAD),
            // NOTE: If the id is already used, the thread that has it rejects it.
            Body::RouterCreateWebRtcTransport(body) => place(body.transport_id()?)?,
            Body::RouterCreatePlainTransport(body) => place(body.transport_id()?)?,
            Body::RouterCreatePipeTransport(body) => place(body.transport_id()?)?,
            Body::RouterCreateDirectTransport(body) => place(body.transport_id()?)?,
            Body::RouterCreateAudioLevelObserver(body) => thread_of(body.rtp_observer_id()?),
            Body::RouterCreateActiveSpeakerObserver(body) => thread_of(body.rtp_observer_id()?),
            Body::RouterCloseTransport(body) => thread_of(body.transport_id()?),
            Body::RouterCloseRtpObserver(body) => thread_of(body.rtp_observer_id()?),
            _ => thread_of(request.handler_id()?),
        },
        ChannelSocketMessageBodyRef::ChannelNotification(notification) => {
            match notification.body()? {
                ChannelNotificationBodyRef::WorkerClose(_) => Destination::Thread(MAIN_THREAD),
                _ => thread_of(notification.handler_id()?),
            }
        }
        _ => Destination::Thread(MAIN_THREAD),
    })
}

/// If so, it counts as a Transport of the thread since it was given to it, see
/// [`Threads::place_transport()`].
pub(super) fn creates_transport(body: &ChannelRequestBodyRef<'_>) -> bool {
    use ChannelRequestBodyRef as Body;

    matches!(
        body,
        Body::RouterCreateWebRtcTransport(_)
            | Body::RouterCreatePlainTransport(_)
            | Body::RouterCreatePipeTransport(_)
            | Body::RouterCreateDirectTransport(_)
    )
}

/// Adds the response of a thread to the merged one of the previous threads.
fn merge_responses(
    previous: Option<ChannelRequestResponseBody>,
    response: Option<ChannelRequestResponseBody>,
) -> Option<ChannelRequestResponseBody> {
    use ChannelRequestResponseBody as Body;

    match (previous, response) {
        // NOTE: Routers and WebRtcServers are in all threads.
        (Some(Body::WorkerDump(mut dump)), Some(Body::WorkerDump(other))) => {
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

            Some(Body::WorkerDump(dump))
        }
        (Some(Body::WebRtcServerDump(mut dump)), Some(Body::WebRtcServerDump(other))) => {
            dump.udp_sockets.extend(other.udp_sockets);
            dump.tcp_servers.extend(other.tcp_servers);
            dump.web_rtc_transport_ids
                .extend(other.web_rtc_transport_ids);
            dump.local_ice_username_fragments
                .extend(other.local_ice_username_fragments);

            Some(Body::WebRtcServerDump(dump))
        }
        (Some(Body::RouterDump(mut dump)), Some(Body::RouterDump(other))) => {
            // Copies of Producers have the same id.
            macro_rules! merge_maps {
                ($map:ident, $key:ident, $values:ident) => {
                    for entry in other.$map {
                        match dump.$map.iter_mut().find(|it| it.$key == entry.$key) {
                            Some(existing) => existing.$values.extend(entry.$values),
                            None => dump.$map.push(entry),
                        }
                    }
                };
            }

            merge_maps!(map_producer_id_consumer_ids, producer_id, consumer_ids);
            merge_maps!(map_producer_id_observer_ids, producer_id, observer_ids);
            merge_maps!(
                map_data_producer_id_data_consumer_ids,
                data_producer_id,
                data_consumer_ids
            );
            dump.transport_ids.extend(other.transport_ids);
            dump.rtp_observer_ids.extend(other.rtp_observer_ids);
            dump.map_consumer_id_producer_id
                .extend(other.map_consumer_id_producer_id);
            dump.map_data_consumer_id_data_producer_id
                .extend(other.map_data_consumer_id_data_producer_id);

            Some(Body::RouterDump(dump))
        }
        (_, response) => response,
    }
}

fn merge_unique(ids: &mut Vec<String>, others: Vec<String>) {
    let known: HashSet<_> = mem::take(ids).into_iter().chain(others).collect();

    ids.extend(known);
}
