//! Conversions between microseconds and the time formats used in RTP and RTCP.

const NTP_FRACTIONAL_UNIT: f64 = (1u64 << 32) as f64;
const MIN_RTT_US: i64 = 1000;
const OUT_OF_RANGE_US: i64 = (1 << 31) * 1_000_000;
/// Microseconds between Jan 1, 1900 and Jan 1, 1970.
pub(crate) const UNIX_NTP_OFFSET_US: i64 = 2_208_988_800_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Ntp {
    pub(crate) seconds: u32,
    pub(crate) fractions: u32,
}

impl Ntp {
    pub(crate) fn from_time_us(time_us: i64) -> Self {
        Self {
            seconds: (time_us / 1_000_000) as u32,
            fractions: ((time_us % 1_000_000) as f64 / 1_000_000.0 * NTP_FRACTIONAL_UNIT) as u32,
        }
    }

    pub(crate) fn to_time_us(self) -> i64 {
        i64::from(self.seconds) * 1_000_000
            + (f64::from(self.fractions) * 1_000_000.0 / NTP_FRACTIONAL_UNIT).round() as i64
    }

    /// Middle 32 bits, in units of 1/65536 seconds.
    pub(crate) fn to_compact(self) -> u32 {
        (self.seconds << 16) | (self.fractions >> 16)
    }
}

/// Milliseconds, rounding halves upwards.
pub(crate) fn us_to_ms(time_us: i64) -> i64 {
    let quotient = time_us / 1000;

    match time_us % 1000 {
        500.. => quotient + 1,
        ..-500 => quotient - 1,
        _ => quotient,
    }
}

pub(crate) fn ntp_to_epoch_us(ntp_us: i64) -> i64 {
    ntp_us - UNIX_NTP_OFFSET_US
}

/// Converts the difference of two compact NTP timestamps, which may be negative.
pub(crate) fn compact_ntp_interval_to_us(interval: u32) -> i64 {
    let mut value = i64::from(interval);

    if interval > 0x8000_0000 {
        value -= 1 << 32;
    }

    (value * 1_000_000 + 32768) >> 16
}

/// Same as [`compact_ntp_interval_to_us()`] but never lower than 1 millisecond.
pub(crate) fn compact_ntp_rtt_to_us(rtt: u32) -> i64 {
    compact_ntp_interval_to_us(rtt).max(MIN_RTT_US)
}

/// Value of the abs-send-time RTP header extension: 6.18 fixed point seconds.
pub(crate) fn us_to_abs_send_time(time_us: i64) -> u32 {
    const WRAP_PERIOD_US: i64 = 64 * 1_000_000;

    let wrapped_us = time_us.rem_euclid(WRAP_PERIOD_US) as u64;

    (((wrapped_us << 18) + 500_000) / 1_000_000) as u32 & 0x00FF_FFFF
}

/// Signed 32.32 fixed point seconds. `None` if it does not fit.
pub(crate) fn us_to_q32x32(time_us: i64) -> Option<i64> {
    if time_us >= OUT_OF_RANGE_US || time_us <= -OUT_OF_RANGE_US {
        return None;
    }

    Some((time_us as f64 * (NTP_FRACTIONAL_UNIT / 1_000_000.0)).round() as i64)
}

pub(crate) fn q32x32_to_us(q32x32: i64) -> i64 {
    (q32x32 as f64 * (1_000_000.0 / NTP_FRACTIONAL_UNIT)).round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_are_rounded_to_ms() {
        for (us, ms) in [
            (0, 0),
            (1499, 1),
            (1500, 2),
            (3_990_000_000_750_000, 3_990_000_000_750),
            (-1499, -1),
            (-1500, -1),
            (-1501, -2),
            (-500, 0),
            (-501, -1),
            (i64::MAX, 9_223_372_036_854_776),
            (i64::MIN, -9_223_372_036_854_776),
        ] {
            assert_eq!(us_to_ms(us), ms, "{us}");
        }
    }

    #[test]
    fn ntp() {
        let ntp = Ntp::from_time_us(1_500_000);

        assert_eq!((ntp.seconds, ntp.fractions), (1, 1 << 31));
        assert_eq!(ntp.to_compact(), 0x18000);

        for time_us in [0, 1_000_500, 3_990_000_000_750_000] {
            assert_eq!(Ntp::from_time_us(time_us).to_time_us(), time_us);
        }

        let ntp = Ntp {
            seconds: 0x1234_5678,
            fractions: 0x9ABC_DEF0,
        };

        assert_eq!(ntp.to_compact(), 0x5678_9ABC);
    }

    fn ntp_of(seconds: u32, fractions: u32) -> Ntp {
        Ntp { seconds, fractions }
    }

    #[test]
    fn compact_ntp_intervals() {
        for (later, earlier) in [
            (ntp_of(0x12654, 0x64335), ntp_of(0x12345, 0x23456)),
            (ntp_of(0x20000, 0x64335), ntp_of(0x1ffff, 0x23456)),
            // As long as possible.
            (ntp_of(0x17fff, 0xffff5), ntp_of(0x10000, 0x00006)),
            // Negative.
            (ntp_of(0x1ffff, 0x64335), ntp_of(0x20000, 0x23456)),
        ] {
            let diff_us = later.to_time_us() - earlier.to_time_us();
            let compact = later.to_compact().wrapping_sub(earlier.to_compact());

            assert!((compact_ntp_interval_to_us(compact) - diff_us).abs() <= 1000);
            assert!((compact_ntp_rtt_to_us(compact) - diff_us.max(1000)).abs() <= 1000);
        }

        assert_eq!(compact_ntp_interval_to_us(0x8000_0000), 0x8000 * 1_000_000);
        assert_eq!(compact_ntp_rtt_to_us(u32::MAX), 1000);
    }

    #[test]
    fn abs_send_time() {
        const WRAP_PERIOD_US: i64 = 64_000_000;

        for (us, value) in [
            (0, 0),
            (2, 1),
            (1_000_000, 262_144),
            (1_500_000, 393_216),
            (WRAP_PERIOD_US, 0),
            (WRAP_PERIOD_US + 1_000_000, 262_144),
            (-WRAP_PERIOD_US, 0),
        ] {
            assert_eq!(us_to_abs_send_time(us), value, "{us}");
        }

        assert_eq!(
            us_to_abs_send_time(-1_000_000),
            us_to_abs_send_time(WRAP_PERIOD_US - 1_000_000)
        );
    }

    #[test]
    fn q32x32() {
        assert_eq!(us_to_q32x32(1_000_000), Some(1 << 32));
        assert_eq!(us_to_q32x32(-1_000_000), Some(-(1 << 32)));
        assert_eq!(us_to_q32x32(1000), Some(4_294_967));
        assert_eq!(us_to_q32x32(OUT_OF_RANGE_US), None);
        assert_eq!(us_to_q32x32(-OUT_OF_RANGE_US), None);
        assert!(us_to_q32x32(OUT_OF_RANGE_US - 1).is_some());
        assert!(us_to_q32x32(1 - OUT_OF_RANGE_US).is_some());

        for us in [0, 1, 1000, 1_000_000, 123_456_789] {
            assert_eq!(q32x32_to_us(us_to_q32x32(us).unwrap()), us);
            assert_eq!(q32x32_to_us(us_to_q32x32(-us).unwrap()), -us);
        }
    }
}
