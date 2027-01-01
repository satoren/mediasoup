//! Manager for a single stream without layers.

use super::{
    is_marker_set, BitrateOption, BitrateOptions, Common, Forward, ProcessResult,
    ProducerStreamManagerEvent,
};
use crate::logger::ms_debug_tag;
use crate::rtc::consumer_types::VideoLayers;
use crate::rtc::rtp::codecs::{EncodingContext, PayloadDescriptorHandlers, Processed};
use crate::rtc::rtp::packet::Packet;

const MS_CLASS: &str = "RTC::SimpleProducerStreamManager";

/// What the stream is told apart by, since it has no layers.
const LAYERS: VideoLayers = VideoLayers::new(0, 0);

/// What the bitrate allocation decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Allocation {
    /// Nothing yet, so it is sent.
    Pending,
    Sent,
    Stopped,
}

#[derive(Debug)]
pub(super) struct SimpleProducerStreamManager {
    encoding_context: Option<EncodingContext>,
    sync_required: bool,
    allocation: Allocation,
    /// [`LAYERS`] unless it was stopped and no packet has been sent since then.
    current_layers: VideoLayers,
}

impl SimpleProducerStreamManager {
    pub(super) fn new(encoding_context: Option<EncodingContext>) -> Self {
        Self {
            encoding_context,
            sync_required: false,
            allocation: Allocation::Pending,
            current_layers: LAYERS,
        }
    }

    pub(super) fn require_sync(&mut self) {
        self.sync_required = true;

        // It starts again, so it has no advantage over others that are being sent. If it was stopped, the link may
        // not be congested anymore.
        self.allocation = Allocation::Pending;
    }

    pub(super) fn current_layers(&self) -> VideoLayers {
        self.current_layers
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.allocation == Allocation::Stopped
    }

    /// `bitrate` is the one of the stream, or 0 if it is unknown.
    pub(super) fn bitrate_options(&self, common: &Common, bitrate: i64) -> BitrateOptions {
        let is_stopped = self.is_stopped();

        if bitrate == 0 || !common.can_stop_single_stream() {
            return BitrateOptions::single(bitrate);
        }

        let is_sending =
            !is_stopped && (self.allocation == Allocation::Sent || !self.sync_required);

        BitrateOptions {
            options: vec![
                BitrateOption::default(),
                BitrateOption {
                    bitrate,
                    layers: LAYERS,
                },
            ],
            // `None` if it is stopped. Otherwise more than its bitrate would be needed to resume it, and if the
            // link does not have that much it would be stopped forever although it fits.
            current_option: is_sending.then_some(1),
            is_sending,
            // That sends more than what fits for some seconds. It is worth it for the lowest layer, which
            // takes little, but the whole video would fill the link and audio would be lost meanwhile.
            can_keep_sending: false,
            is_all_or_nothing: true,
            is_stopped,
        }
    }

    pub(super) fn set_bitrate_option(&mut self, common: &mut Common, option: BitrateOption) {
        if option.layers.spatial.is_some() {
            self.may_resume(common);
            self.allocation = Allocation::Sent;
        } else if !self.is_stopped() {
            ms_debug_tag!(
                Bwe,
                "SetBitrateOption",
                "stream stopped, there is not enough bitrate for it"
            );

            self.allocation = Allocation::Stopped;
            self.current_layers = VideoLayers::NONE;
            common.events.extend([
                // They would be too old once it is resumed.
                ProducerStreamManagerEvent::ClearRetransmissionBuffer,
                ProducerStreamManagerEvent::LayersChanged,
                ProducerStreamManagerEvent::Score,
            ]);
        }
    }

    /// It does nothing if it is not stopped.
    pub(super) fn may_resume(&mut self, common: &mut Common) {
        if !self.is_stopped() {
            return;
        }

        ms_debug_tag!(Bwe, "MayResume", "stream resumed");

        self.allocation = Allocation::Pending;
        self.sync_required = true;
        common.request_key_frames();
    }

    pub(super) fn process(
        &mut self,
        common: &Common,
        packet: &mut Packet,
        handlers: &PayloadDescriptorHandlers,
    ) -> ProcessResult {
        if self.is_stopped() {
            return ProcessResult::DROP;
        }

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

        let previous_layers = std::mem::replace(&mut self.current_layers, LAYERS);

        ProcessResult::Forward(Forward {
            sync_seq: is_sync.then(|| packet.sequence_number().wrapping_sub(1)),
            marker: is_marker_set(packet, processed),
            spatial_layer_switched: previous_layers != LAYERS,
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
    fn stops_if_it_does_not_fit() {
        let mut tester = tester(true);
        let options = |tester: &mut Tester| {
            let BitrateOptions {
                options,
                current_option,
                is_sending,
                is_all_or_nothing,
                is_stopped,
                ..
            } = tester.call(|manager, state| manager.bitrate_options(state, 0));

            assert!(is_all_or_nothing);

            let bitrates: Vec<_> = options.iter().map(|option| option.bitrate).collect();

            (bitrates, current_option, is_sending, is_stopped)
        };
        let set_bitrate = |tester: &mut Tester, bitrate| {
            tester.call(|manager, state| {
                let option = manager
                    .bitrate_options(state, 0)
                    .options
                    .into_iter()
                    .rfind(|option| option.bitrate <= bitrate)
                    .unwrap();

                manager.set_bitrate_option(state, option);
            });
        };

        tester.manager.set_bwe_managed(true);
        tester.manager.set_bitrate_measured(true);
        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[0])]);
        assert_eq!(options(&mut tester), (vec![0, 100], None, false, false));
        set_bitrate(&mut tester, 100);
        assert_eq!(options(&mut tester), (vec![0, 100], Some(1), true, false));
        tester.forward(&packet(1, true));
        assert_eq!(options(&mut tester), (vec![0, 100], Some(1), true, false));
        set_bitrate(&mut tester, 100);
        assert_eq!(tester.events(), []);

        set_bitrate(&mut tester, 99);
        assert_eq!(
            tester.events(),
            [ClearRetransmissionBuffer, LayersChanged, Score]
        );
        assert_eq!(tester.manager.current_layers(), VideoLayers::NONE);
        assert_eq!(options(&mut tester), (vec![0, 100], None, false, true));
        assert_eq!(tester.process(&packet(2, true)), ProcessResult::DROP);
        // Nothing would be sent.
        tester.call(|manager, state| manager.request_key_frame(state));
        tester.call(|manager, state| manager.request_key_frame_for_current_spatial_layer(state));
        assert_eq!(tester.events(), []);

        // If its bitrate is not known there is nothing to choose, so it remains stopped.
        let streams = std::mem::take(&mut tester.streams);

        assert_eq!(
            tester.call(|manager, state| manager.bitrate_options(state, 0)),
            BitrateOptions::single(0)
        );
        tester.streams = streams;
        tester.call(|manager, state| manager.producer_layer_bitrates_changed(state));
        assert_eq!(tester.events(), [NeedBitrateChange]);

        set_bitrate(&mut tester, 100);
        assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[0])]);
        assert_eq!(tester.manager.current_layers(), VideoLayers::NONE);
        assert_eq!(tester.process(&packet(9, false)), ProcessResult::Buffer);
        assert_eq!(
            tester.forward(&packet(10, true)),
            Forward {
                sync_seq: Some(9),
                spatial_layer_switched: true,
                send_buffered_packets: true,
                ..Default::default()
            }
        );
        assert_eq!(tester.manager.current_layers(), VideoLayers::new(0, 0));
        assert_eq!(tester.forward(&packet(11, false)), Forward::default());

        // Nobody knows anymore whether it fits.
        set_bitrate(&mut tester, 99);
        tester.events();
        tester.manager.set_bitrate_measured(true);
        assert_eq!(tester.events(), []);
        tester.manager.set_bitrate_measured(false);
        assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[0])]);
        assert!(tester.forward(&packet(20, true)).spatial_layer_switched);
        tester.manager.set_bitrate_measured(true);

        // Once resumed it goes after those that are being sent.
        tester.call(|manager, state| manager.paused(state));
        tester.call(|manager, state| manager.resumed(state));
        assert_eq!(options(&mut tester), (vec![0, 100], None, false, false));
    }

    #[test]
    fn bitrate() {
        // It is always sent unless it is a video, there is a bitrate allocation and the available bitrate
        // is measured.
        for (kind, bwe_managed, bitrate_measured) in [
            (MediaKind::Audio, true, true),
            (MediaKind::Video, false, true),
            (MediaKind::Video, true, false),
        ] {
            let mut tester = tester(true);

            tester.manager.common.params.kind = kind;
            tester.manager.set_bwe_managed(bwe_managed);

            if bitrate_measured {
                tester.manager.set_bitrate_measured(true);
            }

            check_single_option(tester);
        }
    }

    fn check_single_option(mut tester: Tester) {
        tester.call(|manager, state| manager.producer_layer_bitrates_changed(state));
        assert_eq!(tester.events(), []);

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
