/** @type {import('knip').KnipConfig} */
const config = {
	$schema: 'https://unpkg.com/knip@6/schema.json',
	project: ['node/src/**/*.ts'],
	// NOTE: The ones of the e2e folder are in its own package.json.
	ignoreDependencies: ['open-cli', 'supports-color', 'esbuild', 'playwright'],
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
