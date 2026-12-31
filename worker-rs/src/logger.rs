//! Logging through the channel, or through stderr when the channel cannot be used.
//!
//! The first character of a log sent through the channel tells its level to the Node and Rust
//! libraries.

use crate::channel::ChannelSocket;
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    static CHANNEL: RefCell<Option<Rc<ChannelSocket>>> = const { RefCell::new(None) };
}

/// Sets the channel used by the Worker running in the current thread. `None` once it terminates.
pub(crate) fn set_channel(channel: Option<Rc<ChannelSocket>>) {
    CHANNEL.with(|current| *current.borrow_mut() = channel);
}

pub(crate) fn send(log: String) {
    // NOTE: Do not hold the borrow while sending.
    let channel = CHANNEL.with(|channel| channel.borrow().clone());

    if let Some(channel) = channel {
        channel.send_log(log);
    }
}

macro_rules! ms_debug_tag {
    ($tag:ident, $func:expr, $($arg:tt)+) => {
        if $crate::settings::has_debug_tag($crate::settings::LogTag::$tag) {
            $crate::logger::send(format!("D{}::{}() | {}", MS_CLASS, $func, format_args!($($arg)+)));
        }
    };
}

macro_rules! ms_warn_tag {
    ($tag:ident, $func:expr, $($arg:tt)+) => {
        if $crate::settings::has_warn_tag($crate::settings::LogTag::$tag) {
            $crate::logger::send(format!("W{}::{}() | {}", MS_CLASS, $func, format_args!($($arg)+)));
        }
    };
}

macro_rules! ms_error {
    ($func:expr, $($arg:tt)+) => {
        if $crate::settings::log_level() >= $crate::settings::LogLevel::Error {
            $crate::logger::send(format!("E{}::{}() | {}", MS_CLASS, $func, format_args!($($arg)+)));
        }
    };
}

macro_rules! ms_error_std {
    ($func:expr, $($arg:tt)+) => {
        if $crate::settings::log_level() >= $crate::settings::LogLevel::Error {
            eprintln!("{}::{}() | {}", MS_CLASS, $func, format_args!($($arg)+));
        }
    };
}

pub(crate) use {ms_debug_tag, ms_error, ms_error_std, ms_warn_tag};

/// Logs, of all tags, sent by the closure.
#[cfg(test)]
pub(crate) fn capture_logs(f: impl FnOnce()) -> Vec<String> {
    use crate::ffi::ChannelWriteCtx;
    use crate::settings;

    thread_local! {
        static LOGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "C" fn write(data: *const u8, len: u32, _: ChannelWriteCtx) {
        use crate::fbs::channel::{ChannelSocketMessageBodyRef as Body, ChannelSocketMessageRef};
        use planus::ReadAsRoot;

        let data = std::slice::from_raw_parts(data, len as usize);
        let message = ChannelSocketMessageRef::read_as_root(&data[4..]).unwrap();

        if let Body::ChannelSocketLog(log) = message.data().unwrap() {
            LOGS.with_borrow_mut(|logs| logs.push(log.data().unwrap().to_owned()));
        }
    }

    settings::enable_all_logs();
    set_channel(Some(Rc::new(ChannelSocket::from_callback(
        write,
        ChannelWriteCtx(std::ptr::null()),
    ))));
    f();
    set_channel(None);
    settings::set_configuration(&[]).unwrap();

    LOGS.take()
}
