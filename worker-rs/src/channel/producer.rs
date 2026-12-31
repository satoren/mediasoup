use super::{MESSAGE_MAX_LEN, SIZE_PREFIX_LEN};
use crate::fbs::channel as fbs;
use crate::ffi::{ChannelWriteCtx, ChannelWriteFn};
use crate::logger::ms_error_std;
use crate::threads::{Message, Threads, MAIN_THREAD};
use mio::unix::SourceFd;
use mio::{Interest, Registry, Token};
use planus::Builder;
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::sync::Arc;

const MS_CLASS: &str = "Channel::ChannelSocket";

/// Time given to the other side to read what is left when the channel is closed.
const FLUSH_TIMEOUT_MS: libc::c_int = 1000;

enum Transport {
    Pipe {
        file: File,
        /// Data that could not be written yet since the pipe was full.
        pending: Vec<u8>,
    },
    Callback {
        write_fn: ChannelWriteFn,
        ctx: ChannelWriteCtx,
    },
    /// The main thread writes the messages of the others.
    MainThread {
        threads: Arc<Threads>,
        /// Given to it when flushed. If it were given at once, the owner of the Worker could react to a
        /// message before the other threads know what was sent to them while handling it.
        pending: Vec<Message>,
    },
}

impl Transport {
    fn write(&mut self, message: &[u8]) {
        match self {
            Self::Pipe { file, pending } => {
                // Keep the order if there is something still pending.
                let written = if pending.is_empty() {
                    write_until_blocked(file, message)
                } else {
                    Ok(0)
                };

                match written {
                    Ok(written) => pending.extend_from_slice(&message[written..]),
                    // The other side is gone, which the reading side will notice.
                    Err(error) if error.kind() == ErrorKind::BrokenPipe => {}
                    Err(error) => ms_error_std!("Send", "write failed: {error}"),
                }
            }
            Self::Callback { write_fn, ctx } => {
                // SAFETY: The caller of `mediasoup_worker_run()` guarantees that both are valid
                // until it returns, and `message` is valid during the call.
                unsafe { write_fn(message.as_ptr(), message.len() as u32, *ctx) };
            }
            Self::MainThread { pending, .. } => pending.push(Message::Output(message.to_vec())),
        }
    }
}

struct Inner {
    transport: Transport,
    // Reused by all messages.
    builder: Builder,
    buffer: Vec<u8>,
}

/// Writing side of the channel.
pub(crate) struct ChannelSocket {
    inner: RefCell<Inner>,
    closed: Cell<bool>,
}

impl ChannelSocket {
    /// `file` must be non-blocking.
    pub(crate) fn from_pipe(file: File) -> Self {
        Self::new(Transport::Pipe {
            file,
            pending: Vec::new(),
        })
    }

    pub(crate) fn from_callback(write_fn: ChannelWriteFn, ctx: ChannelWriteCtx) -> Self {
        Self::new(Transport::Callback { write_fn, ctx })
    }

    /// For any thread but the main one.
    pub(crate) fn from_main_thread(threads: Arc<Threads>) -> Self {
        Self::new(Transport::MainThread {
            threads,
            pending: Vec::new(),
        })
    }

    fn new(transport: Transport) -> Self {
        Self {
            inner: RefCell::new(Inner {
                transport,
                builder: Builder::new(),
                buffer: Vec::new(),
            }),
            closed: Cell::new(false),
        }
    }

    /// Makes the event loop tell when [`Self::flush()`] must be called.
    pub(crate) fn register(&self, registry: &Registry, token: Token) -> io::Result<()> {
        match &self.inner.borrow().transport {
            Transport::Pipe { file, .. } => {
                registry.register(&mut SourceFd(&file.as_raw_fd()), token, Interest::WRITABLE)
            }
            Transport::Callback { .. } | Transport::MainThread { .. } => Ok(()),
        }
    }

    pub(crate) fn notify(&self, handler_id: String, body: fbs::ChannelNotificationBody) {
        self.send(fbs::ChannelSocketMessageBody::ChannelNotification(
            Box::new(fbs::ChannelNotification { handler_id, body }),
        ));
    }

    pub(crate) fn send_log(&self, log: String) {
        self.send(fbs::ChannelSocketMessageBody::ChannelSocketLog(Box::new(
            fbs::ChannelSocketLog { data: log },
        )));
    }

    pub(crate) fn send(&self, data: fbs::ChannelSocketMessageBody) {
        if self.closed.get() {
            return;
        }

        let Inner {
            transport,
            builder,
            buffer,
        } = &mut *self.inner.borrow_mut();

        builder.clear();

        let payload = builder.finish(fbs::ChannelSocketMessage { data }, None);

        if payload.len() > MESSAGE_MAX_LEN - SIZE_PREFIX_LEN {
            ms_error_std!("Send", "message too big");

            return;
        }

        buffer.clear();
        buffer.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buffer.extend_from_slice(payload);
        transport.write(buffer);
    }

    /// Writes a message of other thread, which includes its size prefix.
    pub(crate) fn write(&self, message: &[u8]) {
        if !self.closed.get() {
            self.inner.borrow_mut().transport.write(message);
        }
    }

    /// Writes as much pending data as possible.
    pub(crate) fn flush(&self) {
        match &mut self.inner.borrow_mut().transport {
            Transport::Pipe { file, pending } => match write_until_blocked(file, pending) {
                Ok(written) => drop(pending.drain(..written)),
                Err(error) => {
                    ms_error_std!("flush", "write failed: {error}");

                    pending.clear();
                }
            },
            Transport::Callback { .. } => {}
            Transport::MainThread { threads, pending } => {
                if !pending.is_empty() {
                    threads.send_now(MAIN_THREAD, pending.drain(..));
                }
            }
        }
    }

    /// Writes what is left, giving up if the other side is not reading, and closes the channel.
    pub(crate) fn close(&self) {
        if self.closed.replace(true) {
            return;
        }

        loop {
            self.flush();

            if let Transport::Pipe { file, pending } = &self.inner.borrow().transport {
                if !pending.is_empty() && wait_writable(file) {
                    continue;
                }
            }

            break;
        }
    }
}

fn write_until_blocked(file: &mut File, data: &[u8]) -> io::Result<usize> {
    let mut written = 0;

    while written < data.len() {
        match file.write(&data[written..]) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(len) => written += len,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }

    Ok(written)
}

fn wait_writable(file: &File) -> bool {
    let mut poll_fd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };

    // SAFETY: `poll_fd` is a valid array of a single element.
    unsafe { libc::poll(&mut poll_fd, 1, FLUSH_TIMEOUT_MS) > 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::thread;

    #[test]
    fn messages_are_not_lost_nor_reordered_when_the_pipe_is_full() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();

        ours.set_nonblocking(true).unwrap();

        let channel = ChannelSocket::from_pipe(File::from(OwnedFd::from(ours)));
        let logs = (0..20)
            .map(|n| format!("{n}:{}", "x".repeat(100_000)))
            .collect::<Vec<_>>();

        for log in &logs {
            channel.send_log(log.clone());
        }

        let reader = thread::spawn(move || {
            let mut data = Vec::new();

            theirs.read_to_end(&mut data).unwrap();

            data
        });

        channel.close();
        // Ignored since it is closed.
        channel.send_log("late".to_owned());
        drop(channel);

        let data = reader.join().unwrap();
        let mut rest = &data[..];

        for expected in &logs {
            let (prefix, tail) = rest.split_at(SIZE_PREFIX_LEN);
            let len = u32::from_le_bytes(prefix.try_into().unwrap()) as usize;
            let message = <fbs::ChannelSocketMessageRef<'_> as planus::ReadAsRoot>::read_as_root(
                &tail[..len],
            )
            .unwrap();

            let Ok(fbs::ChannelSocketMessageBodyRef::ChannelSocketLog(log)) = message.data() else {
                panic!("not a log");
            };

            assert_eq!(log.data().unwrap(), expected);
            rest = &tail[len..];
        }

        assert!(rest.is_empty());
    }

    fn pair() -> (ChannelSocket, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();

        ours.set_nonblocking(true).unwrap();

        (
            ChannelSocket::from_pipe(File::from(OwnedFd::from(ours))),
            theirs,
        )
    }

    fn num_pending(channel: &ChannelSocket) -> usize {
        match &channel.inner.borrow().transport {
            Transport::Pipe { pending, .. } => pending.len(),
            Transport::Callback { .. } | Transport::MainThread { .. } => unreachable!(),
        }
    }

    #[test]
    fn too_big_messages_are_dropped() {
        let (channel, mut theirs) = pair();

        channel.send_log("x".repeat(MESSAGE_MAX_LEN));
        assert_eq!(num_pending(&channel), 0);
        channel.send_log("next".to_owned());
        channel.close();
        drop(channel);

        let mut data = Vec::new();

        theirs.read_to_end(&mut data).unwrap();
        assert!(data.len() < 100 && data.windows(4).any(|window| window == b"next"));
    }

    #[test]
    fn nothing_is_kept_once_the_other_side_is_gone() {
        let (channel, theirs) = pair();

        while num_pending(&channel) == 0 {
            channel.send_log("x".repeat(100_000));
        }

        drop(theirs);
        channel.flush();
        assert_eq!(num_pending(&channel), 0);
        channel.send_log("late".to_owned());
        assert_eq!(num_pending(&channel), 0);
        // It does not wait for anybody.
        channel.close();
    }
}
