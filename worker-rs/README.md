# mediasoup-worker (Rust)

Pure Rust implementation of the mediasoup worker. No C or C++ code is compiled: it depends on neither libuv, OpenSSL nor libsrtp.

It implements everything that the C++ worker in `worker/` does, except what is listed in [Limitations](#limitations). The Node and Rust libraries use it by default, except in Windows.

## Design

- It speaks the same FlatBuffers protocol (`worker/fbs`) as the C++ worker, so the Node and Rust libraries need no changes.
- As a binary (`mediasoup-worker`) it uses the file descriptors 3 and 4 and the same exit codes. The Node library runs it.
- As a library it exports the same items as `mediasoup-sys`. The Rust library uses it.

- Each Worker runs in a single thread with its own `mio` event loop. Entities are owned by their parent and found by id, there are no back pointers.
- Protocols (ICE, DTLS, SRTP, SCTP, RTP streams, BWE...) do not perform any I/O nor read the clock. See [PORTING.md](PORTING.md) for the architecture, and [CPP_BUGS.md](CPP_BUGS.md) for the bugs found in the C++ worker.
- Packets are copied once per Consumer rather than being modified and restored, so entities do not share mutable state.

## Using the C++ worker instead

- In Node, install mediasoup with the `MEDIASOUP_WORKER_IMPL=cpp` environment variable. If both are available, `MEDIASOUP_WORKER_BIN` tells which binary to run.
- In Rust, enable the `cpp-worker` feature of the `mediasoup` crate.

## Limitations

- **Only Unix platforms are supported.** The C++ worker is used in Windows.
- **DTLS certificates must be ECDSA (P-256 or P-384)**, both the ones given in `dtlsCertificateFile` and the ones of the remote endpoints. The Worker does not start if a RSA one is given. This comes from the [dimpl](https://crates.io/crates/dimpl) crate, as well as the following ones:
  - Just the ECDHE-ECDSA cipher suites with AES-GCM or ChaCha20-Poly1305 are available, and the Extended Master Secret extension is mandatory. Current browsers fulfil all this.
  - `SRTP_AES128_CM_SHA1_32` is not negotiated in WebRtcTransports, although PlainTransports can use it.
- Text dumps, `MS_RTC_LOGGER_RTP` and other compile time debugging options of the C++ worker do not exist.

## Development

```bash
cargo fmt -p mediasoup-worker -- --check
cargo clippy -p mediasoup-worker --all-targets -- -D warnings
cargo test -p mediasoup-worker
```

The tests of the Node library (`npm run worker:build` and `npm run test:node`) and the ones of the Rust library (`cargo test -p mediasoup`) also run with this worker.

Parsers and the whole path of the packets through a Router are fuzzed with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), which needs a nightly toolchain. The targets are in `fuzz/fuzz_targets`:

```bash
cd worker-rs/fuzz
cargo +nightly fuzz run router
```
