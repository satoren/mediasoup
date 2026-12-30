//! Distribution of the available bitrate among the Consumers.

use super::types::apply_bitrate_factor;
use std::cmp::Reverse;

/// Cost factor of an option higher than the current one, to avoid going up and down.
const HYSTERESIS_FACTOR: f64 = 1.2;

/// Somebody that may be given bitrate.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AllocationCandidate<'a> {
    /// It makes the result reproducible.
    pub(crate) id: &'a str,
    /// Priority. Twice the weight gets twice the bitrate. 0 if it wants nothing.
    pub(crate) weight: u8,
    /// Bitrates of its options, from the least to the most preferred one. The first one is always
    /// given, so it must be 0 if it is possible not to send anything. A candidate that cannot choose
    /// has a single option.
    pub(crate) options: &'a [i64],
    /// Index of the current option, or `None` if it was never given one.
    pub(crate) current_option: Option<usize>,
}

#[derive(Debug)]
struct Entry<'a> {
    /// Index in the list of candidates.
    index: usize,
    candidate: AllocationCandidate<'a>,
    option: usize,
}

impl Entry<'_> {
    /// Bitrate needed to go to the next option, which may be negative if it is cheaper. `None` if
    /// there are no more options.
    fn climb_bitrate(&self) -> Option<i64> {
        let next = self.option + 1;
        let next_bitrate = *self.candidate.options.get(next)?;
        let is_climbing_back = self
            .candidate
            .current_option
            .is_some_and(|current| next > current);
        let required_bitrate = if is_climbing_back {
            apply_bitrate_factor(next_bitrate, HYSTERESIS_FACTOR)
        } else {
            next_bitrate
        };

        Some(required_bitrate - self.candidate.options[self.option])
    }

    /// Takes as many options as the given bitrate allows, and returns what was used.
    fn climb_with(&mut self, bitrate: i64) -> i64 {
        let mut taken = 0;

        while let Some(climb_bitrate) = self
            .climb_bitrate()
            .filter(|climb_bitrate| *climb_bitrate <= bitrate - taken)
        {
            taken += climb_bitrate;
            self.option += 1;
        }

        taken
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct BitrateAllocator {
    /// It rotates the candidates with the same weight, so that what remains is not always given to
    /// the same one.
    num_distributions: usize,
}

impl BitrateAllocator {
    /// All Consumers must be given, even if they have a single option.
    ///
    /// Returns the indexes of the candidates whose option must change, along with the indexes of
    /// their new options.
    pub(crate) fn distribute(
        &mut self,
        available_bitrate: i64,
        candidates: &[AllocationCandidate<'_>],
    ) -> Vec<(usize, usize)> {
        let mut entries: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| candidate.options.len() > 1 && candidate.weight > 0)
            .map(|(index, candidate)| Entry {
                index,
                candidate: *candidate,
                option: 0,
            })
            .collect();

        if entries.is_empty() {
            return Vec::new();
        }

        let fixed_bitrate: i64 = candidates
            .iter()
            .filter_map(|candidate| candidate.options.first())
            .sum();
        let mut available_bitrate = available_bitrate.saturating_sub(fixed_bitrate).max(0);
        let total_weight: i64 = entries
            .iter()
            .map(|entry| i64::from(entry.candidate.weight))
            .sum();

        entries.sort_by_key(|entry| (Reverse(entry.candidate.weight), entry.candidate.id));

        for group in entries.chunk_by_mut(|a, b| a.candidate.weight == b.candidate.weight) {
            group.rotate_left(self.num_distributions % group.len());
        }

        self.num_distributions = self.num_distributions.wrapping_add(1);

        // First give one option to each one.
        for entry in &mut entries {
            if let Some(climb_bitrate) = entry
                .climb_bitrate()
                .filter(|climb_bitrate| *climb_bitrate <= available_bitrate)
            {
                entry.option += 1;
                available_bitrate -= climb_bitrate;
            }
        }

        // Then distribute the rest by weight, in rounds.
        while available_bitrate > 0 {
            let initial_bitrate = available_bitrate;

            for entry in &mut entries {
                let share = i128::from(initial_bitrate) * i128::from(entry.candidate.weight)
                    / i128::from(total_weight);

                available_bitrate -= entry.climb_with(share as i64);
            }

            // The shares may be too low, so offer everything to each one.
            if available_bitrate == initial_bitrate {
                for entry in &mut entries {
                    available_bitrate -= entry.climb_with(available_bitrate);
                }

                if available_bitrate == initial_bitrate {
                    break;
                }
            }
        }

        entries
            .iter()
            .filter(|entry| entry.candidate.current_option != Some(entry.option))
            .map(|entry| (entry.index, entry.option))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPTIONS: [i64; 4] = [0, 100, 200, 400];

    fn candidate(id: &str, weight: u8, current_option: Option<usize>) -> AllocationCandidate<'_> {
        AllocationCandidate {
            id,
            weight,
            options: &OPTIONS,
            current_option,
        }
    }

    fn fixed_candidate(options: &[i64]) -> AllocationCandidate<'_> {
        AllocationCandidate {
            options,
            ..candidate("fixed", 1, Some(0))
        }
    }

    #[test]
    fn distribution() {
        let a = candidate("a", 1, None);
        let b = candidate("b", 1, None);

        for (available_bitrate, candidates, expected) in [
            (500, vec![a, b], vec![(0, 2), (1, 2)]),
            // Twice the weight.
            (
                700,
                vec![AllocationCandidate { weight: 2, ..a }, b],
                vec![(0, 3), (1, 2)],
            ),
            // What a candidate cannot use is for the others.
            (
                500,
                vec![
                    AllocationCandidate {
                        options: &OPTIONS[..2],
                        ..a
                    },
                    b,
                ],
                vec![(0, 1), (1, 3)],
            ),
            // It wants nothing.
            (
                500,
                vec![AllocationCandidate { weight: 0, ..a }, b],
                vec![(1, 3)],
            ),
            // It cannot choose.
            (700, vec![fixed_candidate(&[300]), b], vec![(1, 3)]),
            (400, vec![fixed_candidate(&[500]), b], vec![(1, 0)]),
            (400, vec![fixed_candidate(&[]), b], vec![(1, 3)]),
            (400, vec![a], vec![(0, 3)]),
            (-1, vec![a], vec![(0, 0)]),
            (i64::MAX, vec![a, b], vec![(0, 3), (1, 3)]),
            (400, vec![], vec![]),
        ] {
            assert_eq!(
                BitrateAllocator::default().distribute(available_bitrate, &candidates),
                expected,
                "{available_bitrate} {candidates:?}"
            );
        }
    }

    #[test]
    fn hysteresis() {
        for (available_bitrate, current_option, expected) in [
            // Going up costs more.
            (220, Some(1), None),
            (240, Some(1), Some(2)),
            (110, Some(0), None),
            (120, Some(0), Some(1)),
            // But not the first time or when going down.
            (220, None, Some(2)),
            (150, Some(3), Some(1)),
        ] {
            assert_eq!(
                BitrateAllocator::default()
                    .distribute(available_bitrate, &[candidate("a", 1, current_option)]),
                expected
                    .map(|option| (0, option))
                    .into_iter()
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn rotation() {
        let mut allocator = BitrateAllocator::default();
        let candidates = [candidate("a", 1, None), candidate("b", 1, None)];

        for expected in [[(0, 3), (1, 2)], [(0, 2), (1, 3)], [(0, 3), (1, 2)]] {
            let mut result = allocator.distribute(600, &candidates);

            result.sort_unstable();
            assert_eq!(result, expected);
        }
    }
}
