import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import type { Channel } from './Channel';
import type {
	TransportType,
	TransportBaseDump,
	TransportTraceEventType,
	TransportEvents,
	TransportObserver,
	Transport,
} from './TransportTypes';
import type { RouterInternal } from './Router';
import type { WebRtcTransportData } from './WebRtcTransport';
import type { PlainTransportData } from './PlainTransport';
import type { PipeTransportData } from './PipeTransport';
import type { DirectTransportData } from './DirectTransport';
import type { ProducerOptions, Producer } from './ProducerTypes';
import { ProducerImpl } from './Producer';
import type { ConsumerOptions, ConsumerType, Consumer } from './ConsumerTypes';
import { ConsumerImpl } from './Consumer';
import type {
	DataProducerOptions,
	DataProducerType,
	DataProducer,
} from './DataProducerTypes';
import { DataProducerImpl } from './DataProducer';
import type {
	DataConsumerOptions,
	DataConsumerType,
	DataConsumer,
	DataConsumerDump,
} from './DataConsumerTypes';
import { DataConsumerImpl } from './DataConsumer';
import type { RtpParameters, RtpCapabilities } from './rtpTypes';
import type {
	SctpNegotiatedCapabilities,
	SctpStreamParameters,
} from './sctpTypes';
import type {
	TransportStats,
	TupleStats,
	CertificateStats,
	SctpTransportStats,
} from './statsTypes';
import { NotFoundError } from './errors';
import type { AppData } from './types';
import * as utils from './utils';
import * as ortc from './ortc';
import * as protocolConversions from './protocolConversions';

export type TransportConstructorOptions<TransportAppData> = {
	internal: TransportInternal;
	data: TransportData;
	channel: Channel;
	appData?: TransportAppData;
	enableBwe: boolean;
	getRouterRtpCapabilities: () => RtpCapabilities;
	getProducerById: (producerId: string) => Producer | undefined;
	getDataProducerById: (dataProducerId: string) => DataProducer | undefined;
};

export type TransportInternal = RouterInternal & {
	transportId: string;
};

type TransportData =
	| WebRtcTransportData
	| PlainTransportData
	| PipeTransportData
	| DirectTransportData;

const logger = new Logger('Transport');

export abstract class TransportImpl<
	TransportAppData extends AppData = AppData,
	Events extends TransportEvents = TransportEvents,
	Observer extends TransportObserver = TransportObserver,
>
	extends EnhancedEventEmitter<Events>
	implements Transport
{
	// Internal data.
	protected readonly internal: TransportInternal;

	// Transport data. This is set by the subclass.
	// eslint-disable-next-line no-unused-private-class-members
	readonly #data: TransportData;

	// Channel instance.
	protected readonly channel: Channel;

	// Close flag.
	#closed = false;

	// Custom app data.
	#appData: TransportAppData;

	// Whether bandwidth estimation runs on this transport, which is what tells
	// whether Producers and Consumers created on it negotiate it at all.
	protected readonly enableBwe: boolean;

	// Method to retrieve Router RTP capabilities.
	protected readonly getRouterRtpCapabilities: () => RtpCapabilities;

	// Method to retrieve a Producer.
	protected readonly getProducerById: (
		producerId: string
	) => Producer | undefined;

	// Method to retrieve a DataProducer.
	protected readonly getDataProducerById: (
		dataProducerId: string
	) => DataProducer | undefined;

	// Producers map.
	readonly #producers: Map<string, Producer> = new Map();

	// Consumers map.
	protected readonly consumers: Map<string, Consumer> = new Map();

	// DataProducers map.
	protected readonly dataProducers: Map<string, DataProducer> = new Map();

	// DataConsumers map.
	protected readonly dataConsumers: Map<string, DataConsumer> = new Map();

	// RTCP CNAME for Producers.
	#cnameForProducers?: string;

	// Next MID for Consumers. It's converted into string when used.
	#nextMidForConsumers = 0;

	// Buffer with available SCTP stream ids.
	#sctpStreamIds?: Buffer;

	// Max number of negotiated outbound SCTP streams.
	#sctpNegotiatedMaxOutboundStreams?: number;

	// Next SCTP stream id.
	#nextSctpStreamId = 0;

	// Observer instance.
	readonly #observer: Observer;

	protected constructor(
		{
			internal,
			data,
			channel,
			appData,
			enableBwe,
			getRouterRtpCapabilities,
			getProducerById,
			getDataProducerById,
		}: TransportConstructorOptions<TransportAppData>,
		observer: Observer
	) {
		super();

		logger.debug('constructor()');

		this.internal = internal;
		this.#data = data;
		this.channel = channel;
		this.#appData = appData ?? ({} as TransportAppData);
		this.enableBwe = enableBwe;
		this.getRouterRtpCapabilities = getRouterRtpCapabilities;
		this.getProducerById = getProducerById;
		this.getDataProducerById = getDataProducerById;
		this.#observer = observer;
	}

	get id(): string {
		return this.internal.transportId;
	}

	get closed(): boolean {
		return this.#closed;
	}

	abstract get type(): TransportType;

	get appData(): TransportAppData {
		return this.#appData;
	}

	set appData(appData: TransportAppData) {
		this.#appData = appData;
	}

	get observer(): Observer {
		return this.#observer;
	}

	/**
	 * Just for testing purposes.
	 */
	get channelForTesting(): Channel {
		return this.channel;
	}

	close(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('close()');

		this.#closed = true;

		// Remove notification subscriptions.
		this.channel.removeAllListeners(this.internal.transportId);

		this.channel
			.request('router.closeTransport', this.internal.routerId, {
				transportId: this.internal.transportId,
			})
			.catch(() => {});

		// Close every Producer.
		for (const producer of this.#producers.values()) {
			producer.transportClosed();

			// Must tell the Router.
			this.emit('@producerclose', producer);
		}
		this.#producers.clear();

		// Close every Consumer.
		for (const consumer of this.consumers.values()) {
			consumer.transportClosed();
		}
		this.consumers.clear();

		// Close every DataProducer.
		for (const dataProducer of this.dataProducers.values()) {
			dataProducer.transportClosed();

			// Must tell the Router.
			this.emit('@dataproducerclose', dataProducer);
		}
		this.dataProducers.clear();

		// Close every DataConsumer.
		for (const dataConsumer of this.dataConsumers.values()) {
			dataConsumer.transportClosed();
		}
		this.dataConsumers.clear();

		this.emit('@close');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	routerClosed(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('routerClosed()');

		this.#closed = true;

		// Remove notification subscriptions.
		this.channel.removeAllListeners(this.internal.transportId);

		// Close every Producer.
		for (const producer of this.#producers.values()) {
			producer.transportClosed();

			// NOTE: No need to tell the Router since it already knows (it has
			// been closed in fact).
		}
		this.#producers.clear();

		// Close every Consumer.
		for (const consumer of this.consumers.values()) {
			consumer.transportClosed();
		}
		this.consumers.clear();

		// Close every DataProducer.
		for (const dataProducer of this.dataProducers.values()) {
			dataProducer.transportClosed();

			// NOTE: No need to tell the Router since it already knows (it has
			// been closed in fact).
		}
		this.dataProducers.clear();

		// Close every DataConsumer.
		for (const dataConsumer of this.dataConsumers.values()) {
			dataConsumer.transportClosed();
		}
		this.dataConsumers.clear();

		this.safeEmit('routerclose');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	listenServerClosed(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('listenServerClosed()');

		this.#closed = true;

		// Remove notification subscriptions.
		this.channel.removeAllListeners(this.internal.transportId);

		// Close every Producer.
		for (const producer of this.#producers.values()) {
			producer.transportClosed();

			// Must tell the Router.
			this.emit('@producerclose', producer);
		}
		this.#producers.clear();

		// Close every Consumer.
		for (const consumer of this.consumers.values()) {
			consumer.transportClosed();
		}
		this.consumers.clear();

		// Close every DataProducer.
		for (const dataProducer of this.dataProducers.values()) {
			dataProducer.transportClosed();

			// Must tell the Router.
			this.emit('@dataproducerclose', dataProducer);
		}
		this.dataProducers.clear();

		// Close every DataConsumer.
		for (const dataConsumer of this.dataConsumers.values()) {
			dataConsumer.transportClosed();
		}
		this.dataConsumers.clear();

		// Need to emit this event to let the parent Router know since
		// transport.listenServerClosed() is called by the listen server.
		// NOTE: Currently there is just WebRtcServer for WebRtcTransports.
		this.emit('@listenserverclose');

		this.safeEmit('listenserverclose');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	abstract dump(): Promise<TransportBaseDump>;

	async getStats(): Promise<
		(TransportStats | TupleStats | CertificateStats | SctpTransportStats)[]
	> {
		logger.debug('getStats()');

		return this.channel.request(
			'transport.getStats',
			this.internal.transportId
		);
	}

	abstract connect(params: unknown): Promise<void>;

	async setMaxIncomingBitrate(bitrate: number): Promise<void> {
		logger.debug(`setMaxIncomingBitrate() [bitrate:${bitrate}]`);

		if (!utils.isSafeUnsignedInteger(bitrate)) {
			throw new TypeError('bitrate must be an unsigned integer');
		}

		await this.channel.request(
			'transport.setMaxIncomingBitrate',
			this.internal.transportId,
			{ bitrate }
		);
	}

	async setMaxOutgoingBitrate(bitrate: number): Promise<void> {
		logger.debug(`setMaxOutgoingBitrate() [bitrate:${bitrate}]`);

		if (!utils.isSafeUnsignedInteger(bitrate)) {
			throw new TypeError('bitrate must be an unsigned integer');
		}

		await this.channel.request(
			'transport.setMaxOutgoingBitrate',
			this.internal.transportId,
			{ bitrate }
		);
	}

	async setMinOutgoingBitrate(bitrate: number): Promise<void> {
		logger.debug(`setMinOutgoingBitrate() [bitrate:${bitrate}]`);

		if (!utils.isSafeUnsignedInteger(bitrate)) {
			throw new TypeError('bitrate must be an unsigned integer');
		}

		await this.channel.request(
			'transport.setMinOutgoingBitrate',
			this.internal.transportId,
			{ bitrate }
		);
	}

	async produce<ProducerAppData extends AppData = AppData>({
		id = undefined,
		kind,
		rtpParameters,
		paused = false,
		keyFrameRequestDelay,
		enableMediasoupPacketIdHeaderExtension,
		appData,
	}: ProducerOptions<ProducerAppData>): Promise<Producer<ProducerAppData>> {
		logger.debug('produce()');

		if (id && this.#producers.has(id)) {
			throw new TypeError(`a Producer with same id "${id}" already exists`);
		} else if (!['audio', 'video'].includes(kind)) {
			throw new TypeError(`invalid kind "${kind}"`);
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		// Clone given RTP parameters to not modify input data.
		const clonedRtpParameters = utils.clone<RtpParameters>(rtpParameters);

		// This may throw.
		ortc.validateAndNormalizeRtpParameters(clonedRtpParameters);

		// A transport that doesn't run bandwidth estimation must not negotiate it,
		// so whatever was given for it is dropped rather than honoured.
		if (!this.enableBwe) {
			ortc.disableBweInRtpParameters(clonedRtpParameters);
		}

		// If missing or empty encodings, add one.
		if (
			!clonedRtpParameters.encodings ||
			!Array.isArray(clonedRtpParameters.encodings) ||
			clonedRtpParameters.encodings.length === 0
		) {
			clonedRtpParameters.encodings = [{}];
		}

		// Don't do this in PipeTransports since there we must keep CNAME value in
		// each Producer.
		if (this.type !== 'pipe') {
			// If CNAME is given and we don't have yet a CNAME for Producers in this
			// Transport, take it.
			if (!this.#cnameForProducers && clonedRtpParameters.rtcp?.cname) {
				this.#cnameForProducers = clonedRtpParameters.rtcp.cname;
			}
			// Otherwise if we don't have yet a CNAME for Producers and the RTP
			// parameters do not include CNAME, create a random one.
			else if (!this.#cnameForProducers) {
				this.#cnameForProducers = utils.generateCname();
			}

			// Override Producer's CNAME.
			clonedRtpParameters.rtcp = clonedRtpParameters.rtcp ?? {};
			clonedRtpParameters.rtcp.cname = this.#cnameForProducers;
		}
		// In a PipeTransport, give a random CNAME to a Producer that comes without one.
		// Its own one, since a CNAME shared with the other Producers without CNAME would
		// tell the worker that they all come from a same sender and share its clock.
		else if (!clonedRtpParameters.rtcp?.cname) {
			clonedRtpParameters.rtcp = clonedRtpParameters.rtcp ?? {};
			clonedRtpParameters.rtcp.cname = utils.generateCname();
		}

		const routerRtpCapabilities = this.getRouterRtpCapabilities();

		// This may throw.
		const rtpMapping = ortc.getProducerRtpParametersMapping(
			clonedRtpParameters,
			routerRtpCapabilities
		);

		// This may throw.
		const consumableRtpParameters = ortc.getConsumableRtpParameters(
			kind,
			clonedRtpParameters,
			routerRtpCapabilities,
			rtpMapping
		);

		const producerId = id ?? utils.generateUUIDv4();

		const { type } = await this.channel.request(
			'transport.produce',
			this.internal.transportId,
			{
				producerId,
				kind,
				rtpParameters:
					protocolConversions.rtpParametersToJson(clonedRtpParameters),
				rtpMapping: protocolConversions.rtpMappingToJson(rtpMapping),
				paused: Boolean(paused),
				keyFrameRequestDelay: protocolConversions.toUint32(
					keyFrameRequestDelay ?? 0
				),
				enableMediasoupPacketIdHeaderExtension: Boolean(
					enableMediasoupPacketIdHeaderExtension
				),
			}
		);

		const data = {
			kind,
			rtpParameters: clonedRtpParameters,
			type,
			consumableRtpParameters,
		};

		const producer: Producer<ProducerAppData> = new ProducerImpl({
			internal: {
				...this.internal,
				producerId,
			},
			data,
			channel: this.channel,
			appData,
			paused,
		});

		this.#producers.set(producer.id, producer);
		producer.on('@close', () => {
			this.#producers.delete(producer.id);
			this.emit('@producerclose', producer);
		});

		this.emit('@newproducer', producer);

		// Emit observer event.
		this.#observer.safeEmit('newproducer', producer);

		return producer;
	}

	async consume<ConsumerAppData extends AppData = AppData>({
		producerId,
		rtpCapabilities,
		paused = false,
		mid,
		preferredLayers,
		ignoreDtx = false,
		enableRtx,
		pipe = false,
		appData,
	}: ConsumerOptions<ConsumerAppData>): Promise<Consumer<ConsumerAppData>> {
		logger.debug('consume()');

		if (!producerId || typeof producerId !== 'string') {
			throw new TypeError('missing producerId');
		} else if (mid && typeof mid !== 'string') {
			throw new TypeError('if given, mid must be a string');
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		// Clone given RTP capabilities to not modify input data.
		const clonedRtpCapabilities = utils.clone<RtpCapabilities>(rtpCapabilities);

		// This may throw.
		ortc.validateAndNormalizeRtpCapabilities(clonedRtpCapabilities);

		const producer = this.getProducerById(producerId);

		if (!producer) {
			throw new NotFoundError(`Producer with id "${producerId}" not found`);
		}

		// If enableRtx is not given, set it to true if video and false if audio.
		if (enableRtx === undefined) {
			enableRtx = producer.kind === 'video';
		}

		const enableMid = !pipe || Boolean(mid);

		// This may throw.
		const rtpParameters = ortc.getConsumerRtpParameters({
			consumableRtpParameters: producer.consumableRtpParameters,
			remoteRtpCapabilities: clonedRtpCapabilities,
			pipe,
			enableMid,
			enableRtx,
			enableBwe: this.enableBwe,
		});

		const rtpCodecsMapping = ortc.getConsumerRtpCodecsMapping(
			producer.consumableRtpParameters,
			clonedRtpCapabilities
		);

		// Set MID. A pipe Consumer only gets one if given.
		if (mid) {
			rtpParameters.mid = mid;
		} else if (enableMid) {
			// The remote side may use the same connection for its Producers.
			const usedMids = new Set(
				[...this.#producers.values()].map(
					transportProducer => transportProducer.rtpParameters.mid
				)
			);

			do {
				rtpParameters.mid = `${this.#nextMidForConsumers++}`;

				// We use up to 8 bytes for MID (string).
				if (this.#nextMidForConsumers === 100000000) {
					logger.error(
						`consume() | reaching max MID value "${this.#nextMidForConsumers}"`
					);

					this.#nextMidForConsumers = 0;
				}
			} while (usedMids.has(rtpParameters.mid));
		}

		const consumerId = utils.generateUUIDv4();

		const response = await this.channel.request(
			'transport.consume',
			this.internal.transportId,
			{
				consumerId,
				producerId: producer.id,
				kind: producer.kind,
				rtpParameters: protocolConversions.rtpParametersToJson(rtpParameters),
				type: pipe ? 'pipe' : producer.type,
				consumableRtpEncodings: protocolConversions.rtpEncodingParametersToJson(
					producer.consumableRtpParameters.encodings
				),
				paused: Boolean(paused),
				preferredLayers: preferredLayers
					? protocolConversions.consumerLayersToJson(preferredLayers)
					: undefined,
				ignoreDtx: Boolean(ignoreDtx),
				codecsMapping:
					protocolConversions.codecsMappingToJson(rtpCodecsMapping),
			}
		);

		const data = {
			producerId,
			kind: producer.kind,
			rtpParameters,
			type: pipe ? 'pipe' : (producer.type as ConsumerType),
		};

		const consumer: Consumer<ConsumerAppData> = new ConsumerImpl({
			internal: {
				...this.internal,
				consumerId,
			},
			data,
			channel: this.channel,
			appData,
			paused: response.paused,
			producerPaused: response.producerPaused,
			score: response.score,
			preferredLayers: response.preferredLayers,
		});

		this.consumers.set(consumer.id, consumer);
		consumer.on('@close', () => this.consumers.delete(consumer.id));
		consumer.on('@producerclose', () => this.consumers.delete(consumer.id));

		// Emit observer event.
		this.#observer.safeEmit('newconsumer', consumer);

		return consumer;
	}

	async produceData<DataProducerAppData extends AppData = AppData>({
		id = undefined,
		sctpStreamParameters,
		label = '',
		protocol = '',
		paused = false,
		appData,
	}: DataProducerOptions<DataProducerAppData> = {}): Promise<
		DataProducer<DataProducerAppData>
	> {
		logger.debug('produceData()');

		if (id && this.dataProducers.has(id)) {
			throw new TypeError(`a DataProducer with same id "${id}" already exists`);
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		let type: DataProducerType;

		// Clone given SCTP stream parameters to not modify input data.
		let clonedSctpStreamParameters = utils.clone<
			SctpStreamParameters | undefined
		>(sctpStreamParameters);

		// If this is not a DirectTransport, sctpStreamParameters are required.
		if (this.type !== 'direct') {
			type = 'sctp';

			// This may throw.
			ortc.validateAndNormalizeSctpStreamParameters(
				clonedSctpStreamParameters!
			);
		}
		// If this is a DirectTransport, sctpStreamParameters must not be given.
		else {
			type = 'direct';

			if (sctpStreamParameters) {
				logger.warn(
					'produceData() | sctpStreamParameters are ignored when producing data on a DirectTransport'
				);

				clonedSctpStreamParameters = undefined;
			}
		}

		const dataProducerId = id ?? utils.generateUUIDv4();

		const dump = await this.channel.request(
			'transport.produceData',
			this.internal.transportId,
			{
				dataProducerId,
				type,
				sctpStreamParameters: clonedSctpStreamParameters
					? protocolConversions.sctpStreamParametersToJson(
							clonedSctpStreamParameters
						)
					: undefined,
				label: String(label ?? ''),
				protocol: String(protocol ?? ''),
				paused: Boolean(paused),
			}
		);

		const dataProducer: DataProducer<DataProducerAppData> =
			new DataProducerImpl({
				internal: {
					...this.internal,
					dataProducerId,
				},
				data: {
					type: dump.type,
					sctpStreamParameters: dump.sctpStreamParameters,
					label: dump.label,
					protocol: dump.protocol,
				},
				channel: this.channel,
				paused,
				appData,
			});

		this.dataProducers.set(dataProducer.id, dataProducer);
		dataProducer.on('@close', () => {
			this.dataProducers.delete(dataProducer.id);
			this.emit('@dataproducerclose', dataProducer);
		});

		this.emit('@newdataproducer', dataProducer);

		// Emit observer event.
		this.#observer.safeEmit('newdataproducer', dataProducer);

		return dataProducer;
	}

	async consumeData<DataConsumerAppData extends AppData = AppData>({
		dataProducerId,
		ordered,
		maxPacketLifeTime,
		maxRetransmits,
		paused = false,
		subchannels,
		appData,
	}: DataConsumerOptions<DataConsumerAppData>): Promise<
		DataConsumer<DataConsumerAppData>
	> {
		logger.debug('consumeData()');

		if (!dataProducerId || typeof dataProducerId !== 'string') {
			throw new TypeError('missing dataProducerId');
		} else if (
			subchannels !== undefined &&
			(!Array.isArray(subchannels) ||
				!subchannels.every(subchannel => utils.isSafeUint16(subchannel)))
		) {
			throw new TypeError(
				'if given, subchannels must be an array of integers between 0 and 65535'
			);
		} else if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		const dataProducer = this.getDataProducerById(dataProducerId);

		if (!dataProducer) {
			throw new NotFoundError(
				`DataProducer with id "${dataProducerId}" not found`
			);
		}

		let type: DataConsumerType;
		let sctpStreamParameters: SctpStreamParameters | undefined;
		let sctpStreamId: number | undefined;

		// If this is a DirectTransport, sctpStreamParameters must not be used.
		if (this.type === 'direct') {
			type = 'direct';

			if (
				ordered !== undefined ||
				maxPacketLifeTime !== undefined ||
				maxRetransmits !== undefined
			) {
				logger.warn(
					'consumeData() | ordered, maxPacketLifeTime and maxRetransmits are ignored when consuming data on a DirectTransport'
				);
			}
		}
		// If this is not a DirectTransport, use sctpStreamParameters from the
		// DataProducer (if type 'sctp') unless they are given in method parameters.
		// If the DataProducer is type 'sctp' and no sctpStreamParameters are given,
		// generate proper ones.
		else {
			type = 'sctp';

			// This may throw.
			sctpStreamId = this.allocateSctpStreamId();

			sctpStreamParameters = dataProducer.sctpStreamParameters
				? utils.clone<SctpStreamParameters>(dataProducer.sctpStreamParameters)
				: {
						streamId: sctpStreamId,
						ordered: true,
					};

			sctpStreamParameters.streamId = sctpStreamId;

			if (ordered !== undefined) {
				sctpStreamParameters.ordered = ordered;

				if (ordered) {
					sctpStreamParameters.maxPacketLifeTime = undefined;
					sctpStreamParameters.maxRetransmits = undefined;
				}
			}

			if (
				!ordered &&
				(maxPacketLifeTime !== undefined || maxRetransmits !== undefined)
			) {
				sctpStreamParameters.ordered = false;
				sctpStreamParameters.maxPacketLifeTime = maxPacketLifeTime;
				sctpStreamParameters.maxRetransmits = maxRetransmits;
			}
		}

		const { label, protocol } = dataProducer;
		const dataConsumerId = utils.generateUUIDv4();

		let dump: DataConsumerDump;

		try {
			dump = await this.channel.request(
				'transport.consumeData',
				this.internal.transportId,
				{
					dataConsumerId,
					dataProducerId,
					type,
					sctpStreamParameters: sctpStreamParameters
						? protocolConversions.sctpStreamParametersToJson(
								sctpStreamParameters
							)
						: undefined,
					label,
					protocol,
					paused: Boolean(paused),
					subchannels,
				}
			);
		} catch (error) {
			// No DataConsumer will use the allocated SCTP stream id, so release it.
			if (this.#sctpStreamIds && sctpStreamId !== undefined) {
				this.#sctpStreamIds[sctpStreamId] = 0;
			}

			throw error;
		}

		const dataConsumer: DataConsumer<DataConsumerAppData> =
			new DataConsumerImpl({
				internal: {
					...this.internal,
					dataConsumerId,
				},
				data: {
					dataProducerId: dump.dataProducerId,
					type: dump.type,
					sctpStreamParameters: dump.sctpStreamParameters,
					label: dump.label,
					protocol: dump.protocol,
					bufferedAmountLowThreshold: dump.bufferedAmountLowThreshold,
				},
				channel: this.channel,
				paused: dump.paused,
				subchannels: dump.subchannels,
				dataProducerPaused: dump.dataProducerPaused,
				appData,
			});

		this.dataConsumers.set(dataConsumer.id, dataConsumer);
		dataConsumer.on('@close', () => {
			this.dataConsumers.delete(dataConsumer.id);

			if (this.#sctpStreamIds && sctpStreamId !== undefined) {
				this.#sctpStreamIds[sctpStreamId] = 0;
			}
		});
		dataConsumer.on('@dataproducerclose', () => {
			this.dataConsumers.delete(dataConsumer.id);

			if (this.#sctpStreamIds && sctpStreamId !== undefined) {
				this.#sctpStreamIds[sctpStreamId] = 0;
			}
		});

		// Emit observer event.
		this.#observer.safeEmit('newdataconsumer', dataConsumer);

		return dataConsumer;
	}

	async enableTraceEvent(types: TransportTraceEventType[] = []): Promise<void> {
		logger.debug('enableTraceEvent()');

		if (!Array.isArray(types)) {
			throw new TypeError('types must be an array');
		} else if (types.find(type => typeof type !== 'string')) {
			throw new TypeError('every type must be a string');
		}

		// Convert event types.
		const events: TransportTraceEventType[] = [];

		for (const eventType of types) {
			try {
				events.push(
					protocolConversions.checkTransportTraceEventType(eventType)
				);
			} catch (error) {
				// Ignore invalid event types.
			}
		}

		await this.channel.request(
			'transport.enableTraceEvent',
			this.internal.transportId,
			{ events }
		);
	}

	protected handleSctpNegotiatedCapabilities(
		sctpNegotiatedCapabilities: SctpNegotiatedCapabilities
	): void {
		this.#sctpNegotiatedMaxOutboundStreams =
			sctpNegotiatedCapabilities.negotiatedMaxOutboundStreams;
	}

	private allocateSctpStreamId(): number {
		if (!this.#sctpStreamIds) {
			// Allocate a buffer with 65535 elements set to 0.
			// Notice that 65535 is the maximum number of streams in a SCTP
			// association.
			this.#sctpStreamIds = Buffer.alloc(65535, 0);
		}

		// It may happen that the SCTP association is connected after having
		// created many DataConsumers and hence some of them could have
		// exceeded the max number of SCTP outgoing streams.
		//
		// NOTE: This is not an issue in real world because nowadays all the
		// WebRTC browsers negotiate 65535 (max value) for their inbound
		// number of streams and mediasoup always negotiates 65565 (max value)
		// for its outbound number of streams.
		if (
			this.#sctpNegotiatedMaxOutboundStreams !== undefined &&
			this.#nextSctpStreamId + 1 > this.#sctpNegotiatedMaxOutboundStreams
		) {
			logger.warn(
				'SCTP next stream id exceeds negotiated max outbound streams, resetting to 0'
			);

			this.#nextSctpStreamId = 0;
		}

		// The remote side may use the same connection for its DataProducers, and a
		// WebRTC data channel takes the stream in both directions.
		const producerStreamIds = new Set(
			[...this.dataProducers.values()].map(
				({ sctpStreamParameters }) => sctpStreamParameters?.streamId
			)
		);

		let sctpStreamId;

		for (let idx = 0; idx < this.#sctpStreamIds.length; ++idx) {
			sctpStreamId =
				(this.#nextSctpStreamId + idx) % this.#sctpStreamIds.length;

			if (
				this.#sctpStreamIds[sctpStreamId] === 0 &&
				!producerStreamIds.has(sctpStreamId)
			) {
				this.#sctpStreamIds[sctpStreamId] = 1;
				this.#nextSctpStreamId = sctpStreamId + 1;

				return sctpStreamId;
			}
		}

		throw new Error('no sctpStreamId available');
	}
}
