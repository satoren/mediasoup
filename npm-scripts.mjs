import * as process from 'node:process';
import * as os from 'node:os';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { execFileSync, execSync } from 'node:child_process';
import * as tar from 'tar';
import pkg from './package.json' with { type: 'json' };

const IS_WINDOWS = os.platform() === 'win32';
const WORKER_RELEASE_DIR = 'worker/out/Release';
// It's a native addon rather than an executable.
const WORKER_RELEASE_BIN = 'mediasoup-worker.node';
const WORKER_RELEASE_BIN_PATH = `${WORKER_RELEASE_DIR}/${WORKER_RELEASE_BIN}`;
// Name that Cargo gives to it.
const WORKER_CARGO_LIB = getWorkerCargoLib();
const WORKER_PREBUILD_DIR = 'worker/prebuild';
// It is not the one of the Cargo workspace since it's removed after the
// installation.
const WORKER_CARGO_TARGET_DIR = 'worker/out/cargo';
// Paths for ESLint to check.
const ESLINT_PATHS = [
	'e2e',
	'eslint.config.mjs',
	'jest.config.mjs',
	'knip.config.mjs',
	'node/src',
	'npm-scripts.mjs',
];
// Paths for Prettier to check/write.
const PRETTIER_PATHS = [
	'.github',
	'CHANGELOG.md',
	'CONTRIBUTING.md',
	'README.md',
	'doc',
	'e2e',
	'eslint.config.mjs',
	'jest.config.mjs',
	'knip.config.mjs',
	'node/src',
	'npm-scripts.mjs',
	'package.json',
	'tsconfig.json',
];

const task = process.argv[2];
const taskArgs = process.argv.slice(3).join(' ');

void run();

async function run() {
	logInfo(taskArgs ? `[args:"${taskArgs}"]` : '');

	switch (task) {
		// As per NPM documentation (https://docs.npmjs.com/cli/v9/using-npm/scripts)
		// `prepare` script:
		//
		// - Runs BEFORE the package is packed, i.e. during `npm publish` and
		//   `npm pack`.
		// - Runs on local `npm install` without any arguments.
		// - NOTE: If a package being installed through git contains a `prepare`
		//   script, its dependencies and devDependencies will be installed, and
		//   the `prepare` script will be run, before the package is packaged and
		//   installed.
		//
		// So here we compile TypeScript to JavaScript.
		case 'prepare': {
			buildTypescript({ force: false });

			break;
		}

		case 'postinstall': {
			// If the user/app provides us with a custom mediasoup-worker binary then
			// don't do anything.
			if (process.env.MEDIASOUP_WORKER_BIN) {
				logInfo('MEDIASOUP_WORKER_BIN environment variable given, skipping');

				break;
			}

			// If MEDIASOUP_LOCAL_DEV is given, or if MEDIASOUP_SKIP_WORKER_PREBUILT_DOWNLOAD
			// env is given, or if mediasoup package is being installed via git+ssh
			// (instead of via npm), and if MEDIASOUP_FORCE_PREBUILT_WORKER_DOWNLOAD
			// env is not set, then skip mediasoup-worker prebuilt download.
			if (
				(process.env.MEDIASOUP_LOCAL_DEV ||
					process.env.MEDIASOUP_SKIP_WORKER_PREBUILT_DOWNLOAD ||
					process.env.npm_package_resolved?.startsWith('git+ssh://')) &&
				!process.env.MEDIASOUP_FORCE_WORKER_PREBUILT_DOWNLOAD
			) {
				logInfo(
					'skipping mediasoup-worker prebuilt download, building it locally'
				);

				buildWorker();

				if (!process.env.MEDIASOUP_LOCAL_DEV) {
					cleanWorkerArtifacts();
				}
			}
			// Attempt to download a prebuilt binary. Fallback to building locally.
			else if (!(await downloadPrebuiltWorker())) {
				logInfo(
					`couldn't fetch any mediasoup-worker prebuilt binary, building it locally`
				);

				buildWorker();

				if (!process.env.MEDIASOUP_LOCAL_DEV) {
					cleanWorkerArtifacts();
				}
			}

			break;
		}

		case 'prepublishOnly': {
			prepublishOnly();

			break;
		}

		case 'typescript:build': {
			buildTypescript({ force: true, args: taskArgs });

			break;
		}

		case 'typescript:watch': {
			watchTypescript({ args: taskArgs });

			break;
		}

		case 'worker:build': {
			buildWorker();

			break;
		}

		case 'worker:prebuild': {
			await prebuildWorker();

			break;
		}

		case 'lint:node': {
			lintNode();

			break;
		}

		case 'format:node': {
			formatNode();

			break;
		}

		case 'test:node': {
			testNode({ args: taskArgs });

			break;
		}

		case 'test:browser': {
			testBrowser();

			break;
		}

		case 'coverage:node': {
			coverageNode({ args: taskArgs });

			break;
		}

		default: {
			logError('unknown task');

			exitWithError();
		}
	}
}

function getWorkerCargoLib() {
	switch (os.platform()) {
		case 'darwin': {
			return 'libmediasoup_worker_node.dylib';
		}

		case 'win32': {
			return 'mediasoup_worker_node.dll';
		}

		default: {
			return 'libmediasoup_worker_node.so';
		}
	}
}

function getWorkerPrebuildTarName() {
	const workerPrebuildTarName = `mediasoup-worker-node-${pkg.version}-${os.platform()}-${os.arch()}.tgz`;

	logInfo(
		`getWorkerPrebuildTarName() [workerPrebuildTarName:${workerPrebuildTarName}]`
	);

	return workerPrebuildTarName;
}

function deleteNodeLib() {
	if (!fs.existsSync('node/lib')) {
		return;
	}

	logInfo('deleteNodeLib()');

	fs.rmSync('node/lib', { recursive: true, force: true });
}

function buildTypescript({ force, args = '' }) {
	// Skip JavaScript code generation if the output already exists, unless forced.
	if (!force && fs.existsSync('node/lib')) {
		return;
	}

	logInfo(`buildTypescript() [force:${force}]`);

	deleteNodeLib();

	executeCmd(`tsc ${args}`);
}

function watchTypescript({ args = '' } = {}) {
	logInfo('watchTypescript()');

	deleteNodeLib();

	executeCmd(`tsc --watch ${args}`);
}

function isMusl() {
	return (
		os.platform() === 'linux' &&
		!process.report.getReport().header.glibcVersionRuntime
	);
}

function buildWorker() {
	logInfo('buildWorker()');

	try {
		execSync('cargo --version', { stdio: ['ignore', 'ignore', 'ignore'] });
	} catch (error) {
		logError(
			'buildWorker() | cargo not found: install Rust (https://rustup.rs) to build the worker'
		);

		exitWithError();
	}

	// There is no Cargo workspace in the NPM package, so worker-node needs its own
	// Cargo.lock to be built with the very same dependencies.
	if (!fs.existsSync('Cargo.toml') && fs.existsSync('Cargo.lock')) {
		fs.copyFileSync('Cargo.lock', 'worker-node/Cargo.lock');
	}

	// Rust links musl statically by default, which does not allow building addons.
	if (isMusl()) {
		process.env.RUSTFLAGS =
			`${process.env.RUSTFLAGS ?? ''} -C target-feature=-crt-static`.trim();
	}
	// Otherwise it would need the Visual C++ Redistributable, which Node does not
	// install.
	else if (IS_WINDOWS) {
		process.env.RUSTFLAGS =
			`${process.env.RUSTFLAGS ?? ''} -C target-feature=+crt-static`.trim();
	}

	// NOTE: This is not in a `[profile.release]` section because the workspace
	// `Cargo.toml` is not in the NPM package, and Cargo ignores the profiles of
	// the members of a workspace.
	process.env.CARGO_PROFILE_RELEASE_LTO ??= 'fat';
	process.env.CARGO_PROFILE_RELEASE_CODEGEN_UNITS ??= '1';

	const isDebug = process.env.MEDIASOUP_BUILDTYPE === 'Debug';
	const outDir = `worker/out/${isDebug ? 'Debug' : 'Release'}`;

	executeCmd(
		`cargo build ${isDebug ? '' : '--release '}--manifest-path worker-node/Cargo.toml --target-dir ${WORKER_CARGO_TARGET_DIR}`
	);

	ensureDir(outDir);

	// NOTE: Remove it first since overwriting it would break the processes using
	// it.
	fs.rmSync(`${outDir}/${WORKER_RELEASE_BIN}`, { force: true });
	fs.copyFileSync(
		`${WORKER_CARGO_TARGET_DIR}/${isDebug ? 'debug' : 'release'}/${WORKER_CARGO_LIB}`,
		`${outDir}/${WORKER_RELEASE_BIN}`
	);
}

function cleanWorkerArtifacts() {
	logInfo('cleanWorkerArtifacts()');

	// Clean build artifacts except `mediasoup-worker`.
	fs.rmSync(WORKER_CARGO_TARGET_DIR, { recursive: true, force: true });
}

function lintNode() {
	logInfo('lintNode()');

	// Ensure there are no rules that are unnecessary or conflict with Prettier
	// rules.
	executeCmd('eslint-config-prettier eslint.config.mjs');

	const eslintFiles = ESLINT_PATHS.join(' ');

	executeCmd(`eslint -c eslint.config.mjs --max-warnings 0 ${eslintFiles}`);

	const prettierFiles = PRETTIER_PATHS.join(' ');

	executeCmd(`prettier --check ${prettierFiles}`);

	executeCmd('knip --config knip.config.mjs --treat-config-hints-as-errors');
}

function formatNode() {
	logInfo('formatNode()');

	const prettierFiles = PRETTIER_PATHS.join(' ');

	executeCmd(`prettier --write ${prettierFiles}`);
}

function testNode({ args = '' } = {}) {
	logInfo('testNode()');

	executeCmd(`jest --silent false --detectOpenHandles ${args}`);
}

function testBrowser() {
	logInfo('testBrowser()');

	executeCmd('npm test --prefix e2e');
}

function coverageNode({ args = '' } = {}) {
	logInfo('coverageNode()');

	executeCmd(`jest --coverage ${args}`);
	executeCmd('open-cli coverage/lcov-report/index.html');
}

/**
 * `prepublishOnly` is run by NPM only on `npm publish` (not on `npm pack`,
 * `npm install` or `npm ci`). We use it to forbid publishing mediasoup from a
 * local machine. The package must only be published by the
 * `mediasoup-npm-publish` workflow, which runs inside GitHub Actions (where
 * GITHUB_ACTIONS environment variable is set to 'true') and uses OIDC trusted
 * publishing.
 */
function prepublishOnly() {
	logInfo('prepublishOnly()');

	if (process.env.GITHUB_ACTIONS !== 'true') {
		logError(
			"prepublishOnly() | refusing to 'npm publish' outside of GitHub Actions: mediasoup is published only by the mediasoup-npm-publish workflow (triggered by pushing a release tag)"
		);

		exitWithError();
	}
}

function ensureDir(dir) {
	logInfo(`ensureDir() [dir:${dir}]`);

	if (!fs.existsSync(dir)) {
		fs.mkdirSync(dir, { recursive: true });
	}
}

async function prebuildWorker() {
	logInfo('prebuildWorker()');

	ensureDir(WORKER_PREBUILD_DIR);

	const workerPrebuildTar = getWorkerPrebuildTarName();
	const workerPrebuildTarPath = `${WORKER_PREBUILD_DIR}/${workerPrebuildTar}`;

	try {
		// Generate a gzip file which just contains mediasoup-worker binary
		// without any folder.
		await tar.create(
			{
				cwd: WORKER_RELEASE_DIR,
				file: workerPrebuildTarPath,
				gzip: true,
				strict: true,
			},
			[WORKER_RELEASE_BIN]
		);
	} catch (error) {
		logError(
			'prebuildWorker() | failed to create mediasoup-worker prebuilt tar file:',
			error
		);

		exitWithError();
	}
}

/**
 * Returns a Promise resolving to true if a mediasoup-worker prebuilt binary was
 * downloaded and uncompressed, false otherwise.
 */
async function downloadPrebuiltWorker() {
	const releaseBase =
		process.env.MEDIASOUP_WORKER_PREBUILT_DOWNLOAD_BASE_URL ||
		`${pkg.repository.url
			.replace(/^git\+/, '')
			.replace(/\.git$/, '')}/releases/download`;
	const workerPrebuildTar = getWorkerPrebuildTarName();
	const workerPrebuildTarUrl = `${releaseBase}/${pkg.version}/${workerPrebuildTar}`;

	logInfo(
		`downloadPrebuiltWorker() [workerPrebuildTarUrl:${workerPrebuildTarUrl}]`
	);

	ensureDir(WORKER_PREBUILD_DIR);

	let res;

	try {
		res = await fetch(workerPrebuildTarUrl);

		if (res.status === 404) {
			logInfo(
				'downloadPrebuiltWorker() | no available mediasoup-worker prebuilt binary for current architecture'
			);

			return false;
		} else if (!res.ok) {
			logError(
				`downloadPrebuiltWorker() | failed to download mediasoup-worker prebuilt binary: ${res.status} ${res.statusText}`
			);

			return false;
		}
	} catch (error) {
		logError(
			`downloadPrebuiltWorker() | failed to download mediasoup-worker prebuilt binary: ${error}`
		);

		return false;
	}

	ensureDir(WORKER_RELEASE_DIR);

	try {
		// Extract mediasoup-worker in the official mediasoup-worker path.
		await tar.extract({
			input: res.body,
			cwd: WORKER_RELEASE_DIR,
			newer: false,
			strict: true,
		});
	} catch (error) {
		logError(
			`downloadPrebuiltWorker() | failed to extract downloaded mediasoup-worker prebuilt binary:`,
			error
		);

		return false;
	}

	logInfo('downloadPrebuiltWorker() | got mediasoup-worker prebuilt binary');

	// Let's confirm that the fetched mediasoup-worker prebuit native addon can be
	// loaded in current host. This is to prevent weird issues related to
	// different versions of libc in the system and so on. Do it in another process
	// since otherwise it could not be replaced if it is not valid.

	logInfo(
		'downloadPrebuiltWorker() | checking fetched mediasoup-worker prebuilt binary in current host'
	);

	let status;

	try {
		execFileSync(
			process.execPath,
			[
				'-e',
				'if (!require(process.argv[1]).NativeWorker) process.exit(1)',
				path.resolve(WORKER_RELEASE_BIN_PATH),
			],
			{
				stdio: ['ignore', 'ignore', 'ignore'],
				// Ensure no env is passed to avoid accidents.
				env: {},
			}
		);

		logInfo(
			'downloadPrebuiltWorker() | fetched mediasoup-worker prebuilt binary is valid for current host'
		);

		return true;
	} catch (error) {
		status = error.status;
	}

	logError(
		`downloadPrebuiltWorker() | fetched mediasoup-worker prebuilt binary fails to run in this host [status:${status}]`
	);

	try {
		fs.unlinkSync(WORKER_RELEASE_BIN_PATH);
	} catch (error) {}

	return false;
}

function executeCmd(command) {
	logInfo(`executeCmd(): ${command}`);

	try {
		execSync(command, {
			stdio: ['ignore', process.stdout, process.stderr],
		});
	} catch (error) {
		logError(`executeCmd() failed, exiting: ${error}`);

		exitWithError();
	}
}

function logInfo(...args) {
	// eslint-disable-next-line no-console
	console.log(`npm-scripts.mjs \x1b[36m[INFO] [${task}]\x1b[0m`, ...args);
}

function logError(...args) {
	// eslint-disable-next-line no-console
	console.error(`npm-scripts.mjs \x1b[31m[ERROR] [${task}]\x1b[0m`, ...args);
}

function exitWithError() {
	process.exit(1);
}
