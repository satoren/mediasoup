//! Distribution of the available bitrate among the Consumers.

use super::types::apply_bitrate_factor;
use crate::rtc::rtp::rtp_stream_recv::LAYERS_WINDOW_WITH_DTX_US;
use std::cmp::Reverse;

/// Cost factor of an option higher than the current one, to avoid going up and down.
const HYSTERESIS_FACTOR: f64 = 1.2;
/// Somebody that is already sending keeps the lowest option for a while if this part of its bitrate is
/// not used by others. The available bitrate falls for a while whenever the link is congested, and
/// sending again after having stopped takes a key frame, which may congest it again.
const KEEP_FACTOR: f64 = 0.5;
/// It must be longer than what the available bitrate takes to recover, and than the time along which the
/// bitrate of the layers is measured, since they look bigger while it includes a key frame.
const KEEP_TIME_US: i64 = LAYERS_WINDOW_WITH_DTX_US + 1_000_000;
/// Nothing tells that the bitrate of somebody that is all or nothing has changed, so that it fits or not.
const RETRY_INTERVAL_US: i64 = 1_000_000;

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
    /// Whether it has an option other than the first one, even if it is not available anymore.
    pub(crate) is_sending: bool,
    /// Whether it is already sending, and going on with its second option takes nothing else. Otherwise
    /// there is no reason to give it what does not fit.
    pub(crate) can_keep_sending: bool,
    /// Whether it is only stopped if it clearly exceeds `max_bitrate`, no matter the available one.
    pub(crate) must_keep_sending: bool,
    /// Whether it was stopped and the link is not congested anymore.
    pub(crate) may_resume: bool,
    /// Whether it is sent as it is or not at all.
    pub(crate) is_all_or_nothing: bool,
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

        // Its bitrate is not known, so it seems to fit even if the link is congested.
        if self.candidate.is_all_or_nothing && next_bitrate == 0 && !self.candidate.may_resume {
            return None;
        }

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

/// Candidate that is given more than what is available.
#[derive(Debug, Clone)]
struct Kept {
    id: String,
    since_us: i64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct BitrateAllocator {
    /// It rotates the candidates with the same weight and current option, so that what remains is not
    /// always given to the same one.
    num_distributions: usize,
    /// There is never more than one, so that what is sent in excess is limited.
    kept: Option<Kept>,
    /// When to stop keeping it, or to check again those that are all or nothing.
    timeout_us: Option<i64>,
    /// Whether somebody was given bitrate without checking the available one, since the link is not congested.
    relies_on_free_link: bool,
    /// Those that were stopped because they exceeded the maximum, rather than because of congestion.
    stopped_by_maximum: Vec<String>,
}

impl BitrateAllocator {
    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.timeout_us
    }

    /// Whether the bitrate must be distributed again as soon as the link is congested.
    pub(crate) fn relies_on_free_link(&self) -> bool {
        self.relies_on_free_link
    }

    /// Whether it was given something although it does not fit.
    pub(crate) fn is_kept(&self, id: &str) -> bool {
        self.kept.as_ref().is_some_and(|kept| kept.id == id)
    }

    /// The bitrate must be distributed again after it.
    pub(crate) fn stop_keeping(&mut self, now_us: i64) {
        if let Some(kept) = &mut self.kept {
            kept.since_us = now_us - KEEP_TIME_US;
        }
    }

    /// Returns whether the bitrate must be distributed again even if nothing has changed.
    pub(crate) fn handle_timeout(&mut self, now_us: i64) -> bool {
        self.timeout_us
            .take_if(|timeout_us| now_us >= *timeout_us)
            .is_some()
    }

    /// All Consumers must be given, even if they have a single option. `max_bitrate` is never exceeded, no
    /// matter that the available one may be for a while.
    ///
    /// The available bitrate is lower than the estimated one while the queue of the link is being drained. Then the
    /// first option of those that are sending something is kept if it fits in the latter. Otherwise a key frame,
    /// which is much larger than what was not sent, would be needed to resume it.
    ///
    /// Returns the indexes of the candidates whose option must change, along with the indexes of
    /// their new options.
    pub(crate) fn distribute(
        &mut self,
        available_bitrate: i64,
        estimated_bitrate: i64,
        max_bitrate: i64,
        candidates: &[AllocationCandidate<'_>],
        now_us: i64,
    ) -> Vec<(usize, usize)> {
        let max_excess = max_bitrate.saturating_sub(estimated_bitrate);
        let kept = self.kept.take();
        let is_kept = |id: &str| kept.as_ref().is_some_and(|kept| kept.id == id);

        // If the estimate reached the maximum nobody knows whether the link delivers more.
        let is_maximum_available = available_bitrate >= max_bitrate;

        // NOTE: Also of those that have a single option, since it may be just because nothing is received for now.
        let retry_us = candidates
            .iter()
            .any(|candidate| candidate.is_all_or_nothing)
            .then_some(now_us + RETRY_INTERVAL_US);

        self.timeout_us = None;
        self.relies_on_free_link = false;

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
            self.timeout_us = retry_us;

            return Vec::new();
        }

        let fixed_bitrate: i64 = candidates
            .iter()
            .filter_map(|candidate| candidate.options.first())
            .sum();
        let mut available_bitrate = available_bitrate.saturating_sub(fixed_bitrate).max(0);
        let mut estimated_bitrate = estimated_bitrate.saturating_sub(fixed_bitrate).max(0);
        // The bitrate of a stream varies, for instance because of its key frames. Otherwise one that is about the maximum
        // would be stopped and resumed all the time.
        let mut max_kept_bitrate =
            apply_bitrate_factor(max_bitrate, HYSTERESIS_FACTOR).saturating_sub(fixed_bitrate);
        let drained_bitrate = estimated_bitrate - available_bitrate;
        let total_weight: i64 = entries
            .iter()
            .map(|entry| i64::from(entry.candidate.weight))
            .sum();

        entries.sort_by_key(|entry| (Reverse(entry.candidate.weight), entry.candidate.id));

        for group in entries.chunk_by_mut(|a, b| a.candidate.weight == b.candidate.weight) {
            group.rotate_left(self.num_distributions % group.len());
            // Those with higher options keep them. Otherwise, if there is not enough for everybody, they
            // would take turns in every distribution, and each change needs a key frame.
            // For the same reason, the one that did not fit still goes after its equals.
            group.sort_by_key(|entry| {
                (
                    Reverse(entry.candidate.current_option),
                    is_kept(entry.candidate.id),
                )
            });
        }

        self.num_distributions = self.num_distributions.wrapping_add(1);

        // First give one option to each one.
        for entry in &mut entries {
            // What was sent before the congestion must be sent again after it. But if it was stopped by the maximum, it
            // would happen again soon.
            let may_exceed_maximum = entry.candidate.must_keep_sending
                || (entry.candidate.may_resume
                    && is_maximum_available
                    && !self
                        .stopped_by_maximum
                        .iter()
                        .any(|id| id == entry.candidate.id));
            let bitrate = if may_exceed_maximum {
                max_kept_bitrate
            } else if entry.candidate.is_sending {
                estimated_bitrate
            } else {
                available_bitrate.min(estimated_bitrate)
            };

            if let Some(climb_bitrate) = entry
                .climb_bitrate()
                .filter(|climb_bitrate| *climb_bitrate <= bitrate)
            {
                entry.option += 1;
                self.relies_on_free_link |= may_exceed_maximum;
                estimated_bitrate -= climb_bitrate;
                max_kept_bitrate = max_kept_bitrate.saturating_sub(climb_bitrate);
                // It may be exceeded, so there is nothing else to distribute.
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

        // What is not sent to drain the queue will be available again soon.
        let available_bitrate = available_bitrate + drained_bitrate;
        // Nobody else gets less because of the one that is kept. If others with more priority are stopped,
        // what it takes in excess would make it harder for them to fit.
        let stopped_weight = entries
            .iter()
            .filter(|entry| entry.option == 0)
            .map(|entry| entry.candidate.weight)
            .max();

        for entry in &mut entries {
            let since_us = match &kept {
                Some(kept) if kept.id == entry.candidate.id => kept.since_us,
                _ => now_us,
            };
            let timeout_us = since_us + KEEP_TIME_US;

            if entry.option == 0
                && Some(entry.candidate.weight) == stopped_weight
                && entry.candidate.can_keep_sending
                && now_us < timeout_us
                && entry.climb_bitrate().is_some_and(|climb_bitrate| {
                    apply_bitrate_factor(climb_bitrate, KEEP_FACTOR) <= available_bitrate
                        && climb_bitrate - available_bitrate <= max_excess
                })
            {
                entry.option += 1;
                self.kept = Some(Kept {
                    id: entry.candidate.id.to_owned(),
                    since_us,
                });
                self.timeout_us = Some(timeout_us);
                break;
            }
        }

        self.timeout_us = self.timeout_us.into_iter().chain(retry_us).min();

        let is_stopped_by_maximum = |index: usize, candidate: &AllocationCandidate<'_>| {
            let option = entries
                .iter()
                .find(|entry| entry.index == index)
                .map(|entry| entry.option);

            match option {
                Some(0) if candidate.must_keep_sending => true,
                Some(0) | None => {
                    !candidate.is_sending
                        && self.stopped_by_maximum.iter().any(|id| id == candidate.id)
                }
                Some(_) => false,
            }
        };

        self.stopped_by_maximum = candidates
            .iter()
            .enumerate()
            .filter(|(index, candidate)| {
                candidate.is_all_or_nothing && is_stopped_by_maximum(*index, candidate)
            })
            .map(|(_, candidate)| candidate.id.to_owned())
            .collect();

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
            is_sending: current_option.is_some_and(|option| option > 0),
            can_keep_sending: current_option > Some(0),
            must_keep_sending: false,
            may_resume: false,
            is_all_or_nothing: false,
        }
    }

    /// Without a maximum.
    fn distribute(
        allocator: &mut BitrateAllocator,
        available_bitrate: i64,
        candidates: &[AllocationCandidate<'_>],
        now_us: i64,
    ) -> Vec<(usize, usize)> {
        allocator.distribute(
            available_bitrate,
            available_bitrate,
            i64::MAX,
            candidates,
            now_us,
        )
    }

    fn fixed_candidate(options: &[i64]) -> AllocationCandidate<'_> {
        AllocationCandidate {
            options,
            ..candidate("fixed", 1, Some(0))
        }
    }

    #[test]
    fn what_must_be_kept_is_just_stopped_by_the_maximum() {
        let kept = AllocationCandidate {
            options: &[0, 400],
            can_keep_sending: false,
            must_keep_sending: true,
            is_all_or_nothing: true,
            ..candidate("kept", 1, Some(1))
        };
        let fixed = fixed_candidate(&[50]);

        for (must_keep_sending, max_bitrate, is_stopped) in
            [(true, 375, false), (true, 374, true), (false, 375, true)]
        {
            let candidates = [
                AllocationCandidate {
                    must_keep_sending,
                    ..kept
                },
                fixed,
                // There is nothing left for it.
                candidate("other", 1, None),
            ];
            let mut expected = vec![(2, 0)];

            if is_stopped {
                expected = vec![(0, 0), (2, 1)];
            }

            let mut allocator = BitrateAllocator::default();

            assert_eq!(
                allocator.distribute(150, 150, max_bitrate, &candidates, 0),
                expected,
                "{must_keep_sending} {max_bitrate}"
            );
            // It must be checked as soon as the link is congested, and every so often since its bitrate may change.
            assert_eq!(allocator.relies_on_free_link(), !is_stopped);
            assert_eq!(allocator.next_timeout(), Some(RETRY_INTERVAL_US));
            // Now the available bitrate is checked.
            let congested = candidates.map(|candidate| AllocationCandidate {
                must_keep_sending: false,
                ..candidate
            });

            allocator.distribute(900, 900, 900, &congested, 0);
            assert!(!allocator.relies_on_free_link());
            assert_eq!(allocator.next_timeout(), Some(RETRY_INTERVAL_US));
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
                distribute(
                    &mut BitrateAllocator::default(),
                    available_bitrate,
                    &candidates,
                    0
                ),
                expected,
                "{available_bitrate} {candidates:?}"
            );
        }
    }

    #[test]
    fn first_options_are_kept_while_the_queue_is_drained() {
        let options = |options, current_option| AllocationCandidate {
            options,
            // They would have to switch to another spatial layer.
            can_keep_sending: false,
            ..candidate("a", 1, Some(current_option))
        };
        let simulcast = options(&[0, 150, 500, 1500], 3);

        for (available_bitrate, estimated_bitrate, candidates, expected) in [
            (100, 2000, vec![simulcast], vec![1]),
            (700, 2000, vec![simulcast], vec![2]),
            (
                100,
                2000,
                vec![simulcast, fixed_candidate(&[900])],
                vec![1, 0],
            ),
            // They do not fit even without the queue.
            (
                100,
                800,
                vec![simulcast, fixed_candidate(&[900])],
                vec![0, 0],
            ),
            // What another one leaves is not for higher options.
            (
                100,
                800,
                vec![options(&[0, 150, 700], 2), options(&[0, 900], 1)],
                vec![1, 0],
            ),
            // Neither is what it would take to resume another one.
            (
                100,
                600,
                vec![options(&[0, 100, 500], 2), options(&[0, 400], 0)],
                vec![1, 0],
            ),
            (100, 600, vec![options(&[0, 150, 120], 2)], vec![1]),
            // Its option is not available anymore.
            (
                50,
                600,
                vec![AllocationCandidate {
                    current_option: None,
                    ..simulcast
                }],
                vec![1],
            ),
            // It is not being sent yet.
            (
                50,
                600,
                vec![AllocationCandidate {
                    current_option: None,
                    is_sending: false,
                    ..simulcast
                }],
                vec![0],
            ),
        ] {
            let mut result: Vec<_> = candidates
                .iter()
                .map(|candidate| candidate.current_option.unwrap_or(usize::MAX))
                .collect();

            for (index, option) in BitrateAllocator::default().distribute(
                available_bitrate,
                estimated_bitrate,
                i64::MAX,
                &candidates,
                0,
            ) {
                result[index] = option;
            }

            assert_eq!(
                result, expected,
                "{available_bitrate} {estimated_bitrate} {candidates:?}"
            );
        }
    }

    /// What matters is what will be available once the queue is empty.
    #[test]
    fn the_one_that_does_not_fit_is_also_kept_while_the_queue_is_drained() {
        for (estimated_bitrate, max_bitrate, expected) in [
            (60, i64::MAX, vec![]),
            (60, 100, vec![]),
            (60, 99, vec![(0, 0)]),
            (40, i64::MAX, vec![(0, 0)]),
        ] {
            assert_eq!(
                BitrateAllocator::default().distribute(
                    10,
                    estimated_bitrate,
                    max_bitrate,
                    &[candidate("a", 1, Some(1))],
                    0
                ),
                expected,
                "{estimated_bitrate} {max_bitrate}"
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
                distribute(
                    &mut BitrateAllocator::default(),
                    available_bitrate,
                    &[candidate("a", 1, current_option)],
                    0
                ),
                expected
                    .map(|option| (0, option))
                    .into_iter()
                    .collect::<Vec<_>>()
            );
        }
    }

    /// Falls of the available bitrate do not stop right away what is being sent unless they are big.
    #[test]
    fn keep() {
        let [sent, other_sent, not_sent, expensive] = [
            candidate("a", 1, Some(1)),
            candidate("b", 1, Some(1)),
            candidate("b", 1, Some(0)),
            AllocationCandidate {
                options: &[0, 2000],
                ..candidate("a", 1, Some(1))
            },
        ];

        for (available_bitrate, candidates, expected) in [
            (50, vec![sent], vec![]),
            (49, vec![sent], vec![(0, 0)]),
            (50, vec![candidate("a", 1, Some(3))], vec![(0, 1)]),
            // Nothing is being sent.
            (99, vec![candidate("a", 1, Some(0))], vec![]),
            (99, vec![candidate("a", 1, None)], vec![(0, 0)]),
            // The one that is being sent is not available anymore.
            (
                50,
                vec![AllocationCandidate {
                    can_keep_sending: true,
                    ..candidate("a", 1, None)
                }],
                vec![(0, 1)],
            ),
            // It would need something else.
            (
                99,
                vec![AllocationCandidate {
                    can_keep_sending: false,
                    ..candidate("a", 1, Some(3))
                }],
                vec![(0, 0)],
            ),
            (150, vec![sent, other_sent], vec![]),
            (149, vec![sent, other_sent], vec![(1, 0)]),
            // What is kept leaves nothing to start others.
            (60, vec![sent, not_sent], vec![]),
            // But those that fit go first.
            (1519, vec![expensive, other_sent], vec![(0, 0), (1, 3)]),
            (1520, vec![expensive, other_sent], vec![(1, 3)]),
        ] {
            assert_eq!(
                distribute(
                    &mut BitrateAllocator::default(),
                    available_bitrate,
                    &candidates,
                    0
                ),
                expected,
                "{available_bitrate} {candidates:?}"
            );
        }
    }

    #[test]
    fn others_get_the_same_while_one_is_kept() {
        let mut num_kept = 0;

        for available_bitrate in (0..800).step_by(10) {
            for (weight, other_option) in [1, 9]
                .into_iter()
                .flat_map(|weight| [None, Some(0), Some(1), Some(3)].map(|it| (weight, it)))
            {
                let [kept, without_keeping] = [true, false].map(|can_keep_sending| {
                    let candidates = [
                        AllocationCandidate {
                            options: &[0, 300],
                            can_keep_sending,
                            ..candidate("a", 1, Some(1))
                        },
                        AllocationCandidate {
                            can_keep_sending: false,
                            ..candidate("b", weight, other_option)
                        },
                    ];

                    distribute(
                        &mut BitrateAllocator::default(),
                        available_bitrate,
                        &candidates,
                        0,
                    )
                });

                num_kept += usize::from(kept != without_keeping);
                assert_eq!(
                    kept.iter().find(|(index, _)| *index == 1),
                    without_keeping.iter().find(|(index, _)| *index == 1),
                    "{available_bitrate} {weight} {other_option:?}"
                );
            }
        }

        assert!(num_kept > 0);
    }

    #[test]
    fn the_maximum_bitrate_is_not_exceeded() {
        let candidates = [candidate("a", 1, Some(1)), fixed_candidate(&[50])];

        for (available_bitrate, max_bitrate, expected) in [
            (149, 150, vec![]),
            (100, 150, vec![]),
            (149, 149, vec![(0, 0)]),
            (100, 149, vec![(0, 0)]),
        ] {
            assert_eq!(
                BitrateAllocator::default().distribute(
                    available_bitrate,
                    available_bitrate,
                    max_bitrate,
                    &candidates,
                    0
                ),
                expected,
                "{available_bitrate} {max_bitrate}"
            );
        }
    }

    /// The other one is stopped, and it almost fits.
    #[test]
    fn priority_while_keeping() {
        for (weight, other_weight, is_kept) in [(1, 1, true), (2, 1, true), (1, 2, false)] {
            let candidates = [
                AllocationCandidate {
                    options: &[0, 200],
                    ..candidate("a", weight, Some(1))
                },
                candidate("b", other_weight, Some(0)),
            ];
            let changes = distribute(&mut BitrateAllocator::default(), 110, &candidates, 0);

            assert_eq!(changes.is_empty(), is_kept, "{weight} {other_weight}");
        }
    }

    #[test]
    fn options_are_kept_just_for_a_while() {
        const START_US: i64 = 100_000_000;

        let mut allocator = BitrateAllocator::default();

        for (after_us, available_bitrate, is_kept, expected_timeout_us) in [
            (0, 100, true, None),
            (1_000_000, 99, true, Some(8_000_000)),
            (7_999_999, 50, true, Some(8_000_000)),
            // It fits again.
            (8_000_000, 100, true, None),
            (9_000_000, 99, true, Some(16_000_000)),
            (16_000_000, 99, false, None),
        ] {
            let now_us = START_US + after_us;

            allocator.handle_timeout(now_us);

            let changes = distribute(
                &mut allocator,
                available_bitrate,
                &[candidate("a", 1, Some(1))],
                now_us,
            );

            assert_eq!(changes.is_empty(), is_kept, "{after_us}");
            assert_eq!(
                allocator.next_timeout(),
                expected_timeout_us.map(|timeout_us| START_US + timeout_us),
                "{after_us}"
            );
        }
    }

    #[test]
    fn the_time_of_each_candidate_is_its_own() {
        let with_cost = |id, options| AllocationCandidate {
            options,
            ..candidate(id, 1, Some(1))
        };
        let [a, b] = [with_cost("a", &[0, 100]), with_cost("b", &[0, 100])];
        let [big_a, big_b] = [with_cost("a", &[0, 300]), with_cost("b", &[0, 300])];

        for (available_bitrate, steps, expected_last) in [
            // Just one of them fits. It is always the same one.
            (199, [[a, b]; 6], vec![(1, 0)]),
            // Until the end it was the other one.
            (
                299,
                [
                    [big_a, b],
                    [big_a, b],
                    [big_a, b],
                    [big_a, b],
                    [big_a, b],
                    [a, big_b],
                ],
                vec![],
            ),
        ] {
            let mut allocator = BitrateAllocator::default();
            let results: Vec<_> = (0..)
                .step_by(KEEP_TIME_US as usize / 5)
                .zip(&steps)
                .map(|(now_us, candidates)| {
                    distribute(&mut allocator, available_bitrate, candidates, now_us)
                })
                .collect();

            assert!(results[..5].iter().all(Vec::is_empty), "{results:?}");
            assert_eq!(results[5], expected_last);
        }
    }

    #[test]
    fn timeouts() {
        let mut allocator = BitrateAllocator::default();

        for candidates in [&[candidate("a", 1, Some(1))][..], &[]] {
            distribute(&mut allocator, 99, &[candidate("a", 1, Some(1))], 0);

            let timeout_us = allocator.next_timeout().unwrap();

            assert!(!allocator.handle_timeout(timeout_us - 1));
            assert!(allocator.handle_timeout(timeout_us));
            // It is notified just once.
            assert_eq!(allocator.next_timeout(), None);
            assert!(!allocator.handle_timeout(timeout_us));
            distribute(&mut allocator, 99, candidates, timeout_us);
            assert_eq!(allocator.next_timeout(), None);
        }
    }

    #[test]
    fn rotation() {
        let mut allocator = BitrateAllocator::default();
        let candidates = [candidate("a", 1, None), candidate("b", 1, None)];

        for expected in [[(0, 3), (1, 2)], [(0, 2), (1, 3)], [(0, 3), (1, 2)]] {
            let mut result = distribute(&mut allocator, 600, &candidates, 0);

            result.sort_unstable();
            assert_eq!(result, expected);
        }
    }

    /// Distributes the bitrate until nothing changes and returns the number of distributions that
    /// changed something, along with the resulting options.
    fn distribute_until_stable(
        available_bitrate: i64,
        weights: &[u8],
        options: &[Vec<i64>],
    ) -> (usize, Vec<Option<usize>>) {
        const IDS: [&str; 5] = ["a", "b", "c", "d", "e"];

        let mut allocator = BitrateAllocator::default();
        let mut current_options = vec![None; options.len()];
        let mut num_changes = 0;
        let mut num_without_changes = 0;

        // So that all orders are tried.
        while num_without_changes <= options.len() {
            let candidates: Vec<_> = (0..options.len())
                .map(|index| AllocationCandidate {
                    id: IDS[index],
                    weight: weights[index],
                    options: &options[index],
                    current_option: current_options[index],
                    is_sending: current_options[index].is_some_and(|option| option > 0),
                    can_keep_sending: current_options[index] > Some(0),
                    must_keep_sending: false,
                    may_resume: false,
                    is_all_or_nothing: false,
                })
                .collect();
            let changes = distribute(&mut allocator, available_bitrate, &candidates, 0);

            if changes.is_empty() {
                num_without_changes += 1;
            } else {
                num_without_changes = 0;
                num_changes += 1;
            }

            assert!(
                num_changes < 20,
                "{available_bitrate} {weights:?} {options:?} {current_options:?}"
            );

            for (index, option) in changes {
                current_options[index] = Some(option);
            }
        }

        (num_changes, current_options)
    }

    #[test]
    fn candidates_do_not_take_turns() {
        let options = vec![OPTIONS.to_vec(); 2];

        for (available_bitrate, expected) in [
            // Just enough for one of them.
            (150, [Some(1), Some(0)]),
            // Just one of them can take the second option.
            (300, [Some(2), Some(1)]),
        ] {
            assert_eq!(
                distribute_until_stable(available_bitrate, &[1, 1], &options),
                (1, expected.to_vec())
            );
        }
    }

    /// No matter how different the candidates are.
    #[test]
    fn distributions_become_stable() {
        let mut state = 1u32;
        let mut random = |max: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) % max
        };

        for _ in 0..2000 {
            let num_candidates = 2 + random(4);
            let weights: Vec<_> = (0..num_candidates).map(|_| 1 + random(2) as u8).collect();
            let options: Vec<Vec<_>> = (0..num_candidates)
                .map(|_| {
                    let mut bitrate = 0;
                    let mut options = vec![0];

                    for _ in 0..1 + random(4) {
                        bitrate += i64::from(20 + random(300));
                        options.push(bitrate);
                    }

                    options
                })
                .collect();

            distribute_until_stable(random(2500).into(), &weights, &options);
        }
    }
}
