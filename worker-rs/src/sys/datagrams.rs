//! Datagrams sent and received by an UDP socket, many of them per system call in Linux.

use mio::net::UdpSocket;
use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;

/// Datagrams taken from a socket before giving a chance to others.
pub(crate) const MAX_RECEIVED_AT_ONCE: usize = 32;
#[cfg(target_os = "linux")]
const MAX_SENT_AT_ONCE: usize = 64;
/// Enough for any datagram.
const MAX_LEN: usize = 65536;

/// Sends the first ones of a non-empty queue. Returns how many, or the error of the very first one.
#[cfg(target_os = "linux")]
pub(crate) fn send(
    socket: &UdpSocket,
    queue: &VecDeque<(SocketAddr, Vec<u8>)>,
) -> io::Result<usize> {
    use rustix::net::addr::SocketAddrArg;
    use rustix::net::{sendmmsg, MMsgHdr, SendAncillaryBuffer, SendFlags, SocketAddrAny};
    use std::io::IoSlice;

    // It is a bit cheaper.
    if let [(remote_address, data)] = queue.as_slices().0 {
        return socket.send_to(data, *remote_address).map(|_| 1);
    }

    let mut datagrams: Vec<(
        SocketAddrAny,
        [IoSlice<'_>; 1],
        SendAncillaryBuffer<'_, '_, '_>,
    )> = queue
        .iter()
        .take(MAX_SENT_AT_ONCE)
        .map(|(remote_address, data)| {
            (
                remote_address.as_any(),
                [IoSlice::new(data)],
                SendAncillaryBuffer::default(),
            )
        })
        .collect();
    let mut messages: Vec<_> = datagrams
        .iter_mut()
        .map(|(remote_address, data, control)| {
            MMsgHdr::new_with_addr(remote_address, data, control)
        })
        .collect();

    Ok(sendmmsg(socket, &mut messages, SendFlags::empty())?)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn send(
    socket: &UdpSocket,
    queue: &VecDeque<(SocketAddr, Vec<u8>)>,
) -> io::Result<usize> {
    match queue.front() {
        Some((remote_address, data)) => socket.send_to(data, *remote_address).map(|_| 1),
        None => Ok(0),
    }
}

/// Takes datagrams from sockets.
pub(crate) struct Receiver {
    /// Room for [`MAX_RECEIVED_AT_ONCE`] datagrams of [`MAX_LEN`] bytes. The operating system just
    /// gives memory to the parts of it that are ever written.
    buffer: Vec<u8>,
    /// Address and length of each datagram in the buffer.
    received: Vec<(SocketAddr, usize)>,
    #[cfg(target_os = "linux")]
    headers: linux::Headers,
}

impl Receiver {
    pub(crate) fn new() -> Self {
        Self {
            buffer: vec![0; MAX_RECEIVED_AT_ONCE * MAX_LEN],
            received: Vec::with_capacity(MAX_RECEIVED_AT_ONCE),
            #[cfg(target_os = "linux")]
            headers: linux::Headers::new(),
        }
    }

    /// What was taken by the last call to [`Self::receive()`].
    pub(crate) fn datagrams(&self) -> impl Iterator<Item = (SocketAddr, &[u8])> {
        self.received
            .iter()
            .zip(self.buffer.as_chunks::<MAX_LEN>().0)
            .map(|((remote_address, len), data)| (*remote_address, &data[..*len]))
    }

    /// Replaces the datagrams with others. Returns whether there is nothing else to read, in which
    /// case the event loop tells about whatever arrives later.
    #[cfg(target_os = "linux")]
    pub(crate) fn receive(&mut self, socket: &UdpSocket, is_ipv4: bool) -> bool {
        self.received.clear();

        for _ in 0..MAX_RECEIVED_AT_ONCE {
            match self
                .headers
                .receive(socket, is_ipv4, &mut self.buffer, &mut self.received)
            {
                // It only stops before if there are no more.
                Ok(()) => return self.received.len() < MAX_RECEIVED_AT_ONCE,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                // For instance, an ICMP error due to a previous datagram.
                Err(_) => {}
            }
        }

        false
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn receive(&mut self, socket: &UdpSocket, _is_ipv4: bool) -> bool {
        self.received.clear();

        for _ in 0..MAX_RECEIVED_AT_ONCE {
            let offset = self.received.len() * MAX_LEN;

            match socket.recv_from(&mut self.buffer[offset..offset + MAX_LEN]) {
                Ok((len, remote_address)) => self.received.push((remote_address, len)),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                // For instance, an ICMP error due to a previous datagram.
                Err(_) => {}
            }
        }

        false
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{MAX_LEN, MAX_RECEIVED_AT_ONCE};
    use mio::net::UdpSocket;
    use nix::sys::socket::{
        recvmmsg, MsgFlags, MultiHeaders, SockaddrIn, SockaddrIn6, SockaddrLike,
    };
    use std::io::{self, IoSliceMut};
    use std::net::SocketAddr;
    use std::os::fd::AsRawFd;

    /// NOTE: Each IP version needs its own ones. The length of the addresses is replaced with that of
    /// the received ones and never restored, so longer ones would be truncated later.
    pub(super) struct Headers {
        ipv4: MultiHeaders<SockaddrIn>,
        ipv6: MultiHeaders<SockaddrIn6>,
    }

    impl Headers {
        pub(super) fn new() -> Self {
            Self {
                ipv4: MultiHeaders::preallocate(MAX_RECEIVED_AT_ONCE, None),
                ipv6: MultiHeaders::preallocate(MAX_RECEIVED_AT_ONCE, None),
            }
        }

        pub(super) fn receive(
            &mut self,
            socket: &UdpSocket,
            is_ipv4: bool,
            buffer: &mut [u8],
            received: &mut Vec<(SocketAddr, usize)>,
        ) -> io::Result<()> {
            if is_ipv4 {
                receive(&mut self.ipv4, socket, buffer, received)
            } else {
                receive(&mut self.ipv6, socket, buffer, received)
            }
        }
    }

    fn receive<S>(
        headers: &mut MultiHeaders<S>,
        socket: &UdpSocket,
        buffer: &mut [u8],
        received: &mut Vec<(SocketAddr, usize)>,
    ) -> io::Result<()>
    where
        S: SockaddrLike + Copy + Into<SocketAddr>,
    {
        let mut slices: Vec<_> = buffer
            .as_chunks_mut::<MAX_LEN>()
            .0
            .iter_mut()
            .map(|slice| [IoSliceMut::new(slice)])
            .collect();
        let messages = recvmmsg(
            socket.as_raw_fd(),
            headers,
            &mut slices,
            MsgFlags::empty(),
            None,
        )?;

        received
            .extend(messages.filter_map(|message| Some((message.address?.into(), message.bytes))));

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Socket of the event loop, along with that of its peer. `None` if there is no support for
    /// that IP version.
    fn sockets(ip: &str) -> Option<(UdpSocket, std::net::UdpSocket)> {
        let socket = std::net::UdpSocket::bind((ip, 0)).ok()?;
        let peer = std::net::UdpSocket::bind((ip, 0)).unwrap();

        socket.set_nonblocking(true).unwrap();

        Some((UdpSocket::from_std(socket), peer))
    }

    /// The same one receives from sockets of different IP versions.
    #[test]
    fn received_datagrams() {
        let mut receiver = Receiver::new();
        // The biggest one that can be sent. macOS has a lower limit by default.
        let big = vec![
            9;
            if cfg!(target_os = "macos") {
                9216
            } else {
                65507
            }
        ];
        let others: Vec<_> = (0..MAX_RECEIVED_AT_ONCE as u8 + 3)
            .map(|index| vec![index; usize::from(index)])
            .collect();

        for ip in ["127.0.0.1", "::1", "127.0.0.1", "::1"] {
            let Some((socket, peer)) = sockets(ip) else {
                continue;
            };
            let address = socket.local_addr().unwrap();
            let is_ipv4 = address.is_ipv4();

            assert!(receiver.receive(&socket, is_ipv4));
            assert_eq!(receiver.datagrams().count(), 0);

            for expected in [std::slice::from_ref(&big), &others[..]] {
                for data in expected {
                    peer.send_to(data, address).unwrap();
                }

                let mut received = Vec::new();
                let start = Instant::now();

                // They may take a while to arrive, even through a loopback interface.
                while received.len() < expected.len() {
                    assert!(
                        start.elapsed() < Duration::from_secs(10),
                        "timeout, received: {}",
                        received.len()
                    );
                    receiver.receive(&socket, is_ipv4);

                    for (remote_address, data) in receiver.datagrams() {
                        assert_eq!(remote_address, peer.local_addr().unwrap());
                        received.push(data.to_vec());
                    }
                }

                let lens =
                    |datagrams: &[Vec<u8>]| datagrams.iter().map(Vec::len).collect::<Vec<_>>();

                assert_eq!(lens(&received), lens(expected));
                assert!(received == expected);
                // There is nothing else.
                assert!(receiver.receive(&socket, is_ipv4));
                assert_eq!(receiver.datagrams().count(), 0);
            }
        }
    }

    #[test]
    fn sent_datagrams() {
        for ip in ["127.0.0.1", "::1"] {
            let Some((socket, peer)) = sockets(ip) else {
                continue;
            };
            let (_, other_peer) = sockets(ip).unwrap();
            let peers = [peer, other_peer];
            let mut queue: VecDeque<_> = (0..100)
                .map(|index| {
                    let peer = &peers[usize::from(index) % 2];

                    (peer.local_addr().unwrap(), vec![index; 10])
                })
                .collect();

            while !queue.is_empty() {
                let sent = send(&socket, &queue).unwrap();

                assert!(sent > 0);
                queue.drain(..sent);
            }

            for index in 0..100 {
                let mut buffer = [0; 20];
                let (len, from) = peers[usize::from(index) % 2]
                    .recv_from(&mut buffer)
                    .unwrap();

                assert_eq!(from, socket.local_addr().unwrap());
                assert_eq!(buffer[..len], [index; 10]);
            }
        }
    }

    #[test]
    fn only_the_first_one_fails() {
        let (socket, peer) = sockets("127.0.0.1").unwrap();
        let good = (peer.local_addr().unwrap(), vec![1]);
        // It does not fit in a datagram.
        let bad = (peer.local_addr().unwrap(), vec![2; 65536]);

        // Something must be sent before failing.
        let sent = send(
            &socket,
            &VecDeque::from([good.clone(), bad.clone(), good.clone()]),
        );

        assert_eq!(sent.unwrap(), 1);
        assert!(send(&socket, &VecDeque::from([bad.clone(), good])).is_err());
        assert!(send(&socket, &VecDeque::from([bad])).is_err());
    }
}
