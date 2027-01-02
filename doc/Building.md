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

It builds the `worker-node` crate, which runs the Rust worker in the `worker-rs` folder in threads of the Node process, so it requires [Rust](https://rustup.rs) (along with the Visual Studio C++ build tools in Windows).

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

## Releasing the NPM package

Releases are published by GitHub Actions (`mediasoup-npm-publish.yaml`) once a tag with the version arrives. In the main branch:

1. Set the version: `npm version x.y.z --no-git-tag-version`.
2. Add a `### x.y.z` heading below `### NEXT` in `CHANGELOG.md`, so that the unreleased changes belong to it. They are the notes of the GitHub release.
3. Commit it with "[no-ci]" in the message, which skips the CI of a commit that just bumps versions: `release x.y.z [no-ci]`.
4. Create the tag `x.y.z`, and push the branch and the tag.

The prebuilt workers are built and uploaded later by `mediasoup-worker-prebuild.yaml`.

## Rust

Use normal `cargo` commands. CI does not check the documentation, so do it before releasing a crate:

```bash
RUSTDOCFLAGS="-D rustdoc::broken-intra-doc-links -D rustdoc::private_intra_doc_links" cargo doc --locked -p mediasoup-worker -p mediasoup --no-deps --lib
```

See [Rust-crates.md](Rust-crates.md) to publish the crates.
