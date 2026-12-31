//! IP utilities.

use crate::error::{ms_new_type_error, Result};
use std::net::{IpAddr, Ipv6Addr};

const MS_CLASS: &str = "Utils::IP";

/// Parses an IP. The zone of an IPv6 (as in `fe80::1%eth0`) is accepted and discarded, as the C++
/// worker does when normalizing it.
pub(crate) fn parse_ip(ip: &str) -> Result<IpAddr> {
    let parsed = match ip.split_once('%') {
        Some((ip, _zone)) => ip.parse::<Ipv6Addr>().map(IpAddr::V6),
        None => ip.parse(),
    };

    parsed.map_err(|_| ms_new_type_error!("NormalizeIp", "invalid IP '{ip}'"))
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
            ("fe80::0001%eth0", "fe80::1"),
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
        ] {
            assert_eq!(parse_ip(ip).unwrap_err().kind(), ErrorKind::Type, "{ip}");
        }
    }
}
