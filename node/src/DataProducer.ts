import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import { Channel } from './Channel';
import type { ChannelNotification } from './channelTypes';
import type {
	DataProducerType,
	DataProducerDump,
	DataProducerEvents,
	DataProducerObserver,
	DataProducerObserverEvents,
	DataProducer,
} from './DataProducerTypes';
import type { TransportInternal } from './Transport';
import type { SctpStreamParameters } from './sctpTypes';
import type { DataProducerStats } from './statsTypes';
import type { AppData } from './types';
import * as utils from './utils';
import * as protocolConversions from './protocolConversions';

type DataProducerInternal = TransportInternal & {
	dataProducerId: string;
};

type DataProducerData = {
	type: DataProducerType;
	sctpStreamParameters?: SctpStreamParameters;
	label: string;
	protocol: string;
};

const logger = new Logger('DataProducer');

export class DataProducerImpl<DataProducerAppData extends AppData = AppData>
	extends EnhancedEventEmitter<DataProducerEvents>
	implements DataProducer
{
	// Internal data.
	readonly #internal: DataProducerInternal;

	// DataProducer data.
	readonly #data: DataProducerData;

	// Channel instance.
	readonly #channel: Channel;

	// Closed flag.
	#closed = false;

	// Paused flag.
	#paused = false;

	// Custom app data.
	#appData: DataProducerAppData;

	// Observer instance.
	readonly #observer: DataProducerObserver =
		new EnhancedEventEmitter<DataProducerObserverEvents>();

	constructor({
		internal,
		data,
		channel,
		paused,
		appData,
	}: {
		internal: DataProducerInternal;
		data: DataProducerData;
		channel: Channel;
		paused: boolean;
		appData?: DataProducerAppData;
	}) {
		super();

		logger.debug('constructor()');

		this.#internal = internal;
		this.#data = data;
		this.#channel = channel;
		this.#paused = paused;
		this.#appData = appData ?? ({} as DataProducerAppData);

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get id(): string {
		return this.#internal.dataProducerId;
	}

	get closed(): boolean {
		return this.#closed;
	}

	get type(): DataProducerType {
		return this.#data.type;
	}

	get sctpStreamParameters(): SctpStreamParameters | undefined {
		return structuredClone(this.#data.sctpStreamParameters);
	}

	get label(): string {
		return this.#data.label;
	}

	get protocol(): string {
		return this.#data.protocol;
	}

	get paused(): boolean {
		return this.#paused;
	}

	get appData(): DataProducerAppData {
		return this.#appData;
	}

	set appData(appData: DataProducerAppData) {
		this.#appData = appData;
	}

	get observer(): DataProducerObserver {
		return this.#observer;
	}

	/**
	 * Just for testing purposes.
	 *
	 * @private
	 */
	get channelForTesting(): Channel {
		return this.#channel;
	}

	close(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('close()');

		this.#closed = true;

		// Remove notification subscriptions.
		this.#channel.removeAllListeners(this.#internal.dataProducerId);

		this.#channel
			.request('transport.closeDataProducer', this.#internal.transportId, {
				dataProducerId: this.#internal.dataProducerId,
			})
			.catch(() => {});

		this.emit('@close');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	transportClosed(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('transportClosed()');

		this.#closed = true;

		// Remove notification subscriptions.
		this.#channel.removeAllListeners(this.#internal.dataProducerId);

		this.safeEmit('transportclose');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	async dump(): Promise<DataProducerDump> {
		logger.debug('dump()');

		return this.#channel.request(
			'dataProducer.dump',
			this.#internal.dataProducerId
		);
	}

	async getStats(): Promise<DataProducerStats[]> {
		logger.debug('getStats()');

		return this.#channel.request(
			'dataProducer.getStats',
			this.#internal.dataProducerId
		);
	}

	async pause(): Promise<void> {
		logger.debug('pause()');

		await this.#channel.request(
			'dataProducer.pause',
			this.#internal.dataProducerId
		);

		const wasPaused = this.#paused;

		this.#paused = true;

		// Emit observer event.
		if (!wasPaused) {
			this.#observer.safeEmit('pause');
		}
	}

	async resume(): Promise<void> {
		logger.debug('resume()');

		await this.#channel.request(
			'dataProducer.resume',
			this.#internal.dataProducerId
		);

		const wasPaused = this.#paused;

		this.#paused = false;

		// Emit observer event.
		if (wasPaused) {
			this.#observer.safeEmit('resume');
		}
	}

	send(
		message: string | Buffer,
		ppid?: number,
		subchannels?: number[],
		requiredSubchannel?: number,
		ignoredSubchannel?: number
	): void {
		if (typeof message !== 'string' && !Buffer.isBuffer(message)) {
			throw new TypeError('message must be a string or a Buffer');
		} else if (
			subchannels !== undefined &&
			(!Array.isArray(subchannels) ||
				!subchannels.every(subchannel => utils.isSafeUint16(subchannel)))
		) {
			throw new TypeError(
				'if given, subchannels must be an array of integers between 0 and 65535'
			);
		} else if (
			requiredSubchannel !== undefined &&
			!utils.isSafeUint16(requiredSubchannel)
		) {
			throw new TypeError(
				'if given, requiredSubchannel must be an integer between 0 and 65535'
			);
		} else if (
			ignoredSubchannel !== undefined &&
			!utils.isSafeUint16(ignoredSubchannel)
		) {
			throw new TypeError(
				'if given, ignoredSubchannel must be an integer between 0 and 65535'
			);
		}

		/*
		 * PPID values defined for WebRTC DataChannel messages (RFC 8831). The IANA
		 * 'SCTP Payload Protocol Identifiers' registry defines other PPID values for
		 * other SCTP usages.
		 *
		 * +-------------------------------+----------+
		 * | Value                         | SCTP     |
		 * |                               | PPID     |
		 * +-------------------------------+----------+
		 * | WebRTC String                 | 51       |
		 * | WebRTC Binary Partial         | 52       |
		 * | (Deprecated)                  |          |
		 * | WebRTC Binary                 | 53       |
		 * | WebRTC String Partial         | 54       |
		 * | (Deprecated)                  |          |
		 * | WebRTC String Empty           | 56       |
		 * | WebRTC Binary Empty           | 57       |
		 * +-------------------------------+----------+
		 */

		if (typeof ppid !== 'number') {
			ppid =
				typeof message === 'string'
					? message.length > 0
						? 51
						: 56
					: message.length > 0
						? 53
						: 57;
		}

		// Ensure we honor PPIDs.
		if (ppid === 56) {
			message = ' ';
		} else if (ppid === 57) {
			message = Buffer.alloc(1);
		}

		if (typeof message === 'string') {
			message = Buffer.from(message);
		}

		this.#channel.notify(
			'dataProducer.send',
			this.#internal.dataProducerId,
			{
				ppid: protocolConversions.toUint32(ppid),
				subchannels,
				requiredSubchannel,
				ignoredSubchannel,
			},
			message
		);
	}

	private handleWorkerNotifications(): void {
		this.#channel.on(
			this.#internal.dataProducerId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'dataProducer.remoteClose': {
						if (this.#closed) {
							break;
						}

						this.#closed = true;

						// Remove notification subscriptions.
						this.#channel.removeAllListeners(this.#internal.dataProducerId);

						this.emit('@remoteclose');
						this.safeEmit('remoteclose');

						// Emit observer event.
						this.#observer.safeEmit('close');

						break;
					}

					default: {
						logger.error(`ignoring unknown event "${notification.event}"`);
					}
				}
			}
		);
	}

	private handleListenerError(): void {
		this.on('listenererror', (eventName, error) => {
			logger.error(
				`event listener threw an error [eventName:${eventName}]:`,
				error
			);
		});
	}
}
