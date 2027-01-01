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
    use crate::protocol::WorkerResourceUsage;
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

    #[test]
    fn resource_usage_of_threads_is_merged() {
        let cpu_ms = |usage: &WorkerResourceUsage| usage.ru_utime + usage.ru_stime;
        let use_cpu = move || {
            let start = Instant::now();

            loop {
                let usage = resource_usage().unwrap();

                if cpu_ms(&usage) >= 50 {
                    return usage;
                }

                assert!(start.elapsed() < Duration::from_secs(10), "timeout");
            }
        };
        let [first, second] = [(); 2].map(|()| std::thread::spawn(use_cpu).join().unwrap());
        let merged = merge_resource_usage(&first, &second);

        // In some platforms both are the one of the process.
        if cfg!(any(target_os = "linux", windows)) {
            assert_eq!(cpu_ms(&merged), cpu_ms(&first) + cpu_ms(&second));
        } else {
            assert_eq!(cpu_ms(&merged), cpu_ms(&second));
        }

        // This one always is.
        assert!(merged.ru_maxrss >= first.ru_maxrss);
        assert!(merged.ru_maxrss < first.ru_maxrss + second.ru_maxrss);
    }
}
