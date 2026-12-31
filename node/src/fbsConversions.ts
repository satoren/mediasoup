import type * as flatbuffers from 'flatbuffers';
import type { WorkerResourceUsage } from './WorkerTypes';
import type {
	TransportListenInfo,
	TransportProtocol,
	TransportPortRange,
	TransportSocketFlags,
	TransportTuple,
	TransportTraceEventType,
	TransportTraceEventData,
} from './TransportTypes';
import type {
	ProducerType,
	ProducerScore,
	ProducerVideoOrientation,
	ProducerTraceEventType,
	ProducerTraceEventData,
} from './ProducerTypes';
import type {
	ConsumerScore,
	ConsumerLayers,
	ConsumerTraceEventType,
	ConsumerTraceEventData,
} from './ConsumerTypes';
import type { DataProducerType } from './DataProducerTypes';
import type { DataConsumerType } from './DataConsumerTypes';
import type { IceState, IceParameters } from './iceTypes';
import type {
	DtlsState,
	DtlsRole,
	DtlsFingerprintAlgorithm,
	DtlsParameters,
} from './dtlsTypes';
import type {
	MediaKind,
	RtpHeaderExtensionUri,
	RtpEncodingParameters,
	RtpParameters,
	RtpPacketDump,
} from './rtpTypes';
import type { SrtpCryptoSuite, SrtpParameters } from './srtpTypes';
import type {
	SctpState,
	SctpZeroChecksum,
	SctpStreamParameters,
} from './sctpTypes';
import type { RtpCodecsEncodingsMapping } from './ortc';
import { ConsumerFirTraceInfo as FbsConsumerFirTraceInfo } from './fbs/rtc/consumer-fir-trace-info';
import { ConsumerKeyFrameTraceInfo as FbsConsumerKeyFrameTraceInfo } from './fbs/rtc/consumer-key-frame-trace-info';
import { ConsumerLayers as FbsConsumerLayers } from './fbs/rtc/consumer-layers';
import { ConsumerPliTraceInfo as FbsConsumerPliTraceInfo } from './fbs/rtc/consumer-pli-trace-info';
import { ConsumerRtpTraceInfo as FbsConsumerRtpTraceInfo } from './fbs/rtc/consumer-rtp-trace-info';
import type { ConsumerScore as FbsConsumerScore } from './fbs/rtc/consumer-score';
import { TraceDirection as FbsConsumerTraceDirection } from './fbs/rtc/consumer-types/trace-direction';
import { TraceEventType as FbsConsumerTraceEventType } from './fbs/rtc/consumer-types/trace-event-type';
import { ConsumerTraceInfo as FbsConsumerTraceInfo } from './fbs/rtc/consumer-trace-info';
import type { ConsumerTraceNotification as FbsConsumerTraceNotification } from './fbs/rtc/consumer-trace-notification';
import { Type as FbsDataConsumerType } from './fbs/rtc/data-consumer-types/type';
import { Type as FbsDataProducerType } from './fbs/rtc/data-producer-types/type';
import { DtlsFingerprint as FbsDtlsFingerprint } from './fbs/rtc/dtls/types/dtls-fingerprint';
import { DtlsParameters as FbsDtlsParameters } from './fbs/rtc/dtls/types/dtls-parameters';
import { DtlsRole as FbsDtlsRole } from './fbs/rtc/dtls/types/dtls-role';
import { DtlsState as FbsDtlsState } from './fbs/rtc/dtls/types/dtls-state';
import { DtlsFingerprintAlgorithm as FbsDtlsFingerprintAlgorithm } from './fbs/rtc/dtls/types/dtls-fingerprint-algorithm';
import { IceParameters as FbsIceParameters } from './fbs/rtc/ice/types/ice-parameters';
import { IceState as FbsIceState } from './fbs/rtc/ice/types/ice-state';
import { ProducerFirTraceInfo as FbsProducerFirTraceInfo } from './fbs/rtc/producer-fir-trace-info';
import { ProducerKeyFrameTraceInfo as FbsProducerKeyFrameTraceInfo } from './fbs/rtc/producer-key-frame-trace-info';
import { ProducerPliTraceInfo as FbsProducerPliTraceInfo } from './fbs/rtc/producer-pli-trace-info';
import { ConsumerRtpCodecMapping as FbsConsumerRtpCodecMapping } from './fbs/rtc/consumer-rtp-codec-mapping';
import { ProducerRtpCodecMapping as FbsProducerRtpCodecMapping } from './fbs/rtc/producer-rtp-codec-mapping';
import { ProducerRtpEncodingMapping as FbsProducerRtpEncodingMapping } from './fbs/rtc/producer-rtp-encoding-mapping';
import { ProducerRtpMapping as FbsProducerRtpMapping } from './fbs/rtc/producer-rtp-mapping';
import { ProducerRtpTraceInfo as FbsProducerRtpTraceInfo } from './fbs/rtc/producer-rtp-trace-info';
import { ProducerScore as FbsProducerScore } from './fbs/rtc/producer-score';
import { ProducerSrTraceInfo as FbsProducerSrTraceInfo } from './fbs/rtc/producer-sr-trace-info';
import { TraceDirection as FbsProducerTraceDirection } from './fbs/rtc/producer-types/trace-direction';
import { TraceEventType as FbsProducerTraceEventType } from './fbs/rtc/producer-types/trace-event-type';
import { ProducerTraceInfo as FbsProducerTraceInfo } from './fbs/rtc/producer-trace-info';
import { ProducerTraceNotification as FbsProducerTraceNotification } from './fbs/rtc/producer-trace-notification';
import type { ProducerVideoOrientationChangeNotification as FbsProducerVideoOrientationChangeNotification } from './fbs/rtc/producer-video-orientation-change-notification';
import { MediaKind as FbsMediaKind } from './fbs/rtc/rtp/types/media-kind';
import type { PacketDump as FbsRtpPacketDump } from './fbs/rtc/rtp/packet-dump';
import { KeyValueParametersDouble as FbsRtpKeyValueParametersDouble } from './fbs/rtc/rtp/types/key-value-parameters-double';
import { KeyValueParametersEntry as FbsRtpKeyValueParametersEntry } from './fbs/rtc/rtp/types/key-value-parameters-entry';
import { KeyValueParametersInteger as FbsRtpKeyValueParametersInteger } from './fbs/rtc/rtp/types/key-value-parameters-integer';
import { KeyValueParametersString as FbsRtpKeyValueParametersString } from './fbs/rtc/rtp/types/key-value-parameters-string';
import { KeyValueParametersValue as FbsRtpKeyValueParametersValue } from './fbs/rtc/rtp/types/key-value-parameters-value';
import { RtcpFeedback as FbsRtcpFeedback } from './fbs/rtc/rtp/types/rtcp-feedback';
import { RtcpParameters as FbsRtcpParameters } from './fbs/rtc/rtp/types/rtcp-parameters';
import { RtpCodecParameters as FbsRtpCodecParameters } from './fbs/rtc/rtp/types/rtp-codec-parameters';
import { RtpEncodingParameters as FbsRtpEncodingParameters } from './fbs/rtc/rtp/types/rtp-encoding-parameters';
import { RtpHeaderExtensionParameters as FbsRtpHeaderExtensionParameters } from './fbs/rtc/rtp/types/rtp-header-extension-parameters';
import { RtpHeaderExtensionUriType as FbsRtpHeaderExtensionUriType } from './fbs/rtc/rtp/types/rtp-header-extension-uri-type';
import { RtpParameters as FbsRtpParameters } from './fbs/rtc/rtp/types/rtp-parameters';
import { RtpParametersType as FbsRtpParametersType } from './fbs/rtc/rtp/types/rtp-parameters-type';
import { RtpRtxParameters as FbsRtpRtxParameters } from './fbs/rtc/rtp/types/rtp-rtx-parameters';
import { SctpState as FbsSctpState } from './fbs/rtc/sctp/types/sctp-state';
import { SctpStreamParameters as FbsSctpStreamParameters } from './fbs/rtc/sctp/types/sctp-stream-parameters';
import { SctpZeroChecksum as FbsSctpZeroChecksum } from './fbs/rtc/sctp/types/sctp-zero-checksum';
import { SrtpCryptoSuite as FbsSrtpCryptoSuite } from './fbs/rtc/srtp/types/srtp-crypto-suite';
import { SrtpParameters as FbsSrtpParameters } from './fbs/rtc/srtp/types/srtp-parameters';
import { TransportBweTraceInfo as FbsTransportBweTraceInfo } from './fbs/rtc/transport-bwe-trace-info';
import { ListenInfoT as FbsTransportListenInfoT } from './fbs/rtc/transport-types/listen-info';
import { PortRangeT as FbsTransportPortRangeT } from './fbs/rtc/transport-types/port-range';
import { TransportConsumeRequest as FbsTransportConsumeRequest } from './fbs/rtc/transport-consume-request';
import { TransportProbationTraceInfo as FbsTransportProbationTraceInfo } from './fbs/rtc/transport-probation-trace-info';
import { Protocol as FbsTransportProtocol } from './fbs/rtc/transport-types/protocol';
import { SocketFlagsT as FbsTransportSocketFlagsT } from './fbs/rtc/transport-types/socket-flags';
import { TraceDirection as FbsTransportTraceDirection } from './fbs/rtc/transport-types/trace-direction';
import { TraceEventType as FbsTransportTraceEventType } from './fbs/rtc/transport-types/trace-event-type';
import { TransportTraceNotification as FbsTransportTraceNotification } from './fbs/rtc/transport-trace-notification';
import { TransportTuple as FbsTransportTuple } from './fbs/rtc/transport-tuple';
import type { WorkerGetResourceUsageResponse as FbsWorkerGetResourceUsageResponse } from './fbs/worker-get-resource-usage-response';

export function iceStateFromFbs(fbsIceState: FbsIceState): IceState {
	switch (fbsIceState) {
		case FbsIceState.NEW: {
			return 'new';
		}

		case FbsIceState.CONNECTED: {
			return 'connected';
		}

		case FbsIceState.COMPLETED: {
			return 'completed';
		}

		case FbsIceState.DISCONNECTED: {
			return 'disconnected';
		}
	}
}

export function iceParametersFromFbs(binary: FbsIceParameters): IceParameters {
	return {
		usernameFragment: binary.usernameFragment()!,
		password: binary.password()!,
		iceLite: binary.iceLite(),
	};
}

export function dtlsStateFromFbs(fbsDtlsState: FbsDtlsState): DtlsState {
	switch (fbsDtlsState) {
		case FbsDtlsState.NEW: {
			return 'new';
		}

		case FbsDtlsState.CONNECTING: {
			return 'connecting';
		}

		case FbsDtlsState.CONNECTED: {
			return 'connected';
		}

		case FbsDtlsState.FAILED: {
			return 'failed';
		}

		case FbsDtlsState.CLOSED: {
			return 'closed';
		}
	}
}

export function dtlsRoleFromFbs(role: FbsDtlsRole): DtlsRole {
	switch (role) {
		case FbsDtlsRole.AUTO: {
			return 'auto';
		}

		case FbsDtlsRole.CLIENT: {
			return 'client';
		}

		case FbsDtlsRole.SERVER: {
			return 'server';
		}
	}
}

/**
 * @knipignore
 */
export function dtlsRoleToFbs(role: DtlsRole): FbsDtlsRole {
	switch (role) {
		case 'auto': {
			return FbsDtlsRole.AUTO;
		}

		case 'client': {
			return FbsDtlsRole.CLIENT;
		}

		case 'server': {
			return FbsDtlsRole.SERVER;
		}

		default: {
			throw new TypeError(`invalid DtlsRole: ${role}`);
		}
	}
}

/**
 * @knipignore
 */
export function dtlsFingerprintAlgorithmToFbs(
	algorithm: DtlsFingerprintAlgorithm
): FbsDtlsFingerprintAlgorithm {
	switch (algorithm) {
		case 'sha-1': {
			return FbsDtlsFingerprintAlgorithm.SHA1;
		}

		case 'sha-224': {
			return FbsDtlsFingerprintAlgorithm.SHA224;
		}

		case 'sha-256': {
			return FbsDtlsFingerprintAlgorithm.SHA256;
		}

		case 'sha-384': {
			return FbsDtlsFingerprintAlgorithm.SHA384;
		}

		case 'sha-512': {
			return FbsDtlsFingerprintAlgorithm.SHA512;
		}

		default: {
			throw new TypeError(`invalid DtlsFingerprintAlgorithm: ${algorithm}`);
		}
	}
}

export function dtlsParametersToFbs(
	builder: flatbuffers.Builder,
	dtlsParameters: DtlsParameters
): number {
	const fingerprints: number[] = [];

	for (const fingerprint of dtlsParameters.fingerprints) {
		const algorithm = dtlsFingerprintAlgorithmToFbs(fingerprint.algorithm);
		const valueOffset = builder.createString(fingerprint.value);
		const fingerprintOffset = FbsDtlsFingerprint.createDtlsFingerprint(
			builder,
			algorithm,
			valueOffset
		);

		fingerprints.push(fingerprintOffset);
	}

	const fingerprintsOffset = FbsDtlsParameters.createFingerprintsVector(
		builder,
		fingerprints
	);

	const role =
		dtlsParameters.role !== undefined
			? dtlsRoleToFbs(dtlsParameters.role)
			: FbsDtlsRole.AUTO;

	return FbsDtlsParameters.createDtlsParameters(
		builder,
		fingerprintsOffset,
		role
	);
}

export function mediaKindToFbs(kind: MediaKind): FbsMediaKind {
	switch (kind) {
		case 'audio': {
			return FbsMediaKind.AUDIO;
		}

		case 'video': {
			return FbsMediaKind.VIDEO;
		}
	}
}

/**
 * @knipignore
 */
export function rtpPacketDumpFromFbs(binary: FbsRtpPacketDump): RtpPacketDump {
	return {
		payloadType: binary.payloadType(),
		sequenceNumber: binary.sequenceNumber(),
		timestamp: binary.timestamp(),
		marker: binary.marker(),
		ssrc: binary.ssrc(),
		size: binary.size(),
		payloadSize: binary.payloadSize(),
		mid: binary.mid() || undefined,
		rid: binary.rid() || undefined,
		rrid: binary.rrid() || undefined,
		wideSequenceNumber: binary.wideSequenceNumber() ?? undefined,
		isKeyFrame: binary.isKeyFrame(),
		spatialLayer: binary.spatialLayer() ?? undefined,
		temporalLayer: binary.temporalLayer() ?? undefined,
	};
}

/**
 * @knipignore
 */
export function rtpParametersEntriesToFbs(
	builder: flatbuffers.Builder,
	parameters: Record<string, unknown>
): number[] {
	const fbsParameters: number[] = [];

	for (const key of Object.keys(parameters)) {
		const value = parameters[key];
		const keyOffset = builder.createString(key);
		let parameterOffset: number;

		if (typeof value === 'number') {
			// Integer.
			if (value % 1 === 0) {
				const valueOffset =
					FbsRtpKeyValueParametersInteger.createKeyValueParametersInteger(
						builder,
						value
					);

				parameterOffset =
					FbsRtpKeyValueParametersEntry.createKeyValueParametersEntry(
						builder,
						keyOffset,
						FbsRtpKeyValueParametersValue.KeyValueParametersInteger,
						valueOffset
					);
			}
			// Float.
			else {
				const valueOffset =
					FbsRtpKeyValueParametersDouble.createKeyValueParametersDouble(
						builder,
						value
					);

				parameterOffset =
					FbsRtpKeyValueParametersEntry.createKeyValueParametersEntry(
						builder,
						keyOffset,
						FbsRtpKeyValueParametersValue.KeyValueParametersDouble,
						valueOffset
					);
			}
		} else if (typeof value === 'string') {
			const valueOffset =
				FbsRtpKeyValueParametersString.createKeyValueParametersString(
					builder,
					builder.createString(value)
				);

			parameterOffset =
				FbsRtpKeyValueParametersEntry.createKeyValueParametersEntry(
					builder,
					keyOffset,
					FbsRtpKeyValueParametersValue.KeyValueParametersString,
					valueOffset
				);
		} else {
			throw new Error(`invalid parameter type [key:'${key}', value:${value}]`);
		}

		fbsParameters.push(parameterOffset);
	}

	return fbsParameters;
}

/**
 * @knipignore
 */
export function rtpHeaderExtensionUriToFbs(
	uri: RtpHeaderExtensionUri
): FbsRtpHeaderExtensionUriType {
	switch (uri) {
		case 'urn:ietf:params:rtp-hdrext:sdes:mid': {
			return FbsRtpHeaderExtensionUriType.MID;
		}

		case 'urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id': {
			return FbsRtpHeaderExtensionUriType.RTP_STREAM_ID;
		}

		case 'urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id': {
			return FbsRtpHeaderExtensionUriType.REPAIRED_RTP_STREAM_ID;
		}

		case 'http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time': {
			return FbsRtpHeaderExtensionUriType.ABS_SEND_TIME;
		}

		case 'http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01': {
			return FbsRtpHeaderExtensionUriType.TRANSPORT_WIDE_CC_01;
		}

		case 'urn:ietf:params:rtp-hdrext:ssrc-audio-level': {
			return FbsRtpHeaderExtensionUriType.SSRC_AUDIO_LEVEL;
		}

		case 'https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension': {
			return FbsRtpHeaderExtensionUriType.DEPENDENCY_DESCRIPTOR;
		}

		case 'urn:3gpp:video-orientation': {
			return FbsRtpHeaderExtensionUriType.VIDEO_ORIENTATION;
		}

		case 'http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time': {
			return FbsRtpHeaderExtensionUriType.ABS_CAPTURE_TIME;
		}

		case 'http://www.webrtc.org/experiments/rtp-hdrext/playout-delay': {
			return FbsRtpHeaderExtensionUriType.PLAYOUT_DELAY;
		}

		case 'urn:mediasoup:params:rtp-hdrext:packet-id': {
			return FbsRtpHeaderExtensionUriType.MEDIASOUP_PACKET_ID;
		}

		default: {
			throw new TypeError(`invalid RtpHeaderExtensionUri: ${uri}`);
		}
	}
}

export function rtpEncodingParametersToFbs(
	builder: flatbuffers.Builder,
	rtpEncodingParameters: RtpEncodingParameters[] = []
): number {
	const encodings: number[] = [];

	for (const encoding of rtpEncodingParameters) {
		// Prepare Rid.
		const ridOffset = builder.createString(encoding.rid);

		// Prepare Rtx.
		let rtxOffset: number | undefined;

		if (encoding.rtx) {
			rtxOffset = FbsRtpRtxParameters.createRtpRtxParameters(
				builder,
				encoding.rtx.ssrc
			);
		}

		// Prepare scalability mode.
		let scalabilityModeOffset: number | undefined;

		if (encoding.scalabilityMode) {
			scalabilityModeOffset = builder.createString(encoding.scalabilityMode);
		}

		// Start serialization.
		FbsRtpEncodingParameters.startRtpEncodingParameters(builder);

		// Add SSRC.
		if (encoding.ssrc) {
			FbsRtpEncodingParameters.addSsrc(builder, encoding.ssrc);
		}

		// Add Rid.
		FbsRtpEncodingParameters.addRid(builder, ridOffset);

		// Add payload type.
		if (encoding.codecPayloadType) {
			FbsRtpEncodingParameters.addCodecPayloadType(
				builder,
				encoding.codecPayloadType
			);
		}

		// Add RTX.
		if (rtxOffset) {
			FbsRtpEncodingParameters.addRtx(builder, rtxOffset);
		}

		// Add DTX.
		if (encoding.dtx !== undefined) {
			FbsRtpEncodingParameters.addDtx(builder, encoding.dtx);
		}

		// Add scalability ode.
		if (scalabilityModeOffset) {
			FbsRtpEncodingParameters.addScalabilityMode(
				builder,
				scalabilityModeOffset
			);
		}

		// Add max bitrate.
		if (encoding.maxBitrate !== undefined) {
			FbsRtpEncodingParameters.addMaxBitrate(
				builder,
				BigInt(encoding.maxBitrate)
			);
		}

		// End serialization.
		encodings.push(FbsRtpEncodingParameters.endRtpEncodingParameters(builder));
	}

	return FbsRtpParameters.createEncodingsVector(builder, encodings);
}

export function rtpParametersToFbs(
	builder: flatbuffers.Builder,
	rtpParameters: RtpParameters
): number {
	const codecs: number[] = [];
	const headerExtensions: number[] = [];

	for (const codec of rtpParameters.codecs) {
		const mimeTypeOffset = builder.createString(codec.mimeType);
		const parameters = rtpParametersEntriesToFbs(builder, codec.parameters!);
		const parametersOffset = FbsRtpCodecParameters.createParametersVector(
			builder,
			parameters
		);

		const rtcpFeedback: number[] = [];

		for (const rtcp of codec.rtcpFeedback ?? []) {
			const typeOffset = builder.createString(rtcp.type);
			const rtcpParametersOffset = builder.createString(rtcp.parameter);

			rtcpFeedback.push(
				FbsRtcpFeedback.createRtcpFeedback(
					builder,
					typeOffset,
					rtcpParametersOffset
				)
			);
		}
		const rtcpFeedbackOffset = FbsRtpCodecParameters.createRtcpFeedbackVector(
			builder,
			rtcpFeedback
		);

		codecs.push(
			FbsRtpCodecParameters.createRtpCodecParameters(
				builder,
				mimeTypeOffset,
				codec.payloadType,
				codec.clockRate,
				Number(codec.channels),
				parametersOffset,
				rtcpFeedbackOffset
			)
		);
	}
	const codecsOffset = FbsRtpParameters.createCodecsVector(builder, codecs);

	// RtpHeaderExtensionParameters.
	for (const headerExtension of rtpParameters.headerExtensions ?? []) {
		const uri = rtpHeaderExtensionUriToFbs(headerExtension.uri);
		const parameters = rtpParametersEntriesToFbs(
			builder,
			headerExtension.parameters!
		);
		const parametersOffset =
			FbsRtpHeaderExtensionParameters.createParametersVector(
				builder,
				parameters
			);

		headerExtensions.push(
			FbsRtpHeaderExtensionParameters.createRtpHeaderExtensionParameters(
				builder,
				uri,
				headerExtension.id,
				Boolean(headerExtension.encrypt),
				parametersOffset
			)
		);
	}
	const headerExtensionsOffset = FbsRtpParameters.createHeaderExtensionsVector(
		builder,
		headerExtensions
	);

	// RtpEncodingParameters.
	const encodingsOffset = rtpEncodingParametersToFbs(
		builder,
		rtpParameters.encodings ?? []
	);

	// RtcpParameters.
	const { cname, reducedSize } = rtpParameters.rtcp ?? { reducedSize: true };
	const cnameOffset = builder.createString(cname);

	const rtcpOffset = FbsRtcpParameters.createRtcpParameters(
		builder,
		cnameOffset,
		Boolean(reducedSize)
	);

	const midOffset = builder.createString(rtpParameters.mid);
	const msidOffset = builder.createString(rtpParameters.msid);

	FbsRtpParameters.startRtpParameters(builder);
	FbsRtpParameters.addMid(builder, midOffset);
	FbsRtpParameters.addCodecs(builder, codecsOffset);
	FbsRtpParameters.addHeaderExtensions(builder, headerExtensionsOffset);
	FbsRtpParameters.addEncodings(builder, encodingsOffset);
	FbsRtpParameters.addRtcp(builder, rtcpOffset);
	FbsRtpParameters.addMsid(builder, msidOffset);

	return FbsRtpParameters.endRtpParameters(builder);
}

/**
 * @knipignore
 */
export function srtpCryptoSuiteFromFbs(
	binary: FbsSrtpCryptoSuite
): SrtpCryptoSuite {
	switch (binary) {
		case FbsSrtpCryptoSuite.AEAD_AES_256_GCM: {
			return 'AEAD_AES_256_GCM';
		}

		case FbsSrtpCryptoSuite.AEAD_AES_128_GCM: {
			return 'AEAD_AES_128_GCM';
		}

		case FbsSrtpCryptoSuite.AES_CM_128_HMAC_SHA1_80: {
			return 'AES_CM_128_HMAC_SHA1_80';
		}

		case FbsSrtpCryptoSuite.AES_CM_128_HMAC_SHA1_32: {
			return 'AES_CM_128_HMAC_SHA1_32';
		}
	}
}

export function srtpCryptoSuiteToFbs(
	cryptoSuite: SrtpCryptoSuite
): FbsSrtpCryptoSuite {
	switch (cryptoSuite) {
		case 'AEAD_AES_256_GCM': {
			return FbsSrtpCryptoSuite.AEAD_AES_256_GCM;
		}

		case 'AEAD_AES_128_GCM': {
			return FbsSrtpCryptoSuite.AEAD_AES_128_GCM;
		}

		case 'AES_CM_128_HMAC_SHA1_80': {
			return FbsSrtpCryptoSuite.AES_CM_128_HMAC_SHA1_80;
		}

		case 'AES_CM_128_HMAC_SHA1_32': {
			return FbsSrtpCryptoSuite.AES_CM_128_HMAC_SHA1_32;
		}

		default: {
			throw new TypeError(`invalid SrtpCryptoSuite: ${cryptoSuite}`);
		}
	}
}

export function srtpParametersFromFbs(
	binary: FbsSrtpParameters
): SrtpParameters {
	return {
		cryptoSuite: srtpCryptoSuiteFromFbs(binary.cryptoSuite()),
		keyBase64: binary.keyBase64()!,
	};
}

export function srtpParametersToFbs(
	builder: flatbuffers.Builder,
	srtpParameters: SrtpParameters
): number {
	const keyBase64Offset = builder.createString(srtpParameters.keyBase64);

	return FbsSrtpParameters.createSrtpParameters(
		builder,
		srtpCryptoSuiteToFbs(srtpParameters.cryptoSuite),
		keyBase64Offset
	);
}

export function sctpStateFromFbs(fbsSctpState: FbsSctpState): SctpState {
	switch (fbsSctpState) {
		case FbsSctpState.NEW: {
			return 'new';
		}

		case FbsSctpState.CONNECTING: {
			return 'connecting';
		}

		case FbsSctpState.CONNECTED: {
			return 'connected';
		}

		case FbsSctpState.FAILED: {
			return 'failed';
		}

		case FbsSctpState.CLOSED: {
			return 'closed';
		}
	}
}

export function sctpZeroChecksumToFbs(
	sctpZeroChecksum: SctpZeroChecksum
): FbsSctpZeroChecksum {
	switch (sctpZeroChecksum) {
		case 'sctp-over-dtls': {
			return FbsSctpZeroChecksum.SCTP_OVER_DTLS;
		}

		case 'trusted-network': {
			return FbsSctpZeroChecksum.TRUSTED_NETWORK;
		}

		case 'none': {
			return FbsSctpZeroChecksum.NONE;
		}

		default: {
			throw new TypeError(`invalid sctpZeroChecksum: ${sctpZeroChecksum}`);
		}
	}
}

/**
 * @knipignore
 */
export function sctpStreamParametersFromFbs(
	parameters: FbsSctpStreamParameters
): SctpStreamParameters {
	return {
		streamId: parameters.streamId(),
		ordered: parameters.ordered()!,
		maxPacketLifeTime:
			parameters.maxPacketLifeTime() !== null
				? parameters.maxPacketLifeTime()!
				: undefined,
		maxRetransmits:
			parameters.maxRetransmits() !== null
				? parameters.maxRetransmits()!
				: undefined,
	};
}

export function sctpStreamParametersToFbs(
	builder: flatbuffers.Builder,
	parameters: SctpStreamParameters
): number {
	return FbsSctpStreamParameters.createSctpStreamParameters(
		builder,
		parameters.streamId,
		parameters.ordered!,
		typeof parameters.maxPacketLifeTime === 'number'
			? parameters.maxPacketLifeTime
			: null,
		typeof parameters.maxRetransmits === 'number'
			? parameters.maxRetransmits
			: null
	);
}

/**
 * @knipignore
 */
export function transportPortRangeToFbs(
	portRange: TransportPortRange = { min: 0, max: 0 }
): FbsTransportPortRangeT {
	return new FbsTransportPortRangeT(portRange.min, portRange.max);
}

/**
 * @knipignore
 */
export function transportSocketFlagsToFbs(
	flags: TransportSocketFlags = {}
): FbsTransportSocketFlagsT {
	return new FbsTransportSocketFlagsT(
		Boolean(flags.ipv6Only),
		Boolean(flags.udpReusePort)
	);
}

/**
 * @knipignore
 */
export function transportProtocolFromFbs(
	protocol: FbsTransportProtocol
): TransportProtocol {
	switch (protocol) {
		case FbsTransportProtocol.UDP: {
			return 'udp';
		}

		case FbsTransportProtocol.TCP: {
			return 'tcp';
		}
	}
}

export function transportProtocolToFbs(
	protocol: TransportProtocol
): FbsTransportProtocol {
	switch (protocol) {
		case 'udp': {
			return FbsTransportProtocol.UDP;
		}

		case 'tcp': {
			return FbsTransportProtocol.TCP;
		}
	}
}

export function transportListenInfoToFbs(
	listenInfo: TransportListenInfo
): FbsTransportListenInfoT {
	return new FbsTransportListenInfoT(
		transportProtocolToFbs(listenInfo.protocol),
		listenInfo.ip,
		listenInfo.announcedAddress,
		Boolean(listenInfo.exposeInternalIp),
		listenInfo.port,
		transportPortRangeToFbs(listenInfo.portRange),
		transportSocketFlagsToFbs(listenInfo.flags),
		listenInfo.sendBufferSize,
		listenInfo.recvBufferSize,
		listenInfo.tcpValidationTimeoutMs
	);
}

export function transportTupleFromFbs(
	binary: FbsTransportTuple
): TransportTuple {
	return {
		localAddress: binary.localAddress()!,
		localPort: binary.localPort(),
		remoteIp: binary.remoteIp() ?? undefined,
		remotePort: binary.remotePort() ?? undefined,
		protocol: transportProtocolFromFbs(binary.protocol()),
	};
}

export function workerResourceUsageFromFbs(
	binary: FbsWorkerGetResourceUsageResponse
): WorkerResourceUsage {
	return {
		ru_utime: Number(binary.ruUtime()),
		ru_stime: Number(binary.ruStime()),
		ru_maxrss: Number(binary.ruMaxrss()),
		ru_ixrss: Number(binary.ruIxrss()),
		ru_idrss: Number(binary.ruIdrss()),
		ru_isrss: Number(binary.ruIsrss()),
		ru_minflt: Number(binary.ruMinflt()),
		ru_majflt: Number(binary.ruMajflt()),
		ru_nswap: Number(binary.ruNswap()),
		ru_inblock: Number(binary.ruInblock()),
		ru_oublock: Number(binary.ruOublock()),
		ru_msgsnd: Number(binary.ruMsgsnd()),
		ru_msgrcv: Number(binary.ruMsgrcv()),
		ru_nsignals: Number(binary.ruNsignals()),
		ru_nvcsw: Number(binary.ruNvcsw()),
		ru_nivcsw: Number(binary.ruNivcsw()),
	};
}

export function transportTraceEventDataFromFbs(
	trace: FbsTransportTraceNotification
): TransportTraceEventData {
	switch (trace.type()) {
		case FbsTransportTraceEventType.BWE: {
			const direction =
				trace.direction() === FbsTransportTraceDirection.DIRECTION_IN
					? 'in'
					: 'out';

			const info = new FbsTransportBweTraceInfo();

			trace.info(info);

			return {
				type: 'bwe',
				timestamp: Number(trace.timestamp()),
				direction,
				info: {
					desiredBitrate: Number(info.desiredBitrate()),
					minBitrate: Number(info.minBitrate()),
					maxBitrate: Number(info.maxBitrate()),
					availableBitrate: Number(info.availableBitrate()),
				},
			};
		}

		case FbsTransportTraceEventType.PROBATION: {
			const info = new FbsTransportProbationTraceInfo();

			trace.info(info);

			return {
				type: 'probation',
				timestamp: Number(trace.timestamp()),
				direction:
					trace.direction() === FbsTransportTraceDirection.DIRECTION_IN
						? 'in'
						: 'out',
				info: rtpPacketDumpFromFbs(info.rtpPacket()!),
			};
		}
	}
}

export function transportTraceEventTypeToFbs(
	eventType: TransportTraceEventType
): FbsTransportTraceEventType {
	switch (eventType) {
		case 'probation': {
			return FbsTransportTraceEventType.PROBATION;
		}

		case 'bwe': {
			return FbsTransportTraceEventType.BWE;
		}
	}
}

export function producerTypeFromFbs(type: FbsRtpParametersType): ProducerType {
	switch (type) {
		case FbsRtpParametersType.SIMPLE: {
			return 'simple';
		}

		case FbsRtpParametersType.SIMULCAST: {
			return 'simulcast';
		}

		case FbsRtpParametersType.SVC: {
			return 'svc';
		}

		default: {
			throw new TypeError(`invalid FbsRtpParametersType: ${type}`);
		}
	}
}

export function producerTypeToFbs(type: ProducerType): FbsRtpParametersType {
	switch (type) {
		case 'simple': {
			return FbsRtpParametersType.SIMPLE;
		}

		case 'simulcast': {
			return FbsRtpParametersType.SIMULCAST;
		}

		case 'svc': {
			return FbsRtpParametersType.SVC;
		}

		default: {
			throw new TypeError(`invalid ProducerType: ${type}`);
		}
	}
}

export function consumerRtpCodecsMappingToFbs(
	builder: flatbuffers.Builder,
	codecsMapping: RtpCodecsEncodingsMapping['codecs']
): number {
	return FbsTransportConsumeRequest.createCodecsMappingVector(
		builder,
		codecsMapping.map(({ payloadType, mappedPayloadType }) =>
			FbsConsumerRtpCodecMapping.createConsumerRtpCodecMapping(
				builder,
				payloadType,
				mappedPayloadType
			)
		)
	);
}

export function producerRtpMappingToFbs(
	builder: flatbuffers.Builder,
	rtpMapping: RtpCodecsEncodingsMapping
): number {
	const codecs: number[] = [];

	for (const codec of rtpMapping.codecs) {
		codecs.push(
			FbsProducerRtpCodecMapping.createProducerRtpCodecMapping(
				builder,
				codec.payloadType,
				codec.mappedPayloadType
			)
		);
	}
	const codecsOffset = FbsProducerRtpMapping.createCodecsVector(
		builder,
		codecs
	);

	const encodings: number[] = [];

	for (const encoding of rtpMapping.encodings) {
		encodings.push(
			FbsProducerRtpEncodingMapping.createProducerRtpEncodingMapping(
				builder,
				builder.createString(encoding.rid),
				encoding.ssrc ?? null,
				encoding.mappedSsrc
			)
		);
	}

	const encodingsOffset = FbsProducerRtpMapping.createEncodingsVector(
		builder,
		encodings
	);

	return FbsProducerRtpMapping.createProducerRtpMapping(
		builder,
		codecsOffset,
		encodingsOffset
	);
}

export function producerScoreFromFbs(binary: FbsProducerScore): ProducerScore {
	return {
		encodingIdx: binary.encodingIdx(),
		ssrc: binary.ssrc(),
		rid: binary.rid() ?? undefined,
		score: binary.score(),
	};
}

export function producerVideoOrientationFromFbs(
	binary: FbsProducerVideoOrientationChangeNotification
): ProducerVideoOrientation {
	return {
		camera: binary.camera(),
		flip: binary.flip(),
		rotation: binary.rotation(),
	};
}

/**
 * @knipignore
 */
export function producerTraceEventTypeFromFbs(
	eventType: FbsProducerTraceEventType
): ProducerTraceEventType {
	switch (eventType) {
		case FbsProducerTraceEventType.KEYFRAME: {
			return 'keyframe';
		}

		case FbsProducerTraceEventType.FIR: {
			return 'fir';
		}

		case FbsProducerTraceEventType.NACK: {
			return 'nack';
		}

		case FbsProducerTraceEventType.PLI: {
			return 'pli';
		}

		case FbsProducerTraceEventType.RTP: {
			return 'rtp';
		}

		case FbsProducerTraceEventType.SR: {
			return 'sr';
		}

		default: {
			throw new TypeError(`invalid FbsProducerTraceEventType: ${eventType}`);
		}
	}
}

export function producerTraceEventTypeToFbs(
	eventType: ProducerTraceEventType
): FbsProducerTraceEventType {
	switch (eventType) {
		case 'keyframe': {
			return FbsProducerTraceEventType.KEYFRAME;
		}

		case 'fir': {
			return FbsProducerTraceEventType.FIR;
		}

		case 'nack': {
			return FbsProducerTraceEventType.NACK;
		}

		case 'pli': {
			return FbsProducerTraceEventType.PLI;
		}

		case 'rtp': {
			return FbsProducerTraceEventType.RTP;
		}

		case 'sr': {
			return FbsProducerTraceEventType.SR;
		}

		default: {
			throw new TypeError(`invalid ProducerTraceEventType: ${eventType}`);
		}
	}
}

/**
 * @knipignore
 */
export function producerTraceInfoFromFbs(
	trace: FbsProducerTraceNotification
): Record<string, unknown> | undefined {
	switch (trace.infoType()) {
		case FbsProducerTraceInfo.ProducerKeyFrameTraceInfo: {
			const info = new FbsProducerKeyFrameTraceInfo();

			trace.info(info);

			return {
				rtpPacket: rtpPacketDumpFromFbs(info.rtpPacket()!),
				isRtx: info.isRtx(),
			};
		}

		case FbsProducerTraceInfo.ProducerFirTraceInfo: {
			const info = new FbsProducerFirTraceInfo();

			trace.info(info);

			return { ssrc: info.ssrc() };
		}

		case FbsProducerTraceInfo.ProducerPliTraceInfo: {
			const info = new FbsProducerPliTraceInfo();

			trace.info(info);

			return { ssrc: info.ssrc() };
		}

		case FbsProducerTraceInfo.ProducerRtpTraceInfo: {
			const info = new FbsProducerRtpTraceInfo();

			trace.info(info);

			return {
				rtpPacket: rtpPacketDumpFromFbs(info.rtpPacket()!),
				isRtx: info.isRtx(),
			};
		}

		case FbsProducerTraceInfo.ProducerSrTraceInfo: {
			const info = new FbsProducerSrTraceInfo();

			trace.info(info);

			return {
				ssrc: info.ssrc(),
				ntpSec: info.ntpSec(),
				ntpFrac: info.ntpFrac(),
				rtpTs: info.rtpTs(),
				packetCount: info.packetCount(),
				octetCount: info.octetCount(),
			};
		}

		default: {
			return undefined;
		}
	}
}

export function producerTraceEventDataFromFbs(
	trace: FbsProducerTraceNotification
): ProducerTraceEventData {
	return {
		type: producerTraceEventTypeFromFbs(trace.type()),
		timestamp: Number(trace.timestamp()),
		direction:
			trace.direction() === FbsProducerTraceDirection.DIRECTION_IN
				? 'in'
				: 'out',
		info: producerTraceInfoFromFbs(trace),
	};
}

export function consumerLayersFromFbs(data: FbsConsumerLayers): ConsumerLayers {
	return {
		spatialLayer: data.spatialLayer(),
		temporalLayer: data.temporalLayer() ?? undefined,
	};
}

export function consumerLayersToFbs(
	builder: flatbuffers.Builder,
	layers: ConsumerLayers
): number {
	return FbsConsumerLayers.createConsumerLayers(
		builder,
		layers.spatialLayer,
		layers.temporalLayer ?? null
	);
}

export function consumerScoreFromFbs(binary: FbsConsumerScore): ConsumerScore {
	return {
		score: binary.score(),
		producerScore: binary.producerScore(),
		producerScores: vectorFromFbs(binary, 'producerScores'),
	};
}

/**
 * @knipignore
 */
export function consumerTraceEventTypeFromFbs(
	traceType: FbsConsumerTraceEventType
): ConsumerTraceEventType {
	switch (traceType) {
		case FbsConsumerTraceEventType.KEYFRAME: {
			return 'keyframe';
		}

		case FbsConsumerTraceEventType.FIR: {
			return 'fir';
		}

		case FbsConsumerTraceEventType.NACK: {
			return 'nack';
		}

		case FbsConsumerTraceEventType.PLI: {
			return 'pli';
		}

		case FbsConsumerTraceEventType.RTP: {
			return 'rtp';
		}

		default: {
			throw new TypeError(`invalid FbsConsumerTraceEventType: ${traceType}`);
		}
	}
}

export function consumerTraceEventTypeToFbs(
	eventType: ConsumerTraceEventType
): FbsConsumerTraceEventType {
	switch (eventType) {
		case 'keyframe': {
			return FbsConsumerTraceEventType.KEYFRAME;
		}

		case 'fir': {
			return FbsConsumerTraceEventType.FIR;
		}

		case 'nack': {
			return FbsConsumerTraceEventType.NACK;
		}

		case 'pli': {
			return FbsConsumerTraceEventType.PLI;
		}

		case 'rtp': {
			return FbsConsumerTraceEventType.RTP;
		}

		default: {
			throw new TypeError(`invalid ConsumerTraceEventType: ${eventType}`);
		}
	}
}

/**
 * @knipignore
 */
export function consumerTraceInfoFromFbs(
	trace: FbsConsumerTraceNotification
): Record<string, unknown> | undefined {
	switch (trace.infoType()) {
		case FbsConsumerTraceInfo.ConsumerKeyFrameTraceInfo: {
			const info = new FbsConsumerKeyFrameTraceInfo();

			trace.info(info);

			return {
				rtpPacket: rtpPacketDumpFromFbs(info.rtpPacket()!),
				isRtx: info.isRtx(),
			};
		}

		case FbsConsumerTraceInfo.ConsumerFirTraceInfo: {
			const info = new FbsConsumerFirTraceInfo();

			trace.info(info);

			return { ssrc: info.ssrc() };
		}

		case FbsConsumerTraceInfo.ConsumerPliTraceInfo: {
			const info = new FbsConsumerPliTraceInfo();

			trace.info(info);

			return { ssrc: info.ssrc() };
		}

		case FbsConsumerTraceInfo.ConsumerRtpTraceInfo: {
			const info = new FbsConsumerRtpTraceInfo();

			trace.info(info);

			return {
				rtpPacket: rtpPacketDumpFromFbs(info.rtpPacket()!),
				isRtx: info.isRtx(),
			};
		}

		default: {
			return undefined;
		}
	}
}

export function consumerTraceEventDataFromFbs(
	trace: FbsConsumerTraceNotification
): ConsumerTraceEventData {
	return {
		type: consumerTraceEventTypeFromFbs(trace.type()),
		timestamp: Number(trace.timestamp()),
		direction:
			trace.direction() === FbsConsumerTraceDirection.DIRECTION_IN
				? 'in'
				: 'out',
		info: consumerTraceInfoFromFbs(trace),
	};
}

export function dataProducerTypeToFbs(
	type: DataProducerType
): FbsDataProducerType {
	switch (type) {
		case 'sctp': {
			return FbsDataProducerType.SCTP;
		}

		case 'direct': {
			return FbsDataProducerType.DIRECT;
		}

		default: {
			throw new TypeError(`invalid DataProducerType: ${type}`);
		}
	}
}

export function dataConsumerTypeToFbs(
	type: DataConsumerType
): FbsDataConsumerType {
	switch (type) {
		case 'sctp': {
			return FbsDataConsumerType.SCTP;
		}

		case 'direct': {
			return FbsDataConsumerType.DIRECT;
		}

		default: {
			throw new TypeError(`invalid DataConsumerType: ${type}`);
		}
	}
}

/**
 * Parse flatbuffers vector into an array of the given T.
 */
export function vectorFromFbs<T>(
	// eslint-disable-next-line @typescript-eslint/no-explicit-any
	binary: any,
	methodName: string,
	// eslint-disable-next-line @typescript-eslint/no-explicit-any
	parseFn?: (binary2: any) => T
): T[] {
	const array: T[] = [];

	for (let i = 0; i < binary[`${methodName}Length`](); ++i) {
		if (parseFn) {
			array.push(parseFn(binary[methodName](i)));
		} else {
			array.push(binary[methodName](i) as T);
		}
	}

	return array;
}
