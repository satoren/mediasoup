//! Native addon of the Node library. It runs each Worker in its own thread of the Node process and
//! exchanges the messages of the channel with it by means of `mediasoup_worker_run()`.

use mediasoup_worker::fbs::channel::{
    ChannelNotification, ChannelNotificationBody, ChannelSocketMessage, ChannelSocketMessageBody,
};
use mediasoup_worker::{
    mediasoup_worker_run, uv_async_send, ChannelReadCtx, ChannelReadFreeFn, ChannelWriteCtx,
    UvAsyncT,
};
use napi::bindgen_prelude::{Buffer, FnArgs, Function, Uint8ArraySlice};
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi::{Error, Result, Status};
use napi_derive::napi;
use std::cell::RefCell;
use std::ffi::CString;
use std::os::raw::c_int;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::{mem, slice};

/// Capacity kept by the buffer of the messages for the Worker once they are processed.
const MAX_IDLE_CAPACITY: usize = 1024 * 1024;

/// Messages for the Worker.
///
/// NOTE: They share a buffer that is reused, rather than each one having its own, since memory
/// allocated by a thread and released by another one makes them contend for the allocator, which
/// slows down everything that JavaScript does.
#[derive(Default)]
struct Requests {
    /// Each one with its size prefix, in native endian.
    data: Vec<u8>,
    /// To tell the Worker that there are messages. It is only set while the Worker needs it, this is,
    /// once it read everything and until it is told.
    handle: Option<UvAsyncT>,
}

/// What the Worker sent and JavaScript did not take yet.
#[derive(Default)]
struct Output {
    /// Whole messages, each one with its size prefix.
    data: Vec<u8>,
    exit_code: Option<c_int>,
}

#[derive(Default)]
struct Shared {
    requests: Mutex<Requests>,
    output: Mutex<Output>,
}

impl Shared {
    fn send(&self, message: &[u8]) {
        let mut requests = lock(&self.requests);

        // NOTE: The Node library does not send messages longer than 8 MiB.
        requests
            .data
            .extend_from_slice(&(message.len() as u32).to_ne_bytes());
        requests.data.extend_from_slice(message);

        // Otherwise the Worker is busy, and it reads until there is nothing left.
        if let Some(handle) = requests.handle.take() {
            // SAFETY: It is always safe. It just fails if the Worker already terminated.
            unsafe { uv_async_send(handle) };
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type OnOutputArgs = FnArgs<(Option<Buffer>, Option<c_int>)>;
type OnOutput = ThreadsafeFunction<(), (), OnOutputArgs, Status, false>;

/// Messages that the Worker is reading.
#[derive(Default)]
struct Taken {
    data: Vec<u8>,
    /// Where the next one starts.
    position: usize,
}

impl Taken {
    fn next(&mut self) -> Option<&mut [u8]> {
        let (prefix, rest) = self.data[self.position..].split_first_chunk_mut()?;
        let len = u32::from_ne_bytes(*prefix) as usize;

        self.position += prefix.len() + len;

        Some(&mut rest[..len])
    }

    /// Replaces the messages, all of them already processed, with the pending ones.
    fn refill(&mut self, pending: &mut Vec<u8>) {
        self.position = 0;
        self.data.clear();
        self.data.shrink_to(MAX_IDLE_CAPACITY);
        mem::swap(&mut self.data, pending);
    }
}

/// What the thread of the Worker uses. JavaScript is alive while this is.
struct Context {
    shared: Arc<Shared>,
    on_output: OnOutput,
    /// Messages already taken from [`Requests`].
    taken: RefCell<Taken>,
}

impl Context {
    /// Makes JavaScript take the output. It does nothing if Node is terminating.
    fn notify_output(&self) {
        self.on_output
            .call((), ThreadsafeFunctionCallMode::NonBlocking);
    }
}

unsafe extern "C" fn read(
    message: *mut *mut u8,
    message_len: *mut u32,
    message_ctx: *mut usize,
    handle: UvAsyncT,
    ctx: ChannelReadCtx,
) -> ChannelReadFreeFn {
    let context = &*ctx.0.cast::<Context>();
    let mut taken = context.taken.borrow_mut();

    if taken.position == taken.data.len() {
        let mut requests = lock(&context.shared.requests);

        taken.refill(&mut requests.data);

        if taken.data.is_empty() {
            requests.handle = Some(handle);
        }
    }

    let data = taken.next()?;

    // It remains valid until the next call to this function.
    *message = data.as_mut_ptr();
    *message_len = data.len() as u32;
    *message_ctx = 0;

    Some(free)
}

unsafe extern "C" fn free(_message: *mut u8, _message_len: u32, _message_ctx: usize) {}

unsafe extern "C" fn write(message: *const u8, message_len: u32, ctx: ChannelWriteCtx) {
    let context = &*ctx.0.cast::<Context>();
    let mut output = lock(&context.shared.output);
    // Otherwise JavaScript was already told, and it takes everything at once.
    let must_notify = output.data.is_empty();

    output
        .data
        .extend_from_slice(slice::from_raw_parts(message, message_len as usize));
    drop(output);

    if must_notify {
        context.notify_output();
    }
}

fn run(args: &[CString], version: &CString, context: &Context) {
    let argv = args.iter().map(|arg| arg.as_ptr()).collect::<Vec<_>>();
    let ctx = std::ptr::from_ref(context).cast();

    // SAFETY: Everything outlives the call, and the functions only use `context` during it.
    let exit_code = unsafe {
        mediasoup_worker_run(
            argv.len() as c_int,
            argv.as_ptr(),
            version.as_ptr(),
            0,
            0,
            read,
            ChannelReadCtx(ctx),
            write,
            ChannelWriteCtx(ctx),
        )
    };

    lock(&context.shared.output).exit_code = Some(exit_code);
    context.notify_output();
}

/// Worker running in its own thread.
#[napi]
pub struct NativeWorker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

#[napi]
impl NativeWorker {
    /// `on_output` is called with the messages sent by the Worker since the previous call, if any,
    /// each one with its size prefix, and with the exit code if it terminated.
    #[napi(constructor)]
    pub fn new(
        args: Vec<String>,
        version: String,
        on_output: Function<'_, OnOutputArgs, ()>,
    ) -> Result<Self> {
        let to_c_string = |string: String| {
            CString::new(string)
                .map_err(|error| Error::new(Status::InvalidArg, format!("invalid value: {error}")))
        };
        let args = ["mediasoup-worker".to_owned()]
            .into_iter()
            .chain(args)
            .map(to_c_string)
            .collect::<Result<Vec<_>>>()?;
        let version = to_c_string(version)?;
        let shared = Arc::new(Shared::default());
        let on_output = {
            let shared = Arc::clone(&shared);

            on_output
                .build_threadsafe_function::<()>()
                .build_callback(move |_| {
                    let mut output = lock(&shared.output);
                    let data = mem::take(&mut output.data);

                    Ok(FnArgs::from((
                        (!data.is_empty()).then(|| Buffer::from(data)),
                        output.exit_code.take(),
                    )))
                })?
        };
        let context = Context {
            shared: Arc::clone(&shared),
            on_output,
            taken: RefCell::default(),
        };
        let thread = thread::Builder::new()
            .name("mediasoup-worker".to_owned())
            .spawn(move || run(&args, &version, &context))
            .map_err(|error| Error::from_reason(format!("cannot create thread: {error}")))?;

        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Sends a message, without size prefix, to the Worker. It is copied.
    #[napi]
    pub fn send(&self, message: Uint8ArraySlice<'_>) {
        self.shared.send(&message);
    }
}

/// Node drops it when its environment terminates (the process exits or the `worker_threads` Worker
/// that created it terminates), so the thread must not outlive it.
impl Drop for NativeWorker {
    fn drop(&mut self) {
        let message = ChannelSocketMessage {
            data: ChannelSocketMessageBody::ChannelNotification(Box::new(ChannelNotification {
                handler_id: String::new(),
                body: ChannelNotificationBody::WorkerClose(Box::default()),
            })),
        };

        // It is ignored if the Worker already terminated.
        self.shared
            .send(planus::Builder::new().finish(message, None));

        if let Some(thread) = self.thread.take() {
            // Panics of the Worker are already caught.
            let _ = thread.join();
        }
    }
}
