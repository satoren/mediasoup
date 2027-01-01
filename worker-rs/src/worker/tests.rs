//! Tests of a whole Worker: requests go through its channel and packets through real sockets.

mod bwe;
mod data;
#[cfg(target_os = "linux")]
mod gso;
mod media;
mod requests;
#[cfg(target_os = "linux")]
mod rooms;
mod sctp;
#[cfg(target_os = "linux")]
mod threads;
mod transports;
mod web_rtc;

use super::*;
use crate::error::ErrorKind;
use crate::fbs::channel::{
    ChannelNotification, ChannelRequest as OwnedRequest, ChannelRequestBody as Request,
    ChannelRequestErrorType, ChannelRequestResponseBody as Response, ChannelSocketMessage,
    ChannelSocketMessageBody,
};
use crate::fbs::rtc;
use crate::fbs::rtc::transport_types::{ListenInfo, Protocol};
use crate::logger;
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::srtp::{SrtpCryptoSuite, SrtpSession};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::time::Instant;

use ChannelNotificationBody as Notification;

const TIMEOUT: Duration = Duration::from_secs(20);

type Reply<T> = std::result::Result<T, (ErrorKind, String)>;

/// Something sent by the Worker, in order.
#[derive(Debug, Clone, PartialEq)]
enum Sent {
    /// Reply to a request. The text of the error if it failed.
    Reply(Option<String>),
    Notification(String, Notification),
}

/// Of the requests whose reply is not waited for.
const NOT_AWAITED_ID: u32 = 99;

struct Tester {
    worker: Worker,
    poll: Poll,
    /// The other threads, which are run by the same one in the tests.
    others: Vec<(Worker, Poll)>,
    channel: StdUnixStream,
    /// Whether the channel is the one of a Worker that runs by itself, instead of `worker`.
    is_remote: bool,
    /// Bytes read from the channel that are not a whole message yet.
    received: Vec<u8>,
    sent: Vec<Sent>,
    logs: Vec<String>,
    last_reply: Option<Reply<Option<Response>>>,
}

impl Tester {
    /// It has a Router called 'router'.
    fn new() -> Self {
        // So that the whole suite can also be run with it.
        let num_threads = std::env::var("MEDIASOUP_TEST_THREADS")
            .map_or(1, |num_threads| num_threads.parse().unwrap());

        Self::with_options(is_udp_gso_enabled(), num_threads, num_threads > 1)
    }

    fn with_udp_gso(udp_gso: bool) -> Self {
        Self::with_options(udp_gso, 1, false)
    }

    /// Each Transport is handled by the thread that follows the one of the previous Transport, being
    /// the first one the main thread.
    fn with_threads(num_threads: usize) -> Self {
        Self::with_options(is_udp_gso_enabled(), num_threads, num_threads > 1)
    }

    /// `linked` tells whether threads can be told something, even if there is just one.
    fn with_options(udp_gso: bool, num_threads: usize, linked: bool) -> Self {
        let (ours, theirs) = StdUnixStream::pair().unwrap();
        let mut polls: VecDeque<_> = (0..num_threads).map(|_| Poll::new().unwrap()).collect();
        let threads = Threads::new(
            &create_wakers(&polls).unwrap(),
            Placement::RoundRobin(AtomicUsize::new(0)),
        );

        ours.set_nonblocking(true).unwrap();
        theirs.set_nonblocking(true).unwrap();

        let channel = Rc::new(ChannelSocket::from_pipe(File::from(OwnedFd::from(theirs))));

        // They tell why something was ignored, see [`Self::has_logged()`].
        logger::set_channel(Some(Rc::clone(&channel)));
        settings::set_configuration(&[]).unwrap();
        settings::enable_all_logs();

        let create_worker = |poll: &Poll, channel, index| {
            let mut shared = Shared::new(
                channel,
                poll.registry().try_clone().unwrap(),
                DtlsContext::generate().unwrap(),
                if linked {
                    ThreadLinks::new(Arc::clone(&threads), index)
                } else {
                    ThreadLinks::default()
                },
            );

            if udp_gso {
                shared.net.enable_udp_gso();
            }

            Worker::new(Rc::new(shared))
        };
        let poll = polls.pop_front().unwrap();
        let mut this = Self {
            worker: create_worker(&poll, channel, MAIN_THREAD),
            poll,
            others: (MAIN_THREAD + 1..)
                .zip(polls)
                .map(|(index, poll)| {
                    let channel = ChannelSocket::from_main_thread(Arc::clone(&threads));

                    (create_worker(&poll, Rc::new(channel), index), poll)
                })
                .collect(),
            channel: ours,
            is_remote: false,
            received: Vec::new(),
            sent: Vec::new(),
            logs: Vec::new(),
            last_reply: None,
        };

        this.create_router("router");
        this.sent.clear();
        this
    }

    fn has_logged(&self, text: &str) -> bool {
        self.logs.iter().any(|log| log.contains(text))
    }

    /// Runs the event loop until something is logged. Previous logs do not count.
    fn run_until_logged(&mut self, text: &str) {
        self.logs.clear();
        self.run_until(|this| this.has_logged(text).then_some(()));
    }

    fn create_router(&mut self, id: &str) {
        self.ok(
            "",
            Request::WorkerCreateRouter(Box::new(fbs::WorkerCreateRouterRequest {
                router_id: id.to_owned(),
            })),
        );
    }

    fn read_channel(&mut self) {
        loop {
            let mut chunk = [0; 65536];

            self.worker.shared.channel.flush();

            match self.channel.read(&mut chunk) {
                Ok(0) => break,
                Ok(len) => self.received.extend_from_slice(&chunk[..len]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }

        while let Some(prefix) = self.received.first_chunk::<4>() {
            let end = 4 + u32::from_le_bytes(*prefix) as usize;
            let Some(data) = self.received.get(4..end) else {
                break;
            };
            let message = ChannelSocketMessageRef::read_as_root(data)
                .and_then(ChannelSocketMessage::try_from)
                .unwrap();

            self.received.drain(..end);

            match message.data {
                ChannelSocketMessageBody::ChannelRequestResponse(response) => {
                    let error = response.error.map(|error| {
                        let kind = match error.type_ {
                            ChannelRequestErrorType::GenericError => ErrorKind::Generic,
                            ChannelRequestErrorType::TypeError => ErrorKind::Type,
                            ChannelRequestErrorType::NotFoundError => ErrorKind::NotFound,
                        };

                        (kind, error.reason)
                    });

                    self.sent.push(Sent::Reply(
                        error.as_ref().map(|(_, reason)| reason.clone()),
                    ));

                    if response.id == NOT_AWAITED_ID {
                        continue;
                    }

                    assert!(self.last_reply.is_none(), "replied twice");
                    self.last_reply = Some(error.map_or(Ok(response.body), Err));
                }
                ChannelSocketMessageBody::ChannelNotification(notification) => {
                    self.sent.push(Sent::Notification(
                        notification.handler_id,
                        notification.body,
                    ));
                }
                ChannelSocketMessageBody::ChannelSocketLog(log) => self.logs.push(log.data),
                ChannelSocketMessageBody::ChannelRequest(_) => panic!("unexpected request"),
            }
        }
    }

    fn send(&mut self, data: ChannelSocketMessageBody) {
        let message = planus::Builder::new()
            .finish(ChannelSocketMessage { data }, None)
            .to_vec();

        if self.is_remote {
            let len = (message.len() as u32).to_le_bytes();

            // NOTE: The Worker always reads, so it is not blocked for long.
            self.channel.set_nonblocking(false).unwrap();
            self.channel
                .write_all(&[&len[..], &message].concat())
                .unwrap();
            self.channel.set_nonblocking(true).unwrap();
        } else {
            self.worker.dispatch_message(&message);
        }

        self.read_channel();
    }

    /// Makes all threads handle what the others told them, without waiting for anything else.
    fn settle_threads(&mut self) {
        if self.others.is_empty() {
            return;
        }

        // Enough for what goes through all threads and comes back.
        for _ in 0..self.others.len() + 3 {
            for (worker, _) in &mut self.others {
                worker.handle_thread_messages();
            }

            self.worker.handle_thread_messages();
        }

        self.read_channel();
    }

    /// Sends a request without waiting for its reply, as the libraries do when something is closed. The
    /// other threads do not know it yet.
    fn send_request(&mut self, handler_id: &str, body: Request) {
        self.send(ChannelSocketMessageBody::ChannelRequest(Box::new(
            OwnedRequest {
                id: NOT_AWAITED_ID,
                handler_id: handler_id.to_owned(),
                body,
            },
        )));
    }

    /// Returns the body of the response, or the error.
    fn request(&mut self, handler_id: &str, body: Request) -> Reply<Option<Response>> {
        self.last_reply = None;
        self.send(ChannelSocketMessageBody::ChannelRequest(Box::new(
            OwnedRequest {
                id: 1,
                handler_id: handler_id.to_owned(),
                body,
            },
        )));
        self.settle_threads();

        if self.is_remote && self.last_reply.is_none() {
            self.run_until(|this| this.last_reply.is_some().then_some(()));
        }

        self.last_reply.take().expect("no reply")
    }

    fn ok(&mut self, handler_id: &str, body: Request) -> Option<Response> {
        self.request(handler_id, body).unwrap()
    }

    fn notify(&mut self, handler_id: &str, body: Notification) {
        self.send(ChannelSocketMessageBody::ChannelNotification(Box::new(
            ChannelNotification {
                handler_id: handler_id.to_owned(),
                body,
            },
        )));
        self.settle_threads();
    }

    /// Everything sent since the last call.
    fn take_sent(&mut self) -> Vec<Sent> {
        self.read_channel();

        mem::take(&mut self.sent)
    }

    /// Same but just the notifications of the given entity.
    fn take_notifications(&mut self, handler_id: &str) -> Vec<Notification> {
        self.take_sent()
            .into_iter()
            .filter_map(|sent| match sent {
                Sent::Notification(id, body) if id == handler_id => Some(body),
                _ => None,
            })
            .collect()
    }

    fn step(&mut self) {
        if self.is_remote {
            thread::sleep(Duration::from_micros(200));
            self.read_channel();

            return;
        }

        let mut events = Events::with_capacity(16);

        self.poll
            .poll(&mut events, Some(Duration::from_millis(1)))
            .unwrap();
        self.worker.handle_timeout();

        for event in &events {
            self.worker.handle_net_event(event);
        }

        for (worker, poll) in &mut self.others {
            poll.poll(&mut events, Some(Duration::ZERO)).unwrap();
            worker.handle_timeout();

            for event in &events {
                worker.handle_net_event(event);
            }
        }

        self.settle_threads();
        self.read_channel();
    }

    /// Runs the event loop until the closure, called after each iteration, returns something.
    fn run_until<R>(&mut self, mut f: impl FnMut(&mut Self) -> Option<R>) -> R {
        let start = Instant::now();

        loop {
            if let Some(result) = f(self) {
                return result;
            }

            assert!(
                start.elapsed() < TIMEOUT,
                "timeout, sent: {:?}, last logs: {:#?}",
                self.sent,
                &self.logs[self.logs.len().saturating_sub(20)..]
            );
            self.step();
        }
    }

    /// Gives some time to things that must not happen.
    fn run_for_a_while(&mut self) {
        for _ in 0..20 {
            self.step();
        }
    }

    fn has_sent(&self, condition: impl Fn(&Notification) -> bool) -> Option<()> {
        self.sent
            .iter()
            .any(|sent| matches!(sent, Sent::Notification(_, body) if condition(body)))
            .then_some(())
    }

    fn stats(&mut self, handler_id: &str) -> Vec<rtc::StatsCollectorStatsData> {
        let request = if handler_id.starts_with("dp") {
            Request::DataProducerGetStats(Box::default())
        } else if handler_id.starts_with("dc") {
            Request::DataConsumerGetStats(Box::default())
        } else {
            Request::TransportGetStats(Box::default())
        };

        match self.ok(handler_id, request) {
            Some(Response::StatsCollectorGetStatsResponse(response)) => {
                response.stats.into_iter().map(|stats| stats.data).collect()
            }
            other => panic!("not stats: {other:?}"),
        }
    }

    fn transport_stats(&mut self, handler_id: &str) -> rtc::TransportStats {
        match self.stats(handler_id).remove(0) {
            rtc::StatsCollectorStatsData::TransportStats(stats) => *stats,
            other => panic!("not transport stats: {other:?}"),
        }
    }

    fn router_dump(&mut self) -> rtc::RouterDump {
        match self.ok("router", Request::RouterDump(Box::default())) {
            Some(Response::RouterDump(dump)) => *dump,
            other => panic!("not a dump: {other:?}"),
        }
    }

    fn close_transport(&mut self, id: &str) {
        self.ok(
            "router",
            Request::RouterCloseTransport(Box::new(rtc::RouterCloseTransportRequest {
                transport_id: id.to_owned(),
            })),
        );
    }
}

fn is_udp_gso_enabled() -> bool {
    std::env::var_os("MEDIASOUP_EXPERIMENTAL_UDP_GSO").is_some_and(|value| value == "1")
}

fn listen_info(protocol: Protocol) -> ListenInfo {
    ListenInfo {
        protocol,
        ip: "127.0.0.1".to_owned(),
        ..Default::default()
    }
}

/// With SCTP.
fn transport_options() -> Box<rtc::TransportOptions> {
    Box::new(rtc::TransportOptions {
        enable_sctp: true,
        max_send_message_size: 262_144,
        max_receive_message_size: 262_144,
        sctp_send_buffer_size: 262_144,
        sctp_per_stream_send_queue_limit: 262_144,
        sctp_max_receiver_window_buffer_size: 1_000_000,
        ..Default::default()
    })
}

fn assert_error<T: std::fmt::Debug>(reply: Reply<T>, kind: ErrorKind, text: &str) {
    let (error_kind, error_text) = reply.unwrap_err();

    assert_eq!((error_kind, error_text.as_str()), (kind, text));
}

/// The other side of the SRTP of a Transport.
struct SrtpPeer {
    send: SrtpSession,
    recv: SrtpSession,
    /// Those received.
    rtp: Vec<Packet>,
    rtcp: Vec<rtcp::Packet>,
}

impl SrtpPeer {
    fn new(crypto_suite: SrtpCryptoSuite, local_key: &[u8], remote_key: &[u8]) -> Self {
        Self {
            send: SrtpSession::new(crypto_suite, local_key).unwrap(),
            recv: SrtpSession::new(crypto_suite, remote_key).unwrap(),
            rtp: Vec::new(),
            rtcp: Vec::new(),
        }
    }

    /// Takes a received SRTP or SRTCP packet. Returns `false` if it is something else.
    fn receive(&mut self, data: &[u8]) -> bool {
        let mut data = data.to_vec();

        if rtcp::is_rtcp(&data) {
            let data = self.recv.decrypt_srtcp(&mut data).unwrap();

            self.rtcp
                .extend(rtcp::CompoundPacket::parse(data).unwrap().packets);
        } else if Packet::is_rtp(&data) {
            let data = self.recv.decrypt_srtp(&mut data).unwrap();

            self.rtp.push(Packet::parse(data.to_vec()).unwrap());
        } else {
            return false;
        }

        true
    }

    fn protect_rtp(&mut self, data: &[u8]) -> Vec<u8> {
        let mut protected = [data, &vec![0; self.send.rtp_trailer_len()]].concat();
        let len = self.send.encrypt_rtp(&mut protected, data.len()).unwrap();

        protected.truncate(len);
        protected
    }

    fn protect_rtcp(&mut self, data: &[u8]) -> Vec<u8> {
        let mut protected = [data, &vec![0; self.send.rtcp_trailer_len()]].concat();
        let len = self.send.encrypt_rtcp(&mut protected, data.len()).unwrap();

        protected.truncate(len);
        protected
    }
}
