//! What depends on the operating system.
//!
//! The rest of the crate must have neither conditional compilation nor calls to its APIs.

pub(crate) mod datagrams;
pub(crate) mod udp_ecn;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn resource_usage_grows() {
        let cpu_ms = || {
            let usage = resource_usage().unwrap();

            assert!(usage.ru_maxrss > 0);
            usage.ru_utime + usage.ru_stime
        };
        let before = cpu_ms();
        let start = Instant::now();

        while cpu_ms() < before + 30 {
            assert!(start.elapsed() < Duration::from_secs(10), "timeout");
        }
    }
}
