# AGENTS.md

## How to work

- Never fix anything the quick way. Before changing code, silencing a warning (`NOLINT`, a cast, a config option) or proposing a change, investigate in depth why the problem happens, reason about it, and verify the conclusion against the code. Only then propose or apply the fix.
- A suppression is the last resort, used only once the cause is understood and it is proven that no real fix exists. If similar code does not trigger the same warning or problem, find the difference before doing anything: it is usually the real cause.
- Never propose something that has not been verified (types, callers, whether it can actually be implemented). A plausible guess presented as a conclusion is worse than saying it has not been checked yet.

## About this repository

- It is an independent fork of `versatica/mediasoup`, whose main branch is `main`. Never open issues nor pull requests in the original repository.
- The worker is a port to Rust (`worker-rs/`) of the original C++ one, which has been removed from this repository. It supports Linux, macOS and Windows. The `worker/` folder just has the FlatBuffers schemas (`worker/fbs/`) and what is needed to build `flatc`, which generates the TypeScript code from them.

## Worker (Rust)

Read [`worker-rs/PORTING.md`](worker-rs/PORTING.md) before touching any file under `worker-rs/`.

## Node and Rust (common)

- The Node tests (`node/src/test/`) and the Rust tests (`rust/tests/`) are equivalent: Every test added or changed in one of them gets its counterpart in the other, with the same scenario and the same checks, unless the feature does not exist in that language.
