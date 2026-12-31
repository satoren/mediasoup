//! Tests of Workers that run in a thread of the owner and talk with it which is what the Node and Rust
//! libraries do.

use super::*;
use crate::channel::ResponseData;
use crate::fbs::channel::{
    ChannelNotification, ChannelNotificationBody as Notification, ChannelRequest,
    ChannelRequestBody as Request, ChannelRequestResponseBody as Response, ChannelSocketMessage,
    ChannelSocketMessageBody as Message, ChannelSocketMessageRef,
};
use crate::types::{WorkerDtlsFiles, WorkerLogLevel, WorkerLogTag};
use planus::ReadAsRoot;
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Pending {
    messages: VecDeque<Vec<u8>>,
    /// It is known once the Worker reads for first time.
    waker: Option<Waker>,
}

struct Input {
    pending: Arc<Mutex<Pending>>,
    current: Vec<u8>,
}

impl WorkerInput for Input {
    fn next(&mut self, waker: &Waker) -> Option<&[u8]> {
        let mut pending = self.pending.lock().unwrap();

        pending.waker = Some(waker.clone());
        self.current = pending.messages.pop_front()?;

        Some(&self.current)
    }
}

struct Tester {
    pending: Arc<Mutex<Pending>>,
    sent: Receiver<Message>,
    /// Responses that are not serialized.
    responses: Receiver<(u32, ResponseData)>,
    thread: Option<JoinHandle<Result<(), ExitError>>>,
}

impl Tester {
    /// `messages` are available before the Worker starts.
    fn new(settings: Settings, messages: Vec<Message>) -> Self {
        let (sender, sent) = mpsc::channel();
        let (response_sender, responses) = mpsc::channel();
        let pending = Arc::new(Mutex::new(Pending {
            messages: messages.into_iter().map(serialize).collect(),
            waker: None,
        }));
        let input = Input {
            pending: Arc::clone(&pending),
            current: Vec::new(),
        };
        let thread = thread::spawn(move || {
            run(settings, "test", input, move |message| {
                let message = match message {
                    WorkerMessage::Serialized(message) => message,
                    WorkerMessage::Response { id, data } => {
                        return response_sender.send((id, data)).unwrap();
                    }
                };
                let message = ChannelSocketMessageRef::read_as_root(message)
                    .and_then(ChannelSocketMessage::try_from)
                    .unwrap();

                sender.send(message.data).unwrap();
            })
        });

        Self {
            pending,
            sent,
            responses,
            thread: Some(thread),
        }
    }

    fn receive(&self) -> Message {
        self.sent.recv_timeout(TIMEOUT).unwrap()
    }

    /// Returns `false` if the Worker already terminated.
    fn wake(&self) -> bool {
        let pending = self.pending.lock().unwrap();

        pending.waker.as_ref().unwrap().wake()
    }

    fn give(&self, message: Message) {
        self.pending
            .lock()
            .unwrap()
            .messages
            .push_back(serialize(message));
    }

    /// Those sent that were not received yet, once it terminated.
    fn logs(&self) -> Vec<String> {
        self.sent
            .try_iter()
            .filter_map(|message| match message {
                Message::ChannelSocketLog(log) => Some(log.data),
                _ => None,
            })
            .collect()
    }

    /// Waits until the Worker terminates.
    fn exit_result(&mut self) -> Result<(), ExitError> {
        self.thread.take().unwrap().join().unwrap()
    }
}

fn debug_settings() -> Settings {
    Settings {
        log_level: WorkerLogLevel::Debug,
        log_tags: vec![WorkerLogTag::Info],
        ..Default::default()
    }
}

fn dtls_files(certificate: &str, private_key: &str) -> WorkerDtlsFiles {
    WorkerDtlsFiles {
        certificate: certificate.into(),
        private_key: private_key.into(),
    }
}

fn serialize(data: Message) -> Vec<u8> {
    planus::Builder::new()
        .finish(ChannelSocketMessage { data }, None)
        .to_vec()
}

fn request(id: u32, body: Request) -> Message {
    Message::ChannelRequest(Box::new(ChannelRequest {
        id,
        handler_id: String::new(),
        body,
    }))
}

fn create_router(id: u32, router_id: &str) -> Message {
    request(
        id,
        Request::WorkerCreateRouter(Box::new(fbs::WorkerCreateRouterRequest {
            router_id: router_id.to_owned(),
        })),
    )
}

fn close() -> Message {
    Message::ChannelNotification(Box::new(ChannelNotification {
        handler_id: String::new(),
        body: Notification::WorkerClose(Box::default()),
    }))
}

fn assert_running(message: &Message) {
    assert!(
        matches!(message, Message::ChannelNotification(notification)
            if matches!(notification.body, Notification::WorkerRunning(_))
                && notification.handler_id == std::process::id().to_string()),
        "{message:?}"
    );
}

/// Id and body of a response that must not be an error.
fn response(message: Message) -> (u32, Option<Response>) {
    match message {
        Message::ChannelRequestResponse(response) if response.error.is_none() => {
            (response.id, response.body)
        }
        message => panic!("unexpected message: {message:?}"),
    }
}

#[test]
fn worker_in_a_thread() {
    // Two of them at the same time, which have nothing in common.
    let mut testers =
        ["a", "b"].map(|id| Tester::new(Settings::default(), vec![create_router(1, id)]));

    for (tester, id) in testers.iter().zip(["a", "b"]) {
        assert_running(&tester.receive());
        // Those given before it started are not missed.
        assert_eq!(response(tester.receive()), (1, None));

        // Several messages at once.
        for request_id in 2..=100 {
            tester.give(create_router(request_id, &format!("{id}{request_id}")));
        }

        assert!(tester.wake());

        for request_id in 2..=100 {
            assert_eq!(response(tester.receive()), (request_id, None));
        }

        tester.give(request(101, Request::WorkerDump(Box::default())));
        assert!(tester.wake());

        let Ok((101, ResponseData::WorkerDump(dump))) = tester.responses.recv_timeout(TIMEOUT)
        else {
            panic!("not a dump");
        };

        assert_eq!(dump.router_ids.len(), 100);
        assert!(dump.router_ids.iter().all(|router| router.starts_with(id)));
    }

    // Closing one does not affect the other.
    let [closed, running] = &mut testers;

    closed.give(close());
    // It is not read.
    closed.give(create_router(200, "late"));
    assert!(closed.wake());
    assert_eq!(closed.exit_result(), Ok(()));
    assert_eq!(closed.pending.lock().unwrap().messages.len(), 1);
    assert!(closed.sent.try_recv().is_err());
    // The library may still use its waker.
    assert!(!closed.wake());

    running.give(create_router(200, "c"));
    assert!(running.wake());
    assert_eq!(response(running.receive()), (200, None));
    running.give(close());
    assert!(running.wake());
    assert_eq!(running.exit_result(), Ok(()));
}

#[test]
fn logs_go_through_the_channel() {
    let mut tester = Tester::new(debug_settings(), vec![close()]);

    assert_eq!(tester.exit_result(), Ok(()));

    let logs = tester.logs();

    for expected in [
        "starting mediasoup-worker process [version:test]",
        "  logLevel: debug",
        "  logTags: info",
        "  rtcMinPort: 10000",
        "  rtcMaxPort: 59999",
    ] {
        assert!(
            logs.iter()
                .any(|log| log.starts_with('D') && log.ends_with(&format!("| {expected}"))),
            "{expected}: {logs:?}"
        );
    }
}

#[test]
fn dtls_files_are_logged() {
    let certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-cert.pem");
    let private_key = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-key.pem");
    let mut tester = Tester::new(
        Settings {
            dtls_files: Some(dtls_files(certificate, private_key)),
            ..debug_settings()
        },
        vec![close()],
    );

    assert_eq!(tester.exit_result(), Ok(()));

    let logs = tester.logs();

    for expected in [
        format!("  dtlsCertificateFile: {certificate}"),
        format!("  dtlsPrivateKeyFile: {private_key}"),
    ] {
        assert!(logs.iter().any(|log| log.ends_with(&expected)), "{logs:?}");
    }
}

#[test]
fn exit_results() {
    let not_a_certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-cert.pem");
    let private_key = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-key.pem");
    let with_files = |certificate: &str, private_key: &str| Settings {
        dtls_files: Some(dtls_files(certificate, private_key)),
        ..Default::default()
    };
    let is_settings_error =
        |result: &Result<(), ExitError>| matches!(result, Err(ExitError::Settings { .. }));

    for (settings, is_expected) in [
        (
            Settings {
                rtc_min_port: 0,
                ..Default::default()
            },
            is_settings_error as fn(&Result<(), ExitError>) -> bool,
        ),
        (with_files(certificate, "/notfound"), is_settings_error),
        (with_files(not_a_certificate, private_key), |result| {
            matches!(result, Err(ExitError::Failure { .. }))
        }),
        (with_files(certificate, private_key), Result::is_ok),
    ] {
        let mut tester = Tester::new(settings, vec![close()]);
        let result = tester.exit_result();

        assert!(is_expected(&result), "{result:?}");
        // Nobody is told that it is running if it is not.
        assert_eq!(
            tester
                .sent
                .try_iter()
                .any(|message| matches!(message, Message::ChannelNotification(_))),
            result.is_ok()
        );
    }
}

/// It must terminate the Worker but not the process, since others may be running in it.
#[test]
fn panics_abort_the_worker() {
    struct PanickingInput;

    impl WorkerInput for PanickingInput {
        fn next(&mut self, _waker: &Waker) -> Option<&[u8]> {
            panic!("on purpose");
        }
    }

    assert_eq!(
        run(Settings::default(), "test", PanickingInput, |_| {}),
        Err(ExitError::Unexpected)
    );
}
