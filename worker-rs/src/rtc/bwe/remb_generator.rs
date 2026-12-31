//! Generation of REMB, so that the remote sender knows how much it may send.

use crate::logger::ms_warn_tag;
use crate::rtc::rtcp::Remb;

const MS_CLASS: &str = "RTC::BWE::RembGenerator";

/// Minimum interval if the estimate does not decrease.
const REMB_SEND_INTERVAL_US: i64 = 200_000;
/// How much the estimate must decrease to be sent right away.
const SEND_THRESHOLD_PERCENT: i64 = 103;
/// How often the limit is sent if nothing else is.
const LIMITATION_REMB_INTERVAL_US: i64 = 1_500_000;
/// How many times the removal of the limit is sent, since they may be lost.
const UNLIMITED_REMB_NUM_PACKETS: u8 = 4;

/// It notifies the estimate of the incoming link and the limit set by the application. All methods
/// return a packet to be sent, if any.
#[derive(Debug, Default)]
pub(crate) struct RembGenerator {
    rtcp_sender_ssrc: u32,
    /// Time and bitrate of the last REMB with an estimate.
    last_remb: Option<(i64, i64)>,
    max_incoming_bitrate: Option<i64>,
    last_limitation_remb_us: Option<i64>,
    unlimited_remb_counter: u8,
}

impl RembGenerator {
    pub(crate) fn new(rtcp_sender_ssrc: u32) -> Self {
        Self {
            rtcp_sender_ssrc,
            ..Default::default()
        }
    }

    /// There is a new estimate, which applies to the given streams.
    pub(crate) fn on_receive_bitrate_changed(
        &mut self,
        ssrcs: Vec<u32>,
        bitrate: i64,
        now_us: i64,
    ) -> Option<Remb> {
        if self.last_remb.is_some_and(|(last_us, last_bitrate)| {
            bitrate.saturating_mul(SEND_THRESHOLD_PERCENT) / 100 > last_bitrate
                && now_us - last_us < REMB_SEND_INTERVAL_US
        }) {
            return None;
        }

        self.last_remb = Some((now_us, bitrate));

        Some(
            self.remb(
                self.max_incoming_bitrate
                    .map_or(bitrate, |max_bitrate| bitrate.min(max_bitrate)),
                ssrcs,
            ),
        )
    }

    /// Limits the bitrate to be notified. `None` to remove the limit. 0 is ignored since it means the
    /// opposite in REMB.
    pub(crate) fn set_max_incoming_bitrate(
        &mut self,
        bitrate: Option<i64>,
        now_us: i64,
    ) -> Option<Remb> {
        let Some(max_bitrate) = bitrate else {
            return if self.max_incoming_bitrate.take().is_some() {
                self.unlimited_remb_counter = UNLIMITED_REMB_NUM_PACKETS;
                self.may_send_limitation_remb(now_us)
            } else {
                None
            };
        };

        if max_bitrate <= 0 {
            ms_warn_tag!(
                Bwe,
                "SetMaxIncomingBitrate",
                "ignoring invalid max incoming bitrate [bitrate:{max_bitrate}]"
            );

            return None;
        }

        self.max_incoming_bitrate = Some(max_bitrate);
        self.unlimited_remb_counter = 0;
        self.last_limitation_remb_us = Some(now_us);

        // The last REMB already satisfies it.
        if self.last_remb.is_some_and(|(last_us, last_bitrate)| {
            now_us - last_us < REMB_SEND_INTERVAL_US && (1..=max_bitrate).contains(&last_bitrate)
        }) {
            return None;
        }

        Some(self.remb(max_bitrate, Vec::new()))
    }

    /// Notifies the limit again, or that it was removed, if it is time to do it.
    pub(crate) fn may_send_limitation_remb(&mut self, now_us: i64) -> Option<Remb> {
        let elapsed = |last_us: Option<i64>| {
            last_us.is_none_or(|last_us| now_us - last_us > LIMITATION_REMB_INTERVAL_US)
        };

        // Those with an estimate already satisfy the limit.
        if self.unlimited_remb_counter == 0
            && (self.max_incoming_bitrate.is_none()
                || !elapsed(self.last_remb.map(|(last_us, _)| last_us)))
        {
            return None;
        }

        // The first notification of the removal does not wait.
        if self.unlimited_remb_counter != UNLIMITED_REMB_NUM_PACKETS
            && !elapsed(self.last_limitation_remb_us)
        {
            return None;
        }

        self.last_limitation_remb_us = Some(now_us);
        self.unlimited_remb_counter = self.unlimited_remb_counter.saturating_sub(1);

        Some(self.remb(self.max_incoming_bitrate.unwrap_or(0), Vec::new()))
    }

    fn remb(&self, bitrate: i64, ssrcs: Vec<u32>) -> Remb {
        Remb {
            sender_ssrc: self.rtcp_sender_ssrc,
            media_ssrc: 0,
            bitrate,
            ssrcs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    enum Action {
        /// New estimate.
        Estimate(i64),
        /// New limit.
        Limit(Option<i64>),
        /// A packet was received.
        Packet,
    }

    use Action::{Estimate, Limit, Packet};

    #[test]
    fn rembs() {
        const SSRCS: [u32; 3] = [1, 2, 3];

        // Time (ms), action and bitrate of the resulting REMB.
        for (idx, steps) in [
            // An estimate that barely decreases waits.
            &[
                (0, Estimate(12_346), Some(12_346)),
                (100, Estimate(12_345), None),
                (201, Estimate(12_345), Some(12_345)),
                (202, Estimate(1234), Some(1234)),
                // And so does one that increases.
                (302, Estimate(2345), None),
                (403, Estimate(2345), Some(2345)),
            ][..],
            // Invalid limits are ignored.
            &[
                (0, Limit(Some(1000)), Some(1000)),
                (1000, Limit(Some(0)), None),
                (2000, Limit(Some(-1)), None),
                (3000, Estimate(5000), Some(1000)),
            ],
            // The limit does not need to be notified.
            &[
                (0, Estimate(1234), Some(1234)),
                (1, Limit(Some(4567)), None),
                (2, Packet, None),
                (201, Estimate(5678), Some(4567)),
            ],
            // The limit is only repeated if there are no estimates.
            &[
                (0, Limit(Some(1000)), Some(1000)),
                (1400, Estimate(5000), Some(1000)),
                (1501, Packet, None),
                (2902, Packet, Some(1000)),
                (4402, Packet, None),
                (4403, Packet, Some(1000)),
            ],
            // Its removal is notified 4 times.
            &[
                (0, Limit(None), None),
                (0, Limit(Some(1000)), Some(1000)),
                (1, Limit(None), Some(0)),
                (2, Packet, None),
                (1502, Packet, Some(0)),
                (1503, Packet, None),
                (3003, Packet, Some(0)),
                (4504, Packet, Some(0)),
                (6005, Packet, None),
            ],
            // Unless there is another one.
            &[
                (0, Limit(Some(1000)), Some(1000)),
                (1, Limit(None), Some(0)),
                (2, Limit(Some(2000)), Some(2000)),
                (2000, Packet, Some(2000)),
            ],
        ]
        .into_iter()
        .enumerate()
        {
            let mut generator = RembGenerator::new(1234);

            for (now_ms, action, bitrate) in steps {
                let now_us = 1_000_000 + now_ms * 1000;
                let (remb, ssrcs) = match action {
                    Estimate(bitrate) => (
                        generator.on_receive_bitrate_changed(SSRCS.to_vec(), *bitrate, now_us),
                        &SSRCS[..],
                    ),
                    Limit(bitrate) => (
                        generator.set_max_incoming_bitrate(*bitrate, now_us),
                        &[][..],
                    ),
                    Packet => (generator.may_send_limitation_remb(now_us), &[][..]),
                };

                assert_eq!(
                    remb,
                    bitrate.map(|bitrate| Remb {
                        sender_ssrc: 1234,
                        media_ssrc: 0,
                        bitrate,
                        ssrcs: ssrcs.to_vec()
                    }),
                    "{idx} {now_ms}"
                );
            }
        }
    }
}
