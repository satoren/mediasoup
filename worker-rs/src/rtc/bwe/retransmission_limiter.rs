//! Limits the bitrate of the retransmissions to what everything else leaves.
//!
//! If the link is full the packets to retransmit are lost as well, so they are requested again and
//! again. Without a limit they fill the link by themselves, no matter how much the media is reduced.

/// Bitrate that is always given to the retransmissions, relative to the available one. Otherwise the
/// losses of media that fills the available bitrate would never be repaired.
const GUARANTEED_FACTOR: f64 = 0.1;
/// How much of what was not used can be used later.
const MAX_BURST_US: i64 = 250_000;
/// How long it takes at most to compensate what exceeds the available bitrate, such as key frames.
const MAX_DEBT_US: i64 = 500_000;

#[derive(Debug, Default)]
pub(crate) struct RetransmissionLimiter {
    /// Bits that nothing else uses. Negative if there is a debt, as below.
    spare: i64,
    /// Bits that can be sent even if there are no spare ones.
    guaranteed: i64,
    /// What each packet takes in the network besides its length.
    packet_overhead: usize,
    last_refill_us: Option<i64>,
}

impl RetransmissionLimiter {
    /// To be called before the methods below.
    pub(crate) fn refill(&mut self, available_bitrate: i64, packet_overhead: usize, now_us: i64) {
        // It starts with full budgets.
        let elapsed_us = self
            .last_refill_us
            .map_or(MAX_BURST_US, |last_us| (now_us - last_us).max(0));
        let guaranteed_bitrate = (available_bitrate as f64 * GUARANTEED_FACTOR) as i64;

        self.packet_overhead = packet_overhead;
        self.last_refill_us = Some(now_us);
        self.spare = self
            .spare
            .saturating_add(bits(available_bitrate, elapsed_us))
            .clamp(
                -bits(available_bitrate, MAX_DEBT_US),
                bits(available_bitrate, MAX_BURST_US),
            );
        // NOTE: Its debt is not limited, since in a slow link it takes long to compensate a single
        // packet. It is never higher than that.
        self.guaranteed = self
            .guaranteed
            .saturating_add(bits(guaranteed_bitrate, elapsed_us))
            .min(bits(guaranteed_bitrate, MAX_BURST_US));
    }

    /// Something other than the packets of [`Self::try_retransmit()`] was sent.
    pub(crate) fn packet_sent(&mut self, len: usize) {
        self.spare -= self.packet_bits(len);
    }

    /// Whether a packet can be retransmitted. If so it is taken as sent.
    pub(crate) fn try_retransmit(&mut self, len: usize) -> bool {
        let bits = self.packet_bits(len);

        if self.spare <= 0 {
            if self.guaranteed <= 0 {
                return false;
            }

            self.guaranteed -= bits;
        }

        self.spare -= bits;

        true
    }

    fn packet_bits(&self, len: usize) -> i64 {
        (len + self.packet_overhead) as i64 * 8
    }

    #[cfg(test)]
    pub(crate) fn spare_bits(&self) -> i64 {
        self.spare
    }
}

fn bits(bitrate: i64, duration_us: i64) -> i64 {
    (bitrate as f64 * duration_us as f64 / 1e6) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const START_US: i64 = 123_456_000;
    const AVAILABLE_BITRATE: i64 = 1_000_000;
    /// Along with the overhead they are 1250 bytes.
    const LEN: usize = 1200;
    const OVERHEAD: usize = 50;

    /// Bitrate of the retransmissions if there is always something to retransmit, once the initial
    /// budgets are over.
    fn retransmission_bitrate(available_bitrate: i64, media_bitrate: i64) -> i64 {
        const DURATION_MS: i64 = 60_000;

        let mut limiter = RetransmissionLimiter::default();
        let mut media_bits = 0;
        let mut retransmitted_bits = 0;

        for ms in 0..2 * DURATION_MS {
            limiter.refill(available_bitrate, OVERHEAD, START_US + ms * 1000);
            media_bits += media_bitrate / 1000;

            while media_bits > 0 {
                limiter.packet_sent(LEN);
                media_bits -= (LEN + OVERHEAD) as i64 * 8;
            }

            while limiter.try_retransmit(LEN) {
                if ms >= DURATION_MS {
                    retransmitted_bits += (LEN + OVERHEAD) as i64 * 8;
                }
            }
        }

        retransmitted_bits * 1000 / DURATION_MS
    }

    #[test]
    fn retransmissions_take_what_the_media_leaves() {
        for (media_bitrate, expected) in [
            (0, 1_000_000),
            (600_000, 400_000),
            // Just what is guaranteed.
            (1_000_000, 100_000),
            (3_000_000, 100_000),
        ] {
            let bitrate = retransmission_bitrate(AVAILABLE_BITRATE, media_bitrate);

            assert!(
                (bitrate - expected).abs() <= 20_000,
                "{media_bitrate}: {bitrate}"
            );
        }
    }

    /// Even if a single packet takes longer than the time that debts last.
    #[test]
    fn guaranteed_bitrate_in_slow_links() {
        for available_bitrate in [30_000, 60_000, 100_000, 200_000] {
            let bitrate = retransmission_bitrate(available_bitrate, available_bitrate);

            assert!(
                (bitrate - available_bitrate / 10).abs() <= 500,
                "{available_bitrate}: {bitrate}"
            );
        }
    }

    #[test]
    fn budgets_are_limited() {
        let num_retransmissions = |limiter: &mut RetransmissionLimiter| {
            (0..1000)
                .take_while(|_| limiter.try_retransmit(LEN))
                .count()
        };
        let mut limiter = RetransmissionLimiter::default();

        // 250 ms at 1 Mbps, plus the 10% that is guaranteed.
        limiter.refill(AVAILABLE_BITRATE, OVERHEAD, START_US);
        assert_eq!(num_retransmissions(&mut limiter), 28);
        // No matter for how long nothing is sent.
        limiter.refill(AVAILABLE_BITRATE, OVERHEAD, START_US + 3_600_000_000);
        assert_eq!(num_retransmissions(&mut limiter), 28);

        // Neither is the debt of the media.
        let now_us = START_US + 7_200_000_000;

        limiter.refill(AVAILABLE_BITRATE, OVERHEAD, now_us);
        limiter.packet_sent(10_000_000);
        limiter.refill(AVAILABLE_BITRATE, OVERHEAD, now_us);
        limiter.refill(AVAILABLE_BITRATE, OVERHEAD, now_us + 750_000);
        assert_eq!(num_retransmissions(&mut limiter), 28);
    }
}
