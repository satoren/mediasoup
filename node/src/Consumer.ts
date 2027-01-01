import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import { Channel } from './Channel';
import type { ChannelNotification } from './channelTypes';
import type {
	ConsumerType,
	ConsumerScore,
	ConsumerLayers,
	ConsumerDump,
	ConsumerTraceEventType,
	ConsumerTraceEventData,
	ConsumerEvents,
	ConsumerObserver,
	ConsumerObserverEvents,
	Consumer,
} from './ConsumerTypes';
import type { TransportInternal } from './Transport';
import type { MediaKind, RtpParameters } from './rtpTypes';
import type {
	OutboundRtpStats,
	RemoteInboundRtpStats,
	CodecStats,
} from './statsTypes';
import type { AppData } from './types';
import * as utils from './utils';
import * as protocolConversions from './protocolConversions';

type ConsumerInternal = TransportInternal & {
	consumerId: string;
};

type ConsumerData = {
	producerId: string;
	kind: MediaKind;
	rtpParameters: RtpParameters;
	type: ConsumerType;
};

const logger = new Logger('Consumer');

export class ConsumerImpl<ConsumerAppData extends AppData = AppData>
	extends EnhancedEventEmitter<ConsumerEvents>
	implements Consumer
{
	// Internal data.
	readonly #internal: ConsumerInternal;

	// Consumer data.
	readonly #data: ConsumerData;

	// Channel instance.
	readonly #channel: Channel;

	// Closed flag.
	#closed = false;

	// Custom app data.
	#appData: ConsumerAppData;

	// Paused flag.
	#paused = false;

	// Associated Producer paused flag.
	#producerPaused = false;

	// Current priority.
	#priority = 1;

	// Current score.
	#score: ConsumerScore;

	// Preferred layers.
	#preferredLayers?: ConsumerLayers;

	// Curent layers.
	#currentLayers?: ConsumerLayers;

	// Observer instance.
	readonly #observer: ConsumerObserver =
		new EnhancedEventEmitter<ConsumerObserverEvents>();

	constructor({
		internal,
		data,
		channel,
		appData,
		paused,
		producerPaused,
		score = { score: 10, producerScore: 10, producerScores: [] },
		preferredLayers,
	}: {
		internal: ConsumerInternal;
		data: ConsumerData;
		channel: Channel;
		appData?: ConsumerAppData;
		paused: boolean;
		producerPaused: boolean;
		score?: ConsumerScore;
		preferredLayers?: ConsumerLayers;
	}) {
		super();

		logger.debug('constructor()');

		this.#internal = internal;
		this.#data = data;
		this.#channel = channel;
		this.#paused = paused;
		this.#producerPaused = producerPaused;
		this.#score = score;
		this.#preferredLayers = preferredLayers;
		this.#appData = appData ?? ({} as ConsumerAppData);

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get id(): string {
		return this.#internal.consumerId;
	}

	get producerId(): string {
		return this.#data.producerId;
	}

	get closed(): boolean {
		return this.#closed;
	}

	get kind(): MediaKind {
		return this.#data.kind;
	}

	get rtpParameters(): RtpParameters {
		return utils.clone(this.#data.rtpParameters);
	}

	get type(): ConsumerType {
		return this.#data.type;
	}

	get paused(): boolean {
		return this.#paused;
	}

	get producerPaused(): boolean {
		return this.#producerPaused;
	}

	get priority(): number {
		return this.#priority;
	}

	get score(): ConsumerScore {
		return utils.clone(this.#score);
	}

	get preferredLayers(): ConsumerLayers | undefined {
		return utils.clone(this.#preferredLayers);
	}

	get currentLayers(): ConsumerLayers | undefined {
		return utils.clone(this.#currentLayers);
	}

	get appData(): ConsumerAppData {
		return this.#appData;
	}

	set appData(appData: ConsumerAppData) {
		this.#appData = appData;
	}

	get observer(): ConsumerObserver {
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
		this.#channel.removeAllListeners(this.#internal.consumerId);

		this.#channel
			.request('transport.closeConsumer', this.#internal.transportId, {
				consumerId: this.#internal.consumerId,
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
		this.#channel.removeAllListeners(this.#internal.consumerId);

		this.safeEmit('transportclose');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	async dump(): Promise<ConsumerDump> {
		logger.debug('dump()');

		return this.#channel.request('consumer.dump', this.#internal.consumerId);
	}

	async getStats(): Promise<
		(OutboundRtpStats | RemoteInboundRtpStats | CodecStats)[]
	> {
		logger.debug('getStats()');

		return this.#channel.request(
			'consumer.getStats',
			this.#internal.consumerId
		);
	}

	async pause(): Promise<void> {
		logger.debug('pause()');

		await this.#channel.request('consumer.pause', this.#internal.consumerId);

		const wasPaused = this.#paused;

		this.#paused = true;

		// Emit observer event.
		if (!wasPaused && !this.#producerPaused) {
			this.#observer.safeEmit('pause');
		}
	}

	async resume(): Promise<void> {
		logger.debug('resume()');

		await this.#channel.request('consumer.resume', this.#internal.consumerId);

		const wasPaused = this.#paused;

		this.#paused = false;

		// Emit observer event.
		if (wasPaused && !this.#producerPaused) {
			this.#observer.safeEmit('resume');
		}
	}

	async setPreferredLayers({
		spatialLayer,
		temporalLayer,
	}: ConsumerLayers): Promise<void> {
		logger.debug('setPreferredLayers()');

		if (typeof spatialLayer !== 'number') {
			throw new TypeError('spatialLayer must be a number');
		}
		if (temporalLayer != null && typeof temporalLayer !== 'number') {
			throw new TypeError('if given, temporalLayer must be a number');
		}

		const preferredLayers = await this.#channel.request(
			'consumer.setPreferredLayers',
			this.#internal.consumerId,
			protocolConversions.consumerLayersToJson({ spatialLayer, temporalLayer })
		);

		this.#preferredLayers = preferredLayers ?? undefined;
	}

	async setPriority(priority: number): Promise<void> {
		logger.debug('setPriority()');

		if (typeof priority !== 'number' || priority < 0) {
			throw new TypeError('priority must be a positive number');
		}

		this.#priority = await this.#channel.request(
			'consumer.setPriority',
			this.#internal.consumerId,
			{ priority: protocolConversions.toUint8(priority) }
		);
	}

	async unsetPriority(): Promise<void> {
		logger.debug('unsetPriority()');

		await this.setPriority(1);
	}

	async requestKeyFrame(): Promise<void> {
		logger.debug('requestKeyFrame()');

		await this.#channel.request(
			'consumer.requestKeyFrame',
			this.#internal.consumerId
		);
	}

	async enableTraceEvent(types: ConsumerTraceEventType[] = []): Promise<void> {
		logger.debug('enableTraceEvent()');

		if (!Array.isArray(types)) {
			throw new TypeError('types must be an array');
		}
		if (types.find(type => typeof type !== 'string')) {
			throw new TypeError('every type must be a string');
		}

		// Convert event types.
		const events: ConsumerTraceEventType[] = [];

		for (const eventType of types) {
			try {
				events.push(protocolConversions.checkConsumerTraceEventType(eventType));
			} catch (error) {
				logger.warn(`enableTraceEvent() | ignoring event: ${error}`);
			}
		}

		await this.#channel.request(
			'consumer.enableTraceEvent',
			this.#internal.consumerId,
			{ events }
		);
	}

	private handleWorkerNotifications(): void {
		this.#channel.on(
			this.#internal.consumerId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'consumer.producerClose': {
						if (this.#closed) {
							break;
						}

						this.#closed = true;

						// Remove notification subscriptions.
						this.#channel.removeAllListeners(this.#internal.consumerId);

						this.emit('@producerclose');
						this.safeEmit('producerclose');

						// Emit observer event.
						this.#observer.safeEmit('close');

						break;
					}

					case 'consumer.producerPause': {
						if (this.#producerPaused) {
							break;
						}

						this.#producerPaused = true;

						this.safeEmit('producerpause');

						// Emit observer event.
						if (!this.#paused) {
							this.#observer.safeEmit('pause');
						}

						break;
					}

					case 'consumer.producerResume': {
						if (!this.#producerPaused) {
							break;
						}

						this.#producerPaused = false;

						this.safeEmit('producerresume');

						// Emit observer event.
						if (!this.#paused) {
							this.#observer.safeEmit('resume');
						}

						break;
					}

					case 'consumer.score': {
						const score = notification.data;

						this.#score = score;

						this.safeEmit('score', score);

						// Emit observer event.
						this.#observer.safeEmit('score', score);

						break;
					}

					case 'consumer.layersChange': {
						const { layers } = notification.data;

						this.#currentLayers = layers;

						this.safeEmit('layerschange', layers);

						// Emit observer event.
						this.#observer.safeEmit('layerschange', layers);

						break;
					}

					case 'consumer.trace': {
						const trace: ConsumerTraceEventData = notification.data;

						this.safeEmit('trace', trace);

						// Emit observer event.
						this.observer.safeEmit('trace', trace);

						break;
					}

					case 'consumer.rtp': {
						if (this.#closed) {
							break;
						}

						this.safeEmit('rtp', notification.payload!);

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
