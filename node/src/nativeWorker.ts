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

type NativeAddon = {
	NativeWorker: new (
		args: string[],
		version: string,
		/**
		 * Called with all the messages sent by the worker since the previous call,
		 * each one with its size prefix, with the responses that the empty ones
		 * stand for (as a JSON array of `[id, data]`), and with the exit code once
		 * the worker terminates.
		 *
		 * NOTE: It's never called synchronously.
		 */
		onOutput: (
			data: Buffer | null,
			responses: string | null,
			exitCode: number | null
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
