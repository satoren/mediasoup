import type { Buffer } from 'node:buffer';
import * as path from 'node:path';
import { Logger } from './Logger';

/**
 * Worker running in a thread of this process. It is implemented by the native
 * addon (`worker-node` folder).
 */
export interface NativeWorker {
	/**
	 * Sends a request to the worker, or a notification if `id` is 0. `body` is
	 * JSON, and `payload` the binary data of those that have it. Everything is
	 * copied.
	 */
	send(id: number, handlerId: string, body: string, payload?: Uint8Array): void;
}

/**
 * Settings of a worker. Those not given have the default value.
 */
export type NativeWorkerSettings = {
	logLevel?: string;
	logTags?: string[];
	rtcMinPort?: number;
	rtcMaxPort?: number;
	dtlsCertificateFile?: string;
	dtlsPrivateKeyFile?: string;
	numThreads?: number;
};

/**
 * How a worker terminated.
 */
export type NativeWorkerExit = {
	/**
	 * Not given if it was closed.
	 */
	error?: string;
	/**
	 * Whether the error is due to wrong settings.
	 */
	wrongSettings: boolean;
};

/**
 * Functions of the worker that match RTP capabilities and generate RTP
 * parameters. Their arguments and results are JSON.
 *
 * They throw errors with one of these values in `code`: 'UNSUPPORTED',
 * 'INVALID_TYPE' or 'OTHER'.
 */
export type NativeOrtc = {
	getSupportedRtpCapabilities(): string;
	generateRouterRtpCapabilities(mediaCodecs: string): string;
	getProducerRtpParametersMapping(params: string, caps: string): string;
	getConsumableRtpParameters(
		kind: string,
		params: string,
		caps: string,
		rtpMapping: string
	): string;
	canConsume(consumableParams: string, caps: string): boolean;
	getConsumerRtpCodecsMapping(
		consumableParams: string,
		remoteCaps: string
	): string;
	getConsumerRtpParameters(
		consumableParams: string,
		remoteCaps: string,
		pipe: boolean,
		enableMid: boolean,
		enableRtx: boolean,
		enableBwe: boolean
	): string;
	getPipeConsumerRtpParameters(
		consumableParams: string,
		enableRtx: boolean
	): string;
};

type NativeAddon = NativeOrtc & {
	NativeWorker: new (
		settings: NativeWorkerSettings,
		version: string,
		/**
		 * Called with all the messages sent by the worker since the previous call, if
		 * any, as a JSON array, with the payloads of those that have it, if any, one
		 * after the other, and with how the worker terminated once it does.
		 *
		 * NOTE: It's never called synchronously.
		 */
		onOutput: (
			messages: string | null,
			payloads: Buffer | null,
			exit: NativeWorkerExit | null
		) => void
	) => NativeWorker;
};

const logger = new Logger('nativeWorker');

/**
 * Path of the native addon that is used if the application gives none.
 */
export const defaultWorkerBin: string = getDefaultWorkerBin();

let loadedAddon: NativeAddon | undefined;

/**
 * Loads the native addon in the given path, or the default one.
 */
export function loadNativeAddon(
	workerBin: string = defaultWorkerBin
): NativeAddon {
	try {
		// NOTE: `require()` would resolve a relative path against this file, or look
		// for an NPM package, rather than using the current working directory.
		// eslint-disable-next-line @typescript-eslint/no-require-imports
		const addon = require(path.resolve(workerBin)) as NativeAddon;

		loadedAddon ??= addon;

		return addon;
	} catch (error) {
		throw new Error(`cannot load the worker native addon: ${error}`, {
			cause: error,
		});
	}
}

/**
 * Functions of the native addon that do not need a worker.
 *
 * NOTE: The default addon may not exist if the application gives its own one to
 * the workers, so any one that was already loaded is preferred.
 */
export function getNativeOrtc(): NativeOrtc {
	return loadedAddon ?? loadNativeAddon();
}

function getDefaultWorkerBin(): string {
	// If MEDIASOUP_WORKER_BIN env is given, use it as worker native addon.
	if (process.env['MEDIASOUP_WORKER_BIN']) {
		logger.debug(
			`getDefaultWorkerBin() | using MEDIASOUP_WORKER_BIN environment variable: ${process.env['MEDIASOUP_WORKER_BIN']}`
		);

		return process.env['MEDIASOUP_WORKER_BIN'];
	}

	// Obtain the path of the mediasoup module.
	let mediasoupModulePath: string | undefined;

	try {
		// NOTE: This will throw `MODULE_NOT_FOUND` if mediasoup is installed
		// globally.
		mediasoupModulePath = require.resolve('mediasoup');

		// NOTE: Returned path will include 'node/lib/index.js' since that's the
		// main entry point in package.json, so remove it.
		mediasoupModulePath = path.join(
			path.dirname(mediasoupModulePath),
			'..',
			'..'
		);
	} catch (error) {
		logger.warn(
			`getDefaultWorkerBin() | require.resolve('mediasoup') failed, using __dirname: ${error}`
		);

		// mediasoup module path is two folders above this file.
		mediasoupModulePath = path.join(__dirname, '..', '..');
	}

	// If env MEDIASOUP_BUILDTYPE is 'Debug' use the Debug addon. Otherwise use
	// the Release addon.
	const buildType: 'Release' | 'Debug' =
		process.env['MEDIASOUP_BUILDTYPE'] === 'Debug' ? 'Debug' : 'Release';

	const defaultWorkerBinPath = path.join(
		mediasoupModulePath,
		'worker',
		'out',
		buildType,
		'mediasoup-worker.node'
	);

	logger.debug(
		`getDefaultWorkerBin() | detected worker native addon path: ${defaultWorkerBinPath}`
	);

	return defaultWorkerBinPath;
}
