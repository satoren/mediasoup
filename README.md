# misosoup

misosoup is an independently maintained fork of [mediasoup](https://github.com/versatica/mediasoup), a WebRTC SFU for Node.js and Rust. Its main difference is that the media worker is written in Rust.

**It is not affiliated with nor endorsed by the authors of mediasoup.** Do not report problems of this fork to them.

[![][badge-ci]][workflow-ci]

## Differences with the original

- The worker is a port to pure Rust ([`worker-rs`](https://github.com/satoren/mediasoup/tree/main/worker-rs)). No C or C++ code is compiled for it.
- The original C++ worker has been removed.
- [Clients that do not use mediasoup-client](#without-mediasoup-client) can choose their own payload types, header extension ids and MIDs.
- DTLS certificates must be ECDSA ones. See the other [limitations](https://github.com/satoren/mediasoup/blob/main/worker-rs/README.md#limitations).
- Some [bugs of the C++ worker](https://github.com/satoren/mediasoup/blob/main/worker-rs/CPP_BUGS.md) are fixed in the Rust one.

The API of both libraries is the same as in the original, starting from version 3.40.0 of the Node one and 1.0.0 of the Rust one.

To migrate from mediasoup, rename these things in your application:

- The package and the crate: `mediasoup` is `misosoup`.
- The environment variables: `MEDIASOUP_*` are `MISOSOUP_*`.
- The logs: `DEBUG=mediasoup*` is `DEBUG=misosoup*`.

What is part of the API or sent to the endpoints keeps its name, such as `enableMediasoupPacketIdHeaderExtension` and the `urn:mediasoup:params:rtp-hdrext:packet-id` header extension.

## Installation

It is not published in NPM nor in crates.io yet.

[Rust](https://rustup.rs) is required to build the worker.

### Node.js

Create the package from a clone of this repository and install it in your application.

```bash
git clone https://github.com/satoren/mediasoup.git
cd mediasoup
MISOSOUP_LOCAL_DEV=true npm ci
npm pack

cd /path/to/your/app
npm install /path/to/mediasoup/misosoup-3.40.0.tgz
```

### Rust

```toml
[dependencies]
misosoup = { git = "https://github.com/satoren/mediasoup" }
```

## Documentation

The [documentation of the original project](https://mediasoup.org/documentation) also applies to this fork, other than the requirements to install it.

For developers:

- [Contributing](https://github.com/satoren/mediasoup/blob/main/CONTRIBUTING.md)
- [Internal documentation](https://github.com/satoren/mediasoup/tree/main/doc)
- [Rust worker](https://github.com/satoren/mediasoup/blob/main/worker-rs/README.md)

### Without mediasoup-client

mediasoup-client is not required: A plain `RTCPeerConnection`, or any other WebRTC endpoint, can send and receive everything in a single connection. See [`e2e/raw-client.mjs`](https://github.com/satoren/mediasoup/blob/main/e2e/raw-client.mjs), which offers from the browser and builds the answer. These are the things that must be taken into account:

- `transport.produce()`: Give the values in the offer, but just the codecs and the header extensions in `router.rtpCapabilities`. The answer must not have the other ones.
- `transport.consume()`: Give the codecs and the header extensions in the offer as `rtpCapabilities`, and the MID of the section as `mid`. The answer must have the ones in `consumer.rtpParameters`, whose payload types and ids are the ones in the offer.
- In the answer, the `a=ssrc` lines of a Consumer must have the SSRC of the media before the one of RTX.
- misosoup is ICE Lite, so the answer must have `a=ice-lite`.
- `transport.produceData()`: The data channel can be created as usual. Give its `id`, which is known once it is open, as `streamId`.
- `transport.consumeData()`: misosoup does not open data channels in-band, so create them in the client with `negotiated: true` and the `streamId` in `dataConsumer.sctpStreamParameters` as `id`.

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

[badge-ci]: https://github.com/satoren/mediasoup/actions/workflows/misosoup-ci.yaml/badge.svg?branch=main
[workflow-ci]: https://github.com/satoren/mediasoup/actions/workflows/misosoup-ci.yaml?query=branch%3Amain
[mediasoup-architecture]: https://raw.githubusercontent.com/satoren/mediasoup/main/art/mediasoup-v3-architecture-02.png
