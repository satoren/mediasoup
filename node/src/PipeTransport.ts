import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import type { ChannelNotification } from './channelTypes';
import type {
	PipeConsumerOptions,
	PipeTransportDump,
	PipeTransportEvents,
	PipeTransportObserver,
	PipeTransportObserverEvents,
	PipeTransport,
} from './PipeTransportTypes';
import type { TransportTuple, Transport } from './TransportTypes';
import { TransportConstructorOptions, TransportImpl } from './Transport';
import type { ConsumerType, Consumer } from './ConsumerTypes';
import { ConsumerImpl } from './Consumer';
import type { SrtpParameters } from './srtpTypes';
import type {
	SctpState,
	SctpParameters,
	SctpNegotiatedCapabilities,
} from './sctpTypes';
import { NotFoundError } from './errors';
import type { AppData } from './types';
import * as utils from './utils';
import { generateUUIDv4 } from './utils';
import * as ortc from './ortc';
import * as protocolConversions from './protocolConversions';

type PipeTransportConstructorOptions<PipeTransportAppData> =
	TransportConstructorOptions<PipeTransportAppData> & {
		data: PipeTransportData;
	};

export type PipeTransportData = {
	tuple: TransportTuple;
	sctpParameters?: SctpParameters;
	sctpState?: SctpState;
	sctpNegotiatedCapabilities?: SctpNegotiatedCapabilities;
	rtx: boolean;
	srtpParameters?: SrtpParameters;
};

const logger = new Logger('PipeTransport');

export class PipeTransportImpl<PipeTransportAppData extends AppData = AppData>
	extends TransportImpl<
		PipeTransportAppData,
		PipeTransportEvents,
		PipeTransportObserver
	>
	implements Transport, PipeTransport
{
	// PipeTransport data.
	readonly #data: PipeTransportData;

	constructor(options: PipeTransportConstructorOptions<PipeTransportAppData>) {
		const observer: PipeTransportObserver =
			new EnhancedEventEmitter<PipeTransportObserverEvents>();

		super(options, observer);

		logger.debug('constructor()');

		const { data } = options;

		this.#data = {
			tuple: data.tuple,
			sctpParameters: data.sctpParameters,
			sctpState: data.sctpState,
			rtx: data.rtx,
			srtpParameters: data.srtpParameters,
		};

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get type(): 'pipe' {
		return 'pipe';
	}

	override get observer(): PipeTransportObserver {
		return super.observer;
	}

	get tuple(): TransportTuple {
		return utils.clone(this.#data.tuple);
	}

	get sctpParameters(): SctpParameters | undefined {
		return utils.clone(this.#data.sctpParameters);
	}

	get sctpState(): SctpState | undefined {
		return this.#data.sctpState;
	}

	get sctpNegotiatedCapabilities(): SctpNegotiatedCapabilities | undefined {
		return utils.clone(this.#data.sctpNegotiatedCapabilities);
	}

	get srtpParameters(): SrtpParameters | undefined {
		return utils.clone(this.#data.srtpParameters);
	}

	override close(): void {
		if (this.closed) {
			return;
		}

		if (this.#data.sctpState) {
			this.#data.sctpState = 'closed';
		}

		super.close();
	}

	override routerClosed(): void {
		if (this.closed) {
			return;
		}

		if (this.#data.sctpState) {
			this.#data.sctpState = 'closed';
		}

		super.routerClosed();
	}

	async dump(): Promise<PipeTransportDump> {
		logger.debug('dump()');

		return this.channel.request(
			'transport.dump',
			this.internal.transportId
		) as Promise<PipeTransportDump>;
	}

	async connect({
		ip,
		port,
		srtpParameters,
	}: {
		ip: string;
		port: number;
		srtpParameters?: SrtpParameters;
	}): Promise<void> {
		logger.debug('connect()');

		const { tuple } = await this.channel.request(
			'pipeTransport.connect',
			this.internal.transportId,
			{
				ip: ip || undefined,
				port:
					typeof port === 'number'
						? protocolConversions.toUint16(port)
						: undefined,
				srtpParameters: srtpParameters
					? protocolConversions.srtpParametersToJson(srtpParameters)
					: undefined,
			}
		);

		// Update data.
		this.#data.tuple = tuple;
	}

	override async consume<ConsumerAppData extends AppData = AppData>({
		producerId,
		appData,
	}: PipeConsumerOptions<ConsumerAppData>): Promise<Consumer<ConsumerAppData>> {
		logger.debug('consume()');

		if (!producerId || typeof producerId !== 'string') {
			throw new TypeError('missing producerId');
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		const producer = this.getProducerById(producerId);

		if (!producer) {
			throw new NotFoundError(`Producer with id "${producerId}" not found`);
		}

		// This may throw.
		const rtpParameters = ortc.getPipeConsumerRtpParameters({
			consumableRtpParameters: producer.consumableRtpParameters,
			enableRtx: this.#data.rtx,
		});

		const consumerId = generateUUIDv4();

		const { paused, producerPaused, score } = await this.channel.request(
			'transport.consume',
			this.internal.transportId,
			{
				consumerId,
				producerId: producer.id,
				kind: producer.kind,
				rtpParameters: protocolConversions.rtpParametersToJson(rtpParameters),
				type: 'pipe',
				consumableRtpEncodings: protocolConversions.rtpEncodingParametersToJson(
					producer.consumableRtpParameters.encodings
				),
				paused: false,
				ignoreDtx: false,
			}
		);

		const data = {
			producerId,
			kind: producer.kind,
			rtpParameters,
			type: 'pipe' as ConsumerType,
		};

		const consumer: Consumer<ConsumerAppData> = new ConsumerImpl({
			internal: {
				...this.internal,
				consumerId,
			},
			data,
			channel: this.channel,
			appData,
			paused,
			producerPaused,
			score,
		});

		this.consumers.set(consumer.id, consumer);
		consumer.on('@close', () => this.consumers.delete(consumer.id));
		consumer.on('@producerclose', () => this.consumers.delete(consumer.id));

		// Emit observer event.
		this.observer.safeEmit('newconsumer', consumer);

		return consumer;
	}

	private handleWorkerNotifications(): void {
		this.channel.on(
			this.internal.transportId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'transport.sctpStateChange': {
						const { sctpState } = notification.data;

						this.#data.sctpState = sctpState;

						this.safeEmit('sctpstatechange', sctpState);

						// Emit observer event.
						this.observer.safeEmit('sctpstatechange', sctpState);

						break;
					}

					case 'transport.sctpNegotiatedCapabilities': {
						const sctpNegotiatedCapabilities =
							notification.data.negotiatedCapabilities;

						this.#data.sctpNegotiatedCapabilities = sctpNegotiatedCapabilities;

						super.handleSctpNegotiatedCapabilities(sctpNegotiatedCapabilities);

						break;
					}

					case 'transport.trace': {
						const trace = notification.data;

						this.safeEmit('trace', trace);

						// Emit observer event.
						this.observer.safeEmit('trace', trace);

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
