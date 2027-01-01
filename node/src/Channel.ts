import { Buffer } from 'node:buffer';
import { info } from 'node:console';
import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import { WorkerClosedError, NotFoundError } from './errors';
import type { NativeWorker } from './nativeWorker';
import type {
	ChannelNotification,
	ChannelNotificationArgs,
	ChannelNotificationEvent,
	ChannelRequestArgs,
	ChannelRequestMethod,
	ChannelResponses,
} from './channelTypes';

const logger = new Logger('Channel');

type Sent = {
	id: number;
	method: string;
	resolve: (data: unknown) => void;
	reject: (error: Error) => void;
	close: () => void;
};

/**
 * Messages sent by the worker:
 *
 * - Response: `[id, data]`, or `[id, null, error kind, reason]` if the request
 *   failed.
 * - Notification: `[handler id, notification]`, followed by the size of its
 *   payload if it has one.
 * - Log: `[text]`.
 */
type WorkerMessage =
	| [id: number, data: unknown]
	| [id: number, data: null, errorKind: string, reason: string]
	| [handlerId: string, notification: ChannelNotification, payloadSize?: number]
	| [text: string];

// Max length of the body and of the payload of a message.
const MAX_LEN = 8388604;

// The worker takes notifications for requests with this id.
const NOTIFICATION_ID = 0;

export class Channel extends EnhancedEventEmitter {
	// Closed flag.
	#closed = false;

	// Worker to which messages are sent.
	readonly #nativeWorker: NativeWorker;

	// Id of the Worker, just for logging purposes.
	readonly #workerId: string;

	// Next id for messages sent to the worker process.
	#nextId = 0;

	// Map of pending sent requests.
	readonly #sents: Map<number, Sent> = new Map();

	constructor({
		nativeWorker,
		workerId,
	}: {
		nativeWorker: NativeWorker;
		workerId: string;
	}) {
		super();

		logger.debug('constructor()');

		this.#nativeWorker = nativeWorker;
		this.#workerId = workerId;
	}

	close(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('close()');

		this.#closed = true;

		// Close every pending sent.
		for (const sent of this.#sents.values()) {
			sent.close();
		}
	}

	/**
	 * Processes messages (responses, notifications and logs) sent by the worker,
	 * which are a JSON array. `payloads` are those of the notifications that have
	 * it, one after the other.
	 */
	receive(messages: string, payloads: Buffer | null): void {
		let payloadStart = 0;

		for (const message of JSON.parse(messages) as WorkerMessage[]) {
			// NOTE: The Channel may be closed while processing a message.
			if (this.#closed) {
				return;
			}

			if (message.length === 1) {
				this.processLog(message[0]);
			} else if (typeof message[0] === 'number') {
				const [id, data, errorKind, reason] = message as [
					number,
					unknown,
					string?,
					string?,
				];

				if (errorKind === undefined) {
					this.processSuccess(id, data);
				} else {
					this.processError(id, errorKind, reason!);
				}
			} else {
				const [handlerId, notification, payloadSize] = message as [
					string,
					ChannelNotification,
					number?,
				];

				if (payloadSize !== undefined) {
					const payloadEnd = payloadStart + payloadSize;

					// NOTE: Copy it so whatever the app keeps does not retain the others
					// received with it.
					notification.payload = Buffer.from(
						payloads?.subarray(payloadStart, payloadEnd) ?? []
					);
					payloadStart = payloadEnd;
				}

				this.processNotification(handlerId, notification);
			}
		}
	}

	/**
	 * Sends a notification with the given data, which must be serializable to
	 * JSON, and binary payload.
	 */
	notify<E extends ChannelNotificationEvent>(
		event: E,
		handlerId: string,
		...[data, payload]: ChannelNotificationArgs<E>
	): void {
		logger.debug(`notify() [event:${event}]`);

		if (this.#closed) {
			throw new WorkerClosedError(
				`Channel closed, cannot send notification [event:${event}]`
			);
		}

		if (!this.send(NOTIFICATION_ID, handlerId, { event, data }, payload)) {
			logger.error(`notify() | notification too big [event:${event}]`);
		}
	}

	/**
	 * Sends a request with the given data, which must be serializable to JSON, and
	 * binary payload.
	 */
	async request<M extends ChannelRequestMethod>(
		method: M,
		handlerId: string,
		...[data, payload]: ChannelRequestArgs<M>
	): Promise<ChannelResponses[M]> {
		logger.debug(`request() [method:${method}]`);

		if (this.#closed) {
			throw new WorkerClosedError(
				`Channel closed, cannot send request [method:${method}]`
			);
		}

		if (this.#nextId < 4294967295) {
			++this.#nextId;
		} else {
			this.#nextId = 1;
		}

		const id = this.#nextId;

		if (!this.send(id, handlerId, { method, data }, payload)) {
			throw new Error(`request too big [method:${method}]`);
		}

		return new Promise((pResolve, pReject) => {
			const sent: Sent = {
				id: id,
				method,
				resolve: data2 => {
					if (!this.#sents.delete(id)) {
						return;
					}

					pResolve(data2 as ChannelResponses[M]);
				},
				reject: error => {
					if (!this.#sents.delete(id)) {
						return;
					}

					pReject(error);
				},
				close: () => {
					pReject(
						new WorkerClosedError(
							`Channel closed, pending request aborted [method:${method}, id:${id}]`
						)
					);
				},
			};

			// Add sent stuff to the map.
			this.#sents.set(id, sent);
		});
	}

	/**
	 * Returns false if the message is too big, in which case it is not sent.
	 */
	private send(
		id: number,
		handlerId: string,
		body: object,
		payload?: Uint8Array
	): boolean {
		let json = JSON.stringify(body);

		// Lone surrogates are not valid in the JSON that the worker takes, so replace
		// them as when encoding a string into UTF-8.
		if (json.includes('\\ud')) {
			json = JSON.stringify(body, (_key, value: unknown) =>
				typeof value === 'string' ? Buffer.from(value).toString() : value
			);
		}

		if (
			json.length > MAX_LEN ||
			(payload !== undefined && payload.byteLength > MAX_LEN)
		) {
			return false;
		}

		this.#nativeWorker.send(id, handlerId, json, payload);

		return true;
	}

	private processError(id: number, errorKind: string, reason: string): void {
		const sent = this.getSent(id);

		if (!sent) {
			return;
		}

		logger.warn(
			`request failed [method:${sent.method}, id:${sent.id}]: ${reason}`
		);

		switch (errorKind) {
			case 'Type': {
				sent.reject(new TypeError(reason));

				break;
			}

			case 'NotFound': {
				sent.reject(new NotFoundError(reason));

				break;
			}

			default: {
				sent.reject(new Error(reason));
			}
		}
	}

	private processSuccess(id: number, data: unknown): void {
		const sent = this.getSent(id);

		if (!sent) {
			return;
		}

		logger.debug(`request succeeded [method:${sent.method}, id:${sent.id}]`);

		sent.resolve(data);
	}

	private getSent(id: number): Sent | undefined {
		const sent = this.#sents.get(id);

		if (!sent) {
			logger.error(
				`received response does not match any sent request [id:${id}]`
			);
		}

		return sent;
	}

	private processNotification(
		handlerId: string,
		notification: ChannelNotification
	): void {
		// Due to how Promises work, it may happen that we receive a response
		// from the worker followed by a notification from the worker. If we
		// emit the notification immediately it may reach its target **before**
		// the response, destroying the ordered delivery. So we must wait a bit
		// here.
		// See https://github.com/versatica/mediasoup/issues/510
		setImmediate(() => this.emit(handlerId, notification));
	}

	private processLog(logData: string): void {
		switch (logData[0]) {
			// 'D' (a debug log).
			case 'D': {
				logger.debug(`[id:${this.#workerId}] ${logData.slice(1)}`);

				break;
			}

			// 'W' (a warn log).
			case 'W': {
				logger.warn(`[id:${this.#workerId}] ${logData.slice(1)}`);

				break;
			}

			// 'E' (a error log).
			case 'E': {
				logger.error(`[id:${this.#workerId}] ${logData.slice(1)}`);

				break;
			}

			// 'X' (a dump log).
			case 'X': {
				info(logData.slice(1));

				break;
			}
		}
	}
}
