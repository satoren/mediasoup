/**
 * Conversions of what the user gives into the data of the requests, so that the
 * worker gets the exact types that it expects.
 */

import type { ConsumerLayers, ConsumerTraceEventType } from './ConsumerTypes';
import type {
	DtlsFingerprintAlgorithm,
	DtlsParameters,
	DtlsRole,
} from './dtlsTypes';
import type { ProducerTraceEventType } from './ProducerTypes';
import type { RtpCodecsEncodingsMapping } from './ortc';
import type {
	RtpEncodingParameters,
	RtpHeaderExtensionUri,
	RtpParameters,
} from './rtpTypes';
import type { SctpStreamParameters, SctpZeroChecksum } from './sctpTypes';
import type { SrtpCryptoSuite, SrtpParameters } from './srtpTypes';
import type {
	TransportListenInfo,
	TransportTraceEventType,
} from './TransportTypes';
import type * as protocol from './workerProtocol';

// Greatest number that is a valid uint64.
const MAX_UINT64 = 2 ** 64 - 2048;

const DTLS_ROLES: Set<DtlsRole> = new Set(['auto', 'client', 'server']);

const DTLS_FINGERPRINT_ALGORITHMS: Set<DtlsFingerprintAlgorithm> = new Set([
	'sha-1',
	'sha-224',
	'sha-256',
	'sha-384',
	'sha-512',
]);

const RTP_HEADER_EXTENSION_URIS: Set<RtpHeaderExtensionUri> = new Set([
	'urn:ietf:params:rtp-hdrext:sdes:mid',
	'urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id',
	'urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id',
	'http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time',
	'http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01',
	'urn:ietf:params:rtp-hdrext:ssrc-audio-level',
	'https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension',
	'urn:3gpp:video-orientation',
	'http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time',
	'http://www.webrtc.org/experiments/rtp-hdrext/playout-delay',
	'urn:mediasoup:params:rtp-hdrext:packet-id',
]);

const SRTP_CRYPTO_SUITES: Set<SrtpCryptoSuite> = new Set([
	'AEAD_AES_256_GCM',
	'AEAD_AES_128_GCM',
	'AES_CM_128_HMAC_SHA1_80',
	'AES_CM_128_HMAC_SHA1_32',
]);

const SCTP_ZERO_CHECKSUMS: Set<SctpZeroChecksum> = new Set([
	'sctp-over-dtls',
	'trusted-network',
	'none',
]);

const TRANSPORT_TRACE_EVENT_TYPES: Set<TransportTraceEventType> = new Set([
	'probation',
	'bwe',
]);

const PRODUCER_TRACE_EVENT_TYPES: Set<ProducerTraceEventType> = new Set([
	'rtp',
	'keyframe',
	'nack',
	'pli',
	'fir',
	'sr',
]);

const CONSUMER_TRACE_EVENT_TYPES: Set<ConsumerTraceEventType> = new Set([
	'rtp',
	'keyframe',
	'nack',
	'pli',
	'fir',
]);

/**
 * Integers are not validated in most of the API: those that are not integers or
 * do not fit into the type used by the worker are truncated, as when writing
 * them into a typed array, rather than being rejected.
 */
export function toUint8(value: number): number {
	return value & 0xff;
}

export function toInt8(value: number): number {
	return (value << 24) >> 24;
}

export function toUint16(value: number): number {
	return value & 0xffff;
}

export function toUint32(value: number): number {
	return value >>> 0;
}

/**
 * It throws if the given value is not an integer.
 */
function toUint64(value: number): number {
	return Math.min(Number(BigInt.asUintN(64, BigInt(value))), MAX_UINT64);
}

function checkEnum<T>(values: Set<T>, value: T, name: string): T {
	if (!values.has(value)) {
		throw new TypeError(`invalid ${name}: ${value}`);
	}

	return value;
}

export function dtlsParametersToJson(
	dtlsParameters: DtlsParameters
): protocol.DtlsParameters {
	return {
		role:
			dtlsParameters.role !== undefined
				? checkEnum(DTLS_ROLES, dtlsParameters.role, 'DtlsRole')
				: 'auto',
		fingerprints: dtlsParameters.fingerprints.map(({ algorithm, value }) => ({
			algorithm: checkEnum(
				DTLS_FINGERPRINT_ALGORITHMS,
				algorithm,
				'DtlsFingerprintAlgorithm'
			),
			value,
		})),
	};
}

function rtpParametersEntriesToJson(
	parameters: Record<string, unknown>
): protocol.KeyValueParameters {
	const entries: [string, protocol.RtpCodecParametersParametersValue][] = [];

	for (const key of Object.keys(parameters)) {
		const value = parameters[key];

		if (typeof value === 'number' && !Number.isFinite(value)) {
			// There are no such numbers in JSON.
			entries.push([key, String(value)]);
		} else if (typeof value === 'number') {
			entries.push([key, value % 1 === 0 ? value | 0 : value]);
		} else if (typeof value === 'string') {
			entries.push([key, value]);
		} else {
			throw new Error(`invalid parameter type [key:'${key}', value:${value}]`);
		}
	}

	return Object.fromEntries(entries);
}

export function rtpEncodingParametersToJson(
	rtpEncodingParameters: RtpEncodingParameters[] = []
): protocol.RtpEncodingParameters[] {
	return rtpEncodingParameters.map(encoding => ({
		ssrc: encoding.ssrc ? toUint32(encoding.ssrc) : undefined,
		rid: encoding.rid,
		codecPayloadType: encoding.codecPayloadType
			? toUint8(encoding.codecPayloadType)
			: undefined,
		rtx: encoding.rtx ? { ssrc: toUint32(encoding.rtx.ssrc) } : undefined,
		dtx: encoding.dtx !== undefined ? Boolean(encoding.dtx) : undefined,
		scalabilityMode: encoding.scalabilityMode || undefined,
		maxBitrate:
			encoding.maxBitrate !== undefined
				? toUint64(encoding.maxBitrate)
				: undefined,
	}));
}

export function rtpParametersToJson(
	rtpParameters: RtpParameters
): protocol.RtpParameters {
	const { cname, reducedSize } = rtpParameters.rtcp ?? { reducedSize: true };

	return {
		mid: rtpParameters.mid,
		codecs: rtpParameters.codecs.map(codec => ({
			mimeType: codec.mimeType,
			payloadType: toUint8(codec.payloadType),
			clockRate: toUint32(codec.clockRate),
			channels: toUint8(Number(codec.channels)),
			parameters: rtpParametersEntriesToJson(codec.parameters!),
			rtcpFeedback: (codec.rtcpFeedback ?? []).map(({ type, parameter }) => ({
				type,
				parameter,
			})),
		})),
		headerExtensions: (rtpParameters.headerExtensions ?? []).map(
			headerExtension => ({
				uri: checkEnum(
					RTP_HEADER_EXTENSION_URIS,
					headerExtension.uri,
					'RtpHeaderExtensionUri'
				),
				id: toUint8(headerExtension.id),
				encrypt: Boolean(headerExtension.encrypt),
				parameters: rtpParametersEntriesToJson(headerExtension.parameters!),
			})
		),
		encodings: rtpEncodingParametersToJson(rtpParameters.encodings),
		rtcp: { cname, reducedSize: Boolean(reducedSize) },
		msid: rtpParameters.msid,
	};
}

export function rtpMappingToJson(
	rtpMapping: RtpCodecsEncodingsMapping
): protocol.RtpCodecsEncodingsMapping {
	return {
		codecs: codecsMappingToJson(rtpMapping.codecs),
		encodings: rtpMapping.encodings.map(encoding => ({
			rid: encoding.rid,
			ssrc: encoding.ssrc != null ? toUint32(encoding.ssrc) : undefined,
			mappedSsrc: toUint32(encoding.mappedSsrc),
		})),
	};
}

export function codecsMappingToJson(
	codecsMapping: RtpCodecsEncodingsMapping['codecs']
): protocol.RtpCodecsEncodingsMappingCodec[] {
	return codecsMapping.map(({ payloadType, mappedPayloadType }) => ({
		payloadType: toUint8(payloadType),
		mappedPayloadType: toUint8(mappedPayloadType),
	}));
}

export function checkSrtpCryptoSuite(
	cryptoSuite: SrtpCryptoSuite
): SrtpCryptoSuite {
	return checkEnum(SRTP_CRYPTO_SUITES, cryptoSuite, 'SrtpCryptoSuite');
}

export function srtpParametersToJson(
	srtpParameters: SrtpParameters
): protocol.SrtpParameters {
	return {
		cryptoSuite: checkSrtpCryptoSuite(srtpParameters.cryptoSuite),
		keyBase64: srtpParameters.keyBase64,
	};
}

export function checkSctpZeroChecksum(
	sctpZeroChecksum: SctpZeroChecksum
): SctpZeroChecksum {
	return checkEnum(SCTP_ZERO_CHECKSUMS, sctpZeroChecksum, 'sctpZeroChecksum');
}

export function sctpStreamParametersToJson(
	parameters: SctpStreamParameters
): protocol.SctpStreamParametersRequest {
	return {
		streamId: toUint16(parameters.streamId),
		ordered:
			parameters.ordered != null ? Boolean(parameters.ordered) : undefined,
		maxPacketLifeTime:
			typeof parameters.maxPacketLifeTime === 'number'
				? toUint16(parameters.maxPacketLifeTime)
				: undefined,
		maxRetransmits:
			typeof parameters.maxRetransmits === 'number'
				? toUint16(parameters.maxRetransmits)
				: undefined,
	};
}

export function listenInfoToJson(
	listenInfo: TransportListenInfo
): protocol.ListenInfo {
	const {
		portRange = { min: 0, max: 0 },
		flags = {},
		port = 0,
		sendBufferSize = 0,
		recvBufferSize = 0,
		tcpValidationTimeoutMs = 10000,
	} = listenInfo;

	return {
		// NOTE: Although `protocol` is mandatory in the types, JavaScript apps can
		// omit it, which has always meant UDP.
		protocol: listenInfo.protocol === 'tcp' ? 'tcp' : 'udp',
		ip: listenInfo.ip,
		announcedAddress: listenInfo.announcedAddress,
		exposeInternalIp: Boolean(listenInfo.exposeInternalIp),
		port: toUint16(port),
		portRange: { min: toUint16(portRange.min), max: toUint16(portRange.max) },
		flags: {
			ipv6Only: Boolean(flags.ipv6Only),
			udpReusePort: Boolean(flags.udpReusePort),
		},
		sendBufferSize: toUint32(sendBufferSize),
		recvBufferSize: toUint32(recvBufferSize),
		tcpValidationTimeoutMs: toUint32(tcpValidationTimeoutMs),
	};
}

export function consumerLayersToJson(
	layers: ConsumerLayers
): protocol.ConsumerLayers {
	return {
		spatialLayer: toUint8(layers.spatialLayer),
		temporalLayer:
			layers.temporalLayer != null ? toUint8(layers.temporalLayer) : undefined,
	};
}

export function checkTransportTraceEventType(
	eventType: TransportTraceEventType
): TransportTraceEventType {
	return checkEnum(
		TRANSPORT_TRACE_EVENT_TYPES,
		eventType,
		'TransportTraceEventType'
	);
}

export function checkProducerTraceEventType(
	eventType: ProducerTraceEventType
): ProducerTraceEventType {
	return checkEnum(
		PRODUCER_TRACE_EVENT_TYPES,
		eventType,
		'ProducerTraceEventType'
	);
}

export function checkConsumerTraceEventType(
	eventType: ConsumerTraceEventType
): ConsumerTraceEventType {
	return checkEnum(
		CONSUMER_TRACE_EVENT_TYPES,
		eventType,
		'ConsumerTraceEventType'
	);
}
