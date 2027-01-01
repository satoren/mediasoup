//! Packets, bytes and bitrate of RTP packets.

use crate::rtc::rate_calculator::RateCalculator;

pub(crate) const DEFAULT_WINDOW_US: i64 = 2_500_000;

#[derive(Debug, Clone)]
pub(crate) struct RtpRateCalculator {
    ignore_padding_only_packets: bool,
    rate: RateCalculator,
    packets: u64,
}

impl RtpRateCalculator {
    /// If `ignore_padding_only_packets` is set, the size of such packets is not taken into account.
    pub(crate) fn new(ignore_padding_only_packets: bool, window_us: i64) -> Self {
        Self {
            ignore_padding_only_packets,
            rate: RateCalculator::with_window(window_us),
            packets: 0,
        }
    }

    /// `packet_len` is the length of the RTP packet plus whatever must be counted with it, such as the
    /// SRTP authentication tag.
    pub(crate) fn update(&mut self, packet_len: usize, payload_len: usize, now_us: i64) {
        self.packets += 1;

        if !self.ignore_padding_only_packets || payload_len > 0 {
            self.rate.update(packet_len, now_us);
        }
    }

    /// See [`RateCalculator::rate()`].
    pub(crate) fn bitrate(&mut self, now_us: i64) -> Option<i64> {
        self.rate.rate(now_us)
    }

    /// See [`RateCalculator::rate_with_overhead()`].
    pub(crate) fn bitrate_with_overhead(&mut self, overhead: i64, now_us: i64) -> Option<i64> {
        self.rate.rate_with_overhead(overhead, now_us)
    }

    /// See [`RateCalculator::window_factor()`].
    pub(crate) fn window_factor(&self, now_us: i64) -> f64 {
        self.rate.window_factor(now_us)
    }

    /// See [`RateCalculator::rate_over_window()`].
    pub(crate) fn bitrate_over_window(&mut self, overhead: i64, now_us: i64) -> i64 {
        self.rate.rate_over_window(overhead, now_us)
    }

    #[cfg(test)]
    pub(crate) fn packets(&self) -> u64 {
        self.packets
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.rate.bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_only_packets() {
        for (ignore, bytes) in [(true, 100), (false, 150)] {
            let mut calculator = RtpRateCalculator::new(ignore, DEFAULT_WINDOW_US);

            calculator.update(100, 88, 1_000_000);
            calculator.update(50, 0, 1_000_000);
            assert_eq!((calculator.packets(), calculator.bytes()), (2, bytes));
        }
    }
}
