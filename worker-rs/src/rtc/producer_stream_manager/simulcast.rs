//! Manager for several streams, each one being a spatial layer.

use super::{
    is_marker_set, BitrateOption, Common, ConsumerState, Forward, ProcessResult, ProducerStream,
    ProducerStreamManagerEvent, ProducerStreams, SentState,
};
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::consumer_types::VideoLayers;
use crate::rtc::rtp::codecs::{EncodingContext, PayloadDescriptorHandlers};
use crate::rtc::rtp::packet::Packet;
use crate::utils::number::SeqNumber;

const MS_CLASS: &str = "RTC::SimulcastProducerStreamManager";
const PROCESS_FUNC: &str = "ProcessRtpPacket";

/// Once this number of packets of the new stream are received, older ones are not expected.
const MAX_SEQUENCE_NUMBER_GAP: u16 = 100;
/// Maximum delay added to a stream when switching to it. See
/// https://en.wikipedia.org/wiki/Audio-to-video_synchronization#Recommendations
const MAX_EXTRA_OFFSET_MS: i64 = 75;

#[derive(Debug)]
pub(super) struct SimulcastProducerStreamManager {
    /// Its target and current spatial layers are not used.
    encoding_context: EncodingContext,
    target_layers: VideoLayers,
    current_spatial_layer: Option<u8>,
    sync_required: bool,
    /// Spatial layer whose packet can complete the sync, or any of them if `None`.
    spatial_layer_to_sync: Option<u8>,
    /// Stream whose RTP timeline is used to align the other ones.
    ts_reference_spatial_layer: Option<u8>,
    /// Offset between the RTP timelines of the reference stream and ours. It is not 0 once the reference
    /// was given up after sending packets.
    ts_reference_offset: u32,
    /// Offset of the RTP timeline of the current stream.
    ts_offset: u32,
    /// Whether each spatial layer could be switched to in the last Sender Report.
    switchable_spatial_layers: Vec<bool>,
    key_frame_for_ts_offset_requested: bool,
    /// Once any packet is forwarded our RTP timeline is tied to the one of the reference stream.
    last_packet_forwarded_at_us: Option<i64>,
    /// First sequence number of the current stream that was sent, while older ones may arrive.
    first_seq: Option<u16>,
    /// Whether the current spatial layer is not sent anymore while waiting for the switch to other one.
    is_stopped_until_switch: bool,
}

impl SimulcastProducerStreamManager {
    pub(super) fn new(encoding_context: EncodingContext, spatial_layers: usize) -> Self {
        Self {
            encoding_context,
            target_layers: VideoLayers::NONE,
            current_spatial_layer: None,
            sync_required: false,
            spatial_layer_to_sync: None,
            ts_reference_spatial_layer: None,
            ts_reference_offset: 0,
            ts_offset: 0,
            switchable_spatial_layers: vec![true; spatial_layers],
            key_frame_for_ts_offset_requested: false,
            last_packet_forwarded_at_us: None,
            first_seq: None,
            is_stopped_until_switch: false,
        }
    }

    pub(super) fn require_sync(&mut self) {
        self.sync_required = true;
        self.spatial_layer_to_sync = None;
        self.key_frame_for_ts_offset_requested = false;
    }

    pub(super) fn stop_checking_for_old_packets(&mut self) {
        self.first_seq = None;
    }

    pub(super) fn target_layers(&self) -> VideoLayers {
        self.target_layers
    }

    pub(super) fn current_layers(&self) -> VideoLayers {
        VideoLayers {
            spatial: self.current_spatial_layer,
            temporal: self.encoding_context.current_layers().temporal,
        }
    }

    /// `None` if nothing is sent until a key frame.
    pub(super) fn sent_spatial_layer(&self) -> Option<u8> {
        self.current_spatial_layer
            .filter(|_| !self.sync_required && !self.is_stopped_until_switch)
    }

    /// If the timestamp reference dies while other stream is being sent, make the latter the reference, so
    /// that nothing depends on the dead one.
    pub(super) fn handle_dead_stream<S: ProducerStreams>(
        &mut self,
        common: &Common,
        state: ConsumerState<'_, S>,
        mapped_ssrc: u32,
    ) {
        let spatial_layer = common.spatial_layer(mapped_ssrc);

        if spatial_layer.is_some()
            && spatial_layer == self.ts_reference_spatial_layer
            && stream(common, state, spatial_layer).is_some()
            && self.current_spatial_layer.is_some()
        {
            self.use_current_as_ts_reference("ProducerRtpStreamScore");
        }
    }

    fn use_current_as_ts_reference(&mut self, func: &str) {
        if self.current_spatial_layer != self.ts_reference_spatial_layer {
            ms_debug_tag!(
                Simulcast,
                func,
                "TS reference spatial layer {:?} is dead, using current spatial layer {:?} as RTP timestamp reference",
                self.ts_reference_spatial_layer,
                self.current_spatial_layer
            );

            self.ts_reference_spatial_layer = self.current_spatial_layer;
            self.ts_reference_offset = self.ts_offset;
        }
    }

    /// Returns whether any spatial layer can be switched to and it could not before.
    ///
    /// NOTE: The 'abs-capture-time' extension may also make it possible, but it is not noticed until the
    /// next Sender Report.
    pub(super) fn update_switchable_spatial_layers<S: ProducerStreams>(
        &mut self,
        common: &Common,
        state: ConsumerState<'_, S>,
    ) -> bool {
        let mut became_switchable = false;

        for index in 0..self.switchable_spatial_layers.len() {
            let is_switchable = self.can_switch_to(common, state, index as u8);

            became_switchable |= is_switchable && !self.switchable_spatial_layers[index];
            self.switchable_spatial_layers[index] = is_switchable;
        }

        became_switchable
    }

    pub(super) fn bitrate_options<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
        packet_overhead: usize,
    ) -> Vec<BitrateOption> {
        // NOTE: Each stream has a single spatial layer.
        common.bitrate_options(
            self.usable_spatial_layers(common, state),
            |spatial| stream(common, state, Some(spatial)).map_or(0, S::Stream::temporal_layers),
            |spatial, temporal| {
                stream(common, state, Some(spatial)).map_or(0, |stream| {
                    stream.temporal_layer_bitrate(state.now_us, 0, temporal)
                })
            },
            |spatial, temporal| {
                stream(common, state, Some(spatial)).map_or(0, |stream| {
                    stream.sent_bitrate(state.now_us, 0..=0, 0..=temporal, packet_overhead)
                })
            },
        )
    }

    pub(super) fn best_layers<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
    ) -> VideoLayers {
        // NOTE: The layers of the stream and the ones of the context come from different RTP parameters.
        common.best_layers(self.usable_spatial_layers(common, state), |spatial| {
            stream(common, state, Some(spatial))
                .map_or(0, S::Stream::temporal_layers)
                .min(self.encoding_context.temporal_layers())
        })
    }

    /// Spatial layers of alive streams that can be switched to.
    fn usable_spatial_layers<'a, S: ProducerStreams>(
        &'a self,
        common: &'a Common,
        state: ConsumerState<'a, S>,
    ) -> impl Iterator<Item = u8> + 'a {
        (0..self.switchable_spatial_layers.len() as u8).filter(move |spatial_layer| {
            stream(common, state, Some(*spatial_layer)).is_some_and(|stream| stream.score() > 0)
                && self.can_switch_to(common, state, *spatial_layer)
        })
    }

    pub(super) fn request_key_frame<S: ProducerStreams>(
        &self,
        common: &mut Common,
        state: ConsumerState<'_, S>,
    ) {
        self.request_key_frame_for_target_spatial_layer(common, state);

        if self.current_spatial_layer != self.target_layers.spatial && !self.is_stopped_until_switch
        {
            self.request_key_frame_for_current_spatial_layer(common, state);
        }
    }

    pub(super) fn request_key_frame_for_target_spatial_layer<S: ProducerStreams>(
        &self,
        common: &mut Common,
        state: ConsumerState<'_, S>,
    ) {
        request_key_frame_for(common, state, self.target_layers.spatial);
    }

    pub(super) fn request_key_frame_for_current_spatial_layer<S: ProducerStreams>(
        &self,
        common: &mut Common,
        state: ConsumerState<'_, S>,
    ) {
        request_key_frame_for(common, state, self.current_spatial_layer);
    }

    pub(super) fn update_target_layers<S: ProducerStreams>(
        &mut self,
        common: &mut Common,
        state: ConsumerState<'_, S>,
        layers: VideoLayers,
    ) {
        // Nothing was sent, so there is no RTP timeline to keep.
        if layers.spatial.is_some() && self.last_packet_forwarded_at_us.is_none() {
            self.ts_reference_spatial_layer = layers.spatial;
            self.ts_reference_offset = 0;
        }

        if layers.spatial != self.target_layers.spatial {
            common
                .events
                .push_back(ProducerStreamManagerEvent::ClearRetransmissionBuffer);
        }

        ms_debug_tag!(
            Simulcast,
            "UpdateTargetLayers",
            "target layers changed [spatial:{:?}, temporal:{:?}]",
            layers.spatial,
            layers.temporal
        );

        if layers.spatial.is_none() {
            self.target_layers = VideoLayers::NONE;
            self.current_spatial_layer = None;
            self.is_stopped_until_switch = false;
            self.encoding_context.set_target_temporal_layer(None);
            self.encoding_context.set_current_temporal_layer(None);
            common
                .events
                .push_back(ProducerStreamManagerEvent::LayersChanged);

            return;
        }

        self.target_layers = layers;

        if layers.spatial == self.current_spatial_layer {
            self.encoding_context
                .set_target_temporal_layer(layers.temporal);

            // The next frames depend on the ones that were not sent.
            if std::mem::take(&mut self.is_stopped_until_switch) {
                self.require_sync();
                self.request_key_frame_for_target_spatial_layer(common, state);
            }
        } else {
            self.request_key_frame_for_target_spatial_layer(common, state);
        }
    }

    /// Bitrate of the current spatial layer if it is being sent just until the switch to a lower one.
    pub(super) fn bitrate_until_switch<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
        packet_overhead: usize,
    ) -> Option<i64> {
        if self.is_stopped_until_switch || self.target_layers.spatial >= self.current_spatial_layer
        {
            return None;
        }

        let temporal_layer = self.encoding_context.current_layers().temporal?;

        stream(common, state, self.current_spatial_layer).map(|stream| {
            stream.sent_bitrate(state.now_us, 0..=0, 0..=temporal_layer, packet_overhead)
        })
    }

    pub(super) fn stop_until_switch(&mut self) {
        self.is_stopped_until_switch = true;
    }

    /// Whether the layer is neither the current one nor the one to switch to. `None` if it is unknown.
    pub(super) fn ignores_layer(&self, spatial_layer: Option<u8>) -> bool {
        spatial_layer.is_none()
            || (spatial_layer != self.current_spatial_layer
                && (self.target_layers.temporal.is_none()
                    || spatial_layer != self.target_layers.spatial))
    }

    pub(super) fn process<S: ProducerStreams>(
        &mut self,
        common: &mut Common,
        state: ConsumerState<'_, S>,
        packet: &mut Packet,
        handlers: &PayloadDescriptorHandlers,
        sent: SentState,
    ) -> ProcessResult {
        let spatial_layer = common.spatial_layer(packet.ssrc());

        if self.ignores_layer(spatial_layer) {
            return ProcessResult::SilentDrop;
        }

        let is_current = spatial_layer == self.current_spatial_layer;

        if self.target_layers.temporal.is_none() || (is_current && self.is_stopped_until_switch) {
            return ProcessResult::DROP;
        }

        let seq = packet.sequence_number();
        let is_key_frame = handlers.is_key_frame();
        let must_wait_for_key_frame = common.params.key_frame_supported && !is_key_frame;
        let is_switch = !is_current;

        if is_switch {
            if must_wait_for_key_frame {
                return ProcessResult::Buffer;
            }

            self.sync_required = true;
            self.spatial_layer_to_sync = spatial_layer;
        }

        if self.sync_required && must_wait_for_key_frame {
            return ProcessResult::Buffer;
        }

        // Do not send packets with just padding.
        if !packet.has_payload() {
            return if is_current {
                ProcessResult::DROP
            } else {
                ProcessResult::SilentDrop
            };
        }

        let mut sync_seq = None;

        if self.sync_required
            && (self.spatial_layer_to_sync.is_none() || self.spatial_layer_to_sync == spatial_layer)
        {
            if is_key_frame {
                ms_debug_tag!(
                    Simulcast,
                    PROCESS_FUNC,
                    "sync key frame received [ssrc:{}, seq:{seq}, ts:{}]",
                    packet.ssrc(),
                    packet.timestamp()
                );
            }

            let Some(ts_offset) = self.sync_timestamp(
                common,
                state,
                spatial_layer,
                packet.timestamp(),
                sent,
                is_switch,
                is_key_frame,
            ) else {
                return ProcessResult::SilentDrop;
            };

            self.ts_offset = ts_offset;
            // If the previous frame was not completely sent, skip a sequence number to tell it to
            // libwebrtc. See https://github.com/versatica/mediasoup/issues/408.
            sync_seq = Some(seq.wrapping_sub(if sent.last_packet_has_marker { 1 } else { 2 }));
            self.encoding_context.sync_required();
            self.sync_required = false;
            self.spatial_layer_to_sync = None;
            self.key_frame_for_ts_offset_requested = false;
        }

        // Drop packets of the current stream that are previous to the switch to it.
        if let Some(first_seq) = self.first_seq.filter(|_| !is_switch) {
            if seq.is_lower_than(first_seq) {
                return ProcessResult::Drop {
                    sync_seq,
                    temporal_layer_changed: false,
                };
            }

            if seq.is_higher_than(first_seq.wrapping_add(MAX_SEQUENCE_NUMBER_GAP)) {
                self.first_seq = None;
            }
        }

        let previous_temporal_layer = self.encoding_context.current_layers().temporal;

        if is_switch {
            self.current_spatial_layer = spatial_layer;
            self.is_stopped_until_switch = false;
            self.first_seq = Some(seq);

            if self.can_give_up_ts_reference(common, state) {
                self.use_current_as_ts_reference(PROCESS_FUNC);
            }

            self.encoding_context
                .set_target_temporal_layer(self.target_layers.temporal);
            self.encoding_context
                .set_current_temporal_layer(Some(handlers.temporal_layer()));
        }

        let processed = match handlers.process(&mut self.encoding_context, packet) {
            Some(processed) => processed,
            // The packet of a switch is always sent.
            None if is_switch => Default::default(),
            None => {
                return ProcessResult::Drop {
                    sync_seq,
                    temporal_layer_changed: false,
                }
            }
        };

        self.last_packet_forwarded_at_us = Some(state.now_us);

        ProcessResult::Forward(Forward {
            sync_seq,
            ts_offset: self.ts_offset,
            marker: is_marker_set(packet, processed),
            spatial_layer_switched: is_switch,
            temporal_layer_changed: !is_switch
                && self.encoding_context.current_layers().temporal != previous_temporal_layer,
            send_buffered_packets: sync_seq.is_some() && is_key_frame,
            encoder: processed.encoder,
        })
    }

    /// Offset for the RTP timestamps of the given layer, whose first packet to be sent is the given one.
    /// `None` if the packet must be discarded.
    #[allow(clippy::too_many_arguments)]
    fn sync_timestamp<S: ProducerStreams>(
        &mut self,
        common: &mut Common,
        state: ConsumerState<'_, S>,
        spatial_layer: Option<u8>,
        timestamp: u32,
        sent: SentState,
        is_switch: bool,
        is_key_frame: bool,
    ) -> Option<u32> {
        let clock_rate = i64::from(sent.clock_rate);
        let mut ts_offset = if spatial_layer == self.ts_reference_spatial_layer {
            self.ts_reference_offset
        }
        // Align it according to the capture instants.
        // NOTE: It may not be the target layer if the current one is waiting for a sync.
        else if let Some(offset) = stream(common, state, spatial_layer)
            .and_then(|stream| self.timestamp_offset(common, state, stream, timestamp))
        {
            offset.wrapping_add(self.ts_reference_offset)
        }
        // The reference is dead, so make this stream the new one. Its RTP timeline goes on after the last
        // sent packet as much time as elapsed since then, which is the best guess.
        else if self.can_give_up_ts_reference(common, state) {
            ms_debug_tag!(
                Simulcast,
                PROCESS_FUNC,
                "TS reference spatial layer {:?} is dead and spatial layer {spatial_layer:?} cannot be aligned to it, using the latter as RTP timestamp reference",
                self.ts_reference_spatial_layer
            );

            let elapsed_us = self
                .last_packet_forwarded_at_us
                .map_or(0, |at_us| state.now_us - at_us);
            // NOTE: A higher one would look like a jump backwards.
            let elapsed_ts = (elapsed_us.saturating_mul(clock_rate) / 1_000_000)
                .clamp(1, i64::from(i32::MAX)) as u32;

            self.ts_reference_spatial_layer = spatial_layer;
            self.ts_reference_offset = timestamp
                .wrapping_sub(sent.max_packet_ts)
                .wrapping_sub(elapsed_ts);
            self.ts_reference_offset
        }
        // The reference is alive but some Sender Report is missing, so wait for it.
        else {
            ms_debug_tag!(
                Simulcast,
                PROCESS_FUNC,
                "cannot tell yet the capture instant of spatial layer {spatial_layer:?} or the one of the TS reference spatial layer {:?}, discarding packet",
                self.ts_reference_spatial_layer
            );

            if is_key_frame {
                self.request_key_frame(common, state);
            }

            // Keep sending the current layer meanwhile, unless it is the one waiting for the sync.
            if is_switch {
                self.sync_required = false;
                self.spatial_layer_to_sync = None;
            }

            return None;
        };

        // The timestamp may not be higher than the last one sent. If so, add the minimum offset that makes
        // it higher during the whole life of the stream.
        let sent_timestamp = timestamp.wrapping_sub(ts_offset);

        if is_switch
            && self.last_packet_forwarded_at_us.is_some()
            && !sent_timestamp.is_higher_than(sent.max_packet_ts)
        {
            let extra_offset = sent
                .max_packet_ts
                .wrapping_sub(sent_timestamp)
                .wrapping_add(1);

            if i64::from(extra_offset) > MAX_EXTRA_OFFSET_MS * clock_rate / 1000 {
                if !self.key_frame_for_ts_offset_requested {
                    ms_warn_tag!(
                        Simulcast,
                        PROCESS_FUNC,
                        "cannot switch stream due to too high RTP timestamp extra offset needed ({extra_offset}), requesting keyframe"
                    );

                    self.request_key_frame_for_target_spatial_layer(common, state);
                    self.key_frame_for_ts_offset_requested = true;
                    self.sync_required = false;
                    self.spatial_layer_to_sync = None;

                    return None;
                }

                // Give up on the capture instant but not on the RTP timeline.
                ms_warn_tag!(
                    Simulcast,
                    PROCESS_FUNC,
                    "giving up on proper stream switching after got a requested keyframe for which still too high RTP timestamp extra offset is needed ({extra_offset}), applying it anyway"
                );
            }

            ts_offset = ts_offset.wrapping_sub(extra_offset);
        }

        Some(ts_offset)
    }

    /// Whether the RTP timeline of the layer can be kept if it is sent.
    fn can_switch_to<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
        spatial_layer: u8,
    ) -> bool {
        let Some(stream) = stream(common, state, Some(spatial_layer)) else {
            return false;
        };

        self.last_packet_forwarded_at_us.is_none()
            || self.ts_reference_spatial_layer == Some(spatial_layer)
            || self
                .timestamp_offset(common, state, stream, stream.max_packet_ts())
                .is_some()
            || self.can_give_up_ts_reference(common, state)
    }

    /// Whether the timestamp reference is dead, so its capture instants cannot be relied on.
    fn can_give_up_ts_reference<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
    ) -> bool {
        stream(common, state, self.ts_reference_spatial_layer)
            .is_none_or(|stream| stream.score() == 0)
    }

    /// Offset between the RTP timelines of the given stream and the timestamp reference, according to the
    /// instants in which the given timestamp and the highest one of the latter were captured. `None` if
    /// they are unknown.
    fn timestamp_offset<S: ProducerStreams>(
        &self,
        common: &Common,
        state: ConsumerState<'_, S>,
        stream_to_align: &S::Stream,
        timestamp: u32,
    ) -> Option<u32> {
        let reference = stream(common, state, self.ts_reference_spatial_layer)?;
        let reference_ts = reference.max_packet_ts();
        // NOTE: Both instants must come from the same source.
        let (reference_capture_at_us, capture_at_us) = reference
            .remote_capture_at_us_from_abs_capture_time(reference_ts)
            .zip(stream_to_align.remote_capture_at_us_from_abs_capture_time(timestamp))
            .or_else(|| {
                reference
                    .remote_capture_at_us_from_sender_report(reference_ts)
                    .zip(stream_to_align.remote_capture_at_us_from_sender_report(timestamp))
            })?;
        // They may be too far to be aligned.
        let diff_ts = capture_at_us
            .checked_sub(reference_capture_at_us)?
            .checked_mul(i64::from(stream_to_align.clock_rate()))?
            / 1_000_000;

        Some(
            timestamp
                .wrapping_sub(diff_ts as u32)
                .wrapping_sub(reference_ts),
        )
    }
}

/// Stream of the given spatial layer.
fn stream<'a, S: ProducerStreams>(
    common: &Common,
    state: ConsumerState<'a, S>,
    spatial_layer: Option<u8>,
) -> Option<&'a S::Stream> {
    state.streams.stream(common.mapped_ssrc(spatial_layer?)?)
}

fn request_key_frame_for<S: ProducerStreams>(
    common: &mut Common,
    state: ConsumerState<'_, S>,
    spatial_layer: Option<u8>,
) {
    let ssrc = spatial_layer
        .and_then(|layer| common.mapped_ssrc(layer))
        .filter(|ssrc| state.streams.stream(*ssrc).is_some());

    if let Some(ssrc) = ssrc {
        common
            .events
            .push_back(ProducerStreamManagerEvent::KeyFrameRequested(ssrc));
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::*;
    use super::super::ProducerStreamManagerEvent::*;
    use super::super::*;
    use crate::rtc::rtp::codecs::{CodecKind, EncodingContextParams};

    fn tester_with(streams: usize, key_frame_supported: bool, preferred: VideoLayers) -> Tester {
        let mut tester = Tester::new(ProducerStreamManager::new_simulcast(
            params(streams, key_frame_supported, preferred),
            encoding_context(
                CodecKind::Vp8,
                EncodingContextParams {
                    spatial_layers: streams as u8,
                    temporal_layers: 3,
                    simulcast: true,
                    ..Default::default()
                },
            ),
        ));

        tester.manager.set_bwe_managed(true);
        tester
    }

    fn tester(key_frame_supported: bool) -> Tester {
        tester_with(2, key_frame_supported, VideoLayers::new(1, 0))
    }

    fn packet(spatial_layer: usize, seq: u16, timestamp: u32) -> TestPacket {
        TestPacket {
            ssrc: SSRCS[spatial_layer],
            seq,
            timestamp,
            marker: false,
            codec: CodecKind::Vp8,
            payload: vp8(false, 0),
            dependency_descriptor: None,
        }
    }

    fn key_frame(spatial_layer: usize, seq: u16, timestamp: u32) -> TestPacket {
        TestPacket {
            payload: vp8(true, 0),
            ..packet(spatial_layer, seq, timestamp)
        }
    }

    impl Tester {
        fn stream(&mut self, spatial_layer: usize) -> &mut TestStream {
            self.streams.get_mut(&SSRCS[spatial_layer]).unwrap()
        }

        /// Sets the Sender Report and the highest RTP timestamp.
        fn sender_report(&mut self, spatial_layer: usize, timestamp: u32, capture_at_ms: i64) {
            let stream = self.stream(spatial_layer);

            stream.sender_report = Some((timestamp, capture_at_ms * 1000));
            stream.max_packet_ts = timestamp;
        }

        fn set_score(&mut self, spatial_layer: usize, score: u8) {
            let previous = std::mem::replace(&mut self.stream(spatial_layer).score, score);

            self.call(|manager, state| {
                manager.producer_rtp_stream_score(state, SSRCS[spatial_layer], score, previous);
            });
        }

        fn rtcp_sender_report(&mut self, first: bool) {
            self.call(|manager, state| manager.producer_rtcp_sender_report(state, first));
        }

        fn current_spatial(&self) -> Option<u8> {
            self.manager.current_layers().spatial
        }

        fn target_spatial(&self) -> Option<u8> {
            self.manager.target_layers().spatial
        }

        /// Timestamp of the packet once sent, which must complete a switch.
        fn switch(&mut self, packet: &TestPacket) -> u32 {
            let forward = self.forward(packet);

            assert!(forward.spatial_layer_switched);

            packet.timestamp.wrapping_sub(forward.ts_offset)
        }
    }

    #[test]
    fn layers_and_key_frames() {
        let mut tester = tester_with(3, true, VideoLayers::new(2, 2));

        assert_eq!(
            tester.process(&key_frame(0, 1, 1000)),
            ProcessResult::SilentDrop,
            "no target layers"
        );
        tester.sender_report(0, 1000, 1000);
        tester.sender_report(1, 1000, 1000);
        tester.set_target(0, 0);
        assert_eq!(
            tester.events(),
            [ClearRetransmissionBuffer, KeyFrameRequested(SSRCS[0])]
        );
        assert_eq!(tester.process(&packet(0, 1, 1000)), ProcessResult::Buffer);
        assert_eq!(
            tester.process(&key_frame(1, 1, 1000)),
            ProcessResult::SilentDrop
        );
        assert_eq!(
            tester.forward(&key_frame(0, 100, 1000)),
            Forward {
                sync_seq: Some(98),
                spatial_layer_switched: true,
                send_buffered_packets: true,
                ..Default::default()
            }
        );
        assert_eq!(tester.manager.current_layers(), VideoLayers::new(0, 0));
        assert_eq!(tester.forward(&packet(0, 101, 1000)), Forward::default());

        // Switch to other stream.
        tester.set_target(1, 0);
        assert_eq!(tester.current_spatial(), Some(0));
        assert_eq!(tester.process(&packet(1, 1, 1000)), ProcessResult::Buffer);
        assert_eq!(tester.forward(&packet(0, 102, 1000)), Forward::default());
        tester.sent.last_packet_has_marker = true;

        let forward = tester.forward(&key_frame(1, 2, 10_000));

        assert_eq!(forward.sync_seq, Some(1));
        assert!(forward.spatial_layer_switched && forward.send_buffered_packets);
        assert_eq!(tester.current_spatial(), Some(1));
        assert_eq!(
            tester.process(&packet(0, 103, 1000)),
            ProcessResult::SilentDrop
        );
        // Previous to the switch, until there are enough newer packets.
        assert_eq!(tester.process(&packet(1, 1, 1000)), ProcessResult::DROP);
        tester.forward(&packet(1, 103, 10_000));
        tester.forward(&packet(1, 1, 10_000));

        // Packets without payload.
        for (layer, expected) in [(0, ProcessResult::SilentDrop), (1, ProcessResult::DROP)] {
            let without_payload = TestPacket {
                payload: vec![],
                ..packet(layer, 104, 1000)
            };

            assert_eq!(tester.process(&without_payload), expected);
        }

        assert_eq!(
            tester.process(&TestPacket {
                ssrc: 1,
                ..packet(0, 1, 1)
            }),
            ProcessResult::SilentDrop
        );
    }

    #[test]
    fn temporal_layers() {
        let mut tester = tester(false);

        tester.set_target(0, 0);
        assert!(tester.forward(&packet(0, 1, 1000)).spatial_layer_switched);

        let higher = |seq| TestPacket {
            payload: vp8(false, 1),
            ..packet(0, seq, 1000)
        };

        assert_eq!(tester.process(&higher(2)), ProcessResult::DROP);
        tester.set_target(0, 1);
        assert!(tester.forward(&higher(3)).temporal_layer_changed);
        assert_eq!(tester.manager.current_layers(), VideoLayers::new(0, 1));
        assert!(!tester.forward(&higher(4)).temporal_layer_changed);
    }

    #[test]
    fn sync_after_connection_or_resume() {
        for f in [
            ProducerStreamManager::transport_connected,
            ProducerStreamManager::resumed,
        ] {
            let mut tester = tester(false);

            tester.set_target(0, 0);
            tester.forward(&packet(0, 1, 1000));
            assert_eq!(tester.forward(&packet(0, 2, 1000)).sync_seq, None);
            tester.call(f);
            assert_eq!(tester.forward(&packet(0, 3, 1000)).sync_seq, Some(1));
        }
    }

    #[test]
    fn disconnection_and_pause() {
        for (f, bitrate_change) in [
            (
                ProducerStreamManager::transport_disconnected::<_> as fn(&mut _, State<'_>),
                false,
            ),
            (ProducerStreamManager::paused::<_>, true),
        ] {
            let mut tester = tester(false);

            tester.set_target(0, 0);
            tester.forward(&packet(0, 1, 1000));
            assert!(tester.manager.is_packet_for_current_stream(SSRCS[0]));
            assert!(!tester.manager.is_packet_for_current_stream(SSRCS[1]));
            tester.events();
            tester.call(f);
            assert_eq!(tester.manager.target_layers(), VideoLayers::NONE);
            assert_eq!(tester.manager.current_layers(), VideoLayers::NONE);
            assert_eq!(
                tester.process(&packet(0, 2, 1000)),
                ProcessResult::SilentDrop
            );
            assert!(!tester.manager.is_packet_for_current_stream(SSRCS[0]));

            let mut expected = vec![ClearRetransmissionBuffer, LayersChanged];

            expected.extend(bitrate_change.then_some(NeedBitrateChange));
            assert_eq!(tester.events(), expected);
        }
    }

    #[test]
    fn target_layers_without_bwe() {
        let mut tester = tester(true);

        tester.is_active = false;
        tester.manager.set_bwe_managed(false);
        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.target_spatial(), None);
        tester.is_active = true;
        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.manager.target_layers(), VideoLayers::new(1, 0));
        assert_eq!(tester.best_layers(), None);
        tester.call(|manager, state| manager.paused(state));
        assert_eq!(tester.target_spatial(), None);
        tester.call(|manager, state| manager.resumed(state));
        assert_eq!(tester.target_spatial(), Some(1));
        tester.set_score(1, 0);
        assert_eq!(tester.target_spatial(), Some(0));
        tester.set_score(0, 0);
        assert_eq!(tester.target_spatial(), None);
        assert!(!tester.events().contains(&NeedBitrateChange));
    }

    #[test]
    fn target_layers_with_bwe() {
        let mut tester = tester(true);

        tester.call(|manager, state| manager.transport_connected(state));
        assert_eq!(tester.events(), []);
        tester.call(|manager, state| manager.resumed(state));
        assert_eq!(tester.events(), [NeedBitrateChange]);
        assert_eq!(tester.target_spatial(), None);
        // The new stream is the target one, so request its key frame.
        tester.streams.remove(&SSRCS[1]);
        tester.set_target(1, 0);
        assert_eq!(tester.events(), [ClearRetransmissionBuffer]);
        tester.streams.insert(SSRCS[1], TestStream::default());
        tester.call(|manager, state| manager.producer_new_rtp_stream(state, SSRCS[1]));
        assert_eq!(tester.events(), [Score, KeyFrameRequested(SSRCS[1])]);
    }

    #[test]
    fn key_frame_requests() {
        let mut tester = tester(false);

        tester.set_target(0, 0);
        tester.forward(&packet(0, 1, 1000));
        tester.set_target(1, 0);
        assert_eq!(tester.manager.current_mapped_ssrc(), Some(SSRCS[0]));
        assert_eq!(tester.manager.target_mapped_ssrc(), Some(SSRCS[1]));
        tester.events();
        tester.call(|manager, state| manager.request_key_frame(state));
        assert_eq!(
            tester.events(),
            [KeyFrameRequested(SSRCS[1]), KeyFrameRequested(SSRCS[0])]
        );
        tester.call(|manager, state| manager.request_key_frame_for_current_spatial_layer(state));
        assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[0])]);
    }

    /// Sends the highest layer once the lowest one was chosen.
    fn tester_switching_down() -> Tester {
        let mut tester = tester(true);

        tester.stream(0).bitrates = vec![vec![1]];
        tester.stream(1).bitrates = vec![vec![10]];
        tester.sender_report(0, 1000, 1000);
        tester.sender_report(1, 1000, 1000);
        tester.set_target(1, 0);
        assert!(
            tester
                .forward(&key_frame(1, 1, 1000))
                .spatial_layer_switched
        );
        assert_eq!(bitrate_until_switch(&mut tester), None);
        tester.set_target(0, 0);
        tester.events();

        tester
    }

    fn bitrate_until_switch(tester: &mut Tester) -> Option<i64> {
        tester.call(|manager, state| manager.bitrate_until_switch(state, 0))
    }

    #[test]
    fn stop_until_switch() {
        let mut tester = tester_switching_down();

        assert_eq!(bitrate_until_switch(&mut tester), Some(10));
        tester.forward(&packet(1, 2, 2000));
        tester.manager.stop_until_switch();
        assert_eq!(bitrate_until_switch(&mut tester), None);
        // It must be told to the manager of sequence numbers.
        assert_eq!(tester.process(&packet(1, 3, 3000)), ProcessResult::DROP);
        assert_eq!(tester.process(&key_frame(1, 4, 4000)), ProcessResult::DROP);
        // There is no need for a key frame of the one that is not sent.
        tester.call(|manager, state| manager.request_key_frame(state));
        assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[0])]);
        tester.switch(&key_frame(0, 1, 5000));
        tester.forward(&packet(0, 2, 6000));
        // It only lasts until the switch.
        tester.set_target(1, 0);
        tester.switch(&key_frame(1, 7, 7000));
        tester.forward(&packet(1, 8, 8000));
    }

    #[test]
    fn stopped_layer_is_chosen_again() {
        let mut tester = tester_switching_down();

        tester.manager.stop_until_switch();
        assert_eq!(tester.process(&packet(1, 2, 2000)), ProcessResult::DROP);
        tester.set_target(1, 0);
        assert!(tester.events().contains(&KeyFrameRequested(SSRCS[1])));
        assert_eq!(tester.process(&packet(1, 3, 3000)), ProcessResult::Buffer);
        assert!(tester.forward(&key_frame(1, 4, 4000)).sync_seq.is_some());
        tester.forward(&packet(1, 5, 5000));
    }

    #[test]
    fn streams_are_aligned_by_capture_instant() {
        let mut tester = tester(true);

        tester.manager.set_bwe_managed(false);
        tester.set_target(0, 0);
        assert_eq!(tester.switch(&key_frame(0, 1, 1000)), 1000);
        // The capture instants are unknown, so the preferred layer cannot be used.
        tester.set_score(1, 0);
        tester.set_score(1, 10);
        assert_eq!(tester.target_spatial(), Some(0));
        tester.sender_report(0, 1000, 1000);
        tester.rtcp_sender_report(true);
        assert_eq!(tester.target_spatial(), Some(0));
        // Its RTP timeline goes 500 ms ahead.
        tester.sender_report(1, 1000, 500);
        tester.rtcp_sender_report(true);
        assert_eq!(tester.target_spatial(), Some(1));

        let forward = tester.forward(&key_frame(1, 100, 91_000));

        assert!(forward.spatial_layer_switched);
        assert_eq!(forward.ts_offset, 45_000);
        assert_eq!(tester.forward(&packet(1, 101, 92_000)).ts_offset, 45_000);
    }

    #[test]
    fn capture_instants_too_far() {
        let mut tester = tester(true);

        tester.set_target(0, 0);
        tester.switch(&key_frame(0, 1, 1000));
        tester.sender_report(0, 1000, 1000);
        tester.sender_report(1, 1000, 4_000_000_000_000);
        assert_eq!(tester.best_layers(), None);
        tester.stream(1).sender_report = Some((1000, i64::MIN));
        assert_eq!(tester.best_layers(), None);
    }

    #[test]
    fn abs_capture_time_is_preferred_if_both_have_it() {
        for (both, expected) in [(true, 18_000), (false, 45_000)] {
            let mut tester = tester(false);

            tester.sender_report(0, 90_000, 1000);
            tester.sender_report(1, 135_000, 1000);
            tester.stream(1).abs_capture_time = Some((108_000, 1_000_000));

            if both {
                tester.stream(0).abs_capture_time = Some((90_000, 1_000_000));
            }

            tester.set_target(0, 0);
            tester.switch(&packet(0, 1, 90_000));
            tester.set_target(1, 0);
            assert_eq!(tester.forward(&packet(1, 100, 144_000)).ts_offset, expected);
        }
    }

    #[test]
    fn packets_are_discarded_until_they_can_be_aligned() {
        let mut tester = tester(true);

        tester.set_target(0, 0);
        tester.switch(&key_frame(0, 1, 1000));
        tester.set_target(1, 0);
        tester.events();
        assert_eq!(
            tester.process(&key_frame(1, 1, 55_000)),
            ProcessResult::SilentDrop
        );
        assert_eq!(
            tester.events(),
            [KeyFrameRequested(SSRCS[1]), KeyFrameRequested(SSRCS[0])]
        );
        // The current layer is sent meanwhile without waiting for a key frame.
        assert_eq!(tester.forward(&packet(0, 2, 1000)), Forward::default());
        tester.sender_report(0, 1000, 1000);
        tester.sender_report(1, 1000, 500);
        assert_eq!(tester.switch(&key_frame(1, 2, 55_000)), 10_000);

        // Same if the unknown capture instant is the one of the layer that others are aligned to.
        let mut tester = self::tester(true);

        tester.set_target(0, 0);
        tester.switch(&key_frame(0, 1, 1000));
        tester.sender_report(1, 1000, 500);
        assert_eq!(tester.best_layers(), None);
        tester.set_target(1, 0);
        assert_eq!(
            tester.process(&key_frame(1, 1, 55_000)),
            ProcessResult::SilentDrop
        );
        assert_eq!(tester.forward(&packet(0, 2, 1000)), Forward::default());

        // No key frames are requested if the packet is not one.
        let mut tester = self::tester(false);

        tester.set_target(0, 0);
        tester.switch(&packet(0, 1, 1000));
        tester.set_target(1, 0);
        tester.events();
        assert_eq!(
            tester.process(&packet(1, 1, 55_000)),
            ProcessResult::SilentDrop
        );
        assert_eq!(tester.events(), []);
    }

    #[test]
    fn sender_reports_that_change_nothing_are_ignored() {
        let mut tester = tester(false);

        tester.sender_report(0, 90_000, 20_000);
        tester.sender_report(1, 135_000, 20_000);
        tester.set_target(0, 0);
        tester.switch(&packet(0, 1, 90_000));
        tester.events();
        tester.rtcp_sender_report(false);
        assert_eq!(tester.events(), []);
        tester.rtcp_sender_report(true);
        assert_eq!(tester.events(), [NeedBitrateChange]);
        // The layer cannot be used and then it can again.
        let sender_report = tester.stream(1).sender_report.take();

        tester.rtcp_sender_report(false);
        assert_eq!(tester.events(), []);
        tester.stream(1).sender_report = sender_report;
        tester.rtcp_sender_report(false);
        assert_eq!(tester.events(), [NeedBitrateChange]);
    }

    /// The RTP timeline of the second stream goes 45000 ticks ahead of the first one.
    fn aligned_tester() -> Tester {
        let mut tester = tester_with(3, false, VideoLayers::new(1, 0));

        tester.sender_report(0, 90_000, 1000);
        tester.sender_report(1, 135_000, 1000);
        tester.sender_report(2, 180_000, 1000);
        tester.set_target(0, 0);
        assert_eq!(tester.switch(&packet(0, 1, 90_000)), 90_000);
        tester
    }

    #[test]
    fn timestamps_always_increase() {
        // Captured at the same instant.
        let mut tester = aligned_tester();

        tester.set_target(1, 0);
        assert_eq!(tester.switch(&packet(1, 100, 135_000)), 90_001);
        assert_eq!(tester.forward(&packet(1, 101, 138_000)).ts_offset, 44_999);

        // Across a wrap, 10 ms before.
        let mut tester = self::tester(false);

        tester.sender_report(0, 100, 1000);
        tester.sender_report(1, 45_100, 1000);
        tester.set_target(0, 0);
        assert_eq!(tester.switch(&packet(0, 1, 100)), 100);
        tester.set_target(1, 0);
        assert_eq!(tester.switch(&packet(1, 100, 45_100 - 900)), 101);
    }

    #[test]
    fn too_high_extra_offset() {
        let mut tester = aligned_tester();

        tester.set_target(1, 0);
        tester.events();
        // 100 ms before.
        assert_eq!(
            tester.process(&packet(1, 100, 135_000 - 9000)),
            ProcessResult::SilentDrop
        );
        assert_eq!(tester.events(), [KeyFrameRequested(SSRCS[1])]);
        assert_eq!(tester.current_spatial(), Some(0));
        // It is applied anyway once the requested key frame arrives.
        assert_eq!(tester.switch(&packet(1, 101, 135_000 - 9000)), 90_001);
        assert_eq!(tester.events(), []);
    }

    #[test]
    fn first_packet_has_no_extra_offset() {
        let mut tester = tester(false);

        tester.set_target(0, 0);
        assert_eq!(tester.switch(&packet(0, 1, 3_000_000_000)), 3_000_000_000);
    }

    #[test]
    fn dead_timestamp_reference_that_cannot_be_aligned_to() {
        let mut tester = tester(false);

        tester.manager.set_bwe_managed(false);
        tester.set_target(0, 0);
        tester.switch(&packet(0, 1, 90_000));
        tester.set_score(0, 0);
        assert_eq!(tester.target_spatial(), Some(1));
        tester.now_us += 2_000_000;
        assert_eq!(tester.switch(&packet(1, 100, 144_000)), 90_000 + 180_000);

        let forward = tester.forward(&packet(1, 101, 147_000));

        assert_eq!(147_000u32.wrapping_sub(forward.ts_offset), 273_000);
        // It is the reference now, so it can be left and used again.
        tester.set_target(0, 0);
        tester.set_target(1, 0);
        assert_eq!(tester.best_layers(), None);
    }

    #[test]
    fn timestamp_reference_dies_while_other_stream_is_sent() {
        let mut tester = aligned_tester();

        tester.set_target(1, 0);
        tester.switch(&packet(1, 100, 144_000));
        // It cannot be aligned to anymore.
        tester.stream(0).sender_report = None;
        tester.set_score(0, 0);
        assert_eq!(tester.target_spatial(), Some(1));
        assert_eq!(tester.forward(&packet(1, 101, 147_600)).ts_offset, 45_000);
        // Other stream is aligned to the current one.
        tester.sender_report(1, 147_600, 1140);
        tester.set_target(2, 0);
        assert_eq!(tester.forward(&packet(2, 200, 198_000)).ts_offset, 90_000);
    }

    #[test]
    fn new_stream_replaces_a_dead_timestamp_reference() {
        let mut tester = aligned_tester();

        tester.manager.set_bwe_managed(false);
        tester.set_score(0, 0);
        assert_eq!(tester.target_spatial(), Some(1));
        // It could still be aligned to.
        assert_eq!(tester.forward(&packet(1, 100, 144_000)).ts_offset, 45_000);
        tester.stream(0).sender_report = None;
        tester.set_target(2, 0);
        assert_eq!(tester.forward(&packet(2, 200, 198_000)).ts_offset, 90_000);
    }

    #[test]
    fn sync_of_the_current_layer_while_there_is_other_target() {
        let mut tester = aligned_tester();

        tester.set_target(1, 0);
        tester.switch(&packet(1, 1, 144_000));
        tester.call(|manager, state| manager.transport_connected(state));
        tester.set_target(2, 0);

        let forward = tester.forward(&packet(1, 2, 148_500));

        assert!(forward.sync_seq.is_some() && !forward.spatial_layer_switched);
        assert_eq!(forward.ts_offset, 45_000);
    }

    #[test]
    fn bitrate_options() {
        let mut tester = tester_with(3, true, VideoLayers::new(2, 2));
        let layers = |tester: &mut Tester| {
            tester
                .call(|manager, state| manager.bitrate_options(state, 0))
                .options
                .iter()
                .map(|option| (option.layers, option.bitrate))
                .collect::<Vec<_>>()
        };

        tester.stream(0).bitrates = vec![vec![1, 2, 4]];
        tester.stream(1).bitrates = vec![vec![10, 20, 0]];
        tester.stream(2).bitrates = vec![vec![100, 200, 400]];
        assert_eq!(
            layers(&mut tester),
            [
                (VideoLayers::NONE, 0),
                (VideoLayers::new(0, 0), 1),
                (VideoLayers::new(0, 1), 3),
                (VideoLayers::new(0, 2), 7),
                (VideoLayers::new(1, 1), 30),
                (VideoLayers::new(2, 2), 700),
            ]
        );
        assert_eq!(
            tester.call(|manager, state| manager.desired_bitrate(state, 0)),
            700
        );

        // Each layer sends a packet per second.
        let with_overhead: Vec<_> = tester
            .call(|manager, state| manager.bitrate_options(state, 10))
            .options
            .iter()
            .map(|option| option.bitrate)
            .collect();

        assert_eq!(with_overhead, [0, 81, 163, 247, 190, 940]);
        assert_eq!(
            tester.call(|manager, state| manager.desired_bitrate(state, 10)),
            940
        );
        tester.manager.set_preferred_layers(VideoLayers::new(1, 0));
        assert_eq!(
            layers(&mut tester),
            [
                (VideoLayers::NONE, 0),
                (VideoLayers::new(0, 0), 1),
                (VideoLayers::new(1, 0), 10),
            ]
        );
        // Layers higher than the preferred one are only used if there is no other.
        tester.stream(0).bitrates = vec![vec![0, 0, 0]];
        tester.stream(1).score = 0;
        assert_eq!(
            layers(&mut tester),
            [(VideoLayers::NONE, 0), (VideoLayers::new(2, 0), 100)]
        );

        let options = tester.call(|manager, state| manager.bitrate_options(state, 0));

        assert_eq!(options.current_option, None);
        assert_eq!(
            options.is_sending,
            tester.manager.target_layers().spatial.is_some()
        );
        tester.call(|manager, state| manager.set_bitrate_option(state, options.options[1]));
        assert_eq!(tester.manager.target_layers(), VideoLayers::new(2, 0));
        assert_eq!(
            tester
                .call(|manager, state| manager.bitrate_options(state, 0))
                .current_option,
            Some(1)
        );
        tester.streams.clear();
        assert_eq!(layers(&mut tester), [(VideoLayers::NONE, 0)]);
    }

    #[test]
    fn can_keep_sending() {
        let mut tester = tester(true);

        tester.stream(0).bitrates = vec![vec![1, 2, 4]];
        tester.stream(1).bitrates = vec![vec![10, 20, 40]];
        tester.set_target(0, 2);
        assert!(!tester.can_keep_sending(), "it waits for a key frame");
        tester.switch(&key_frame(0, 1, 1000));
        assert!(tester.can_keep_sending());
        tester.stream(0).bitrates = vec![vec![1, 2, 0]];
        assert!(
            tester.can_keep_sending(),
            "the temporal layer does not matter"
        );
        tester.set_target(1, 0);
        assert!(tester.can_keep_sending(), "the lowest one is still sent");

        let mut tester = tester_switching_down();

        assert!(!tester.can_keep_sending());
        tester.manager.stop_until_switch();
        // The current one is now the lowest one.
        tester.stream(0).score = 0;
        assert!(!tester.can_keep_sending(), "it is stopped");
        tester.stream(0).score = 10;
        tester.switch(&key_frame(0, 1, 2000));
        assert!(tester.can_keep_sending());
    }
}
