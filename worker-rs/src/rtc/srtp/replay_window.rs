/// Tells which of the last indexes have been already used.
#[derive(Debug, Clone)]
pub(super) struct ReplayWindow<const WORDS: usize> {
    /// Highest index added, 0 if none.
    highest: u64,
    /// The bit of an index is its remainder.
    bits: [u64; WORDS],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplayCheck {
    New,
    Repeated,
    TooOld,
}

impl<const WORDS: usize> ReplayWindow<WORDS> {
    const SIZE: u64 = WORDS as u64 * 64;

    pub(super) fn highest(&self) -> u64 {
        self.highest
    }

    /// Whether nothing was added.
    pub(super) fn is_empty(&self) -> bool {
        self.bits == [0; WORDS]
    }

    pub(super) fn check(&self, index: u64) -> ReplayCheck {
        if index > self.highest {
            return ReplayCheck::New;
        }

        if self.highest - index >= Self::SIZE {
            return ReplayCheck::TooOld;
        }

        let (word, mask) = Self::position(index);

        if self.bits[word] & mask != 0 {
            ReplayCheck::Repeated
        } else {
            ReplayCheck::New
        }
    }

    /// The index must not be too old.
    pub(super) fn add(&mut self, index: u64) {
        if index > self.highest {
            if index - self.highest >= Self::SIZE {
                self.bits = [0; WORDS];
            } else {
                for skipped in self.highest + 1..index {
                    let (word, mask) = Self::position(skipped);

                    self.bits[word] &= !mask;
                }
            }

            self.highest = index;
        }

        let (word, mask) = Self::position(index);

        self.bits[word] |= mask;
    }

    fn position(index: u64) -> (usize, u64) {
        let bit = index % Self::SIZE;

        ((bit / 64) as usize, 1 << (bit % 64))
    }
}

impl<const WORDS: usize> Default for ReplayWindow<WORDS> {
    fn default() -> Self {
        Self {
            highest: 0,
            bits: [0; WORDS],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn matches_a_trivial_implementation() {
        let mut window = ReplayWindow::<2>::default();
        let mut added = HashSet::new();
        let mut highest = 0u64;

        for i in 0..20_000 {
            let random = u64::from(crate::utils::crypto::random_index(400));
            // Jump a lot from time to time.
            let forward = if i % 100 == 0 { 1000 } else { 3 };
            let index = (highest + random % forward).saturating_sub(random / 2);
            let expected = if index + 128 <= highest {
                ReplayCheck::TooOld
            } else if added.contains(&index) {
                ReplayCheck::Repeated
            } else {
                ReplayCheck::New
            };

            assert_eq!(window.check(index), expected, "{index} {highest}");

            if expected != ReplayCheck::TooOld {
                window.add(index);
                added.insert(index);
                highest = highest.max(index);
            }
        }

        assert_eq!(window.highest(), highest);
    }
}
