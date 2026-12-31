# Building

This document is intended for mediasoup developers.

## NPM scripts

The `package.json` file in the main folder includes the following scripts:

### `npm run typescript:build`

Compiles mediasoup TypeScript code (`node/src` folder) JavaScript and places it into the `node/lib` directory.

### `npm run typescript:watch`

Compiles mediasoup TypeScript code (`node/src` folder) JavaScript, places it into the `node/lib` directory an watches for changes in the TypeScript files.

### `npm run worker:build`

Builds the `mediasoup-worker.node` native addon and places it at `worker/out/Release` (or at `worker/out/Debug` if the "MEDIASOUP_BUILDTYPE" environment variable is set to "Debug").

It builds the `worker-node` crate, which runs the Rust worker in the `worker-rs` folder in threads of the Node process, so it requires [Rust](https://rustup.rs). Windows is not supported.

### `npm run worker:prebuild-name`

Prints the name of the corresponding `mediasoup-worker` prebuild tar file.

### `npm run worker:prebuild`

Creates a prebuilt of the `mediasoup-worker.node` native addon in the `worker/prebuild` folder.

### `npm run lint`

Runs `lint:node` task.

### `npm run lint:node`

Validates mediasoup TypeScript files using [ESLint](https://eslint.org), [Prettier](https://prettier.io) and [Knip](https://knip.dev/).

### `npm run format`

Runs `format:node` task.

### `npm run format:node`

Format TypeScript and JavaScript code using [Prettier](https://prettier.io).

### `npm run flatc`

Runs `flatc:node` task.

### `npm run flatc:node`

Compiles [FlatBuffers](https://github.com/google/flatbuffers) `.fbs` files in `worker/fbs` to TypeScript code.

### `npm run test`

Runs `test:node` task.

### `npm run test:node`

Runs [Jest](https://jestjs.io) test units located at `node/test` folder.

Jest command arguments can be given using `--` as follows:

```bash
npm run test:node -- --testPathPatterns "node/src/test/test-Worker.ts" --testNamePattern "createWorker"
```

### `npm run test:browser`

Runs calls between Chromium and mediasoup (`e2e` folder). It requires the worker and `npm run typescript:build`, as well as the browser:

```bash
cd e2e
npm ci
npx playwright install --with-deps chromium
```

### `npm run coverage`

Runs `coverage:node` task.

### `npm run coverage:node`

Same as `test:node` task but it also opens a browser window with TypeScript coverage results.

### `npm run release:check`

Runs linters and tests in Node and Rust worker code.

### `npm run release x.y.z`

Prepares and triggers the release of a new version "x.y.z" of the `mediasoup` NPM package. The actual GitHub release and NPM publish are done by GitHub Actions (`mediasoup-npm-publish.yaml`) once the pushed tag arrives. It:

- Verifies that the first section of `CHANGELOG.md` is `### NEXT` and that it is not empty.
- Performs checks (lint + test + build + publish dry-run).
- Bumps the version to "x.y.z" in `package.json` and `package-lock.json` with `npm version x.y.z --no-git-tag-version`, and sets the top `### NEXT` heading of `CHANGELOG.md` to `### x.y.z`.
- Commits the bump (with a "release x.y.z [no-ci]" message), creates the "x.y.z" tag, and pushes the branch and the tag.

Requirements for it to work:

- Must be called with a SEMVER version as single argument.
- Must be in the main branch.
- Work tree must be clean.
- Changes for the new version must be under the `### NEXT` heading in `CHANGELOG.md`.

### `npm run release:rust:check`

Runs linters and tests in Rust code (`cargo fmt`, `cargo clippy`, `cargo test` and `cargo doc`). Finally, when the `mediasoup` crate version in `rust/Cargo.toml` is not yet published on crates.io (i.e. it has been bumped and is about to be released), it also runs the publish dry-run (`cargo publish --dry-run` for the three crates as a group).

The publish dry-run is skipped when the `mediasoup` crate version is already published, because Cargo would then resolve the dependencies among the three crates against the already-published copies on crates.io and any schema/API change made since the last release would fail verification spuriously even though nothing is being published.

### `npm run release:rust <crate> x.y.z`

Prepares and triggers the release of a new version "x.y.z" of a mediasoup Rust crate (`mediasoup`, `mediasoup-worker` or `mediasoup-types`). The actual GitHub release (if any) and crates.io publish are done by GitHub Actions (`mediasoup-crate-publish.yaml`) once the pushed commit/tag arrives. It:

- For `mediasoup` / `mediasoup-types`: verifies that the first section of the crate's CHANGELOG (`rust/CHANGELOG.md` or `rust/types/CHANGELOG.md`) is `### NEXT` and that it is not empty.
- Performs checks (lint + test + build + publish dry-run).
- Bumps the crate version to "x.y.z" in its `Cargo.toml` (`rust/Cargo.toml`, `worker-rs/Cargo.toml` or `rust/types/Cargo.toml`) and reflects it in the (workspace root) `Cargo.lock`. When releasing `mediasoup-worker` / `mediasoup-types`, it also bumps the matching `version` requirement of that dependency in the `mediasoup` crate's `rust/Cargo.toml` (committed together with the release), so the `mediasoup` crate keeps depending on the just-released version.
- For `mediasoup` / `mediasoup-types`: sets the top `### NEXT` heading of the crate's CHANGELOG to `### x.y.z`.

Then, depending on the crate:

- For `mediasoup`: it commits the bump (with a `release rust-x.y.z [no-ci]` message), creates the `rust-x.y.z` tag and pushes the branch and the tag. The tag triggers `mediasoup-crate-publish.yaml`, which creates the GitHub release from `rust/CHANGELOG.md` and publishes the crate.
- For `mediasoup-worker` / `mediasoup-types`: it commits the bump with a `<crate> x.y.z [crate-publish] [no-ci]` message and pushes the branch (no tag). The `[crate-publish]` marker is what `mediasoup-crate-publish.yaml` detects on the branch push to publish that crate (without a GitHub release).

Since `mediasoup` depends on `mediasoup-worker` and `mediasoup-types`, when several crates need a new version publish the dependencies first (`mediasoup-types` / `mediasoup-worker`) and `mediasoup` last, so each crate's dependencies are already on crates.io. The releases can be run back to back without waiting for the dependencies' GitHub Actions runs to complete: `mediasoup-crate-publish.yaml` runs are serialized through a single concurrency queue, so the `mediasoup` one stays queued until the sibling crates are published (see [Rust-crates.md](Rust-crates.md)). Requirements for it to work:

- Must be called with a crate name and a SEMVER version as the two arguments.
- Must be in the main branch.
- Work tree must be clean.
- `Cargo.lock` must be in sync (run `cargo build` and commit it if needed), otherwise the release aborts before doing anything irreversible.
- When releasing the `mediasoup` / `mediasoup-types` crate, the changes for the new version must be under the `### NEXT` heading in `rust/CHANGELOG.md` / `rust/types/CHANGELOG.md`.

## Rust

Other than normal `cargo` commands, see `npm run release:rust:check` and `npm run release:rust` above.

## Python Invoke and `tasks.py` file

The `flatc` command, which generates the TypeScript code from the schemas in `worker/fbs`, is built with [Meson](https://mesonbuild.com) by means of Python [Invoke](https://www.pyinvoke.org). `npm run flatc:node` installs them in a local custom path, so there is no need to do it by hand. It requires Python and a C++ compiler.

Tasks are defined in `worker/tasks.py`. For development purposes, developers or contributors can install `Invoke` using `pip3 install invoke` and run tasks below within the `worker` folder.

The "MESON_ARGS" environment variable gives extra arguments to `meson setup`.

### `invoke` (default task)

Alias of `invoke flatc` task below.

### `invoke meson-ninja`

Installs `meson` and `ninja` into a local custom path.

### `invoke setup`

Configures the Meson build directory.

### `invoke flatc`

Builds `flatc` in `worker/out/MEDIASOUP_BUILDTYPE/build`.

### `invoke clean-build`

Cleans the Meson build directory.

### `invoke clean-pip`

Cleans `meson` and `ninja` installed in local prefix with pip.

### `invoke clean-subprojects`

Cleans subprojects downloaded with Meson.

### `invoke clean-all`

Cleans the `worker/out` folder (which includes the `mediasoup-worker.node` native addon) and all subprojects downloaded with Meson.

### `invoke check-wrap-status`

Checks the status of the Meson subprojects. It also prints whether there are updates available.

### `invoke update-wrap-file [subproject]`

Updates the wrap file of a Meson subproject (those in `worker/subprojects` folder).
