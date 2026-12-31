import type { Buffer } from 'node:buffer';
import type { WorkerDump, WorkerResourceUsage } from './WorkerTypes';
import type { WebRtcServerDump } from './WebRtcServerTypes';
import type { RouterDump } from './RouterTypes';
import type { TransportTraceEventData, TransportTuple } from './TransportTypes';
import type { WebRtcTransportDump } from './WebRtcTransportTypes';
import type { IceParameters, IceState } from './iceTypes';
import type { DtlsRole, DtlsState } from './dtlsTypes';
import type { PlainTransportDump } from './PlainTransportTypes';
import type { PipeTransportDump } from './PipeTransportTypes';
import type { DirectTransportDump } from './DirectTransportTypes';
import type {
	ProducerDump,
	ProducerScore,
	ProducerTraceEventData,
	ProducerType,
	ProducerVideoOrientation,
} from './ProducerTypes';
import type {
	ConsumerDump,
	ConsumerLayers,
	ConsumerScore,
	ConsumerTraceEventData,
} from './ConsumerTypes';
import type { DataProducerDump } from './DataProducerTypes';
import type { DataConsumerDump } from './DataConsumerTypes';
import type { SctpNegotiatedCapabilities, SctpState } from './sctpTypes';
import type { SrtpParameters } from './srtpTypes';
import type {
	CertificateStats,
	CodecStats,
	DataConsumerStats,
	DataProducerStats,
	InboundRtpStats,
	OutboundRtpStats,
	RemoteInboundRtpStats,
	RemoteOutboundRtpStats,
	SctpTransportStats,
	TransportStats,
	TupleStats,
} from './statsTypes';

/**
 * Data in the response to each request that the worker understands. They must
 * match the ones in `worker-rs/src/protocol.rs`.
 */
export type ChannelResponses = {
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
	'router.createDirectTransport': DirectTransportDump;
	'router.closeTransport': null;
	'router.createActiveSpeakerObserver': null;
	'router.createAudioLevelObserver': null;
	'router.closeRtpObserver': null;
	'transport.dump':
		| WebRtcTransportDump
		| PlainTransportDump
		| PipeTransportDump
		| DirectTransportDump;
	'transport.getStats': (
		TransportStats | TupleStats | CertificateStats | SctpTransportStats
	)[];
	'transport.setMaxIncomingBitrate': null;
	'transport.setMaxOutgoingBitrate': null;
	'transport.setMinOutgoingBitrate': null;
	'transport.enableTraceEvent': null;
	'transport.produce': { type: ProducerType };
	'transport.consume': {
		paused: boolean;
		producerPaused: boolean;
		score: ConsumerScore;
		preferredLayers?: ConsumerLayers;
	};
	'transport.produceData': DataProducerDump;
	'transport.consumeData': DataConsumerDump;
	'transport.closeProducer': null;
	'transport.closeConsumer': null;
	'transport.closeDataProducer': null;
	'transport.closeDataConsumer': null;
	'webRtcTransport.connect': { dtlsLocalRole: DtlsRole };
	'webRtcTransport.restartIce': IceParameters;
	'plainTransport.connect': {
		tuple?: TransportTuple;
		rtcpTuple?: TransportTuple;
		srtpParameters?: SrtpParameters;
	};
	'pipeTransport.connect': { tuple: TransportTuple };
	'producer.dump': ProducerDump;
	'producer.getStats': (
		InboundRtpStats | RemoteOutboundRtpStats | CodecStats
	)[];
	'producer.pause': null;
	'producer.resume': null;
	'producer.enableTraceEvent': null;
	'consumer.dump': ConsumerDump;
	'consumer.getStats': (
		OutboundRtpStats | RemoteInboundRtpStats | CodecStats
	)[];
	'consumer.pause': null;
	'consumer.resume': null;
	// Simple and pipe Consumers have no preferred layers.
	'consumer.setPreferredLayers': ConsumerLayers | null;
	'consumer.setPriority': number;
	'consumer.requestKeyFrame': null;
	'consumer.enableTraceEvent': null;
	'dataProducer.dump': DataProducerDump;
	'dataProducer.getStats': DataProducerStats[];
	'dataProducer.pause': null;
	'dataProducer.resume': null;
	'dataConsumer.dump': DataConsumerDump;
	'dataConsumer.getStats': DataConsumerStats[];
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
};

export type ChannelRequestMethod = keyof ChannelResponses;

/**
 * Notifications sent to the worker.
 */
export type ChannelNotificationEvent =
	'worker.close' | 'transport.sendRtcp' | 'producer.send' | 'dataProducer.send';

/**
 * Notification sent by the worker.
 */
export type ChannelNotification = (
	| { event: 'worker.running' }
	| { event: 'transport.sctpStateChange'; data: { sctpState: SctpState } }
	| {
			event: 'transport.sctpNegotiatedCapabilities';
			data: { negotiatedCapabilities: SctpNegotiatedCapabilities };
	  }
	| { event: 'transport.trace'; data: TransportTraceEventData }
	| {
			event: 'webRtcTransport.iceSelectedTupleChange';
			data: { tuple: TransportTuple };
	  }
	| {
			event: 'webRtcTransport.iceStateChange';
			data: { iceState: IceState };
	  }
	| {
			event: 'webRtcTransport.dtlsStateChange';
			data: { dtlsState: DtlsState; remoteCert?: string };
	  }
	| { event: 'plainTransport.tuple'; data: { tuple: TransportTuple } }
	| { event: 'plainTransport.rtcpTuple'; data: { tuple: TransportTuple } }
	| { event: 'directTransport.rtcp' }
	| {
			event: 'activeSpeakerObserver.dominantSpeaker';
			data: { producerId: string };
	  }
	| {
			event: 'audioLevelObserver.volumes';
			data: { volumes: { producerId: string; volume: number }[] };
	  }
	| { event: 'audioLevelObserver.silence' }
	| {
			event: 'producer.score';
			data: {
				scores: (Omit<ProducerScore, 'rid'> & { rid: string | null })[];
			};
	  }
	| {
			event: 'producer.videoOrientationChange';
			data: ProducerVideoOrientation;
	  }
	| { event: 'producer.trace'; data: ProducerTraceEventData }
	| { event: 'consumer.producerPause' }
	| { event: 'consumer.producerResume' }
	| { event: 'consumer.producerClose' }
	| { event: 'consumer.layersChange'; data: { layers?: ConsumerLayers } }
	| { event: 'consumer.score'; data: ConsumerScore }
	| { event: 'consumer.trace'; data: ConsumerTraceEventData }
	| { event: 'consumer.rtp' }
	| {
			event: 'dataConsumer.bufferedAmountLow';
			data: { bufferedAmount: number };
	  }
	| { event: 'dataConsumer.sctpSendBufferFull' }
	| { event: 'dataConsumer.dataProducerPause' }
	| { event: 'dataConsumer.dataProducerResume' }
	| { event: 'dataConsumer.dataProducerClose' }
	| { event: 'dataConsumer.message'; data: { ppid: number } }
) & {
	/**
	 * Binary data of 'directTransport.rtcp', 'consumer.rtp' and
	 * 'dataConsumer.message'.
	 */
	payload?: Buffer;
};
