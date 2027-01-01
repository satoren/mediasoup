//! Manager for a single stream with layers.

use super::{
    is_marker_set, BitrateOption, Common, ConsumerState, Forward, ProcessResult, ProducerStream,
    ProducerStreamManagerEvent, ProducerStreams,
};
use crate::logger::ms_debug_tag;
use crate::rtc::consumer_types::VideoLayers;
use crate::rtc::rtp::codecs::{EncodingContext, PayloadDescriptorHandlers};
use crate::rtc::rtp::packet::Packet;

const MS_CLASS: &str = "RTC::SvcProducerStreamManager";

/// Current and target layers are the ones of the encoding context.
#[derive(Debug)]
pub(super) struct SvcProducerStreamManager {
    encoding_context: EncodingContext,
    sync_required: bool,
}

impl SvcProducerStreamManager {
    pub(super) fn new(encoding_context: EncodingContext) -> Self {
        Self {
            encoding_context,
            sync_required: false,
        }
    }

    pub(super) fn require_sync(&mut self) {
        self.sync_required = true;
    }

    pub(super) fn target_layers(&self) -> VideoLayers {
        self.encoding_context.target_layers()
    }

    pub(super) fn current_layers(&self) -> VideoLayers {
        self.encoding_context.current_layers()
    }

    /// `None` if nothing is sent until a key frame.
    pub(super) fn sent_spatial_layer(&self) -> Option<u8> {
        let layers = self.current_layers();

        // NOTE: The spatial one may be set by packets that are dropped.
        layers
            .spatial
            .filter(|_| layers.temporal.is_some() && !self.sync_required)
    }

    pub(super) fn bitrate_options<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
        packet_overhead: usize,
    ) -> Vec<BitrateOption> {
        let now_us = state.now_us;
        let Some(stream) = alive_stream(common, state) else {
            return vec![BitrateOption::default()];
        };

        common.bitrate_options(
            usable_spatial_layers(stream, now_us),
            |_| stream.temporal_layers(),
            |spatial, temporal| stream.temporal_layer_bitrate(now_us, spatial, temporal),
            |spatial, temporal| {
                // In K-SVC only the chosen spatial layer is sent.
                let lowest = if self.encoding_context.is_ksvc() {
                    spatial
                } else {
                    0
                };

                stream.sent_bitrate(now_us, lowest..=spatial, 0..=temporal, packet_overhead)
            },
        )
    }

    pub(super) fn desired_bitrate<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
        packet_overhead: usize,
    ) -> i64 {
        let Some(stream) = alive_stream(common, state) else {
            return 0;
        };

        if self.encoding_context.is_ksvc() {
            // NOTE: A higher layer that has just started may have less bitrate than a lower one.
            (0..stream.spatial_layers())
                .map(|layer| {
                    stream.sent_bitrate(state.now_us, layer..=layer, 0..=u8::MAX, packet_overhead)
                })
                .max()
                .unwrap_or(0)
        } else {
            stream.sent_bitrate(state.now_us, 0..=u8::MAX, 0..=u8::MAX, packet_overhead)
        }
    }

    pub(super) fn best_layers<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
    ) -> VideoLayers {
        let Some(stream) = alive_stream(common, state) else {
            return VideoLayers::NONE;
        };

        // Just having a spatial layer, it is the one being received. Do not require it to have bitrate
        // since it has none when the first packet arrives, and nothing tells when that changes.
        let single_layer = (stream.spatial_layers() == 1).then_some(0);
        let usable_layers = usable_spatial_layers(stream, state.now_us)
            .filter(|_| single_layer.is_none())
            .chain(single_layer);

        // NOTE: The layers of the stream and the ones of the context come from different RTP parameters.
        common.best_layers(usable_layers, |_| {
            stream
                .temporal_layers()
                .min(self.encoding_context.temporal_layers())
        })
    }

    pub(super) fn update_target_layers(&mut self, common: &mut Common, layers: VideoLayers) {
        let context = &mut self.encoding_context;

        ms_debug_tag!(
            Svc,
            "UpdateTargetLayers",
            "target layers changed [spatial:{:?}, temporal:{:?}]",
            layers.spatial,
            layers.temporal
        );

        if layers.spatial.is_none() {
            context.set_target_spatial_layer(None);
            context.set_target_temporal_layer(None);
            context.set_current_spatial_layer(None);
            context.set_current_temporal_layer(None);
            common
                .events
                .push_back(ProducerStreamManagerEvent::LayersChanged);

            return;
        }

        context.set_target_spatial_layer(layers.spatial);
        context.set_target_temporal_layer(layers.temporal);

        let current = context.current_layers().spatial;

        // K-SVC always needs a key frame to change, and full SVC just to upgrade.
        // NOTE: This is because nobody implements RTCP LRR yet.
        if layers.spatial > current || (context.is_ksvc() && layers.spatial != current) {
            common.request_key_frames();
        }
    }

    pub(super) fn process(
        &mut self,
        packet: &mut Packet,
        handlers: &PayloadDescriptorHandlers,
    ) -> ProcessResult {
        let context = &mut self.encoding_context;
        let target_layers = context.target_layers();
        let is_key_frame = handlers.is_key_frame();

        if target_layers.spatial.is_none() || target_layers.temporal.is_none() {
            return ProcessResult::DROP;
        }

        // NOTE: It is not dropped in the manager of sequence numbers, since nothing is sent until the key
        // frame that syncs it.
        if self.sync_required && !is_key_frame {
            return ProcessResult::Buffer;
        }

        // Do not send packets with just padding.
        if !packet.has_payload() {
            return ProcessResult::DROP;
        }

        let mut sync_seq = None;

        if std::mem::take(&mut self.sync_required) {
            ms_debug_tag!(
                Rtp,
                "ProcessRtpPacket",
                "sync key frame received [ssrc:{}, seq:{}, ts:{}]",
                packet.ssrc(),
                packet.sequence_number(),
                packet.timestamp()
            );

            sync_seq = Some(packet.sequence_number().wrapping_sub(1));
            context.sync_required();
        }

        let previous_layers = context.current_layers();
        let processed = handlers.process(context, packet);
        // NOTE: In K-SVC the temporal layer changes in frames of a lower spatial layer, which are dropped.
        let temporal_layer_changed = context.current_layers() != previous_layers;

        match processed {
            Some(processed) => ProcessResult::Forward(Forward {
                sync_seq,
                marker: is_marker_set(packet, processed),
                temporal_layer_changed,
                send_buffered_packets: sync_seq.is_some(),
                encoder: processed.encoder,
                ..Default::default()
            }),
            None => ProcessResult::Drop {
                sync_seq,
                temporal_layer_changed,
            },
        }
    }
}

fn alive_stream<'a, S: ProducerStreams>(
    common: &Common,
    state: ConsumerState<'a, S>,
) -> Option<&'a S::Stream> {
    state
        .streams
        .stream(common.first_mapped_ssrc()?)
        .filter(|stream| stream.score() > 0)
}

/// Spatial layers being received.
fn usable_spatial_layers(
    stream: &impl ProducerStream,
    now_us: i64,
) -> impl Iterator<Item = u8> + '_ {
    (0..stream.spatial_layers())
        .filter(move |layer| stream.spatial_layer_bitrate(now_us, *layer) != 0)
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::*;
    use super::super::ProducerStreamManagerEvent::*;
    use super::super::*;
    use crate::rtc::rtp::codecs::test_utils::L3T3_KEY_KEY_FRAME;
    use crate::rtc::rtp::codecs::{CodecKind, EncodingContextParams};

    fn tester_with(ksvc: bool, preferred: VideoLayers) -> Tester {
        let mut tester = Tester::new(ProducerStreamManager::new_svc(
            params(1, true, preferred),
            encoding_context(
                CodecKind::Vp9,
                EncodingContextParams {
                    spatial_layers: 3,
                    temporal_layers: 3,
                    ksvc,
                    ..Default::default()
                },
            ),
        ));

        tester.manager.set_bwe_managed(true);
        set_bitrates(&mut tester, [[1, 2, 4], [10, 20, 40], [100, 200, 400]]);
        tester
    }

    fn tester(ksvc: bool) -> Tester {
        tester_with(ksvc, VideoLayers::new(2, 2))
    }

    fn set_bitrates(tester: &mut Tester, bitrates: [[i64; 3]; 3]) {
        tester.streams.get_mut(&SSRCS[0]).unwrap().bitrates =
            bitrates.map(|bitrates| bitrates.to_vec()).to_vec();
    }

    fn set_score(tester: &mut Tester, score: u8) {
        let stream = tester.streams.get_mut(&SSRCS[0]).unwrap();
        let previous_score = std::mem::replace(&mut stream.score, score);

        tester.call(|manager, state| {
            manager.producer_rtp_stream_score(state, SSRCS[0], score, previous_score);
        });
    }

    fn packet(seq: u16, is_key_frame: bool, spatial: u8, temporal: u8) -> TestPacket {
        TestPacket {
            ssrc: SSRCS[0],
            seq,
            timestamp: 1000,
            marker: false,
            codec: CodecKind::Vp9,
            payload: vp9(is_key_frame, spatial, temporal),
            dependency_descriptor: None,
        }
    }

    #[test]
    fn sync() {
        for connect in [
            ProducerStreamManager::transport_connected,
            ProducerStreamManager::resumed,
        ] {
            let mut tester = tester(false);

            assert_eq!(
                tester.process(&packet(1, true, 0, 0)),
                ProcessResult::DROP,
                "no target layers"
            );
            tester.set_target(0, 0);
            tester.call(connect);
            assert_eq!(
                tester.process(&packet(1, false, 0, 0)),
                ProcessResult::Buffer
            );
            assert_eq!(
                tester.forward(&packet(100, true, 0, 0)),
                Forward {
                    sync_seq: Some(99),
                    marker: true,
                    temporal_layer_changed: true,
                    send_buffered_packets: true,
                    ..Default::default()
                }
            );
            assert_eq!(tester.manager.current_layers(), VideoLayers::new(0, 0));
            assert_eq!(
                tester.forward(&packet(101, false, 0, 0)),
                Forward {
                    marker: true,
                    ..Default::default()
                }
            );
            // Higher layers.
            assert_eq!(
                tester.process(&packet(102, false, 1, 0)),
                ProcessResult::DROP
            );

            let without_payload = TestPacket {
                payload: vec![],
                ..packet(103, false, 0, 0)
            };

            assert_eq!(tester.process(&without_payload), ProcessResult::DROP);
        }
    }

    #[test]
    fn target_layers_without_temporal_one() {
        let mut tester = tester(false);

        tester.call(|manager, state| {
            manager.update_target_layers(
                state,
                VideoLayers {
                    spatial: Some(0),
                    temporal: None,
                },
            );
        });
        assert_eq!(tester.process(&packet(1, true, 0, 0)), ProcessResult::DROP);
    }

    #[test]
    fn layer_change_in_a_dropped_packet() {
        let mut tester = tester(false);
        let av1 = |seq, descriptor: &[u8]| TestPacket {
            codec: CodecKind::Av1,
            payload: vec![0],
            dependency_descriptor: Some(descriptor.to_vec()),
            ..packet(seq, false, 0, 0)
        };

        tester.set_target(2, 0);
        tester.forward(&av1(1, &L3T3_KEY_KEY_FRAME));
        tester.set_target(2, 2);
        // Frame 103, whose layers are 0:0. It is a switch point but it is not needed by the layers being
        // sent.
        assert_eq!(
            tester.process(&av1(2, &[0xc1, 0x00, 0x67])),
            ProcessResult::Drop {
                sync_seq: None,
                temporal_layer_changed: true
            }
        );
        assert_eq!(tester.manager.current_layers(), VideoLayers::new(2, 2));
    }

    #[test]
    fn target_layers() {
        for ksvc in [true, false] {
            let mut tester = tester(ksvc);

            assert_eq!(tester.manager.current_mapped_ssrc(), None);
            assert_eq!(tester.manager.target_mapped_ssrc(), None);
            tester.set_target(1, 0);
            assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[0])]);
            assert_eq!(tester.manager.target_layers(), VideoLayers::new(1, 0));
            assert_eq!(tester.manager.target_mapped_ssrc(), Some(SSRCS[0]));
            tester.forward(&packet(1, true, 0, 0));
            assert_eq!(tester.manager.current_mapped_ssrc(), Some(SSRCS[0]));
            tester.set_target(1, 1);
            assert_eq!(tester.events(), []);
            // A downgrade only needs a key frame in K-SVC.
            tester.set_target(0, 1);
            assert_eq!(tester.events().len(), usize::from(ksvc));

            tester.call(|manager, state| manager.transport_disconnected(state));
            assert_eq!(tester.events(), [LayersChanged]);
            assert_eq!(tester.manager.target_layers(), VideoLayers::NONE);
            assert_eq!(tester.manager.current_layers(), VideoLayers::NONE);

            tester.call(|manager, state| manager.paused(state));
            assert_eq!(tester.events(), [LayersChanged, NeedBitrateChange]);
        }
    }

    #[test]
    fn best_layers() {
        let mut tester = tester(false);

        assert_eq!(tester.best_layers(), Some(VideoLayers::new(2, 2)));
        tester.manager.set_preferred_layers(VideoLayers::new(1, 1));
        assert_eq!(tester.best_layers(), Some(VideoLayers::new(1, 1)));
        // The preferred one is not being received.
        set_bitrates(&mut tester, [[1; 3], [0; 3], [1; 3]]);
        assert_eq!(tester.best_layers(), Some(VideoLayers::new(0, 1)));
        set_bitrates(&mut tester, [[0; 3], [0; 3], [1; 3]]);
        assert_eq!(tester.best_layers(), Some(VideoLayers::new(2, 1)));
        set_bitrates(&mut tester, [[0; 3]; 3]);
        assert_eq!(tester.best_layers(), None);
        tester.streams.clear();
        assert_eq!(tester.best_layers(), None);
    }

    #[test]
    fn layers_are_applied_without_bwe() {
        let mut tester = tester(false);

        tester.manager.set_bwe_managed(false);
        tester.is_active = false;
        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), []);
        tester.is_active = true;
        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[0])]);
        assert_eq!(tester.manager.target_layers(), VideoLayers::new(2, 2));

        set_bitrates(&mut tester, [[1; 3], [1; 3], [0; 3]]);
        tester.call(|manager, state| manager.producer_layer_bitrates_changed(state));
        assert_eq!(tester.manager.target_layers(), VideoLayers::new(1, 2));

        set_score(&mut tester, 0);
        assert_eq!(tester.manager.target_layers(), VideoLayers::NONE);
        tester.call(|manager, state| manager.paused(state));
        tester.streams.get_mut(&SSRCS[0]).unwrap().score = 1;
        tester.call(|manager, state| manager.resumed(state));
        assert_eq!(tester.manager.target_layers(), VideoLayers::new(1, 2));
        assert!(!tester.events().contains(&NeedBitrateChange));
    }

    #[test]
    fn layers_are_left_to_bwe() {
        let mut tester = tester(false);

        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), []);
        tester.call(|manager, state| manager.producer_new_rtp_stream(state, SSRCS[0]));
        assert_eq!(tester.events(), [Score, NeedBitrateChange]);
        tester.set_target(1, 1);
        tester.events();
        set_score(&mut tester, 0);
        assert_eq!(tester.events(), [NeedBitrateChange]);
        assert_eq!(tester.manager.target_layers(), VideoLayers::new(1, 1));

        let options = tester.call(|manager, state| manager.bitrate_options(state, 0));

        assert_eq!(options.options, [BitrateOption::default()]);
        tester.call(|manager, state| manager.set_bitrate_option(state, options.options[0]));
        assert_eq!(tester.events(), [LayersChanged]);
        assert_eq!(tester.manager.target_layers(), VideoLayers::NONE);
        set_score(&mut tester, 7);
        assert_eq!(tester.events(), [NeedBitrateChange]);
        set_score(&mut tester, 8);
        assert_eq!(tester.events(), []);
        tester.call(|manager, state| manager.resumed(state));
        assert_eq!(tester.events(), [NeedBitrateChange]);
    }

    fn options(tester: &mut Tester) -> Vec<(u8, u8, i64)> {
        let options = tester
            .call(|manager, state| manager.bitrate_options(state, 0))
            .options;

        assert_eq!(options[0], BitrateOption::default());
        options[1..]
            .iter()
            .map(|option| {
                (
                    option.layers.spatial.unwrap(),
                    option.layers.temporal.unwrap(),
                    option.bitrate,
                )
            })
            .collect()
    }

    #[test]
    fn bitrate_options() {
        let mut tester = tester(false);

        assert_eq!(
            options(&mut tester),
            [(0, 0, 1), (0, 1, 3), (0, 2, 7), (1, 2, 77), (2, 2, 777)]
        );

        // Each layer sends a packet per second.
        let with_overhead: Vec<_> = tester
            .call(|manager, state| manager.bitrate_options(state, 10))
            .options
            .iter()
            .map(|option| option.bitrate)
            .collect();

        assert_eq!(with_overhead, [0, 81, 163, 247, 557, 1497]);
        // The highest temporal layer of the second spatial layer is not being received.
        set_bitrates(&mut tester, [[1, 2, 4], [10, 20, 0], [100, 200, 400]]);
        assert_eq!(
            options(&mut tester),
            [(0, 0, 1), (0, 1, 3), (0, 2, 7), (1, 1, 33), (2, 2, 737)]
        );
        // Neither its lowest one.
        set_bitrates(&mut tester, [[1, 2, 4], [0, 20, 40], [100, 200, 400]]);
        assert_eq!(options(&mut tester).len(), 4);
        set_bitrates(&mut tester, [[1, 0, 0], [0, 0, 0], [0, 0, 0]]);
        assert_eq!(options(&mut tester), [(0, 0, 1)]);

        let mut tester = tester_with(true, VideoLayers::new(1, 1));

        assert_eq!(options(&mut tester), [(0, 0, 1), (0, 1, 3), (1, 1, 30)]);
        assert_eq!(
            tester.call(|manager, state| manager.desired_bitrate(state, 0)),
            700
        );
        // Neither the preferred one can be used nor the higher ones are needed.
        set_bitrates(&mut tester, [[1, 2, 4], [0, 20, 40], [100, 200, 400]]);
        assert_eq!(options(&mut tester), [(0, 0, 1), (0, 1, 3)]);
    }

    #[test]
    fn current_bitrate_option() {
        let mut tester = tester(false);
        let options = tester.call(|manager, state| manager.bitrate_options(state, 0));

        assert_eq!(options.current_option, None);
        assert_eq!(
            tester.call(|manager, state| manager.desired_bitrate(state, 0)),
            777
        );
        tester.call(|manager, state| manager.set_bitrate_option(state, options.options[4]));
        assert_eq!(tester.manager.target_layers(), VideoLayers::new(1, 2));

        let options = tester.call(|manager, state| manager.bitrate_options(state, 0));

        assert_eq!(options.current_option, Some(4));
        // Not available anymore.
        set_bitrates(&mut tester, [[1; 3], [0; 3], [1; 3]]);
        assert_eq!(
            tester
                .call(|manager, state| manager.bitrate_options(state, 0))
                .current_option,
            None
        );
        tester.streams.clear();
        assert_eq!(
            tester.call(|manager, state| manager.desired_bitrate(state, 0)),
            0
        );
    }

    #[test]
    fn can_keep_sending() {
        let mut tester = tester(false);

        tester.set_target(0, 0);
        assert!(!tester.can_keep_sending(), "it waits for a key frame");
        tester.forward(&packet(1, true, 0, 0));
        assert!(tester.can_keep_sending());
        tester.call(|manager, state| manager.resumed(state));
        assert!(!tester.can_keep_sending(), "it waits for another one");
        tester.set_target(2, 2);
        tester.forward(&packet(2, true, 0, 0));
        assert_eq!(tester.manager.current_layers().spatial, Some(2));
        // The lower layers may need a key frame.
        assert!(!tester.can_keep_sending());
    }

    #[test]
    fn cannot_keep_sending_until_the_key_frame_once_stopped() {
        let mut tester = Tester::new(ProducerStreamManager::new_svc(
            params(1, true, VideoLayers::new(0, 2)),
            encoding_context(
                CodecKind::Vp8,
                EncodingContextParams {
                    spatial_layers: 1,
                    temporal_layers: 3,
                    ..Default::default()
                },
            ),
        ));
        let packet = |seq, is_key_frame| {
            let mut payload = vp8(is_key_frame, 0);

            // As libwebrtc does, only key frames have the layer sync bit in the lowest temporal layer.
            if !is_key_frame {
                payload[2] &= !0x20;
            }

            TestPacket {
                codec: CodecKind::Vp8,
                payload,
                ..packet(seq, is_key_frame, 0, 0)
            }
        };

        tester.manager.set_bwe_managed(true);
        tester.streams.get_mut(&SSRCS[0]).unwrap().bitrates = vec![vec![1, 2, 4]];
        tester.set_target(0, 0);
        tester.forward(&packet(1, true));
        assert!(tester.can_keep_sending());
        tester.call(|manager, state| manager.update_target_layers(state, VideoLayers::NONE));
        assert!(!tester.can_keep_sending());
        tester.set_target(0, 0);
        assert!(matches!(
            tester.process(&packet(2, false)),
            ProcessResult::Drop { .. }
        ));
        assert!(!tester.can_keep_sending());
        tester.forward(&packet(3, true));
        assert!(tester.can_keep_sending());
    }
}
