import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import { Channel } from './Channel';
import type { ChannelNotification } from './channelTypes';
import type {
	DataConsumerType,
	DataConsumerDump,
	DataConsumerEvents,
	DataConsumerObserver,
	DataConsumerObserverEvents,
	DataConsumer,
} from './DataConsumerTypes';
import type { TransportInternal } from './Transport';
import type { SctpStreamParameters } from './sctpTypes';
import type { DataConsumerStats } from './statsTypes';
import type { AppData } from './types';
import * as utils from './utils';
import * as protocolConversions from './protocolConversions';

type DataConsumerInternal = TransportInternal & {
	dataConsumerId: string;
};

type DataConsumerData = {
	dataProducerId: string;
	type: DataConsumerType;
	sctpStreamParameters?: SctpStreamParameters;
	label: string;
	protocol: string;
	bufferedAmountLowThreshold: number;
};

const logger = new Logger('DataConsumer');

export class DataConsumerImpl<DataConsumerAppData extends AppData = AppData>
	extends EnhancedEventEmitter<DataConsumerEvents>
	implements DataConsumer
{
	// Internal data.
	readonly #internal: DataConsumerInternal;

	// DataConsumer data.
	readonly #data: DataConsumerData;

	// Channel instance.
	readonly #channel: Channel;

	// Closed flag.
	#closed = false;

	// Paused flag.
	#paused = false;

	// Associated DataProducer paused flag.
	#dataProducerPaused = false;

	// Subchannels subscribed to.
	#subchannels: number[];

	// Custom app data.
	#appData: DataConsumerAppData;

	// Observer instance.
	readonly #observer: DataConsumerObserver =
		new EnhancedEventEmitter<DataConsumerObserverEvents>();

	constructor({
		internal,
		data,
		channel,
		paused,
		dataProducerPaused,
		subchannels,
		appData,
	}: {
		internal: DataConsumerInternal;
		data: DataConsumerData;
		channel: Channel;
		paused: boolean;
		dataProducerPaused: boolean;
		subchannels: number[];
		appData?: DataConsumerAppData;
	}) {
		super();

		logger.debug('constructor()');

		this.#internal = internal;
		this.#data = data;
		this.#channel = channel;
		this.#paused = paused;
		this.#dataProducerPaused = dataProducerPaused;
		this.#subchannels = subchannels;
		this.#appData = appData ?? ({} as DataConsumerAppData);

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get id(): string {
		return this.#internal.dataConsumerId;
	}

	get dataProducerId(): string {
		return this.#data.dataProducerId;
	}

	get closed(): boolean {
		return this.#closed;
	}

	get type(): DataConsumerType {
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

	get dataProducerPaused(): boolean {
		return this.#dataProducerPaused;
	}

	get subchannels(): number[] {
		return Array.from(this.#subchannels);
	}

	get appData(): DataConsumerAppData {
		return this.#appData;
	}

	set appData(appData: DataConsumerAppData) {
		this.#appData = appData;
	}

	get observer(): DataConsumerObserver {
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
		this.#channel.removeAllListeners(this.#internal.dataConsumerId);

		this.#channel
			.request('transport.closeDataConsumer', this.#internal.transportId, {
				dataConsumerId: this.#internal.dataConsumerId,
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
		this.#channel.removeAllListeners(this.#internal.dataConsumerId);

		this.safeEmit('transportclose');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	async dump(): Promise<DataConsumerDump> {
		logger.debug('dump()');

		return this.#channel.request(
			'dataConsumer.dump',
			this.#internal.dataConsumerId
		);
	}

	async getStats(): Promise<DataConsumerStats[]> {
		logger.debug('getStats()');

		return this.#channel.request(
			'dataConsumer.getStats',
			this.#internal.dataConsumerId
		);
	}

	async pause(): Promise<void> {
		logger.debug('pause()');

		await this.#channel.request(
			'dataConsumer.pause',
			this.#internal.dataConsumerId
		);

		const wasPaused = this.#paused;

		this.#paused = true;

		// Emit observer event.
		if (!wasPaused && !this.#dataProducerPaused) {
			this.#observer.safeEmit('pause');
		}
	}

	async resume(): Promise<void> {
		logger.debug('resume()');

		await this.#channel.request(
			'dataConsumer.resume',
			this.#internal.dataConsumerId
		);

		const wasPaused = this.#paused;

		this.#paused = false;

		// Emit observer event.
		if (wasPaused && !this.#dataProducerPaused) {
			this.#observer.safeEmit('resume');
		}
	}

	async setBufferedAmountLowThreshold(threshold: number): Promise<void> {
		logger.debug(`setBufferedAmountLowThreshold() [threshold:${threshold}]`);

		await this.#channel.request(
			'dataConsumer.setBufferedAmountLowThreshold',
			this.#internal.dataConsumerId,
			{ threshold: protocolConversions.toUint32(threshold) }
		);
	}

	async getBufferedAmount(): Promise<number> {
		logger.debug('getBufferedAmount()');

		return this.#channel.request(
			'dataConsumer.getBufferedAmount',
			this.#internal.dataConsumerId
		);
	}

	async send(message: string | Buffer, ppid?: number): Promise<number> {
		if (typeof message !== 'string' && !Buffer.isBuffer(message)) {
			throw new TypeError('message must be a string or a Buffer');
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

		return this.#channel.request(
			'dataConsumer.send',
			this.#internal.dataConsumerId,
			{ ppid: protocolConversions.toUint32(ppid) },
			message
		);
	}

	async setSubchannels(subchannels: number[]): Promise<void> {
		logger.debug('setSubchannels()');

		if (
			!Array.isArray(subchannels) ||
			!subchannels.every(subchannel => utils.isSafeUint16(subchannel))
		) {
			throw new TypeError(
				'subchannels must be an array of integers between 0 and 65535'
			);
		}

		this.#subchannels = await this.#channel.request(
			'dataConsumer.setSubchannels',
			this.#internal.dataConsumerId,
			{ subchannels }
		);
	}

	async addSubchannel(subchannel: number): Promise<void> {
		logger.debug('addSubchannel()');

		if (!utils.isSafeUint16(subchannel)) {
			throw new TypeError('subchannel must be an integer between 0 and 65535');
		}

		this.#subchannels = await this.#channel.request(
			'dataConsumer.addSubchannel',
			this.#internal.dataConsumerId,
			{ subchannel }
		);
	}

	async removeSubchannel(subchannel: number): Promise<void> {
		logger.debug('removeSubchannel()');

		if (!utils.isSafeUint16(subchannel)) {
			throw new TypeError('subchannel must be an integer between 0 and 65535');
		}

		this.#subchannels = await this.#channel.request(
			'dataConsumer.removeSubchannel',
			this.#internal.dataConsumerId,
			{ subchannel }
		);
	}

	private handleWorkerNotifications(): void {
		this.#channel.on(
			this.#internal.dataConsumerId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'dataConsumer.dataProducerClose': {
						if (this.#closed) {
							break;
						}

						this.#closed = true;

						// Remove notification subscriptions.
						this.#channel.removeAllListeners(this.#internal.dataConsumerId);

						this.emit('@dataproducerclose');
						this.safeEmit('dataproducerclose');

						// Emit observer event.
						this.#observer.safeEmit('close');

						break;
					}

					case 'dataConsumer.remoteClose': {
						if (this.#closed) {
							break;
						}

						this.#closed = true;

						// Remove notification subscriptions.
						this.#channel.removeAllListeners(this.#internal.dataConsumerId);

						this.emit('@remoteclose');
						this.safeEmit('remoteclose');

						// Emit observer event.
						this.#observer.safeEmit('close');

						break;
					}

					case 'dataConsumer.dataProducerPause': {
						if (this.#dataProducerPaused) {
							break;
						}

						this.#dataProducerPaused = true;

						this.safeEmit('dataproducerpause');

						// Emit observer event.
						if (!this.#paused) {
							this.#observer.safeEmit('pause');
						}

						break;
					}

					case 'dataConsumer.dataProducerResume': {
						if (!this.#dataProducerPaused) {
							break;
						}

						this.#dataProducerPaused = false;

						this.safeEmit('dataproducerresume');

						// Emit observer event.
						if (!this.#paused) {
							this.#observer.safeEmit('resume');
						}

						break;
					}

					case 'dataConsumer.sctpSendBufferFull': {
						this.safeEmit('sctpsendbufferfull');

						break;
					}

					case 'dataConsumer.bufferedAmountLow': {
						const { bufferedAmount } = notification.data;

						this.safeEmit('bufferedamountlow', bufferedAmount);

						break;
					}

					case 'dataConsumer.message': {
						if (this.#closed) {
							break;
						}

						this.safeEmit(
							'message',
							notification.payload!,
							notification.data.ppid
						);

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
