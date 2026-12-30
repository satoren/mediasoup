//! Sequence numbers extended to 64 bits, so that they can be compared and sorted as usual.

/// Turns wrapped sequence numbers into 64 bits ones, being the first one unwrapped to itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unwrapper<T> {
    last: Option<(T, i64)>,
}

impl<T> Default for Unwrapper<T> {
    fn default() -> Self {
        Self { last: None }
    }
}

macro_rules! impl_unwrapper {
    ($($type:ty),+) => {$(
        // NOTE: Not all types use all of them.
        #[allow(dead_code)]
        impl Unwrapper<$type> {
            pub(crate) fn unwrap(&mut self, value: $type) -> i64 {
                let unwrapped = self.peek_unwrap(value);

                self.last = Some((value, unwrapped));

                unwrapped
            }

            /// Same as `unwrap()` but without updating the state.
            pub(crate) fn peek_unwrap(&self, value: $type) -> i64 {
                const HALF: i64 = 1 << (<$type>::BITS - 1);

                let Some((last_value, last_unwrapped)) = self.last else {
                    return i64::from(value);
                };
                let mut delta = i64::from(value) - i64::from(last_value);

                // NOTE: A difference of exactly half of the range is not wrapped.
                if delta < -HALF {
                    delta += HALF * 2;
                } else if delta > HALF {
                    delta -= HALF * 2;
                }

                last_unwrapped + delta
            }

            pub(crate) fn reset(&mut self) {
                self.last = None;
            }
        }
    )+};
}

impl_unwrapper!(u8, u16, u32);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_wraps_in_both_directions() {
        let mut unwrapper = Unwrapper::<u16>::default();

        assert_eq!(unwrapper.unwrap(65534), 65534);
        assert_eq!(unwrapper.unwrap(1), 65537);
        assert_eq!(unwrapper.peek_unwrap(65535), 65535);
        assert_eq!(unwrapper.unwrap(2), 65538);
        assert_eq!(unwrapper.unwrap(65535), 65535);
        assert_eq!(unwrapper.unwrap(65535 - 30000), 35535);

        unwrapper.reset();
        assert_eq!(unwrapper.unwrap(0), 0);
        assert_eq!(unwrapper.unwrap(u16::MAX), -1);
    }

    #[test]
    fn neighbours_are_always_higher_or_lower() {
        let mut unwrapper = Unwrapper::<u16>::default();

        for expected in 0..65536 * 3 {
            let value = expected as u16;

            assert_eq!(unwrapper.unwrap(value), expected);

            // NOTE: They change the state, and the next one must be unwrapped properly anyway.
            for diff in [1, 5, 10, 100] {
                assert_eq!(
                    unwrapper.unwrap(value.wrapping_add(diff)),
                    expected + i64::from(diff)
                );
                assert_eq!(
                    unwrapper.unwrap(value.wrapping_sub(diff)),
                    expected - i64::from(diff)
                );
            }
        }
    }
}
