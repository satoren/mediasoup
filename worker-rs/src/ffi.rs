//! Interface given to the `mediasoup` crate, which is the same one that `mediasoup-sys` provides
//! for the C++ worker, so that a crate can be replaced by the other.

use mio::Waker;
use std::collections::HashMap;
use std::os::raw::{c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Opaque handle to be given to [`uv_async_send()`]. The name is the one used by the C++ worker.
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct UvAsyncT(pub *const c_void);

// SAFETY: It is not a pointer but a key, see `WAKERS`.
unsafe impl Send for UvAsyncT {}

#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct ChannelReadCtx(pub *const c_void);

// SAFETY: The caller of `mediasoup_worker_run()` is responsible for it.
unsafe impl Send for ChannelReadCtx {}

pub type ChannelReadFreeFn = Option<
    unsafe extern "C" fn(
        /* message: */ *mut u8,
        /* message_len: */ u32,
        /* message_ctx: */ usize,
    ),
>;

pub type ChannelReadFn = unsafe extern "C" fn(
    /* message: */ *mut *mut u8,
    /* message_len: */ *mut u32,
    /* message_ctx: */ *mut usize,
    /* handle: */ UvAsyncT,
    /* ctx: */ ChannelReadCtx,
) -> ChannelReadFreeFn;

#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct ChannelWriteCtx(pub *const c_void);

// SAFETY: The caller of `mediasoup_worker_run()` is responsible for it.
unsafe impl Send for ChannelWriteCtx {}

pub type ChannelWriteFn = unsafe extern "C" fn(
    /* message: */ *const u8,
    /* message_len: */ u32,
    /* ctx: */ ChannelWriteCtx,
);

pub(crate) const NULL_HANDLE: UvAsyncT = UvAsyncT(ptr::null());

/// Wakers of the Workers running in this process.
///
/// NOTE: Handles are keys of this map rather than pointers since the other side may use them from
/// another thread at the very moment in which the Worker terminates.
static WAKERS: Mutex<Option<HashMap<usize, Waker>>> = Mutex::new(None);
static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(1);

fn lock_wakers() -> MutexGuard<'static, Option<HashMap<usize, Waker>>> {
    WAKERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Handle that remains usable from any thread until it is dropped.
pub(crate) struct AsyncHandle(usize);

impl AsyncHandle {
    pub(crate) fn new(waker: Waker) -> Self {
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);

        lock_wakers()
            .get_or_insert_with(HashMap::new)
            .insert(handle, waker);

        Self(handle)
    }

    pub(crate) fn as_ffi(&self) -> UvAsyncT {
        UvAsyncT(ptr::without_provenance(self.0))
    }
}

impl Drop for AsyncHandle {
    fn drop(&mut self) {
        if let Some(wakers) = &mut *lock_wakers() {
            wakers.remove(&self.0);
        }
    }
}

/// Tells the Worker that there is something to read in the channel. Returns `0` on success, or an
/// error code `< 0` on failure, for instance because the Worker already terminated.
///
/// # Safety
/// It is always safe. It is only `unsafe` to have the same signature as the C++ one.
pub unsafe extern "C" fn uv_async_send(handle: UvAsyncT) -> c_int {
    match &*lock_wakers() {
        Some(wakers) => match wakers.get(&handle.0.addr()) {
            Some(waker) if waker.wake().is_ok() => 0,
            _ => -1,
        },
        None => -1,
    }
}
