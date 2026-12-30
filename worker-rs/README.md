# mediasoup-worker (Rust)

Pure Rust implementation of the mediasoup worker. No C or C++ code is compiled: it depends on neither libuv, OpenSSL nor libsrtp.

**It is a work in progress and cannot carry media yet.** The C++ worker in `worker/` is still the one used by the Node and Rust libraries, and it will be removed only once all their tests pass with this one.

## Design

- It speaks the same FlatBuffers protocol (`worker/fbs`) as the C++ worker, so the Node and Rust libraries need no changes.
- As a binary (`mediasoup-worker`) it uses the file descriptors 3 and 4 and the same exit codes. Give its path in the `MEDIASOUP_WORKER_BIN` environment variable to use it from Node.
- As a library it exports the same items as `mediasoup-sys`, so it can replace it in `rust/Cargo.toml`:

  ```toml
  [dependencies.mediasoup-sys]
  package = "mediasoup-worker"
  path = "../worker-rs"
  ```

- Each Worker runs in a single thread with its own `mio` event loop. Entities are owned by their parent and found by id, there are no back pointers.
- Requests that are not supported yet are rejected with an error, they are never silently accepted.

## Status

| Area | Status |
| --- | --- |
| Channel (pipes and callbacks), settings, logs, signals | Done (Unix only) |
| `Worker` | Done |
| Port manager and socket options | Done |
| `Router` | Creation, closure and dump |
| `WebRtcServer` | Listening, closure and dump. Nothing is read from its sockets |
| Timers, UDP and TCP I/O | Pending |
| RTP, RTCP, codecs, stream managers, NACK, RTX | Pending |
| `DirectTransport`, `PlainTransport`, `PipeTransport` | Pending |
| `Producer`, `Consumer`, RTP observers | Pending |
| STUN and ICE | Pending |
| SRTP and DTLS | Pending |
| SCTP, `DataProducer`, `DataConsumer` | Pending |
| BWE | Pending |
| `WebRtcTransport` | Pending |
| Windows | Pending |

## Development

```bash
cargo fmt -p mediasoup-worker -- --check
cargo clippy -p mediasoup-worker --all-targets -- -D warnings
cargo test -p mediasoup-worker
```
