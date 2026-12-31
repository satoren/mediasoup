use super::{MESSAGE_MAX_LEN, SIZE_PREFIX_LEN};
use crate::ffi::{self, AsyncHandle, ChannelReadCtx, ChannelReadFn};
use crate::logger::ms_error_std;
use mio::unix::SourceFd;
use mio::{Interest, Registry, Token, Waker};
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::{ptr, slice};

const MS_CLASS: &str = "Channel::ConsumerSocket";

const READ_CHUNK_LEN: usize = 65536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadStatus {
    /// There is nothing else to read for now.
    Drained,
    /// The other side closed the channel or sent garbage.
    Closed,
}

enum Transport {
    Pipe {
        file: File,
        /// Received data not processed yet, always starting with a size prefix.
        buffer: Vec<u8>,
    },
    Callback {
        read_fn: ChannelReadFn,
        ctx: ChannelReadCtx,
        /// Lets the other side tell that there is something to read. Only set once registered.
        handle: Option<AsyncHandle>,
    },
}

/// Reading side of the channel.
pub(crate) struct ConsumerSocket {
    transport: Transport,
}

impl ConsumerSocket {
    /// `file` must be non-blocking.
    pub(crate) fn from_pipe(file: File) -> Self {
        Self {
            transport: Transport::Pipe {
                file,
                buffer: Vec::new(),
            },
        }
    }

    pub(crate) fn from_callback(read_fn: ChannelReadFn, ctx: ChannelReadCtx) -> Self {
        Self {
            transport: Transport::Callback {
                read_fn,
                ctx,
                handle: None,
            },
        }
    }

    /// Makes the event loop tell when [`Self::read()`] must be called, by means of `token` or `waker`.
    ///
    /// NOTE: An event loop can only have one `Waker`, so it is shared with other uses.
    pub(crate) fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        waker: &Arc<Waker>,
    ) -> io::Result<()> {
        match &mut self.transport {
            Transport::Pipe { file, .. } => {
                registry.register(&mut SourceFd(&file.as_raw_fd()), token, Interest::READABLE)
            }
            Transport::Callback { handle, .. } => {
                // The other side only knows the handle once we call it to read, so do it as soon
                // as the loop starts.
                waker.wake()?;
                *handle = Some(AsyncHandle::new(Arc::clone(waker)));

                Ok(())
            }
        }
    }

    /// Whether the waker given to [`Self::register()`] tells that there may be something to read.
    pub(crate) fn uses_waker(&self) -> bool {
        matches!(self.transport, Transport::Callback { .. })
    }

    /// Reads until there is nothing left, calling `on_message` with each message (without its size
    /// prefix) until it returns `false`.
    pub(crate) fn read(&mut self, mut on_message: impl FnMut(&[u8]) -> bool) -> ReadStatus {
        match &mut self.transport {
            Transport::Pipe { file, buffer } => read_pipe(file, buffer, on_message),
            Transport::Callback {
                read_fn,
                ctx,
                handle,
            } => {
                let handle = handle
                    .as_ref()
                    .map_or(ffi::NULL_HANDLE, AsyncHandle::as_ffi);

                loop {
                    let mut message = ptr::null_mut();
                    let mut message_len = 0;
                    let mut message_ctx = 0;

                    // SAFETY: The caller of `mediasoup_worker_run()` guarantees that both are
                    // valid until it returns, and all output pointers are valid.
                    let free_fn = unsafe {
                        read_fn(
                            &mut message,
                            &mut message_len,
                            &mut message_ctx,
                            handle,
                            *ctx,
                        )
                    };
                    let Some(free_fn) = free_fn else {
                        return ReadStatus::Drained;
                    };

                    // SAFETY: A free function means that a message was given, which is valid until
                    // that function is called.
                    let keep_reading =
                        on_message(unsafe { slice::from_raw_parts(message, message_len as usize) });

                    // SAFETY: Called once with the values given by the other side.
                    unsafe { free_fn(message, message_len, message_ctx) };

                    if !keep_reading {
                        return ReadStatus::Drained;
                    }
                }
            }
        }
    }
}

fn read_pipe(
    file: &mut File,
    buffer: &mut Vec<u8>,
    mut on_message: impl FnMut(&[u8]) -> bool,
) -> ReadStatus {
    let mut chunk = [0; READ_CHUNK_LEN];

    loop {
        match file.read(&mut chunk) {
            Ok(0) => return ReadStatus::Closed,
            Ok(len) => buffer.extend_from_slice(&chunk[..len]),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => return ReadStatus::Drained,
            Err(error) => {
                ms_error_std!("read", "read failed: {error}");

                return ReadStatus::Closed;
            }
        }

        let mut start = 0;

        while let Some(prefix) = buffer[start..].first_chunk::<SIZE_PREFIX_LEN>() {
            let message_start = start + SIZE_PREFIX_LEN;
            let message_len = u32::from_le_bytes(*prefix) as usize;

            if message_len > MESSAGE_MAX_LEN - SIZE_PREFIX_LEN {
                ms_error_std!("read", "message too big");

                return ReadStatus::Closed;
            }

            let Some(message) = buffer.get(message_start..message_start + message_len) else {
                break;
            };

            if !on_message(message) {
                return ReadStatus::Drained;
            }

            start = message_start + message_len;
        }

        buffer.drain(..start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    fn pair() -> (ConsumerSocket, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();

        ours.set_nonblocking(true).unwrap();

        (
            ConsumerSocket::from_pipe(File::from(OwnedFd::from(ours))),
            theirs,
        )
    }

    fn read_all(consumer: &mut ConsumerSocket) -> (Vec<Vec<u8>>, ReadStatus) {
        let mut messages = Vec::new();
        let status = consumer.read(|message| {
            messages.push(message.to_vec());

            true
        });

        (messages, status)
    }

    #[test]
    fn messages_are_split_and_reassembled() {
        let (mut consumer, mut peer) = pair();

        // Two whole messages and the beginning of a third one, in the middle of its size prefix.
        peer.write_all(b"\x03\0\0\0abc\0\0\0\0\x02\0").unwrap();
        assert_eq!(
            read_all(&mut consumer),
            (vec![b"abc".to_vec(), Vec::new()], ReadStatus::Drained)
        );

        peer.write_all(b"\0\0d").unwrap();
        assert_eq!(read_all(&mut consumer), (vec![], ReadStatus::Drained));

        peer.write_all(b"e").unwrap();
        drop(peer);
        assert_eq!(
            read_all(&mut consumer),
            (vec![b"de".to_vec()], ReadStatus::Closed)
        );
    }

    #[test]
    fn reading_can_be_stopped() {
        let (mut consumer, mut peer) = pair();
        let mut messages = 0;

        peer.write_all(b"\x01\0\0\0a\x01\0\0\0b").unwrap();

        let status = consumer.read(|_| {
            messages += 1;

            false
        });

        assert_eq!((messages, status), (1, ReadStatus::Drained));
    }

    #[test]
    fn errors_close_the_channel() {
        // It cannot be read.
        let file = File::options().write(true).open("/dev/null").unwrap();

        assert_eq!(
            read_all(&mut ConsumerSocket::from_pipe(file)),
            (vec![], ReadStatus::Closed)
        );
    }

    #[test]
    fn too_big_message_closes_the_channel() {
        let (mut consumer, mut peer) = pair();

        peer.write_all(&u32::MAX.to_le_bytes()).unwrap();
        assert_eq!(read_all(&mut consumer), (vec![], ReadStatus::Closed));
    }
}
