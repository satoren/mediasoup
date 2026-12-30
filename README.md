# mediasoup (independent fork)

This is an independently maintained fork of [mediasoup](https://github.com/versatica/mediasoup), a WebRTC SFU for Node.js and Rust. Its main difference is that the media worker is written in Rust.

**It is not affiliated with nor endorsed by the authors of mediasoup.** Do not report problems of this fork to them.

[![][badge-worker-rs]][workflow-worker-rs]
[![][badge-node]][workflow-node]
[![][badge-rust]][workflow-rust]
[![][badge-worker]][workflow-worker]

## Differences with the original

- The worker is a port to pure Rust ([`worker-rs`](https://github.com/satoren/mediasoup/tree/main/worker-rs)), used by default in Linux and macOS. No C or C++ code is compiled for it.
- The original C++ worker ([`worker`](https://github.com/satoren/mediasoup/tree/main/worker)) is still here. It is the one used in Windows, and [can be chosen](https://github.com/satoren/mediasoup/blob/main/worker-rs/README.md#using-the-c-worker-instead) in other systems.
- DTLS certificates must be ECDSA ones with the Rust worker. See its other [limitations](https://github.com/satoren/mediasoup/blob/main/worker-rs/README.md#limitations).
- Some [bugs of the C++ worker](https://github.com/satoren/mediasoup/blob/main/worker-rs/CPP_BUGS.md) are fixed in the Rust one.

The API of both libraries is the same as in the original, starting from version 3.40.0 of the Node one and 1.0.0 of the Rust one.

## Installation

This fork is not published in NPM nor in crates.io: the `mediasoup` packages in there are the original ones.

[Rust](https://rustup.rs) is required to build the worker.

### Node.js

Create the package from a clone of this repository and install it in your application. This step also needs Python and a C++ compiler, since `flatc` is built to generate the TypeScript code.

```bash
git clone https://github.com/satoren/mediasoup.git
cd mediasoup
MEDIASOUP_LOCAL_DEV=true npm ci
npm pack

cd /path/to/your/app
npm install /path/to/mediasoup/mediasoup-3.40.0.tgz
```

### Rust

```toml
[dependencies]
mediasoup = { git = "https://github.com/satoren/mediasoup" }
```

## Documentation

The [documentation of the original project](https://mediasoup.org/documentation) also applies to this fork, other than the requirements to install it.

For developers:

- [Contributing](https://github.com/satoren/mediasoup/blob/main/CONTRIBUTING.md)
- [Internal documentation](https://github.com/satoren/mediasoup/tree/main/doc)
- [Rust worker](https://github.com/satoren/mediasoup/blob/main/worker-rs/README.md)

## Features

- ECMAScript 6/Idiomatic Rust low level API.
- Multi-stream: multiple audio/video streams over a single ICE + DTLS transport.
- IPv6 ready.
- ICE / DTLS / RTP / RTCP over UDP and TCP.
- Simulcast and SVC support.
- Congestion control.
- Sender and receiver bandwidth estimation with spatial/temporal layers distribution algorithm.
- Data message exchange (via WebRTC DataChannels, SCTP over plain UDP, and direct termination in Node.js/Rust).

It just handles the media layer. It is signaling agnostic and works with the client side libraries of the original project, such as [mediasoup-client](https://github.com/versatica/mediasoup-client).

![][mediasoup-architecture]

## Credits

mediasoup is the work of its authors and contributors:

- Iñaki Baz Castillo [[website](https://inakibaz.me)|[github](https://github.com/ibc/)]
- José Luis Millán [[github](https://github.com/jmillan/)]
- Nazar Mokynskyi [[github](https://github.com/nazar-pc/)]

If it is useful to you, consider [sponsoring the original project](https://mediasoup.org/sponsor).

## License

[ISC](https://github.com/satoren/mediasoup/blob/main/LICENSE)

The SCTP implementations derive from the dcSCTP library of WebRTC, under its [own license](https://github.com/satoren/mediasoup/blob/main/worker-rs/src/rtc/sctp/LICENSE).

[badge-worker-rs]: https://github.com/satoren/mediasoup/actions/workflows/mediasoup-worker-rs.yaml/badge.svg?branch=main
[workflow-worker-rs]: https://github.com/satoren/mediasoup/actions/workflows/mediasoup-worker-rs.yaml?query=branch%3Amain
[badge-node]: https://github.com/satoren/mediasoup/actions/workflows/mediasoup-node.yaml/badge.svg?branch=main
[workflow-node]: https://github.com/satoren/mediasoup/actions/workflows/mediasoup-node.yaml?query=branch%3Amain
[badge-rust]: https://github.com/satoren/mediasoup/actions/workflows/mediasoup-rust.yaml/badge.svg?branch=main
[workflow-rust]: https://github.com/satoren/mediasoup/actions/workflows/mediasoup-rust.yaml?query=branch%3Amain
[badge-worker]: https://github.com/satoren/mediasoup/actions/workflows/mediasoup-worker.yaml/badge.svg?branch=main
[workflow-worker]: https://github.com/satoren/mediasoup/actions/workflows/mediasoup-worker.yaml?query=branch%3Amain
[mediasoup-architecture]: https://raw.githubusercontent.com/satoren/mediasoup/main/art/mediasoup-v3-architecture-02.png
