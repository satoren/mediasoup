//! Types shared by the Consumer and what it owns.

use crate::types::ConsumerLayers;

/// Spatial and temporal layers of a video stream, `None` if there is none. Note that `None` is lower
/// than any layer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VideoLayers {
    pub(crate) spatial: Option<u8>,
    pub(crate) temporal: Option<u8>,
}

impl VideoLayers {
    pub(crate) const NONE: Self = Self {
        spatial: None,
        temporal: None,
    };

    pub(crate) const fn new(spatial: u8, temporal: u8) -> Self {
        Self {
            spatial: Some(spatial),
            temporal: Some(temporal),
        }
    }

    /// `None` if there are no layers.
    pub(crate) fn dump(self) -> Option<ConsumerLayers> {
        Some(ConsumerLayers {
            spatial_layer: self.spatial?,
            temporal_layer: Some(self.temporal.unwrap_or(0)),
        })
    }
}
