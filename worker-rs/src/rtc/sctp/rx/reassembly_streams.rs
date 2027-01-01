//! Reassembles the messages of each stream out of the received DATA or I-DATA chunks.

mod interleaved;
mod traditional;

use crate::rtc::sctp::packet::chunk::SkippedStream;
use crate::rtc::sctp::packet::user_data::UserData;
use crate::rtc::sctp::types::Message;
use interleaved::InterleavedReassemblyStreams;
use traditional::TraditionalReassemblyStreams;

/// Assembled messages are appended to the given `messages`. The returned values are those of the
/// payload bytes that are waiting to be assembled, in order to limit the memory used.
#[derive(Debug, Clone)]
pub(super) enum ReassemblyStreams {
    Traditional(TraditionalReassemblyStreams),
    Interleaved(InterleavedReassemblyStreams),
}

impl ReassemblyStreams {
    pub(super) fn new(use_message_interleaving: bool) -> Self {
        if use_message_interleaving {
            Self::Interleaved(InterleavedReassemblyStreams::default())
        } else {
            Self::Traditional(TraditionalReassemblyStreams::default())
        }
    }

    /// Returns the variation of queued bytes, that is negative if the chunk completes a message.
    pub(super) fn add_data(
        &mut self,
        tsn: i64,
        data: UserData,
        messages: &mut Vec<Message>,
    ) -> isize {
        match self {
            Self::Traditional(streams) => streams.add_data(tsn, data, messages),
            Self::Interleaved(streams) => streams.add_data(data, messages),
        }
    }

    /// Removes the skipped messages, which may unblock others. Returns how many bytes are not
    /// queued anymore.
    pub(super) fn handle_forward_tsn(
        &mut self,
        new_cumulative_tsn: i64,
        skipped_streams: &[SkippedStream],
        messages: &mut Vec<Message>,
    ) -> usize {
        match self {
            Self::Traditional(streams) => {
                streams.handle_forward_tsn(new_cumulative_tsn, skipped_streams, messages)
            }
            Self::Interleaved(streams) => streams.handle_forward_tsn(skipped_streams, messages),
        }
    }

    /// Makes the sequence numbers of the given streams (all of them if none is given) start again.
    pub(super) fn reset_streams(&mut self, stream_ids: &[u16]) {
        match self {
            Self::Traditional(streams) => streams.reset_streams(stream_ids),
            Self::Interleaved(streams) => streams.reset_streams(stream_ids),
        }
    }
}

/// Creates a message with the given fragments, that must be sorted, and returns its length.
fn assemble_message(
    fragments: impl IntoIterator<Item = UserData>,
    messages: &mut Vec<Message>,
) -> usize {
    let mut fragments = fragments.into_iter();
    let Some(first) = fragments.next() else {
        return 0;
    };
    let mut payload = first.payload;

    for fragment in fragments {
        payload.extend(fragment.payload);
    }

    let len = payload.len();

    messages.push(Message {
        stream_id: first.stream_id,
        // NOTE: Only the first I-DATA chunk has it.
        ppid: first.ppid,
        payload,
    });

    len
}

/// Number of payload bytes in the given fragments.
fn payload_len<'a>(fragments: impl IntoIterator<Item = &'a UserData>) -> usize {
    fragments
        .into_iter()
        .map(|fragment| fragment.payload.len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates the fragments of a message with one byte each. TSNs start at `first_tsn`.
    fn fragments(
        first_tsn: i64,
        sequence_number: u16,
        is_unordered: bool,
        payload: &[u8],
    ) -> Vec<(i64, UserData)> {
        (0..payload.len())
            .map(|index| {
                (
                    first_tsn + index as i64,
                    UserData {
                        stream_id: 1,
                        ssn: sequence_number,
                        mid: u32::from(sequence_number),
                        fsn: index as u32,
                        ppid: 53,
                        payload: vec![payload[index]],
                        is_beginning: index == 0,
                        is_end: index == payload.len() - 1,
                        is_unordered,
                    },
                )
            })
            .collect()
    }

    fn skip(sequence_number: u16, unordered: bool) -> [SkippedStream; 1] {
        [SkippedStream {
            unordered,
            stream_id: 1,
            ssn: sequence_number,
            mid: u32::from(sequence_number),
        }]
    }

    struct Test {
        streams: ReassemblyStreams,
        messages: Vec<Message>,
    }

    impl Test {
        fn new(use_message_interleaving: bool) -> Self {
            Self {
                streams: ReassemblyStreams::new(use_message_interleaving),
                messages: Vec::new(),
            }
        }

        fn add(&mut self, (tsn, data): &(i64, UserData)) -> isize {
            self.streams
                .add_data(*tsn, data.clone(), &mut self.messages)
        }

        fn forward(&mut self, tsn: i64, skipped_streams: &[SkippedStream]) -> usize {
            self.streams
                .handle_forward_tsn(tsn, skipped_streams, &mut self.messages)
        }

        fn take_payloads(&mut self) -> Vec<Vec<u8>> {
            self.messages
                .drain(..)
                .map(|message| {
                    assert_eq!((message.stream_id, message.ppid), (1, 53));

                    message.payload
                })
                .collect()
        }
    }

    #[test]
    fn unordered_messages() {
        for interleaving in [false, true] {
            let mut test = Test::new(interleaving);
            let first = fragments(1, 0, true, &[1, 2, 3, 4]);
            let second = fragments(5, 1, true, &[5]);

            assert_eq!(test.add(&first[0]), 1);
            assert_eq!(test.add(&first[2]), 1);
            // Same one again.
            assert_eq!(test.add(&first[2]), 0);
            assert_eq!(test.add(&second[0]), 0);
            assert_eq!(test.add(&first[1]), 1);
            assert_eq!(test.take_payloads(), [vec![5]]);
            assert_eq!(test.add(&first[3]), -3);
            assert_eq!(test.take_payloads(), [vec![1, 2, 3, 4]]);

            // Delete one.
            for fragment in &first[..3] {
                assert_eq!(test.add(fragment), 1);
            }
            assert_eq!(test.forward(3, &skip(0, true)), 3);
            assert_eq!(test.add(&first[3]), 1);
            assert_eq!(test.take_payloads(), Vec::<Vec<u8>>::new());
        }
    }

    #[test]
    fn consecutive_unordered_fragments_of_different_streams() {
        let mut test = Test::new(false);
        let first = fragments(1, 0, true, &[1, 2]);
        let mut second = fragments(2, 0, true, &[3, 4]);

        // The end of the second message follows the beginning of the first one.
        for (tsn, data) in &mut second {
            *tsn = 2;
            data.stream_id = 2;
        }

        assert_eq!(test.add(&first[0]), 1);
        assert_eq!(test.add(&second[1]), 1);
        assert!(test.messages.is_empty());
        assert_eq!(test.forward(1, &[]), 1);
        assert_eq!(test.forward(2, &[]), 1);
        assert_eq!(test.forward(3, &[]), 0);
    }

    #[test]
    fn unordered_messages_in_any_order() {
        // Two messages of 3 fragments.
        let all = [
            fragments(1, 0, true, &[1, 2, 3]),
            fragments(4, 1, true, &[4, 5, 6]),
        ]
        .concat();

        for interleaving in [false, true] {
            // Visit the fragments by steps that are coprime with their number, and from any one.
            for (step, start) in (0..6).flat_map(|start| [(1, start), (5, start)]) {
                let mut test = Test::new(interleaving);
                let queued_bytes = (0..6)
                    .map(|index| test.add(&all[(start + index * step) % 6]))
                    .sum::<isize>();
                let mut payloads = test.take_payloads();

                payloads.sort();
                assert_eq!(queued_bytes, 0);
                assert_eq!(payloads, [[1, 2, 3], [4, 5, 6]]);
            }
        }
    }

    #[test]
    fn many_fragments_without_beginning() {
        const COUNT: usize = 50_000;

        // They cannot be assembled, and it must not take longer and longer to find it out. It would
        // take minutes if they were walked every time.
        let all = fragments(1, 0, true, &vec![1; COUNT + 1]);

        for is_reversed in [false, true] {
            let mut test = Test::new(/*use_message_interleaving*/ false);
            let mut add = |fragment| assert_eq!(test.add(fragment), 1);

            if is_reversed {
                all[1..COUNT].iter().rev().for_each(&mut add);
            } else {
                all[1..COUNT].iter().for_each(&mut add);
            }
            assert_eq!(test.forward(COUNT as i64 - 9, &[]), COUNT - 10);
            assert!(test.messages.is_empty());
        }

        // The last ones are received before those in the middle.
        let mut test = Test::new(/*use_message_interleaving*/ false);

        for fragment in all[..10].iter().chain(&all[20..]).chain(&all[10..20]) {
            test.add(fragment);
        }
        assert_eq!(test.take_payloads(), [vec![1; COUNT + 1]]);
    }

    #[test]
    fn ordered_messages() {
        for interleaving in [false, true] {
            let mut test = Test::new(interleaving);
            let messages = [
                fragments(1, 0, false, &[1, 2, 3, 4]),
                fragments(5, 1, false, &[5]),
                fragments(6, 2, false, &[6, 7]),
                fragments(8, 3, false, &[8]),
            ];

            for fragment in [
                &messages[2][1],
                &messages[2][0],
                &messages[1][0],
                &messages[0][0],
                &messages[0][3],
                &messages[0][1],
            ] {
                assert_eq!(test.add(fragment), 1);
            }
            // Same ones again.
            assert_eq!(test.add(&messages[1][0]), 0);
            assert_eq!(test.add(&messages[0][1]), 0);
            assert_eq!(test.take_payloads(), Vec::<Vec<u8>>::new());
            assert_eq!(test.add(&messages[0][2]), -6);
            assert_eq!(
                test.take_payloads(),
                [vec![1, 2, 3, 4], vec![5], vec![6, 7]]
            );
            assert_eq!(test.add(&messages[3][0]), 0);
            assert_eq!(test.take_payloads(), [vec![8]]);
        }
    }

    #[test]
    fn skipped_ordered_messages() {
        for interleaving in [false, true] {
            let messages = [
                fragments(1, 0, false, &[1, 2, 3, 4]),
                fragments(5, 1, false, &[5]),
                fragments(6, 2, false, &[6, 7]),
            ];

            // The first one, incomplete.
            let mut test = Test::new(interleaving);

            for fragment in &messages[0][1..] {
                assert_eq!(test.add(fragment), 1);
            }
            assert_eq!(test.forward(4, &skip(0, false)), 3);
            assert_eq!(test.take_payloads(), Vec::<Vec<u8>>::new());

            // It unblocks the others.
            let mut test = Test::new(interleaving);

            for fragment in messages.iter().flatten().skip(1) {
                assert_eq!(test.add(fragment), 1);
            }
            assert_eq!(test.forward(4, &skip(0, false)), 6);
            assert_eq!(test.take_payloads(), [vec![5], vec![6, 7]]);

            // Several ones.
            let mut test = Test::new(interleaving);

            for fragment in messages.iter().flatten().skip(1) {
                test.add(fragment);
            }
            assert_eq!(test.forward(7, &skip(2, false)), 6);
            assert_eq!(test.take_payloads(), Vec::<Vec<u8>>::new());
            assert_eq!(test.add(&fragments(8, 3, false, &[8])[0]), 0);
            assert_eq!(test.take_payloads(), [vec![8]]);
        }
    }

    #[test]
    fn reset_streams() {
        for interleaving in [false, true] {
            for stream_ids in [&[][..], &[7, 1]] {
                let mut test = Test::new(interleaving);

                for sequence_number in 0..3 {
                    test.add(&fragments(1, sequence_number, false, &[1])[0]);
                }
                assert_eq!(test.take_payloads().len(), 3);
                test.streams.reset_streams(&[7]);
                assert_eq!(test.add(&fragments(4, 4, false, &[4])[0]), 1);
                test.streams.reset_streams(stream_ids);
                test.add(&fragments(5, 0, false, &[5])[0]);
                assert_eq!(test.take_payloads(), [vec![5]]);
            }
        }
    }

    /// Fragment with its TSN, sequence number, FSN, flags (`B` and `E`) and payload.
    fn fragment(
        tsn: i64,
        sequence_number: u16,
        fsn: u32,
        flags: &str,
        payload: &[u8],
        is_unordered: bool,
    ) -> (i64, UserData) {
        (
            tsn,
            UserData {
                stream_id: 1,
                ssn: sequence_number,
                mid: sequence_number.into(),
                fsn,
                ppid: 53,
                payload: payload.to_vec(),
                is_beginning: flags.contains('B'),
                is_end: flags.contains('E'),
                is_unordered,
            },
        )
    }

    /// Three messages. The second fragment of the first one is the second item.
    fn three_messages() -> [(i64, UserData); 7] {
        [
            fragment(1, 0, 0, "B", &[1], false),
            fragment(2, 0, 1, "", &[2, 3, 4], false),
            fragment(3, 0, 2, "", &[5, 6], false),
            fragment(4, 0, 3, "E", &[7], false),
            fragment(5, 1, 0, "BE", &[1], false),
            fragment(6, 2, 0, "B", &[5, 6], false),
            fragment(7, 2, 1, "E", &[7], false),
        ]
    }

    #[test]
    fn sizes_of_fragments() {
        for interleaving in [false, true] {
            for is_unordered in [false, true] {
                let message = [
                    fragment(1, 0, 0, "B", &[1], is_unordered),
                    fragment(2, 0, 1, "", &[2, 3, 4], is_unordered),
                    fragment(3, 0, 2, "", &[5, 6], is_unordered),
                    fragment(4, 0, 3, "E", &[7], is_unordered),
                ];
                let mut test = Test::new(interleaving);

                assert_eq!(message.each_ref().map(|data| test.add(data)), [1, 3, 2, -6]);
                assert_eq!(test.take_payloads(), [[1, 2, 3, 4, 5, 6, 7]]);

                // Skip it.
                let mut test = Test::new(interleaving);

                for fragment in &message[..3] {
                    test.add(fragment);
                }

                // Unordered messages are not in the FORWARD-TSN, just in the I-FORWARD-TSN.
                let skipped = skip(0, is_unordered);
                let skipped = if is_unordered && !interleaving {
                    &[][..]
                } else {
                    &skipped
                };

                assert_eq!(test.forward(3, skipped), 6);
            }
        }
    }

    #[test]
    fn late_fragment_of_ordered_messages() {
        for interleaving in [false, true] {
            let add_all_but_second = || {
                let mut test = Test::new(interleaving);
                let mut messages = three_messages().to_vec();
                let late = messages.remove(1);
                let sizes = messages.iter().map(|data| test.add(data));

                assert_eq!(sizes.collect::<Vec<_>>(), [1, 2, 1, 1, 2, 1]);
                assert_eq!(test.take_payloads(), Vec::<Vec<u8>>::new());

                (test, late)
            };
            let (mut test, late) = add_all_but_second();

            assert_eq!(test.add(&late), -8);
            assert_eq!(
                test.take_payloads(),
                [vec![1, 2, 3, 4, 5, 6, 7], vec![1], vec![5, 6, 7]]
            );

            // Skip all of them.
            let (mut test, _) = add_all_but_second();

            assert_eq!(test.forward(8, &skip(2, false)), 8);
            assert_eq!(test.take_payloads(), Vec::<Vec<u8>>::new());

            // Skip just the first one.
            let (mut test, _) = add_all_but_second();

            assert_eq!(test.forward(4, &skip(0, false)), 8);
            assert_eq!(test.take_payloads(), [vec![1], vec![5, 6, 7]]);
        }
    }

    #[test]
    fn complete_messages_are_not_queued() {
        for interleaving in [false, true] {
            // Unordered ones are delivered as they arrive.
            let mut test = Test::new(interleaving);

            for (tsn, sequence_number) in [(1, 0), (3, 1), (2, 2), (4, 3)] {
                let payload = [tsn as u8];

                assert_eq!(
                    test.add(&fragment(tsn, sequence_number, 0, "BE", &payload, true)),
                    0
                );
                assert_eq!(test.take_payloads(), [payload]);
            }

            let mut test = Test::new(interleaving);

            for (tsn, size, payloads) in [
                (1, 0, &[1][..]),
                (3, 1, &[]),
                (2, -1, &[2, 3]),
                (4, 0, &[4]),
            ] {
                let data = fragment(tsn, tsn as u16 - 1, 0, "BE", &[tsn as u8], false);

                assert_eq!(test.add(&data), size);
                assert_eq!(test.take_payloads().concat(), payloads);
            }

            // The first message can be skipped before receiving anything.
            let mut test = Test::new(interleaving);

            assert_eq!(test.forward(1, &skip(0, false)), 0);
            assert_eq!(test.add(&fragment(2, 1, 0, "BE", &[2, 3, 4], false)), 0);
            assert_eq!(test.take_payloads(), [[2, 3, 4]]);
        }
    }
}
