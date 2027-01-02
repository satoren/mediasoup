# mediasoup-worker (Rust)

Pure Rust implementation of the mediasoup worker. No C or C++ code is compiled: it depends on neither libuv, OpenSSL nor libsrtp.

It implements everything that the original C++ worker does, except what is listed in [Limitations](#limitations). It is the one that the Node and Rust libraries use.

## Design

- Requests, responses and notifications are the types of its `protocol` module. The Rust library uses them as is, and the native addon of the Node one converts them from and to JSON, with the RTP, RTCP and data channel messages apart as binary data.
- It is just a library, whose `run()` function runs a Worker in the current thread. There is no executable. The Rust library uses it directly, and the Node one by means of the native addon in the `worker-node` folder.
- Each thread of a Worker has its own `mio` event loop. There is just one unless told otherwise in its settings, see [Threads](#threads). Entities are owned by their parent and found by id, there are no back pointers.
- Protocols (ICE, DTLS, SRTP, SCTP, RTP streams, BWE...) do not perform any I/O nor read the clock. See [PORTING.md](PORTING.md) for the architecture, and [CPP_BUGS.md](CPP_BUGS.md) for the bugs found in the C++ worker.
- What negotiates RTP capabilities and parameters (`ortc` module) is not used by the Worker itself but by both libraries, the Node one by means of its native addon.
- Packets are copied once per Consumer rather than being modified and restored, so entities do not share mutable state.

## Threads

With `numThreads` (`num_threads` in Rust) set to N the Transports of a Router are distributed among N threads, for Routers that need more than a CPU core. The owner of the Worker does not need to do anything else.

- Routers and WebRtcServers are in all threads. Each Transport, along with its Producers and Consumers, is in just one. The main thread is the one that talks with the owner of the Worker and gives each request to the thread that must handle it. RtpObservers are also in the main thread.
- A Router uses a single thread until it is busy (50%) or it has 20 Transports of that Router, and then other one. Once all of them are so, the least busy one is used. Transports never move to other thread.
- When something needs a Producer or DataProducer of other thread, both threads create a link: an internal pipe Consumer in the thread of the Producer, and a copy of the Producer in the other one, which is shared by all its Consumers there. So media is copied once per thread, and an additional time per Consumer as always. Links are closed when nobody uses them, and they are not shown in dumps.
- A Router can only get Producers of itself, as with a single thread.
- WebRtcServers need a port per thread, since the kernel does not know which thread has each Transport. For each listen info with `port` and without `portRange`, thread N (from 0) listens on `port` + N. A `portRange` must have at least a free port per thread. So the `port` of two WebRtcServers in the same IP must differ in at least N, otherwise the second one fails. All those ports must be reachable by the clients.
- Replies and notifications of different threads may come in other order than with a single one. For example, the reply to `dataProducer.pause()` may come before its DataConsumers of other threads notify it.
- If a thread is so busy that 16 MB of media wait for it, more media is dropped. The same applies to messages of DataProducers, which have their own limit, and then its DataConsumers in that thread notify `sctpsendbufferfull`, once for all the lost ones.
- `worker.getResourceUsage()` returns the usage of all of them together.
- If a thread fails, the whole Worker does.

See `src/threads.rs`, `src/worker/dispatch.rs` and `src/rtc/router/links.rs`.

## Limitations

- **DTLS certificates must be ECDSA (P-256 or P-384)**, both the ones given in `dtlsCertificateFile` and the ones of the remote endpoints. The Worker does not start if a RSA one is given. This comes from the [dimpl](https://crates.io/crates/dimpl) crate, as well as the following ones:
  - In DTLS 1.2 just the ECDHE-ECDSA cipher suites with AES-GCM or ChaCha20-Poly1305 are available, and the Extended Master Secret extension is mandatory. Current browsers fulfil all this.
  - In DTLS 1.3 just the cipher suites with AES-GCM are available. Current browsers fulfil this too.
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

To run the tests with several threads, being each Transport in a different one than the previous one, set `MEDIASOUP_TEST_THREADS`. It also works with the tests of the Node and Rust libraries, although a few of them fail: the ones that check the sockets of a WebRtcServer, since there is one per thread, and one that expects notifications before the reply:

```bash
MEDIASOUP_TEST_THREADS=3 cargo test -p mediasoup-worker
```

Parsers and the whole path of the packets through a Router are fuzzed with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), which needs a nightly toolchain. The targets are in `fuzz/fuzz_targets`:

```bash
cd worker-rs/fuzz
cargo +nightly fuzz run router
```

All of them are also fuzzed every night by `.github/workflows/mediasoup-fuzz.yaml`. If it finds a crash, the input is in the artifacts of the run.

There are benchmarks of the forwarding of RTP packets, which go through real sockets, with and without pacing them, of their encryption, and of the DTLS 1.3 handshake with and without the post-quantum key exchange. Run them with the same optimizations that `npm run worker:build` uses:

```bash
CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
  cargo test --release -p mediasoup-worker --lib -- --ignored --nocapture --test-threads=1 bench_
```

The one that paces packets runs in real time, so its results vary about 10% from run to run. To compare two versions, alternate several runs of each.
