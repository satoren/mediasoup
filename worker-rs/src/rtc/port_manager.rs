//! Binding of UDP and TCP sockets, either in a given port or in any free one of a range.

use crate::error::{ms_new_error, ms_new_type_error, Result};
use crate::sys;
use crate::threads::lock;
use crate::utils::crypto::random_index;
use crate::utils::ip::ScopedIp;
use socket2::{Domain, Socket, Type};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::Mutex;

const MS_CLASS: &str = "RTC::PortManager";

const TCP_LISTEN_BACKLOG: i32 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Protocol {
    Udp,
    Tcp,
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SocketFlags {
    /// Ignored in IPv4.
    pub(crate) ipv6_only: bool,
    /// Ignored in TCP.
    pub(crate) udp_reuse_port: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PortRangeKey {
    protocol: Protocol,
    ip: ScopedIp,
    min_port: u16,
    max_port: u16,
}

/// UDP port in use that others can also bind, since the operating system allows it with
/// [`SocketFlags::udp_reuse_port`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SharedPort {
    pub(crate) ip: ScopedIp,
    pub(crate) ipv6_only: bool,
    pub(crate) port: u16,
    /// Difference with the requested one, see [`PortManager::bind_shared()`].
    pub(crate) offset: u16,
    pub(crate) is_from_range: bool,
}

/// Those of all the Workers of the process, which may also have several threads.
static SHARED_PORTS: Mutex<Vec<SharedPort>> = Mutex::new(Vec::new());

fn remove_shared_port(is_it: impl Fn(&SharedPort) -> bool) {
    let mut ports = lock(&SHARED_PORTS);

    if let Some(index) = ports.iter().position(is_it) {
        ports.swap_remove(index);
    }
}

impl SharedPort {
    /// Whether what is sent to one of them may be received by the other.
    fn overlaps(&self, other: &Self) -> bool {
        // NOTE: The unspecified IPv6 address also receives what is sent to IPv4 ones.
        let includes = |a: &Self, b: &Self| {
            a.ip.ip.is_unspecified()
                && (a.ip.ip.is_ipv4() == b.ip.ip.is_ipv4() || (a.ip.ip.is_ipv6() && !a.ipv6_only))
        };

        self.port == other.port
            && (self.ip == other.ip || includes(self, other) || includes(other, self))
    }
}

struct PortRange {
    /// Whether each port in the range is in use.
    ports: Vec<bool>,
    num_used_ports: usize,
}

/// Keeps track of the ports in use of each range, so that it is not needed to try to bind on them
/// in order to know it.
#[derive(Default)]
pub(crate) struct PortManager {
    port_ranges: HashMap<PortRangeKey, PortRange>,
}

impl PortManager {
    /// Binds on the given port. If it is 0 the operating system chooses it.
    pub(crate) fn bind(
        protocol: Protocol,
        ip: ScopedIp,
        port: u16,
        flags: SocketFlags,
    ) -> Result<Socket> {
        bind_socket(protocol, ip, port, flags).map_err(|error| {
            ms_new_error!(
                "Bind",
                "bind failed [protocol:{protocol}, ip:'{ip}', port:{port}]: {error}"
            )
        })
    }

    /// Same but for a port that is allowed to be in use, which is known until [`Self::unbind_shared()`] is called.
    ///
    /// `offset` is the difference between it and the port that was requested. Who requested different
    /// ports does not expect them to be the same, so it fails in that case rather than silently not
    /// receiving anything.
    pub(crate) fn bind_shared(
        ip: ScopedIp,
        port: u16,
        offset: u16,
        flags: SocketFlags,
    ) -> Result<(Socket, SharedPort)> {
        let shared_port = SharedPort {
            ip,
            ipv6_only: flags.ipv6_only,
            port,
            offset,
            is_from_range: false,
        };
        let mut ports = lock(&SHARED_PORTS);
        // NOTE: The ones of a range have no offset.
        let is_used = ports
            .iter()
            .any(|other| other.offset != offset && other.overlaps(&shared_port));

        if is_used {
            return Err(ms_new_error!(
                "Bind",
                "port already used by other thread [protocol:udp, ip:'{ip}', port:{port}]"
            ));
        }

        let socket = Self::bind(Protocol::Udp, ip, port, flags)?;

        ports.push(shared_port);

        Ok((socket, shared_port))
    }

    pub(crate) fn unbind_shared(port: SharedPort) {
        remove_shared_port(|other| *other == port);
    }

    /// Binds on any free port of the given range (both limits included), which remains in use until
    /// [`Self::unbind()`] is called with the returned key and port. The reserved ones are not used.
    pub(crate) fn bind_in_range(
        &mut self,
        protocol: Protocol,
        ip: ScopedIp,
        (min_port, max_port): (u16, u16),
        flags: SocketFlags,
        reserved: &[(Protocol, SharedPort)],
    ) -> Result<(Socket, PortRangeKey, u16)> {
        const FUNC: &str = "Bind";

        // Port 0 would make the operating system choose a port out of the range.
        if min_port == 0 {
            return Err(ms_new_type_error!(FUNC, "minPort cannot be 0"));
        }

        if max_port < min_port {
            return Err(ms_new_type_error!(
                FUNC,
                "maxPort cannot be less than minPort"
            ));
        }

        let key = PortRangeKey {
            protocol,
            ip,
            min_port,
            max_port,
        };
        let num_ports = usize::from(max_port - min_port) + 1;
        let used_ports = self.port_ranges.get(&key).map(|range| &range.ports);
        let is_shared = protocol == Protocol::Udp && flags.udp_reuse_port;
        let mut shared_ports = lock(&SHARED_PORTS);
        let first_idx = random_index(num_ports as u32) as usize;

        for attempt in 0..num_ports {
            let idx = (first_idx + attempt) % num_ports;

            if used_ports.is_some_and(|ports| ports[idx]) {
                continue;
            }

            // NOTE: It cannot overflow since `idx` is at most `max_port - min_port`.
            let port = min_port + idx as u16;
            let candidate = SharedPort {
                ip,
                ipv6_only: flags.ipv6_only,
                port,
                offset: 0,
                is_from_range: true,
            };
            let is_of_other_thread = shared_ports
                .iter()
                .any(|other| other.offset != 0 && other.overlaps(&candidate));

            let is_reserved = reserved
                .iter()
                .any(|(other, port)| *other == protocol && port.overlaps(&candidate));

            if (protocol == Protocol::Udp && is_of_other_thread) || is_reserved {
                continue;
            }

            // The port may still be in use by others.
            match bind_socket(protocol, ip, port, flags) {
                Ok(socket) => {
                    let range = self.port_ranges.entry(key).or_insert_with(|| PortRange {
                        ports: vec![false; num_ports],
                        num_used_ports: 0,
                    });

                    range.ports[idx] = true;
                    range.num_used_ports += 1;

                    if is_shared {
                        shared_ports.push(candidate);
                    }

                    return Ok((socket, key, port));
                }
                // No other port would work.
                Err(error)
                    if error.kind() == io::ErrorKind::AddrNotAvailable
                        || sys::is_too_many_sockets(&error) =>
                {
                    return Err(ms_new_error!(
                        FUNC,
                        "port bind failed [protocol:{protocol}, ip:'{ip}', port:{port}]: {error}"
                    ));
                }
                Err(_) => {}
            }
        }

        Err(ms_new_error!(
            FUNC,
            "no more available ports [protocol:{protocol}, ip:'{ip}', numAttempt:{num_ports}]"
        ))
    }

    /// # Panics
    /// If the port is not in use in the range of the given key.
    pub(crate) fn unbind(&mut self, key: &PortRangeKey, port: u16) {
        let range = self
            .port_ranges
            .get_mut(key)
            .unwrap_or_else(|| panic!("{key:?} does not exist"));
        let used = &mut range.ports[usize::from(port - key.min_port)];

        assert!(*used, "port {port} is not used");

        *used = false;

        if key.protocol == Protocol::Udp {
            // NOTE: It is not there unless it was bound with `udp_reuse_port`.
            remove_shared_port(|other| {
                other.is_from_range && other.ip == key.ip && other.port == port
            });
        }

        range.num_used_ports -= 1;

        if range.num_used_ports == 0 {
            self.port_ranges.remove(key);
        }
    }
}

fn bind_socket(
    protocol: Protocol,
    ip: ScopedIp,
    port: u16,
    flags: SocketFlags,
) -> io::Result<Socket> {
    let address = ip.with_port(port);
    let socket = Socket::new(
        Domain::for_address(address),
        match protocol {
            Protocol::Udp => Type::DGRAM,
            Protocol::Tcp => Type::STREAM,
        },
        None,
    )?;

    socket.set_nonblocking(true)?;

    if address.is_ipv6()
        && (flags.ipv6_only || protocol == Protocol::Tcp || sys::IPV6_ONLY_BY_DEFAULT)
    {
        socket.set_only_v6(flags.ipv6_only)?;
    }

    match protocol {
        Protocol::Udp => {
            if flags.udp_reuse_port {
                sys::set_udp_reuse(&socket)?;
            } else {
                sys::set_exclusive_port(&socket)?;
            }

            socket.bind(&address.into())?;
        }
        Protocol::Tcp => {
            sys::set_tcp_reuse(&socket)?;
            sys::set_exclusive_port(&socket)?;
            socket.bind(&address.into())?;
            socket.listen(TCP_LISTEN_BACKLOG)?;
        }
    }

    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use crate::utils::ip::parse_ip;
    use std::net::{IpAddr, Ipv4Addr};

    // NOTE: Another process could be using any port, so take a block of them that is known to be
    // free by binding on all of them first. Each test starts at its own port, since 127.0.0.1 is the
    // only loopback address in macOS.
    fn free_range(ip: ScopedIp, first: u16, len: u16) -> (u16, u16) {
        (first..first + 10000)
            .step_by(usize::from(len))
            .find(|min| {
                let sockets = (*min..min + len)
                    .map(|port| bind_socket(Protocol::Udp, ip, port, SocketFlags::default()))
                    .collect::<io::Result<Vec<_>>>();

                sockets.is_ok()
            })
            .map(|min| (min, min + len - 1))
            .expect("no free ports")
    }

    #[test]
    fn all_ports_of_a_range_are_used_and_released() {
        let ip = ScopedIp::from(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let range = free_range(ip, 20000, 4);
        let mut manager = PortManager::default();
        let bind = |manager: &mut PortManager| {
            manager.bind_in_range(Protocol::Udp, ip, range, SocketFlags::default(), &[])
        };
        let mut bound = (0..4)
            .map(|_| bind(&mut manager).unwrap())
            .collect::<Vec<_>>();
        let mut ports = bound.iter().map(|(_, _, port)| *port).collect::<Vec<_>>();

        ports.sort_unstable();
        assert_eq!(ports, (range.0..=range.1).collect::<Vec<_>>());
        assert_eq!(bind(&mut manager).unwrap_err().kind(), ErrorKind::Generic);

        // The only free port is the one released.
        let (socket, key, port) = bound.remove(2);

        drop(socket);
        manager.unbind(&key, port);
        assert_eq!(bind(&mut manager).unwrap().2, port);
        manager.unbind(&key, port);

        for (_socket, key, port) in bound {
            manager.unbind(&key, port);
        }

        assert!(manager.port_ranges.is_empty());
    }

    #[test]
    fn ports_used_by_others_are_skipped() {
        let ip = ScopedIp::from(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let range = free_range(ip, 30000, 2);
        let _other = PortManager::bind(Protocol::Udp, ip, range.0, SocketFlags::default()).unwrap();
        let mut manager = PortManager::default();
        let (_socket, _, port) = manager
            .bind_in_range(Protocol::Udp, ip, range, SocketFlags::default(), &[])
            .unwrap();

        assert_eq!(port, range.1);
    }

    #[test]
    fn ports_in_use_are_not_bound_again() {
        let ip = ScopedIp::from(IpAddr::V4(Ipv4Addr::LOCALHOST));

        for protocol in [Protocol::Udp, Protocol::Tcp] {
            let socket = PortManager::bind(protocol, ip, 0, SocketFlags::default()).unwrap();
            let port = socket.local_addr().unwrap().as_socket().unwrap().port();

            assert!(PortManager::bind(protocol, ip, port, SocketFlags::default()).is_err());
        }

        let flags = SocketFlags {
            udp_reuse_port: true,
            ..Default::default()
        };
        let socket = PortManager::bind(Protocol::Udp, ip, 0, flags).unwrap();
        let port = socket.local_addr().unwrap().as_socket().unwrap().port();

        PortManager::bind(Protocol::Udp, ip, port, flags).unwrap();
    }

    #[test]
    fn ports_in_use_are_not_bound_in_other_address() {
        let any = ScopedIp::from(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let localhost = ScopedIp::from(IpAddr::V4(Ipv4Addr::LOCALHOST));

        for protocol in [Protocol::Udp, Protocol::Tcp] {
            // BSD systems allow it if `SO_REUSEADDR` is set.
            if protocol == Protocol::Tcp && cfg!(target_vendor = "apple") {
                continue;
            }

            for (first, second) in [(any, localhost), (localhost, any)] {
                let socket = PortManager::bind(protocol, first, 0, SocketFlags::default()).unwrap();
                let port = socket.local_addr().unwrap().as_socket().unwrap().port();

                assert!(
                    PortManager::bind(protocol, second, port, SocketFlags::default()).is_err(),
                    "{protocol} {first} {second}"
                );
            }
        }
    }

    #[test]
    fn tcp_ports_can_be_bound_again_after_closing_their_connections() {
        let ip = ScopedIp::from(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let server = PortManager::bind(Protocol::Tcp, ip, 0, SocketFlags::default()).unwrap();
        let address = server.local_addr().unwrap().as_socket().unwrap();

        server.set_nonblocking(false).unwrap();

        let peer = std::net::TcpStream::connect(address).unwrap();
        let (connection, _) = server.accept().unwrap();

        // The first one to be closed is the one that remains in TIME_WAIT state.
        drop(connection);
        drop(server);
        drop(peer);

        PortManager::bind(Protocol::Tcp, ip, address.port(), SocketFlags::default()).unwrap();
    }

    #[test]
    fn ipv6_sockets_handle_ipv4_unless_told_otherwise() {
        // Not every host has IPv6.
        if std::net::UdpSocket::bind("[::]:0").is_err() {
            return;
        }

        let ip = parse_ip("::").unwrap();

        for protocol in [Protocol::Udp, Protocol::Tcp] {
            for ipv6_only in [false, true] {
                let flags = SocketFlags {
                    ipv6_only,
                    ..Default::default()
                };
                let socket = PortManager::bind(protocol, ip, 0, flags).unwrap();

                assert_eq!(socket.only_v6().unwrap(), ipv6_only);
            }
        }
    }

    #[test]
    fn failures_leave_nothing_behind() {
        let mut manager = PortManager::default();
        let localhost = ScopedIp::from(IpAddr::V4(Ipv4Addr::LOCALHOST));

        for (ip, range, kind) in [
            // Not an address of this host (TEST-NET-1).
            (
                IpAddr::from([192, 0, 2, 1]).into(),
                (1000, 2000),
                ErrorKind::Generic,
            ),
            (localhost, (0, 2000), ErrorKind::Type),
            (localhost, (2000, 1000), ErrorKind::Type),
        ] {
            for protocol in [Protocol::Udp, Protocol::Tcp] {
                let error = manager
                    .bind_in_range(protocol, ip, range, SocketFlags::default(), &[])
                    .unwrap_err();

                assert_eq!(error.kind(), kind);
            }
        }

        assert!(manager.port_ranges.is_empty());
    }

    #[test]
    fn shared_ports_of_different_requests() {
        let ip = ScopedIp::from(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let any = ScopedIp::from(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let (port, next) = free_range(ip, 50000, 2);
        let flags = SocketFlags {
            udp_reuse_port: true,
            ..SocketFlags::default()
        };
        let mut manager = PortManager::default();
        let (_first, first) = PortManager::bind_shared(ip, next, 1, flags).unwrap();

        // The same one was requested.
        let (_same, same) = PortManager::bind_shared(ip, next, 1, flags).unwrap();

        // This one requested the next one, or any.
        for ip in [ip, any] {
            PortManager::bind_shared(ip, next, 0, flags).unwrap_err();
        }

        let (_socket, key, chosen) = manager
            .bind_in_range(Protocol::Udp, ip, (port, next), flags, &[])
            .unwrap();

        assert_eq!(chosen, port);
        manager
            .bind_in_range(Protocol::Udp, ip, (port, next), flags, &[])
            .unwrap_err();
        // And the other way around.
        PortManager::bind_shared(ip, port, 1, flags).unwrap_err();
        // It was explicitly requested.
        let (_explicit, explicit) = PortManager::bind_shared(ip, port, 0, flags).unwrap();

        PortManager::unbind_shared(first);
        PortManager::bind_shared(ip, next, 0, flags).unwrap_err();
        PortManager::unbind_shared(same);

        let (_other, other) = PortManager::bind_shared(ip, next, 0, flags).unwrap();

        PortManager::unbind_shared(other);
        PortManager::unbind_shared(explicit);
        manager.unbind(&key, port);
        assert!(manager.port_ranges.is_empty());
        // NOTE: There may be others of other tests.
        assert!(!lock(&SHARED_PORTS)
            .iter()
            .any(|other| [port, next].contains(&other.port)));
    }

    #[test]
    fn overlapping_ips() {
        let shared_port = |ip: &str, ipv6_only, port| SharedPort {
            ip: parse_ip(ip).unwrap(),
            ipv6_only,
            port,
            offset: 0,
            is_from_range: false,
        };

        for (a, b, expected) in [
            (("127.0.0.1", false), ("127.0.0.1", false), true),
            (("127.0.0.1", false), ("127.0.0.2", false), false),
            (("0.0.0.0", false), ("127.0.0.1", false), true),
            (("::", false), ("::1", false), true),
            (("::", true), ("::1", false), true),
            (("0.0.0.0", false), ("::1", false), false),
            (("::", false), ("0.0.0.0", false), true),
            (("::", false), ("127.0.0.1", false), true),
            (("::", true), ("0.0.0.0", false), false),
        ] {
            let (a, b) = (shared_port(a.0, a.1, 5), shared_port(b.0, b.1, 5));

            assert_eq!(a.overlaps(&b), expected, "{a:?} {b:?}");
            assert_eq!(b.overlaps(&a), expected, "{a:?} {b:?}");
            assert!(!a.overlaps(&SharedPort { port: 6, ..b }));
        }
    }

    #[test]
    fn udp_reuse_port_allows_binding_twice() {
        let ip = ScopedIp::from(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (port, _) = free_range(ip, 40000, 1);
        let flags = SocketFlags {
            udp_reuse_port: true,
            ..SocketFlags::default()
        };
        let _first = PortManager::bind(Protocol::Udp, ip, port, flags).unwrap();

        PortManager::bind(Protocol::Udp, ip, port, SocketFlags::default()).unwrap_err();
        PortManager::bind(Protocol::Udp, ip, port, flags).unwrap();
    }

    #[test]
    fn port_ranges_are_told_apart() {
        let key = |protocol, ip: &str, min_port, max_port| PortRangeKey {
            protocol,
            ip: parse_ip(ip).unwrap(),
            min_port,
            max_port,
        };
        let keys = [
            key(Protocol::Udp, "192.168.1.0", 40000, 40099),
            key(Protocol::Udp, "192.168.1.1", 40000, 40099),
            key(Protocol::Udp, "192.168.1.2", 40000, 40099),
            key(Protocol::Udp, "192.168.1.3", 40000, 40099),
            key(Protocol::Tcp, "192.168.1.3", 40000, 40099),
            key(Protocol::Udp, "192.168.1.3", 40000, 40100),
            key(Protocol::Udp, "192.168.1.3", 40001, 40099),
            key(Protocol::Udp, "::1", 40000, 40099),
            key(Protocol::Udp, "::1:0:0", 40000, 40099),
            key(Protocol::Udp, "0.0.0.0", 40000, 40099),
            key(Protocol::Udp, "::", 40000, 40099),
        ];
        let ranges: HashMap<_, _> = keys.iter().chain(&keys).map(|key| (*key, ())).collect();

        assert_eq!(ranges.len(), keys.len());
    }
}
