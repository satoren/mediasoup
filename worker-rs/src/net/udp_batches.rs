//! Datagrams sent together by means of UDP GSO (generic segmentation offload) of Linux.

use super::{Entry, SocketId, Udp};
use socket2::SockAddr;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;

pub(super) const IS_SUPPORTED: bool = cfg!(target_os = "linux");

/// `UDP_MAX_SEGMENTS` of the oldest kernels that have it.
const MAX_SEGMENTS: usize = 64;
/// Maximum payload of an IPv4 packet, which also applies before being segmented.
const MAX_BATCH_LEN: usize = 65507;
/// Longer datagrams may have to be fragmented by IP, which is not possible with GSO.
const MAX_SEGMENT_LEN: usize = 1452;
/// Buffers kept to be reused.
const MAX_IDLE_BATCHES: usize = 1024;

/// Consecutive datagrams with the same destination and length, although the last one may be shorter.
struct Batch<O> {
    /// It keeps the socket open even if it is closed in the meantime.
    entry: Option<Rc<Entry<O>>>,
    remote_address: SocketAddr,
    data: Vec<u8>,
    segment_len: usize,
}

pub(super) struct UdpBatches<O> {
    /// Just the first ones, as many as `indexes`, are in use.
    batches: Vec<Batch<O>>,
    indexes: HashMap<(SocketId, SocketAddr), usize>,
}

impl<O> Default for UdpBatches<O> {
    fn default() -> Self {
        Self {
            batches: Vec::new(),
            indexes: HashMap::new(),
        }
    }
}

impl<O> Batch<O> {
    fn accepts(&self, len: usize) -> bool {
        len <= self.segment_len
            && self.data.len().is_multiple_of(self.segment_len)
            && self.data.len() / self.segment_len < MAX_SEGMENTS
            && self.data.len() + len <= MAX_BATCH_LEN
    }

    fn send(&mut self) {
        if let Some(entry) = &self.entry {
            if let super::Kind::Udp(udp) = &entry.kind {
                udp.send_segments(self.remote_address, &self.data, self.segment_len);
            }
        }

        self.data.clear();
    }
}

impl<O> UdpBatches<O> {
    /// Same as [`Udp::send()`], but failures that are not known in advance are not reported.
    pub(super) fn send(
        &mut self,
        id: SocketId,
        entry: &Rc<Entry<O>>,
        udp: &Udp,
        remote_address: SocketAddr,
        data: &[u8],
    ) -> bool {
        let index = self.indexes.get(&(id, remote_address)).copied();

        if data.len() > MAX_SEGMENT_LEN
            || entry.local_address.is_ipv4() != remote_address.is_ipv4()
            || !udp.queue.borrow().is_empty()
        {
            // Keep the order.
            if let Some(index) = index {
                self.batches[index].send();
            }

            return udp.send(remote_address, data);
        }

        let index = index.unwrap_or_else(|| self.start(id, entry, remote_address));
        let batch = &mut self.batches[index];

        if !batch.data.is_empty() && !batch.accepts(data.len()) {
            batch.send();
        }

        if batch.data.is_empty() {
            batch.segment_len = data.len();
        }

        batch.data.extend_from_slice(data);

        true
    }

    fn start(&mut self, id: SocketId, entry: &Rc<Entry<O>>, remote_address: SocketAddr) -> usize {
        let index = self.indexes.len();

        self.indexes.insert((id, remote_address), index);

        if let Some(batch) = self.batches.get_mut(index) {
            batch.entry = Some(Rc::clone(entry));
            batch.remote_address = remote_address;
        } else {
            self.batches.push(Batch {
                entry: Some(Rc::clone(entry)),
                remote_address,
                data: Vec::new(),
                segment_len: 0,
            });
        }

        index
    }

    pub(super) fn flush(&mut self) {
        for batch in &mut self.batches[..self.indexes.len()] {
            batch.send();
            batch.entry = None;
        }

        self.indexes.clear();
        self.batches.truncate(MAX_IDLE_BATCHES);
    }
}

impl Udp {
    /// Sends all the datagrams, of the given length but the last one, that `data` has.
    fn send_segments(&self, remote_address: SocketAddr, data: &[u8], segment_len: usize) {
        if data.is_empty() {
            return;
        }

        if data.len() > segment_len
            && self.queue.borrow().is_empty()
            && send_with_gso(&self.socket, remote_address, data, segment_len).is_ok()
        {
            return;
        }

        // NOTE: Nothing was sent if it failed. It may be because the socket would block, but also
        // because the route does not support GSO or its MTU is lower than the datagrams.
        for datagram in data.chunks(segment_len) {
            self.send(remote_address, datagram);
        }
    }
}

#[cfg(target_os = "linux")]
fn send_with_gso(
    socket: &mio::net::UdpSocket,
    remote_address: SocketAddr,
    data: &[u8],
    segment_len: usize,
) -> io::Result<usize> {
    // `cmsghdr` of the kernel, which is made of a `size_t` and two `int`, followed by an `u16` and
    // the padding of `CMSG_SPACE()`.
    const HEADER_LEN: usize = size_of::<usize>() + 2 * size_of::<libc::c_int>();
    const LEVEL_OFFSET: usize = size_of::<usize>();
    const TYPE_OFFSET: usize = LEVEL_OFFSET + size_of::<libc::c_int>();

    let mut control = [0; HEADER_LEN + size_of::<usize>()];
    let segment_len = u16::try_from(segment_len).map_err(io::Error::other)?;

    control[..LEVEL_OFFSET].copy_from_slice(&(HEADER_LEN + size_of::<u16>()).to_ne_bytes());
    control[LEVEL_OFFSET..TYPE_OFFSET].copy_from_slice(&libc::SOL_UDP.to_ne_bytes());
    control[TYPE_OFFSET..HEADER_LEN].copy_from_slice(&libc::UDP_SEGMENT.to_ne_bytes());
    control[HEADER_LEN..HEADER_LEN + size_of::<u16>()].copy_from_slice(&segment_len.to_ne_bytes());

    socket2::SockRef::from(socket).sendmsg(
        &socket2::MsgHdr::new()
            .with_addr(&SockAddr::from(remote_address))
            .with_buffers(&[io::IoSlice::new(data)])
            .with_control(&control),
        0,
    )
}

#[cfg(not(target_os = "linux"))]
fn send_with_gso(
    _socket: &mio::net::UdpSocket,
    _remote_address: SocketAddr,
    _data: &[u8],
    _segment_len: usize,
) -> io::Result<usize> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use crate::net::{Kind, Net};
    use crate::rtc::port_manager::{PortManager, Protocol, SocketFlags};
    use mio::Poll;
    use std::net::{IpAddr, Ipv4Addr, UdpSocket};
    use std::time::Duration;

    fn net() -> (Net<u8>, crate::net::SocketId) {
        let mut net = Net::new(Poll::new().unwrap().registry().try_clone().unwrap());

        net.enable_udp_gso();

        let socket = PortManager::bind(
            Protocol::Udp,
            IpAddr::from(Ipv4Addr::LOCALHOST).into(),
            0,
            SocketFlags::default(),
        )
        .unwrap();
        let id = net.add_udp_socket(socket, 7).unwrap();

        (net, id)
    }

    fn peer() -> UdpSocket {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();

        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        peer
    }

    fn receive(peer: &UdpSocket) -> Vec<u8> {
        let mut buffer = [0; 65536];
        let len = peer.recv(&mut buffer).unwrap();

        buffer[..len].to_vec()
    }

    #[test]
    fn datagrams_are_kept() {
        let (net, id) = net();
        let peers = [peer(), peer()];
        // Shorter, equal and longer ones, too long for GSO, and more than those of a batch.
        let lens = [100, 100, 50, 50, 60, 60, 1, 3000, 100, 100]
            .into_iter()
            .chain([20; 150]);
        let datagrams: Vec<_> = lens
            .enumerate()
            .map(|(index, len)| vec![index as u8; len])
            .collect();

        net.batched(|| {
            for datagram in &datagrams {
                for peer in &peers {
                    assert!(net.send(id, peer.local_addr().unwrap(), datagram));
                }
            }

            assert!(!net.send(id, "[::1]:9".parse().unwrap(), b"a"));
        });

        for peer in &peers {
            for datagram in &datagrams {
                assert_eq!(receive(peer), *datagram);
            }
        }
    }

    #[test]
    fn sent_although_the_socket_is_closed() {
        let (net, id) = net();
        let peer = peer();
        let address = peer.local_addr().unwrap();

        net.batched(|| {
            assert!(net.send(id, address, b"1"));
            net.close(id, 0);
            assert!(!net.send(id, address, b"2"));
        });
        assert_eq!(receive(&peer), b"1");
    }

    #[test]
    fn order_is_kept_when_the_socket_blocks() {
        let (net, id) = net();
        let peer = peer();
        let address = peer.local_addr().unwrap();
        let entry = net.entry(id).unwrap();
        let Kind::Udp(udp) = &entry.kind else {
            unreachable!()
        };

        // NOTE: It never blocks in a loopback interface, so what it would do is done by hand.
        net.batched(|| {
            net.send(id, address, b"1");
            net.send(id, address, b"2");
            udp.queue.borrow_mut().push_back((address, b"0".to_vec()));
            udp.queued_len.set(1);
            net.send(id, address, b"3");
        });
        assert_eq!(udp.queue.borrow().len(), 4);
        net.flush(id);

        for expected in [b"0", b"1", b"2", b"3"] {
            assert_eq!(receive(&peer), expected);
        }
    }
}
