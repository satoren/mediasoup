use crate::logger::ms_error;
use dimpl::{Dtls, Error, Output, ProtocolVersion};
use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::time::Instant;

const MS_CLASS: &str = "RTC::DTLS::IsolatedDtls";

#[derive(Debug, thiserror::Error)]
pub(super) enum IsolatedError {
    #[error(transparent)]
    Dtls(#[from] Error),
    #[error("internal error")]
    Panicked,
}

/// A dimpl connection whose panics just make it fail, rather than terminate the Worker along with the
/// connections of everybody else.
///
/// NOTE: The fuzzer still detects them, since it aborts in the panic hook, which is called before.
pub(super) struct IsolatedDtls {
    /// `None` once it panics. Its state may be inconsistent since then, so it is never used again.
    dtls: Option<Dtls>,
}

impl IsolatedDtls {
    /// If `create` panics the error is returned by the first call that can fail.
    pub(super) fn new(create: impl FnOnce() -> Dtls) -> Self {
        Self {
            dtls: catch_panic(create),
        }
    }

    pub(super) fn has_panicked(&self) -> bool {
        self.dtls.is_none()
    }

    pub(super) fn protocol_version(&self) -> Option<ProtocolVersion> {
        self.dtls.as_ref()?.protocol_version()
    }

    pub(super) fn handle_timeout(&mut self, now: Instant) -> Result<(), IsolatedError> {
        self.call_fallible(|dtls| dtls.handle_timeout(now))
    }

    pub(super) fn handle_packet(&mut self, packet: &[u8]) -> Result<(), IsolatedError> {
        self.call_fallible(|dtls| dtls.handle_packet(packet))
    }

    pub(super) fn send_application_data(&mut self, data: &[u8]) -> Result<(), IsolatedError> {
        self.call_fallible(|dtls| dtls.send_application_data(data).map(drop))
    }

    pub(super) fn close(&mut self) -> Result<(), IsolatedError> {
        self.call_fallible(Dtls::close)
    }

    /// `None` if it has panicked, now or before.
    pub(super) fn poll_output<'a>(&mut self, buffer: &'a mut [u8]) -> Option<Output<'a>> {
        self.call(|dtls| dtls.poll_output(buffer))
    }

    fn call_fallible(
        &mut self,
        function: impl FnOnce(&mut Dtls) -> Result<(), Error>,
    ) -> Result<(), IsolatedError> {
        Ok(self.call(function).ok_or(IsolatedError::Panicked)??)
    }

    fn call<T>(&mut self, function: impl FnOnce(&mut Dtls) -> T) -> Option<T> {
        let dtls = self.dtls.as_mut()?;
        let result = catch_panic(|| function(dtls));

        if result.is_none() {
            self.dtls = None;
        }

        result
    }
}

/// Returns `None` if the given function panics.
///
/// NOTE: It is unwind safe as long as what the function was modifying is not used later. Connections
/// just share their configuration, which is immutable.
fn catch_panic<T>(function: impl FnOnce() -> T) -> Option<T> {
    let function = || {
        #[cfg(test)]
        tests::may_panic();

        function()
    };

    panic::catch_unwind(AssertUnwindSafe(function))
        .inspect_err(|payload| {
            ms_error!(
                "CatchPanic",
                "DTLS connection panicked: {}",
                panic_message(payload.as_ref())
            );
        })
        .ok()
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown reason")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static CALLS_UNTIL_PANIC: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Makes the connections of this thread panic once, after the given number of calls.
    pub(in crate::rtc::dtls) fn panic_after(calls: usize) {
        CALLS_UNTIL_PANIC.set(Some(calls));
    }

    /// Returns whether the panic was still pending.
    pub(in crate::rtc::dtls) fn cancel_panic() -> bool {
        CALLS_UNTIL_PANIC.take().is_some()
    }

    pub(super) fn may_panic() {
        if let Some(calls) = CALLS_UNTIL_PANIC.get() {
            CALLS_UNTIL_PANIC.set(calls.checked_sub(1));
            assert_ne!(calls, 0, "panic of a test");
        }
    }

    #[test]
    fn panic_messages() {
        for (payload, expected) in [
            (Box::new("text") as Box<dyn Any + Send>, "text"),
            (Box::new(String::from("string")), "string"),
            (Box::new(1), "unknown reason"),
        ] {
            assert_eq!(panic_message(payload.as_ref()), expected);
        }
    }
}
