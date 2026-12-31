import type { Buffer } from 'node:buffer';
import * as path from 'node:path';

/**
 * Worker running in a thread of this process. It is implemented by the native
 * addon (`worker-node` folder).
 */
export interface NativeWorker {
	/**
	 * Sends a message, without size prefix, to the worker. The message is copied.
	 */
	send(message: Uint8Array): void;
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

type NativeAddon = {
	NativeWorker: new (
		settings: NativeWorkerSettings,
		version: string,
		/**
		 * Called with all the messages sent by the worker since the previous call,
		 * each one with its size prefix, with the responses that the empty ones
		 * stand for (as a JSON array of `[id, data]`), and with how the worker
		 * terminated once it does.
		 *
		 * NOTE: It's never called synchronously.
		 */
		onOutput: (
			data: Buffer | null,
			responses: string | null,
			exit: NativeWorkerExit | null
		) => void
	) => NativeWorker;
};

/**
 * Loads the native addon in the given path.
 */
export function loadNativeAddon(workerBin: string): NativeAddon {
	try {
		// NOTE: `require()` would resolve a relative path against this file, or look
		// for an NPM package, rather than using the current working directory.
		// eslint-disable-next-line @typescript-eslint/no-require-imports
		return require(path.resolve(workerBin)) as NativeAddon;
	} catch (error) {
		throw new Error(`cannot load the worker native addon: ${error}`, {
			cause: error,
		});
	}
}
