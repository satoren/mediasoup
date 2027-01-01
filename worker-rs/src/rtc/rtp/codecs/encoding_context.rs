//! State used to process the packets sent to a Consumer.

use super::{dependency_descriptor, CodecKind};
use crate::rtc::consumer_types::VideoLayers;
use crate::rtc::seq_manager::SeqManager;
use crate::utils::number::SeqNumber;
use std::collections::VecDeque;

/// Layer changes older than this number of frames are forgotten.
const MAX_CURRENT_LAYER_FRAME_ID_NUM: u16 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EncodingContextParams {
    pub(crate) spatial_layers: u8,
    pub(crate) temporal_layers: u8,
    pub(crate) ksvc: bool,
    /// Whether the Consumer gets one of several streams rather than layers of a single one, so its
    /// spatial layer is chosen by choosing the stream, not by the payload descriptor.
    pub(crate) simulcast: bool,
    /// Whether the Consumer negotiated the Dependency Descriptor RTP header extension.
    pub(crate) prefer_dependency_descriptor: bool,
}

impl Default for EncodingContextParams {
    fn default() -> Self {
        Self {
            spatial_layers: 1,
            temporal_layers: 1,
            ksvc: false,
            simulcast: false,
            prefer_dependency_descriptor: false,
        }
    }
}

/// Frame ids are compared in the space in which they are numbered, that is, `frame_id_length` bits.
#[derive(Debug, Clone)]
pub(crate) struct EncodingContext {
    params: EncodingContextParams,
    frame_id_length: u32,
    target_layers: VideoLayers,
    current_layers: VideoLayers,
    ignore_dtx: bool,
    /// Whether the codec has yet to resume after a restart, see [`Self::sync_required()`].
    pub(super) sync_required: bool,
    /// Newest frame seen, to tell reordered packets apart.
    max_frame_id: Option<u16>,
    spatial_layer_changes: LayerChanges,
    temporal_layer_changes: LayerChanges,
    /// Only for VP8 and VP9.
    pub(super) picture_id_manager: SeqManager<15>,
    /// Only for VP8.
    pub(super) tl0_picture_index_manager: SeqManager<8>,
    /// Frame numbers of the Dependency Descriptor, so that they never go back when switching to other
    /// stream.
    ///
    /// NOTE: Never drop anything in it, since frame diffs and chain diffs are distances to other frame
    /// numbers. Because of that it can only be synced in key frames.
    pub(super) frame_number_manager: SeqManager<16>,
}

impl EncodingContext {
    pub(crate) fn new(codec: CodecKind, params: EncodingContextParams) -> Self {
        Self {
            params,
            // Its handler takes over and numbers every frame.
            frame_id_length: if params.prefer_dependency_descriptor {
                dependency_descriptor::FRAME_ID_LENGTH
            } else {
                codec.frame_id_length()
            },
            target_layers: VideoLayers::NONE,
            current_layers: VideoLayers::NONE,
            ignore_dtx: false,
            sync_required: false,
            max_frame_id: None,
            spatial_layer_changes: LayerChanges::default(),
            temporal_layer_changes: LayerChanges::default(),
            picture_id_manager: SeqManager::default(),
            tl0_picture_index_manager: SeqManager::default(),
            frame_number_manager: SeqManager::default(),
        }
    }

    pub(crate) fn spatial_layers(&self) -> u8 {
        self.params.spatial_layers
    }

    pub(crate) fn temporal_layers(&self) -> u8 {
        self.params.temporal_layers
    }

    pub(crate) fn is_ksvc(&self) -> bool {
        self.params.ksvc
    }

    /// If so, the target spatial layer is never set.
    pub(crate) fn is_simulcast(&self) -> bool {
        self.params.simulcast
    }

    pub(crate) fn prefers_dependency_descriptor(&self) -> bool {
        self.params.prefer_dependency_descriptor
    }

    pub(crate) fn target_layers(&self) -> VideoLayers {
        self.target_layers
    }

    pub(crate) fn current_layers(&self) -> VideoLayers {
        self.current_layers
    }

    pub(crate) fn is_dtx_ignored(&self) -> bool {
        self.ignore_dtx
    }

    pub(crate) fn set_target_spatial_layer(&mut self, layer: Option<u8>) {
        self.target_layers.spatial = layer;
    }

    pub(crate) fn set_target_temporal_layer(&mut self, layer: Option<u8>) {
        self.target_layers.temporal = layer;
    }

    pub(crate) fn set_current_spatial_layer(&mut self, layer: Option<u8>) {
        self.current_layers.spatial = layer;
    }

    pub(crate) fn set_current_temporal_layer(&mut self, layer: Option<u8>) {
        self.current_layers.temporal = layer;
    }

    pub(crate) fn set_ignore_dtx(&mut self, ignore_dtx: bool) {
        self.ignore_dtx = ignore_dtx;
    }

    /// Tells that the stream of the Consumer starts, resumes or is replaced here, so what is known about
    /// the frames seen so far does not apply.
    pub(crate) fn sync_required(&mut self) {
        self.max_frame_id = None;
        self.spatial_layer_changes.0.clear();
        self.temporal_layer_changes.0.clear();
        self.sync_required = true;
    }

    /// Changes the current spatial layer, taking note of the frame in which it happens.
    pub(super) fn change_spatial_layer(&mut self, layer: Option<u8>, frame_id: u16) {
        if self.current_layers.spatial != layer {
            self.spatial_layer_changes.push(
                frame_id,
                self.current_layers.spatial,
                self.frame_id_length,
            );
            self.current_layers.spatial = layer;
        }
    }

    /// Changes the current temporal layer, taking note of the frame in which it happens.
    pub(super) fn change_temporal_layer(&mut self, layer: Option<u8>, frame_id: u16) {
        if self.current_layers.temporal != layer {
            self.temporal_layer_changes.push(
                frame_id,
                self.current_layers.temporal,
                self.frame_id_length,
            );
            self.current_layers.temporal = layer;
        }
    }

    pub(super) fn spatial_layer_for_frame(&self, frame_id: u16) -> Option<u8> {
        self.spatial_layer_changes.layer(
            frame_id,
            self.current_layers.spatial,
            self.frame_id_length,
        )
    }

    pub(super) fn temporal_layer_for_frame(&self, frame_id: u16) -> Option<u8> {
        self.temporal_layer_changes.layer(
            frame_id,
            self.current_layers.temporal,
            self.frame_id_length,
        )
    }

    /// Whether the frame is older than the newest one, so its packet was reordered and the current
    /// layers may not be the ones that apply to it.
    pub(super) fn is_old_frame(&self, frame_id: u16) -> bool {
        self.max_frame_id
            .is_some_and(|max| is_higher(max, frame_id, self.frame_id_length))
    }

    pub(super) fn update_max_frame_id(&mut self, frame_id: u16) {
        if self
            .max_frame_id
            .is_none_or(|max| is_higher(frame_id, max, self.frame_id_length))
        {
            self.max_frame_id = Some(frame_id);
            self.forget_old_layer_changes(frame_id);
        }
    }

    /// To be called in every new frame. Otherwise, once frame ids wrap, old changes would look newer than
    /// any frame.
    pub(super) fn forget_old_layer_changes(&mut self, newest_frame_id: u16) {
        self.spatial_layer_changes
            .forget_old_ones(newest_frame_id, self.frame_id_length);
        self.temporal_layer_changes
            .forget_old_ones(newest_frame_id, self.frame_id_length);
    }
}

/// Frames in which the spatial or the temporal layer changed, along with the layer used until then.
#[derive(Debug, Default, Clone)]
struct LayerChanges(VecDeque<(u16, Option<u8>)>);

impl LayerChanges {
    fn push(&mut self, frame_id: u16, previous_layer: Option<u8>, frame_id_length: u32) {
        self.forget_old_ones(frame_id, frame_id_length);
        self.0.push_back((frame_id, previous_layer));
    }

    fn forget_old_ones(&mut self, newest_frame_id: u16, frame_id_length: u32) {
        let mask = u16::MAX >> (u16::BITS - frame_id_length);

        while self.0.front().is_some_and(|(front, _)| {
            newest_frame_id.wrapping_sub(*front) & mask > MAX_CURRENT_LAYER_FRAME_ID_NUM
        }) {
            self.0.pop_front();
        }
    }

    /// Layer of the given frame, given the current one. `None` if nothing was being sent.
    fn layer(&self, frame_id: u16, current_layer: Option<u8>, frame_id_length: u32) -> Option<u8> {
        self.0
            .iter()
            .find(|(change, _)| is_higher(*change, frame_id, frame_id_length))
            .map_or(current_layer, |(_, previous_layer)| *previous_layer)
    }
}

fn is_higher(lhs: u16, rhs: u16, frame_id_length: u32) -> bool {
    match frame_id_length {
        15 => lhs.is_higher_than_n::<15>(rhs),
        _ => lhs.is_higher_than(rhs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_PICTURE_ID: u16 = 0x7FFF;

    fn vp9_context(prefer_dependency_descriptor: bool) -> EncodingContext {
        EncodingContext::new(
            CodecKind::Vp9,
            EncodingContextParams {
                temporal_layers: 3,
                prefer_dependency_descriptor,
                ..Default::default()
            },
        )
    }

    fn change_layers(context: &mut EncodingContext, changes: &[(u8, u16)]) {
        for (layer, frame_id) in changes {
            context.change_temporal_layer(Some(*layer), *frame_id);
        }
    }

    #[test]
    fn layers_of_old_frames() {
        const START: u16 = MAX_PICTURE_ID - 2000;

        let mut context = vp9_context(false);

        change_layers(
            &mut context,
            &[(0, START), (1, START + 1), (2, START + 5), (0, START + 6)],
        );

        for (frame, layer) in [(0, 0), (1, 1), (2, 1), (5, 2), (6, 0)] {
            assert_eq!(
                context.temporal_layer_for_frame(START + frame),
                Some(layer),
                "{frame}"
            );
        }

        // Nothing was sent before the first change.
        assert_eq!(context.temporal_layer_for_frame(START - 1), None);
        // Until it is forgotten.
        change_layers(&mut context, &[(1, START + 1000), (2, START + 1001)]);
        assert_eq!(context.temporal_layer_for_frame(START + 1000), Some(1));
        assert_eq!(context.temporal_layer_for_frame(START - 1), Some(0));
        // All but the last one are forgotten.
        change_layers(&mut context, &[(0, 0)]);
        assert_eq!(context.temporal_layer_for_frame(0), Some(0));
        assert_eq!(context.temporal_layer_for_frame(START), Some(1));
        // Also without more changes.
        context.forget_old_layer_changes(1001);
        assert_eq!(context.temporal_layer_for_frame(START), Some(0));

        // The ones of other stream mean nothing.
        change_layers(&mut context, &[(2, 1002)]);
        context.sync_required();
        assert_eq!(context.temporal_layer_for_frame(1001), Some(2));
    }

    #[test]
    fn layer_changes_are_forgotten_across_a_wrap() {
        const START: u16 = MAX_PICTURE_ID - 767;

        for (frames, layer) in [(0, 0), (1001, 0), (1002, 1)] {
            let mut context = vp9_context(false);

            change_layers(
                &mut context,
                &[
                    (0, START),
                    (1, START + 1),
                    (2, (START + frames) & MAX_PICTURE_ID),
                ],
            );
            assert_eq!(context.temporal_layer_for_frame(START), Some(layer));
        }
    }

    #[test]
    fn frame_id_length() {
        // The changes are 11 frames apart with 15 bits, but too far with 16.
        for (prefer_dependency_descriptor, layer) in [(false, 0), (true, 1)] {
            let mut context = vp9_context(prefer_dependency_descriptor);

            change_layers(&mut context, &[(0, MAX_PICTURE_ID - 5), (1, 5)]);
            assert_eq!(
                context.temporal_layer_for_frame(MAX_PICTURE_ID - 5),
                Some(layer)
            );
        }

        let mut context = vp9_context(true);

        change_layers(&mut context, &[(0, 65530), (1, 65531), (2, 5)]);
        assert_eq!(context.temporal_layer_for_frame(65530), Some(0));
        assert_eq!(context.temporal_layer_for_frame(65531), Some(1));
        assert_eq!(context.temporal_layer_for_frame(5), Some(2));

        context.update_max_frame_id(20000);
        assert!(context.is_old_frame(5) && !context.is_old_frame(40000));
        context.update_max_frame_id(40000);
        context.update_max_frame_id(65530);
        assert!(context.is_old_frame(65529) && !context.is_old_frame(5));
        context.sync_required();
        assert!(!context.is_old_frame(65529));
    }
}
