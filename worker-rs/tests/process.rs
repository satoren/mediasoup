//! Tests of the `mediasoup-worker` binary, run in the same way in which the Node library does it.

use mediasoup_worker::fbs;
use mediasoup_worker::fbs::channel::{
    ChannelNotification, ChannelNotificationBody, ChannelNotificationBodyRef, ChannelRequest,
    ChannelRequestBody, ChannelRequestErrorType, ChannelRequestResponseBodyRef,
    ChannelRequestResponseRef, ChannelSocketMessage, ChannelSocketMessageBody,
    ChannelSocketMessageBodyRef, ChannelSocketMessageRef,
};
use planus::{Builder, ReadAsRoot};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Process {
    child: Child,
    /// `None` once closed.
    channel: Option<(UnixStream, UnixStream)>,
}

impl Drop for Process {
    fn drop(&mut self) {
        // Both fail if the process already exited, which is fine.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Process {
    fn spawn(args: &[&str]) -> Self {
        let (producer, their_consumer) = UnixStream::pair().unwrap();
        let (consumer, their_producer) = UnixStream::pair().unwrap();
        let (consumer_fd, producer_fd) = (their_consumer.as_raw_fd(), their_producer.as_raw_fd());
        let mut command = Command::new(env!("CARGO_BIN_EXE_mediasoup-worker"));

        consumer.set_read_timeout(Some(TIMEOUT)).unwrap();
        command
            .args(args)
            .env("MEDIASOUP_VERSION", "test")
            .stderr(Stdio::null());

        // SAFETY: Only async-signal-safe functions are called.
        unsafe {
            command.pre_exec(move || {
                // Move them out of the way first, since they could be 3 or 4 themselves.
                let consumer_fd = libc::fcntl(consumer_fd, libc::F_DUPFD_CLOEXEC, 10);
                let producer_fd = libc::fcntl(producer_fd, libc::F_DUPFD_CLOEXEC, 10);

                if libc::dup2(consumer_fd, 3) == -1 || libc::dup2(producer_fd, 4) == -1 {
                    return Err(io::Error::last_os_error());
                }

                Ok(())
            });
        }

        Self {
            child: command.spawn().unwrap(),
            channel: Some((consumer, producer)),
        }
    }

    fn spawn_running(args: &[&str]) -> Self {
        let mut process = Self::spawn(args);
        let pid = process.child.id();

        process.receive(|message| match message {
            ChannelSocketMessageBodyRef::ChannelNotification(notification) => {
                assert_eq!(notification.handler_id().unwrap(), pid.to_string());
                assert!(matches!(
                    notification.body().unwrap(),
                    ChannelNotificationBodyRef::WorkerRunning(_)
                ));

                Some(())
            }
            _ => None,
        });

        process
    }

    fn send(&mut self, data: ChannelSocketMessageBody) {
        let mut builder = Builder::new();
        let payload = builder.finish(ChannelSocketMessage { data }, None);
        let (_, producer) = self.channel.as_mut().unwrap();

        producer
            .write_all(&(payload.len() as u32).to_le_bytes())
            .unwrap();
        producer.write_all(payload).unwrap();
    }

    /// Receives messages until `f` returns something.
    fn receive<R>(&mut self, f: impl Fn(ChannelSocketMessageBodyRef<'_>) -> Option<R>) -> R {
        let (consumer, _) = self.channel.as_mut().unwrap();

        loop {
            let mut prefix = [0; 4];

            consumer.read_exact(&mut prefix).unwrap();

            let mut payload = vec![0; u32::from_le_bytes(prefix) as usize];

            consumer.read_exact(&mut payload).unwrap();

            let message = ChannelSocketMessageRef::read_as_root(&payload).unwrap();

            if let Some(result) = f(message.data().unwrap()) {
                return result;
            }
        }
    }

    fn request<R>(
        &mut self,
        handler_id: &str,
        body: ChannelRequestBody,
        f: impl Fn(ChannelRequestResponseRef<'_>) -> R,
    ) -> R {
        self.send(ChannelSocketMessageBody::ChannelRequest(Box::new(
            ChannelRequest {
                id: 1234,
                handler_id: handler_id.to_owned(),
                body,
            },
        )));

        self.receive(|message| match message {
            ChannelSocketMessageBodyRef::ChannelRequestResponse(response) => {
                assert_eq!(response.id().unwrap(), 1234);

                Some(f(response))
            }
            _ => None,
        })
    }

    fn signal(&self, signal: i32) {
        // SAFETY: It is our child and it has not been waited yet.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }

    fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();

        while start.elapsed() < TIMEOUT {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }

            thread::sleep(Duration::from_millis(5));
        }

        panic!("process did not exit");
    }
}

fn error_type(response: ChannelRequestResponseRef<'_>) -> Option<ChannelRequestErrorType> {
    response
        .error()
        .unwrap()
        .map(|error| error.type_().unwrap())
}

#[test]
fn requests_are_replied() {
    let mut process = Process::spawn_running(&[]);
    let pid = process.child.id();
    let create_router = || {
        ChannelRequestBody::WorkerCreateRouter(Box::new(fbs::WorkerCreateRouterRequest {
            router_id: "router".to_owned(),
        }))
    };
    let close_router = || {
        ChannelRequestBody::WorkerCloseRouter(Box::new(fbs::WorkerCloseRouterRequest {
            router_id: "router".to_owned(),
        }))
    };
    let router_dump = || ChannelRequestBody::RouterDump(Box::new(fbs::rtc::RouterDumpRequest {}));
    let mut request = |handler_id: &str, body| process.request(handler_id, body, error_type);

    assert_eq!(request("", create_router()), None);
    assert_eq!(
        request("", create_router()),
        Some(ChannelRequestErrorType::GenericError)
    );
    assert_eq!(request("router", router_dump()), None);
    assert_eq!(
        request("other", router_dump()),
        Some(ChannelRequestErrorType::NotFoundError)
    );

    process.request(
        "",
        ChannelRequestBody::WorkerDump(Box::new(fbs::WorkerDumpRequest {})),
        |response| {
            let Some(ChannelRequestResponseBodyRef::WorkerDump(dump)) = response.body().unwrap()
            else {
                panic!("not a Worker dump");
            };
            let handlers = dump.channel_message_handlers().unwrap();

            assert_eq!(dump.pid().unwrap(), pid);
            assert_eq!(dump.router_ids().unwrap().len(), 1);
            assert_eq!(handlers.channel_request_handlers().unwrap().len(), 1);
        },
    );

    let mut request = |handler_id: &str, body| process.request(handler_id, body, error_type);

    assert_eq!(request("", close_router()), None);
    assert_eq!(
        request("", close_router()),
        Some(ChannelRequestErrorType::NotFoundError)
    );
    assert_eq!(
        request("router", router_dump()),
        Some(ChannelRequestErrorType::NotFoundError)
    );
}

#[test]
fn logs_are_sent_through_the_channel() {
    let mut process = Process::spawn(&["--logLevel=debug", "--logTag=info"]);

    process.receive(|message| match message {
        ChannelSocketMessageBodyRef::ChannelSocketLog(log) => {
            assert_eq!(
                log.data().unwrap(),
                "Dmediasoup-worker::mediasoup_worker_run() | starting mediasoup-worker process \
                 [version:test]"
            );

            Some(())
        }
        _ => None,
    });
}

#[test]
fn wrong_settings_exit_code() {
    let mut process = Process::spawn(&["--logLevel=chicken"]);

    assert_eq!(process.wait().code(), Some(42));
}

#[test]
fn missing_version_exit_code() {
    let status = Command::new(env!("CARGO_BIN_EXE_mediasoup-worker"))
        .env_remove("MEDIASOUP_VERSION")
        .stderr(Stdio::null())
        .status()
        .unwrap();

    assert_eq!(status.code(), Some(41));
}

#[test]
fn it_exits_when_asked_to_close() {
    let mut process = Process::spawn_running(&[]);

    process.send(ChannelSocketMessageBody::ChannelNotification(Box::new(
        ChannelNotification {
            handler_id: String::new(),
            body: ChannelNotificationBody::WorkerClose(Box::new(fbs::WorkerCloseNotification {})),
        },
    )));

    assert_eq!(process.wait().code(), Some(0));
}

#[test]
fn it_exits_when_the_channel_is_closed() {
    let mut process = Process::spawn_running(&[]);

    process.channel = None;

    assert_eq!(process.wait().code(), Some(0));
}

#[test]
fn signals() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let mut process = Process::spawn_running(&[]);

        for ignored in [
            libc::SIGPIPE,
            libc::SIGHUP,
            libc::SIGALRM,
            libc::SIGUSR1,
            libc::SIGUSR2,
        ] {
            process.signal(ignored);
        }

        // Still alive.
        process.request(
            "",
            ChannelRequestBody::WorkerDump(Box::new(fbs::WorkerDumpRequest {})),
            |response| assert_eq!(error_type(response), None),
        );

        process.signal(signal);

        let status = process.wait();

        assert_eq!((status.code(), status.signal()), (Some(0), None));
    }
}
