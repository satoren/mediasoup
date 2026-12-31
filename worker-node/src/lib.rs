//! Native addon of the Node library. It runs each Worker in its own thread of the Node process and
//! exchanges the messages of the channel with it as a [`WorkerInput`].

use mediasoup_worker::fbs::channel::{
    ChannelNotification, ChannelNotificationBody, ChannelSocketMessage, ChannelSocketMessageBody,
};
use mediasoup_worker::{ResponseData, Waker, WorkerInput, WorkerMessage};
use napi::bindgen_prelude::{Buffer, FnArgs, Function, Uint8ArraySlice};
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi::{Error, Result, Status};
use napi_derive::napi;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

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
    waker: Option<Waker>,
}

/// What the Worker sent and JavaScript did not take yet.
#[derive(Default)]
struct Output {
    /// Whole messages, each one with its size prefix. An empty one stands for the next response in
    /// `responses`, so that JavaScript processes everything in the order in which it was sent.
    data: Vec<u8>,
    /// Items of a JSON array of `[id, data]`, each one followed by a comma.
    responses: Vec<u8>,
    exit_code: Option<i32>,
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
        if let Some(waker) = requests.waker.take() {
            // It just fails if the Worker already terminated.
            waker.wake();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type OnOutputArgs = FnArgs<(Option<Buffer>, Option<String>, Option<i32>)>;
type OnOutput = ThreadsafeFunction<(), (), OnOutputArgs, Status, false>;

/// Gives the messages to the Worker.
struct Input {
    shared: Arc<Shared>,
    /// Messages already taken from [`Requests`].
    data: Vec<u8>,
    /// Where the next one starts.
    position: usize,
}

impl WorkerInput for Input {
    fn next(&mut self, waker: &Waker) -> Option<&[u8]> {
        if self.position == self.data.len() {
            let mut requests = lock(&self.shared.requests);

            // All of them were already processed, so replace them with the pending ones.
            self.position = 0;
            self.data.clear();
            self.data.shrink_to(MAX_IDLE_CAPACITY);
            mem::swap(&mut self.data, &mut requests.data);

            if self.data.is_empty() {
                requests.waker = Some(waker.clone());
            }
        }

        let (prefix, rest) = self.data[self.position..].split_first_chunk()?;
        let len = u32::from_ne_bytes(*prefix) as usize;

        self.position += prefix.len() + len;

        Some(&rest[..len])
    }
}

/// Makes JavaScript take the output. It does nothing if Node is terminating.
fn notify_output(on_output: &OnOutput) {
    on_output.call((), ThreadsafeFunctionCallMode::NonBlocking);
}

fn run(args: &[String], version: &str, shared: &Arc<Shared>, on_output: OnOutput) {
    let input = Input {
        shared: Arc::clone(shared),
        data: Vec::new(),
        position: 0,
    };
    let on_output = Arc::new(on_output);
    // It is reused.
    let mut json = Vec::new();
    let exit_code = mediasoup_worker::run(args, version, input, {
        let shared = Arc::clone(shared);
        let on_output = Arc::clone(&on_output);

        move |message| {
            json.clear();

            // NOTE: Responses are turned into JSON here, rather than when JavaScript takes them, since
            // they have a lot of small allocations that this thread must release, see [`Requests`].
            let bytes = match message {
                WorkerMessage::Serialized(bytes) => bytes,
                WorkerMessage::Response { id, data } => {
                    write_response(&mut json, id, &data);
                    &[]
                }
            };
            let mut output = lock(&shared.output);
            // Otherwise JavaScript was already told, and it takes everything at once.
            let must_notify = output.data.is_empty();

            output.responses.extend_from_slice(&json);

            output
                .data
                .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            output.data.extend_from_slice(bytes);
            drop(output);

            if must_notify {
                notify_output(&on_output);
            }
        }
    });

    lock(&shared.output).exit_code = Some(exit_code);
    notify_output(&on_output);
}

fn write_response(json: &mut Vec<u8>, id: u32, data: &ResponseData) {
    // Writing into memory does not fail, and all the keys of the responses are strings.
    serde_json::to_writer(&mut *json, &(id, data)).expect("response not serializable");
    json.push(b',');
}

/// `None` if there are no items.
fn into_json_array(mut items: Vec<u8>) -> Result<Option<String>> {
    // The comma after the last one.
    if items.pop().is_none() {
        return Ok(None);
    }

    items.insert(0, b'[');
    items.push(b']');

    String::from_utf8(items)
        .map(Some)
        .map_err(|error| Error::from_reason(error.to_string()))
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
    /// each one with its size prefix, with the responses that the empty ones stand for as a JSON
    /// array of `[id, data]`, if any, and with the exit code if it terminated.
    #[napi(constructor)]
    pub fn new(
        args: Vec<String>,
        version: String,
        on_output: Function<'_, OnOutputArgs, ()>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let on_output = {
            let shared = Arc::clone(&shared);

            on_output
                .build_threadsafe_function::<()>()
                .build_callback(move |_| {
                    let Output {
                        data,
                        responses,
                        exit_code,
                    } = mem::take(&mut *lock(&shared.output));
                    let responses = into_json_array(responses)?;

                    Ok(FnArgs::from((
                        (!data.is_empty()).then(|| Buffer::from(data)),
                        responses,
                        exit_code,
                    )))
                })?
        };
        let thread = thread::Builder::new()
            .name("mediasoup-worker".to_owned())
            .spawn({
                let shared = Arc::clone(&shared);

                move || run(&args, &version, &shared, on_output)
            })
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
