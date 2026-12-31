import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import type { ChannelNotification } from './channelTypes';
import type {
	PlainTransportDump,
	PlainTransportEvents,
	PlainTransportObserver,
	PlainTransportObserverEvents,
	PlainTransport,
} from './PlainTransportTypes';
import type { TransportTuple, Transport } from './TransportTypes';
import { TransportConstructorOptions, TransportImpl } from './Transport';
import type { SrtpParameters } from './srtpTypes';
import type {
	SctpState,
	SctpParameters,
	SctpNegotiatedCapabilities,
} from './sctpTypes';
import type { AppData } from './types';
import * as utils from './utils';
import * as protocolConversions from './protocolConversions';

type PlainTransportConstructorOptions<PlainTransportAppData> =
	TransportConstructorOptions<PlainTransportAppData> & {
		data: PlainTransportData;
	};

export type PlainTransportData = {
	rtcpMux?: boolean;
	comedia?: boolean;
	tuple: TransportTuple;
	rtcpTuple?: TransportTuple;
	sctpParameters?: SctpParameters;
	sctpState?: SctpState;
	sctpNegotiatedCapabilities?: SctpNegotiatedCapabilities;
	srtpParameters?: SrtpParameters;
};

const logger = new Logger('PlainTransport');

export class PlainTransportImpl<PlainTransportAppData extends AppData = AppData>
	extends TransportImpl<
		PlainTransportAppData,
		PlainTransportEvents,
		PlainTransportObserver
	>
	implements Transport, PlainTransport
{
	// PlainTransport data.
	readonly #data: PlainTransportData;

	constructor(
		options: PlainTransportConstructorOptions<PlainTransportAppData>
	) {
		const observer: PlainTransportObserver =
			new EnhancedEventEmitter<PlainTransportObserverEvents>();

		super(options, observer);

		logger.debug('constructor()');

		const { data } = options;

		this.#data = {
			rtcpMux: data.rtcpMux,
			comedia: data.comedia,
			tuple: data.tuple,
			rtcpTuple: data.rtcpTuple,
			sctpParameters: data.sctpParameters,
			sctpState: data.sctpState,
			srtpParameters: data.srtpParameters,
		};

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get type(): 'plain' {
		return 'plain';
	}

	override get observer(): PlainTransportObserver {
		return super.observer;
	}

	get tuple(): TransportTuple {
		return utils.clone(this.#data.tuple);
	}

	get rtcpTuple(): TransportTuple | undefined {
		return utils.clone(this.#data.rtcpTuple);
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

	async dump(): Promise<PlainTransportDump> {
		logger.debug('dump()');

		return this.channel.request(
			'transport.dump',
			this.internal.transportId
		) as Promise<PlainTransportDump>;
	}

	async connect({
		ip,
		port,
		rtcpPort,
		srtpParameters,
	}: {
		ip?: string;
		port?: number;
		rtcpPort?: number;
		srtpParameters?: SrtpParameters;
	}): Promise<void> {
		logger.debug('connect()');

		const data = await this.channel.request(
			'plainTransport.connect',
			this.internal.transportId,
			{
				ip: ip || undefined,
				port:
					typeof port === 'number'
						? protocolConversions.toUint16(port)
						: undefined,
				rtcpPort:
					typeof rtcpPort === 'number'
						? protocolConversions.toUint16(rtcpPort)
						: undefined,
				srtpParameters: srtpParameters
					? protocolConversions.srtpParametersToJson(srtpParameters)
					: undefined,
			}
		);

		// Update data.
		if (data.tuple) {
			this.#data.tuple = data.tuple;
		}

		if (data.rtcpTuple) {
			this.#data.rtcpTuple = data.rtcpTuple;
		}

		if (data.srtpParameters) {
			this.#data.srtpParameters = data.srtpParameters;
		}
	}

	private handleWorkerNotifications(): void {
		this.channel.on(
			this.internal.transportId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'plainTransport.tuple': {
						const { tuple } = notification.data;

						this.#data.tuple = tuple;

						this.safeEmit('tuple', tuple);

						// Emit observer event.
						this.observer.safeEmit('tuple', tuple);

						break;
					}

					case 'plainTransport.rtcpTuple': {
						const rtcpTuple = notification.data.tuple;

						this.#data.rtcpTuple = rtcpTuple;

						this.safeEmit('rtcptuple', rtcpTuple);

						// Emit observer event.
						this.observer.safeEmit('rtcptuple', rtcpTuple);

						break;
					}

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
