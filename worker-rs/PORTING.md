# Porting guide

How the original C++ worker is ported to this crate. It is no longer in this repository, see its [last version](https://github.com/satoren/mediasoup/tree/f83543703c301a52c3a76d94f11b8b415a79055e/worker).

## Architecture

- **Protocol modules are sans-IO.** STUN/ICE, DTLS, SRTP, SCTP, RTCP, RTP streams and BWE neither read clocks, own timers, touch sockets nor use the channel.
  - The current time is an argument: `now_us: i64`, microseconds of a monotonic clock.
  - Instead of owning a `TimerHandle` they expose `next_timeout(&self) -> Option<i64>` (absolute `now_us`) and `handle_timeout(&mut self, now_us: i64)`. `handle_timeout()` may be called too early or late, and must only do what is due.
  - Instead of calling a `Listener` they return a value or, if several things may happen, they queue events drained by means of `poll_event(&mut self) -> Option<XxxEvent>`.
- **No back pointers**, `Rc<RefCell<..>>` nor callbacks between entities. Parents own their children, and pass what they need as arguments.
- What depends on the operating system is in `src/sys`, with the same API in all of them.
- Nobody has to remember to drain those events nor to update the timers: the Router keeps its Transports, Producers and Consumers in a `Tracked` collection, which marks the ones that are borrowed mutably, and flushes them before it finishes with whatever it was told. Flush one of them explicitly only if it must happen before something else, and use `get_mut_unmarked()` only in the code that flushes or if it is proven that there is nothing to flush.
- The Worker owns the event loop, the sockets and the timers, and moves data between Transports.

## Code

- One Rust module per C++ class or group of small classes, with the same names in Rust style: `RTC/RTCP/packet/NackPacket.cpp` → `src/rtc/rtcp/nack.rs`. Parents are `foo.rs` rather than `foo/mod.rs`.
- Keep the behaviour, constants and corner cases of C++, not its shape: use enums instead of class hierarchies, slices instead of pointers and `Option` instead of sentinels.
- Durations and instants are `i64` in microseconds with `_us` suffix, unless they come in other unit through the channel or the network.
- Anything received from the network can be malicious: no panics, no unbounded memory, no arithmetic overflows. Validate lengths before indexing.
- No `unsafe`, which the `unsafe_code` lint enforces, and no dependencies on C code. The only exceptions are the calls to the operating system in `src/sys` for which there is no safe API. Crypto comes from RustCrypto crates.
- Use what is in `src/utils`: `SeqNumber` to compare numbers that wrap, `Unwrapper`, `BitReader`, `bytes`, `time` and `crypto`.
- Parsing functions return `Option` and log with `ms_warn_tag!(Rtcp, "Parse", "...")`. Modules that log define `const MS_CLASS: &str = "RTC::RTCP::NackPacket"` as in C++.
- Comments explain the why, and only when it is not obvious. Doc comments are short.
- Unit tests go at the end of each module. Port what the C++ tests (`test/src`) check, in a compact way: share helpers and use tables.

## Checks

```bash
cargo fmt -p mediasoup-worker -- --check
cargo clippy -p mediasoup-worker --all-targets -- -D warnings
cargo test -p mediasoup-worker
```
