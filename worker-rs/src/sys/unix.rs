use crate::protocol::WorkerResourceUsage;
use socket2::Socket;
use std::{io, mem};

/// Whether IPv6 sockets do not handle IPv4 unless told otherwise.
pub(crate) const IPV6_ONLY_BY_DEFAULT: bool = false;

/// Whether the process cannot open more sockets.
pub(crate) fn is_too_many_sockets(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EMFILE)
}

/// Allows binding on a port with connections in TIME_WAIT state.
pub(crate) fn set_tcp_reuse(socket: &Socket) -> io::Result<()> {
    socket.set_reuse_address(true)
}

/// Nothing else is needed here to prevent others from binding on the same port. The exception are TCP
/// sockets in different addresses in BSD systems, due to `SO_REUSEADDR`.
pub(crate) fn set_exclusive_port(_socket: &Socket) -> io::Result<()> {
    Ok(())
}

/// Same as what libuv does when `UV_UDP_REUSEADDR` is given.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn set_udp_reuse(socket: &Socket) -> io::Result<()> {
    socket.set_reuse_address(true)
}

/// Same as what libuv does when `UV_UDP_REUSEADDR` is given. `SO_REUSEADDR` is not enough in BSD
/// systems.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn set_udp_reuse(socket: &Socket) -> io::Result<()> {
    socket.set_reuse_port(true)
}

/// The one of the thread of the Worker, since others may run in the same process.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
const RUSAGE_WHO: libc::c_int = libc::RUSAGE_THREAD;
/// There is nothing else.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
const RUSAGE_WHO: libc::c_int = libc::RUSAGE_SELF;

/// Resources used by two threads of this process, given the ones of each one of them.
pub(crate) fn merge_resource_usage(
    usage: &WorkerResourceUsage,
    other: &WorkerResourceUsage,
) -> WorkerResourceUsage {
    // Both are the one of the process.
    if RUSAGE_WHO == libc::RUSAGE_SELF {
        return *other;
    }

    WorkerResourceUsage {
        ru_utime: usage.ru_utime + other.ru_utime,
        ru_stime: usage.ru_stime + other.ru_stime,
        // NOTE: This one is always the one of the process.
        ru_maxrss: usage.ru_maxrss.max(other.ru_maxrss),
        ru_ixrss: usage.ru_ixrss + other.ru_ixrss,
        ru_idrss: usage.ru_idrss + other.ru_idrss,
        ru_isrss: usage.ru_isrss + other.ru_isrss,
        ru_minflt: usage.ru_minflt + other.ru_minflt,
        ru_majflt: usage.ru_majflt + other.ru_majflt,
        ru_nswap: usage.ru_nswap + other.ru_nswap,
        ru_inblock: usage.ru_inblock + other.ru_inblock,
        ru_oublock: usage.ru_oublock + other.ru_oublock,
        ru_msgsnd: usage.ru_msgsnd + other.ru_msgsnd,
        ru_msgrcv: usage.ru_msgrcv + other.ru_msgrcv,
        ru_nsignals: usage.ru_nsignals + other.ru_nsignals,
        ru_nvcsw: usage.ru_nvcsw + other.ru_nvcsw,
        ru_nivcsw: usage.ru_nivcsw + other.ru_nivcsw,
    }
}

/// Resources used by the current thread, or by the process where that is not available.
// The type of the fields of `rusage` depends on the platform.
#[allow(clippy::unnecessary_cast)]
// The standard library has no safe way to call `getrusage()`.
#[expect(unsafe_code)]
pub(crate) fn resource_usage() -> io::Result<WorkerResourceUsage> {
    // SAFETY: All zeros is a valid `rusage`.
    let mut usage = unsafe { mem::zeroed::<libc::rusage>() };

    // SAFETY: `usage` is valid to be written.
    if unsafe { libc::getrusage(RUSAGE_WHO, &mut usage) } != 0 {
        return Err(io::Error::last_os_error());
    }

    let to_ms = |time: libc::timeval| time.tv_sec as u64 * 1000 + time.tv_usec as u64 / 1000;

    Ok(WorkerResourceUsage {
        ru_utime: to_ms(usage.ru_utime),
        ru_stime: to_ms(usage.ru_stime),
        ru_maxrss: usage.ru_maxrss as u64,
        ru_ixrss: usage.ru_ixrss as u64,
        ru_idrss: usage.ru_idrss as u64,
        ru_isrss: usage.ru_isrss as u64,
        ru_minflt: usage.ru_minflt as u64,
        ru_majflt: usage.ru_majflt as u64,
        ru_nswap: usage.ru_nswap as u64,
        ru_inblock: usage.ru_inblock as u64,
        ru_oublock: usage.ru_oublock as u64,
        ru_msgsnd: usage.ru_msgsnd as u64,
        ru_msgrcv: usage.ru_msgrcv as u64,
        ru_nsignals: usage.ru_nsignals as u64,
        ru_nvcsw: usage.ru_nvcsw as u64,
        ru_nivcsw: usage.ru_nivcsw as u64,
    })
}
