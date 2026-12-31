# Rust crates

There are 2 crates: `mediasoup` and `mediasoup-worker`:

- `mediasoup-worker` crate is the worker (`worker-rs` folder). It also defines the types that it shares with the `mediasoup` crate, which re-exports them.
- `mediasoup` crate uses `mediasoup-worker` and it exposes nice user API in idiomatic Rust.
- `mediasoup-worker` is the only one that needs updating if changes are purely inside the worker or inside the `mediasoup-worker` crate. You can bump them all, but it is not required.
- If `mediasoup-worker`'s API changes in a breaking way, then its minor version needs to be changed, otherwise patch version needs to be changed.

**Important:** Adding new APIs that `mediasoup` crate has to understand to continue working normally is a breaking change because it'll start crashing/printing errors if unexpected things happen.

## Publishing crates

Each crate is published through an automated flow (mirroring how the NPM package is released): `npm run release:rust <crate> X.Y.Z` bumps the version, commits and pushes, and the `mediasoup-crate-publish.yaml` workflow then publishes the crate to crates.io via OIDC trusted publishing.

Because `mediasoup` depends on `mediasoup-worker`, when both crates need a new version, **publish `mediasoup-worker` first** and `mediasoup` last, so its dependency is already on crates.io when it is published. You don't need to wait for the `mediasoup-worker` workflow run to finish before releasing `mediasoup`. The publish workflow runs are serialized, so its own run stays queued until it is done. Each release updates only the released crate's own resolved version in `Cargo.lock` (within that crate's release commit), so releasing `mediasoup-worker` is what refreshes its `Cargo.lock` entry, and the later `mediasoup` release only touches `mediasoup`'s own entry.

You do **not** bump the crate's `[package].version`, set the version heading in `rust/CHANGELOG.md`, nor edit the `mediasoup-worker` `version` requirement in `rust/Cargo.toml` yourself; `npm run release:rust` does all that. For each crate to publish:

1. Have the crate's code changes merged on the main branch. When publishing the `mediasoup` crate, the changes for the new version must be under the `### NEXT` heading of `rust/CHANGELOG.md`.
2. You do **not** edit the `version` of `[dependencies.mediasoup-worker]` in `rust/Cargo.toml` yourself: that requirement is what the _published_ `mediasoup` crate depends on (its `path` is only used for local builds and is dropped when published). Releasing `mediasoup-worker` automatically bumps that requirement to the just-released version and commits it together with the release, so the `mediasoup` crate always depends on the latest version of `mediasoup-worker` (and the workspace stays buildable after a breaking minor/major bump, where the requirement must keep accepting its actual version).
3. Make sure `Cargo.lock` is already in sync with the merged code, committing it if an earlier change to third-party dependencies left it stale (run `cargo build`). This is only about pre-existing code changes, **not** the version bump: `npm run release:rust` regenerates `Cargo.lock` for the bumped version itself and commits it within the crate's own release commit. A stale `Cargo.lock` is harmless for crate consumers (they ignore the packaged lock) but leaves the repo out of sync and breaks the `--locked` GitHub Actions workflows, and the release aborts on it.
4. On the main branch, with a clean work tree, run:

```sh
npm run release:rust mediasoup-worker X.Y.Z

# and finally release a new version of the main mediasoup crate (no need to wait
# for the GitHub Actions run above to complete):
npm run release:rust mediasoup X.Y.Z
```

This runs the checks, bumps the crate version in its `Cargo.toml` (and, for `mediasoup-worker`, the matching `version` requirement in `rust/Cargo.toml` and `worker-node/Cargo.toml`) and in `Cargo.lock`, and then:

- For `mediasoup`: sets the top `### NEXT` heading of `rust/CHANGELOG.md` to `### X.Y.Z`, commits (`release rust-X.Y.Z [no-ci]`), creates the `rust-X.Y.Z` tag and pushes the branch and the tag. The tag triggers `mediasoup-crate-publish.yaml`, which creates the GitHub release from `rust/CHANGELOG.md` and publishes the crate.
- For `mediasoup-worker`: commits (`<crate> X.Y.Z [crate-publish] [no-ci]`) and pushes the branch (no tag, no GitHub release). The `[crate-publish]` marker is what `mediasoup-crate-publish.yaml` detects on the branch push to publish that crate.

See `npm run release:rust` in [Building.md](Building.md) for more details.
