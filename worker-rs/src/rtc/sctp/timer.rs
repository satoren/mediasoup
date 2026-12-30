//! Timer that is restarted when it expires, optionally with exponential backoff.

use std::cmp::min;

const MAX_TIMEOUT_US: i64 = i64::MAX / 4;

#[derive(Debug, Clone)]
pub(crate) struct BackoffTimer {
    base_timeout_us: i64,
    exponential: bool,
    max_backoff_timeout_us: Option<i64>,
    /// `None` means no limit.
    max_restarts: Option<u16>,
    expires_at_us: Option<i64>,
    is_running: bool,
    expiration_count: u32,
}

impl BackoffTimer {
    pub(crate) fn exponential(
        base_timeout_us: i64,
        max_backoff_timeout_us: Option<i64>,
        max_restarts: Option<u16>,
    ) -> Self {
        Self {
            base_timeout_us,
            exponential: true,
            max_backoff_timeout_us,
            max_restarts,
            expires_at_us: None,
            is_running: false,
            expiration_count: 0,
        }
    }

    pub(crate) fn fixed(base_timeout_us: i64) -> Self {
        Self {
            exponential: false,
            ..Self::exponential(base_timeout_us, None, None)
        }
    }

    pub(crate) fn start(&mut self, now_us: i64) {
        self.is_running = true;
        self.expiration_count = 0;
        self.expires_at_us = Some(now_us.saturating_add(self.base_timeout_us));
    }

    pub(crate) fn stop(&mut self) {
        self.is_running = false;
        self.expiration_count = 0;
        self.expires_at_us = None;
    }

    /// It does not affect the current timeout.
    pub(crate) fn set_base_timeout_us(&mut self, base_timeout_us: i64) {
        self.base_timeout_us = base_timeout_us.clamp(0, MAX_TIMEOUT_US);
    }

    pub(crate) fn is_running(&self) -> bool {
        self.is_running
    }

    pub(crate) fn expiration_count(&self) -> u32 {
        self.expiration_count
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.expires_at_us
    }

    /// Returns whether the timer has just expired. If so, `restart()` must be called after handling
    /// it. Meanwhile `is_running()` tells whether it will really be restarted.
    pub(crate) fn expire(&mut self, now_us: i64) -> bool {
        if self.expires_at_us.is_none_or(|time| time > now_us) {
            return false;
        }

        self.expires_at_us = None;
        self.expiration_count = self.expiration_count.saturating_add(1);
        self.is_running = self
            .max_restarts
            .is_none_or(|max| self.expiration_count <= u32::from(max));

        true
    }

    /// Restarts the timer after having expired, unless it was stopped or reached its limit.
    pub(crate) fn restart(&mut self, now_us: i64) {
        if self.is_running {
            self.expires_at_us = Some(now_us.saturating_add(self.compute_next_timeout_us()));
        }
    }

    fn compute_next_timeout_us(&self) -> i64 {
        if !self.exponential {
            return self.base_timeout_us;
        }

        let factor = 1_i64
            .checked_shl(min(self.expiration_count, 62))
            .unwrap_or(i64::MAX);
        let timeout_us = min(self.base_timeout_us.saturating_mul(factor), MAX_TIMEOUT_US);

        match self.max_backoff_timeout_us {
            // The base timeout can be higher than the maximum.
            Some(max) if self.expiration_count > 0 => min(timeout_us, max),
            _ => timeout_us,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Delays between the expirations of the timer until it stops, up to 5.
    fn delays(mut timer: BackoffTimer) -> Vec<i64> {
        let mut now_us = 1000;
        let mut delays = Vec::new();

        timer.start(now_us);

        while let Some(expires_at_us) = timer.next_timeout().filter(|_| delays.len() < 5) {
            delays.push(expires_at_us - now_us);
            now_us = expires_at_us;
            assert!(!timer.expire(now_us - 1));
            assert!(timer.expire(now_us));
            assert!(!timer.expire(now_us));
            timer.restart(now_us);
        }

        delays
    }

    #[test]
    fn backoff() {
        assert_eq!(delays(BackoffTimer::fixed(10)), [10; 5]);
        assert_eq!(
            delays(BackoffTimer::exponential(10, None, None)),
            [10, 20, 40, 80, 160]
        );
        assert_eq!(
            delays(BackoffTimer::exponential(10, Some(50), None)),
            [10, 20, 40, 50, 50]
        );
        assert_eq!(delays(BackoffTimer::exponential(10, None, Some(0))), [10]);
        assert_eq!(
            delays(BackoffTimer::exponential(10, None, Some(2))),
            [10, 20, 40]
        );
    }

    #[test]
    fn huge_timeouts_do_not_overflow() {
        let mut timer = BackoffTimer::exponential(i64::MAX / 8, None, None);

        timer.start(0);
        timer.expiration_count = u32::MAX - 1;
        assert!(timer.expire(i64::MAX));
        timer.restart(i64::MAX - 1);
        assert_eq!(timer.next_timeout(), Some(i64::MAX));
    }

    #[test]
    fn start_and_stop_while_handling_the_expiration() {
        let mut timer = BackoffTimer::exponential(10, None, None);

        timer.start(0);
        assert!(timer.expire(10));
        timer.stop();
        timer.restart(10);
        assert_eq!(timer.next_timeout(), None);

        timer.start(20);
        assert!(timer.expire(30));
        assert_eq!(timer.expiration_count(), 1);
        timer.start(30);
        timer.restart(30);
        assert_eq!(timer.next_timeout(), Some(40));
    }
}
