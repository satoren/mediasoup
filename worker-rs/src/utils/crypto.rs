//! Random generation.

/// Returns a cryptographically secure random number in the `0..len` range.
///
/// # Panics
/// If `len` is 0 or if the operating system fails to provide random data.
pub(crate) fn random_index(len: u32) -> u32 {
    assert!(
        len > 0,
        "cannot choose a random index out of an empty range"
    );

    // Discard the values in the incomplete last block so that the result is not biased.
    let limit = u32::MAX - u32::MAX % len;

    loop {
        let value = getrandom::u32().expect("failed to get random data");

        if value < limit {
            return value % len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_index_covers_the_whole_range() {
        let mut seen = [false; 5];

        for _ in 0..1000 {
            seen[random_index(5) as usize] = true;
        }

        assert_eq!(seen, [true; 5]);
        assert_eq!(random_index(1), 0);
        assert!(random_index(u32::MAX) < u32::MAX);
    }
}
