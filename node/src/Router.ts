import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import type { Channel } from './Channel';
import type {
	PipeToRouterOptions,
	PipeToRouterResult,
	PipeTransportPair,
	RouterDump,
	RouterEvents,
	RouterObserver,
	RouterObserverEvents,
	Router,
} from './RouterTypes';
import type { Transport } from './TransportTypes';
import type {
	WebRtcTransportOptions,
	WebRtcTransport,
} from './WebRtcTransportTypes';
import { WebRtcTransportImpl } from './WebRtcTransport';
import type {
	PlainTransportOptions,
	PlainTransport,
} from './PlainTransportTypes';
import { PlainTransportImpl } from './PlainTransport';
import type { PipeTransportOptions, PipeTransport } from './PipeTransportTypes';
import { PipeTransportImpl } from './PipeTransport';
import type {
	DirectTransportOptions,
	DirectTransport,
} from './DirectTransportTypes';
import { DirectTransportImpl } from './DirectTransport';
import type { Producer } from './ProducerTypes';
import type { Consumer } from './ConsumerTypes';
import type { DataProducer } from './DataProducerTypes';
import type { DataConsumer } from './DataConsumerTypes';
import type { RtpObserver } from './RtpObserverTypes';
import type {
	ActiveSpeakerObserverOptions,
	ActiveSpeakerObserver,
} from './ActiveSpeakerObserverTypes';
import { ActiveSpeakerObserverImpl } from './ActiveSpeakerObserver';
import type {
	AudioLevelObserverOptions,
	AudioLevelObserver,
} from './AudioLevelObserverTypes';
import { AudioLevelObserverImpl } from './AudioLevelObserver';
import type { RouterRtpCodecCapability, RtpCapabilities } from './rtpTypes';
import { NotFoundError } from './errors';
import type { AppData } from './types';
import * as utils from './utils';
import * as ortc from './ortc';
import * as protocolConversions from './protocolConversions';

export type RouterInternal = {
	routerId: string;
};

type RouterData = {
	rtpCapabilities: RtpCapabilities;
};

const logger = new Logger('Router');

export class RouterImpl<RouterAppData extends AppData = AppData>
	extends EnhancedEventEmitter<RouterEvents>
	implements Router
{
	// Internal data.
	readonly #internal: RouterInternal;

	// Router data.
	readonly #data: RouterData;

	// Channel instance.
	readonly #channel: Channel;

	// Closed flag.
	#closed = false;

	// Custom app data.
	#appData: RouterAppData;

	// Transports map.
	readonly #transports: Map<string, Transport> = new Map();

	// Producers map.
	readonly #producers: Map<string, Producer> = new Map();

	// RtpObservers map.
	readonly #rtpObservers: Map<string, RtpObserver> = new Map();

	// DataProducers map.
	readonly #dataProducers: Map<string, DataProducer> = new Map();

	// Map of PipeTransport pair Promises indexed by the id of the Router in
	// which pipeToRouter() was called.
	readonly #mapRouterPairPipeTransportPairPromise: Map<
		string,
		Promise<PipeTransportPair>
	> = new Map();

	// Observer instance.
	readonly #observer: RouterObserver =
		new EnhancedEventEmitter<RouterObserverEvents>();

	constructor({
		internal,
		data,
		channel,
		appData,
	}: {
		internal: RouterInternal;
		data: RouterData;
		channel: Channel;
		appData?: RouterAppData;
	}) {
		super();

		logger.debug('constructor()');

		this.#internal = internal;
		this.#data = data;
		this.#channel = channel;
		this.#appData = appData ?? ({} as RouterAppData);

		this.handleListenerError();
	}

	get id(): string {
		return this.#internal.routerId;
	}

	get closed(): boolean {
		return this.#closed;
	}

	get rtpCapabilities(): RtpCapabilities {
		return utils.clone(this.#data.rtpCapabilities);
	}

	get appData(): RouterAppData {
		return this.#appData;
	}

	set appData(appData: RouterAppData) {
		this.#appData = appData;
	}

	get observer(): RouterObserver {
		return this.#observer;
	}

	/**
	 * Just for testing purposes.
	 *
	 * @private
	 */
	get transportsForTesting(): Map<string, Transport> {
		return this.#transports;
	}

	/**
	 * Just for testing purposes.
	 *
	 * @private
	 */
	get producersForTesting(): Map<string, Producer> {
		return this.#producers;
	}

	/**
	 * Just for testing purposes.
	 *
	 * @private
	 */
	get dataProducersForTesting(): Map<string, DataProducer> {
		return this.#dataProducers;
	}

	close(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('close()');

		this.#closed = true;

		this.#channel
			.request('worker.closeRouter', '', { routerId: this.#internal.routerId })
			.catch(() => {});

		// Close every Transport.
		for (const transport of this.#transports.values()) {
			transport.routerClosed();
		}
		this.#transports.clear();

		// Clear the Producers map.
		this.#producers.clear();

		// Close every RtpObserver.
		for (const rtpObserver of this.#rtpObservers.values()) {
			rtpObserver.routerClosed();
		}
		this.#rtpObservers.clear();

		// Clear the DataProducers map.
		this.#dataProducers.clear();

		this.emit('@close');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	workerClosed(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('workerClosed()');

		this.#closed = true;

		// Close every Transport.
		for (const transport of this.#transports.values()) {
			transport.routerClosed();
		}
		this.#transports.clear();

		// Clear the Producers map.
		this.#producers.clear();

		// Close every RtpObserver.
		for (const rtpObserver of this.#rtpObservers.values()) {
			rtpObserver.routerClosed();
		}
		this.#rtpObservers.clear();

		// Clear the DataProducers map.
		this.#dataProducers.clear();

		this.safeEmit('workerclose');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	async dump(): Promise<RouterDump> {
		logger.debug('dump()');

		// Send the request and wait for the response.
		return this.#channel.request('router.dump', this.#internal.routerId);
	}

	async createWebRtcTransport<
		WebRtcTransportAppData extends AppData = AppData,
	>({
		webRtcServer,
		listenInfos,
		enableUdp,
		enableTcp,
		preferUdp = false,
		preferTcp = false,
		enableBwe = true,
		initialAvailableOutgoingBitrate,
		maxIncomingBitrate,
		maxOutgoingBitrate,
		minOutgoingBitrate,
		enableL4s = false,
		enableSctp = false,
		maxSendMessageSize = 262144,
		maxReceiveMessageSize = 262144,
		sctpSendBufferSize = 2000000,
		sctpPerStreamSendQueueLimit = 2000000,
		sctpMaxReceiverWindowBufferSize = 5242880,
		sctpDefaultStreamBufferedAmountLowThreshold = 1024,
		sctpZeroChecksum = 'sctp-over-dtls',
		iceConsentTimeout = 30,
		appData,
	}: WebRtcTransportOptions<WebRtcTransportAppData>): Promise<
		WebRtcTransport<WebRtcTransportAppData>
	> {
		logger.debug('createWebRtcTransport()');

		if (!webRtcServer && !Array.isArray(listenInfos)) {
			throw new TypeError(
				'missing webRtcServer and listenInfos (one of them is mandatory)'
			);
		} else if (webRtcServer && listenInfos) {
			throw new TypeError(
				'only one of webRtcServer and listenInfos must be given'
			);
		} else if (
			initialAvailableOutgoingBitrate !== undefined &&
			!utils.isSafeUnsignedInteger(initialAvailableOutgoingBitrate)
		) {
			throw new TypeError(
				'if given, initialAvailableOutgoingBitrate must be an unsigned integer'
			);
		} else if (
			maxIncomingBitrate !== undefined &&
			!utils.isSafeUnsignedInteger(maxIncomingBitrate)
		) {
			throw new TypeError(
				'if given, maxIncomingBitrate must be an unsigned integer'
			);
		} else if (
			maxOutgoingBitrate !== undefined &&
			!utils.isSafeUnsignedInteger(maxOutgoingBitrate)
		) {
			throw new TypeError(
				'if given, maxOutgoingBitrate must be an unsigned integer'
			);
		} else if (
			minOutgoingBitrate !== undefined &&
			!utils.isSafeUnsignedInteger(minOutgoingBitrate)
		) {
			throw new TypeError(
				'if given, minOutgoingBitrate must be an unsigned integer'
			);
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		// If webRtcServer is given, then do not force default values for enableUdp
		// and enableTcp. Otherwise set them if unset.
		if (webRtcServer) {
			enableUdp ??= true;
			enableTcp ??= true;
		} else {
			enableUdp ??= true;
			enableTcp ??= false;
		}

		const transportId = utils.generateUUIDv4();

		const webRtcTransportData = await this.#channel.request(
			'router.createWebRtcTransport',
			this.#internal.routerId,
			{
				transportId,
				base: {
					enableBwe: Boolean(enableBwe),
					initialAvailableOutgoingBitrate,
					maxIncomingBitrate,
					maxOutgoingBitrate,
					minOutgoingBitrate,
					enableL4s: Boolean(enableL4s),
					enableSctp: Boolean(enableSctp),
					maxSendMessageSize: protocolConversions.toUint32(maxSendMessageSize),
					maxReceiveMessageSize: protocolConversions.toUint32(
						maxReceiveMessageSize
					),
					sctpSendBufferSize: protocolConversions.toUint32(sctpSendBufferSize),
					sctpPerStreamSendQueueLimit: protocolConversions.toUint32(
						sctpPerStreamSendQueueLimit
					),
					sctpMaxReceiverWindowBufferSize: protocolConversions.toUint32(
						sctpMaxReceiverWindowBufferSize
					),
					sctpDefaultStreamBufferedAmountLowThreshold:
						protocolConversions.toUint32(
							sctpDefaultStreamBufferedAmountLowThreshold
						),
					sctpZeroChecksum:
						protocolConversions.checkSctpZeroChecksum(sctpZeroChecksum),
					isDataChannel: true,
				},
				listen: webRtcServer
					? { server: { webRtcServerId: webRtcServer.id } }
					: {
							individual: {
								listenInfos: listenInfos!.map(
									protocolConversions.listenInfoToJson
								),
							},
						},
				enableUdp: Boolean(enableUdp),
				enableTcp: Boolean(enableTcp),
				preferUdp: Boolean(preferUdp),
				preferTcp: Boolean(preferTcp),
				iceConsentTimeout: protocolConversions.toUint8(iceConsentTimeout),
			}
		);

		const transport: WebRtcTransport<WebRtcTransportAppData> =
			new WebRtcTransportImpl({
				internal: {
					...this.#internal,
					transportId: transportId,
				},
				data: webRtcTransportData,
				channel: this.#channel,
				appData,
				enableBwe,
				getRouterRtpCapabilities: (): RtpCapabilities =>
					this.#data.rtpCapabilities,
				getProducerById: (producerId: string): Producer | undefined =>
					this.#producers.get(producerId),
				getDataProducerById: (
					dataProducerId: string
				): DataProducer | undefined => this.#dataProducers.get(dataProducerId),
			});

		this.#transports.set(transport.id, transport);
		transport.on('@close', () => this.#transports.delete(transport.id));
		transport.on('@listenserverclose', () =>
			this.#transports.delete(transport.id)
		);
		transport.on('@newproducer', (producer: Producer) =>
			this.#producers.set(producer.id, producer)
		);
		transport.on('@producerclose', (producer: Producer) =>
			this.#producers.delete(producer.id)
		);
		transport.on('@newdataproducer', (dataProducer: DataProducer) =>
			this.#dataProducers.set(dataProducer.id, dataProducer)
		);
		transport.on('@dataproducerclose', (dataProducer: DataProducer) =>
			this.#dataProducers.delete(dataProducer.id)
		);

		// Emit observer event.
		this.#observer.safeEmit('newtransport', transport);

		if (webRtcServer) {
			webRtcServer.handleWebRtcTransport(transport);
		}

		return transport;
	}

	async createPlainTransport<PlainTransportAppData extends AppData = AppData>({
		listenInfo,
		rtcpListenInfo,
		comedia = false,
		enableBwe = true,
		initialAvailableOutgoingBitrate,
		maxIncomingBitrate,
		maxOutgoingBitrate,
		minOutgoingBitrate,
		enableL4s = false,
		enableSctp = false,
		maxSendMessageSize = 262144,
		maxReceiveMessageSize = 262144,
		sctpSendBufferSize = 2000000,
		sctpPerStreamSendQueueLimit = 2000000,
		sctpMaxReceiverWindowBufferSize = 5242880,
		sctpDefaultStreamBufferedAmountLowThreshold = 1024,
		sctpZeroChecksum = 'none',
		enableSrtp = false,
		srtpCryptoSuite = 'AES_CM_128_HMAC_SHA1_80',
		appData,
	}: PlainTransportOptions<PlainTransportAppData>): Promise<
		PlainTransport<PlainTransportAppData>
	> {
		logger.debug('createPlainTransport()');

		if (!listenInfo) {
			throw new TypeError('missing listenInfo');
		} else if (
			initialAvailableOutgoingBitrate !== undefined &&
			!utils.isSafeUnsignedInteger(initialAvailableOutgoingBitrate)
		) {
			throw new TypeError(
				'if given, initialAvailableOutgoingBitrate must be an unsigned integer'
			);
		} else if (
			maxIncomingBitrate !== undefined &&
			!utils.isSafeUnsignedInteger(maxIncomingBitrate)
		) {
			throw new TypeError(
				'if given, maxIncomingBitrate must be an unsigned integer'
			);
		} else if (
			maxOutgoingBitrate !== undefined &&
			!utils.isSafeUnsignedInteger(maxOutgoingBitrate)
		) {
			throw new TypeError(
				'if given, maxOutgoingBitrate must be an unsigned integer'
			);
		} else if (
			minOutgoingBitrate !== undefined &&
			!utils.isSafeUnsignedInteger(minOutgoingBitrate)
		) {
			throw new TypeError(
				'if given, minOutgoingBitrate must be an unsigned integer'
			);
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		const transportId = utils.generateUUIDv4();

		const plainTransportData = await this.#channel.request(
			'router.createPlainTransport',
			this.#internal.routerId,
			{
				transportId,
				base: {
					enableBwe: Boolean(enableBwe),
					initialAvailableOutgoingBitrate,
					maxIncomingBitrate,
					maxOutgoingBitrate,
					minOutgoingBitrate,
					enableL4s: Boolean(enableL4s),
					enableSctp: Boolean(enableSctp),
					maxSendMessageSize: protocolConversions.toUint32(maxSendMessageSize),
					maxReceiveMessageSize: protocolConversions.toUint32(
						maxReceiveMessageSize
					),
					sctpSendBufferSize: protocolConversions.toUint32(sctpSendBufferSize),
					sctpPerStreamSendQueueLimit: protocolConversions.toUint32(
						sctpPerStreamSendQueueLimit
					),
					sctpMaxReceiverWindowBufferSize: protocolConversions.toUint32(
						sctpMaxReceiverWindowBufferSize
					),
					sctpDefaultStreamBufferedAmountLowThreshold:
						protocolConversions.toUint32(
							sctpDefaultStreamBufferedAmountLowThreshold
						),
					sctpZeroChecksum:
						protocolConversions.checkSctpZeroChecksum(sctpZeroChecksum),
				},
				listenInfo: protocolConversions.listenInfoToJson(listenInfo),
				rtcpListenInfo: rtcpListenInfo
					? protocolConversions.listenInfoToJson(rtcpListenInfo)
					: undefined,
				comedia: Boolean(comedia),
				enableSrtp: Boolean(enableSrtp),
				srtpCryptoSuite:
					protocolConversions.checkSrtpCryptoSuite(srtpCryptoSuite),
			}
		);

		const transport: PlainTransport<PlainTransportAppData> =
			new PlainTransportImpl({
				internal: {
					...this.#internal,
					transportId: transportId,
				},
				data: plainTransportData,
				channel: this.#channel,
				appData,
				enableBwe,
				getRouterRtpCapabilities: (): RtpCapabilities =>
					this.#data.rtpCapabilities,
				getProducerById: (producerId: string): Producer | undefined =>
					this.#producers.get(producerId),
				getDataProducerById: (
					dataProducerId: string
				): DataProducer | undefined => this.#dataProducers.get(dataProducerId),
			});

		this.#transports.set(transport.id, transport);
		transport.on('@close', () => this.#transports.delete(transport.id));
		transport.on('@listenserverclose', () =>
			this.#transports.delete(transport.id)
		);
		transport.on('@newproducer', (producer: Producer) =>
			this.#producers.set(producer.id, producer)
		);
		transport.on('@producerclose', (producer: Producer) =>
			this.#producers.delete(producer.id)
		);
		transport.on('@newdataproducer', (dataProducer: DataProducer) =>
			this.#dataProducers.set(dataProducer.id, dataProducer)
		);
		transport.on('@dataproducerclose', (dataProducer: DataProducer) =>
			this.#dataProducers.delete(dataProducer.id)
		);

		// Emit observer event.
		this.#observer.safeEmit('newtransport', transport);

		return transport;
	}

	async createPipeTransport<PipeTransportAppData extends AppData = AppData>({
		listenInfo,
		enableSctp = false,
		maxSendMessageSize = 262144,
		maxReceiveMessageSize = 262144,
		sctpSendBufferSize = 2000000,
		sctpPerStreamSendQueueLimit = 2000000,
		sctpMaxReceiverWindowBufferSize = 5242880,
		sctpDefaultStreamBufferedAmountLowThreshold = 1024,
		sctpZeroChecksum = 'none',
		enableRtx = false,
		enableSrtp = false,
		appData,
	}: PipeTransportOptions<PipeTransportAppData>): Promise<
		PipeTransport<PipeTransportAppData>
	> {
		logger.debug('createPipeTransport()');

		if (!listenInfo) {
			throw new TypeError('missing listenInfo');
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		const transportId = utils.generateUUIDv4();

		const pipeTransportData = await this.#channel.request(
			'router.createPipeTransport',
			this.#internal.routerId,
			{
				transportId,
				base: {
					enableBwe: false,
					enableSctp: Boolean(enableSctp),
					maxSendMessageSize: protocolConversions.toUint32(maxSendMessageSize),
					maxReceiveMessageSize: protocolConversions.toUint32(
						maxReceiveMessageSize
					),
					sctpSendBufferSize: protocolConversions.toUint32(sctpSendBufferSize),
					sctpPerStreamSendQueueLimit: protocolConversions.toUint32(
						sctpPerStreamSendQueueLimit
					),
					sctpMaxReceiverWindowBufferSize: protocolConversions.toUint32(
						sctpMaxReceiverWindowBufferSize
					),
					sctpDefaultStreamBufferedAmountLowThreshold:
						protocolConversions.toUint32(
							sctpDefaultStreamBufferedAmountLowThreshold
						),
					sctpZeroChecksum:
						protocolConversions.checkSctpZeroChecksum(sctpZeroChecksum),
				},
				listenInfo: protocolConversions.listenInfoToJson(listenInfo),
				enableRtx: Boolean(enableRtx),
				enableSrtp: Boolean(enableSrtp),
			}
		);

		const transport: PipeTransport<PipeTransportAppData> =
			new PipeTransportImpl({
				internal: {
					...this.#internal,
					transportId,
				},
				data: pipeTransportData,
				channel: this.#channel,
				appData,
				enableBwe: false,
				getRouterRtpCapabilities: (): RtpCapabilities =>
					this.#data.rtpCapabilities,
				getProducerById: (producerId: string): Producer | undefined =>
					this.#producers.get(producerId),
				getDataProducerById: (
					dataProducerId: string
				): DataProducer | undefined => this.#dataProducers.get(dataProducerId),
			});

		this.#transports.set(transport.id, transport);
		transport.on('@close', () => this.#transports.delete(transport.id));
		transport.on('@listenserverclose', () =>
			this.#transports.delete(transport.id)
		);
		transport.on('@newproducer', (producer: Producer) =>
			this.#producers.set(producer.id, producer)
		);
		transport.on('@producerclose', (producer: Producer) =>
			this.#producers.delete(producer.id)
		);
		transport.on('@newdataproducer', (dataProducer: DataProducer) =>
			this.#dataProducers.set(dataProducer.id, dataProducer)
		);
		transport.on('@dataproducerclose', (dataProducer: DataProducer) =>
			this.#dataProducers.delete(dataProducer.id)
		);

		// Emit observer event.
		this.#observer.safeEmit('newtransport', transport);

		return transport;
	}

	async createDirectTransport<
		DirectTransportAppData extends AppData = AppData,
	>({
		maxSendMessageSize = 262144,
		maxReceiveMessageSize = 262144,
		appData,
	}: DirectTransportOptions<DirectTransportAppData> = {}): Promise<
		DirectTransport<DirectTransportAppData>
	> {
		logger.debug('createDirectTransport()');

		if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		const transportId = utils.generateUUIDv4();

		const directTransportData = await this.#channel.request(
			'router.createDirectTransport',
			this.#internal.routerId,
			{
				transportId,
				base: {
					enableBwe: false,
					maxSendMessageSize: protocolConversions.toUint32(maxSendMessageSize),
					maxReceiveMessageSize: protocolConversions.toUint32(
						maxReceiveMessageSize
					),
				},
			}
		);

		const transport: DirectTransport<DirectTransportAppData> =
			new DirectTransportImpl({
				internal: {
					...this.#internal,
					transportId: transportId,
				},
				data: directTransportData,
				channel: this.#channel,
				appData,
				enableBwe: false,
				getRouterRtpCapabilities: (): RtpCapabilities =>
					this.#data.rtpCapabilities,
				getProducerById: (producerId: string): Producer | undefined =>
					this.#producers.get(producerId),
				getDataProducerById: (
					dataProducerId: string
				): DataProducer | undefined => this.#dataProducers.get(dataProducerId),
			});

		this.#transports.set(transport.id, transport);
		transport.on('@close', () => this.#transports.delete(transport.id));
		transport.on('@listenserverclose', () =>
			this.#transports.delete(transport.id)
		);
		transport.on('@newproducer', (producer: Producer) =>
			this.#producers.set(producer.id, producer)
		);
		transport.on('@producerclose', (producer: Producer) =>
			this.#producers.delete(producer.id)
		);
		transport.on('@newdataproducer', (dataProducer: DataProducer) =>
			this.#dataProducers.set(dataProducer.id, dataProducer)
		);
		transport.on('@dataproducerclose', (dataProducer: DataProducer) =>
			this.#dataProducers.delete(dataProducer.id)
		);

		// Emit observer event.
		this.#observer.safeEmit('newtransport', transport);

		return transport;
	}

	async pipeToRouter({
		producerId,
		dataProducerId,
		router,
		keepId = true,
		listenInfo = { protocol: 'udp', ip: '127.0.0.1' },
		enableSctp = true,
		maxSendMessageSize = 262144,
		maxReceiveMessageSize = 262144,
		sctpSendBufferSize = 2000000,
		sctpPerStreamSendQueueLimit = 2000000,
		sctpMaxReceiverWindowBufferSize = 5242880,
		sctpDefaultStreamBufferedAmountLowThreshold = 1024,
		sctpZeroChecksum = 'trusted-network',
		enableRtx = false,
		enableSrtp = false,
	}: PipeToRouterOptions): Promise<PipeToRouterResult> {
		logger.debug('pipeToRouter()');

		if (!producerId && !dataProducerId) {
			throw new TypeError('missing producerId or dataProducerId');
		} else if (producerId && dataProducerId) {
			throw new TypeError('just producerId or dataProducerId can be given');
		} else if (!router) {
			throw new TypeError('missing router');
		} else if (router === this) {
			throw new TypeError('cannot use this Router as destination');
		}

		let producer: Producer | undefined;
		let dataProducer: DataProducer | undefined;

		if (producerId) {
			producer = this.#producers.get(producerId);

			if (!producer) {
				throw new NotFoundError('Producer not found');
			}
		} else if (dataProducerId) {
			dataProducer = this.#dataProducers.get(dataProducerId);

			if (!dataProducer) {
				throw new NotFoundError('DataProducer not found');
			}
		}

		const pipeTransportPairKey = router.id;
		let pipeTransportPairPromise =
			this.#mapRouterPairPipeTransportPairPromise.get(pipeTransportPairKey);

		if (!pipeTransportPairPromise) {
			pipeTransportPairPromise = this.createPipeTransportPair(router, {
				listenInfo,
				enableSctp,
				maxSendMessageSize,
				maxReceiveMessageSize,
				sctpSendBufferSize,
				sctpPerStreamSendQueueLimit,
				sctpMaxReceiverWindowBufferSize,
				sctpDefaultStreamBufferedAmountLowThreshold,
				sctpZeroChecksum,
				enableRtx,
				enableSrtp,
			});

			this.#mapRouterPairPipeTransportPairPromise.set(
				pipeTransportPairKey,
				pipeTransportPairPromise
			);

			(router as RouterImpl).addPipeTransportPair(
				this.id,
				pipeTransportPairPromise
			);
		}

		const pipeTransportPair = await pipeTransportPairPromise;
		const localPipeTransport = pipeTransportPair[this.id]!;
		const remotePipeTransport = pipeTransportPair[router.id]!;

		if (producer) {
			let pipeConsumer: Consumer | undefined;
			let pipeProducer: Producer | undefined;

			try {
				pipeConsumer = await localPipeTransport.consume({
					producerId: producerId!,
				});

				pipeProducer = await remotePipeTransport.produce({
					// If requested, generate a new id for the pipeProducer.
					id: keepId ? producer.id : utils.generateUUIDv4(),
					kind: pipeConsumer.kind,
					rtpParameters: pipeConsumer.rtpParameters,
					paused: pipeConsumer.producerPaused,
					appData: producer.appData,
				});

				// Ensure that the producer has not been closed in the meanwhile.
				if (producer.closed) {
					throw new NotFoundError('original Producer closed');
				}

				// Ensure that producer.paused has not changed in the meanwhile and, if
				// so, sync the pipeProducer.
				if (pipeProducer.paused !== producer.paused) {
					if (producer.paused) {
						await pipeProducer.pause();
					} else {
						await pipeProducer.resume();
					}
				}

				// Pipe events from the pipe Consumer to the pipe Producer.
				pipeConsumer.observer.on('close', () => pipeProducer!.close());
				// NOTE: They fail if the pipe Producer is closed in the meanwhile.
				pipeConsumer.observer.on('pause', () => {
					pipeProducer!.pause().catch((error: unknown) => {
						logger.warn(
							`pipeToRouter() | cannot pause pipe Producer: ${error}`
						);
					});
				});
				pipeConsumer.observer.on('resume', () => {
					pipeProducer!.resume().catch((error: unknown) => {
						logger.warn(
							`pipeToRouter() | cannot resume pipe Producer: ${error}`
						);
					});
				});

				// Pipe events from the pipe Producer to the pipe Consumer.
				pipeProducer.observer.on('close', () => pipeConsumer!.close());

				return { pipeConsumer, pipeProducer };
			} catch (error) {
				logger.error(
					'pipeToRouter() | error creating pipe Consumer/Producer pair:',
					error as Error
				);

				if (pipeConsumer) {
					pipeConsumer.close();
				}

				if (pipeProducer) {
					pipeProducer.close();
				}

				throw error;
			}
		} else if (dataProducer) {
			let pipeDataConsumer: DataConsumer | undefined;
			let pipeDataProducer: DataProducer | undefined;

			try {
				pipeDataConsumer = await localPipeTransport.consumeData({
					dataProducerId: dataProducerId!,
				});

				pipeDataProducer = await remotePipeTransport.produceData({
					// If requested, generate a new id for the pipeDataProducer.
					id: keepId ? dataProducer.id : utils.generateUUIDv4(),
					sctpStreamParameters: pipeDataConsumer.sctpStreamParameters,
					label: pipeDataConsumer.label,
					protocol: pipeDataConsumer.protocol,
					appData: dataProducer.appData,
				});

				// Ensure that the dataProducer has not been closed in the meanwhile.
				if (dataProducer.closed) {
					throw new NotFoundError('original DataProducer closed');
				}

				// Pipe events from the pipe DataConsumer to the pipe DataProducer.
				pipeDataConsumer.observer.on('close', () => pipeDataProducer!.close());

				// Pipe events from the pipe DataProducer to the pipe DataConsumer.
				pipeDataProducer.observer.on('close', () => pipeDataConsumer!.close());

				return { pipeDataConsumer, pipeDataProducer };
			} catch (error) {
				logger.error(
					'pipeToRouter() | error creating pipe DataConsumer/DataProducer pair:',
					error as Error
				);

				pipeDataConsumer?.close();
				pipeDataProducer?.close();

				throw error;
			}
		} else {
			// NOTE: This cannot happen since it's guaranteed that producer or
			// dataProducer exists, but TypeScript is not that smart.
			throw new Error('internal error');
		}
	}

	async createActiveSpeakerObserver<
		ActiveSpeakerObserverAppData extends AppData = AppData,
	>({
		interval = 300,
		appData,
	}: ActiveSpeakerObserverOptions<ActiveSpeakerObserverAppData> = {}): Promise<
		ActiveSpeakerObserver<ActiveSpeakerObserverAppData>
	> {
		logger.debug('createActiveSpeakerObserver()');

		if (typeof interval !== 'number') {
			throw new TypeError('if given, interval must be an number');
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		const rtpObserverId = utils.generateUUIDv4();

		await this.#channel.request(
			'router.createActiveSpeakerObserver',
			this.#internal.routerId,
			{ rtpObserverId, interval: protocolConversions.toUint16(interval) }
		);

		const activeSpeakerObserver: ActiveSpeakerObserver<ActiveSpeakerObserverAppData> =
			new ActiveSpeakerObserverImpl({
				internal: {
					...this.#internal,
					rtpObserverId: rtpObserverId,
				},
				channel: this.#channel,
				appData,
				getProducerById: (producerId: string): Producer | undefined =>
					this.#producers.get(producerId),
			});

		this.#rtpObservers.set(activeSpeakerObserver.id, activeSpeakerObserver);
		activeSpeakerObserver.on('@close', () => {
			this.#rtpObservers.delete(activeSpeakerObserver.id);
		});

		// Emit observer event.
		this.#observer.safeEmit('newrtpobserver', activeSpeakerObserver);

		return activeSpeakerObserver;
	}

	async createAudioLevelObserver<
		AudioLevelObserverAppData extends AppData = AppData,
	>({
		maxEntries = 1,
		threshold = -80,
		interval = 1000,
		appData,
	}: AudioLevelObserverOptions<AudioLevelObserverAppData> = {}): Promise<
		AudioLevelObserver<AudioLevelObserverAppData>
	> {
		logger.debug('createAudioLevelObserver()');

		if (typeof maxEntries !== 'number' || maxEntries <= 0) {
			throw new TypeError('if given, maxEntries must be a positive number');
		} else if (
			typeof threshold !== 'number' ||
			threshold < -127 ||
			threshold > 0
		) {
			throw new TypeError(
				'if given, threshole must be a negative number greater than -127'
			);
		} else if (typeof interval !== 'number') {
			throw new TypeError('if given, interval must be an number');
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		const rtpObserverId = utils.generateUUIDv4();

		await this.#channel.request(
			'router.createAudioLevelObserver',
			this.#internal.routerId,
			{
				rtpObserverId,
				maxEntries: protocolConversions.toUint16(maxEntries),
				threshold: protocolConversions.toInt8(threshold),
				interval: protocolConversions.toUint16(interval),
			}
		);

		const audioLevelObserver: AudioLevelObserver<AudioLevelObserverAppData> =
			new AudioLevelObserverImpl({
				internal: {
					...this.#internal,
					rtpObserverId: rtpObserverId,
				},
				channel: this.#channel,
				appData,
				getProducerById: (producerId: string): Producer | undefined =>
					this.#producers.get(producerId),
			});

		this.#rtpObservers.set(audioLevelObserver.id, audioLevelObserver);
		audioLevelObserver.on('@close', () => {
			this.#rtpObservers.delete(audioLevelObserver.id);
		});

		// Emit observer event.
		this.#observer.safeEmit('newrtpobserver', audioLevelObserver);

		return audioLevelObserver;
	}

	canConsume({
		producerId,
		rtpCapabilities,
	}: {
		producerId: string;
		rtpCapabilities: RtpCapabilities;
	}): boolean {
		const producer = this.#producers.get(producerId);

		if (!producer) {
			logger.error(`canConsume() | Producer with id "${producerId}" not found`);

			return false;
		}

		// Clone given RTP capabilities to not modify input data.
		const clonedRtpCapabilities = utils.clone<RtpCapabilities>(rtpCapabilities);

		try {
			return ortc.canConsume(
				producer.consumableRtpParameters,
				clonedRtpCapabilities
			);
		} catch (error) {
			logger.error(`canConsume() | unexpected error: ${error}`);

			return false;
		}
	}

	updateMediaCodecs(mediaCodecs: RouterRtpCodecCapability[]): void {
		logger.debug('updateMediaCodecs()');

		// Clone given media codecs to not modify input data.
		const clonedMediaCodecs = utils.clone<
			RouterRtpCodecCapability[] | undefined
		>(mediaCodecs);

		// This may throw.
		const rtpCapabilities =
			ortc.generateRouterRtpCapabilities(clonedMediaCodecs);

		this.#data.rtpCapabilities = rtpCapabilities;
	}

	/**
	 * Creates two connected PipeTransports, one in this Router and another one in
	 * the given one. If it fails none of them remains open.
	 */
	private async createPipeTransportPair(
		router: Router,
		options: PipeTransportOptions
	): Promise<PipeTransportPair> {
		// NOTE: Wait for both of them even if one fails, since the other one must be
		// closed then.
		const results = await Promise.allSettled([
			this.createPipeTransport(options),
			router.createPipeTransport(options),
		]);

		try {
			const [localPipeTransport, remotePipeTransport] = results.map(result => {
				if (result.status === 'rejected') {
					throw result.reason;
				}

				return result.value;
			}) as [PipeTransport, PipeTransport];

			localPipeTransport.observer.on('close', () => {
				remotePipeTransport.close();
				this.#mapRouterPairPipeTransportPairPromise.delete(router.id);
			});

			remotePipeTransport.observer.on('close', () => {
				localPipeTransport.close();
				this.#mapRouterPairPipeTransportPairPromise.delete(router.id);
			});

			await Promise.all([
				localPipeTransport.connect({
					ip: remotePipeTransport.tuple.localAddress,
					port: remotePipeTransport.tuple.localPort,
					srtpParameters: remotePipeTransport.srtpParameters,
				}),
				remotePipeTransport.connect({
					ip: localPipeTransport.tuple.localAddress,
					port: localPipeTransport.tuple.localPort,
					srtpParameters: localPipeTransport.srtpParameters,
				}),
			]);

			// NOTE: Otherwise the pair would be kept forever, since it is too late for
			// the other Router to know that it was closed.
			if (localPipeTransport.closed || remotePipeTransport.closed) {
				throw new NotFoundError('PipeTransport closed');
			}

			return {
				[this.id]: localPipeTransport,
				[router.id]: remotePipeTransport,
			};
		} catch (error) {
			logger.error(
				'pipeToRouter() | error creating PipeTransport pair:',
				error as Error
			);

			// Do not keep the rejected promise, otherwise any later call to
			// pipeToRouter() for this pair of Routers would fail with the same error.
			this.#mapRouterPairPipeTransportPairPromise.delete(router.id);

			for (const result of results) {
				if (result.status === 'fulfilled') {
					result.value.close();
				}
			}

			throw error;
		}
	}

	private addPipeTransportPair(
		pipeTransportPairKey: string,
		pipeTransportPairPromise: Promise<PipeTransportPair>
	): void {
		if (this.#mapRouterPairPipeTransportPairPromise.has(pipeTransportPairKey)) {
			throw new Error(
				'given pipeTransportPairKey already exists in this Router'
			);
		}

		this.#mapRouterPairPipeTransportPairPromise.set(
			pipeTransportPairKey,
			pipeTransportPairPromise
		);

		pipeTransportPairPromise
			.then(pipeTransportPair => {
				const localPipeTransport = pipeTransportPair[this.id]!;

				// NOTE: No need to do any other cleanup here since that is done by the
				// Router calling this method on us.
				localPipeTransport.observer.on('close', () => {
					this.#mapRouterPairPipeTransportPairPromise.delete(
						pipeTransportPairKey
					);
				});
			})
			.catch(() => {
				this.#mapRouterPairPipeTransportPairPromise.delete(
					pipeTransportPairKey
				);
			});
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
