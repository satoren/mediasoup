use crate::fbs::rtc::ice as fbs;
use crate::rtc::ice::{IceCandidateTcpType, IceCandidateType};
use crate::rtc::port_manager::Protocol;
use crate::rtc::transport_tuple::protocol_to_fbs;

/// Local candidate of type 'host'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IceCandidate {
    protocol: Protocol,
    /// Announced address, or local IP if there is none.
    address: String,
    port: u16,
    priority: u32,
}

impl IceCandidate {
    pub(crate) fn new(protocol: Protocol, address: String, port: u16, priority: u32) -> Self {
        Self {
            protocol,
            address,
            port,
            priority,
        }
    }

    pub(crate) fn to_fbs(&self) -> fbs::IceCandidate {
        let (foundation, tcp_type) = match self.protocol {
            Protocol::Udp => ("udpcandidate", None),
            Protocol::Tcp => ("tcpcandidate", Some(IceCandidateTcpType::Passive)),
        };

        fbs::IceCandidate {
            foundation: foundation.to_owned(),
            priority: self.priority,
            address: self.address.clone(),
            protocol: protocol_to_fbs(self.protocol),
            port: self.port,
            type_: IceCandidateType::Host,
            tcp_type,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fbs() {
        let udp = IceCandidate::new(Protocol::Udp, "1.2.3.4".into(), 1234, 5678).to_fbs();
        let tcp = IceCandidate::new(Protocol::Tcp, "foo.bar".into(), 1234, 5678).to_fbs();

        assert_eq!((udp.port, udp.priority), (1234, 5678));
        assert_eq!((&*udp.foundation, udp.tcp_type), ("udpcandidate", None));
        assert_eq!(tcp.address, "foo.bar");
        assert_eq!(
            (&*tcp.foundation, tcp.tcp_type),
            ("tcpcandidate", Some(IceCandidateTcpType::Passive))
        );
    }
}
