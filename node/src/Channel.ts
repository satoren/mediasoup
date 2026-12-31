import * as os from 'node:os';
import { info, warn } from 'node:console';
import * as flatbuffers from 'flatbuffers';
import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import { WorkerClosedError, NotFoundError } from './errors';
import type { NativeWorker } from './nativeWorker';
import { ChannelRequest as FbsChannelRequest } from './fbs/channel/channel-request';
import { ChannelRequestBody as FbsChannelRequestBody } from './fbs/channel/channel-request-body';
import { ChannelRequestResponse as FbsChannelRequestResponse } from './fbs/channel/channel-request-response';
import { ChannelRequestErrorType as FbsChannelRequestErrorType } from './fbs/channel/channel-request-error-type';
import { ChannelNotification as FbsChannelNotification } from './fbs/channel/channel-notification';
import { ChannelNotificationBody as FbsChannelNotificationBody } from './fbs/channel/channel-notification-body';
import { ChannelSocketMessage as FbsChannelSocketMessage } from './fbs/channel/channel-socket-message';
import { ChannelSocketMessageBody as FbsChannelSocketMessageBody } from './fbs/channel/channel-socket-message-body';
import { ChannelSocketLog as FbsChannelSocketLog } from './fbs/channel/channel-socket-log';

const IS_LITTLE_ENDIAN = os.endianness() === 'LE';

const logger = new Logger('Channel');

type Sent = {
	id: number;
	method: string;
	resolve: (data: unknown) => void;
	reject: (error: Error) => void;
	close: () => void;
};

const MESSAGE_MAX_LEN = 8388608;
// Without the size prefix.
const PAYLOAD_MAX_LEN = MESSAGE_MAX_LEN - 4;

export class Channel extends EnhancedEventEmitter {
	// Closed flag.
	#closed = false;

	// Worker to which messages are sent.
	readonly #nativeWorker: NativeWorker;

	// Process PID, just for logging purposes.
	readonly #pid: number;

	// Next id for messages sent to the worker process.
	#nextId = 0;

	// Map of pending sent requests.
	readonly #sents: Map<number, Sent> = new Map();

	// flatbuffers builder.
	#bufferBuilder: flatbuffers.Builder = new flatbuffers.Builder(1024);

	constructor({
		nativeWorker,
		pid,
	}: {
		nativeWorker: NativeWorker;
		pid: number;
	}) {
		super();

		logger.debug('constructor()');

		this.#nativeWorker = nativeWorker;
		this.#pid = pid;
	}

	/**
	 * flatbuffer builder.
	 *
	 * NOTE: It must be retrieved once per message, right before building
	 * its body. Retrieving it again while building the same message silently
	 * wipes what was built so far.
	 * It's reset here so a new message always starts with a clean builder,
	 * which also recovers it if a previous build threw in the middle of the
	 * serialization (which would otherwise break every future message).
	 */
	get bufferBuilder(): flatbuffers.Builder {
		this.#bufferBuilder.clear();

		return this.#bufferBuilder;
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
	 * each one with its size prefix. Messages are never split. An empty message
	 * stands for the next one in `responses`, which is a JSON array of
	 * `[id, data]`.
	 */
	receive(data: Buffer, responses: string | null): void {
		const pendingResponses = (responses ? JSON.parse(responses) : []) as [
			number,
			unknown,
		][];
		let nextResponse = 0;
		const dataView = new DataView(
			data.buffer,
			data.byteOffset,
			data.byteLength
		);
		let msgStart = 0;

		// NOTE: The Channel may be closed while processing a message.
		while (msgStart < data.byteLength && !this.#closed) {
			const payloadStart = msgStart + 4;
			const payloadEnd =
				payloadStart + dataView.getUint32(msgStart, IS_LITTLE_ENDIAN);
			const payload = data.subarray(payloadStart, payloadEnd);

			msgStart = payloadEnd;

			if (payload.byteLength === 0) {
				const [id, responseData] = pendingResponses[nextResponse++]!;

				this.processSuccess(id, responseData);

				continue;
			}

			this.processMessage(payload);
		}
	}

	notify(
		event: FbsChannelNotificationBody,
		bodyOffset: number,
		handlerId?: string
	): void {
		logger.debug(`notify() [event:${FbsChannelNotificationBody[event]}]`);

		if (this.#closed) {
			throw new WorkerClosedError(
				`Channel closed, cannot send notification [event:${FbsChannelNotificationBody[event]}]`
			);
		}

		const handlerIdOffset = this.#bufferBuilder.createString(handlerId ?? '');
		const notificationOffset = FbsChannelNotification.createChannelNotification(
			this.#bufferBuilder,
			handlerIdOffset,
			event,
			bodyOffset
		);
		const messageOffset = FbsChannelSocketMessage.createChannelSocketMessage(
			this.#bufferBuilder,
			FbsChannelSocketMessageBody.ChannelNotification,
			notificationOffset
		);

		this.#bufferBuilder.finish(messageOffset);

		// NOTE: It points to the buffer of the builder, but it's copied when sent.
		const message = this.#bufferBuilder.asUint8Array();

		if (message.byteLength > PAYLOAD_MAX_LEN) {
			logger.error(
				`notify() | notification too big [event:${FbsChannelNotificationBody[event]}]`
			);

			return;
		}

		this.#nativeWorker.send(message);
	}

	/**
	 * Sends a request. `T` is the type of its response, which is not checked: the
	 * object with the data for those requests that get it as is, and the
	 * FlatBuffers response for any other.
	 */
	async request<T = FbsChannelRequestResponse>(
		method: FbsChannelRequestBody,
		bodyOffset: number,
		handlerId?: string
	): Promise<T> {
		logger.debug(`request() [method:${FbsChannelRequestBody[method]}]`);

		if (this.#closed) {
			throw new WorkerClosedError(
				`Channel closed, cannot send request [method:${FbsChannelRequestBody[method]}]`
			);
		}

		if (this.#nextId < 4294967295) {
			++this.#nextId;
		} else {
			this.#nextId = 1;
		}

		const id = this.#nextId;
		const handlerIdOffset = this.#bufferBuilder.createString(handlerId ?? '');
		const requestOffset = FbsChannelRequest.createChannelRequest(
			this.#bufferBuilder,
			id,
			handlerIdOffset,
			method,
			bodyOffset
		);
		const messageOffset = FbsChannelSocketMessage.createChannelSocketMessage(
			this.#bufferBuilder,
			FbsChannelSocketMessageBody.ChannelRequest,
			requestOffset
		);

		this.#bufferBuilder.finish(messageOffset);

		// NOTE: It points to the buffer of the builder, but it's copied when sent.
		const message = this.#bufferBuilder.asUint8Array();

		if (message.byteLength > PAYLOAD_MAX_LEN) {
			throw new Error(
				`request too big [method:${FbsChannelRequestBody[method]}]`
			);
		}

		this.#nativeWorker.send(message);

		return new Promise((pResolve, pReject) => {
			const sent: Sent = {
				id: id,
				method: FbsChannelRequestBody[method],
				resolve: data2 => {
					if (!this.#sents.delete(id)) {
						return;
					}

					pResolve(data2 as T);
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
							`Channel closed, pending request aborted [method:${FbsChannelRequestBody[method]}, id:${id}]`
						)
					);
				},
			};

			// Add sent stuff to the map.
			this.#sents.set(id, sent);
		});
	}

	private processMessage(payload: Buffer): void {
		// NOTE: Copy it so whatever is kept from the message does not retain the
		// others received with it.
		const buf = new flatbuffers.ByteBuffer(new Uint8Array(payload));

		try {
			const message =
				FbsChannelSocketMessage.getRootAsChannelSocketMessage(buf);

			switch (message.dataType()) {
				case FbsChannelSocketMessageBody.ChannelRequestResponse: {
					const response = new FbsChannelRequestResponse();

					message.data(response);

					this.processResponse(response);

					break;
				}

				case FbsChannelSocketMessageBody.ChannelNotification: {
					const notification = new FbsChannelNotification();

					message.data(notification);

					this.processNotification(notification);

					break;
				}

				case FbsChannelSocketMessageBody.ChannelSocketLog: {
					const log = new FbsChannelSocketLog();

					message.data(log);

					this.processLog(log);

					break;
				}

				default: {
					warn(
						`worker[pid:${this.#pid}] unexpected data: ${payload.toString(
							'utf8',
							1
						)}`
					);
				}
			}
		} catch (error) {
			logger.error(`received invalid message from the worker: ${error}`);
		}
	}

	private processResponse(response: FbsChannelRequestResponse): void {
		const error = response.error();

		if (!error) {
			this.processSuccess(response.id(), response);

			return;
		}

		const sent = this.getSent(response.id());

		if (!sent) {
			return;
		}

		const reason = error.reason()!;

		logger.warn(
			`request failed [method:${sent.method}, id:${sent.id}]: ${reason}`
		);

		switch (error.type()) {
			case FbsChannelRequestErrorType.TYPE_ERROR: {
				sent.reject(new TypeError(reason));

				break;
			}

			case FbsChannelRequestErrorType.NOT_FOUND_ERROR: {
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

	private processNotification(notification: FbsChannelNotification): void {
		// Due to how Promises work, it may happen that we receive a response
		// from the worker followed by a notification from the worker. If we
		// emit the notification immediately it may reach its target **before**
		// the response, destroying the ordered delivery. So we must wait a bit
		// here.
		// See https://github.com/versatica/mediasoup/issues/510
		setImmediate(() => this.emit(notification.handlerId()!, notification));
	}

	private processLog(log: FbsChannelSocketLog): void {
		const logData = log.data()!;

		switch (logData[0]) {
			// 'D' (a debug log).
			case 'D': {
				logger.debug(`[pid:${this.#pid}] ${logData.slice(1)}`);

				break;
			}

			// 'W' (a warn log).
			case 'W': {
				logger.warn(`[pid:${this.#pid}] ${logData.slice(1)}`);

				break;
			}

			// 'E' (a error log).
			case 'E': {
				logger.error(`[pid:${this.#pid}] ${logData.slice(1)}`);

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
