# mediasoup-worker (Rust)

Pure Rust implementation of the mediasoup worker. No C or C++ code is compiled: it depends on neither libuv, OpenSSL nor libsrtp.

It implements everything that the original C++ worker does, except what is listed in [Limitations](#limitations). It is the one that the Node and Rust libraries use.

## Design

- Requests, responses and notifications are the types of its `protocol` module. The Rust library uses them as is, and the native addon of the Node one converts them from and to JSON, with the RTP, RTCP and data channel messages apart as binary data.
- It is just a library, whose `run()` function runs a Worker in the current thread. There is no executable. The Rust library uses it directly, and the Node one by means of the native addon in the `worker-node` folder.
- Each Worker runs in a single thread with its own `mio` event loop. Entities are owned by their parent and found by id, there are no back pointers.
- Protocols (ICE, DTLS, SRTP, SCTP, RTP streams, BWE...) do not perform any I/O nor read the clock. See [PORTING.md](PORTING.md) for the architecture, and [CPP_BUGS.md](CPP_BUGS.md) for the bugs found in the C++ worker.
- What negotiates RTP capabilities and parameters (`ortc` module) is not used by the Worker itself but by both libraries, the Node one by means of its native addon.
- Packets are copied once per Consumer rather than being modified and restored, so entities do not share mutable state.

## Limitations

- **DTLS certificates must be ECDSA (P-256 or P-384)**, both the ones given in `dtlsCertificateFile` and the ones of the remote endpoints. The Worker does not start if a RSA one is given. This comes from the [dimpl](https://crates.io/crates/dimpl) crate, as well as the following ones:
  - In DTLS 1.2 just the ECDHE-ECDSA cipher suites with AES-GCM or ChaCha20-Poly1305 are available, and the Extended Master Secret extension is mandatory. Current browsers fulfil all this.
  - Keys can only be exchanged with X25519, P-256 and P-384, and also with X25519MLKEM768 in DTLS 1.3. P-521 and X448 are not available. Current browsers fulfil this too.
  - In DTLS 1.3 a failure of the Worker in the middle of the handshake is not told to the remote endpoint, which gives up once its own handshake times out.
  - When the Worker is the DTLS client, the post-quantum key exchange of DTLS 1.3 (X25519MLKEM768) takes another round trip, since its key share is only sent once the server asks for it with a HelloRetryRequest. As server, that just happens with clients that support it but do not send its key share at first.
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

There are benchmarks of the forwarding of RTP packets, which go through real sockets, of their encryption, and of the DTLS 1.3 handshake with and without the post-quantum key exchange. Run them with the same optimizations that `npm run worker:build` uses:

```bash
CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
  cargo test --release -p mediasoup-worker --lib -- --ignored --nocapture --test-threads=1 bench_
```
