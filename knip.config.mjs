/** @type {import('knip').KnipConfig} */
const config = {
	$schema: 'https://unpkg.com/knip@6/schema.json',
	project: ['node/src/**/*.ts', '*.mjs'],
	// NOTE: The ones of the e2e folder are in its own package.json.
	ignoreDependencies: ['open-cli', 'supports-color', 'esbuild', 'playwright'],
	// NOTE: It is generated with all the types of the protocol.
	ignoreIssues: { 'node/src/workerProtocol.ts': ['types', 'nsTypes'] },
	tags: ['-knipignore'],
	typescript: {
		config: ['tsconfig.json'],
	},
	jest: {
		config: ['jest.config.mjs'],
		entry: ['node/src/test/**/*.ts'],
	},
};

export default config;
