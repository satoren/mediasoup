//! Limits the bitrate of the retransmissions to what the media leaves.
//!
//! If the link is full the packets to retransmit are lost as well, so they are requested again and
//! again. Without a limit they fill the link by themselves, no matter how much the media is reduced.

/// Bitrate that is always given to the retransmissions, relative to the available one. Otherwise the
/// losses of media that fills the available bitrate would never be repaired.
const GUARANTEED_FACTOR: f64 = 0.1;
/// How much of what was not used can be used later.
const MAX_BURST_US: i64 = 250_000;
/// How long it takes at most to compensate media that exceeds the available bitrate.
const MAX_DEBT_US: i64 = 500_000;

/// Bits that can be sent.
#[derive(Debug, Default)]
struct Budget {
    bits: i64,
}

impl Budget {
    fn refill(&mut self, bitrate: i64, elapsed_us: i64) {
        self.bits = (self.bits + bits(bitrate, elapsed_us))
            .clamp(-bits(bitrate, MAX_DEBT_US), bits(bitrate, MAX_BURST_US));
    }
}

#[derive(Debug, Default)]
pub(crate) struct RetransmissionLimiter {
    available_bitrate: i64,
    /// What the media does not use.
    spare: Budget,
    guaranteed: Budget,
    last_refill_us: Option<i64>,
}

impl RetransmissionLimiter {
    /// To be called before the methods below.
    pub(crate) fn refill(&mut self, available_bitrate: i64, now_us: i64) {
        // It starts with full budgets.
        let elapsed_us = self.last_refill_us.map_or(MAX_BURST_US, |last_us| {
            (now_us - last_us).clamp(0, MAX_BURST_US + MAX_DEBT_US)
        });

        self.available_bitrate = available_bitrate;
        self.last_refill_us = Some(now_us);
        self.spare.refill(available_bitrate, elapsed_us);
        self.guaranteed.refill(
            (available_bitrate as f64 * GUARANTEED_FACTOR) as i64,
            elapsed_us,
        );
    }

    /// `len` includes what the packet takes in the network, as below.
    pub(crate) fn media_sent(&mut self, len: usize) {
        self.spare.bits -= len as i64 * 8;
    }

    /// Whether a packet can be retransmitted. If so it is taken as sent.
    pub(crate) fn try_retransmit(&mut self, len: usize) -> bool {
        let bits = len as i64 * 8;

        if self.spare.bits <= 0 {
            if self.guaranteed.bits <= 0 {
                return false;
            }

            self.guaranteed.bits -= bits;
        }

        self.spare.bits -= bits;

        true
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
    const LEN: usize = 1250;

    /// Bitrate of the retransmissions if there is always something to retransmit, once the initial
    /// budgets are over.
    fn retransmission_bitrate(media_bitrate: i64) -> i64 {
        const DURATION_MS: i64 = 10_000;

        let mut limiter = RetransmissionLimiter::default();
        let mut media_bits = 0;
        let mut retransmitted_bits = 0;

        for ms in 0..2 * DURATION_MS {
            limiter.refill(AVAILABLE_BITRATE, START_US + ms * 1000);
            media_bits += media_bitrate / 1000;

            while media_bits > 0 {
                limiter.media_sent(LEN);
                media_bits -= LEN as i64 * 8;
            }

            while limiter.try_retransmit(LEN) {
                if ms >= DURATION_MS {
                    retransmitted_bits += LEN as i64 * 8;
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
            let bitrate = retransmission_bitrate(media_bitrate);

            assert!(
                (bitrate - expected).abs() <= 20_000,
                "{media_bitrate}: {bitrate}"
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
        limiter.refill(AVAILABLE_BITRATE, START_US);
        assert_eq!(num_retransmissions(&mut limiter), 28);
        // No matter for how long nothing is sent.
        limiter.refill(AVAILABLE_BITRATE, START_US + 3_600_000_000);
        assert_eq!(num_retransmissions(&mut limiter), 28);

        // Neither is the debt of the media.
        let now_us = START_US + 7_200_000_000;

        limiter.refill(AVAILABLE_BITRATE, now_us);
        limiter.media_sent(10_000_000);
        limiter.refill(AVAILABLE_BITRATE, now_us);
        limiter.refill(AVAILABLE_BITRATE, now_us + 750_000);
        assert_eq!(num_retransmissions(&mut limiter), 28);
    }
}
