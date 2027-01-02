import * as process from 'node:process';
import * as fs from 'node:fs';
import { execSync } from 'node:child_process';
import {
	MAIN_BRANCH,
	checkChangelog,
	checkGitClean,
	checkMainBranch,
	executeCmd,
	exitWithError,
	logError,
	logInfo,
	updateChangelog,
} from './scripts-common.mjs';

const GH_OWNER = 'satoren';
const GH_REPO = 'mediasoup';
// The two publishable mediasoup Rust crates. For each one: `manifest` is the
// Cargo.toml that holds its `[package].version`, `changelog` (if any) is the
// CHANGELOG whose "### NEXT" section becomes the released version, and
// `dependents` lists the workspace manifests that declare it as a dependency
// (whose `version` requirement is bumped to the released version too). The
// 'mediasoup' crate is special: releasing it creates a 'rust-X.Y.Z' Git tag and
// a GitHub release built from its CHANGELOG; the other ones are published
// without a tag or a GitHub release (the 'mediasoup-crate-publish.yaml'
// workflow detects them from the commit message).
const CRATES = [
	{
		name: 'mediasoup',
		manifest: 'rust/Cargo.toml',
		changelog: 'rust/CHANGELOG.md',
	},
	{
		name: 'mediasoup-worker',
		manifest: 'worker-rs/Cargo.toml',
		dependents: ['rust/Cargo.toml', 'worker-node/Cargo.toml'],
	},
];
// The 'mediasoup' crate.
const MEDIASOUP_CRATE = CRATES[0];

const task = process.argv[2];
const taskArgs = process.argv.slice(3).join(' ');

void run();

async function run() {
	logInfo(taskArgs ? `[args:"${taskArgs}"]` : '');

	switch (task) {
		case 'release:check': {
			await checkRelease();

			break;
		}

		case 'release': {
			await release({ args: taskArgs });

			break;
		}

		default: {
			logError('unknown task');

			exitWithError();
		}
	}
}

function lint() {
	logInfo('lint()');

	executeCmd('cargo fmt --all -- --check');
	executeCmd('cargo clippy --all-targets -- -D warnings');
}

function test() {
	logInfo('test()');

	executeCmd('cargo test --verbose');
	executeCmd('cargo test --release --verbose');
}

function doc() {
	logInfo('doc()');

	// Fail on broken/private intra-doc links, same as when building the docs for
	// docs.rs.
	process.env.DOCS_RS = '1';
	process.env.RUSTDOCFLAGS =
		'-D rustdoc::broken-intra-doc-links -D rustdoc::private_intra_doc_links';

	executeCmd('cargo doc --locked --all --no-deps --lib');
}

/**
 * Validates packaging of all mediasoup Rust crates without uploading anything.
 * They are passed as a single group so cargo resolves the dependencies among
 * them against the locally packaged copies instead of crates.io (works even if
 * the new versions are not published yet).
 */
function publishDryRun() {
	logInfo('publishDryRun()');

	executeCmd('cargo publish --dry-run -p mediasoup-worker -p mediasoup');
}

async function checkRelease(crate = MEDIASOUP_CRATE) {
	logInfo(`checkRelease() [crate:${crate.name}]`);

	const version = readCrateVersion(crate.manifest);

	// Ensure Cargo.lock is in sync before running any cargo command that could
	// silently regenerate it.
	checkCargoLock();

	lint();
	test();
	doc();

	// Validate packaging only when the crate version is not yet on crates.io (i.e.
	// it has been bumped and is about to be published). Otherwise Cargo resolves
	// the dependency between both crates against the already-published copies
	// on crates.io and any schema/API change made since the last release fails
	// verification spuriously even though nothing is being published.
	let published;

	try {
		published = await isCratePublished(crate.name, version);
	} catch (error) {
		logError(`checkRelease() | ${error.message}`);

		exitWithError();
	}

	if (published) {
		logInfo(
			`checkRelease() | ${crate.name} ${version} is already published on crates.io, skipping publish dry-run`
		);
	} else {
		publishDryRun();
	}
}

async function release({ args = '' } = {}) {
	logInfo('release()');

	const [name, version] = args.trim().split(/\s+/);
	const crate = CRATES.find(entry => entry.name === name);

	if (!crate) {
		logError(
			`release() | first argument must be a crate name (one of: ${CRATES.map(
				entry => `'${entry.name}'`
			).join(', ')}), but got '${name}'`
		);

		exitWithError();
	}

	if (!version || !/^\d+\.\d+\.\d+$/.test(version)) {
		logError(
			`release() | a SEMVER 'x.y.z' version is required as second argument, but got '${version}'`
		);

		exitWithError();
	}

	checkMainBranch();

	// Clean working tree required before bumping the version.
	checkGitClean();

	// The crate's CHANGELOG (if any) must have unreleased changes in its
	// "### NEXT" section. Checked before the slow build steps.
	if (crate.changelog) {
		await checkChangelog(crate.changelog);
	}

	// Lint, test, doc and publish dry-run.
	await checkRelease(crate);

	// Bump the crate version in its Cargo.toml and reflect it in the (workspace)
	// root Cargo.lock.
	setManifestVersion(crate.manifest, 'package', version);

	// Keep every workspace manifest that depends on this crate pointing at the
	// just-released version (e.g. the `version` requirement on
	// 'mediasoup-worker' in rust/Cargo.toml). These are `path` + `version`
	// dependencies, so the requirement must keep accepting the sibling's actual
	// version (otherwise a breaking bump would fail the
	// `cargo metadata` in syncCargoLock()); bumping it here also makes the next
	// 'mediasoup' release depend on the new version, and it is committed together
	// with this release commit.
	for (const dependent of crate.dependents ?? []) {
		setManifestVersion(dependent, `dependencies.${crate.name}`, version);
	}

	syncCargoLock();

	// Turn the "### NEXT" section of the crate's CHANGELOG (if any) into the
	// released version.
	if (crate.changelog) {
		await updateChangelog(crate.changelog, version);
	}

	if (crate.name === 'mediasoup') {
		// The 'mediasoup' crate is released via a 'rust-X.Y.Z' Git tag, whose push
		// triggers 'mediasoup-crate-publish.yaml' to create the GitHub release and
		// publish the crate to crates.io.
		const tag = `rust-${version}`;

		// Commit the bump, tag it, and push both.
		//
		// The commit message carries a "[no-ci]" marker so the regular branch CI
		// workflows skip this commit: it only
		// bumps version/CHANGELOG (no code change) and its parent already passed CI,
		// and the release is driven by the tag-triggered workflows instead.
		//
		// NOTE: "[no-ci]" (with a hyphen) is a custom marker, NOT GitHub's native
		// "[skip ci]"/"[no ci]" (which would also skip mediasoup-crate-publish,
		// since the tag push shares this same commit).
		executeCmd(`git commit -am 'release ${tag} [no-ci]'`);
		executeCmd(`git tag -a ${tag} -m '${tag}'`);
		executeCmd(`git push origin ${MAIN_BRANCH}`);
		executeCmd(`git push origin '${tag}'`);
	} else {
		// The 'mediasoup-worker' crate is released without a Git
		// tag or GitHub release. The commit message
		// '<crate> <version> [crate-publish] [no-ci]' is the signal that
		// 'mediasoup-crate-publish.yaml' parses on the branch push: the
		// "[crate-publish]" marker opts the commit into the workflow, and the crate
		// name and version are read from the start of the message.
		//
		// "[no-ci]" keeps the regular branch CI workflows from running on
		// this version-only commit.
		executeCmd(
			`git commit -am '${crate.name} ${version} [crate-publish] [no-ci]'`
		);
		executeCmd(`git push origin ${MAIN_BRANCH}`);
	}
}

function checkCargoLock() {
	logInfo('checkCargoLock()');

	// `--locked` makes cargo fail if Cargo.lock is out of date instead of
	// regenerating it. We resolve metadata (no build) just to assert the lock is
	// in sync, otherwise run `cargo build` and commit Cargo.lock first.
	try {
		execSync('cargo metadata --locked --format-version 1', {
			stdio: ['ignore', 'ignore', process.stderr],
		});
	} catch (error) {
		logError(
			'checkCargoLock() | Cargo.lock is out of date, run `cargo build` and commit it'
		);

		exitWithError();
	}
}

function syncCargoLock() {
	logInfo('syncCargoLock()');

	// Reflect the just-bumped crate version in the (workspace) root Cargo.lock.
	// `cargo metadata` resolves the workspace and rewrites Cargo.lock, changing
	// only the bumped member version while keeping every other pinned dependency
	// intact (checkCargoLock() asserted the lock was in sync beforehand).
	try {
		execSync('cargo metadata --format-version 1', {
			stdio: ['ignore', 'ignore', process.stderr],
		});
	} catch (error) {
		logError(`syncCargoLock() failed, exiting: ${error}`);

		exitWithError();
	}
}

/**
 * Position of the version in the given section of the content of a Cargo.toml,
 * such as `package` or `dependencies.mediasoup-worker`. Other sections are
 * ignored, and dependencies must have their own one.
 */
function findManifestVersion(manifestPath, content, section) {
	const header = `\n[${section}]\n`;
	// NOTE: The first section has nothing before.
	const start = `\n${content}`.indexOf(header);
	const body =
		start === -1
			? undefined
			: content.slice(start + header.length - 1).split(/^\[/m)[0];
	const match = body?.match(/^version\s*=\s*"([^"]+)"/m);

	if (!match) {
		logError(
			`findManifestVersion() | no 'version' key found in '[${section}]' section of '${manifestPath}'`
		);

		exitWithError();
	}

	const end = start + header.length - 1 + match.index + match[0].length - 1;

	return { start: end - match[1].length, end };
}

function readCrateVersion(manifestPath) {
	const content = fs.readFileSync(manifestPath, { encoding: 'utf-8' });
	const { start, end } = findManifestVersion(manifestPath, content, 'package');

	return content.slice(start, end);
}

function setManifestVersion(manifestPath, section, version) {
	logInfo(
		`setManifestVersion() [manifest:${manifestPath}, section:${section}, version:${version}]`
	);

	const content = fs.readFileSync(manifestPath, { encoding: 'utf-8' });
	const { start, end } = findManifestVersion(manifestPath, content, section);

	fs.writeFileSync(
		manifestPath,
		content.slice(0, start) + version + content.slice(end)
	);
}

/**
 * Tells whether the given crate version is already published on crates.io by
 * querying its API. Throws if crates.io cannot be reached or replies with an
 * unexpected status (so we never publish or skip based on a wrong guess).
 */
async function isCratePublished(name, version) {
	const url = `https://crates.io/api/v1/crates/${name}/${version}`;

	let res;

	try {
		res = await fetch(url, {
			// NOTE: crates.io requires a meaningful User-Agent.
			headers: {
				'User-Agent': `${GH_OWNER}/${GH_REPO} (https://github.com/${GH_OWNER}/${GH_REPO})`,
			},
		});
	} catch (error) {
		// eslint-disable-next-line preserve-caught-error
		throw new Error(
			`failed to reach crates.io for '${name}@${version}': ${error}`
		);
	}

	// 200 means the version exists, 404 means it does not.
	if (res.status === 200) {
		return true;
	} else if (res.status === 404) {
		return false;
	}

	throw new Error(
		`unexpected crates.io response for '${name}@${version}': ${res.status} ${res.statusText}`
	);
}
