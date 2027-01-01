use crate::protocol::WorkerResourceUsage;
use socket2::Socket;
use std::os::windows::io::AsRawSocket;
use std::{io, mem};
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::Networking::WinSock::{
    setsockopt, SOCKET, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, WSAEMFILE,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessIoCounters, GetThreadTimes, IO_COUNTERS,
};

/// Whether IPv6 sockets do not handle IPv4 unless told otherwise.
pub(crate) const IPV6_ONLY_BY_DEFAULT: bool = true;

/// Whether the process cannot open more sockets.
pub(crate) fn is_too_many_sockets(error: &io::Error) -> bool {
    error.raw_os_error() == Some(WSAEMFILE)
}

/// Connections in TIME_WAIT state do not prevent binding on their port. In fact `SO_REUSEADDR` must
/// not be set, since here it allows binding on a port in which others are listening.
pub(crate) fn set_tcp_reuse(_socket: &Socket) -> io::Result<()> {
    Ok(())
}

/// Prevents others from binding on the same port, which otherwise is possible by using a more
/// specific address or `SO_REUSEADDR`. They would get the packets instead of this socket.
// `socket2` does not have this option.
#[expect(unsafe_code)]
pub(crate) fn set_exclusive_port(socket: &Socket) -> io::Result<()> {
    let enabled: i32 = 1;

    // SAFETY: The socket is open, and `enabled` is valid to be read and has the given length.
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as SOCKET,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&raw const enabled).cast(),
            mem::size_of_val(&enabled) as i32,
        )
    };

    if result == 0 {
        Ok(())
    } else {
        // It is the same as `WSAGetLastError()`.
        Err(io::Error::last_os_error())
    }
}

/// Same as what libuv does when `UV_UDP_REUSEADDR` is given.
pub(crate) fn set_udp_reuse(socket: &Socket) -> io::Result<()> {
    socket.set_reuse_address(true)
}

/// Resources used by two threads of this process, given the ones of each one of them.
pub(crate) fn merge_resource_usage(
    usage: &WorkerResourceUsage,
    other: &WorkerResourceUsage,
) -> WorkerResourceUsage {
    WorkerResourceUsage {
        ru_utime: usage.ru_utime + other.ru_utime,
        ru_stime: usage.ru_stime + other.ru_stime,
        // The rest are the ones of the process.
        ..*other
    }
}

/// CPU time used by the current thread, and the other resources used by the process. Those which do
/// not exist here are 0, same as in libuv.
// The standard library has no safe way to call these functions.
#[expect(unsafe_code)]
pub(crate) fn resource_usage() -> io::Result<WorkerResourceUsage> {
    let check = |result| {
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    let [mut creation, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];

    // SAFETY: The handle is always valid and all of them are valid to be written.
    check(unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    })?;

    let memory_len = mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut memory = PROCESS_MEMORY_COUNTERS {
        cb: memory_len,
        ..Default::default()
    };

    // SAFETY: The handle is always valid and `memory` has the given length.
    check(unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, memory_len) })?;

    let mut io_counters = IO_COUNTERS::default();

    // SAFETY: The handle is always valid and `io_counters` is valid to be written.
    check(unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io_counters) })?;

    // It is in units of 100 ns.
    let to_ms = |time: FILETIME| {
        (u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime)) / 10_000
    };

    Ok(WorkerResourceUsage {
        ru_utime: to_ms(user),
        ru_stime: to_ms(kernel),
        // In KiB, as in Linux.
        ru_maxrss: memory.PeakWorkingSetSize as u64 / 1024,
        ru_ixrss: 0,
        ru_idrss: 0,
        ru_isrss: 0,
        ru_minflt: 0,
        ru_majflt: u64::from(memory.PageFaultCount),
        ru_nswap: 0,
        ru_inblock: io_counters.ReadOperationCount,
        ru_oublock: io_counters.WriteOperationCount,
        ru_msgsnd: 0,
        ru_msgrcv: 0,
        ru_nsignals: 0,
        ru_nvcsw: 0,
        ru_nivcsw: 0,
    })
}
