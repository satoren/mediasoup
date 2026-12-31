import type {
	MediaKind,
	RtcpFeedback,
	RtpCodecParameters,
	RtpEncodingParameters,
	RtpHeaderExtensionParameters,
	RtcpParameters,
	RtpParameters,
	RtpCodecCapability,
	RouterRtpCodecCapability,
	RtpHeaderExtension,
	RtpCapabilities,
	RouterRtpCapabilities,
} from './rtpTypes';
import type { SctpStreamParameters } from './sctpTypes';
import { UnsupportedError } from './errors';
import { getNativeOrtc } from './nativeWorker';
import type { NativeOrtc } from './nativeWorker';
import * as utils from './utils';

export type RtpCodecsEncodingsMapping = {
	codecs: {
		payloadType: number;
		mappedPayloadType: number;
	}[];
	encodings: {
		ssrc?: number;
		rid?: string;
		mappedSsrc: number;
	}[];
};

/**
 * NOTE: What matches RTP capabilities and generates RTP parameters is in the
 * worker (`worker-rs/src/ortc.rs`), which the Rust library also uses. This file
 * validates what the application gives, whose types are not guaranteed, and
 * fills it with the default values.
 */
function callNative<T>(call: (nativeOrtc: NativeOrtc) => T): T {
	const nativeOrtc = getNativeOrtc();

	try {
		return call(nativeOrtc);
	} catch (error) {
		throw parseNativeError(error as NodeJS.ErrnoException);
	}
}

function parseNativeError({ code, message }: NodeJS.ErrnoException): Error {
	switch (code) {
		case 'UNSUPPORTED': {
			return new UnsupportedError(message);
		}

		case 'INVALID_TYPE': {
			return new TypeError(message);
		}

		default: {
			return new Error(message);
		}
	}
}

/**
 * Get the RTP capabilities supported by mediasoup. Each call returns new ones.
 */
export function getSupportedRtpCapabilities(): RouterRtpCapabilities {
	return JSON.parse(
		callNative(native => native.getSupportedRtpCapabilities())
	) as RouterRtpCapabilities;
}

/**
 * Validates RtpCapabilities. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
export function validateAndNormalizeRtpCapabilities(
	caps: RtpCapabilities | RouterRtpCapabilities
): void {
	if (typeof caps !== 'object') {
		throw new TypeError('caps is not an object');
	}

	// codecs is optional. If unset, fill with an empty array.
	if (caps.codecs && !Array.isArray(caps.codecs)) {
		throw new TypeError('caps.codecs is not an array');
	} else if (!caps.codecs) {
		caps.codecs = [];
	}

	for (const codec of caps.codecs) {
		validateAndNormalizeRtpCodecCapability(codec);
	}

	// headerExtensions is optional. If unset, fill with an empty array.
	if (caps.headerExtensions && !Array.isArray(caps.headerExtensions)) {
		throw new TypeError('caps.headerExtensions is not an array');
	} else if (!caps.headerExtensions) {
		caps.headerExtensions = [];
	}

	for (const ext of caps.headerExtensions) {
		validateAndNormalizeRtpHeaderExtension(ext);
	}
}

/**
 * Validates RtpParameters. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
export function validateAndNormalizeRtpParameters(params: RtpParameters): void {
	if (typeof params !== 'object') {
		throw new TypeError('params is not an object');
	}

	// mid is optional.
	if (params.mid && typeof params.mid !== 'string') {
		throw new TypeError('params.mid is not a string');
	}

	// codecs is mandatory.
	if (!Array.isArray(params.codecs)) {
		throw new TypeError('missing params.codecs');
	}

	for (const codec of params.codecs) {
		validateAndNormalizeRtpCodecParameters(codec);
	}

	// headerExtensions is optional. If unset, fill with an empty array.
	if (params.headerExtensions && !Array.isArray(params.headerExtensions)) {
		throw new TypeError('params.headerExtensions is not an array');
	} else if (!params.headerExtensions) {
		params.headerExtensions = [];
	}

	for (const ext of params.headerExtensions) {
		validateAndNormalizeRtpHeaderExtensionParameters(ext);
	}

	// encodings is optional. If unset, fill with an empty array.
	if (params.encodings && !Array.isArray(params.encodings)) {
		throw new TypeError('params.encodings is not an array');
	} else if (!params.encodings) {
		params.encodings = [];
	}

	for (const encoding of params.encodings) {
		validateAndNormalizeRtpEncodingParameters(encoding);
	}

	// rtcp is optional. If unset, fill with an empty object.
	if (params.rtcp && typeof params.rtcp !== 'object') {
		throw new TypeError('params.rtcp is not an object');
	} else if (!params.rtcp) {
		params.rtcp = {};
	}

	// msid is optional.
	if (params.msid && typeof params.msid !== 'string') {
		throw new TypeError('params.msid is not a string');
	}

	validateAndNormalizeRtcpParameters(params.rtcp);
}

/**
 * Validates SctpStreamParameters. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
export function validateAndNormalizeSctpStreamParameters(
	params: SctpStreamParameters
): void {
	if (typeof params !== 'object') {
		throw new TypeError('params is not an object');
	}

	// streamId is mandatory.
	if (typeof params.streamId !== 'number') {
		throw new TypeError('missing params.streamId');
	}

	// ordered is optional.
	let orderedGiven = false;

	if (typeof params.ordered === 'boolean') {
		orderedGiven = true;
	} else {
		params.ordered = true;
	}

	// maxPacketLifeTime is optional.
	if (
		params.maxPacketLifeTime !== undefined &&
		typeof params.maxPacketLifeTime !== 'number'
	) {
		throw new TypeError('invalid params.maxPacketLifeTime');
	}

	// maxRetransmits is optional.
	if (
		params.maxRetransmits !== undefined &&
		typeof params.maxRetransmits !== 'number'
	) {
		throw new TypeError('invalid params.maxRetransmits');
	}

	if (
		params.maxPacketLifeTime !== undefined &&
		params.maxRetransmits !== undefined
	) {
		throw new TypeError(
			'cannot provide both maxPacketLifeTime and maxRetransmits'
		);
	}

	if (
		orderedGiven &&
		params.ordered &&
		(params.maxPacketLifeTime !== undefined ||
			params.maxRetransmits !== undefined)
	) {
		throw new TypeError(
			'cannot be ordered with maxPacketLifeTime or maxRetransmits'
		);
	} else if (
		!orderedGiven &&
		(params.maxPacketLifeTime !== undefined ||
			params.maxRetransmits !== undefined)
	) {
		params.ordered = false;
	}
}

/**
 * Generate RTP capabilities for the Router based on the given media codecs and
 * mediasoup supported RTP capabilities.
 */
export function generateRouterRtpCapabilities(
	mediaCodecs: RouterRtpCodecCapability[] = []
): RtpCapabilities {
	if (!Array.isArray(mediaCodecs)) {
		throw new TypeError('mediaCodecs must be an Array');
	}

	for (const mediaCodec of mediaCodecs) {
		// This may throw.
		validateAndNormalizeRtpCodecCapability(mediaCodec);
	}

	return JSON.parse(
		callNative(native =>
			native.generateRouterRtpCapabilities(JSON.stringify(mediaCodecs))
		)
	) as RtpCapabilities;
}

/**
 * Get a mapping of codec payloads and encodings of the given Producer RTP
 * parameters as values expected by the Router. It writes the selected
 * `profile-level-id` into the H264 codecs of the given RTP parameters.
 *
 * It may throw if invalid or non supported RTP parameters are given.
 */
export function getProducerRtpParametersMapping(
	params: RtpParameters,
	caps: RtpCapabilities
): RtpCodecsEncodingsMapping {
	const { rtpMapping, profileLevelIds } = JSON.parse(
		callNative(native =>
			native.getProducerRtpParametersMapping(
				JSON.stringify(params),
				JSON.stringify(caps)
			)
		)
	) as {
		rtpMapping: RtpCodecsEncodingsMapping;
		profileLevelIds: (string | number | null)[];
	};

	for (const [idx, codec] of params.codecs.entries()) {
		const profileLevelId = profileLevelIds[idx];

		if (
			codec.parameters &&
			typeof profileLevelId === 'string' &&
			codec.parameters['profile-level-id'] !== profileLevelId
		) {
			codec.parameters['profile-level-id'] = profileLevelId;
		}
	}

	return rtpMapping;
}

/**
 * Generate RTP parameters to be internally used by Consumers given the RTP
 * parameters of a Producer and the RTP capabilities of the Router.
 */
export function getConsumableRtpParameters(
	kind: string,
	params: RtpParameters,
	caps: RtpCapabilities,
	rtpMapping: RtpCodecsEncodingsMapping
): RtpParameters {
	return JSON.parse(
		callNative(native =>
			native.getConsumableRtpParameters(
				kind,
				JSON.stringify(params),
				JSON.stringify(caps),
				JSON.stringify(rtpMapping)
			)
		)
	) as RtpParameters;
}

/**
 * Check whether the given RTP capabilities can consume the given Producer.
 */
export function canConsume(
	consumableParams: RtpParameters,
	caps: RtpCapabilities
): boolean {
	// This may throw.
	validateAndNormalizeRtpCapabilities(caps);

	return callNative(native =>
		native.canConsume(JSON.stringify(consumableParams), JSON.stringify(caps))
	);
}

/**
 * Get the payload type that each codec of a Producer has in the Router along
 * with the one that it has in a Consumer with the given RTP capabilities.
 */
export function getConsumerRtpCodecsMapping(
	consumableRtpParameters: RtpParameters,
	remoteRtpCapabilities: RtpCapabilities
): RtpCodecsEncodingsMapping['codecs'] {
	return JSON.parse(
		callNative(native =>
			native.getConsumerRtpCodecsMapping(
				JSON.stringify(consumableRtpParameters),
				JSON.stringify(remoteRtpCapabilities)
			)
		)
	) as RtpCodecsEncodingsMapping['codecs'];
}

/**
 * Generate RTP parameters for a specific Consumer.
 *
 * It reduces encodings to just one unless `pipe` is set, takes into account
 * given RTP capabilities to reduce codecs, codecs' RTCP feedback and header
 * extensions, and also enables or disables MID, RTX and BWE.
 *
 * Payload types and ids of header extensions are the ones in the given RTP
 * capabilities, see `getConsumerRtpCodecsMapping()`.
 */
export function getConsumerRtpParameters({
	consumableRtpParameters,
	remoteRtpCapabilities,
	pipe,
	enableMid,
	enableRtx,
	enableBwe,
}: {
	consumableRtpParameters: RtpParameters;
	remoteRtpCapabilities: RtpCapabilities;
	pipe: boolean;
	enableMid: boolean;
	enableRtx: boolean;
	enableBwe: boolean;
}): RtpParameters {
	for (const capCodec of remoteRtpCapabilities.codecs!) {
		validateAndNormalizeRtpCodecCapability(capCodec);
	}

	return JSON.parse(
		callNative(native =>
			native.getConsumerRtpParameters(
				JSON.stringify(consumableRtpParameters),
				JSON.stringify(remoteRtpCapabilities),
				pipe,
				enableMid,
				enableRtx,
				enableBwe
			)
		)
	) as RtpParameters;
}

/**
 * Generate RTP parameters for a pipe Consumer.
 *
 * It keeps all original consumable encodings and removes support for BWE. If
 * enableRtx is false, it also removes RTX and NACK support.
 */
export function getPipeConsumerRtpParameters({
	consumableRtpParameters,
	enableRtx,
}: {
	consumableRtpParameters: RtpParameters;
	enableRtx: boolean;
}): RtpParameters {
	return JSON.parse(
		callNative(native =>
			native.getPipeConsumerRtpParameters(
				JSON.stringify(consumableRtpParameters),
				enableRtx
			)
		)
	) as RtpParameters;
}

/**
 * Remove from the given RTP parameters everything related to bandwidth
 * estimation, which a transport that doesn't run it must not negotiate.
 *
 * It mutates the given RTP parameters, so the caller must not pass the ones the
 * application gave.
 */
export function disableBweInRtpParameters(rtpParameters: RtpParameters): void {
	rtpParameters.headerExtensions = rtpParameters.headerExtensions?.filter(
		ext =>
			ext.uri !==
				'http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time' &&
			ext.uri !==
				'http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01'
	);

	for (const codec of rtpParameters.codecs) {
		codec.rtcpFeedback = codec.rtcpFeedback?.filter(
			fb => fb.type !== 'transport-cc' && fb.type !== 'goog-remb' && !isCcfb(fb)
		);
	}
}

/**
 * Congestion control feedback (RFC 8888).
 */
function isCcfb(fb: RtcpFeedback): boolean {
	return fb.type === 'ack' && fb.parameter === 'ccfb';
}

/**
 * Validates RtpCodecCapability. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
function validateAndNormalizeRtpCodecCapability(
	codec: RtpCodecCapability | RouterRtpCodecCapability
): void {
	const MimeTypeRegex = new RegExp('^(audio|video)/(.+)', 'i');

	if (typeof codec !== 'object') {
		throw new TypeError('codec is not an object');
	}

	// mimeType is mandatory.
	if (!codec.mimeType || typeof codec.mimeType !== 'string') {
		throw new TypeError('missing codec.mimeType');
	}

	const mimeTypeMatch = MimeTypeRegex.exec(codec.mimeType);

	if (!mimeTypeMatch) {
		throw new TypeError('invalid codec.mimeType');
	}

	// Just override kind with media component of mimeType.
	codec.kind = mimeTypeMatch[1]!.toLowerCase() as MediaKind;

	// preferredPayloadType is optional in RouterRtpCodecCapability.
	if (
		codec.preferredPayloadType &&
		typeof codec.preferredPayloadType !== 'number'
	) {
		throw new TypeError('invalid codec.preferredPayloadType');
	}

	// clockRate is mandatory.
	if (typeof codec.clockRate !== 'number') {
		throw new TypeError('missing codec.clockRate');
	}

	// channels is optional. If unset, set it to 1 (just if audio).
	if (codec.kind === 'audio') {
		if (typeof codec.channels !== 'number') {
			codec.channels = 1;
		}
	} else {
		delete codec.channels;
	}

	// parameters is optional. If unset, set it to an empty object.
	if (!codec.parameters || typeof codec.parameters !== 'object') {
		codec.parameters = {};
	}

	for (const key of Object.keys(codec.parameters)) {
		let value = codec.parameters[key];

		if (value === undefined) {
			codec.parameters[key] = '';
			value = '';
		}

		if (
			(typeof value !== 'string' && typeof value !== 'number') ||
			(Number.isInteger(value) && !utils.isSafeInt32(value))
		) {
			throw new TypeError(
				`invalid codec parameter [key:${key}, value:${value}]`
			);
		}

		// Specific parameters validation.
		if (key === 'apt') {
			if (typeof value !== 'number') {
				throw new TypeError('invalid codec apt parameter');
			}
		}
	}

	// rtcpFeedback is optional. If unset, set it to an empty array.
	if (!codec.rtcpFeedback || !Array.isArray(codec.rtcpFeedback)) {
		codec.rtcpFeedback = [];
	}

	for (const fb of codec.rtcpFeedback) {
		validateAndNormalizeRtcpFeedback(fb);
	}
}

/**
 * Validates RtcpFeedback. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
function validateAndNormalizeRtcpFeedback(fb: RtcpFeedback): void {
	if (typeof fb !== 'object') {
		throw new TypeError('fb is not an object');
	}

	// type is mandatory.
	if (!fb.type || typeof fb.type !== 'string') {
		throw new TypeError('missing fb.type');
	}

	// parameter is optional. If unset set it to an empty string.
	if (!fb.parameter || typeof fb.parameter !== 'string') {
		fb.parameter = '';
	}
}

/**
 * Validates RtpHeaderExtension. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
function validateAndNormalizeRtpHeaderExtension(ext: RtpHeaderExtension): void {
	if (typeof ext !== 'object') {
		throw new TypeError('ext is not an object');
	}

	if (ext.kind !== 'audio' && ext.kind !== 'video') {
		throw new TypeError('invalid ext.kind');
	}

	// uri is mandatory.
	if (!ext.uri || typeof ext.uri !== 'string') {
		throw new TypeError('missing ext.uri');
	}

	// preferredId is mandatory.
	if (typeof ext.preferredId !== 'number') {
		throw new TypeError('missing ext.preferredId');
	}

	// preferredEncrypt is optional. If unset set it to false.
	if (ext.preferredEncrypt && typeof ext.preferredEncrypt !== 'boolean') {
		throw new TypeError('invalid ext.preferredEncrypt');
	} else if (!ext.preferredEncrypt) {
		ext.preferredEncrypt = false;
	}

	// direction is optional. If unset set it to sendrecv.
	if (ext.direction && typeof ext.direction !== 'string') {
		throw new TypeError('invalid ext.direction');
	} else if (!ext.direction) {
		ext.direction = 'sendrecv';
	}
}

/**
 * Validates RtpCodecParameters. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
function validateAndNormalizeRtpCodecParameters(
	codec: RtpCodecParameters
): void {
	const MimeTypeRegex = new RegExp('^(audio|video)/(.+)', 'i');

	if (typeof codec !== 'object') {
		throw new TypeError('codec is not an object');
	}

	// mimeType is mandatory.
	if (!codec.mimeType || typeof codec.mimeType !== 'string') {
		throw new TypeError('missing codec.mimeType');
	}

	const mimeTypeMatch = MimeTypeRegex.exec(codec.mimeType);

	if (!mimeTypeMatch) {
		throw new TypeError('invalid codec.mimeType');
	}

	// payloadType is mandatory.
	if (typeof codec.payloadType !== 'number') {
		throw new TypeError('missing codec.payloadType');
	}

	// clockRate is mandatory.
	if (typeof codec.clockRate !== 'number') {
		throw new TypeError('missing codec.clockRate');
	}

	const kind = mimeTypeMatch[1]!.toLowerCase() as MediaKind;

	// channels is optional. If unset, set it to 1 (just if audio).
	if (kind === 'audio') {
		if (typeof codec.channels !== 'number') {
			codec.channels = 1;
		}
	} else {
		delete codec.channels;
	}

	// parameters is optional. If unset, set it to an empty object.
	if (!codec.parameters || typeof codec.parameters !== 'object') {
		codec.parameters = {};
	}

	for (const key of Object.keys(codec.parameters)) {
		let value = codec.parameters[key];

		if (value === undefined) {
			codec.parameters[key] = '';
			value = '';
		}

		if (
			(typeof value !== 'string' && typeof value !== 'number') ||
			(Number.isInteger(value) && !utils.isSafeInt32(value))
		) {
			throw new TypeError(
				`invalid codec parameter [key:${key}, value:${value}]`
			);
		}

		// Specific parameters validation.
		if (key === 'apt') {
			if (typeof value !== 'number') {
				throw new TypeError('invalid codec apt parameter');
			}
		}
	}

	// rtcpFeedback is optional. If unset, set it to an empty array.
	if (!codec.rtcpFeedback || !Array.isArray(codec.rtcpFeedback)) {
		codec.rtcpFeedback = [];
	}

	for (const fb of codec.rtcpFeedback) {
		validateAndNormalizeRtcpFeedback(fb);
	}
}

/**
 * Validates RtpHeaderExtensionParameteters. It may modify given data by adding
 * missing fields with default values. It throws if invalid.
 */
function validateAndNormalizeRtpHeaderExtensionParameters(
	ext: RtpHeaderExtensionParameters
): void {
	if (typeof ext !== 'object') {
		throw new TypeError('ext is not an object');
	}

	// uri is mandatory.
	if (!ext.uri || typeof ext.uri !== 'string') {
		throw new TypeError('missing ext.uri');
	}

	// id is mandatory.
	if (typeof ext.id !== 'number') {
		throw new TypeError('missing ext.id');
	}

	// encrypt is optional. If unset set it to false.
	if (ext.encrypt && typeof ext.encrypt !== 'boolean') {
		throw new TypeError('invalid ext.encrypt');
	} else if (!ext.encrypt) {
		ext.encrypt = false;
	}

	// parameters is optional. If unset, set it to an empty object.
	if (!ext.parameters || typeof ext.parameters !== 'object') {
		ext.parameters = {};
	}

	for (const key of Object.keys(ext.parameters)) {
		let value = ext.parameters[key];

		if (value === undefined) {
			ext.parameters[key] = '';
			value = '';
		}

		if (
			(typeof value !== 'string' && typeof value !== 'number') ||
			(Number.isInteger(value) && !utils.isSafeInt32(value))
		) {
			throw new TypeError('invalid header extension parameter');
		}
	}
}

/**
 * Validates RtpEncodingParameters. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
function validateAndNormalizeRtpEncodingParameters(
	encoding: RtpEncodingParameters
): void {
	if (typeof encoding !== 'object') {
		throw new TypeError('encoding is not an object');
	}

	// ssrc is optional.
	if (encoding.ssrc && typeof encoding.ssrc !== 'number') {
		throw new TypeError('invalid encoding.ssrc');
	}

	// rid is optional.
	if (encoding.rid && typeof encoding.rid !== 'string') {
		throw new TypeError('invalid encoding.rid');
	}

	// rtx is optional.
	if (encoding.rtx && typeof encoding.rtx !== 'object') {
		throw new TypeError('invalid encoding.rtx');
	} else if (encoding.rtx) {
		// RTX ssrc is mandatory if rtx is present.
		if (typeof encoding.rtx.ssrc !== 'number') {
			throw new TypeError('missing encoding.rtx.ssrc');
		}
	}

	// dtx is optional. If unset set it to false.
	if (!encoding.dtx || typeof encoding.dtx !== 'boolean') {
		encoding.dtx = false;
	}

	// scalabilityMode is optional.
	if (
		encoding.scalabilityMode &&
		typeof encoding.scalabilityMode !== 'string'
	) {
		throw new TypeError('invalid encoding.scalabilityMode');
	}

	// maxBitrate is optional.
	if (
		encoding.maxBitrate !== undefined &&
		!utils.isSafeUnsignedInteger(encoding.maxBitrate)
	) {
		throw new TypeError('invalid encoding.maxBitrate');
	}
}

/**
 * Validates RtcpParameters. It may modify given data by adding missing
 * fields with default values.
 * It throws if invalid.
 */
function validateAndNormalizeRtcpParameters(rtcp: RtcpParameters): void {
	if (typeof rtcp !== 'object') {
		throw new TypeError('rtcp is not an object');
	}

	// cname is optional.
	if (rtcp.cname && typeof rtcp.cname !== 'string') {
		throw new TypeError('invalid rtcp.cname');
	}

	// reducedSize is optional. If unset set it to true.
	if (!rtcp.reducedSize || typeof rtcp.reducedSize !== 'boolean') {
		rtcp.reducedSize = true;
	}
}
