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
