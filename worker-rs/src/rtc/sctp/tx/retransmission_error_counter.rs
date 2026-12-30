//! Counts consecutive retransmission errors: expirations of the T3-rtx timer, missing heartbeats
//! and unanswered reset requests. The association must be closed once the limit is exceeded.

use crate::logger::ms_warn_tag;

const MS_CLASS: &str = "RTC::SCTP::RetransmissionErrorCounter";

#[derive(Debug, Clone)]
pub(crate) struct RetransmissionErrorCounter {
    /// `None` means no limit.
    limit: Option<u16>,
    counter: u64,
}

impl RetransmissionErrorCounter {
    pub(crate) fn new(limit: Option<u16>) -> Self {
        Self { limit, counter: 0 }
    }

    /// Returns `false` if there are too many errors.
    #[must_use]
    pub(crate) fn increment(&mut self, reason: &str) -> bool {
        self.counter += 1;

        if self.is_exhausted() {
            ms_warn_tag!(
                Sctp,
                "Increment",
                "too many retransmissions [counter:{}, limit:{:?}]: {reason}",
                self.counter,
                self.limit
            );

            return false;
        }

        true
    }

    pub(crate) fn is_exhausted(&self) -> bool {
        self.limit
            .is_some_and(|limit| self.counter > u64::from(limit))
    }

    pub(crate) fn clear(&mut self) {
        self.counter = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits() {
        for limit in [0, 1, 5] {
            let mut counter = RetransmissionErrorCounter::new(Some(limit));

            for _ in 0..2 {
                for _ in 0..limit {
                    assert!(counter.increment("test"));
                    assert!(!counter.is_exhausted());
                }

                assert!(!counter.increment("test"));
                assert!(counter.is_exhausted());
                assert!(!counter.increment("test"));
                counter.clear();
                assert!(!counter.is_exhausted());
            }
        }

        let mut counter = RetransmissionErrorCounter::new(None);

        assert!((0..100).all(|_| counter.increment("test")));
    }
}
