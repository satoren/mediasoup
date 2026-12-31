import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import type { ChannelNotification } from './channelTypes';
import type {
	WebRtcTransportDump,
	WebRtcTransportEvents,
	WebRtcTransportObserver,
	WebRtcTransportObserverEvents,
	WebRtcTransport,
} from './WebRtcTransportTypes';
import type { TransportTuple, Transport } from './TransportTypes';
import { TransportConstructorOptions, TransportImpl } from './Transport';
import type {
	IceState,
	IceRole,
	IceCandidate,
	IceParameters,
} from './iceTypes';
import type { DtlsState, DtlsParameters } from './dtlsTypes';
import type {
	SctpState,
	SctpParameters,
	SctpNegotiatedCapabilities,
} from './sctpTypes';
import type { AppData } from './types';
import * as utils from './utils';
import * as protocolConversions from './protocolConversions';

type WebRtcTransportConstructorOptions<WebRtcTransportAppData> =
	TransportConstructorOptions<WebRtcTransportAppData> & {
		data: WebRtcTransportData;
	};

export type WebRtcTransportData = {
	iceRole: IceRole;
	iceParameters: IceParameters;
	iceCandidates: IceCandidate[];
	iceState: IceState;
	iceSelectedTuple?: TransportTuple;
	dtlsParameters: DtlsParameters;
	dtlsState: DtlsState;
	dtlsRemoteCert?: string;
	sctpParameters?: SctpParameters;
	sctpState?: SctpState;
	sctpNegotiatedCapabilities?: SctpNegotiatedCapabilities;
};

const logger = new Logger('WebRtcTransport');

export class WebRtcTransportImpl<
	WebRtcTransportAppData extends AppData = AppData,
>
	extends TransportImpl<
		WebRtcTransportAppData,
		WebRtcTransportEvents,
		WebRtcTransportObserver
	>
	implements Transport, WebRtcTransport
{
	// WebRtcTransport data.
	readonly #data: WebRtcTransportData;

	constructor(
		options: WebRtcTransportConstructorOptions<WebRtcTransportAppData>
	) {
		const observer: WebRtcTransportObserver =
			new EnhancedEventEmitter<WebRtcTransportObserverEvents>();

		super(options, observer);

		logger.debug('constructor()');

		const { data } = options;

		this.#data = {
			iceRole: data.iceRole,
			iceParameters: data.iceParameters,
			iceCandidates: data.iceCandidates,
			iceState: data.iceState,
			iceSelectedTuple: data.iceSelectedTuple,
			dtlsParameters: data.dtlsParameters,
			dtlsState: data.dtlsState,
			dtlsRemoteCert: data.dtlsRemoteCert,
			sctpParameters: data.sctpParameters,
			sctpState: data.sctpState,
		};

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get type(): 'webrtc' {
		return 'webrtc';
	}

	override get observer(): WebRtcTransportObserver {
		return super.observer;
	}

	get iceRole(): IceRole {
		return this.#data.iceRole;
	}

	get iceParameters(): IceParameters {
		return this.#data.iceParameters;
	}

	get iceCandidates(): IceCandidate[] {
		return utils.clone(this.#data.iceCandidates);
	}

	get iceState(): IceState {
		return this.#data.iceState;
	}

	get iceSelectedTuple(): TransportTuple | undefined {
		return utils.clone(this.#data.iceSelectedTuple);
	}

	get dtlsParameters(): DtlsParameters {
		return utils.clone(this.#data.dtlsParameters);
	}

	get dtlsState(): DtlsState {
		return this.#data.dtlsState;
	}

	get dtlsRemoteCert(): string | undefined {
		return this.#data.dtlsRemoteCert;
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

	override close(): void {
		if (this.closed) {
			return;
		}

		this.#data.iceState = 'closed';
		this.#data.iceSelectedTuple = undefined;
		this.#data.dtlsState = 'closed';

		if (this.#data.sctpState) {
			this.#data.sctpState = 'closed';
		}

		super.close();
	}

	override routerClosed(): void {
		if (this.closed) {
			return;
		}

		this.#data.iceState = 'closed';
		this.#data.iceSelectedTuple = undefined;
		this.#data.dtlsState = 'closed';

		if (this.#data.sctpState) {
			this.#data.sctpState = 'closed';
		}

		super.routerClosed();
	}

	override listenServerClosed(): void {
		if (this.closed) {
			return;
		}

		this.#data.iceState = 'closed';
		this.#data.iceSelectedTuple = undefined;
		this.#data.dtlsState = 'closed';

		if (this.#data.sctpState) {
			this.#data.sctpState = 'closed';
		}

		super.listenServerClosed();
	}

	async dump(): Promise<WebRtcTransportDump> {
		logger.debug('dump()');

		return this.channel.request(
			'transport.dump',
			this.internal.transportId
		) as Promise<WebRtcTransportDump>;
	}

	async connect({
		dtlsParameters,
	}: {
		dtlsParameters: DtlsParameters;
	}): Promise<void> {
		logger.debug('connect()');

		const { dtlsLocalRole } = await this.channel.request(
			'webRtcTransport.connect',
			this.internal.transportId,
			{
				// This can throw.
				dtlsParameters:
					protocolConversions.dtlsParametersToJson(dtlsParameters),
			}
		);

		// Update data.
		this.#data.dtlsParameters.role = dtlsLocalRole;
	}

	async restartIce(): Promise<IceParameters> {
		logger.debug('restartIce()');

		const iceParameters = await this.channel.request(
			'webRtcTransport.restartIce',
			this.internal.transportId
		);

		this.#data.iceParameters = iceParameters;

		return iceParameters;
	}

	private handleWorkerNotifications(): void {
		this.channel.on(
			this.internal.transportId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'webRtcTransport.iceStateChange': {
						const { iceState } = notification.data;

						this.#data.iceState = iceState;

						this.safeEmit('icestatechange', iceState);

						// Emit observer event.
						this.observer.safeEmit('icestatechange', iceState);

						break;
					}

					case 'webRtcTransport.iceSelectedTupleChange': {
						const iceSelectedTuple = notification.data.tuple;

						this.#data.iceSelectedTuple = iceSelectedTuple;

						this.safeEmit('iceselectedtuplechange', iceSelectedTuple);

						// Emit observer event.
						this.observer.safeEmit('iceselectedtuplechange', iceSelectedTuple);

						break;
					}

					case 'webRtcTransport.dtlsStateChange': {
						const { dtlsState, remoteCert } = notification.data;

						this.#data.dtlsState = dtlsState;

						if (dtlsState === 'connected') {
							this.#data.dtlsRemoteCert = remoteCert;
						}

						this.safeEmit('dtlsstatechange', dtlsState);

						// Emit observer event.
						this.observer.safeEmit('dtlsstatechange', dtlsState);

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
