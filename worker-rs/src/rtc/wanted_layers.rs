//! Tells which spatial layers of a Producer are wanted by its Consumers, so that its remote side can
//! stop sending the others.

/// Otherwise the remote side would stop and start sending a layer again and again, which needs a key
/// frame each time.
const LOWERING_DELAY_US: i64 = 2_000_000;

/// Layers are about to be told as not wanted.
#[derive(Debug)]
struct Lowering {
    at_us: i64,
    /// The highest one wanted in the meantime.
    spatial_layer: Option<u8>,
}

/// The highest wanted layer implies the lower ones, and `None` means that nobody wants anything.
#[derive(Debug)]
pub(crate) struct WantedLayers {
    max_spatial_layer: u8,
    wanted: Option<u8>,
    told: Option<u8>,
    lowering: Option<Lowering>,
}

impl WantedLayers {
    /// The remote side is supposed to send all of them until it is told something else.
    pub(crate) fn new(max_spatial_layer: u8, now_us: i64) -> Self {
        let mut layers = Self {
            max_spatial_layer,
            wanted: Some(max_spatial_layer),
            told: Some(max_spatial_layer),
            lowering: None,
        };

        layers.set_wanted(None, now_us);
        layers
    }

    /// The one that the remote side must know.
    pub(crate) fn spatial_layer(&self) -> Option<u8> {
        self.told
    }

    /// Returns whether [`Self::spatial_layer()`] changes, which happens right away if a higher one is
    /// wanted.
    pub(crate) fn set_wanted(&mut self, spatial_layer: Option<u8>, now_us: i64) -> bool {
        self.wanted = spatial_layer.min(Some(self.max_spatial_layer));

        if self.wanted >= self.told {
            let changed = self.wanted != self.told;

            self.told = self.wanted;
            self.lowering = None;

            return changed;
        }

        match &mut self.lowering {
            Some(lowering) => lowering.spatial_layer = lowering.spatial_layer.max(self.wanted),
            None => self.start_lowering(now_us),
        }

        false
    }

    fn start_lowering(&mut self, now_us: i64) {
        self.lowering = Some(Lowering {
            at_us: now_us + LOWERING_DELAY_US,
            spatial_layer: self.wanted,
        });
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.lowering.as_ref().map(|lowering| lowering.at_us)
    }

    /// Returns whether [`Self::spatial_layer()`] changes.
    pub(crate) fn handle_timeout(&mut self, now_us: i64) -> bool {
        let Some(lowering) = self.lowering.take_if(|lowering| lowering.at_us <= now_us) else {
            return false;
        };

        self.told = lowering.spatial_layer;

        // It was wanted until not so long ago.
        if self.wanted < self.told {
            self.start_lowering(now_us);
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000;

    /// Gives what is wanted at some instants, and checks what is told at others.
    fn check(wanted: &[(i64, Option<u8>)], expected: &[(i64, Option<u8>)]) {
        let mut layers = WantedLayers::new(2, 0);
        let mut told = Vec::new();

        for now_us in (0..=20 * S).step_by(S as usize / 2) {
            assert!(layers.next_timeout().is_none_or(|at_us| at_us >= now_us));

            let mut changed = layers.handle_timeout(now_us);

            for (_, wanted) in wanted.iter().filter(|(at_us, _)| *at_us == now_us) {
                changed |= layers.set_wanted(*wanted, now_us);
            }

            if changed {
                told.push((now_us, layers.spatial_layer()));
            }
        }

        assert_eq!(told, expected, "wanted: {wanted:?}");
        assert_eq!(layers.next_timeout(), None);
    }

    #[test]
    fn higher_layers_are_told_right_away_and_lower_ones_later() {
        // Nobody consumes it.
        check(&[], &[(2 * S, None)]);
        // It is already being sent.
        check(&[(S, Some(2))], &[]);
        check(&[(S, Some(9))], &[]);
        check(
            &[
                (S, Some(0)),
                (5 * S, Some(1)),
                (6 * S, Some(2)),
                (9 * S, None),
            ],
            &[
                (2 * S, Some(0)),
                (5 * S, Some(1)),
                (6 * S, Some(2)),
                (11 * S, None),
            ],
        );
    }

    #[test]
    fn layers_wanted_again_soon_are_kept() {
        check(&[(0, Some(2)), (5 * S, Some(0)), (6 * S, Some(2))], &[]);
        // The ones that are not wanted do not have to wait for the others.
        check(
            &[
                (0, Some(2)),
                (5 * S, None),
                (6 * S, Some(1)),
                (6 * S + S / 2, Some(0)),
            ],
            &[(7 * S, Some(1)), (9 * S, Some(0))],
        );
    }

    #[test]
    fn endless_changes_do_not_prevent_lowering() {
        let wanted: Vec<_> = (0..20)
            .map(|index| (index * S, Some((index % 2) as u8)))
            .chain([(20 * S, Some(1))])
            .collect();

        check(&wanted, &[(2 * S, Some(1))]);
    }
}
