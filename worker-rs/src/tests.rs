//! Tests of Workers that run in a thread of the owner and talk with it by means of functions, which is
//! what the Rust library does.

use super::*;
use crate::fbs::channel::{
    ChannelNotification, ChannelNotificationBody as Notification, ChannelRequest,
    ChannelRequestBody as Request, ChannelRequestResponseBody as Response, ChannelSocketMessage,
    ChannelSocketMessageBody as Message, ChannelSocketMessageRef,
};
use planus::ReadAsRoot;
use std::collections::VecDeque;
use std::ffi::CString;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);

/// What the functions given to the Worker use.
struct Owner {
    /// Messages for the Worker.
    messages: Mutex<VecDeque<Vec<u8>>>,
    /// To tell it that there are messages. It is known once it reads for first time.
    handle: Mutex<Option<UvAsyncT>>,
    /// Those given to it that were not freed yet.
    borrowed: AtomicUsize,
    sent: Mutex<Sender<Message>>,
}

unsafe extern "C" fn read(
    message: *mut *mut u8,
    message_len: *mut u32,
    message_ctx: *mut usize,
    handle: UvAsyncT,
    ctx: ChannelReadCtx,
) -> ChannelReadFreeFn {
    let owner = &*ctx.0.cast::<Owner>();

    *owner.handle.lock().unwrap() = Some(handle);

    let data = owner
        .messages
        .lock()
        .unwrap()
        .pop_front()?
        .into_boxed_slice();

    *message_len = data.len() as u32;
    *message = Box::into_raw(data).cast();
    *message_ctx = ctx.0 as usize;
    owner.borrowed.fetch_add(1, Ordering::SeqCst);

    Some(free)
}

unsafe extern "C" fn free(message: *mut u8, message_len: u32, message_ctx: usize) {
    drop(Box::from_raw(ptr::slice_from_raw_parts_mut(
        message,
        message_len as usize,
    )));
    (*(message_ctx as *const Owner))
        .borrowed
        .fetch_sub(1, Ordering::SeqCst);
}

unsafe extern "C" fn write(message: *const u8, message_len: u32, ctx: ChannelWriteCtx) {
    let owner = &*ctx.0.cast::<Owner>();
    let data = slice::from_raw_parts(message, message_len as usize);
    let (prefix, data) = data.split_first_chunk().unwrap();

    assert_eq!(u32::from_le_bytes(*prefix) as usize, data.len());

    let message = ChannelSocketMessageRef::read_as_root(data)
        .and_then(ChannelSocketMessage::try_from)
        .unwrap();

    owner.sent.lock().unwrap().send(message.data).unwrap();
}

struct Tester {
    owner: Arc<Owner>,
    sent: Receiver<Message>,
    thread: Option<JoinHandle<c_int>>,
}

impl Tester {
    /// `messages` are available before the Worker starts.
    fn new(args: &[&str], messages: Vec<Message>) -> Self {
        let (sender, sent) = mpsc::channel();
        let owner = Arc::new(Owner {
            messages: Mutex::new(messages.into_iter().map(serialize).collect()),
            handle: Mutex::new(None),
            borrowed: AtomicUsize::new(0),
            sent: Mutex::new(sender),
        });
        let args: Vec<_> = ["mediasoup-worker"]
            .iter()
            .chain(args)
            .map(|arg| CString::new(*arg).unwrap())
            .collect();
        let thread = {
            let owner = Arc::clone(&owner);

            thread::spawn(move || {
                let argv: Vec<_> = args.iter().map(|arg| arg.as_ptr()).collect();
                let ctx = Arc::as_ptr(&owner).cast();

                // SAFETY: Everything outlives the call.
                unsafe {
                    mediasoup_worker_run(
                        argv.len() as c_int,
                        argv.as_ptr(),
                        c"test".as_ptr(),
                        0,
                        0,
                        read,
                        ChannelReadCtx(ctx),
                        write,
                        ChannelWriteCtx(ctx),
                    )
                }
            })
        };

        Self {
            owner,
            sent,
            thread: Some(thread),
        }
    }

    fn receive(&self) -> Message {
        self.sent.recv_timeout(TIMEOUT).unwrap()
    }

    /// Result of telling the Worker that there are messages.
    fn wake(&self) -> c_int {
        let handle = self.owner.handle.lock().unwrap().unwrap();

        // SAFETY: It is always safe.
        unsafe { uv_async_send(handle) }
    }

    fn give(&self, message: Message) {
        self.owner
            .messages
            .lock()
            .unwrap()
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
    fn exit_code(&mut self) -> c_int {
        self.thread.take().unwrap().join().unwrap()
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
    let mut testers = ["a", "b"].map(|id| Tester::new(&[], vec![create_router(1, id)]));

    for (tester, id) in testers.iter().zip(["a", "b"]) {
        assert_running(&tester.receive());
        // Those given before it started are not missed.
        assert_eq!(response(tester.receive()), (1, None));

        // Several messages at once.
        for request_id in 2..=100 {
            tester.give(create_router(request_id, &format!("{id}{request_id}")));
        }

        assert_eq!(tester.wake(), 0);

        for request_id in 2..=100 {
            assert_eq!(response(tester.receive()), (request_id, None));
        }

        tester.give(request(101, Request::WorkerDump(Box::default())));
        assert_eq!(tester.wake(), 0);

        let (101, Some(Response::WorkerDump(dump))) = response(tester.receive()) else {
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
    assert_eq!(closed.wake(), 0);
    assert_eq!(closed.exit_code(), EXIT_OK);
    assert_eq!(closed.owner.messages.lock().unwrap().len(), 1);
    assert_eq!(closed.owner.borrowed.load(Ordering::SeqCst), 0);
    assert!(closed.sent.try_recv().is_err());
    // The library may still use its handle.
    assert_eq!(closed.wake(), -1);

    running.give(create_router(200, "c"));
    assert_eq!(running.wake(), 0);
    assert_eq!(response(running.receive()), (200, None));
    running.give(close());
    assert_eq!(running.wake(), 0);
    assert_eq!(running.exit_code(), EXIT_OK);
}

#[test]
fn worker_with_threads() {
    let mut tester = Tester::new(
        &["--numThreads=3", "--logLevel=debug", "--logTag=info"],
        vec![create_router(0, "r0")],
    );
    let receive = |tester: &Tester| loop {
        match tester.receive() {
            Message::ChannelSocketLog(_) => {}
            message => break message,
        }
    };

    assert_running(&receive(&tester));
    assert_eq!(response(receive(&tester)), (0, None));

    // Each one goes through all threads.
    for request_id in 1..=100 {
        tester.give(create_router(request_id, &format!("r{request_id}")));
    }

    tester.give(create_router(101, "r1"));
    tester.give(request(102, Request::WorkerDump(Box::default())));
    assert_eq!(tester.wake(), 0);

    let mut responses: Vec<_> = (0..102)
        .map(|_| match receive(&tester) {
            Message::ChannelRequestResponse(response) => response,
            message => panic!("unexpected message: {message:?}"),
        })
        .collect();

    // Those that fail in the first thread are replied before.
    responses.sort_by_key(|response| response.id);
    assert!(responses[..100].iter().all(|it| it.error.is_none()));
    assert!(responses[100].error.is_some());

    let Some(Response::WorkerDump(dump)) = &responses[101].body else {
        panic!("not a dump");
    };

    assert_eq!(dump.router_ids.len(), 101);
    assert_eq!(
        dump.channel_message_handlers.channel_request_handlers.len(),
        101
    );

    tester.give(close());
    assert_eq!(tester.wake(), 0);
    assert_eq!(tester.exit_code(), EXIT_OK);
}

#[test]
fn logs_go_through_the_channel() {
    let mut tester = Tester::new(&["--logLevel=debug", "--logTag=info"], vec![close()]);

    assert_eq!(tester.exit_code(), EXIT_OK);

    let logs = tester.logs();

    for expected in [
        "starting mediasoup-worker process [version:test]",
        "  logLevel: debug",
        "  logTags: info",
        "  rtcMinPort: 10000",
        "  rtcMaxPort: 59999",
        "  numThreads: 1",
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
        &[
            "--logLevel=debug",
            "--logTag=info",
            &format!("--dtlsCertificateFile={certificate}"),
            &format!("--dtlsPrivateKeyFile={private_key}"),
        ],
        vec![close()],
    );

    assert_eq!(tester.exit_code(), EXIT_OK);

    let logs = tester.logs();

    for expected in [
        format!("  dtlsCertificateFile: {certificate}"),
        format!("  dtlsPrivateKeyFile: {private_key}"),
    ] {
        assert!(logs.iter().any(|log| log.ends_with(&expected)), "{logs:?}");
    }
}

#[test]
fn exit_codes() {
    let not_a_certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-cert.pem");
    let private_key = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-key.pem");
    let args = |certificate: &str, private_key: &str| {
        vec![
            format!("--dtlsCertificateFile={certificate}"),
            format!("--dtlsPrivateKeyFile={private_key}"),
        ]
    };

    for (args, expected) in [
        (vec!["--rtcMinPort=0".to_owned()], EXIT_SETTINGS_ERROR),
        (vec!["--numThreads=0".to_owned()], EXIT_SETTINGS_ERROR),
        (vec!["--numThreads=2".to_owned()], EXIT_OK),
        (args(certificate, "/notfound"), EXIT_SETTINGS_ERROR),
        (args(not_a_certificate, private_key), EXIT_UNKNOWN_ERROR),
        (args(certificate, private_key), EXIT_OK),
    ] {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut tester = Tester::new(&args, vec![close()]);

        assert_eq!(tester.exit_code(), expected, "{args:?}");
        // Nobody is told that it is running if it is not.
        assert_eq!(
            tester
                .sent
                .try_iter()
                .any(|message| matches!(message, Message::ChannelNotification(_))),
            expected == EXIT_OK
        );
    }

    // SAFETY: A file descriptor that is not open is just an error.
    let exit_code = unsafe { run_process(&[], "test", -1, -1) };

    assert_eq!(exit_code, EXIT_UNKNOWN_ERROR);
}
