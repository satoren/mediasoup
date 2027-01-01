# mediasoup-worker (Rust)

Pure Rust implementation of the mediasoup worker. No C or C++ code is compiled: it depends on neither libuv, OpenSSL nor libsrtp.

It implements everything that the original C++ worker does, except what is listed in [Limitations](#limitations). It is the one that the Node and Rust libraries use.

## Design

- It speaks the same FlatBuffers protocol (`worker/fbs`) as the C++ worker, so the Node and Rust libraries need no changes.
- As a binary (`mediasoup-worker`) it uses the file descriptors 3 and 4 and the same exit codes. The Node library runs it.
- As a library it exports the same items as the original `mediasoup-sys` crate. The Rust library uses it.

- Each thread of a Worker has its own `mio` event loop. There is just one unless `--numThreads` is given, see [Threads](#threads). Entities are owned by their parent and found by id, there are no back pointers.
- Protocols (ICE, DTLS, SRTP, SCTP, RTP streams, BWE...) do not perform any I/O nor read the clock. See [PORTING.md](PORTING.md) for the architecture, and [CPP_BUGS.md](CPP_BUGS.md) for the bugs found in the C++ worker.
- Packets are copied once per Consumer rather than being modified and restored, so entities do not share mutable state.

## Threads

With `--numThreads=N` (`numThreads` in Node, `num_threads` in Rust) the Transports of a Router are distributed among N threads, for Routers that need more than a CPU core. The owner of the Worker does not need to do anything else.

- Routers and WebRtcServers are in all threads. Each Transport, along with its Producers and Consumers, is in just one. The main thread is the one that talks with the owner of the Worker and gives each request to the thread that must handle it. RtpObservers are also in the main thread.
- A Router uses a single thread until it is busy (50%) or it has 20 Transports of that Router, and then other one. Once all of them are so, the least busy one is used. Transports never move to other thread.
- When something needs a Producer or DataProducer of other thread, both threads create a link: an internal pipe Consumer in the thread of the Producer, and a copy of the Producer in the other one, which is shared by all its Consumers there. So media is copied once per thread, and an additional time per Consumer as always. Links are closed when nobody uses them, and they are not shown in dumps.
- A Router can only get Producers of itself, as with a single thread.
- WebRtcServers need a port per thread, since the kernel does not know which thread has each Transport. For each listen info with `port` and without `portRange`, thread N (from 0) listens on `port` + N. A `portRange` must have at least a free port per thread. So the `port` of two WebRtcServers in the same IP must differ in at least N, otherwise the second one fails. All those ports must be reachable by the clients.
- Replies and notifications of different threads may come in other order than with a single one. For example, the reply to `dataProducer.pause()` may come before its DataConsumers of other threads notify it.
- If a thread is so busy that 16 MB of media wait for it, more media is dropped. The same applies to messages of DataProducers, which have their own limit, and then its DataConsumers in that thread notify `sctpsendbufferfull`, once for all the lost ones.
- If a thread fails, the whole Worker does.

See `src/threads.rs`, `src/worker/dispatch.rs` and `src/rtc/router/links.rs`.

## Limitations

- **Only Unix platforms are supported.**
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

UDP GSO is experimental and disabled unless the `MEDIASOUP_EXPERIMENTAL_UDP_GSO` environment variable of the Worker is `1`. It just works in Linux. Datagrams with the same destination and length sent while handling a socket event or the timers are given together to the kernel. To test it and to compare the CPU usage with and without it:

```bash
MEDIASOUP_EXPERIMENTAL_UDP_GSO=1 cargo test -p mediasoup-worker
PRODUCERS=4 CONSUMERS=50 cargo test --release -p mediasoup-worker --lib udp_gso_benchmark -- --ignored --nocapture
```

To run the tests with several threads, being each Transport in a different one than the previous one, set `MEDIASOUP_TEST_THREADS`. It also works with the tests of the Node and Rust libraries, although a few of them fail: the ones that check the sockets of a WebRtcServer, since there is one per thread, and one that expects notifications before the reply. To compare the CPU usage, the lost packets and the latency with 1 to `THREADS` threads:

```bash
MEDIASOUP_TEST_THREADS=3 cargo test -p mediasoup-worker
PRODUCERS=14 CONSUMERS=50 THREADS=4 cargo test --release -p mediasoup-worker --lib threads_benchmark -- --ignored --nocapture
```

Parsers and the whole path of the packets through a Router are fuzzed with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), which needs a nightly toolchain. The targets are in `fuzz/fuzz_targets`:

```bash
cd worker-rs/fuzz
cargo +nightly fuzz run router
```
