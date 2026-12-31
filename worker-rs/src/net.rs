//! UDP sockets and TCP servers and connections of the event loop.
//!
//! Packets sent and received over TCP are framed as in RFC 4571.
//!
//! NOTE: In Windows mio only tells again that a socket is ready once an operation on it has failed
//! with `WouldBlock`. So whoever stops before must try again by itself.

pub(crate) mod udp_ecn;

use crate::logger::ms_warn_tag;
use crate::rtc::consts::TCP_FRAMING_SIZE;
use crate::rtc::ecn::Ecn;
use crate::rtc::port_manager::Protocol;
use crate::timers::Timers;
use mio::event::{Event, Source};
use mio::net::{TcpListener, TcpStream, UdpSocket};
use mio::{Interest, Registry, Token};
use socket2::Socket;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, IoSlice, Read, Write};
use std::net::SocketAddr;
use std::rc::Rc;

const MS_CLASS: &str = "Net";

/// Tokens lower than it belong to others.
const FIRST_TOKEN: usize = 16;

/// Datagrams or reads handled before giving a chance to other sockets.
const MAX_READS_AT_ONCE: usize = 32;
/// Enough for any datagram.
const READ_BUFFER_LEN: usize = 65536;
/// Data waiting to be sent is dropped beyond it.
const MAX_QUEUED_LEN: usize = 4 * 1024 * 1024;
/// Time given to a closed TCP connection to send what it has pending.
const TCP_SHUTDOWN_TIMEOUT_US: i64 = 3_000_000;
/// Time to wait before accepting TCP connections again after a failure.
const TCP_ACCEPT_RETRY_US: i64 = 100_000;

/// Identifies an UDP socket, a TCP server or a TCP connection. They are never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SocketId(pub(crate) usize);

#[derive(Debug)]
pub(crate) enum NetEvent<'a, O> {
    Packet {
        owner: O,
        source: PacketSource,
        /// Always [`Ecn::NotEct`] over TCP, in which the operating system takes care of it.
        ecn: Ecn,
        data: &'a [u8],
    },
    /// It is not reported if it was closed by means of [`Net::close()`].
    TcpConnectionClosed { owner: O, socket_id: SocketId },
}

/// Flow from which a packet was received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PacketSource {
    pub(crate) protocol: Protocol,
    /// UDP socket or TCP connection.
    pub(crate) socket_id: SocketId,
    /// UDP socket or TCP server.
    pub(crate) listener_id: SocketId,
    /// Address of the listener.
    pub(crate) local_address: SocketAddr,
    pub(crate) remote_address: SocketAddr,
}

struct Udp {
    socket: UdpSocket,
    queue: RefCell<VecDeque<Datagram>>,
    queued_len: Cell<usize>,
}

/// Datagram waiting to be sent.
struct Datagram {
    remote_address: SocketAddr,
    ecn: Ecn,
    data: Vec<u8>,
}

struct TcpServer {
    listener: TcpListener,
    /// 0 if there is no limit.
    validation_timeout_us: i64,
}

struct TcpConnection {
    stream: TcpStream,
    listener_id: SocketId,
    remote_address: SocketAddr,
    received: RefCell<Vec<u8>>,
    pending: RefCell<Vec<u8>>,
    /// It was closed by us, and it just remains to send what is pending.
    closing: Cell<bool>,
}

enum Kind {
    Udp(Udp),
    TcpServer(TcpServer),
    TcpConnection(TcpConnection),
}

struct Entry<O> {
    owner: O,
    local_address: SocketAddr,
    kind: Kind,
}

/// `O` identifies the owner of each socket, which receives its events.
pub(crate) struct Net<O> {
    registry: Registry,
    entries: RefCell<HashMap<SocketId, Rc<Entry<O>>>>,
    next_id: Cell<usize>,
    /// Sockets with something else to read, about which the operating system will not tell again.
    readable: RefCell<VecDeque<SocketId>>,
    /// When to close each TCP connection unless [`Net::validate_tcp_connection()`] is called
    /// before, or unless what is pending is sent before if it is closing. For TCP servers it is when
    /// to accept connections again.
    deadlines: RefCell<Timers<SocketId>>,
    read_buffer: RefCell<Vec<u8>>,
}

impl<O: Copy> Net<O> {
    pub(crate) fn new(registry: Registry) -> Self {
        Self {
            registry,
            entries: RefCell::default(),
            next_id: Cell::new(FIRST_TOKEN),
            readable: RefCell::default(),
            deadlines: RefCell::default(),
            read_buffer: RefCell::new(vec![0; READ_BUFFER_LEN]),
        }
    }

    /// Takes a non-blocking UDP socket already bound.
    pub(crate) fn add_udp_socket(&self, socket: Socket, owner: O) -> io::Result<SocketId> {
        if let Err(error) = udp_ecn::enable_receiving(&socket) {
            ms_warn_tag!(
                Info,
                "AddUdpSocket",
                "cannot get the ECN marks of the received packets: {error}"
            );
        }

        let mut socket = UdpSocket::from_std(socket.into());
        let id = self.next_id();

        self.register(&mut socket, id)?;
        self.insert(
            id,
            Entry {
                owner,
                local_address: socket.local_addr()?,
                kind: Kind::Udp(Udp {
                    socket,
                    queue: RefCell::default(),
                    queued_len: Cell::new(0),
                }),
            },
        );

        Ok(id)
    }

    /// Takes a non-blocking TCP socket already listening. Its connections are closed if they are
    /// not validated in the given time, unless it is 0.
    pub(crate) fn add_tcp_server(
        &self,
        socket: Socket,
        owner: O,
        validation_timeout_us: i64,
    ) -> io::Result<SocketId> {
        let mut listener = TcpListener::from_std(socket.into());
        let id = self.next_id();

        self.registry
            .register(&mut listener, Token(id.0), Interest::READABLE)?;
        self.insert(
            id,
            Entry {
                owner,
                local_address: listener.local_addr()?,
                kind: Kind::TcpServer(TcpServer {
                    listener,
                    validation_timeout_us,
                }),
            },
        );

        Ok(id)
    }

    #[cfg(test)]
    pub(crate) fn local_address(&self, id: SocketId) -> Option<SocketAddr> {
        self.entry(id).map(|entry| entry.local_address)
    }

    /// Closes a socket, along with its connections if it is a TCP server.
    pub(crate) fn close(&self, id: SocketId, now_us: i64) {
        let Some(entry) = self.remove(id) else {
            return;
        };

        match &entry.kind {
            Kind::Udp(_) => {}
            Kind::TcpServer(_) => {
                let connections: Vec<_> = self
                    .entries
                    .borrow()
                    .iter()
                    .filter(|(_, entry)| match &entry.kind {
                        Kind::TcpConnection(connection) => connection.listener_id == id,
                        _ => false,
                    })
                    .map(|(id, _)| *id)
                    .collect();

                for id in connections {
                    self.close(id, now_us);
                }
            }
            Kind::TcpConnection(connection) => {
                if !connection.closing.replace(true) && !connection.pending.borrow().is_empty() {
                    self.deadlines
                        .borrow_mut()
                        .schedule(id, Some(now_us + TCP_SHUTDOWN_TIMEOUT_US));
                    self.entries.borrow_mut().insert(id, entry);
                }
            }
        }
    }

    pub(crate) fn validate_tcp_connection(&self, id: SocketId) {
        if let Some(entry) = self.entry(id) {
            if let Kind::TcpConnection(connection) = &entry.kind {
                if !connection.closing.get() {
                    self.deadlines.borrow_mut().schedule(id, None);
                }
            }
        }
    }

    /// Sends a packet through an UDP socket or TCP connection. Returns `false` if it was dropped. The
    /// ECN mark only applies to UDP.
    pub(crate) fn send(
        &self,
        id: SocketId,
        remote_address: SocketAddr,
        ecn: Ecn,
        data: &[u8],
    ) -> bool {
        let Some(entry) = self.entry(id) else {
            return false;
        };

        if data.is_empty() {
            return false;
        }

        match &entry.kind {
            Kind::Udp(udp) => udp.send(remote_address, ecn, data),
            // NOTE: If it fails, the failure is also reported when reading.
            Kind::TcpConnection(connection) => connection.send(data),
            Kind::TcpServer(_) => false,
        }
    }

    pub(crate) fn has_pending_reads(&self) -> bool {
        !self.readable.borrow().is_empty()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.deadlines.borrow_mut().next_deadline()
    }

    /// Closes the connections not validated in time, and makes the TCP servers that failed to accept
    /// connections try it again along with the pending reads.
    pub(crate) fn handle_timeout(&self, now_us: i64, mut callback: impl FnMut(NetEvent<'_, O>)) {
        while let Some(id) = self.pop_expired(now_us) {
            let is_server = self
                .entry(id)
                .is_some_and(|entry| matches!(entry.kind, Kind::TcpServer(_)));

            if is_server {
                self.readable.borrow_mut().push_back(id);
            } else {
                self.fail_connection(id, &mut callback);
            }
        }
    }

    fn pop_expired(&self, now_us: i64) -> Option<SocketId> {
        self.deadlines.borrow_mut().pop_expired(now_us)
    }

    pub(crate) fn handle_event(
        &self,
        event: &Event,
        now_us: i64,
        callback: impl FnMut(NetEvent<'_, O>),
    ) {
        let id = SocketId(event.token().0);

        if event.is_writable() {
            self.flush(id);
        }

        if event.is_readable() || event.is_error() || event.is_read_closed() {
            self.read(id, now_us, callback);
        }
    }

    /// Goes on with the sockets which had too much to be read at once.
    pub(crate) fn handle_pending_reads(
        &self,
        now_us: i64,
        mut callback: impl FnMut(NetEvent<'_, O>),
    ) {
        let readable = self.readable.take();

        for id in readable {
            self.read(id, now_us, &mut callback);
        }
    }

    fn flush(&self, id: SocketId) {
        let Some(entry) = self.entry(id) else {
            return;
        };

        match &entry.kind {
            Kind::Udp(udp) => udp.flush(),
            Kind::TcpConnection(connection) => {
                connection.flush();

                if connection.closing.get() && connection.pending.borrow().is_empty() {
                    self.remove(id);
                }
            }
            Kind::TcpServer(_) => {}
        }
    }

    fn read(&self, id: SocketId, now_us: i64, mut callback: impl FnMut(NetEvent<'_, O>)) {
        let Some(entry) = self.entry(id) else {
            return;
        };

        let drained = match &entry.kind {
            Kind::Udp(udp) => self.read_udp(id, &entry, udp, &mut callback),
            Kind::TcpServer(server) => self.accept(id, &entry, server, now_us),
            Kind::TcpConnection(connection) => self.read_tcp(id, &entry, connection, &mut callback),
        };

        if !drained {
            self.readable.borrow_mut().push_back(id);
        }
    }

    /// Returns whether there is nothing else to read, same as the ones below.
    fn read_udp(
        &self,
        id: SocketId,
        entry: &Entry<O>,
        udp: &Udp,
        callback: &mut impl FnMut(NetEvent<'_, O>),
    ) -> bool {
        // NOTE: Nobody else uses it since the callback cannot read, same with TCP.
        let buffer = &mut *self.read_buffer.borrow_mut();

        for _ in 0..MAX_READS_AT_ONCE {
            match udp_ecn::recv_from(&udp.socket, buffer) {
                Ok((0, ..)) => {}
                Ok((len, remote_address, ecn)) => callback(NetEvent::Packet {
                    owner: entry.owner,
                    source: PacketSource {
                        protocol: Protocol::Udp,
                        socket_id: id,
                        listener_id: id,
                        local_address: entry.local_address,
                        remote_address,
                    },
                    ecn,
                    data: &buffer[..len],
                }),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return true,
                // For instance, an ICMP error due to a previous datagram.
                Err(_) => {}
            }

            // It may have been closed by the callback.
            if self.entry(id).is_none() {
                return true;
            }
        }

        false
    }

    fn accept(&self, id: SocketId, entry: &Entry<O>, server: &TcpServer, now_us: i64) -> bool {
        const FUNC: &str = "Accept";

        for _ in 0..MAX_READS_AT_ONCE {
            let (mut stream, remote_address) = match server.listener.accept() {
                Ok(accepted) => accepted,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return true,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    ms_warn_tag!(Info, FUNC, "error accepting a TCP connection: {error}");

                    // The peer may be already gone, which does not affect others. Otherwise, it is
                    // likely that there are too many open files, so do not insist for a while.
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
                    ) {
                        continue;
                    }

                    self.deadlines
                        .borrow_mut()
                        .schedule(id, Some(now_us + TCP_ACCEPT_RETRY_US));

                    return true;
                }
            };
            let connection_id = self.next_id();

            if let Err(error) = stream
                .set_nodelay(true)
                .and_then(|()| self.register(&mut stream, connection_id))
            {
                ms_warn_tag!(Info, FUNC, "error in accepted TCP connection: {error}");

                continue;
            }

            if server.validation_timeout_us != 0 {
                self.deadlines.borrow_mut().schedule(
                    connection_id,
                    Some(now_us.saturating_add(server.validation_timeout_us)),
                );
            }

            self.insert(
                connection_id,
                Entry {
                    owner: entry.owner,
                    local_address: entry.local_address,
                    kind: Kind::TcpConnection(TcpConnection {
                        stream,
                        listener_id: id,
                        remote_address,
                        received: RefCell::default(),
                        pending: RefCell::default(),
                        closing: Cell::new(false),
                    }),
                },
            );
        }

        false
    }

    fn read_tcp(
        &self,
        id: SocketId,
        entry: &Entry<O>,
        connection: &TcpConnection,
        callback: &mut impl FnMut(NetEvent<'_, O>),
    ) -> bool {
        for _ in 0..MAX_READS_AT_ONCE {
            let mut received = connection.received.borrow_mut();
            let buffer = &mut *self.read_buffer.borrow_mut();

            match (&connection.stream).read(buffer) {
                Ok(0) => {
                    self.fail_connection(id, callback);

                    return true;
                }
                Ok(len) => received.extend_from_slice(&buffer[..len]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return true,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.fail_connection(id, callback);

                    return true;
                }
            }

            let mut consumed = 0;

            while let Some((frame_len, rest)) =
                received[consumed..].split_first_chunk::<TCP_FRAMING_SIZE>()
            {
                let len = usize::from(u16::from_be_bytes(*frame_len));
                let Some(data) = rest.get(..len) else {
                    break;
                };

                consumed += TCP_FRAMING_SIZE + len;

                // It is legit to receive an empty one.
                if !data.is_empty() && !connection.closing.get() {
                    callback(NetEvent::Packet {
                        owner: entry.owner,
                        source: PacketSource {
                            protocol: Protocol::Tcp,
                            socket_id: id,
                            listener_id: connection.listener_id,
                            local_address: entry.local_address,
                            remote_address: connection.remote_address,
                        },
                        ecn: Ecn::NotEct,
                        data,
                    });

                    // It may have been closed by the callback.
                    if self.entry(id).is_none() {
                        return true;
                    }
                }
            }

            received.drain(..consumed);
        }

        false
    }

    /// Closes a connection due to a reason that its owner must know.
    fn fail_connection(&self, id: SocketId, callback: &mut impl FnMut(NetEvent<'_, O>)) {
        let Some(entry) = self.remove(id) else {
            return;
        };

        if let Kind::TcpConnection(connection) = &entry.kind {
            if !connection.closing.get() {
                callback(NetEvent::TcpConnectionClosed {
                    owner: entry.owner,
                    socket_id: id,
                });
            }
        }
    }

    fn next_id(&self) -> SocketId {
        SocketId(self.next_id.replace(self.next_id.get() + 1))
    }

    fn register(&self, source: &mut impl Source, id: SocketId) -> io::Result<()> {
        self.registry
            .register(source, Token(id.0), Interest::READABLE | Interest::WRITABLE)
    }

    fn insert(&self, id: SocketId, entry: Entry<O>) {
        self.entries.borrow_mut().insert(id, Rc::new(entry));
    }

    fn entry(&self, id: SocketId) -> Option<Rc<Entry<O>>> {
        self.entries.borrow().get(&id).cloned()
    }

    /// NOTE: The file descriptor is closed, and hence deregistered, once nobody else uses it.
    fn remove(&self, id: SocketId) -> Option<Rc<Entry<O>>> {
        self.deadlines.borrow_mut().schedule(id, None);
        self.entries.borrow_mut().remove(&id)
    }
}

impl Udp {
    fn send(&self, remote_address: SocketAddr, ecn: Ecn, data: &[u8]) -> bool {
        let mut queue = self.queue.borrow_mut();

        // Keep the order.
        if queue.is_empty() {
            match udp_ecn::send_to(&self.socket, data, remote_address, ecn) {
                Ok(len) => return len == data.len(),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                // For instance, because of an IPv6 destination in an IPv4 socket.
                Err(_) => return false,
            }
        }

        if self.queued_len.get() + data.len() > MAX_QUEUED_LEN {
            return false;
        }

        self.queued_len.set(self.queued_len.get() + data.len());
        queue.push_back(Datagram {
            remote_address,
            ecn,
            data: data.to_vec(),
        });

        true
    }

    fn flush(&self) {
        let mut queue = self.queue.borrow_mut();

        while let Some(Datagram {
            remote_address,
            ecn,
            data,
        }) = queue.front()
        {
            match udp_ecn::send_to(&self.socket, data, *remote_address, *ecn) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                _ => {}
            }

            self.queued_len.set(self.queued_len.get() - data.len());
            queue.pop_front();
        }
    }
}

impl TcpConnection {
    fn send(&self, data: &[u8]) -> bool {
        let Ok(len) = u16::try_from(data.len()) else {
            return false;
        };
        let mut pending = self.pending.borrow_mut();

        // Nothing is written of dropped packets, so the framing is kept.
        if self.closing.get() || pending.len() + TCP_FRAMING_SIZE + data.len() > MAX_QUEUED_LEN {
            return false;
        }

        let frame_len = len.to_be_bytes();
        let mut written = 0;
        let mut is_blocked = true;

        if pending.is_empty() {
            written = match (&self.stream)
                .write_vectored(&[IoSlice::new(&frame_len), IoSlice::new(data)])
            {
                Ok(written) => {
                    is_blocked = false;
                    written
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => 0,
                Err(error) if error.kind() == ErrorKind::Interrupted => {
                    is_blocked = false;
                    0
                }
                Err(_) => return false,
            };
        }

        pending.extend_from_slice(&frame_len[written.min(TCP_FRAMING_SIZE)..]);
        pending.extend_from_slice(&data[written.saturating_sub(TCP_FRAMING_SIZE)..]);

        if !is_blocked {
            self.write_pending(&mut pending);
        }

        true
    }

    fn flush(&self) {
        self.write_pending(&mut self.pending.borrow_mut());
    }

    /// Writes until there is nothing else or the socket blocks.
    fn write_pending(&self, pending: &mut Vec<u8>) {
        let mut written = 0;

        while written < pending.len() {
            match (&self.stream).write(&pending[written..]) {
                Ok(0) => break,
                Ok(len) => written += len,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(_) => {
                    written = pending.len();
                }
            }
        }

        pending.drain(..written);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::port_manager::{PortManager, SocketFlags};
    use mio::{Events, Poll};
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};

    struct Loop {
        poll: Poll,
        net: Net<u8>,
        packets: Vec<(u8, PacketSource, Vec<u8>)>,
        ecns: Vec<Ecn>,
        closed: Vec<SocketId>,
    }

    impl Loop {
        fn new() -> Self {
            let poll = Poll::new().unwrap();
            let net = Net::new(poll.registry().try_clone().unwrap());

            Self {
                poll,
                net,
                packets: Vec::new(),
                ecns: Vec::new(),
                closed: Vec::new(),
            }
        }

        fn run_until(&mut self, condition: impl Fn(&Self) -> bool) {
            let start = Instant::now();
            let mut events = Events::with_capacity(16);

            while !condition(self) {
                assert!(start.elapsed() < Duration::from_secs(10), "timeout");

                let timeout = if self.net.has_pending_reads() { 0 } else { 5 };

                self.poll
                    .poll(&mut events, Some(Duration::from_millis(timeout)))
                    .unwrap();

                let (packets, ecns, closed) = (&mut self.packets, &mut self.ecns, &mut self.closed);
                let mut callback = |event: NetEvent<'_, u8>| match event {
                    NetEvent::Packet {
                        owner,
                        source,
                        ecn,
                        data,
                    } => {
                        packets.push((owner, source, data.to_vec()));
                        ecns.push(ecn);
                    }
                    NetEvent::TcpConnectionClosed { socket_id, .. } => closed.push(socket_id),
                };

                self.net.handle_pending_reads(0, &mut callback);

                for event in &events {
                    self.net.handle_event(event, 0, &mut callback);
                }
            }
        }
    }

    fn bind(protocol: Protocol) -> Socket {
        PortManager::bind(
            protocol,
            IpAddr::from(Ipv4Addr::LOCALHOST).into(),
            0,
            SocketFlags::default(),
        )
        .unwrap()
    }

    fn frame(data: &[u8]) -> Vec<u8> {
        [&(data.len() as u16).to_be_bytes(), data].concat()
    }

    #[test]
    fn udp() {
        let mut event_loop = Loop::new();
        let net = &event_loop.net;
        let id = net.add_udp_socket(bind(Protocol::Udp), 7).unwrap();
        let address = net.local_address(id).unwrap();
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        // More than what is read at once.
        let count = MAX_READS_AT_ONCE as u8 * 2 + 5;

        for index in 0..count {
            peer.send_to(&[index, 1], address).unwrap();
            // Those without data are ignored.
            peer.send_to(&[], address).unwrap();
        }

        event_loop.run_until(|this| this.packets.len() == usize::from(count));

        for (index, (owner, source, data)) in event_loop.packets.iter().enumerate() {
            assert_eq!(*owner, 7);
            assert_eq!(source.remote_address, peer.local_addr().unwrap());
            assert_eq!(source.socket_id, id);
            assert_eq!(*data, [index as u8, 1]);
        }

        assert!(event_loop
            .net
            .send(id, peer.local_addr().unwrap(), Ecn::NotEct, b"hello"));

        let mut buffer = [0; 10];
        let (len, from) = peer.recv_from(&mut buffer).unwrap();

        assert_eq!((&buffer[..len], from), (&b"hello"[..], address));
        assert!(!event_loop
            .net
            .send(id, "[::1]:9".parse().unwrap(), Ecn::NotEct, b"a"));

        event_loop.net.close(id, 0);
        assert!(!event_loop
            .net
            .send(id, peer.local_addr().unwrap(), Ecn::NotEct, b"hello"));
        // The port is free again.
        std::net::UdpSocket::bind(address).unwrap();
    }

    #[test]
    fn tcp_framing() {
        let mut event_loop = Loop::new();
        let server_id = event_loop
            .net
            .add_tcp_server(bind(Protocol::Tcp), 7, 0)
            .unwrap();
        let address = event_loop.net.local_address(server_id).unwrap();
        let mut peer = std::net::TcpStream::connect(address).unwrap();
        let big = vec![9; 65535];
        let data = [frame(b"first"), frame(b""), frame(&big), frame(b"last")].concat();

        // Split it in the middle of a length field.
        peer.set_nodelay(true).unwrap();
        peer.write_all(&data[..1]).unwrap();
        event_loop.run_until(|this| this.net.entries.borrow().len() == 2);
        peer.write_all(&data[1..]).unwrap();
        event_loop.run_until(|this| this.packets.len() == 3);

        let received: Vec<_> = event_loop
            .packets
            .iter()
            .map(|(_, _, data)| data.as_slice())
            .collect();

        assert_eq!(received, [&b"first"[..], &big, &b"last"[..]]);

        let source = event_loop.packets[0].1;

        assert_eq!(source.listener_id, server_id);
        assert_eq!(source.local_address, address);
        assert_eq!(source.remote_address, peer.local_addr().unwrap());

        assert!(event_loop.net.send(
            source.socket_id,
            source.remote_address,
            Ecn::NotEct,
            b"hello"
        ));

        let mut buffer = [0; 7];

        peer.read_exact(&mut buffer).unwrap();
        assert_eq!(buffer[..], frame(b"hello"));

        drop(peer);
        event_loop.run_until(|this| !this.closed.is_empty());
        assert_eq!(event_loop.closed, [source.socket_id]);
    }

    #[test]
    fn pending_tcp_data_is_sent_after_closing() {
        const COUNT: usize = 400;

        let mut event_loop = Loop::new();
        let server_id = event_loop
            .net
            .add_tcp_server(bind(Protocol::Tcp), 7, 0)
            .unwrap();
        let address = event_loop.net.local_address(server_id).unwrap();
        let mut peer = std::net::TcpStream::connect(address).unwrap();

        peer.write_all(&frame(b"a")).unwrap();
        event_loop.run_until(|this| !this.packets.is_empty());

        let source = event_loop.packets[0].1;
        let sent = (0..COUNT)
            .filter(|_| {
                event_loop.net.send(
                    source.socket_id,
                    source.remote_address,
                    Ecn::NotEct,
                    &[1; 60000],
                )
            })
            .count();

        // The rest did not fit in the queue.
        assert!(sent > 60 && sent < COUNT, "{sent}");

        event_loop.net.close(server_id, 0);
        assert_eq!(event_loop.net.next_timeout(), Some(TCP_SHUTDOWN_TIMEOUT_US));

        let reader = std::thread::spawn(move || {
            let mut data = Vec::new();

            peer.read_to_end(&mut data).unwrap();
            data.len()
        });

        event_loop.run_until(|this| this.net.entries.borrow().is_empty());
        assert_eq!(reader.join().unwrap(), sent * 60002);
        assert!(event_loop.closed.is_empty());
    }

    #[test]
    fn connections_must_be_validated() {
        let mut event_loop = Loop::new();
        let server_id = event_loop
            .net
            .add_tcp_server(bind(Protocol::Tcp), 7, 1000)
            .unwrap();
        let address = event_loop.net.local_address(server_id).unwrap();
        let mut peers = [(); 2].map(|()| std::net::TcpStream::connect(address).unwrap());

        for peer in &mut peers {
            peer.write_all(&frame(b"a")).unwrap();
        }

        event_loop.run_until(|this| this.packets.len() == 2);
        event_loop
            .net
            .validate_tcp_connection(event_loop.packets[0].1.socket_id);
        assert_eq!(event_loop.net.next_timeout(), Some(1000));

        let mut closed = Vec::new();
        let mut callback = |event: NetEvent<'_, u8>| {
            if let NetEvent::TcpConnectionClosed { socket_id, .. } = event {
                closed.push(socket_id);
            }
        };

        event_loop.net.handle_timeout(999, &mut callback);
        event_loop.net.handle_timeout(1000, &mut callback);
        assert_eq!(closed, [event_loop.packets[1].1.socket_id]);
        assert_eq!(event_loop.net.next_timeout(), None);
    }

    /// Connection accepted by a TCP server, along with its peer.
    fn connect(event_loop: &mut Loop) -> (std::net::TcpStream, PacketSource) {
        let server_id = event_loop
            .net
            .add_tcp_server(bind(Protocol::Tcp), 7, 0)
            .unwrap();
        let address = event_loop.net.local_address(server_id).unwrap();
        let mut peer = std::net::TcpStream::connect(address).unwrap();

        peer.write_all(&frame(b"a")).unwrap();
        event_loop.run_until(|this| !this.packets.is_empty());

        (peer, event_loop.packets.pop().unwrap().1)
    }

    /// Packet whose bytes depend on the given number.
    fn numbered(number: u32) -> Vec<u8> {
        number.to_be_bytes().repeat(300 + number as usize % 7)
    }

    #[test]
    fn slow_tcp_peers_lose_whole_packets() {
        let mut event_loop = Loop::new();
        let (mut peer, source) = connect(&mut event_loop);
        let send = |event_loop: &Loop, number| {
            event_loop.net.send(
                source.socket_id,
                source.remote_address,
                Ecn::NotEct,
                &numbered(number),
            )
        };
        // Until the queue is full.
        let mut expected: Vec<_> = (0..)
            .take_while(|number| send(&event_loop, *number))
            .collect();
        let first_lost = expected.len() as u32;

        assert!(first_lost as usize * 1200 > MAX_QUEUED_LEN);
        assert!(!send(&event_loop, first_lost));

        // It is sent as the peer reads, and then others are accepted again.
        let reader = std::thread::spawn(move || {
            let mut numbers = Vec::new();
            let mut len = [0; 2];

            while peer.read_exact(&mut len).is_ok() {
                let mut data = vec![0; usize::from(u16::from_be_bytes(len))];

                peer.read_exact(&mut data).unwrap();

                let number = u32::from_be_bytes(*data.first_chunk().unwrap());

                assert_eq!(data, numbered(number));
                numbers.push(number);
            }

            numbers
        });
        let connection = event_loop.net.entry(source.socket_id).unwrap();
        let num_pending = || match &connection.kind {
            Kind::TcpConnection(connection) => connection.pending.borrow().len(),
            _ => unreachable!(),
        };

        event_loop.run_until(|_| num_pending() == 0);
        assert!(send(&event_loop, 1_000_000));
        expected.push(1_000_000);
        event_loop.net.close(source.socket_id, 0);
        drop(connection);
        event_loop.run_until(|this| this.net.entries.borrow().len() == 1);
        assert_eq!(reader.join().unwrap(), expected);
    }

    /// Makes it close the connection with a reset instead of properly.
    fn reset(peer: std::net::TcpStream) {
        socket2::SockRef::from(&peer)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(peer);
    }

    #[test]
    fn tcp_connections_reset_by_the_peer() {
        for is_closing in [false, true] {
            let mut event_loop = Loop::new();
            let (peer, source) = connect(&mut event_loop);
            let send = |event_loop: &Loop| {
                event_loop.net.send(
                    source.socket_id,
                    source.remote_address,
                    Ecn::NotEct,
                    &[1; 60000],
                )
            };

            // Something remains to be sent.
            while send(&event_loop) {}

            if is_closing {
                event_loop.net.close(source.socket_id, 0);
                assert!(!send(&event_loop));
                assert_eq!(event_loop.net.entries.borrow().len(), 2);
            }

            reset(peer);
            event_loop.run_until(|this| this.net.entries.borrow().len() == 1);
            assert!(!send(&event_loop));
            assert_eq!(event_loop.net.next_timeout(), None);

            // The owner is only told if it did not close it.
            let expected = if is_closing {
                vec![]
            } else {
                vec![source.socket_id]
            };

            assert_eq!(event_loop.closed, expected);
        }
    }

    // NOTE: Accepting cannot be made to fail without affecting other tests, so what is done then is
    // checked by hand.
    #[test]
    fn tcp_servers_accept_again_after_a_failure() {
        let mut event_loop = Loop::new();
        let net = &event_loop.net;
        let server_id = net.add_tcp_server(bind(Protocol::Tcp), 7, 0).unwrap();
        let _peer = std::net::TcpStream::connect(net.local_address(server_id).unwrap()).unwrap();
        let ignore = |event: NetEvent<'_, u8>| panic!("unexpected event: {event:?}");

        net.deadlines.borrow_mut().schedule(server_id, Some(1000));
        net.handle_timeout(999, ignore);
        assert!(!net.has_pending_reads());
        net.handle_timeout(1000, ignore);
        assert!(net.has_pending_reads());
        assert_eq!(net.next_timeout(), None);

        // The operating system says nothing about it.
        let start = Instant::now();

        while net.entries.borrow().len() < 2 {
            assert!(start.elapsed() < Duration::from_secs(10), "timeout");
            net.readable.borrow_mut().push_back(server_id);
            net.handle_pending_reads(1000, ignore);
        }

        // It does nothing once closed.
        net.deadlines.borrow_mut().schedule(server_id, Some(2000));
        net.close(server_id, 1000);
        assert_eq!(net.next_timeout(), None);
        event_loop.run_until(|this| !this.net.has_pending_reads());
    }

    #[test]
    fn closing_tcp_connections_do_not_wait_forever() {
        let mut event_loop = Loop::new();
        let (_peer, source) = connect(&mut event_loop);

        while event_loop.net.send(
            source.socket_id,
            source.remote_address,
            Ecn::NotEct,
            &[1; 60000],
        ) {}

        event_loop.net.close(source.socket_id, 5);
        // It cannot be saved anymore.
        event_loop.net.validate_tcp_connection(source.socket_id);

        let deadline_us = 5 + TCP_SHUTDOWN_TIMEOUT_US;

        assert_eq!(event_loop.net.next_timeout(), Some(deadline_us));
        event_loop.net.handle_timeout(deadline_us, |event| {
            panic!("unexpected event: {event:?}");
        });
        assert_eq!(event_loop.net.entries.borrow().len(), 1);
    }

    #[test]
    fn nothing_else_is_read_once_closed_by_the_callback() {
        let mut event_loop = Loop::new();
        let (mut peer, tcp_source) = connect(&mut event_loop);
        let udp_id = event_loop
            .net
            .add_udp_socket(bind(Protocol::Udp), 7)
            .unwrap();
        let udp_peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();

        peer.write_all(&frame(b"b").repeat(3)).unwrap();

        for _ in 0..3 {
            udp_peer
                .send_to(b"b", event_loop.net.local_address(udp_id).unwrap())
                .unwrap();
        }

        for id in [tcp_source.socket_id, udp_id] {
            let start = Instant::now();
            let mut num_packets = 0;

            while num_packets == 0 {
                assert!(start.elapsed() < Duration::from_secs(10), "timeout");
                event_loop.net.read(id, 0, |event| {
                    assert!(matches!(event, NetEvent::Packet { data: b"b", .. }));
                    num_packets += 1;
                    event_loop.net.close(id, 0);
                });
            }

            assert_eq!(num_packets, 1);
            assert!(event_loop.net.entry(id).is_none());
        }

        assert!(!event_loop.net.has_pending_reads());
    }

    #[test]
    fn many_connections_at_once() {
        const COUNT: usize = MAX_READS_AT_ONCE + 5;

        let mut event_loop = Loop::new();
        let server_id = event_loop
            .net
            .add_tcp_server(bind(Protocol::Tcp), 7, 0)
            .unwrap();
        let address = event_loop.net.local_address(server_id).unwrap();
        let peers: Vec<_> = (0..COUNT)
            .map(|_| std::net::TcpStream::connect(address).unwrap())
            .collect();

        event_loop.run_until(|this| this.net.entries.borrow().len() == COUNT + 1);

        // All of them are closed along with the server, which is not told to the owner.
        event_loop.net.close(server_id, 0);
        assert!(event_loop.net.entries.borrow().is_empty());

        for mut peer in peers {
            peer.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
        }

        event_loop.run_until(|this| !this.net.has_pending_reads());
        assert!(event_loop.closed.is_empty());
    }

    // NOTE: The socket never blocks in a loopback interface, so what it would do is done by hand.
    #[test]
    fn udp_queue() {
        let mut event_loop = Loop::new();
        let id = event_loop
            .net
            .add_udp_socket(bind(Protocol::Udp), 7)
            .unwrap();
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = peer.local_addr().unwrap();
        let entry = event_loop.net.entry(id).unwrap();
        let Kind::Udp(udp) = &entry.kind else {
            unreachable!()
        };

        udp.queue.borrow_mut().push_back(Datagram {
            remote_address: address,
            ecn: Ecn::NotEct,
            data: b"0".to_vec(),
        });
        udp.queued_len.set(1);

        // The order is kept.
        assert!(event_loop.net.send(id, address, Ecn::NotEct, b"1"));
        // It cannot be sent, which does not affect the others.
        assert!(event_loop
            .net
            .send(id, "[::1]:9".parse().unwrap(), Ecn::NotEct, b"unreachable"));
        assert!(event_loop.net.send(id, address, Ecn::NotEct, b"2"));
        assert_eq!(udp.queued_len.get(), 14);

        // It has a limit.
        udp.queued_len.set(MAX_QUEUED_LEN - 1);
        assert!(event_loop.net.send(id, address, Ecn::NotEct, b"3"));
        assert!(!event_loop.net.send(id, address, Ecn::NotEct, b"4"));
        udp.queued_len.set(15);

        event_loop.net.flush(id);
        assert_eq!((udp.queued_len.get(), udp.queue.borrow().len()), (0, 0));
        assert!(event_loop.net.send(id, address, Ecn::NotEct, b"5"));

        for expected in [b"0", b"1", b"2", b"3", b"5"] {
            let mut buffer = [0; 10];

            assert_eq!(peer.recv(&mut buffer).unwrap(), 1);
            assert_eq!(&buffer[..1], expected);
        }

        event_loop.run_until(|_| true);
    }

    #[test]
    fn what_cannot_be_sent() {
        let mut event_loop = Loop::new();
        let (_peer, source) = connect(&mut event_loop);
        let net = &event_loop.net;

        assert!(!net.send(source.socket_id, source.remote_address, Ecn::NotEct, b""));
        // Its length does not fit in the framing.
        assert!(!net.send(
            source.socket_id,
            source.remote_address,
            Ecn::NotEct,
            &[1; 65536]
        ));
        assert!(!net.send(source.listener_id, source.remote_address, Ecn::NotEct, b"a"));
        assert!(net.send(source.socket_id, source.remote_address, Ecn::NotEct, b"a"));
    }

    /// Marks go through, but where they are not supported.
    #[test]
    fn ecn() {
        const SUPPORTED: bool = cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd"
        ));

        let mut addresses = vec![("127.0.0.1", "127.0.0.1")];

        // The last one is an IPv4 path between IPv6 sockets.
        // NOTE: There may be no IPv6 at all.
        if std::net::UdpSocket::bind("[::1]:0").is_ok() {
            addresses.extend([("::1", "::1"), ("::", "::ffff:127.0.0.1")]);
        }

        for (local_ip, remote_ip) in addresses {
            let mut event_loop = Loop::new();
            let [sender, receiver] = [(); 2].map(|()| {
                let socket = PortManager::bind(
                    Protocol::Udp,
                    local_ip.parse::<IpAddr>().unwrap().into(),
                    0,
                    SocketFlags::default(),
                )
                .unwrap();

                event_loop.net.add_udp_socket(socket, 0).unwrap()
            });
            let address = SocketAddr::new(
                remote_ip.parse().unwrap(),
                event_loop.net.local_address(receiver).unwrap().port(),
            );
            let sent = [Ecn::Ect1, Ecn::NotEct, Ecn::Ce, Ecn::Ect0];

            for ecn in sent {
                assert!(event_loop.net.send(sender, address, ecn, b"a"));
            }

            event_loop.run_until(|this| this.packets.len() == sent.len());
            assert_eq!(
                event_loop.ecns,
                sent.map(|ecn| if SUPPORTED { ecn } else { Ecn::NotEct }),
                "{remote_ip}"
            );
            assert!(event_loop
                .packets
                .iter()
                .all(
                    |(_, source, data)| source.remote_address.ip() == address.ip() && data == b"a"
                ));
        }
    }

    #[test]
    fn queued_datagrams_keep_their_mark() {
        let mut event_loop = Loop::new();
        let [sender, receiver] = [(); 2].map(|()| {
            event_loop
                .net
                .add_udp_socket(bind(Protocol::Udp), 0)
                .unwrap()
        });
        let entry = event_loop.net.entry(sender).unwrap();
        let Kind::Udp(udp) = &entry.kind else {
            panic!();
        };

        udp.queue.borrow_mut().push_back(Datagram {
            remote_address: event_loop.net.local_address(receiver).unwrap(),
            ecn: Ecn::Ect1,
            data: b"a".to_vec(),
        });
        udp.queued_len.set(1);
        event_loop.net.flush(sender);
        event_loop.run_until(|this| !this.packets.is_empty());

        if cfg!(target_os = "linux") {
            assert_eq!(event_loop.ecns, [Ecn::Ect1]);
        }
    }
}
