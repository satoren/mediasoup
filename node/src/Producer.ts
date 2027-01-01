import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import { Channel } from './Channel';
import type { ChannelNotification } from './channelTypes';
import type {
	ProducerType,
	ProducerScore,
	ProducerLayers,
	ProducerDump,
	ProducerTraceEventType,
	ProducerTraceEventData,
	ProducerEvents,
	ProducerObserver,
	ProducerObserverEvents,
	Producer,
} from './ProducerTypes';
import type { TransportInternal } from './Transport';
import type { MediaKind, RtpParameters } from './rtpTypes';
import type {
	InboundRtpStats,
	RemoteOutboundRtpStats,
	CodecStats,
} from './statsTypes';
import type { AppData } from './types';
import * as utils from './utils';
import * as protocolConversions from './protocolConversions';

type ProducerInternal = TransportInternal & {
	producerId: string;
};

const logger = new Logger('Producer');

type ProducerData = {
	kind: MediaKind;
	rtpParameters: RtpParameters;
	type: ProducerType;
	consumableRtpParameters: RtpParameters;
};

export class ProducerImpl<ProducerAppData extends AppData = AppData>
	extends EnhancedEventEmitter<ProducerEvents>
	implements Producer
{
	// Internal data.
	readonly #internal: ProducerInternal;

	// Producer data.
	readonly #data: ProducerData;

	// Channel instance.
	readonly #channel: Channel;

	// Closed flag.
	#closed = false;

	// Paused flag.
	#paused = false;

	// Custom app data.
	#appData: ProducerAppData;

	// Current score.
	#score: ProducerScore[] = [];

	// Layers wanted by the Consumers.
	#wantedLayers?: ProducerLayers;

	// Observer instance.
	readonly #observer: ProducerObserver =
		new EnhancedEventEmitter<ProducerObserverEvents>();

	constructor({
		internal,
		data,
		channel,
		appData,
		paused,
		wantedLayers,
	}: {
		internal: ProducerInternal;
		data: ProducerData;
		channel: Channel;
		appData?: ProducerAppData;
		paused: boolean;
		wantedLayers?: ProducerLayers;
	}) {
		super();

		logger.debug('constructor()');

		this.#internal = internal;
		this.#data = data;
		this.#channel = channel;
		this.#paused = paused;
		this.#wantedLayers = wantedLayers;
		this.#appData = appData ?? ({} as ProducerAppData);

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get id(): string {
		return this.#internal.producerId;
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

	get type(): ProducerType {
		return this.#data.type;
	}

	get consumableRtpParameters(): RtpParameters {
		return utils.clone(this.#data.consumableRtpParameters);
	}

	get paused(): boolean {
		return this.#paused;
	}

	get score(): ProducerScore[] {
		return utils.clone(this.#score);
	}

	get wantedLayers(): ProducerLayers | undefined {
		return utils.clone(this.#wantedLayers);
	}

	get appData(): ProducerAppData {
		return this.#appData;
	}

	set appData(appData: ProducerAppData) {
		this.#appData = appData;
	}

	get observer(): ProducerObserver {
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
		this.#channel.removeAllListeners(this.#internal.producerId);

		this.#channel
			.request('transport.closeProducer', this.#internal.transportId, {
				producerId: this.#internal.producerId,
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
		this.#channel.removeAllListeners(this.#internal.producerId);

		this.safeEmit('transportclose');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	async dump(): Promise<ProducerDump> {
		logger.debug('dump()');

		return this.#channel.request('producer.dump', this.#internal.producerId);
	}

	async getStats(): Promise<
		(InboundRtpStats | RemoteOutboundRtpStats | CodecStats)[]
	> {
		logger.debug('getStats()');

		return this.#channel.request(
			'producer.getStats',
			this.#internal.producerId
		);
	}

	async pause(): Promise<void> {
		logger.debug('pause()');

		await this.#channel.request('producer.pause', this.#internal.producerId);

		const wasPaused = this.#paused;

		this.#paused = true;

		// Emit observer event.
		if (!wasPaused) {
			this.#observer.safeEmit('pause');
		}
	}

	async resume(): Promise<void> {
		logger.debug('resume()');

		await this.#channel.request('producer.resume', this.#internal.producerId);

		const wasPaused = this.#paused;

		this.#paused = false;

		// Emit observer event.
		if (wasPaused) {
			this.#observer.safeEmit('resume');
		}
	}

	async enableTraceEvent(types: ProducerTraceEventType[] = []): Promise<void> {
		logger.debug('enableTraceEvent()');

		if (!Array.isArray(types)) {
			throw new TypeError('types must be an array');
		}
		if (types.find(type => typeof type !== 'string')) {
			throw new TypeError('every type must be a string');
		}

		// Convert event types.
		const events: ProducerTraceEventType[] = [];

		for (const eventType of types) {
			try {
				events.push(protocolConversions.checkProducerTraceEventType(eventType));
			} catch (error) {
				logger.warn(`enableTraceEvent() | ignoring event: ${error}`);
			}
		}

		await this.#channel.request(
			'producer.enableTraceEvent',
			this.#internal.producerId,
			{ events }
		);
	}

	send(rtpPacket: Buffer): void {
		if (!Buffer.isBuffer(rtpPacket)) {
			throw new TypeError('rtpPacket must be a Buffer');
		}

		this.#channel.notify(
			'producer.send',
			this.#internal.producerId,
			{},
			rtpPacket
		);
	}

	private handleWorkerNotifications(): void {
		this.#channel.on(
			this.#internal.producerId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'producer.score': {
						const score: ProducerScore[] = notification.data.scores.map(
							producerScore => ({
								...producerScore,
								rid: producerScore.rid ?? undefined,
							})
						);

						this.#score = score;

						this.safeEmit('score', score);

						// Emit observer event.
						this.#observer.safeEmit('score', score);

						break;
					}

					case 'producer.videoOrientationChange': {
						const videoOrientation = notification.data;

						this.safeEmit('videoorientationchange', videoOrientation);

						// Emit observer event.
						this.#observer.safeEmit('videoorientationchange', videoOrientation);

						break;
					}

					case 'producer.wantedLayersChange': {
						const layers: ProducerLayers | undefined = notification.data.layers;

						this.#wantedLayers = layers;

						this.safeEmit('wantedlayerschange', layers);

						// Emit observer event.
						this.#observer.safeEmit('wantedlayerschange', layers);

						break;
					}

					case 'producer.trace': {
						const trace: ProducerTraceEventData = notification.data;

						this.safeEmit('trace', trace);

						// Emit observer event.
						this.#observer.safeEmit('trace', trace);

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
