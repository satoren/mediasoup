//! Reading and writing of the ECN codepoint of UDP datagrams, which goes in the IP header.
//!
//! It is only available in some platforms. In the others datagrams are never marked and all of them
//! look like not ECN capable, which the congestion control on the other side takes as a path that
//! does not support it.

#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    all(test, target_os = "linux")
))]
pub(crate) use receiving::*;
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
pub(crate) use supported::*;
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
pub(crate) use unsupported::*;

#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
mod supported {
    /// Just the tests need to know it.
    #[cfg(test)]
    pub(crate) const IS_SUPPORTED: bool = true;

    use crate::rtc::ecn::Ecn;
    use mio::net::UdpSocket;
    use nix::sys::socket::{
        sendmsg, ControlMessage, ControlMessageOwned, MsgFlags, RecvMsg, SockaddrStorage,
    };
    use socket2::Socket;
    use std::io::{self, ErrorKind, IoSlice};
    use std::net::SocketAddr;
    use std::os::fd::AsRawFd;

    /// Asks for the codepoint of the received datagrams.
    pub(crate) fn enable_receiving(socket: &Socket) -> io::Result<()> {
        if socket.local_addr()?.is_ipv6() {
            socket.set_recv_tclass_v6(true)?;

            // Such a socket may also receive IPv4 datagrams.
            // NOTE: Not all systems allow it, and then there are no such datagrams or they look like
            // not ECN capable.
            let _ = socket.set_recv_tos_v4(true);

            Ok(())
        } else {
            socket.set_recv_tos_v4(true)
        }
    }

    /// `None` if the operating system did not give it.
    pub(crate) fn from_control_messages<S>(message: &RecvMsg<'_, '_, S>) -> Option<Ecn> {
        message.cmsgs().ok()?.find_map(|message| match message {
            ControlMessageOwned::Ipv4Tos(tos) => Some(Ecn::from_bits(tos)),
            ControlMessageOwned::Ipv6TClass(class) => Some(Ecn::from_bits(class as u8)),
            _ => None,
        })
    }

    pub(crate) fn send_to(
        socket: &UdpSocket,
        data: &[u8],
        remote_address: SocketAddr,
        ecn: Ecn,
    ) -> io::Result<usize> {
        if ecn == Ecn::NotEct {
            return socket.send_to(data, remote_address);
        }

        let (tos, class) = (ecn.to_bits(), i32::from(ecn.to_bits()));
        // NOTE: The one of IPv4 is also needed to reach IPv4 addresses through an IPv6 socket.
        let control = if remote_address.ip().to_canonical().is_ipv4() {
            ControlMessage::Ipv4Tos(&tos)
        } else {
            ControlMessage::Ipv6TClass(&class)
        };

        match socket.try_io(|| {
            Ok(sendmsg(
                socket.as_raw_fd(),
                &[IoSlice::new(data)],
                &[control],
                MsgFlags::empty(),
                Some(&SockaddrStorage::from(remote_address)),
            )?)
        }) {
            // The system may not support it, and the mark is not worth losing the datagram.
            Err(error) if error.kind() != ErrorKind::WouldBlock => {
                socket.send_to(data, remote_address)
            }
            result => result,
        }
    }
}

/// Linux takes many datagrams at once instead.
#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    all(test, target_os = "linux")
))]
mod receiving {
    use super::from_control_messages;
    use crate::rtc::ecn::Ecn;
    use mio::net::UdpSocket;
    use nix::sys::socket::{recvmsg, MsgFlags, SockaddrStorage};
    use std::io::{self, ErrorKind, IoSliceMut};
    use std::net::SocketAddr;
    use std::os::fd::AsRawFd;

    /// Room for the control messages with the TOS and the traffic class, properly aligned.
    #[repr(C, align(8))]
    struct ControlBuffer([u8; 64]);

    pub(crate) fn recv_from(
        socket: &UdpSocket,
        buffer: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Ecn)> {
        socket.try_io(|| {
            let mut control = ControlBuffer([0; 64]);
            let mut iov = [IoSliceMut::new(buffer)];
            let message = recvmsg::<SockaddrStorage>(
                socket.as_raw_fd(),
                &mut iov,
                Some(&mut control.0),
                MsgFlags::empty(),
            )?;
            let remote_address = message
                .address
                .as_ref()
                .and_then(to_socket_addr)
                .ok_or(ErrorKind::InvalidData)?;
            let ecn = from_control_messages(&message).unwrap_or_default();

            Ok((message.bytes, remote_address, ecn))
        })
    }

    fn to_socket_addr(address: &SockaddrStorage) -> Option<SocketAddr> {
        if let Some(address) = address.as_sockaddr_in() {
            Some(SocketAddr::V4((*address).into()))
        } else {
            Some(SocketAddr::V6((*address.as_sockaddr_in6()?).into()))
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
mod unsupported {
    /// Just the tests need to know it.
    #[cfg(test)]
    pub(crate) const IS_SUPPORTED: bool = false;

    use crate::rtc::ecn::Ecn;
    use mio::net::UdpSocket;
    use socket2::Socket;
    use std::io;
    use std::net::SocketAddr;

    pub(crate) fn enable_receiving(_socket: &Socket) -> io::Result<()> {
        Ok(())
    }

    pub(crate) fn recv_from(
        socket: &UdpSocket,
        buffer: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Ecn)> {
        let (len, remote_address) = socket.recv_from(buffer)?;

        Ok((len, remote_address, Ecn::NotEct))
    }

    pub(crate) fn send_to(
        socket: &UdpSocket,
        data: &[u8],
        remote_address: SocketAddr,
        _ecn: Ecn,
    ) -> io::Result<usize> {
        socket.send_to(data, remote_address)
    }
}
