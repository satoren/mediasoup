//! Pure Rust implementation of the mediasoup worker.
//!
//! It is the worker of the Node and Rust libraries, see `README.md`.

#[cfg(not(unix))]
compile_error!("only Unix platforms are supported for now");

mod channel;
mod clock;
mod error;
mod fbs_conversions;
#[cfg(fuzzing)]
pub mod fuzzing;
mod logger;
mod net;
mod rtc;
mod settings;
mod shared;
#[cfg(test)]
mod tests;
mod timers;
pub mod types;
mod utils;
mod worker;

pub use channel::{ResponseData, Waker, WorkerInput, WorkerMessage};
pub use planus_codegen::*;

mod planus_codegen {
    #![allow(clippy::all)]
    include!(concat!(env!("OUT_DIR"), "/fbs.rs"));
}

use channel::ChannelSocket;
use std::panic::{self, AssertUnwindSafe};
use std::rc::Rc;

const MS_CLASS: &str = "mediasoup-worker";

/// The Worker terminated properly.
pub const EXIT_OK: i32 = 0;
/// Something unexpected failed.
pub const EXIT_UNKNOWN_ERROR: i32 = 40;
/// The given settings are wrong.
pub const EXIT_SETTINGS_ERROR: i32 = 42;
/// The Worker aborted. This is the exit code for SIGABRT.
pub const EXIT_ABORT: i32 = 134;

/// Runs a Worker in the current thread until it terminates. Returns one of the `EXIT_XXX` codes.
///
/// `args` are its settings, `input` gives the messages for it, and `on_message` is called with each
/// message that it sends.
pub fn run(
    args: &[String],
    version: &str,
    input: impl WorkerInput,
    on_message: impl FnMut(WorkerMessage<'_>) + 'static,
) -> i32 {
    let channel = Rc::new(ChannelSocket::new(on_message));

    logger::set_channel(Some(Rc::clone(&channel)));

    // A panic must terminate this Worker but not the others running in the same process.
    let exit_code = panic::catch_unwind(AssertUnwindSafe(|| {
        run_with_channel(args, version, input, &channel)
    }))
    .unwrap_or(EXIT_ABORT);

    logger::set_channel(None);

    exit_code
}

fn run_with_channel(
    args: &[String],
    version: &str,
    input: impl WorkerInput,
    channel: &Rc<ChannelSocket>,
) -> i32 {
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

    match worker::run(channel, input) {
        Ok(()) => EXIT_OK,
        Err(error) => {
            logger::ms_error_std!(FUNC, "failure exit: {error}");
            channel.close();

            EXIT_UNKNOWN_ERROR
        }
    }
}
