//! Pure Rust implementation of the mediasoup worker.
//!
//! It is the worker of the Node and Rust libraries, see `README.md`.

#[cfg(not(any(unix, windows)))]
compile_error!("only Unix platforms and Windows are supported");

mod channel;
mod clock;
mod error;
#[cfg(fuzzing)]
pub mod fuzzing;
mod logger;
mod net;
pub mod ortc;
pub mod protocol;
mod rtc;
mod settings;
mod shared;
pub mod supported_rtp_capabilities;
mod sys;
#[cfg(test)]
mod tests;
mod threads;
mod timers;
pub mod types;
mod utils;
mod worker;

pub use channel::{Waker, WorkerInput};
pub use settings::Settings;

use channel::ChannelSocket;
use protocol::WorkerMessage;
use std::panic::{self, AssertUnwindSafe};
use std::rc::Rc;
use types::ExitError;

const MS_CLASS: &str = "mediasoup-worker";

/// Runs a Worker in the current thread until it is closed. It only fails if it terminates before.
///
/// `input` gives the messages for it, and `on_message` is called with each message that it sends.
pub fn run(
    settings: Settings,
    version: &str,
    input: impl WorkerInput,
    on_message: impl FnMut(WorkerMessage) + 'static,
) -> Result<(), ExitError> {
    let channel = Rc::new(ChannelSocket::new(on_message));

    logger::set_channel(Some(Rc::clone(&channel)));

    // A panic must terminate this Worker but not the others running in the same process.
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        run_with_channel(settings, version, input, &channel)
    }))
    .unwrap_or(Err(ExitError::Unexpected));

    logger::set_channel(None);

    result
}

fn run_with_channel(
    settings: Settings,
    version: &str,
    input: impl WorkerInput,
    channel: &Rc<ChannelSocket>,
) -> Result<(), ExitError> {
    const FUNC: &str = "mediasoup_worker_run";

    if let Err(error) = settings::apply(settings) {
        logger::ms_error_std!(FUNC, "settings error: {error}");
        channel.close();

        return Err(ExitError::Settings {
            reason: error.to_string(),
        });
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
    settings::print();

    worker::run(channel, input).map_err(|error| {
        logger::ms_error_std!(FUNC, "failure exit: {error}");
        channel.close();

        ExitError::Failure {
            reason: error.to_string(),
        }
    })
}
