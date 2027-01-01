//! Native addon of the Node library. It runs each Worker in its own thread of the Node process and
//! exchanges the messages of the channel with it as a [`WorkerInput`].

pub mod ortc;

use mediasoup_worker::protocol::{
    ErrorKind, OwnerMessage, OwnerMessageBody, OwnerNotification, RequestBody, WorkerMessage,
};
use mediasoup_worker::types::{ExitError, WorkerDtlsFiles};
use mediasoup_worker::{Settings, Waker, WorkerInput};
use napi::bindgen_prelude::{Buffer, FnArgs, Function, Uint8ArraySlice};
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi::{Error, Result, Status};
use napi_derive::napi;
use serde::Serialize;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

/// Capacity kept by the buffer of the messages for the Worker once they are processed.
const MAX_IDLE_CAPACITY: usize = 1024 * 1024;

/// In place of the id of the request in notifications. The Node library does not use it as an id.
const NOTIFICATION_ID: u32 = 0;

/// Id and lengths of the handler id, the body and the payload, in native endian.
type Header = [u8; 4 * size_of::<u32>()];

/// Messages for the Worker.
///
/// NOTE: They share a buffer that is reused, rather than each one having its own, since memory
/// allocated by a thread and released by another one makes them contend for the allocator, which
/// slows down everything that JavaScript does.
#[derive(Default)]
struct Requests {
    /// Each one is a [`Header`], the handler id, the body in JSON and the payload.
    data: Vec<u8>,
    /// To tell the Worker that there are messages. It is only set while the Worker needs it, this is,
    /// once it read everything and until it is told.
    waker: Option<Waker>,
}

/// What the Worker sent and JavaScript did not take yet.
#[derive(Default)]
struct Output {
    /// Items of a JSON array, each one followed by a comma. See [`write_message()`].
    messages: Vec<u8>,
    /// Payloads of those messages, one after the other.
    payloads: Vec<u8>,
    exit: Option<WorkerExit>,
}

#[derive(Default)]
struct Shared {
    requests: Mutex<Requests>,
    output: Mutex<Output>,
}

impl Shared {
    fn send(&self, id: u32, handler_id: &str, body: &str, payload: &[u8]) {
        let mut requests = lock(&self.requests);

        // NOTE: The Node library does not send anything longer than 8 MiB.
        for value in [
            id,
            handler_id.len() as u32,
            body.len() as u32,
            payload.len() as u32,
        ] {
            requests.data.extend_from_slice(&value.to_ne_bytes());
        }

        requests.data.extend_from_slice(handler_id.as_bytes());
        requests.data.extend_from_slice(body.as_bytes());
        requests.data.extend_from_slice(payload);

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

type OnOutputArgs = FnArgs<(Option<String>, Option<Buffer>, Option<WorkerExit>)>;
type OnOutput = ThreadsafeFunction<(), (), OnOutputArgs, Status, false>;

/// Gives the output of the Worker to JavaScript.
struct OutputSender {
    shared: Arc<Shared>,
    on_output: OnOutput,
}

impl OutputSender {
    /// `json` is that of the message, followed by a comma.
    fn send(&self, json: &[u8], payload: &[u8]) {
        let mut output = lock(&self.shared.output);
        // Otherwise JavaScript was already told, and it takes everything at once.
        let must_notify = output.messages.is_empty();

        output.messages.extend_from_slice(json);
        output.payloads.extend_from_slice(payload);
        drop(output);

        if must_notify {
            self.notify();
        }
    }

    /// Tells that a request cannot be understood. The Node library validates what it sends, so this
    /// is just for those values that it does not check.
    fn reject_request(&self, id: u32, reason: &str) {
        let mut json = Vec::new();

        write_json(&mut json, &(id, (), ErrorKind::Type, reason));
        self.send(&json, &[]);
    }

    fn log_error(&self, text: &str) {
        let mut json = Vec::new();

        write_json(&mut json, &[format!("E{text}")]);
        self.send(&json, &[]);
    }

    fn exit(&self, exit: WorkerExit) {
        lock(&self.shared.output).exit = Some(exit);
        self.notify();
    }

    /// Makes JavaScript take the output. It does nothing if Node is terminating.
    fn notify(&self) {
        self.on_output
            .call((), ThreadsafeFunctionCallMode::NonBlocking);
    }
}

/// Gives the messages to the Worker.
struct Input {
    output: Arc<OutputSender>,
    /// Messages already taken from [`Requests`].
    data: Vec<u8>,
    /// Where the next one starts.
    position: usize,
}

impl Input {
    /// Takes the pending messages if all the previous ones were already processed.
    fn refill(&mut self, waker: &Waker) {
        if self.position < self.data.len() {
            return;
        }

        let mut requests = lock(&self.output.shared.requests);

        self.position = 0;
        self.data.clear();
        self.data.shrink_to(MAX_IDLE_CAPACITY);
        mem::swap(&mut self.data, &mut requests.data);

        if self.data.is_empty() {
            requests.waker = Some(waker.clone());
        }
    }

    fn take(&mut self, len: usize) -> &[u8] {
        let start = self.position;

        self.position += len;

        &self.data[start..self.position]
    }

    /// `None` if the message is wrong, which has been told to JavaScript.
    fn parse(&mut self, header: Header) -> Option<OwnerMessage> {
        let field = |index: usize| {
            let start = index * size_of::<u32>();

            u32::from_ne_bytes(header[start..start + size_of::<u32>()].try_into().unwrap())
        };
        let (id, handler_id_len, body_len, payload_len) = (
            field(0),
            field(1) as usize,
            field(2) as usize,
            field(3) as usize,
        );
        // NOTE: Both come from a `&str`.
        let handler_id = String::from_utf8_lossy(self.take(handler_id_len)).into_owned();
        let body = self.take(body_len);
        let body = if id == NOTIFICATION_ID {
            serde_json::from_slice::<OwnerNotification>(body).map(OwnerMessageBody::Notification)
        } else {
            serde_json::from_slice::<RequestBody>(body)
                .map(|body| OwnerMessageBody::Request { id, body })
        };
        let payload = self.take(payload_len);

        match body {
            Ok(mut body) => {
                if !payload.is_empty() {
                    body.set_payload(payload.to_vec());
                }

                Some(OwnerMessage { handler_id, body })
            }
            Err(error) if id == NOTIFICATION_ID => {
                self.output
                    .log_error(&format!("discarding invalid notification: {error}"));

                None
            }
            Err(error) => {
                self.output
                    .reject_request(id, &format!("invalid request: {error}"));

                None
            }
        }
    }
}

impl WorkerInput for Input {
    fn next(&mut self, waker: &Waker) -> Option<OwnerMessage> {
        loop {
            self.refill(waker);

            let header = *self.data[self.position..].first_chunk::<{ size_of::<Header>() }>()?;

            self.position += header.len();

            if let Some(message) = self.parse(header) {
                return Some(message);
            }
        }
    }
}

fn run(settings: WorkerSettings, version: &str, output: &Arc<OutputSender>) {
    let input = Input {
        output: Arc::clone(output),
        data: Vec::new(),
        position: 0,
    };
    let result = settings.try_into().and_then(|settings| {
        mediasoup_worker::run(settings, version, input, {
            let output = Arc::clone(output);
            // It is reused.
            let mut json = Vec::new();

            move |message| {
                json.clear();

                // NOTE: Messages are turned into JSON here, rather than when JavaScript takes them,
                // since they have a lot of small allocations that this thread must release, see
                // [`Requests`].
                write_message(&mut json, &message);

                let payload = match &message {
                    WorkerMessage::Notification { body, .. } => body.payload(),
                    WorkerMessage::Response { .. } | WorkerMessage::Log(_) => None,
                };

                output.send(&json, payload.unwrap_or_default());
            }
        })
    });

    output.exit(result.into());
}

/// Writes a message as one of these arrays:
///
/// - Response: `[id, data]`, or `[id, null, error kind, reason]` if the request failed.
/// - Notification: `[handler id, notification]`, followed by the size of its payload if it has one.
/// - Log: `[text]`.
fn write_message(json: &mut Vec<u8>, message: &WorkerMessage) {
    match message {
        WorkerMessage::Response { id, result } => match result {
            Ok(data) => write_json(json, &(id, data)),
            Err(error) => write_json(json, &(id, (), error.kind(), error.to_string())),
        },
        WorkerMessage::Notification { handler_id, body } => match body.payload() {
            Some(payload) => write_json(json, &(handler_id, body, payload.len())),
            None => write_json(json, &(handler_id, body)),
        },
        WorkerMessage::Log(text) => write_json(json, &[text]),
    }
}

/// Writes an item of the array of messages, followed by a comma.
fn write_json(json: &mut Vec<u8>, item: &impl Serialize) {
    // Writing into memory does not fail, and all the keys are strings.
    serde_json::to_writer(&mut *json, item).expect("message not serializable");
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
    pub num_threads: Option<f64>,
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
            num_threads: match settings.num_threads {
                None => default.num_threads,
                // The Worker checks the limits.
                Some(threads) if threads >= 0.0 && threads.fract() == 0.0 => threads as usize,
                Some(threads) => {
                    return Err(error(format!(
                        "numThreads must be a positive integer [value:{threads}]"
                    )));
                }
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
    /// `on_output` is called with the messages sent by the Worker since the previous call, if any, as
    /// a JSON array (see [`write_message()`]), with the payloads of those that have it, if any, one
    /// after the other, and with the reason of the exit if the Worker terminated.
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
                        messages,
                        payloads,
                        exit,
                    } = mem::take(&mut *lock(&shared.output));
                    let messages = into_json_array(messages)?;

                    Ok(FnArgs::from((
                        messages,
                        (!payloads.is_empty()).then(|| Buffer::from(payloads)),
                        exit,
                    )))
                })?
        };
        let thread = thread::Builder::new()
            .name("mediasoup-worker".to_owned())
            .spawn({
                let output = Arc::new(OutputSender {
                    shared: Arc::clone(&shared),
                    on_output,
                });

                move || run(settings, &version, &output)
            })
            .map_err(|error| Error::from_reason(format!("cannot create thread: {error}")))?;

        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Sends a request to the Worker, or a notification if `id` is 0. `body` is JSON, and `payload`
    /// the binary data of those that have it. Everything is copied.
    #[napi]
    pub fn send(
        &self,
        id: u32,
        handler_id: String,
        body: String,
        payload: Option<Uint8ArraySlice<'_>>,
    ) {
        self.shared.send(
            id,
            &handler_id,
            &body,
            payload.as_deref().unwrap_or_default(),
        );
    }
}

/// Node drops it when its environment terminates (the process exits or the `worker_threads` Worker
/// that created it terminates), so the thread must not outlive it.
impl Drop for NativeWorker {
    fn drop(&mut self) {
        // It is ignored if the Worker already terminated.
        self.shared
            .send(NOTIFICATION_ID, "", r#"{"event":"worker.close"}"#, &[]);

        if let Some(thread) = self.thread.take() {
            // Panics of the Worker are already caught.
            let _ = thread.join();
        }
    }
}
