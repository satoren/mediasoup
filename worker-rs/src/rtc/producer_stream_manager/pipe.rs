//! Manager for pipe Consumers, which send every stream as it comes.

use super::{Common, Forward, ProcessResult};
use crate::logger::ms_debug_tag;
use crate::rtc::rtp::codecs::PayloadDescriptorHandlers;
use crate::rtc::rtp::packet::Packet;
use std::collections::BTreeMap;

const MS_CLASS: &str = "RTC::PipeProducerStreamManager";

#[derive(Debug)]
pub(super) struct PipeProducerStreamManager {
    /// By mapped SSRC.
    sync_required: BTreeMap<u32, bool>,
}

impl PipeProducerStreamManager {
    pub(super) fn new(mapped_ssrcs: &[u32]) -> Self {
        Self {
            sync_required: mapped_ssrcs.iter().map(|ssrc| (*ssrc, false)).collect(),
        }
    }

    pub(super) fn set_sync_required(&mut self, required: bool) {
        self.sync_required
            .values_mut()
            .for_each(|it| *it = required);
    }

    pub(super) fn process(
        &mut self,
        common: &Common,
        packet: &Packet,
        handlers: &PayloadDescriptorHandlers,
    ) -> ProcessResult {
        let Some(sync_required) = self.sync_required.get_mut(&packet.ssrc()) else {
            return ProcessResult::SilentDrop;
        };
        let is_key_frame = handlers.is_key_frame();

        if *sync_required && common.params.key_frame_supported && !is_key_frame {
            return ProcessResult::Buffer;
        }

        // Do not send packets with just padding.
        if !packet.has_payload() {
            return ProcessResult::DROP;
        }

        let is_sync = std::mem::take(sync_required);

        if is_sync && is_key_frame {
            ms_debug_tag!(
                Rtp,
                "ProcessRtpPacket",
                "sync key frame received [ssrc:{}, seq:{}, ts:{}]",
                packet.ssrc(),
                packet.sequence_number(),
                packet.timestamp()
            );
        }

        ProcessResult::Forward(Forward {
            sync_seq: is_sync.then(|| packet.sequence_number().wrapping_sub(1)),
            marker: packet.has_marker(),
            send_buffered_packets: is_sync && is_key_frame,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::*;
    use super::super::ProducerStreamManagerEvent::*;
    use super::super::*;
    use crate::rtc::rtp::codecs::CodecKind;

    fn tester(key_frame_supported: bool) -> Tester {
        Tester::new(ProducerStreamManager::new_pipe(params(
            3,
            key_frame_supported,
            VideoLayers::NONE,
        )))
    }

    fn packet(ssrc: u32, seq: u16, is_key_frame: bool) -> TestPacket {
        TestPacket {
            ssrc,
            seq,
            timestamp: 1000,
            marker: seq.is_multiple_of(2),
            codec: CodecKind::Vp8,
            payload: vp8(is_key_frame, 0),
            dependency_descriptor: None,
        }
    }

    #[test]
    fn streams_are_synced_independently() {
        for key_frame_supported in [true, false] {
            let mut tester = tester(key_frame_supported);

            tester.call(|manager, state| manager.transport_connected(state));

            for (index, ssrc) in SSRCS.into_iter().enumerate() {
                let seq = index as u16 * 100 + 9;

                if key_frame_supported {
                    assert_eq!(
                        tester.process(&packet(ssrc, seq, false)),
                        ProcessResult::Buffer
                    );
                }

                assert_eq!(
                    tester.forward(&packet(ssrc, seq + 1, key_frame_supported)),
                    Forward {
                        sync_seq: Some(seq),
                        marker: true,
                        send_buffered_packets: key_frame_supported,
                        ..Default::default()
                    }
                );
                assert_eq!(
                    tester.forward(&packet(ssrc, seq + 2, false)),
                    Forward::default()
                );
            }

            let without_payload = TestPacket {
                payload: vec![],
                ..packet(SSRCS[0], 50, false)
            };

            assert_eq!(tester.process(&without_payload), ProcessResult::DROP);
            assert_eq!(
                tester.process(&packet(1, 1, true)),
                ProcessResult::SilentDrop
            );
        }
    }

    #[test]
    fn transport_and_pause() {
        let mut tester = tester(true);
        let requests = SSRCS.map(KeyFrameRequested);

        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), requests);

        for f in [
            ProducerStreamManager::transport_disconnected,
            ProducerStreamManager::paused,
        ] {
            tester.call(f);
            assert_eq!(tester.events(), []);

            // No sync is required.
            for ssrc in SSRCS {
                assert_eq!(tester.forward(&packet(ssrc, 1, false)), Forward::default());
            }

            tester.call(|manager, state| manager.resumed(state));
            assert_eq!(tester.events(), requests);

            for ssrc in SSRCS {
                assert_eq!(
                    tester.process(&packet(ssrc, 1, false)),
                    ProcessResult::Buffer
                );
            }
        }

        tester.is_active = false;
        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), []);

        tester.is_active = true;
        tester.manager.common.params.kind = MediaKind::Audio;
        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), []);
    }

    #[test]
    fn it_has_no_layers() {
        let mut tester = tester(true);

        assert_eq!(tester.best_layers(), None);
        assert_eq!(tester.manager.current_layers(), VideoLayers::NONE);
        assert_eq!(tester.manager.current_mapped_ssrc(), None);
        assert!(tester.manager.is_packet_for_current_stream(SSRCS[1]));
        assert_eq!(
            tester.call(|manager, state| manager.bitrate_options(state, 0)),
            BitrateOptions::single(300)
        );
        // It does not matter whether streams exist.
        tester.streams.clear();
        assert!(tester.call(|manager, state| manager.is_active(state)));
        assert_eq!(
            tester.call(|manager, state| manager.bitrate_options(state, 0)),
            BitrateOptions::single(0)
        );
    }
}
