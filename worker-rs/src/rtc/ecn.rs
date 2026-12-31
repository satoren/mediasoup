//! Explicit Congestion Notification (RFC 3168 and, for L4S, RFC 9331).

/// ECN codepoint of the IP header of a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub(crate) enum Ecn {
    /// Not ECN capable, so congested routers drop it.
    #[default]
    NotEct = 0b00,
    /// ECN capable, along with the wish of being treated as L4S traffic.
    Ect1 = 0b01,
    /// ECN capable.
    Ect0 = 0b10,
    /// It went through a congested router.
    Ce = 0b11,
}

impl Ecn {
    /// The codepoint is taken from the lowest 2 bits, as in the TOS field of IPv4 and in the traffic
    /// class of IPv6.
    pub(crate) fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            0b00 => Self::NotEct,
            0b01 => Self::Ect1,
            0b10 => Self::Ect0,
            _ => Self::Ce,
        }
    }

    pub(crate) fn to_bits(self) -> u8 {
        self as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits() {
        for ecn in [Ecn::NotEct, Ecn::Ect1, Ecn::Ect0, Ecn::Ce] {
            assert_eq!(Ecn::from_bits(ecn.to_bits()), ecn);
            // The DSCP is ignored.
            assert_eq!(Ecn::from_bits(ecn.to_bits() | 0xB8), ecn);
        }
    }
}
