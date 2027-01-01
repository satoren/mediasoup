import type { Buffer } from 'node:buffer';
import type {
	ConsumerDump,
	ConsumerLayers,
	DataConsumerDump,
	DataProducerDump,
	DtlsRole,
	IceParameters,
	OwnerNotification,
	PipeTransportDump,
	PlainTransportConnectResponse,
	PlainTransportDump,
	ProducerDump,
	ProducerLayers,
	ProducerType,
	RequestBody,
	ResponseData,
	RouterDump,
	Stats,
	TransportBaseDump,
	TransportConsumeResponse,
	TransportTuple,
	WebRtcServerDump,
	WebRtcTransportDump,
	WorkerDump,
	WorkerNotification,
	WorkerResourceUsage,
} from './workerProtocol';

export type ChannelRequestMethod = RequestBody['method'];

/**
 * Notifications sent to the worker.
 */
export type ChannelNotificationEvent = OwnerNotification['event'];

type StatsOf<T extends Stats['type']> = Extract<Stats, { type: T }>;

/**
 * Arguments that go along with a message for the worker. There is no data
 * argument if the message has none.
 */
type MessageArgs<T> = T extends { data: infer D }
	? [data: D, payload?: Uint8Array]
	: [];

export type ChannelRequestArgs<M extends ChannelRequestMethod> = MessageArgs<
	Extract<RequestBody, { method: M }>
>;

export type ChannelNotificationArgs<E extends ChannelNotificationEvent> =
	MessageArgs<Extract<OwnerNotification, { event: E }>>;

/**
 * Ensures that there is a response for each request, and that the worker has it.
 */
type CheckResponses<T extends Record<ChannelRequestMethod, ResponseData>> = T;

/**
 * Data in the response to each request.
 */
export type ChannelResponses = CheckResponses<{
	'worker.dump': WorkerDump;
	'worker.getResourceUsage': WorkerResourceUsage;
	'worker.updateSettings': null;
	'worker.createRouter': null;
	'worker.closeRouter': null;
	'worker.createWebRtcServer': null;
	'worker.closeWebRtcServer': null;
	'webRtcServer.dump': WebRtcServerDump;
	'router.dump': RouterDump;
	'router.createWebRtcTransport': WebRtcTransportDump;
	'router.createPlainTransport': PlainTransportDump;
	'router.createPipeTransport': PipeTransportDump;
	'router.createDirectTransport': TransportBaseDump;
	'router.closeTransport': null;
	'router.createActiveSpeakerObserver': null;
	'router.createAudioLevelObserver': null;
	'router.closeRtpObserver': null;
	'transport.dump':
		| WebRtcTransportDump
		| PlainTransportDump
		| PipeTransportDump
		| TransportBaseDump;
	'transport.getStats': StatsOf<
		'transport' | 'tuple' | 'certificate' | 'sctp-transport'
	>[];
	'transport.setMaxIncomingBitrate': null;
	'transport.setMaxOutgoingBitrate': null;
	'transport.setMinOutgoingBitrate': null;
	'transport.enableTraceEvent': null;
	'transport.produce': { type: ProducerType; wantedLayers?: ProducerLayers };
	'transport.consume': TransportConsumeResponse;
	'transport.produceData': DataProducerDump;
	'transport.consumeData': DataConsumerDump;
	'transport.closeProducer': null;
	'transport.closeConsumer': null;
	'transport.closeDataProducer': null;
	'transport.closeDataConsumer': null;
	'webRtcTransport.connect': { dtlsLocalRole: DtlsRole };
	'webRtcTransport.restartIce': IceParameters;
	'plainTransport.connect': PlainTransportConnectResponse;
	'pipeTransport.connect': { tuple: TransportTuple };
	'producer.dump': ProducerDump;
	'producer.getStats': StatsOf<
		'inbound-rtp' | 'remote-outbound-rtp' | 'codec'
	>[];
	'producer.pause': null;
	'producer.resume': null;
	'producer.enableTraceEvent': null;
	'consumer.dump': ConsumerDump;
	'consumer.getStats': StatsOf<
		'outbound-rtp' | 'remote-inbound-rtp' | 'codec'
	>[];
	'consumer.pause': null;
	'consumer.resume': null;
	// Simple and pipe Consumers have no preferred layers.
	'consumer.setPreferredLayers': ConsumerLayers | null;
	'consumer.setPriority': number;
	'consumer.requestKeyFrame': null;
	'consumer.enableTraceEvent': null;
	'dataProducer.dump': DataProducerDump;
	'dataProducer.getStats': StatsOf<'data-producer'>[];
	'dataProducer.pause': null;
	'dataProducer.resume': null;
	'dataConsumer.dump': DataConsumerDump;
	'dataConsumer.getStats': StatsOf<'data-consumer'>[];
	'dataConsumer.pause': null;
	'dataConsumer.resume': null;
	'dataConsumer.getBufferedAmount': number;
	'dataConsumer.setBufferedAmountLowThreshold': null;
	'dataConsumer.send': number;
	'dataConsumer.setSubchannels': number[];
	'dataConsumer.addSubchannel': number[];
	'dataConsumer.removeSubchannel': number[];
	'rtpObserver.pause': null;
	'rtpObserver.resume': null;
	'rtpObserver.addProducer': null;
	'rtpObserver.removeProducer': null;
}>;

/**
 * Notification sent by the worker.
 */
export type ChannelNotification = WorkerNotification & {
	/**
	 * Binary data of 'directTransport.rtcp', 'consumer.rtp' and
	 * 'dataConsumer.message'.
	 */
	payload?: Buffer;
};
