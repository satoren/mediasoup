//! Native addon of the Node library. It runs each Worker in its own thread of the Node process and
//! exchanges the messages of the channel with it as a [`WorkerInput`].

pub mod ortc;

use mediasoup_worker::fbs::channel::{
    ChannelNotification, ChannelNotificationBody, ChannelSocketMessage, ChannelSocketMessageBody,
};
use mediasoup_worker::types::{ExitError, WorkerDtlsFiles};
use mediasoup_worker::{ResponseData, Settings, Waker, WorkerInput, WorkerMessage};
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
    exit: Option<WorkerExit>,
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

type OnOutputArgs = FnArgs<(Option<Buffer>, Option<String>, Option<WorkerExit>)>;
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

fn run(settings: WorkerSettings, version: &str, shared: &Arc<Shared>, on_output: OnOutput) {
    let input = Input {
        shared: Arc::clone(shared),
        data: Vec::new(),
        position: 0,
    };
    let on_output = Arc::new(on_output);
    // It is reused.
    let mut json = Vec::new();
    let result = settings.try_into().and_then(|settings| {
        mediasoup_worker::run(settings, version, input, {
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
        })
    });

    lock(&shared.output).exit = Some(result.into());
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

/// Settings of the Worker, as the application gave them. Those not given have the default value.
#[napi(object, object_to_js = false)]
pub struct WorkerSettings {
    pub log_level: Option<String>,
    /// Unknown ones are ignored.
    pub log_tags: Option<Vec<String>>,
    pub rtc_min_port: Option<f64>,
    pub rtc_max_port: Option<f64>,
    pub dtls_certificate_file: Option<String>,
    pub dtls_private_key_file: Option<String>,
}

impl TryFrom<WorkerSettings> for Settings {
    type Error = ExitError;

    fn try_from(settings: WorkerSettings) -> std::result::Result<Self, ExitError> {
        let error = |reason: String| ExitError::Settings { reason };
        let port = |name: &str, port: Option<f64>, default: u16| match port {
            None => Ok(default),
            Some(port) if (1.0..=65535.0).contains(&port) => Ok(port as u16),
            Some(port) => Err(error(format!(
                "{name} must be between 1 and 65535 [value:{port}]"
            ))),
        };
        let default = Self::default();

        Ok(Self {
            log_level: match settings.log_level {
                Some(level) => level.parse().map_err(error)?,
                None => default.log_level,
            },
            log_tags: settings
                .log_tags
                .unwrap_or_default()
                .iter()
                .filter_map(|tag| tag.parse().ok())
                .collect(),
            rtc_min_port: port("rtcMinPort", settings.rtc_min_port, default.rtc_min_port)?,
            rtc_max_port: port("rtcMaxPort", settings.rtc_max_port, default.rtc_max_port)?,
            dtls_files: match (
                settings.dtls_certificate_file,
                settings.dtls_private_key_file,
            ) {
                (Some(certificate), Some(private_key)) => Some(WorkerDtlsFiles {
                    certificate: certificate.into(),
                    private_key: private_key.into(),
                }),
                (None, None) => None,
                (Some(_), None) => return Err(error("missing dtlsPrivateKeyFile".to_owned())),
                (None, Some(_)) => return Err(error("missing dtlsCertificateFile".to_owned())),
            },
        })
    }
}

/// How a Worker terminated.
#[napi(object, object_from_js = false)]
pub struct WorkerExit {
    /// `None` if it was closed.
    pub error: Option<String>,
    /// Whether the error is due to wrong settings.
    pub wrong_settings: bool,
}

impl From<std::result::Result<(), ExitError>> for WorkerExit {
    fn from(result: std::result::Result<(), ExitError>) -> Self {
        let error = result.err();

        Self {
            wrong_settings: matches!(error, Some(ExitError::Settings { .. })),
            error: error.map(|error| error.to_string()),
        }
    }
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
    /// array of `[id, data]`, if any, and with the reason of the exit if it terminated.
    #[napi(constructor)]
    pub fn new(
        settings: WorkerSettings,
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
                        exit,
                    } = mem::take(&mut *lock(&shared.output));
                    let responses = into_json_array(responses)?;

                    Ok(FnArgs::from((
                        (!data.is_empty()).then(|| Buffer::from(data)),
                        responses,
                        exit,
                    )))
                })?
        };
        let thread = thread::Builder::new()
            .name("mediasoup-worker".to_owned())
            .spawn({
                let shared = Arc::clone(&shared);

                move || run(settings, &version, &shared, on_output)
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
