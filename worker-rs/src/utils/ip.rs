//! IP utilities.

use crate::error::{ms_new_type_error, Result};
use std::fmt;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, ToSocketAddrs};

const MS_CLASS: &str = "Utils::IP";

/// IP along with the zone in which it is valid, needed by the link-local IPv6 ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ScopedIp {
    pub(crate) ip: IpAddr,
    /// Index of the network interface, or 0 if there is no zone.
    scope_id: u32,
}

impl ScopedIp {
    pub(crate) fn with_port(self, port: u16) -> SocketAddr {
        match self.ip {
            IpAddr::V4(_) => SocketAddr::new(self.ip, port),
            IpAddr::V6(ip) => SocketAddrV6::new(ip, port, 0, self.scope_id).into(),
        }
    }
}

impl From<IpAddr> for ScopedIp {
    fn from(ip: IpAddr) -> Self {
        Self { ip, scope_id: 0 }
    }
}

impl fmt::Display for ScopedIp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.ip.fmt(f)?;

        if self.scope_id != 0 {
            write!(f, "%{}", self.scope_id)?;
        }

        Ok(())
    }
}

/// Parses an IP. If it is an IPv6 it may have a zone (as in `fe80::1%eth0`), which is discarded unless
/// the IP is a link-local one, since only those need it.
pub(crate) fn parse_ip(ip: &str) -> Result<ScopedIp> {
    const FUNC: &str = "NormalizeIp";

    let invalid = |_| ms_new_type_error!(FUNC, "invalid IP '{ip}'");
    let Some((address, zone)) = ip.split_once('%') else {
        return ip.parse::<IpAddr>().map(ScopedIp::from).map_err(invalid);
    };
    let address: Ipv6Addr = address.parse().map_err(invalid)?;
    let scope_id = if address.is_unicast_link_local() {
        resolve_zone(address, zone)
            .ok_or_else(|| ms_new_type_error!(FUNC, "unknown zone in IP '{ip}'"))?
    } else {
        0
    };

    Ok(ScopedIp {
        ip: address.into(),
        scope_id,
    })
}

/// NOTE: The standard library cannot parse zones by itself but the resolver of the operating system
/// does, without querying any server because the address is numeric.
fn resolve_zone(address: Ipv6Addr, zone: &str) -> Option<u32> {
    (format!("{address}%{zone}").as_str(), 0)
        .to_socket_addrs()
        .ok()?
        .find_map(|address| match address {
            SocketAddr::V6(address) => Some(address.scope_id()).filter(|scope_id| *scope_id != 0),
            SocketAddr::V4(_) => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    #[test]
    fn valid_ips_are_normalized() {
        for (ip, normalized) in [
            ("1.2.3.4", "1.2.3.4"),
            ("aa::0:0011", "aa::11"),
            ("0:0:0:0:0:0:0:1", "::1"),
            ("AA::8", "aa::8"),
            ("::", "::"),
            ("::FFFF:192.168.1.10", "::ffff:192.168.1.10"),
            // Only link-local ones need the zone.
            ("aa::0001%eth0", "aa::1"),
            ("fe80::0001", "fe80::1"),
            ("fe80::0001%1", "fe80::1%1"),
            ("255.255.255.255", "255.255.255.255"),
            ("a:b:c:D::0", "a:b:c:d::"),
            (
                "0000:0000:0000:0000:0000:ffff:192.168.100.228",
                "::ffff:192.168.100.228",
            ),
        ] {
            assert_eq!(parse_ip(ip).unwrap().to_string(), normalized);
        }
    }

    #[test]
    fn zones() {
        assert_eq!(
            parse_ip("fe80::1%1").unwrap().with_port(80),
            SocketAddrV6::new("fe80::1".parse().unwrap(), 80, 0, 1).into()
        );
        assert_eq!(
            parse_ip("1.2.3.4").unwrap().with_port(80),
            "1.2.3.4:80".parse().unwrap()
        );

        // The loopback interface is always the first one.
        #[cfg(target_os = "linux")]
        assert_eq!(
            parse_ip("fe80::1%lo").unwrap(),
            parse_ip("fe80::1%1").unwrap()
        );
    }

    #[test]
    fn invalid_ips_are_type_errors() {
        for ip in [
            "",
            "::ffff:1.2.3.400",
            "1::2::3",
            "01.2.3.4",
            "1.2.3.4%eth0",
            "chicken",
            "::0:",
            "3::3:1:",
            "1.2.3.256",
            "1.2.3.1111",
            "1.2.3.01",
            "001.2.3.4",
            "0255.255.255.255",
            "0.0.0.",
            "1::abcde",
            "1:::",
            "1.2.3.4 ",
            " ::1",
            "::1 ",
            "0000:0000:0000:0000:0000:ffff:192.168.100.228.4567",
            "fe80::1%",
            "fe80::1%nonexistent0",
        ] {
            assert_eq!(parse_ip(ip).unwrap_err().kind(), ErrorKind::Type, "{ip}");
        }
    }
}
