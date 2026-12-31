//! Extension of VP8 and VP9 picture ids to 15 bits.

const ONE_BYTE_MAX_PICTURE_ID: u16 = 0x7F;
const TWO_BYTES_MAX_PICTURE_ID: u16 = 0x7FFF;

/// The sender chooses in every packet whether its picture id has 7 or 15 bits. Without extending the
/// former ones, the pictures that follow a wrap would look older than the ones before it.
#[derive(Debug, Default, Clone)]
pub(crate) struct PictureIdUnwrapper {
    /// Highest picture id already unwrapped, and whether it was received with 15 bits.
    max: Option<(u16, bool)>,
}

impl PictureIdUnwrapper {
    /// Makes the next picture id start the sequence. Needed when the sender restarts the stream.
    pub(crate) fn reset(&mut self) {
        self.max = None;
    }

    /// Takes the picture id as received and whether it had 15 bits.
    pub(crate) fn unwrap(&mut self, picture_id: u16, has_two_bytes: bool) -> u16 {
        let Some((max, max_has_two_bytes)) = self.max else {
            self.max = Some((picture_id, has_two_bytes));

            return picture_id;
        };
        // Only the bits that both picture ids have can be compared.
        let max_value = if has_two_bytes && max_has_two_bytes {
            TWO_BYTES_MAX_PICTURE_ID
        } else {
            ONE_BYTE_MAX_PICTURE_ID
        };
        let distance = picture_id.wrapping_sub(max) & max_value;

        // More than half a cycle ahead means that it is behind, so the packet was reordered.
        if distance > max_value / 2 {
            return max.wrapping_add(distance).wrapping_sub(max_value + 1)
                & TWO_BYTES_MAX_PICTURE_ID;
        }

        let unwrapped = max.wrapping_add(distance) & TWO_BYTES_MAX_PICTURE_ID;

        self.max = Some((unwrapped, has_two_bytes));

        unwrapped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(items: &[(u16, bool, u16)]) {
        let mut unwrapper = PictureIdUnwrapper::default();

        for (picture_id, has_two_bytes, expected) in items {
            assert_eq!(unwrapper.unwrap(*picture_id, *has_two_bytes), *expected);
        }
    }

    #[test]
    fn picture_ids_are_extended() {
        // Wrap of 7 bits, with a reordered packet.
        validate(&[
            (126, false, 126),
            (127, false, 127),
            (0, false, 128),
            (127, false, 127),
            (1, false, 129),
        ]);
        validate(&[
            (32766, true, 32766),
            (32767, true, 32767),
            (0, true, 0),
            (1, true, 1),
        ]);
        // Changes of width.
        validate(&[(127, false, 127), (128, true, 128), (129, true, 129)]);
        validate(&[(300, true, 300), (45, false, 301), (46, false, 302)]);
    }

    #[test]
    fn extended_picture_ids_wrap() {
        let mut unwrapper = PictureIdUnwrapper::default();

        for picture_id in 0..=TWO_BYTES_MAX_PICTURE_ID {
            assert_eq!(unwrapper.unwrap(picture_id % 128, false), picture_id);
        }

        assert_eq!(unwrapper.unwrap(0, false), 0);
        unwrapper.unwrap(100, false);
        unwrapper.reset();
        assert_eq!(unwrapper.unwrap(5, false), 5);
    }
}
