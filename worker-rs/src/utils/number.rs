//! Comparison of numbers that wrap around, such as RTP sequence numbers.

/// Unsigned integer that wraps around.
///
/// The `_n` methods are for fields shorter than the type, being `BITS` their length. Bits beyond
/// them are ignored.
pub(crate) trait SeqNumber: Copy + Eq {
    fn is_higher_than(self, other: Self) -> bool;
    fn is_higher_than_n<const BITS: u32>(self, other: Self) -> bool;

    fn is_lower_than(self, other: Self) -> bool {
        other.is_higher_than(self)
    }

    fn is_lower_than_n<const BITS: u32>(self, other: Self) -> bool {
        other.is_higher_than_n::<BITS>(self)
    }

    #[cfg(test)]
    fn is_higher_or_equal_than(self, other: Self) -> bool {
        self == other || self.is_higher_than(other)
    }

    #[cfg(test)]
    fn is_lower_or_equal_than(self, other: Self) -> bool {
        self == other || self.is_lower_than(other)
    }
}

macro_rules! impl_seq_number {
    ($($type:ty),+) => {$(
        impl SeqNumber for $type {
            fn is_higher_than(self, other: Self) -> bool {
                self.is_higher_than_n::<{ <$type>::BITS }>(other)
            }

            fn is_higher_than_n<const BITS: u32>(self, other: Self) -> bool {
                let max = <$type>::MAX >> (<$type>::BITS - BITS);
                let (lhs, rhs) = (self & max, other & max);

                (lhs > rhs && lhs - rhs <= max / 2) || (rhs > lhs && rhs - lhs > max / 2)
            }
        }
    )+};
}

impl_seq_number!(u8, u16, u32, u64);

/// Steps needed to go from `a` up to `b` when counting modulo `max`. Both must be lower than it.
#[cfg(test)]
pub(crate) fn forward_diff(a: u64, b: u64, max: u64) -> u64 {
    debug_assert!(a < max && b < max);

    if a <= b {
        b - a
    } else {
        max - (a - b)
    }
}

/// Steps needed to go from `a` down to `b` when counting modulo `max`. Both must be lower than it.
#[cfg(test)]
pub(crate) fn reverse_diff(a: u64, b: u64, max: u64) -> u64 {
    forward_diff(b, a, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison() {
        assert!(!0u16.is_higher_than(0));
        assert!(1u16.is_higher_than(0));
        assert!(0u16.is_higher_than(65535));
        assert!(0u16.is_higher_than(65500));
        assert!(32767u16.is_higher_than(0));
        // Exactly half of the range.
        assert!(!32768u16.is_higher_than(0));
        assert!(0u16.is_higher_than(32768));
        assert!(!0u16.is_higher_than(1));
        assert!(65535u16.is_lower_than(0));
        assert!(5u16.is_higher_or_equal_than(5));
        assert!(5u16.is_lower_or_equal_than(5));
        assert!(0u32.is_higher_than(u32::MAX));
        assert!(0u8.is_higher_than(255));
        assert!(0u64.is_higher_than(u64::MAX));
    }

    #[test]
    fn comparison_of_short_fields() {
        // PictureID of VP8.
        assert!(0u16.is_higher_than_n::<15>(32767));
        assert!(32767u16.is_lower_than_n::<15>(0));
        // Bits beyond the length are ignored.
        assert!(!(1u16 | 0x8000).is_higher_than_n::<15>(1));
        assert!(0u8.is_higher_than_n::<3>(7));
    }

    #[test]
    fn differences() {
        assert_eq!(forward_diff(0, 122, 123), 122);
        assert_eq!(forward_diff(122, 122, 123), 0);
        assert_eq!(forward_diff(1, 0, 123), 122);
        assert_eq!(forward_diff(122, 0, 123), 1);
        assert_eq!(reverse_diff(0, 122, 123), 1);
        assert_eq!(reverse_diff(1, 0, 123), 1);
        assert_eq!(reverse_diff(0, 0, 123), 0);
        assert_eq!(reverse_diff(122, 0, 123), 122);
    }
}
