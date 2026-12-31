//! Manager for a single stream without layers.

use super::{is_marker_set, Common, Forward, ProcessResult};
use crate::logger::ms_debug_tag;
use crate::rtc::rtp::codecs::{EncodingContext, PayloadDescriptorHandlers, Processed};
use crate::rtc::rtp::packet::Packet;

const MS_CLASS: &str = "RTC::SimpleProducerStreamManager";

#[derive(Debug)]
pub(super) struct SimpleProducerStreamManager {
    encoding_context: Option<EncodingContext>,
    sync_required: bool,
}

impl SimpleProducerStreamManager {
    pub(super) fn new(encoding_context: Option<EncodingContext>) -> Self {
        Self {
            encoding_context,
            sync_required: false,
        }
    }

    pub(super) fn require_sync(&mut self) {
        self.sync_required = true;
    }

    pub(super) fn process(
        &mut self,
        common: &Common,
        packet: &mut Packet,
        handlers: &PayloadDescriptorHandlers,
    ) -> ProcessResult {
        let is_key_frame = handlers.is_key_frame();

        // NOTE: It is not dropped in the manager of sequence numbers, since nothing is sent until the key
        // frame that syncs it.
        if self.sync_required && common.params.key_frame_supported && !is_key_frame {
            return ProcessResult::Buffer;
        }

        // Do not send packets with just padding.
        if !packet.has_payload() {
            return ProcessResult::DROP;
        }

        let processed = match &mut self.encoding_context {
            Some(context) => match handlers.process(context, packet) {
                Some(processed) => processed,
                None => return ProcessResult::DROP,
            },
            None => Processed::default(),
        };
        let is_sync = std::mem::take(&mut self.sync_required);

        if is_sync && is_key_frame {
            log_sync_key_frame(packet);
        }

        ProcessResult::Forward(Forward {
            sync_seq: is_sync.then(|| packet.sequence_number().wrapping_sub(1)),
            marker: is_marker_set(packet, processed),
            send_buffered_packets: is_sync && is_key_frame,
            encoder: processed.encoder,
            ..Default::default()
        })
    }
}

fn log_sync_key_frame(packet: &Packet) {
    ms_debug_tag!(
        Rtp,
        "ProcessRtpPacket",
        "sync key frame received [ssrc:{}, seq:{}, ts:{}]",
        packet.ssrc(),
        packet.sequence_number(),
        packet.timestamp()
    );
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::*;
    use super::super::ProducerStreamManagerEvent::*;
    use super::super::*;
    use crate::rtc::rtp::codecs::{CodecKind, EncodingContextParams};

    fn tester(key_frame_supported: bool) -> Tester {
        Tester::new(ProducerStreamManager::new_simple(
            params(1, key_frame_supported, VideoLayers::NONE),
            None,
        ))
    }

    fn packet(seq: u16, is_key_frame: bool) -> TestPacket {
        TestPacket {
            ssrc: SSRCS[0],
            seq,
            timestamp: 1000,
            marker: false,
            codec: CodecKind::Vp8,
            payload: vp8(is_key_frame, 0),
            dependency_descriptor: None,
        }
    }

    #[test]
    fn sync() {
        for key_frame_supported in [true, false] {
            let mut tester = tester(key_frame_supported);

            tester.call(|manager, state| manager.transport_connected(state));

            if key_frame_supported {
                assert_eq!(tester.process(&packet(99, false)), ProcessResult::Buffer);
            }

            assert_eq!(
                tester.forward(&packet(100, key_frame_supported)),
                Forward {
                    sync_seq: Some(99),
                    send_buffered_packets: key_frame_supported,
                    ..Default::default()
                }
            );
            assert_eq!(tester.forward(&packet(101, false)), Forward::default());

            let with_marker = TestPacket {
                marker: true,
                ..packet(102, false)
            };

            assert!(tester.forward(&with_marker).marker);
        }
    }

    #[test]
    fn dropped_packets() {
        let mut tester = tester(false);
        let without_payload = TestPacket {
            payload: vec![],
            ..packet(1, false)
        };

        assert_eq!(tester.process(&without_payload), ProcessResult::DROP);

        let mut context = encoding_context(CodecKind::Opus, EncodingContextParams::default());

        context.set_ignore_dtx(true);
        tester.manager =
            ProducerStreamManager::new_simple(params(1, false, VideoLayers::NONE), Some(context));
        tester.call(|manager, state| manager.transport_connected(state));

        let opus = |seq, payload: &[u8]| TestPacket {
            codec: CodecKind::Opus,
            payload: payload.to_vec(),
            ..packet(seq, false)
        };

        // DTX, so the sync is still pending.
        assert_eq!(tester.process(&opus(1, &[0])), ProcessResult::DROP);
        assert_eq!(tester.forward(&opus(2, &[0, 1])).sync_seq, Some(1));
    }

    #[test]
    fn key_frames_are_requested() {
        let mut tester = tester(true);

        tester.is_active = false;
        tester.call(|manager, state| manager.transport_connected(state));
        tester.call(|manager, state| manager.resumed(state));
        assert_eq!(tester.events(), []);
        tester.is_active = true;
        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[0])]);
        tester.forward(&packet(1, true));
        tester.manager.set_bwe_managed(true);
        tester.call(|manager, state| manager.paused(state));
        assert_eq!(tester.events(), [NeedBitrateChange]);
        tester.call(|manager, state| manager.resumed(state));
        assert_eq!(
            tester.events(),
            [KeyFrameRequested(SSRCS[0]), NeedBitrateChange]
        );
        assert_eq!(tester.process(&packet(2, false)), ProcessResult::Buffer);
        tester.call(|manager, state| manager.producer_new_rtp_stream(state, SSRCS[0]));
        assert_eq!(tester.events(), [Score]);

        // Not in audio.
        tester.manager.common.params.kind = MediaKind::Audio;
        tester.call(|manager, state| manager.request_key_frame(state));
        assert_eq!(tester.events(), []);

        // The stream is dead.
        tester.streams.clear();
        assert!(!tester.call(|manager, state| manager.is_active(state)));
    }

    #[test]
    fn bitrate() {
        let mut tester = tester(true);

        for expected in [100, 0] {
            assert_eq!(
                tester.call(|manager, state| manager.bitrate_options(state, 0)),
                BitrateOptions::single(expected)
            );
            assert_eq!(
                tester.call(|manager, state| manager.desired_bitrate(state, 0)),
                expected
            );
            tester.streams.clear();
        }
    }
}
