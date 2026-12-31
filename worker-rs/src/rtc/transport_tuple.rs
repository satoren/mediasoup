use crate::fbs::rtc as fbs;
use crate::net::SocketId;
use crate::rtc::consts;
use crate::rtc::port_manager::Protocol;
use crate::utils::crypto;
use mediasoup_types::{self as types, TransportProtocol, TupleStats};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;

/// Both endpoints of the UDP or TCP flow a packet was received from or must be sent to.
///
/// As in C++, tuples are the same if they go through the same socket to the same remote address.
#[derive(Debug, Clone)]
pub(crate) struct TransportTuple {
    protocol: Protocol,
    socket_id: SocketId,
    local_address: SocketAddr,
    local_announced_address: Option<Rc<str>>,
    remote_address: SocketAddr,
}

impl TransportTuple {
    pub(crate) fn new(
        protocol: Protocol,
        socket_id: SocketId,
        local_address: SocketAddr,
        local_announced_address: Option<Rc<str>>,
        remote_address: SocketAddr,
    ) -> Self {
        Self {
            protocol,
            socket_id,
            local_address,
            local_announced_address,
            remote_address,
        }
    }

    pub(crate) fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub(crate) fn socket_id(&self) -> SocketId {
        self.socket_id
    }

    pub(crate) fn remote_address(&self) -> SocketAddr {
        self.remote_address
    }

    /// Bytes that every packet sent through this tuple carries on top of its own length, counting
    /// the network and transport layers (without options) and the framing of packets over TCP.
    pub(crate) fn packet_overhead(&self) -> usize {
        let ip_overhead = match self.local_address {
            SocketAddr::V4(_) => consts::IPV4_HEADER_SIZE,
            SocketAddr::V6(_) => consts::IPV6_HEADER_SIZE,
        };
        let transport_overhead = match self.protocol {
            Protocol::Udp => consts::UDP_HEADER_SIZE,
            Protocol::Tcp => consts::TCP_HEADER_SIZE + consts::TCP_FRAMING_SIZE,
        };

        ip_overhead + transport_overhead
    }

    pub(crate) fn dump(&self) -> types::TransportTuple {
        types::TransportTuple::WithRemote {
            local_address: self.local_address_to_expose(),
            local_port: self.local_address.port(),
            remote_ip: self.remote_address.ip(),
            remote_port: self.remote_address.port(),
            protocol: self.protocol.into(),
        }
    }

    pub(crate) fn to_fbs(&self) -> fbs::TransportTuple {
        fbs::TransportTuple {
            local_address: self.local_address_to_expose(),
            local_port: self.local_address.port(),
            remote_ip: Some(self.remote_address.ip().to_string()),
            remote_port: Some(self.remote_address.port()),
            protocol: protocol_to_fbs(self.protocol),
        }
    }

    fn local_address_to_expose(&self) -> String {
        match &self.local_announced_address {
            Some(address) => address.to_string(),
            None => self.local_address.ip().to_string(),
        }
    }

    fn key(&self) -> (Protocol, SocketId, IpAddr, u16) {
        (
            self.protocol,
            self.socket_id,
            self.remote_address.ip(),
            self.remote_address.port(),
        )
    }
}

impl PartialEq for TransportTuple {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for TransportTuple {}

impl Hash for TransportTuple {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

/// A tuple in use by a Transport, which is exposed in its stats.
#[derive(Debug, Clone)]
pub(crate) struct StoredTuple {
    pub(crate) tuple: TransportTuple,
    stats_id: String,
}

impl StoredTuple {
    /// The prefix tells the usage of the tuple, such as `tuple-ice` or `tuple-rtcp`.
    pub(crate) fn new(tuple: TransportTuple, stats_id_prefix: &str) -> Self {
        Self {
            tuple,
            stats_id: format!("{stats_id_prefix}-{}", crypto::random_string(8)),
        }
    }

    pub(crate) fn stats_id(&self) -> &str {
        &self.stats_id
    }

    /// `rtcp` is whether this is the RTCP tuple of a Transport with RTCP not multiplexed, or `None`
    /// if the Transport has no such tuple.
    pub(crate) fn stats(
        &self,
        timestamp_ms: i64,
        transport_stats_id: &str,
        rtcp: Option<bool>,
    ) -> TupleStats {
        let tuple = &self.tuple;

        TupleStats {
            id: self.stats_id.clone(),
            timestamp: timestamp_ms,
            transport_id: transport_stats_id.to_owned(),
            local_address: tuple.local_address_to_expose(),
            local_port: tuple.local_address.port(),
            remote_ip: tuple.remote_address.ip(),
            remote_port: tuple.remote_address.port(),
            protocol: tuple.protocol.into(),
            rtcp,
        }
    }
}

impl From<Protocol> for TransportProtocol {
    fn from(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Udp => Self::Udp,
            Protocol::Tcp => Self::Tcp,
        }
    }
}

pub(crate) fn protocol_to_fbs(protocol: Protocol) -> fbs::transport_types::Protocol {
    match protocol {
        Protocol::Udp => fbs::transport_types::Protocol::Udp,
        Protocol::Tcp => fbs::transport_types::Protocol::Tcp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn tuple(
        socket_id: usize,
        local: &str,
        announced: Option<&str>,
        remote: &str,
    ) -> TransportTuple {
        TransportTuple::new(
            Protocol::Udp,
            SocketId(socket_id),
            local.parse().unwrap(),
            announced.map(Into::into),
            remote.parse().unwrap(),
        )
    }

    #[test]
    fn identity_is_given_by_socket_and_remote_address() {
        let local = "10.0.0.1:1000";
        let base = tuple(1, local, None, "1.2.3.4:5000");
        let mut tcp = base.clone();

        tcp.protocol = Protocol::Tcp;

        assert_eq!(base, tuple(1, local, Some("foo.bar"), "1.2.3.4:5000"));

        let mut set = HashSet::from([base]);

        for other in [
            tuple(2, local, None, "1.2.3.4:5000"),
            tuple(1, local, None, "1.2.3.4:5001"),
            tuple(1, local, None, "1.2.3.5:5000"),
            tuple(1, local, None, "[::1]:5000"),
            tcp,
        ] {
            assert!(set.insert(other.clone()), "{other:?}");
            assert!(!set.insert(other));
        }
    }

    #[test]
    fn fbs() {
        let dump = tuple(1, "10.0.0.1:1000", None, "1.2.3.4:5000").to_fbs();

        assert_eq!(dump.local_address, "10.0.0.1");
        assert_eq!(dump.local_port, 1000);
        assert_eq!(dump.remote_ip.as_deref(), Some("1.2.3.4"));
        assert_eq!(dump.remote_port, Some(5000));
        assert_eq!(dump.protocol, fbs::transport_types::Protocol::Udp);

        let stored = StoredTuple::new(
            tuple(1, "[::1]:1000", Some("foo.bar"), "[::2]:5000"),
            "tuple-rtp",
        );
        let stats = stored.stats(1234, "transport-1", Some(false));

        assert!(stored.stats_id().starts_with("tuple-rtp-"));
        assert_eq!(stored.stats_id().len(), 18);
        assert_eq!(stats.id, stored.stats_id());
        assert_eq!(stats.local_address, "foo.bar");
        assert_eq!(stats.remote_ip.to_string(), "::2");
        assert_eq!(stats.rtcp, Some(false));
    }

    #[test]
    fn packet_overhead() {
        let mut ipv4 = tuple(1, "10.0.0.1:1000", None, "1.2.3.4:5000");

        assert_eq!(ipv4.packet_overhead(), 28);
        assert_eq!(tuple(1, "[::1]:1", None, "[::2]:1").packet_overhead(), 48);

        ipv4.protocol = Protocol::Tcp;

        assert_eq!(ipv4.packet_overhead(), 42);
    }
}
