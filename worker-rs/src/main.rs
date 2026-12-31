use std::{env, process};

const CONSUMER_CHANNEL_FD: i32 = 3;
const PRODUCER_CHANNEL_FD: i32 = 4;

/// The MEDIASOUP_VERSION environment variable is missing.
const EXIT_MISSING_VERSION: i32 = 41;

fn main() {
    // Ensure we are called by our Node library.
    let Ok(version) = env::var("MEDIASOUP_VERSION") else {
        eprintln!("mediasoup-worker::main() | you don't seem to be my real father!");

        process::exit(EXIT_MISSING_VERSION);
    };
    let args = env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    // SAFETY: Our parent process opened them for us and we don't use them for anything else.
    let exit_code = unsafe {
        mediasoup_worker::run_process(&args, &version, CONSUMER_CHANNEL_FD, PRODUCER_CHANNEL_FD)
    };

    if exit_code == mediasoup_worker::EXIT_ABORT {
        process::abort();
    }

    process::exit(exit_code);
}
