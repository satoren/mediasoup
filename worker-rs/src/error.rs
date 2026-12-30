//! Errors produced while handling requests and notifications, equivalent to the
//! `MediaSoupError` class hierarchy of the C++ worker.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Generic,
    Type,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    message: String,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<planus::Error> for Error {
    fn from(error: planus::Error) -> Self {
        Self::new(
            ErrorKind::Generic,
            format!("invalid message received through the channel: {error}"),
        )
    }
}

/// Logs and creates a generic error, as `MS_THROW_ERROR()` does before throwing.
/// The module using it must define `MS_CLASS`.
macro_rules! ms_new_error {
    ($func:expr, $($arg:tt)+) => {{
        let message = format!($($arg)+);
        $crate::logger::ms_error!($func, "throwing MediaSoupError: {}", message);
        $crate::error::Error::new($crate::error::ErrorKind::Generic, message)
    }};
}

/// Same as `ms_new_error!()` but for errors due to wrong arguments.
macro_rules! ms_new_type_error {
    ($func:expr, $($arg:tt)+) => {{
        let message = format!($($arg)+);
        $crate::logger::ms_error!($func, "throwing MediaSoupTypeError: {}", message);
        $crate::error::Error::new($crate::error::ErrorKind::Type, message)
    }};
}

/// Same as `ms_new_error!()` but for entities that do not exist.
macro_rules! ms_new_not_found_error {
    ($func:expr, $($arg:tt)+) => {{
        let message = format!($($arg)+);
        $crate::logger::ms_error!($func, "throwing MediaSoupNotFoundError: {}", message);
        $crate::error::Error::new($crate::error::ErrorKind::NotFound, message)
    }};
}

pub(crate) use {ms_new_error, ms_new_not_found_error, ms_new_type_error};
