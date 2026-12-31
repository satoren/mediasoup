//! Tests of a whole Worker: requests go through its channel and packets through real sockets.

mod bench;
mod bwe;
mod data;
mod media;
mod requests;
mod sctp;
mod transports;
mod web_rtc;

use super::*;
use crate::logger;
use crate::protocol::{
    RtcpFeedback, RtpCodecParameters, RtpParameters, SctpStreamParameters,
    WebRtcTransportListen as Listen, WorkerNotification as Notification, *,
};
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::srtp::{SrtpCryptoSuite, SrtpSession};
use crate::types::{self as types, *};
use std::cell::RefCell;
use std::net::{SocketAddr, UdpSocket};
use std::time::Instant;

use RequestBody as Request;

const TIMEOUT: Duration = Duration::from_secs(20);

type Reply<T> = std::result::Result<T, (ErrorKind, String)>;

/// Something sent by the Worker, in order.
#[derive(Debug, Clone, PartialEq)]
enum Sent {
    /// Reply to a request. The text of the error if it failed.
    Reply(Option<String>),
    Notification(String, Notification),
}

struct Tester {
    worker: Worker,
    poll: Poll,
    /// Messages sent through the channel that were not read yet.
    received: Rc<RefCell<Vec<WorkerMessage>>>,
    sent: Vec<Sent>,
    logs: Vec<String>,
    last_reply: Option<Reply<ResponseData>>,
}

impl Tester {
    /// It has a Router called 'router'.
    fn new() -> Self {
        Self::with_dtls_context(DtlsContext::generate().unwrap())
    }

    fn with_dtls_context(dtls_context: DtlsContext) -> Self {
        let poll = Poll::new().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let channel = Rc::new(ChannelSocket::new({
            let received = Rc::clone(&received);

            move |message| received.borrow_mut().push(message)
        }));

        // They tell why something was ignored, see [`Self::has_logged()`].
        logger::set_channel(Some(Rc::clone(&channel)));
        settings::apply(settings::Settings::default()).unwrap();
        settings::enable_all_logs();

        let mut this = Self {
            worker: Worker::new(Rc::new(Shared::new(
                channel,
                poll.registry().try_clone().unwrap(),
                dtls_context,
            ))),
            poll,
            received,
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
            Request::WorkerCreateRouter(RouterIdRequest {
                router_id: id.to_owned(),
            }),
        );
    }

    fn read_channel(&mut self) {
        for message in self.received.take() {
            match message {
                WorkerMessage::Response { result, .. } => {
                    let reply = result.map_err(|error| (error.kind(), error.to_string()));

                    self.sent.push(Sent::Reply(
                        reply.as_ref().err().map(|(_, reason)| reason.clone()),
                    ));
                    assert!(self.last_reply.is_none(), "replied twice");
                    self.last_reply = Some(reply);
                }
                WorkerMessage::Notification { handler_id, body } => {
                    self.sent.push(Sent::Notification(handler_id, body));
                }
                WorkerMessage::Log(log) => self.logs.push(log),
            }
        }
    }

    fn send(&mut self, handler_id: &str, body: OwnerMessageBody) {
        self.worker.handle_message(OwnerMessage {
            handler_id: handler_id.to_owned(),
            body,
        });
        self.read_channel();
    }

    /// Returns the data of the response, or the error.
    fn request(&mut self, handler_id: &str, body: Request) -> Reply<ResponseData> {
        self.last_reply = None;
        self.send(handler_id, OwnerMessageBody::Request { id: 1, body });

        self.last_reply.take().expect("no reply")
    }

    fn ok(&mut self, handler_id: &str, body: Request) -> ResponseData {
        self.request(handler_id, body).unwrap()
    }

    fn notify(&mut self, handler_id: &str, body: OwnerNotification) {
        self.send(handler_id, OwnerMessageBody::Notification(body));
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
        let mut events = Events::with_capacity(16);

        self.poll
            .poll(&mut events, Some(Duration::from_millis(1)))
            .unwrap();
        self.worker.handle_timeout();

        for event in &events {
            self.worker.handle_net_event(event);
        }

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

    fn stats(&mut self, handler_id: &str) -> Vec<Stats> {
        let request = if handler_id.starts_with("dp") {
            Request::DataProducerGetStats
        } else if handler_id.starts_with("dc") {
            Request::DataConsumerGetStats
        } else {
            Request::TransportGetStats
        };

        match self.ok(handler_id, request) {
            ResponseData::Stats(stats) => stats,
            other => panic!("not stats: {other:?}"),
        }
    }

    fn transport_stats(&mut self, handler_id: &str) -> TransportStats {
        match self.stats(handler_id).remove(0) {
            Stats::Transport(stats) => stats,
            other => panic!("not transport stats: {other:?}"),
        }
    }

    fn router_dump(&mut self) -> types::RouterDump {
        match self.ok("router", Request::RouterDump) {
            ResponseData::RouterDump(dump) => *dump,
            other => panic!("not a dump: {other:?}"),
        }
    }

    fn close_transport(&mut self, id: &str) {
        self.ok(
            "router",
            Request::RouterCloseTransport(TransportIdRequest {
                transport_id: id.to_owned(),
            }),
        );
    }
}

fn listen_info(protocol: TransportProtocol) -> ListenInfo {
    ListenInfo {
        protocol,
        ip: "127.0.0.1".to_owned(),
        announced_address: None,
        expose_internal_ip: false,
        port: 0,
        port_range: PortRange::default(),
        flags: SocketFlags::default(),
        send_buffer_size: 0,
        recv_buffer_size: 0,
        tcp_validation_timeout_ms: ListenInfo::default_tcp_validation_timeout_ms(),
    }
}

/// With SCTP.
fn transport_options() -> TransportOptions {
    TransportOptions {
        enable_sctp: true,
        max_send_message_size: 262_144,
        max_receive_message_size: 262_144,
        sctp_send_buffer_size: 262_144,
        sctp_per_stream_send_queue_limit: 262_144,
        sctp_max_receiver_window_buffer_size: 1_000_000,
        ..Default::default()
    }
}

fn plain_request(id: &str, base: TransportOptions) -> RouterCreatePlainTransportRequest {
    RouterCreatePlainTransportRequest {
        transport_id: id.to_owned(),
        base,
        listen_info: listen_info(TransportProtocol::Udp),
        rtcp_listen_info: None,
        comedia: false,
        enable_srtp: false,
        srtp_crypto_suite: None,
    }
}

fn pipe_request(id: &str, base: TransportOptions) -> RouterCreatePipeTransportRequest {
    RouterCreatePipeTransportRequest {
        transport_id: id.to_owned(),
        base,
        listen_info: listen_info(TransportProtocol::Udp),
        enable_rtx: false,
        enable_srtp: false,
    }
}

fn direct_request(id: &str, base: TransportOptions) -> Request {
    Request::RouterCreateDirectTransport(Box::new(RouterCreateDirectTransportRequest {
        transport_id: id.to_owned(),
        base,
    }))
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
