//! Pure Rust implementation of the mediasoup worker.
//!
//! It is a work in progress, see `README.md` for what is already ported from the C++ worker.

#[cfg(not(unix))]
compile_error!("only Unix platforms are supported for now");

mod channel;
mod error;
mod ffi;
mod logger;
// NOTE: Remove it once Transports use it.
#[allow(dead_code)]
mod net;
mod rtc;
mod settings;
mod shared;
// NOTE: Remove it once Transports use it.
#[allow(dead_code)]
mod timers;
mod utils;
mod worker;

pub use ffi::{
    uv_async_send, ChannelReadCtx, ChannelReadFn, ChannelReadFreeFn, ChannelWriteCtx,
    ChannelWriteFn, UvAsyncT,
};
pub use planus_codegen::*;

mod planus_codegen {
    #![allow(clippy::all)]
    include!(concat!(env!("OUT_DIR"), "/fbs.rs"));
}

use channel::{ChannelSocket, ConsumerSocket};
use std::ffi::CStr;
use std::fs::File;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::raw::{c_char, c_int};
use std::panic::{self, AssertUnwindSafe};
use std::rc::Rc;
use std::{io, slice};

const MS_CLASS: &str = "mediasoup-worker";

/// The Worker terminated properly.
pub const EXIT_OK: c_int = 0;
/// Something unexpected failed.
pub const EXIT_UNKNOWN_ERROR: c_int = 40;
/// The given settings are wrong.
pub const EXIT_SETTINGS_ERROR: c_int = 42;
/// The Worker aborted. This is the exit code for SIGABRT.
pub const EXIT_ABORT: c_int = 134;

/// Runs a Worker in the current thread that talks with its owner by means of the given functions.
/// File descriptors are ignored. Returns one of the `EXIT_XXX` codes.
///
/// # Safety
/// - `argv` must have `argc` valid C strings and `version` must be a valid C string.
/// - The functions and their contexts must be valid until this function returns.
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn mediasoup_worker_run(
    argc: c_int,
    argv: *const *const c_char,
    version: *const c_char,
    _consumer_channel_fd: c_int,
    _producer_channel_fd: c_int,
    channel_read_fn: ChannelReadFn,
    channel_read_ctx: ChannelReadCtx,
    channel_write_fn: ChannelWriteFn,
    channel_write_ctx: ChannelWriteCtx,
) -> c_int {
    let to_string = |s| CStr::from_ptr(s).to_string_lossy().into_owned();
    let args = match usize::try_from(argc) {
        Ok(argc) if argc > 0 => slice::from_raw_parts(argv, argc)
            .iter()
            .map(|arg| to_string(*arg))
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };

    run_catching_panics(
        &args,
        &to_string(version),
        ConsumerSocket::from_callback(channel_read_fn, channel_read_ctx),
        ChannelSocket::from_callback(channel_write_fn, channel_write_ctx),
        /*handle_signals*/ false,
    )
}

/// Runs a Worker in the current thread that talks with its owner by means of the given file
/// descriptors, and that handles the signals of the process. Returns one of the `EXIT_XXX` codes.
///
/// # Safety
/// The file descriptors must be open and nobody else can use them.
pub unsafe fn run_process(
    args: &[String],
    version: &str,
    consumer_channel_fd: RawFd,
    producer_channel_fd: RawFd,
) -> c_int {
    let (consumer_file, producer_file) = match (
        non_blocking_file(consumer_channel_fd),
        non_blocking_file(producer_channel_fd),
    ) {
        (Ok(consumer_file), Ok(producer_file)) => (consumer_file, producer_file),
        (Err(error), _) | (_, Err(error)) => {
            logger::ms_error_std!("run_process", "error creating the Channel: {error}");

            return EXIT_UNKNOWN_ERROR;
        }
    };

    run_catching_panics(
        args,
        version,
        ConsumerSocket::from_pipe(consumer_file),
        ChannelSocket::from_pipe(producer_file),
        /*handle_signals*/ true,
    )
}

unsafe fn non_blocking_file(fd: RawFd) -> io::Result<File> {
    let flags = libc::fcntl(fd, libc::F_GETFL);

    if flags == -1 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == -1 {
        return Err(io::Error::last_os_error());
    }

    Ok(File::from(OwnedFd::from_raw_fd(fd)))
}

fn run_catching_panics(
    args: &[String],
    version: &str,
    consumer: ConsumerSocket,
    channel: ChannelSocket,
    handle_signals: bool,
) -> c_int {
    let channel = Rc::new(channel);

    logger::set_channel(Some(Rc::clone(&channel)));

    // A panic must terminate this Worker but not the others running in the same process.
    let exit_code = panic::catch_unwind(AssertUnwindSafe(|| {
        run(args, version, consumer, &channel, handle_signals)
    }))
    .unwrap_or(EXIT_ABORT);

    logger::set_channel(None);

    exit_code
}

fn run(
    args: &[String],
    version: &str,
    consumer: ConsumerSocket,
    channel: &Rc<ChannelSocket>,
    handle_signals: bool,
) -> c_int {
    const FUNC: &str = "mediasoup_worker_run";

    if let Err(error) = settings::set_configuration(args) {
        logger::ms_error_std!(FUNC, "settings error: {error}");
        channel.close();

        return EXIT_SETTINGS_ERROR;
    }

    logger::ms_debug_tag!(
        Info,
        FUNC,
        "starting mediasoup-worker process [version:{version}]"
    );
    logger::ms_debug_tag!(
        Info,
        FUNC,
        "{}-endian CPU detected",
        if cfg!(target_endian = "little") {
            "little"
        } else {
            "big"
        }
    );
    logger::ms_debug_tag!(Info, FUNC, "{} bits architecture detected", usize::BITS);
    settings::print_configuration();

    match worker::run(channel, consumer, handle_signals) {
        Ok(()) => EXIT_OK,
        Err(error) => {
            logger::ms_error_std!(FUNC, "failure exit: {error}");
            channel.close();

            EXIT_UNKNOWN_ERROR
        }
    }
}
