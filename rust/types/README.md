# mediasoup-types v3

Type definitions and shared data structures for the `mediasoup` crate of [this fork](https://github.com/satoren/mediasoup).

## Overview

`mediasoup-types` provides core types, enums, and data structures used throughout the mediasoup Rust crates. This crate is intended for use by both the main mediasoup implementation and any libraries, tools, or applications that interact with mediasoup in Rust.

## Usage

Add `mediasoup-types` to your `Cargo.toml`:

```toml
[dependencies]
mediasoup-types = { git = "https://github.com/satoren/mediasoup" }
```

Import and use the types in your Rust code:

```rust
use mediasoup_types::{RtpCodecParameters, RtpCapabilities, MediaKind};
```

## Documentation

- [Repository](https://github.com/satoren/mediasoup)

## License

[ISC](https://github.com/satoren/mediasoup/blob/main/LICENSE)
