//! Finds the Producer to which a received RTP packet belongs.

use crate::error::{ms_new_error, Result};
use crate::fbs::rtc as fbs;
use crate::rtc::keys::ProducerKey;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::rtp::parameters::RtpParameters;
use std::collections::hash_map::Entry;
use std::collections::HashMap;

const MS_CLASS: &str = "RTC::RtpListener";

#[derive(Debug, Default)]
pub(crate) struct RtpListener {
    ssrcs: HashMap<u32, ProducerKey>,
    mids: HashMap<String, ProducerKey>,
    rids: HashMap<String, ProducerKey>,
}

impl RtpListener {
    /// Nothing changes if it fails.
    pub(crate) fn add_producer(
        &mut self,
        producer: ProducerKey,
        parameters: &RtpParameters,
    ) -> Result<()> {
        let result = self.try_add_producer(producer, parameters);

        if result.is_err() {
            self.remove_producer(producer);
        }

        result
    }

    fn try_add_producer(
        &mut self,
        producer: ProducerKey,
        parameters: &RtpParameters,
    ) -> Result<()> {
        const FUNC: &str = "AddProducer";

        for (name, ssrc) in declared_ssrcs(parameters) {
            match self.ssrcs.entry(ssrc) {
                Entry::Vacant(entry) => entry.insert(producer),
                Entry::Occupied(_) => {
                    return Err(ms_new_error!(
                        FUNC,
                        "{name} already exists in RTP listener [ssrc:{ssrc}]"
                    ));
                }
            };
        }

        let mid = &parameters.mid;

        if !mid.is_empty() {
            match self.mids.entry(mid.clone()) {
                Entry::Vacant(entry) => entry.insert(producer),
                Entry::Occupied(_) => {
                    return Err(ms_new_error!(
                        FUNC,
                        "MID already exists in RTP listener [mid:{mid}]"
                    ));
                }
            };
        }

        for encoding in &parameters.encodings {
            let rid = &encoding.rid;

            if rid.is_empty() {
                continue;
            }

            match self.rids.entry(rid.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(producer);
                }
                // It is fine if its packets can be told by their MID.
                Entry::Occupied(_) if !mid.is_empty() => {}
                Entry::Occupied(_) => {
                    return Err(ms_new_error!(
                        FUNC,
                        "RID already exists in RTP listener and no MID is given [rid:{rid}]"
                    ));
                }
            }
        }

        Ok(())
    }

    pub(crate) fn remove_producer(&mut self, producer: ProducerKey) {
        self.ssrcs.retain(|_, other| *other != producer);
        self.mids.retain(|_, other| *other != producer);
        self.rids.retain(|_, other| *other != producer);
    }

    /// Forgets a SSRC learnt from a packet. `parameters` are those of its Producer, since the ones
    /// declared in them must remain.
    pub(crate) fn remove_ssrc(&mut self, ssrc: u32, parameters: &RtpParameters) {
        if !declared_ssrcs(parameters).any(|(_, declared)| declared == ssrc) {
            self.ssrcs.remove(&ssrc);
        }
    }

    /// If the packet is found by its MID or RID then its SSRC is learnt.
    pub(crate) fn producer_for_packet(&mut self, packet: &Packet) -> Option<ProducerKey> {
        let ssrc = packet.ssrc();

        if let Some(producer) = self.ssrcs.get(&ssrc) {
            return Some(*producer);
        }

        // NOTE: The RID is only meaningful if there is no MID.
        let producer = match packet.mid() {
            Some(mid) => self.mids.get(mid),
            None => self.rids.get(packet.rid()?),
        }
        .copied()?;

        self.ssrcs.insert(ssrc, producer);

        Some(producer)
    }

    pub(crate) fn producer_for_ssrc(&self, ssrc: u32) -> Option<ProducerKey> {
        self.ssrcs.get(&ssrc).copied()
    }

    pub(crate) fn dump(&self, producer_id: impl Fn(ProducerKey) -> String) -> fbs::RtpListenerDump {
        fbs::RtpListenerDump {
            ssrc_table: self
                .ssrcs
                .iter()
                .map(|(ssrc, producer)| fbs::RtpListenerSsrcEntry {
                    ssrc: *ssrc,
                    producer_id: producer_id(*producer),
                })
                .collect(),
            mid_table: self
                .mids
                .iter()
                .map(|(mid, producer)| fbs::RtpListenerMidEntry {
                    mid: mid.clone(),
                    producer_id: producer_id(*producer),
                })
                .collect(),
            rid_table: self
                .rids
                .iter()
                .map(|(rid, producer)| fbs::RtpListenerRidEntry {
                    rid: rid.clone(),
                    producer_id: producer_id(*producer),
                })
                .collect(),
        }
    }
}

/// Along with the name given to users.
fn declared_ssrcs(parameters: &RtpParameters) -> impl Iterator<Item = (&'static str, u32)> + '_ {
    parameters.encodings.iter().flat_map(|encoding| {
        let rtx_ssrc = encoding.rtx_ssrc.filter(|ssrc| *ssrc != 0);

        [("ssrc", encoding.ssrc), ("RTX ssrc", rtx_ssrc)]
            .into_iter()
            .filter_map(|(name, ssrc)| Some((name, ssrc?)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fbs::rtc::rtp::types::{RtpEncodingParameters, RtpRtxParameters};
    use crate::rtc::rtp::packet::Extension;
    use crate::rtc::rtp::parameters::tests::{codec, rtp_parameters};
    use crate::rtc::rtp::parameters::RtpHeaderExtensionUriType;
    use slotmap::SlotMap;

    fn parameters(mid: &str, encodings: &[(Option<u32>, Option<u32>, &str)]) -> RtpParameters {
        let mut parameters = rtp_parameters(
            vec![codec("video/VP8", 100)],
            encodings
                .iter()
                .map(|(ssrc, rtx_ssrc, rid)| RtpEncodingParameters {
                    ssrc: *ssrc,
                    rtx: rtx_ssrc.map(|ssrc| Box::new(RtpRtxParameters { ssrc })),
                    rid: Some((*rid).to_owned()),
                    ..Default::default()
                })
                .collect(),
        )
        .unwrap();

        parameters.mid = mid.to_owned();
        parameters
    }

    fn packet(ssrc: u32, mid: &str, rid: &str) -> Packet {
        let mut packet = Packet::new();
        let extensions: Vec<_> = [
            (RtpHeaderExtensionUriType::Mid, 1, mid),
            (RtpHeaderExtensionUriType::RtpStreamId, 2, rid),
        ]
        .into_iter()
        .filter(|(_, _, value)| !value.is_empty())
        .map(|(uri, id, value)| Extension {
            uri,
            id,
            value: value.as_bytes(),
        })
        .collect();

        packet.set_ssrc(ssrc);
        assert!(packet.set_extensions(&extensions));
        packet
    }

    #[test]
    fn packets_are_found_by_ssrc_mid_and_rid() {
        let mut keys = SlotMap::<ProducerKey, ()>::with_key();
        let (a, b) = (keys.insert(()), keys.insert(()));
        let mut listener = RtpListener::default();
        let parameters_a = parameters("a", &[(Some(1), Some(2), "")]);
        let parameters_b = parameters("", &[(None, None, "r0"), (None, None, "r1")]);

        listener.add_producer(a, &parameters_a).unwrap();
        listener.add_producer(b, &parameters_b).unwrap();

        for (packet, producer) in [
            (packet(1, "", ""), Some(a)),
            (packet(2, "", ""), Some(a)),
            (packet(3, "", ""), None),
            (packet(4, "a", "r0"), Some(a)),
            (packet(5, "b", "r0"), None),
            (packet(6, "", "r1"), Some(b)),
            // Already learnt.
            (packet(6, "", ""), Some(b)),
        ] {
            assert_eq!(listener.producer_for_packet(&packet), producer);
        }

        let dump = listener.dump(|producer| if producer == a { "a" } else { "b" }.to_owned());
        let mut ssrcs: Vec<_> = dump
            .ssrc_table
            .iter()
            .map(|entry| (entry.ssrc, &entry.producer_id[..]))
            .collect();
        let mut rids: Vec<_> = dump
            .rid_table
            .iter()
            .map(|entry| (&entry.rid[..], &entry.producer_id[..]))
            .collect();

        ssrcs.sort_unstable();
        rids.sort_unstable();
        assert_eq!(ssrcs, [(1, "a"), (2, "a"), (4, "a"), (6, "b")]);
        assert_eq!(rids, [("r0", "b"), ("r1", "b")]);
        assert_eq!(dump.mid_table.len(), 1);
        assert_eq!(dump.mid_table[0].mid, "a");
        assert_eq!(dump.mid_table[0].producer_id, "a");

        listener.remove_ssrc(6, &parameters_b);
        assert_eq!(listener.producer_for_ssrc(6), None);
        listener.remove_ssrc(1, &parameters_a);
        assert_eq!(listener.producer_for_ssrc(1), Some(a));

        listener.remove_producer(a);
        assert_eq!(listener.producer_for_ssrc(1), None);
        assert_eq!(listener.producer_for_ssrc(4), None);
        assert_eq!(listener.producer_for_packet(&packet(7, "a", "")), None);
    }

    #[test]
    fn conflicting_producers_are_rejected() {
        let mut keys = SlotMap::<ProducerKey, ()>::with_key();
        let (a, b) = (keys.insert(()), keys.insert(()));
        let mut listener = RtpListener::default();

        listener
            .add_producer(a, &parameters("a", &[(Some(1), Some(2), "r0")]))
            .unwrap();

        for (wrong, error) in [
            (
                parameters("b", &[(Some(1), None, "")]),
                "ssrc already exists in RTP listener [ssrc:1]",
            ),
            (
                parameters("b", &[(Some(3), Some(1), "")]),
                "RTX ssrc already exists in RTP listener [ssrc:1]",
            ),
            (
                parameters("a", &[(Some(3), None, "")]),
                "MID already exists in RTP listener [mid:a]",
            ),
            (
                parameters("", &[(Some(3), None, "r0")]),
                "RID already exists in RTP listener and no MID is given [rid:r0]",
            ),
        ] {
            assert_eq!(
                listener.add_producer(b, &wrong).unwrap_err().to_string(),
                error
            );
            assert!(!listener.ssrcs.values().any(|producer| *producer == b));
        }

        listener
            .add_producer(b, &parameters("b", &[(Some(3), None, "r0")]))
            .unwrap();
    }
}
