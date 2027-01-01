// Generated from `worker-rs/src/protocol.rs`, do not edit it. To update it run:
//
//     UPDATE_TYPESCRIPT=1 cargo test -p mediasoup-worker --lib typescript

export type AudioLevelVolume = { producerId: string, volume: number, };

export type BitrateRequest = { bitrate: number, };

export type CertificateStats = { id: string, timestamp: number, fingerprint: string, fingerprintAlgorithm: DtlsFingerprintAlgorithm, base64Certificate: string, };

export type CodecStats = { id: string, timestamp: number, transportId: string, payloadType: number, mimeType: MimeType, clockRate: number, channels?: number, sdpFmtpLine?: string, };

export type ConsumerDump = { id: string, type: ConsumerType, producerId: string, kind: MediaKind, rtpParameters: RtpParametersDump, consumableRtpEncodings: Array<RtpEncodingParameters>, supportedCodecPayloadTypes: Array<number>, traceEventTypes: Array<ConsumerTraceEventType>, paused: boolean, producerPaused: boolean, priority: number, rtpStreams: Array<RtpStreamDump>, preferredSpatialLayer: number, targetSpatialLayer: number, currentSpatialLayer: number, preferredTemporalLayer: number, targetTemporalLayer: number, currentTemporalLayer: number, };

export type ConsumerFirTraceInfo = { ssrc: number, };

export type ConsumerIdRequest = { consumerId: string, };

export type ConsumerKeyFrameTraceInfo = { rtpPacket: RtpPacketDump, isRtx: boolean, };

export type ConsumerLayers = { spatialLayer: number, temporalLayer?: number, };

export type ConsumerPliTraceInfo = { ssrc: number, };

export type ConsumerRtpTraceInfo = { rtpPacket: RtpPacketDump, isRtx: boolean, };

export type ConsumerScore = { score: number, producerScore: number, producerScores: Array<number>, };

export type ConsumerSetPriorityRequest = { priority: number, };

export type ConsumerTraceEventData = { "type": "rtp", timestamp: number, direction: ConsumerTraceEventDirection, info: ConsumerRtpTraceInfo, }
	| { "type": "keyframe", timestamp: number, direction: ConsumerTraceEventDirection, info: ConsumerKeyFrameTraceInfo, }
	| { "type": "nack", timestamp: number, direction: ConsumerTraceEventDirection, }
	| { "type": "pli", timestamp: number, direction: ConsumerTraceEventDirection, info: ConsumerPliTraceInfo, }
	| { "type": "fir", timestamp: number, direction: ConsumerTraceEventDirection, info: ConsumerFirTraceInfo, };

export type ConsumerTraceEventDirection = "in" | "out";

export type ConsumerTraceEventType = "rtp" | "keyframe" | "nack" | "pli" | "fir";

export type ConsumerType = "simple" | "simulcast" | "svc" | "pipe";

export type DataConsumerDump = { id: string, paused: boolean, dataProducerPaused: boolean, subchannels: Array<number>, dataProducerId: string, type: DataConsumerType, sctpStreamParameters?: SctpStreamParameters, label: string, protocol: string, bufferedAmount: number, bufferedAmountLowThreshold: number, };

export type DataConsumerIdRequest = { dataConsumerId: string, };

export type DataConsumerSendRequest = { ppid: number, };

export type DataConsumerSetBufferedAmountLowThresholdRequest = { threshold: number, };

export type DataConsumerSetSubchannelsRequest = { subchannels: Array<number>, };

export type DataConsumerStats = { id: string, timestamp: number, label: string, protocol: string, sctpStreamId?: number, sctpState?: SctpState, messagesSent: number, bytesSent: number, bufferedAmount: number, };

export type DataConsumerType = "sctp" | "direct";

export type DataProducerDump = { id: string, paused: boolean, type: DataProducerType, sctpStreamParameters?: SctpStreamParameters, label: string, protocol: string, };

export type DataProducerIdRequest = { dataProducerId: string, };

export type DataProducerSendNotification = { ppid: number, subchannels?: Array<number>, requiredSubchannel?: number | null, ignoredSubchannel?: number | null, };

export type DataProducerStats = { id: string, timestamp: number, label: string, protocol: string, sctpStreamId?: number, sctpState?: SctpState, messagesReceived: number, bytesReceived: number, };

export type DataProducerType = "sctp" | "direct";

export type DtlsFingerprint = { algorithm: DtlsFingerprintAlgorithm, value: string, };

export type DtlsFingerprintAlgorithm = "sha-1" | "sha-224" | "sha-256" | "sha-384" | "sha-512";

export type DtlsParameters = { role?: DtlsRole, fingerprints: Array<DtlsFingerprint>, };

export type DtlsRole = "auto" | "client" | "server";

export type DtlsState = "new" | "connecting" | "connected" | "failed" | "closed";

export type DumpEntries<K, V> = { key: K, values: Array<V>, };

export type DumpEntry<K, V> = { key: K, value: V, };

export type EnableTraceEventRequest<T> = { events: Array<T>, };

export type IceCandidate = { foundation: string, priority: number, address: string, protocol: TransportProtocol, port: number, type: IceCandidateType, tcpType?: IceCandidateTcpType, };

export type IceCandidateTcpType = "passive";

export type IceCandidateType = "host";

export type IceParameters = { usernameFragment: string, password: string, iceLite: boolean, };

export type IceRole = "controlled" | "controlling";

export type IceState = "new" | "connected" | "completed" | "disconnected" | "closed";

export type InboundRtpStats = { id: string, timestamp: number, ssrc: number, kind: MediaKind, transportId: string, codecId: string, remoteId?: string, mid?: string, rid?: string, rtxSsrc?: number, packetsReceived: number, bytesReceived: number, headerBytesReceived: number, packetsLost: number, fractionLost: number, jitter: number, packetsDiscarded: number, packetsFailedDecryption: number, retransmittedPacketsReceived?: number, retransmittedBytesReceived?: number, packetsRepaired: number, nackCount: number, pliCount: number, firCount: number, lastPacketReceivedTimestamp?: number, voiceActivityFlag?: boolean, score: number, recvBitrate: number, recvBitrateByLayer?: { [key in string]: number }, };

export type KeyValueParameters = Record<string, RtpCodecParametersParametersValue>;

export type ListenInfo = { protocol: TransportProtocol, ip: string, announcedAddress?: string | null, exposeInternalIp?: boolean, port?: number, portRange?: PortRange, flags?: Partial<SocketFlags>, sendBufferSize?: number, recvBufferSize?: number, tcpValidationTimeoutMs?: number, };

export type MediaKind = "audio" | "video";

export type MimeType = MimeTypeAudio | MimeTypeVideo;

export type MimeTypeAudio = "audio/opus" | "audio/multiopus" | "audio/PCMU" | "audio/PCMA" | "audio/ISAC" | "audio/G722" | "audio/iLBC" | "audio/SILK" | "audio/CN" | "audio/telephone-event" | "audio/rtx" | "audio/red";

export type MimeTypeVideo = "video/VP8" | "video/VP9" | "video/H264" | "video/H265" | "video/AV1" | "video/rtx" | "video/red" | "video/ulpfec";

export type OutboundRtpStats = { id: string, timestamp: number, ssrc: number, kind: MediaKind, transportId: string, codecId: string, remoteId?: string, mid?: string, rid?: string, rtxSsrc?: number, active: boolean, scalabilityMode?: string, lastPacketSentTimestamp?: number, voiceActivityFlag?: boolean, packetsSent: number, bytesSent: number, headerBytesSent: number, retransmittedPacketsSent: number, retransmittedBytesSent: number, packetsDiscardedOnSend: number, bytesDiscardedOnSend: number, nackCount: number, pliCount: number, firCount: number, score: number, sendBitrate: number, };

export type OwnerNotification = { "event": "worker.close" }
	| { "event": "transport.sendRtcp", "data": {  } }
	| { "event": "producer.send", "data": {  } }
	| { "event": "dataProducer.send", "data": DataProducerSendNotification };

export type PipeTransportConnectRequest = { ip: string, port: number, srtpParameters?: SrtpParameters | null, };

export type PipeTransportDump = { tuple: TransportTuple, rtx: boolean, srtpParameters?: SrtpParameters, id: string, producerIds: Array<string>, consumerIds: Array<string>, mapSsrcConsumerId: Array<DumpEntry<number, string>>, mapRtxSsrcConsumerId: Array<DumpEntry<number, string>>, recvRtpExtensionMapping: RtpExtensionMapping, rtpListener: RtpListenerDump, maxSendMessageSize: number, maxReceiveMessageSize: number, dataProducerIds: Array<string>, dataConsumerIds: Array<string>, sctpParameters?: SctpParameters, sctpState?: SctpState, sctpNegotiatedCapabilities?: SctpNegotiatedCapabilities, sctpListener?: SctpListenerDump, traceEventTypes: Array<TransportTraceEventType>, };

export type PlainTransportConnectRequest = { ip?: string | null, port?: number | null, rtcpPort?: number | null, srtpParameters?: SrtpParameters | null, };

export type PlainTransportConnectResponse = { tuple?: TransportTuple, rtcpTuple?: TransportTuple, srtpParameters?: SrtpParameters, };

export type PlainTransportDump = { rtcpMux: boolean, comedia: boolean, tuple: TransportTuple, rtcpTuple?: TransportTuple, srtpParameters?: SrtpParameters, id: string, producerIds: Array<string>, consumerIds: Array<string>, mapSsrcConsumerId: Array<DumpEntry<number, string>>, mapRtxSsrcConsumerId: Array<DumpEntry<number, string>>, recvRtpExtensionMapping: RtpExtensionMapping, rtpListener: RtpListenerDump, maxSendMessageSize: number, maxReceiveMessageSize: number, dataProducerIds: Array<string>, dataConsumerIds: Array<string>, sctpParameters?: SctpParameters, sctpState?: SctpState, sctpNegotiatedCapabilities?: SctpNegotiatedCapabilities, sctpListener?: SctpListenerDump, traceEventTypes: Array<TransportTraceEventType>, };

export type PortRange = { min: number, max: number, };

export type ProducerDump = { id: string, kind: MediaKind, type: ProducerType, rtpParameters: RtpParametersDump, rtpMapping: RtpCodecsEncodingsMapping, rtpStreams: Array<RtpStreamDump>, traceEventTypes: Array<ProducerTraceEventType>, paused: boolean, };

export type ProducerFirTraceInfo = { ssrc: number, };

export type ProducerIdRequest = { producerId: string, };

export type ProducerKeyFrameTraceInfo = { rtpPacket: RtpPacketDump, isRtx: boolean, };

export type ProducerLayers = { spatialLayer: number, };

export type ProducerPliTraceInfo = { ssrc: number, };

export type ProducerRtpTraceInfo = { rtpPacket: RtpPacketDump, isRtx: boolean, };

export type ProducerScore = { encodingIdx: number, ssrc: number, rid: string | null, score: number, };

export type ProducerSrTraceInfo = { ssrc: number, ntpSec: number, ntpFrac: number, rtpTs: number, packetCount: number, octetCount: number, };

export type ProducerTraceEventData = { "type": "rtp", timestamp: number, direction: ProducerTraceEventDirection, info: ProducerRtpTraceInfo, }
	| { "type": "keyframe", timestamp: number, direction: ProducerTraceEventDirection, info: ProducerKeyFrameTraceInfo, }
	| { "type": "nack", timestamp: number, direction: ProducerTraceEventDirection, }
	| { "type": "pli", timestamp: number, direction: ProducerTraceEventDirection, info: ProducerPliTraceInfo, }
	| { "type": "fir", timestamp: number, direction: ProducerTraceEventDirection, info: ProducerFirTraceInfo, }
	| { "type": "sr", timestamp: number, direction: ProducerTraceEventDirection, info: ProducerSrTraceInfo, };

export type ProducerTraceEventDirection = "in" | "out";

export type ProducerTraceEventType = "rtp" | "keyframe" | "nack" | "pli" | "fir" | "sr";

export type ProducerType = "simple" | "simulcast" | "svc";

export type ProducerVideoOrientation = { camera: boolean, flip: boolean, rotation: Rotation, };

export type RemoteInboundRtpStats = { id: string, timestamp: number, ssrc: number, kind: MediaKind, transportId: string, codecId: string, localId: string, packetsReceived: number, packetsLost: number, fractionLost: number, reportsReceived: number, jitter: number, roundTripTime?: number, totalRoundTripTime?: number, roundTripTimeMeasurements?: number, };

export type RemoteOutboundRtpStats = { id: string, timestamp: number, ssrc: number, kind: MediaKind, transportId: string, codecId: string, localId: string, packetsSent: number, bytesSent: number, remoteTimestamp?: number, reportsSent: number, roundTripTime?: number, totalRoundTripTime?: number, roundTripTimeMeasurements?: number, };

export type RequestBody = { "method": "worker.dump" }
	| { "method": "worker.getResourceUsage" }
	| { "method": "worker.updateSettings", "data": WorkerUpdateSettingsRequest }
	| { "method": "worker.createRouter", "data": RouterIdRequest }
	| { "method": "worker.closeRouter", "data": RouterIdRequest }
	| { "method": "worker.createWebRtcServer", "data": WorkerCreateWebRtcServerRequest }
	| { "method": "worker.closeWebRtcServer", "data": WebRtcServerIdRequest }
	| { "method": "webRtcServer.dump" }
	| { "method": "router.dump" }
	| { "method": "router.createWebRtcTransport", "data": RouterCreateWebRtcTransportRequest }
	| { "method": "router.createPlainTransport", "data": RouterCreatePlainTransportRequest }
	| { "method": "router.createPipeTransport", "data": RouterCreatePipeTransportRequest }
	| { "method": "router.createDirectTransport", "data": RouterCreateDirectTransportRequest }
	| { "method": "router.closeTransport", "data": TransportIdRequest }
	| { "method": "router.createActiveSpeakerObserver", "data": RouterCreateActiveSpeakerObserverRequest }
	| { "method": "router.createAudioLevelObserver", "data": RouterCreateAudioLevelObserverRequest }
	| { "method": "router.closeRtpObserver", "data": RtpObserverIdRequest }
	| { "method": "transport.dump" }
	| { "method": "transport.getStats" }
	| { "method": "transport.setMaxIncomingBitrate", "data": BitrateRequest }
	| { "method": "transport.setMaxOutgoingBitrate", "data": BitrateRequest }
	| { "method": "transport.setMinOutgoingBitrate", "data": BitrateRequest }
	| { "method": "transport.enableTraceEvent", "data": EnableTraceEventRequest<TransportTraceEventType> }
	| { "method": "transport.produce", "data": TransportProduceRequest }
	| { "method": "transport.consume", "data": TransportConsumeRequest }
	| { "method": "transport.produceData", "data": TransportProduceDataRequest }
	| { "method": "transport.consumeData", "data": TransportConsumeDataRequest }
	| { "method": "transport.closeProducer", "data": ProducerIdRequest }
	| { "method": "transport.closeConsumer", "data": ConsumerIdRequest }
	| { "method": "transport.closeDataProducer", "data": DataProducerIdRequest }
	| { "method": "transport.closeDataConsumer", "data": DataConsumerIdRequest }
	| { "method": "webRtcTransport.connect", "data": WebRtcTransportConnectRequest }
	| { "method": "webRtcTransport.restartIce" }
	| { "method": "plainTransport.connect", "data": PlainTransportConnectRequest }
	| { "method": "pipeTransport.connect", "data": PipeTransportConnectRequest }
	| { "method": "producer.dump" }
	| { "method": "producer.getStats" }
	| { "method": "producer.pause" }
	| { "method": "producer.resume" }
	| { "method": "producer.enableTraceEvent", "data": EnableTraceEventRequest<ProducerTraceEventType> }
	| { "method": "consumer.dump" }
	| { "method": "consumer.getStats" }
	| { "method": "consumer.pause" }
	| { "method": "consumer.resume" }
	| { "method": "consumer.setPreferredLayers", "data": ConsumerLayers }
	| { "method": "consumer.setPriority", "data": ConsumerSetPriorityRequest }
	| { "method": "consumer.requestKeyFrame" }
	| { "method": "consumer.enableTraceEvent", "data": EnableTraceEventRequest<ConsumerTraceEventType> }
	| { "method": "dataProducer.dump" }
	| { "method": "dataProducer.getStats" }
	| { "method": "dataProducer.pause" }
	| { "method": "dataProducer.resume" }
	| { "method": "dataConsumer.dump" }
	| { "method": "dataConsumer.getStats" }
	| { "method": "dataConsumer.pause" }
	| { "method": "dataConsumer.resume" }
	| { "method": "dataConsumer.getBufferedAmount" }
	| { "method": "dataConsumer.setBufferedAmountLowThreshold", "data": DataConsumerSetBufferedAmountLowThresholdRequest }
	| { "method": "dataConsumer.send", "data": DataConsumerSendRequest }
	| { "method": "dataConsumer.setSubchannels", "data": DataConsumerSetSubchannelsRequest }
	| { "method": "dataConsumer.addSubchannel", "data": SubchannelRequest }
	| { "method": "dataConsumer.removeSubchannel", "data": SubchannelRequest }
	| { "method": "rtpObserver.pause" }
	| { "method": "rtpObserver.resume" }
	| { "method": "rtpObserver.addProducer", "data": ProducerIdRequest }
	| { "method": "rtpObserver.removeProducer", "data": ProducerIdRequest };

export type ResponseData = null | WorkerDump | WorkerResourceUsage | WebRtcServerDump | RouterDump | WebRtcTransportDump | PlainTransportDump | PipeTransportDump | TransportBaseDump | ProducerDump | ConsumerDump | DataProducerDump | DataConsumerDump | Array<Stats> | { type: ProducerType, wantedLayers?: ProducerLayers, } | TransportConsumeResponse | { dtlsLocalRole: DtlsRole, } | IceParameters | PlainTransportConnectResponse | { tuple: TransportTuple, } | ConsumerLayers | null | number | number | Array<number>;

export type Rotation = 0 | 90 | 180 | 270;

export type RouterCreateActiveSpeakerObserverRequest = { rtpObserverId: string, interval: number, };

export type RouterCreateAudioLevelObserverRequest = { rtpObserverId: string, maxEntries: number, threshold: number, interval: number, };

export type RouterCreateDirectTransportRequest = { transportId: string, base: Partial<TransportOptions>, };

export type RouterCreatePipeTransportRequest = { transportId: string, base: Partial<TransportOptions>, listenInfo: ListenInfo, enableRtx: boolean, enableSrtp: boolean, };

export type RouterCreatePlainTransportRequest = { transportId: string, base: Partial<TransportOptions>, listenInfo: ListenInfo, rtcpListenInfo?: ListenInfo | null, comedia: boolean, enableSrtp: boolean, srtpCryptoSuite?: SrtpCryptoSuite | null, };

export type RouterCreateWebRtcTransportRequest = { transportId: string, base: Partial<TransportOptions>, listen: WebRtcTransportListen, enableUdp: boolean, enableTcp: boolean, preferUdp: boolean, preferTcp: boolean, iceConsentTimeout: number, };

export type RouterDump = { id: string, transportIds: Array<string>, rtpObserverIds: Array<string>, mapProducerIdConsumerIds: Array<DumpEntries<string, string>>, mapConsumerIdProducerId: Array<DumpEntry<string, string>>, mapProducerIdObserverIds: Array<DumpEntries<string, string>>, mapDataProducerIdDataConsumerIds: Array<DumpEntries<string, string>>, mapDataConsumerIdDataProducerId: Array<DumpEntry<string, string>>, };

export type RouterIdRequest = { routerId: string, };

export type RtcpFeedback = { type: string, parameter?: string | null, };

export type RtcpFeedbackDump = { type: string, parameter?: string, };

export type RtcpParameters = { cname?: string, reducedSize?: boolean, };

export type RtpCodecParameters = { mimeType: string, payloadType: number, clockRate: number, channels?: number | null, parameters?: KeyValueParameters, rtcpFeedback?: Array<RtcpFeedback>, };

export type RtpCodecParametersDump = { mimeType: MimeType, payloadType: number, clockRate: number, channels?: number, parameters: RtpCodecParametersParameters, rtcpFeedback: Array<RtcpFeedbackDump>, };

export type RtpCodecParametersParameters = { [key in string]: RtpCodecParametersParametersValue };

export type RtpCodecParametersParametersValue = string | number | number;

export type RtpCodecsEncodingsMapping = { codecs: Array<RtpCodecsEncodingsMappingCodec>, encodings: Array<RtpCodecsEncodingsMappingEncoding>, };

export type RtpCodecsEncodingsMappingCodec = { payloadType: number, mappedPayloadType: number, };

export type RtpCodecsEncodingsMappingEncoding = { ssrc?: number, rid?: string, mappedSsrc: number, };

export type RtpEncodingParameters = { ssrc?: number, rid?: string, codecPayloadType?: number, rtx?: RtpEncodingParametersRtx, dtx?: boolean, scalabilityMode?: string, maxBitrate?: number, };

export type RtpEncodingParametersRtx = { ssrc: number, };

export type RtpExtensionMapping = { mid?: number, rid?: number, rrid?: number, absSendTime?: number, transportWideCc01?: number, ssrcAudioLevel?: number, dependencyDescriptor?: number, videoOrientation?: number, absCaptureTime?: number, playoutDelay?: number, mediasoupPacketId?: number, };

export type RtpHeaderExtensionParameters = { uri: RtpHeaderExtensionUri, id: number, encrypt?: boolean, parameters?: RtpCodecParametersParameters, };

export type RtpHeaderExtensionParametersDump = { uri: RtpHeaderExtensionUri, id: number, encrypt: boolean, parameters: RtpCodecParametersParameters, };

export type RtpHeaderExtensionUri = "urn:ietf:params:rtp-hdrext:sdes:mid" | "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id" | "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id" | "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time" | "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01" | "urn:ietf:params:rtp-hdrext:ssrc-audio-level" | "https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension" | "urn:3gpp:video-orientation" | "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time" | "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay" | "urn:mediasoup:params:rtp-hdrext:packet-id";

export type RtpListenerDump = { ssrcTable: Array<DumpEntry<number, string>>, midTable: Array<DumpEntry<string, string>>, ridTable: Array<DumpEntry<string, string>>, };

export type RtpObserverIdRequest = { rtpObserverId: string, };

export type RtpPacketDump = { payloadType: number, sequenceNumber: number, timestamp: number, marker: boolean, ssrc: number, size: number, payloadSize: number, mid?: string, rid?: string, rrid?: string, wideSequenceNumber?: number, isKeyFrame: boolean, spatialLayer?: number, temporalLayer?: number, };

export type RtpParameters = { mid?: string | null, codecs: Array<RtpCodecParameters>, headerExtensions?: Array<RtpHeaderExtensionParameters>, encodings?: Array<RtpEncodingParameters>, rtcp?: RtcpParameters, msid?: string | null, };

export type RtpParametersDump = { mid?: string, codecs: Array<RtpCodecParametersDump>, headerExtensions: Array<RtpHeaderExtensionParametersDump>, encodings: Array<RtpEncodingParameters>, rtcp: RtcpParameters, msid?: string, };

export type RtpStreamDump = { params: RtpStreamParams, score: number, };

export type RtpStreamParams = { encodingIdx: number, ssrc: number, payloadType: number, mimeType: MimeType, clockRate: number, rid?: string, cname: string, rtxSsrc?: number, rtxPayloadType?: number, useNack: boolean, usePli: boolean, useFir: boolean, useInBandFec: boolean, useDtx: boolean, spatialLayers: number, temporalLayers: number, };

export type SctpListenerDump = { streamIdTable: Array<DumpEntry<number, string>>, };

export type SctpNegotiatedCapabilities = { negotiatedMaxOutboundStreams: number, negotiatedMaxInboundStreams: number, };

export type SctpParameters = { port: number, maxSendMessageSize: number, maxReceiveMessageSize: number, sendBufferSize: number, perStreamSendQueueLimit: number, maxReceiverWindowBufferSize: number, isDataChannel: boolean, };

export type SctpState = "new" | "connecting" | "connected" | "failed" | "closed";

export type SctpStreamParameters = { streamId: number, ordered: boolean, maxPacketLifeTime?: number, maxRetransmits?: number, };

export type SctpStreamParametersRequest = { streamId: number, ordered?: boolean | null, maxPacketLifeTime?: number | null, maxRetransmits?: number | null, };

export type SctpTransportStats = { id: string, timestamp: number, transportId: string, state: SctpState, smoothedRoundTripTime?: number, congestionWindow: number, receiverWindow: number, mtu: number, unackData: number, packetsSent: number, packetsReceived: number, messagesSent: number, messagesReceived: number, retransmittedPacketsSent: number, retransmittedBytesSent: number, };

export type SctpZeroChecksum = "sctp-over-dtls" | "trusted-network" | "none";

export type SocketFlags = { ipv6Only: boolean, udpReusePort: boolean, };

export type SrtpCryptoSuite = "AEAD_AES_256_GCM" | "AEAD_AES_128_GCM" | "AES_CM_128_HMAC_SHA1_80" | "AES_CM_128_HMAC_SHA1_32";

export type SrtpParameters = { cryptoSuite: SrtpCryptoSuite, keyBase64: string, };

export type Stats = { "type": "transport" } & TransportStats
	| { "type": "tuple" } & TupleStats
	| { "type": "certificate" } & CertificateStats
	| { "type": "inbound-rtp" } & InboundRtpStats
	| { "type": "remote-outbound-rtp" } & RemoteOutboundRtpStats
	| { "type": "outbound-rtp" } & OutboundRtpStats
	| { "type": "remote-inbound-rtp" } & RemoteInboundRtpStats
	| { "type": "codec" } & CodecStats
	| { "type": "sctp-transport" } & SctpTransportStats
	| { "type": "data-producer" } & DataProducerStats
	| { "type": "data-consumer" } & DataConsumerStats;

export type SubchannelRequest = { subchannel: number, };

export type TransportBaseDump = { id: string, producerIds: Array<string>, consumerIds: Array<string>, mapSsrcConsumerId: Array<DumpEntry<number, string>>, mapRtxSsrcConsumerId: Array<DumpEntry<number, string>>, recvRtpExtensionMapping: RtpExtensionMapping, rtpListener: RtpListenerDump, maxSendMessageSize: number, maxReceiveMessageSize: number, dataProducerIds: Array<string>, dataConsumerIds: Array<string>, sctpParameters?: SctpParameters, sctpState?: SctpState, sctpNegotiatedCapabilities?: SctpNegotiatedCapabilities, sctpListener?: SctpListenerDump, traceEventTypes: Array<TransportTraceEventType>, };

export type TransportBweTraceInfo = { desiredBitrate: number, minBitrate: number, maxBitrate: number, availableBitrate: number, };

export type TransportConsumeDataRequest = { dataConsumerId: string, dataProducerId: string, type: DataConsumerType, sctpStreamParameters?: SctpStreamParametersRequest | null, label: string, protocol: string, paused: boolean, subchannels?: Array<number>, };

export type TransportConsumeRequest = { consumerId: string, producerId: string, kind: MediaKind, rtpParameters: RtpParameters, type: ConsumerType, consumableRtpEncodings: Array<RtpEncodingParameters>, paused: boolean, preferredLayers?: ConsumerLayers | null, ignoreDtx: boolean, codecsMapping?: Array<RtpCodecsEncodingsMappingCodec>, };

export type TransportConsumeResponse = { paused: boolean, producerPaused: boolean, score: ConsumerScore, preferredLayers?: ConsumerLayers, };

export type TransportIdRequest = { transportId: string, };

export type TransportOptions = { enableBwe: boolean, initialAvailableOutgoingBitrate?: number | null, maxIncomingBitrate?: number | null, maxOutgoingBitrate?: number | null, minOutgoingBitrate?: number | null, enableL4s: boolean, enableSctp: boolean, maxSendMessageSize: number, maxReceiveMessageSize: number, sctpSendBufferSize: number, sctpPerStreamSendQueueLimit: number, sctpMaxReceiverWindowBufferSize: number, sctpDefaultStreamBufferedAmountLowThreshold: number, sctpZeroChecksum: SctpZeroChecksum, isDataChannel: boolean, };

export type TransportProduceDataRequest = { dataProducerId: string, type: DataProducerType, sctpStreamParameters?: SctpStreamParametersRequest | null, label: string, protocol: string, paused: boolean, };

export type TransportProduceRequest = { producerId: string, kind: MediaKind, rtpParameters: RtpParameters, rtpMapping: RtpCodecsEncodingsMapping, paused: boolean, keyFrameRequestDelay?: number | null, enableMediasoupPacketIdHeaderExtension: boolean, };

export type TransportProtocol = "udp" | "tcp";

export type TransportStats = { id: string, timestamp: number, packetsReceived: number, packetsSent: number, bytesReceived: number, bytesSent: number, recvBitrate: number, sendBitrate: number, rtpBytesReceived: number, rtpBytesSent: number, recvRtpBitrate: number, sendRtpBitrate: number, retransmittedRtpBytesReceived: number, retransmittedRtpBytesSent: number, recvRetransmittedRtpBitrate: number, sendRetransmittedRtpBitrate: number, probationRtpBytesSent: number, sendProbationRtpBitrate: number, availableOutgoingBitrate?: number, availableIncomingBitrate?: number, ccfbMessagesSent: number, ccfbMessagesReceived: number, roundTripTime?: number, iceRole?: IceRole, iceLocalUsernameFragment?: string, iceState?: IceState, selectedTupleId?: string, selectedTupleChanges?: number, dtlsState?: DtlsState, dtlsRole?: TransportStatsDtlsRole, tlsVersion?: TransportStatsTlsVersion, dtlsCipher?: string, tlsGroup?: string, localCertificateId?: string, remoteCertificateId?: string, srtpCipher?: TransportStatsSrtpCipher, sctpState?: SctpState, };

export type TransportStatsDtlsRole = "client" | "server" | "unknown";

export type TransportStatsSrtpCipher = "SRTP_AES128_CM_HMAC_SHA1_80" | "SRTP_AES128_CM_HMAC_SHA1_32" | "SRTP_AEAD_AES_128_GCM" | "SRTP_AEAD_AES_256_GCM";

export type TransportStatsTlsVersion = "FEFD" | "FEFC";

export type TransportTraceEventData = { "type": "probation", timestamp: number, direction: TransportTraceEventDirection, info: RtpPacketDump, }
	| { "type": "bwe", timestamp: number, direction: TransportTraceEventDirection, info: TransportBweTraceInfo, };

export type TransportTraceEventDirection = "in" | "out";

export type TransportTraceEventType = "probation" | "bwe";

export type TransportTuple = { localAddress: string, localPort: number, remoteIp: string, remotePort: number, protocol: TransportProtocol, } | { localAddress: string, localPort: number, protocol: TransportProtocol, };

export type TupleStats = { id: string, timestamp: number, transportId: string, localAddress: string, localPort: number, remoteIp: string, remotePort: number, protocol: TransportProtocol, rtcp?: boolean, };

export type WebRtcServerDump = { id: string, udpSockets: Array<WebRtcServerDumpIpPort>, tcpServers: Array<WebRtcServerDumpIpPort>, webRtcTransportIds: Array<string>, localIceUsernameFragments: Array<WebRtcServerDumpIceUsernameFragment>, };

export type WebRtcServerDumpIceUsernameFragment = { localIceUsernameFragment: string, webRtcTransportId: string, };

export type WebRtcServerDumpIpPort = { ip: string, port: number, };

export type WebRtcServerIdRequest = { webRtcServerId: string, };

export type WebRtcTransportConnectRequest = { dtlsParameters: DtlsParameters, };

export type WebRtcTransportDump = { iceRole: IceRole, iceParameters: IceParameters, iceCandidates: Array<IceCandidate>, iceState: IceState, iceSelectedTuple?: TransportTuple, dtlsParameters: DtlsParameters, dtlsState: DtlsState, id: string, producerIds: Array<string>, consumerIds: Array<string>, mapSsrcConsumerId: Array<DumpEntry<number, string>>, mapRtxSsrcConsumerId: Array<DumpEntry<number, string>>, recvRtpExtensionMapping: RtpExtensionMapping, rtpListener: RtpListenerDump, maxSendMessageSize: number, maxReceiveMessageSize: number, dataProducerIds: Array<string>, dataConsumerIds: Array<string>, sctpParameters?: SctpParameters, sctpState?: SctpState, sctpNegotiatedCapabilities?: SctpNegotiatedCapabilities, sctpListener?: SctpListenerDump, traceEventTypes: Array<TransportTraceEventType>, };

export type WebRtcTransportListen = { "individual": { listenInfos: Array<ListenInfo>, } }
	| { "server": { webRtcServerId: string, } };

export type WorkerCreateWebRtcServerRequest = { webRtcServerId: string, listenInfos: Array<ListenInfo>, };

export type WorkerDump = { pid: number, routerIds: Array<string>, webRtcServerIds: Array<string>, channelMessageHandlers: WorkerDumpChannelMessageHandlers, };

export type WorkerDumpChannelMessageHandlers = { channelRequestHandlers: Array<string>, channelNotificationHandlers: Array<string>, };

export type WorkerNotification = { "event": "worker.running" }
	| { "event": "transport.sctpStateChange", "data": { sctpState: SctpState, } }
	| { "event": "transport.sctpNegotiatedCapabilities", "data": { negotiatedCapabilities: SctpNegotiatedCapabilities, } }
	| { "event": "transport.trace", "data": TransportTraceEventData }
	| { "event": "webRtcTransport.iceSelectedTupleChange", "data": { tuple: TransportTuple, } }
	| { "event": "webRtcTransport.iceStateChange", "data": { iceState: IceState, } }
	| { "event": "webRtcTransport.dtlsStateChange", "data": { dtlsState: DtlsState, remoteCert?: string, } }
	| { "event": "plainTransport.tuple", "data": { tuple: TransportTuple, } }
	| { "event": "plainTransport.rtcpTuple", "data": { tuple: TransportTuple, } }
	| { "event": "directTransport.rtcp", "data": {  } }
	| { "event": "activeSpeakerObserver.dominantSpeaker", "data": { producerId: string, } }
	| { "event": "audioLevelObserver.volumes", "data": { volumes: Array<AudioLevelVolume>, } }
	| { "event": "audioLevelObserver.silence" }
	| { "event": "producer.score", "data": { scores: Array<ProducerScore>, } }
	| { "event": "producer.videoOrientationChange", "data": ProducerVideoOrientation }
	| { "event": "producer.wantedLayersChange", "data": { layers?: ProducerLayers, } }
	| { "event": "producer.trace", "data": ProducerTraceEventData }
	| { "event": "consumer.producerPause" }
	| { "event": "consumer.producerResume" }
	| { "event": "consumer.producerClose" }
	| { "event": "consumer.layersChange", "data": { layers?: ConsumerLayers, } }
	| { "event": "consumer.score", "data": ConsumerScore }
	| { "event": "consumer.trace", "data": ConsumerTraceEventData }
	| { "event": "consumer.rtp", "data": {  } }
	| { "event": "dataProducer.remoteClose" }
	| { "event": "dataConsumer.bufferedAmountLow", "data": { bufferedAmount: number, } }
	| { "event": "dataConsumer.sctpSendBufferFull" }
	| { "event": "dataConsumer.dataProducerPause" }
	| { "event": "dataConsumer.dataProducerResume" }
	| { "event": "dataConsumer.dataProducerClose" }
	| { "event": "dataConsumer.remoteClose" }
	| { "event": "dataConsumer.message", "data": { ppid: number, } };

export type WorkerResourceUsage = { ru_utime: number, ru_stime: number, ru_maxrss: number, ru_ixrss: number, ru_idrss: number, ru_isrss: number, ru_minflt: number, ru_majflt: number, ru_nswap: number, ru_inblock: number, ru_oublock: number, ru_msgsnd: number, ru_msgrcv: number, ru_nsignals: number, ru_nvcsw: number, ru_nivcsw: number, };

export type WorkerUpdateSettingsRequest = { logLevel?: string | null, logTags?: Array<string> | null, };
