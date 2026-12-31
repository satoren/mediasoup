import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import type { ChannelNotification } from './channelTypes';
import type {
	DirectTransportDump,
	DirectTransportEvents,
	DirectTransportObserver,
	DirectTransportObserverEvents,
	DirectTransport,
} from './DirectTransportTypes';
import type { Transport } from './TransportTypes';
import { TransportConstructorOptions, TransportImpl } from './Transport';
import type { SctpParameters } from './sctpTypes';
import { UnsupportedError } from './errors';
import type { AppData } from './types';

type DirectTransportConstructorOptions<DirectTransportAppData> =
	TransportConstructorOptions<DirectTransportAppData> & {
		data: DirectTransportData;
	};

export type DirectTransportData = {
	sctpParameters?: SctpParameters;
};

const logger = new Logger('DirectTransport');

export class DirectTransportImpl<
	DirectTransportAppData extends AppData = AppData,
>
	extends TransportImpl<
		DirectTransportAppData,
		DirectTransportEvents,
		DirectTransportObserver
	>
	implements Transport, DirectTransport
{
	// DirectTransport data.
	// eslint-disable-next-line no-unused-private-class-members
	readonly #data: DirectTransportData;

	constructor(
		options: DirectTransportConstructorOptions<DirectTransportAppData>
	) {
		const observer: DirectTransportObserver =
			new EnhancedEventEmitter<DirectTransportObserverEvents>();

		super(options, observer);

		logger.debug('constructor()');

		this.#data = {
			// Nothing.
		};

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get type(): 'direct' {
		return 'direct';
	}

	override get observer(): DirectTransportObserver {
		return super.observer;
	}

	override close(): void {
		if (this.closed) {
			return;
		}

		super.close();
	}

	override routerClosed(): void {
		if (this.closed) {
			return;
		}

		super.routerClosed();
	}

	async dump(): Promise<DirectTransportDump> {
		logger.debug('dump()');

		return this.channel.request('transport.dump', this.internal.transportId);
	}

	// eslint-disable-next-line @typescript-eslint/require-await
	async connect(): Promise<void> {
		logger.debug('connect()');
	}

	// eslint-disable-next-line @typescript-eslint/no-unused-vars, @typescript-eslint/require-await
	override async setMaxIncomingBitrate(bitrate: number): Promise<void> {
		throw new UnsupportedError(
			'setMaxIncomingBitrate() not implemented in DirectTransport'
		);
	}

	// eslint-disable-next-line @typescript-eslint/no-unused-vars, @typescript-eslint/require-await
	override async setMaxOutgoingBitrate(bitrate: number): Promise<void> {
		throw new UnsupportedError(
			'setMaxOutgoingBitrate() not implemented in DirectTransport'
		);
	}

	// eslint-disable-next-line @typescript-eslint/no-unused-vars, @typescript-eslint/require-await
	override async setMinOutgoingBitrate(bitrate: number): Promise<void> {
		throw new UnsupportedError(
			'setMinOutgoingBitrate() not implemented in DirectTransport'
		);
	}

	sendRtcp(rtcpPacket: Buffer): void {
		if (!Buffer.isBuffer(rtcpPacket)) {
			throw new TypeError('rtcpPacket must be a Buffer');
		}

		this.channel.notify(
			'transport.sendRtcp',
			this.internal.transportId,
			{},
			rtcpPacket
		);
	}

	private handleWorkerNotifications(): void {
		this.channel.on(
			this.internal.transportId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'transport.trace': {
						const trace = notification.data;

						this.safeEmit('trace', trace);

						// Emit observer event.
						this.observer.safeEmit('trace', trace);

						break;
					}

					case 'directTransport.rtcp': {
						if (this.closed) {
							break;
						}

						const packet = notification.payload!;

						this.safeEmit('rtcp', packet);

						// Emit observer event.
						this.observer.safeEmit('rtcp', packet);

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
