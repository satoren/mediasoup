//! Worker and its event loop.

use crate::channel::{ChannelRequest, ChannelSocket, HandlerId, ResponseData, Waker, WorkerInput};
use crate::error::{ms_new_error, ms_new_not_found_error, Result};
use crate::fbs;
use crate::fbs::channel::{
    ChannelNotificationBody, ChannelNotificationBodyRef, ChannelRequestBodyRef,
    ChannelRequestResponseBody, ChannelSocketMessageBodyRef, ChannelSocketMessageRef,
};
use crate::logger::ms_error;
use crate::net::NetEvent;
use crate::rtc::dtls::DtlsContext;
use crate::rtc::keys::{RouterKey, WebRtcServerKey};
use crate::rtc::router::Router;
use crate::rtc::web_rtc_server::WebRtcServer;
use crate::settings;
use crate::shared::{Shared, SocketOwner};
use crate::sys;
use crate::types::WorkerDump;
use mio::event::Event;
use mio::{Events, Poll, Token};
use planus::ReadAsRoot;
use slotmap::SlotMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::{io, mem, process};

#[cfg(test)]
mod tests;

const MS_CLASS: &str = "Worker";

const CHANNEL_TOKEN: Token = Token(0);

const EVENTS_CAPACITY: usize = 1024;

/// Packets do not wait longer than this for the events and messages that remain to be handled.
const MAX_SEND_DELAY_US: i64 = 500;

/// Runs a Worker until it is closed.
pub(crate) fn run(channel: &Rc<ChannelSocket>, mut input: impl WorkerInput) -> io::Result<()> {
    let mut poll = Poll::new()?;
    let mut events = Events::with_capacity(EVENTS_CAPACITY);
    let mio_waker = Arc::new(mio::Waker::new(poll.registry(), CHANNEL_TOKEN)?);
    let waker = Waker::new(&mio_waker);

    // The owner only knows the waker once we read, so do it as soon as the loop starts.
    mio_waker.wake()?;

    let dtls_context = match settings::dtls_files() {
        Some((certificate, private_key)) => DtlsContext::from_files(&certificate, &private_key),
        None => DtlsContext::generate(),
    }
    .map_err(|error| io::Error::other(error.to_string()))?;
    let mut worker = Worker::new(Rc::new(Shared::new(
        Rc::clone(channel),
        poll.registry().try_clone()?,
        dtls_context,
    )));

    // Tell the other side that we are running.
    channel.notify(
        process::id().to_string(),
        ChannelNotificationBody::WorkerRunning(Box::new(fbs::WorkerRunningNotification {})),
    );

    while !worker.closed {
        match poll.poll(&mut events, worker.poll_timeout()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }

        worker.handle_timeout();

        for event in &events {
            match event.token() {
                CHANNEL_TOKEN => {
                    while !worker.closed {
                        let Some(message) = input.next(&waker) else {
                            break;
                        };

                        worker.handle_message(message);
                    }
                }
                _ => worker.handle_net_event(event),
            }

            if worker.closed {
                break;
            }
        }

        worker.shared.net.flush();
    }

    Ok(())
}

struct Worker {
    shared: Rc<Shared>,
    routers: SlotMap<RouterKey, Router>,
    web_rtc_servers: SlotMap<WebRtcServerKey, WebRtcServer>,
    /// Last time in which packets were sent because of [`MAX_SEND_DELAY_US`].
    flushed_us: i64,
    closed: bool,
}

impl Worker {
    fn new(shared: Rc<Shared>) -> Self {
        Self {
            shared,
            routers: SlotMap::default(),
            web_rtc_servers: SlotMap::default(),
            flushed_us: 0,
            closed: false,
        }
    }

    fn close(&mut self) {
        if mem::replace(&mut self.closed, true) {
            return;
        }

        // NOTE: Routers must be closed before the WebRtcServers that they use, and everything must
        // be closed before the channel since that may emit notifications.
        for (_, mut router) in self.routers.drain() {
            router.close();
        }

        self.web_rtc_servers.clear();
        self.shared.channel.close();
    }

    /// Time to wait for events.
    fn poll_timeout(&self) -> Option<Duration> {
        if self.shared.net.has_pending_reads() {
            return Some(Duration::ZERO);
        }

        let deadline_us = [
            self.shared.net.next_timeout(),
            self.shared.timers.borrow_mut().next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()?;
        let timeout_us = deadline_us.saturating_sub(self.shared.clock.now_us());

        Some(Duration::from_micros(timeout_us.max(0) as u64))
    }

    fn handle_timeout(&mut self) {
        let shared = Rc::clone(&self.shared);
        let now_us = shared.clock.now_us();

        shared
            .net
            .handle_timeout(now_us, |event| self.handle_packet(event, now_us));
        shared
            .net
            .handle_pending_reads(now_us, |event| self.handle_packet(event, now_us));

        loop {
            // NOTE: Do not hold the borrow while handling it.
            let expired = shared.timers.borrow_mut().pop_expired(now_us);
            let Some((router, entity)) = expired else {
                break;
            };

            if let Some(router) = self.routers.get_mut(router) {
                router.handle_entity_timeout(entity, now_us);
            }
        }
    }

    /// Sends the packets that wait if it has been long since the last time. The more they wait the
    /// more of them are sent at once, but they were already told to the bandwidth estimation as sent.
    fn flush_if_due(&mut self) {
        let now_us = self.shared.clock.now_us();

        if now_us - self.flushed_us >= MAX_SEND_DELAY_US {
            self.shared.net.flush();
            self.flushed_us = now_us;
        }
    }

    fn handle_net_event(&mut self, event: &Event) {
        self.flush_if_due();

        let shared = Rc::clone(&self.shared);
        let now_us = shared.clock.now_us();

        shared
            .net
            .handle_event(event, now_us, |event| self.handle_packet(event, now_us));
    }

    fn handle_packet(&mut self, event: NetEvent<'_, SocketOwner>, now_us: i64) {
        let (NetEvent::Packet { owner, .. } | NetEvent::TcpConnectionClosed { owner, .. }) = event;

        match owner {
            SocketOwner::Transport(router, transport) => {
                if let Some(router) = self.routers.get_mut(router) {
                    router.handle_net_event(transport, event, now_us);
                }
            }
            SocketOwner::WebRtcServer(server) => {
                let Some(server) = self.web_rtc_servers.get(server) else {
                    return;
                };
                let transport = match &event {
                    NetEvent::Packet { source, data, .. } => {
                        server.listener.transport_for_packet(source, data)
                    }
                    NetEvent::TcpConnectionClosed { socket_id, .. } => {
                        server.listener.transport_for_connection(*socket_id)
                    }
                };

                if let Some((router, transport)) = transport {
                    if let Some(router) = self.routers.get_mut(router) {
                        router.handle_net_event(transport, event, now_us);
                    }
                }
            }
        }
    }

    fn handle_message(&mut self, message: &[u8]) {
        const FUNC: &str = "HandleMessage";

        self.flush_if_due();

        match ChannelSocketMessageRef::read_as_root(message).and_then(|message| message.data()) {
            Ok(ChannelSocketMessageBodyRef::ChannelRequest(request)) => {
                let shared = Rc::clone(&self.shared);

                match ChannelRequest::new(&shared.channel, request) {
                    Ok(request) => {
                        if let Err(error) = self.handle_request(&request) {
                            request.reject(&error);
                        }
                    }
                    Err(error) => ms_error!(FUNC, "discarding wrong request: {error}"),
                }
            }
            Ok(ChannelSocketMessageBodyRef::ChannelNotification(notification)) => {
                if let Err(error) = self.handle_notification(notification) {
                    ms_error!(FUNC, "notification failed: {error}");
                }
            }
            Ok(_) => ms_error!(FUNC, "discarding wrong Channel data"),
            Err(error) => ms_error!(FUNC, "discarding wrong Channel data: {error}"),
        }
    }

    fn handle_request(&mut self, request: &ChannelRequest<'_>) -> Result<()> {
        const FUNC: &str = "HandleRequest";

        let method = request.method;

        match request.body {
            ChannelRequestBodyRef::WorkerDump(_) => {
                request.accept_with_data(ResponseData::WorkerDump(Box::new(self.dump())));
            }
            ChannelRequestBodyRef::WorkerGetResourceUsage(_) => {
                request.accept_with(ChannelRequestResponseBody::WorkerGetResourceUsageResponse(
                    Box::new(sys::resource_usage().map_err(|error| {
                        ms_new_error!("HandleRequest", "cannot get resource usage: {error}")
                    })?),
                ));
            }
            ChannelRequestBodyRef::WorkerUpdateSettings(body) => {
                settings::handle_update_request(request, body)?;
            }
            ChannelRequestBodyRef::WorkerCreateRouter(body) => {
                let router_id = body.router_id()?;

                if self.routers.values().any(|router| router.id() == router_id) {
                    return Err(ms_new_error!(
                        "CheckNoRouter",
                        "a Router with same routerId already exists [method:{method}]"
                    ));
                }

                self.routers
                    .try_insert_with_key(|key| Router::new(&self.shared, key, router_id))?;
                request.accept();
            }
            ChannelRequestBodyRef::WorkerCloseRouter(body) => {
                let router_id = body.router_id()?;
                let key = self
                    .routers
                    .iter()
                    .find(|(_, router)| router.id() == router_id)
                    .map(|(key, _)| key)
                    .ok_or_else(|| {
                        ms_new_not_found_error!(
                            "AssertAndGetRouterById",
                            "Router not found [method:{method}]"
                        )
                    })?;

                if let Some(mut router) = self.routers.remove(key) {
                    router.close();
                }

                request.accept();
            }
            ChannelRequestBodyRef::WorkerCreateWebRtcServer(body) => {
                let web_rtc_server_id = body.web_rtc_server_id()?;

                if self
                    .web_rtc_servers
                    .values()
                    .any(|server| server.id() == web_rtc_server_id)
                {
                    return Err(ms_new_error!(
                        "CheckNoWebRtcServer",
                        "a WebRtcServer with same webRtcServerId already exists [method:{method}]"
                    ));
                }

                self.web_rtc_servers.try_insert_with_key(|key| {
                    WebRtcServer::new(&self.shared, key, web_rtc_server_id, body.listen_infos()?)
                })?;
                request.accept();
            }
            ChannelRequestBodyRef::WorkerCloseWebRtcServer(body) => {
                let web_rtc_server_id = body.web_rtc_server_id()?;
                let key = self
                    .web_rtc_servers
                    .iter()
                    .find(|(_, server)| server.id() == web_rtc_server_id)
                    .map(|(key, _)| key)
                    .ok_or_else(|| {
                        ms_new_not_found_error!(
                            "AssertAndGetWebRtcServerById",
                            "WebRtcServer not found [method:{method}]"
                        )
                    })?;

                // NOTE: Its WebRtcTransports must be closed first since they may need to send DTLS
                // alerts through its sockets.
                for (router, transport) in self.web_rtc_servers[key].listener.transports() {
                    if let Some(router) = self.routers.get_mut(router) {
                        router.listen_server_closed(transport);
                    }
                }

                self.web_rtc_servers.remove(key);
                request.accept();
            }
            // Any other request must be delivered to the corresponding handler.
            _ => {
                let handler_id = request.handler_id;
                let not_found = || {
                    ms_new_not_found_error!(
                        FUNC,
                        "Channel request handler with ID {handler_id} not found [method:{method}]"
                    )
                };

                // NOTE: Entities are unregistered when dropped, so the registered ones exist.
                match self
                    .shared
                    .registrator
                    .handler(handler_id)
                    .ok_or_else(not_found)?
                {
                    HandlerId::WebRtcServer(key) => {
                        self.web_rtc_servers[key].handle_request(request)?;
                    }
                    HandlerId::Router(key) => self.routers[key].handle_request(request)?,
                    HandlerId::RouterEntity(key, entity) => {
                        self.routers[key].handle_entity_request(entity, request)?;
                    }
                }
            }
        }

        Ok(())
    }

    fn handle_notification(
        &mut self,
        notification: fbs::channel::ChannelNotificationRef<'_>,
    ) -> Result<()> {
        match notification.body()? {
            ChannelNotificationBodyRef::WorkerClose(_) => {
                self.close();

                Ok(())
            }
            body => {
                let handler_id = notification.handler_id()?;

                match self.shared.registrator.handler(handler_id) {
                    Some(HandlerId::RouterEntity(key, entity)) => {
                        self.routers[key].handle_entity_notification(entity, body)
                    }
                    _ => Err(ms_new_not_found_error!(
                        "HandleNotification",
                        "Channel notification handler with ID {handler_id} not found"
                    )),
                }
            }
        }
    }

    fn dump(&self) -> WorkerDump {
        WorkerDump {
            pid: process::id(),
            router_ids: self
                .routers
                .values()
                .map(|router| router.id().to_owned())
                .collect(),
            webrtc_server_ids: self
                .web_rtc_servers
                .values()
                .map(|server| server.id().to_owned())
                .collect(),
            channel_message_handlers: self.shared.registrator.dump(),
        }
    }
}
