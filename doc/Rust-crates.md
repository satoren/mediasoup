# Rust crates

There are 2 crates: `mediasoup` and `mediasoup-worker`:

- `mediasoup-worker` crate is the worker (`worker-rs` folder). It also defines the types that it shares with the `mediasoup` crate, which re-exports them.
- `mediasoup` crate uses `mediasoup-worker` and it exposes nice user API in idiomatic Rust.
- `mediasoup-worker` is the only one that needs updating if changes are purely inside the worker or inside the `mediasoup-worker` crate. You can bump them all, but it is not required.
- If `mediasoup-worker`'s API changes in a breaking way, then its minor version needs to be changed, otherwise patch version needs to be changed.

**Important:** Adding new APIs that `mediasoup` crate has to understand to continue working normally is a breaking change because it'll start crashing/printing errors if unexpected things happen.

## Publishing crates

Crates are published to crates.io by GitHub Actions (`mediasoup-crate-publish.yaml`). In the main branch:

1. Set the version in the `[package]` section of the `Cargo.toml` of the crate (`worker-rs/Cargo.toml` or `rust/Cargo.toml`).
2. For `mediasoup-worker`, set the same version in the dependency on it of `rust/Cargo.toml` and `worker-node/Cargo.toml`. For `mediasoup`, add a `### X.Y.Z` heading below `### NEXT` in `rust/CHANGELOG.md`, so that the unreleased changes belong to it. They are the notes of the GitHub release.
3. Run `cargo metadata --format-version 1 > /dev/null` to update `Cargo.lock`. Otherwise the publication fails.
4. Commit and push it:
   - For `mediasoup-worker`, the message must be `mediasoup-worker X.Y.Z [crate-publish] [no-ci]`, which is what triggers the publication. There is no tag nor GitHub release. It must be the last commit of the push.
   - For `mediasoup`, the message is `release rust-X.Y.Z [no-ci]`. Create the tag `rust-X.Y.Z` too, and push the branch and the tag. The tag triggers the publication.

Since `mediasoup` depends on `mediasoup-worker`, when both crates need a new version **publish `mediasoup-worker` first**, in its own push. There is no need to wait for it to finish, since the runs of the workflow are serialized.
