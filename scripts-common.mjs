/**
 * What npm-scripts.mjs and rust-scripts.mjs have in common.
 *
 * NOTE: It is in the NPM package and runs on its installation, so it cannot
 * statically import devDependencies.
 */
import * as process from 'node:process';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { execSync } from 'node:child_process';

export const MAIN_BRANCH = 'main';

const SCRIPT = path.basename(process.argv[1]);
const TASK = process.argv[2];

export function checkMainBranch() {
	logInfo('checkMainBranch()');

	const branch = execSync('git rev-parse --abbrev-ref HEAD', {
		encoding: 'utf-8',
	}).trim();

	if (branch !== MAIN_BRANCH) {
		logError(
			`checkMainBranch() | must be on '${MAIN_BRANCH}' branch, but it is on '${branch}' branch`
		);

		exitWithError();
	}
}

export function checkGitClean() {
	logInfo('checkGitClean()');

	const status = execSync('git status --porcelain', {
		encoding: 'utf-8',
		stdio: ['ignore', 'pipe', 'ignore'],
	});

	if (status.trim()) {
		logError(
			'checkGitClean() | Git working tree is not clean, commit or stash your changes first'
		);

		exitWithError();
	}
}

/**
 * Verifies that the first section of the given CHANGELOG is "### NEXT" and that
 * it is not empty.
 */
export async function checkChangelog(changelogPath) {
	logInfo(`checkChangelog() [changelog:${changelogPath}]`);

	const { tokens } = await readChangelog(changelogPath);
	const idx = tokens.findIndex(
		token => token.type === 'heading' && token.depth === 3
	);

	if (idx === -1 || tokens[idx].text !== 'NEXT') {
		logError(
			`checkChangelog() | first section in ${changelogPath} is not '### NEXT'`
		);

		exitWithError();
	}

	// Look at every token after the "### NEXT" heading until the next heading.
	// NOTE: `marked` inserts a `space` token between the heading and its content.
	const nextTokens = tokens.slice(idx + 1);
	const end = nextTokens.findIndex(token => token.type === 'heading');
	const changes = end === -1 ? nextTokens : nextTokens.slice(0, end);

	if (changes.every(token => !token.raw.trim())) {
		logError(
			`checkChangelog() | '### NEXT' section in ${changelogPath} is empty`
		);

		exitWithError();
	}
}

/**
 * Turns the "### NEXT" section of the given CHANGELOG into the one of the given
 * version.
 */
export async function updateChangelog(changelogPath, version) {
	logInfo(`updateChangelog() [changelog:${changelogPath}, version:${version}]`);

	const { changelog, tokens } = await readChangelog(changelogPath);
	const nextHeading = tokens.find(
		token =>
			token.type === 'heading' && token.depth === 3 && token.text === 'NEXT'
	);

	if (!nextHeading) {
		logError(
			`updateChangelog() | no '### NEXT' heading found in ${changelogPath}`
		);

		exitWithError();
	}

	// Insert "### <version>" right below "### NEXT" (keeping the empty "### NEXT"
	// for future unreleased changes), preserving the heading's trailing newlines.
	const updatedChangelog = changelog.replace(
		nextHeading.raw,
		`### NEXT\n\n### ${version}${nextHeading.raw.slice('### NEXT'.length)}`
	);

	fs.writeFileSync(changelogPath, updatedChangelog);
}

async function readChangelog(changelogPath) {
	// NOTE: Load dep on demand since it's a devDependency.
	const marked = await import('marked');
	const changelog = fs.readFileSync(changelogPath, { encoding: 'utf-8' });

	return { changelog, tokens: marked.lexer(changelog) };
}

export function executeCmd(command) {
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

export function logInfo(...args) {
	// eslint-disable-next-line no-console
	console.log(`${SCRIPT} \x1b[36m[INFO] [${TASK}]\x1b[0m`, ...args);
}

export function logError(...args) {
	// eslint-disable-next-line no-console
	console.error(`${SCRIPT} \x1b[31m[ERROR] [${TASK}]\x1b[0m`, ...args);
}

export function exitWithError() {
	process.exit(1);
}
