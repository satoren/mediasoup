//! Mapping of received sequence numbers to the ones sent, which have no gaps for the dropped ones.

use crate::utils::number::SeqNumber;
use std::collections::VecDeque;

/// `BITS` is the length of the sequence numbers, up to 16.
#[derive(Debug, Default, Clone)]
pub(crate) struct SeqManager<const BITS: u32 = 16> {
    /// Whether at least one input has been forwarded.
    started: bool,
    /// Offset added to every output once generated.
    initial_output: u16,
    /// Offset added to an input to generate its output, before discounting the pending dropped inputs
    /// below it.
    base: u16,
    /// Highest output generated, before adding `initial_output`.
    max_output: u16,
    /// Highest input seen, whether forwarded or dropped.
    max_input: u16,
    /// Highest forwarded input. It is lower than `max_input` when a higher input was dropped, possibly
    /// by more than half a cycle. It must then be raised along with `max_input`, since comparing with
    /// it can no longer tell that it is behind.
    max_forwarded: u16,
    /// Sorted, and at most half a cycle of them.
    dropped: VecDeque<u16>,
}

impl<const BITS: u32> SeqManager<BITS> {
    const MAX_VALUE: u16 = u16::MAX >> (u16::BITS - BITS);

    pub(crate) fn new(initial_output: u16) -> Self {
        Self {
            initial_output,
            ..Self::default()
        }
    }

    pub(crate) fn is_higher(lhs: u16, rhs: u16) -> bool {
        lhs.is_higher_than_n::<BITS>(rhs)
    }

    pub(crate) fn is_lower(lhs: u16, rhs: u16) -> bool {
        lhs.is_lower_than_n::<BITS>(rhs)
    }

    /// Makes the input that follows the given one come out right after the highest output so far.
    pub(crate) fn sync(&mut self, input: u16) {
        let input = input & Self::MAX_VALUE;

        self.base = self.max_output.wrapping_sub(input) & Self::MAX_VALUE;
        self.max_input = input;
        self.max_forwarded = input;
        self.dropped.clear();
    }

    /// Tells that the given input is not going to be forwarded, so no gap is left for it.
    pub(crate) fn drop(&mut self, input: u16) {
        let input = input & Self::MAX_VALUE;

        if Self::is_higher(input, self.max_input) {
            self.max_input = input;
        }
        // An out of order drop only counts if it is higher than the highest forwarded input. Otherwise
        // it would move the output of the next inputs back.
        else if !Self::is_higher(input, self.max_forwarded) {
            return;
        }

        // NOTE: Clear before inserting, since a newer drop can sort before the ones of a previous
        // cycle, which would never be cleared then.
        self.clear_dropped();

        let index = self.dropped_index(input);

        if self.dropped.get(index) != Some(&input) {
            self.dropped.insert(index, input);
        }
    }

    /// Output of the given input. `None` if it was dropped.
    pub(crate) fn input(&mut self, input: u16) -> Option<u16> {
        let input = input & Self::MAX_VALUE;
        let mut dropped_count = 0;

        if !self.dropped.is_empty() {
            if self.started && Self::is_higher(input, self.max_input) {
                self.max_input = input;
                self.max_forwarded = input;
            }

            self.clear_dropped();

            dropped_count = self.dropped_index(input);

            if self.dropped.get(dropped_count) == Some(&input) {
                return None;
            }
        }

        let output = input
            .wrapping_add(self.base)
            .wrapping_sub(dropped_count as u16)
            & Self::MAX_VALUE;

        if !self.started {
            self.started = true;
            self.max_input = input;
            self.max_forwarded = input;
            self.max_output = output;
        } else {
            if Self::is_higher(input, self.max_input) {
                self.max_input = input;
                self.max_forwarded = input;
            } else if Self::is_higher(input, self.max_forwarded) {
                self.max_forwarded = input;
            }

            if Self::is_higher(output, self.max_output) {
                self.max_output = output;
            }
        }

        Some(output.wrapping_add(self.initial_output) & Self::MAX_VALUE)
    }

    pub(crate) fn max_input(&self) -> u16 {
        self.max_input
    }

    pub(crate) fn max_output(&self) -> u16 {
        self.max_output.wrapping_add(self.initial_output) & Self::MAX_VALUE
    }

    /// Number of dropped inputs below the given one.
    fn dropped_index(&self, input: u16) -> usize {
        self.dropped
            .partition_point(|dropped| Self::is_lower(*dropped, input))
    }

    /// Removes the dropped inputs higher than `max_input`, which belong to a previous cycle.
    fn clear_dropped(&mut self) {
        while self
            .dropped
            .front()
            .is_some_and(|dropped| Self::is_higher(*dropped, self.max_input))
        {
            self.dropped.pop_front();
            self.base = self.base.wrapping_sub(1) & Self::MAX_VALUE;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    enum Step {
        /// Input and its expected output.
        In(u16, u16),
        /// Same but once synced with the previous input.
        Sync(u16, u16),
        Drop(u16),
        /// Input that was dropped.
        Gone(u16),
    }

    use Step::{Drop, Gone, In, Sync};

    fn validate<const BITS: u32>(steps: &[Step]) {
        // The outputs are the same ones, but shifted, when there is an initial output.
        for initial_output in [0, 1, 1000, 32000, 65000] {
            let mut manager = SeqManager::<BITS>::new(initial_output);

            for (index, step) in steps.iter().enumerate() {
                let (input, output) = match *step {
                    Drop(input) => {
                        manager.drop(input);
                        continue;
                    }
                    Sync(input, output) => {
                        manager.sync(input.wrapping_sub(1));
                        (input, Some(output))
                    }
                    In(input, output) => (input, Some(output)),
                    Gone(input) => (input, None),
                };
                let output = output.map(|output| {
                    output.wrapping_add(initial_output) & SeqManager::<BITS>::MAX_VALUE
                });

                assert_eq!(manager.input(input), output, "{BITS} bits, step {index}");
            }
        }
    }

    #[test]
    fn comparison() {
        assert!(SeqManager::<16>::is_higher(0, 65000));
        assert!(SeqManager::<15>::is_higher(0, 32500));
        assert!(SeqManager::<15>::is_lower(32500, 0));
    }

    #[test]
    fn sync_and_drop() {
        let cases: &[&[Step]] = &[
            &[In(0, 0), In(1, 1), In(2, 2), In(3, 3)],
            &[In(0, 0), In(1, 1), In(2, 2), Sync(80, 3), In(81, 4)],
            &[
                In(0, 0),
                In(1, 1),
                In(2, 2),
                In(3, 3),
                Sync(4, 4),
                In(5, 5),
                In(6, 6),
                Sync(7, 7),
                Drop(8),
                In(9, 8),
                Drop(11),
                In(10, 9),
                In(12, 10),
            ],
            &[In(0, 0), In(1, 1), In(1000, 1000), In(1001, 1001)],
            // Drop before and after a jump.
            &[
                In(0, 0),
                Drop(1),
                In(100, 99),
                In(100, 99),
                Drop(103),
                In(101, 100),
            ],
            &[In(0, 0), In(1, 1), Drop(100), Drop(103), In(101, 100)],
            // Older and newer than the dropped one.
            &[In(0, 0), Drop(2), In(3, 2), In(4, 3), In(1, 1)],
            &[
                Sync(10, 1),
                In(11, 2),
                In(12, 3),
                In(13, 4),
                Drop(14),
                In(15, 5),
                In(12, 3),
            ],
            &[
                In(0, 0),
                In(3, 3),
                In(7, 7),
                Drop(6),
                In(8, 8),
                In(10, 10),
                In(9, 9),
                In(11, 11),
                Sync(0, 12),
                In(2, 14),
                In(10, 22),
                Drop(9),
                Sync(61, 23),
                In(65, 27),
                Sync(11, 28),
                In(15, 32),
                Sync(1, 33),
                In(5, 37),
                Sync(32767, 38),
                In(32768, 39),
                In(32769, 40),
                Sync(0, 41),
                In(1, 42),
                Drop(3),
                In(4, 44),
                In(7, 47),
            ],
        ];

        for steps in cases {
            validate::<16>(steps);
            validate::<15>(steps);
        }
    }

    #[test]
    fn wrap() {
        validate::<16>(&[
            In(65533, 65533),
            In(65534, 65534),
            In(65535, 65535),
            In(0, 0),
            In(1, 1),
        ]);
        validate::<16>(&[In(4, 4), In(3, 3), In(65535, 65535)]);
        validate::<16>(&[
            Sync(65530, 1),
            In(65531, 2),
            In(65532, 3),
            Drop(65533),
            Drop(65534),
            In(65535, 4),
            In(0, 5),
            In(3, 8),
        ]);
        validate::<15>(&[
            Sync(32762, 1),
            In(32763, 2),
            In(32764, 3),
            Drop(32765),
            Drop(32766),
            In(32767, 4),
            In(0, 5),
            In(3, 8),
        ]);
    }

    #[test]
    fn many_drops() {
        let mut steps = vec![In(1, 1)];

        steps.extend((2..=9).map(Drop));
        steps.extend((120..140).map(|input| In(input, input - 8)));
        validate::<8>(&steps);
        validate::<15>(&steps);
        validate::<16>(&steps);

        // Half a cycle ahead.
        for (start, bits) in [(32768, 16), (16384, 15)] {
            steps.truncate(9);
            steps.extend((start..start + 12).map(|input| In(input, input - 8)));

            if bits == 16 {
                validate::<16>(&steps);
            } else {
                validate::<15>(&steps);
            }
        }
    }

    #[test]
    fn multiple_cycles() {
        fn run<const BITS: u32>() {
            let mut manager = SeqManager::<BITS>::default();

            manager.sync(u16::MAX);
            assert_eq!(manager.input(0), Some(1));

            for input in 1..SeqManager::<BITS>::MAX_VALUE as u32 * 3 {
                let input = input as u16 & SeqManager::<BITS>::MAX_VALUE;

                assert_eq!(
                    manager.input(input),
                    Some(input.wrapping_add(1) & SeqManager::<BITS>::MAX_VALUE)
                );
                assert_eq!(manager.max_input(), input);
            }
        }

        run::<15>();
        run::<16>();
    }

    #[test]
    fn drops_of_previous_cycles_are_cleared() {
        validate::<3>(&[
            In(1, 1),
            Drop(2),
            In(3, 2),
            In(4, 3),
            In(5, 4),
            In(6, 5),
            In(7, 6),
            In(0, 7),
            In(1, 0),
            In(2, 1),
            In(3, 2),
        ]);
        validate::<16>(&[
            In(36964, 36964),
            Drop(25923),
            In(25701, 25701),
            Drop(17170),
            In(25923, 25923),
            Drop(4728),
            In(17170, 17170),
            Drop(30738),
            In(4728, 4728),
            Drop(4806),
            In(30738, 30738),
            Drop(50886),
            In(4806, 4805),
            Drop(50774),
            Gone(50886),
            Drop(22136),
            In(50774, 50772),
            Drop(30910),
            Gone(22136),
            Drop(48862),
            In(30910, 30908),
            Drop(56832),
            In(48862, 48860),
            Drop(2),
            Gone(56832),
            Drop(530),
            Gone(2),
        ]);
        validate::<16>(&[
            In(36960, 36960),
            Drop(3328),
            In(24589, 24588),
            Drop(120),
            Gone(3328),
            Drop(30848),
            In(120, 120),
        ]);
        validate::<16>(&[In(36964, 36964), Drop(65396), In(25855, 25854)]);
        // A newer drop sorts before the one of the previous cycle.
        validate::<8>(&[In(190, 190), Drop(200), In(40, 39), Drop(86), In(198, 196)]);
        validate::<16>(&[
            In(48640, 48640),
            Drop(51200),
            In(10240, 10239),
            Drop(22016),
            In(50688, 50686),
        ]);
    }

    #[test]
    fn out_of_order_drops() {
        let mut cases = vec![
            // Several drops of the same gap.
            vec![In(0, 0), Drop(2), Drop(1), In(3, 1)],
            // Only those higher than the highest forwarded input are accounted.
            vec![
                In(0, 0),
                In(1, 1),
                Drop(4),
                In(3, 3),
                Drop(2),
                In(5, 4),
                In(6, 5),
            ],
            vec![In(0, 0), Drop(4), In(3, 3), Drop(3), In(5, 4)],
            vec![
                In(0, 0),
                Drop(10),
                In(5, 5),
                Drop(7),
                In(6, 6),
                In(8, 7),
                In(9, 8),
                In(11, 9),
            ],
        ];
        let range = |range: std::ops::RangeInclusive<u16>, offset: u16| {
            range
                .map(move |input| In(input, input - offset))
                .collect::<Vec<_>>()
        };
        let drops = |inputs: &[u16]| inputs.iter().map(|input| Drop(*input)).collect::<Vec<_>>();

        cases.push(
            [
                range(0..=2, 0),
                range(4..=5, 0),
                drops(&[6, 7, 8, 3, 9]),
                vec![In(10, 6)],
            ]
            .concat(),
        );
        cases.push([range(1..=4, 0), drops(&[5, 6, 7, 8, 0]), vec![In(9, 5)]].concat());
        cases.push(
            [
                vec![In(0, 0), Drop(31), In(27, 27), In(30, 30)],
                (1..=26).chain(28..=29).map(Drop).collect(),
                range(32..=33, 1),
            ]
            .concat(),
        );
        cases.push(
            [
                range(1..=19, 0),
                range(21..=26, 0),
                drops(&[27, 28, 29]),
                vec![In(20, 20)],
                (30..=36).chain(38..=42).chain(44..=46).map(Drop).collect(),
                range(47..=49, 18),
                range(51..=54, 18),
                (55..=59)
                    .chain([37])
                    .chain(60..=64)
                    .chain([43])
                    .map(Drop)
                    .collect(),
                vec![In(50, 32)],
            ]
            .concat(),
        );

        for steps in &cases {
            validate::<16>(steps);
            validate::<15>(steps);
        }

        // The highest forwarded input is more than half a cycle behind the highest one.
        validate::<16>(&[In(36960, 36960), Drop(3328), Drop(24589), In(24590, 24588)]);
    }

    #[test]
    fn drops_after_sync() {
        let mut manager = SeqManager::<16>::default();

        // Older than the sync point.
        assert_eq!(manager.input(0), Some(0));
        manager.drop(100);
        manager.sync(100);
        manager.drop(50);
        assert_eq!(manager.input(101), Some(1));

        manager = SeqManager::default();
        assert_eq!(manager.input(1000), Some(1000));
        manager.sync(0);
        manager.drop(5);
        assert_eq!(manager.input(3), Some(1003));
        manager.drop(4);
        assert_eq!(manager.input(6), Some(1004));
    }

    #[test]
    fn max_values() {
        let mut manager = SeqManager::<16>::new(1000);

        assert_eq!(manager.input(100), Some(1100));
        assert_eq!(manager.max_output(), 1100);
        manager.drop(105);
        assert_eq!((manager.max_input(), manager.max_output()), (105, 1100));
        // Accounted since it is higher than the highest forwarded input.
        manager.drop(101);
        assert_eq!(manager.input(106), Some(1104));
        // Not accounted since a higher one was forwarded.
        manager.drop(103);
        assert_eq!(manager.input(107), Some(1105));
    }
}
