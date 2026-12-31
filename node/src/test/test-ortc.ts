import * as mediasoup from '../';
import { UnsupportedError } from '../errors';
import * as ortc from '../ortc';

test('generateRouterRtpCapabilities() succeeds', () => {
	const mediaCodecs: mediasoup.types.RouterRtpCodecCapability[] = [
		{
			kind: 'audio',
			mimeType: 'audio/opus',
			clockRate: 48000,
			channels: 2,
			parameters: {
				useinbandfec: 1,
				foo: 'bar',
			},
		},
		{
			kind: 'video',
			mimeType: 'video/VP8',
			preferredPayloadType: 125, // Let's force it.
			clockRate: 90000,
		},
		{
			kind: 'video',
			mimeType: 'video/H264',
			clockRate: 90000,
			parameters: {
				'level-asymmetry-allowed': 1,
				'profile-level-id': '42e01f',
				foo: 'bar',
			},
			rtcpFeedback: [], // Will be ignored.
		},
	];

	const rtpCapabilities = ortc.generateRouterRtpCapabilities(mediaCodecs);

	expect(rtpCapabilities.codecs?.length).toBe(5);

	// opus.
	expect(rtpCapabilities.codecs?.[0]).toEqual({
		kind: 'audio',
		mimeType: 'audio/opus',
		preferredPayloadType: 100, // 100 is the first available dynamic PT.
		clockRate: 48000,
		channels: 2,
		parameters: {
			useinbandfec: 1,
			foo: 'bar',
		},
		rtcpFeedback: [
			{ type: 'nack', parameter: '' },
			{ type: 'transport-cc', parameter: '' },
			{ type: 'ack', parameter: 'ccfb' },
		],
	});

	// VP8.
	expect(rtpCapabilities.codecs?.[1]).toEqual({
		kind: 'video',
		mimeType: 'video/VP8',
		preferredPayloadType: 125,
		clockRate: 90000,
		parameters: {},
		rtcpFeedback: [
			{ type: 'nack', parameter: '' },
			{ type: 'nack', parameter: 'pli' },
			{ type: 'ccm', parameter: 'fir' },
			{ type: 'goog-remb', parameter: '' },
			{ type: 'transport-cc', parameter: '' },
			{ type: 'ack', parameter: 'ccfb' },
		],
	});

	// VP8 RTX.
	expect(rtpCapabilities.codecs?.[2]).toEqual({
		kind: 'video',
		mimeType: 'video/rtx',
		preferredPayloadType: 101, // 101 is the second available dynamic PT.
		clockRate: 90000,
		parameters: {
			apt: 125,
		},
		rtcpFeedback: [],
	});

	// H264.
	expect(rtpCapabilities.codecs?.[3]).toEqual({
		kind: 'video',
		mimeType: 'video/H264',
		preferredPayloadType: 102, // 102 is the third available dynamic PT.
		clockRate: 90000,
		parameters: {
			// Since packetization-mode param was not included in the H264 codec
			// and it's default value is 0, it's not added by ortc file.
			// 'packetization-mode'      : 0,
			'level-asymmetry-allowed': 1,
			'profile-level-id': '42e01f',
			foo: 'bar',
		},
		rtcpFeedback: [
			{ type: 'nack', parameter: '' },
			{ type: 'nack', parameter: 'pli' },
			{ type: 'ccm', parameter: 'fir' },
			{ type: 'goog-remb', parameter: '' },
			{ type: 'transport-cc', parameter: '' },
			{ type: 'ack', parameter: 'ccfb' },
		],
	});

	// H264 RTX.
	expect(rtpCapabilities.codecs?.[4]).toEqual({
		kind: 'video',
		mimeType: 'video/rtx',
		preferredPayloadType: 103,
		clockRate: 90000,
		parameters: {
			apt: 102,
		},
		rtcpFeedback: [],
	});
});

test('generateRouterRtpCapabilities() with unsupported codecs throws UnsupportedError', () => {
	let mediaCodecs: mediasoup.types.RouterRtpCodecCapability[];

	mediaCodecs = [
		{
			kind: 'audio',
			mimeType: 'audio/chicken',
			clockRate: 8000,
			channels: 4,
		},
	];

	expect(() => ortc.generateRouterRtpCapabilities(mediaCodecs)).toThrow(
		UnsupportedError
	);

	mediaCodecs = [
		{
			kind: 'audio',
			mimeType: 'audio/opus',
			clockRate: 48000,
			channels: 1,
		},
	];

	expect(() => ortc.generateRouterRtpCapabilities(mediaCodecs)).toThrow(
		UnsupportedError
	);
});

test('generateRouterRtpCapabilities() with too many codecs throws', () => {
	const mediaCodecs: mediasoup.types.RouterRtpCodecCapability[] = [];

	for (let i = 0; i < 100; ++i) {
		mediaCodecs.push({
			kind: 'audio',
			mimeType: 'audio/opus',
			clockRate: 48000,
			channels: 2,
		});
	}

	expect(() => ortc.generateRouterRtpCapabilities(mediaCodecs)).toThrow();
});

test('getProducerRtpParametersMapping(), getConsumableRtpParameters(), getConsumerRtpParameters() and getPipeConsumerRtpParameters() succeed', () => {
	const mediaCodecs: mediasoup.types.RouterRtpCodecCapability[] = [
		{
			kind: 'audio',
			mimeType: 'audio/opus',
			clockRate: 48000,
			channels: 2,
		},
		{
			kind: 'video',
			mimeType: 'video/H264',
			clockRate: 90000,
			parameters: {
				'level-asymmetry-allowed': 1,
				'packetization-mode': 1,
				'profile-level-id': '4d0032',
				bar: 'lalala',
			},
		},
	];

	const routerRtpCapabilities = ortc.generateRouterRtpCapabilities(mediaCodecs);

	const rtpParameters: mediasoup.types.RtpParameters = {
		codecs: [
			{
				mimeType: 'video/H264',
				payloadType: 111,
				clockRate: 90000,
				parameters: {
					foo: 1234,
					'packetization-mode': 1,
					'profile-level-id': '4d0032',
				},
				rtcpFeedback: [
					{ type: 'nack', parameter: '' },
					{ type: 'nack', parameter: 'pli' },
					{ type: 'goog-remb', parameter: '' },
				],
			},
			{
				mimeType: 'video/rtx',
				payloadType: 112,
				clockRate: 90000,
				parameters: {
					apt: 111,
				},
				rtcpFeedback: [],
			},
		],
		headerExtensions: [
			{
				uri: 'urn:ietf:params:rtp-hdrext:sdes:mid',
				id: 1,
			},
			{
				uri: 'urn:3gpp:video-orientation',
				id: 2,
			},
		],
		encodings: [
			{
				ssrc: 11111111,
				rtx: { ssrc: 11111112 },
				maxBitrate: 111111,
				scalabilityMode: 'L1T3',
			},
			{
				ssrc: 21111111,
				rtx: { ssrc: 21111112 },
				maxBitrate: 222222,
				scalabilityMode: 'L1T3',
			},
			{
				rid: 'high',
				maxBitrate: 333333,
				scalabilityMode: 'L1T3',
			},
		],
		rtcp: {
			cname: 'qwerty1234',
		},
	};

	const rtpMapping = ortc.getProducerRtpParametersMapping(
		rtpParameters,
		routerRtpCapabilities
	);

	expect(rtpMapping.codecs).toEqual([
		{ payloadType: 111, mappedPayloadType: 101 },
		{ payloadType: 112, mappedPayloadType: 102 },
	]);

	expect(rtpMapping.encodings[0]!.ssrc).toBe(11111111);
	expect(rtpMapping.encodings[0]!.rid).toBeUndefined();
	expect(typeof rtpMapping.encodings[0]!.mappedSsrc).toBe('number');
	expect(rtpMapping.encodings[1]!.ssrc).toBe(21111111);
	expect(rtpMapping.encodings[1]!.rid).toBeUndefined();
	expect(typeof rtpMapping.encodings[1]!.mappedSsrc).toBe('number');
	expect(rtpMapping.encodings[2]!.ssrc).toBeUndefined();
	expect(rtpMapping.encodings[2]!.rid).toBe('high');
	expect(typeof rtpMapping.encodings[2]!.mappedSsrc).toBe('number');

	const consumableRtpParameters = ortc.getConsumableRtpParameters(
		'video',
		rtpParameters,
		routerRtpCapabilities,
		rtpMapping
	);

	expect(consumableRtpParameters.codecs[0]!.mimeType).toBe('video/H264');
	expect(consumableRtpParameters.codecs[0]!.payloadType).toBe(101);
	expect(consumableRtpParameters.codecs[0]!.clockRate).toBe(90000);
	expect(consumableRtpParameters.codecs[0]!.parameters).toEqual({
		foo: 1234,
		'packetization-mode': 1,
		'profile-level-id': '4d0032',
	});

	expect(consumableRtpParameters.codecs[1]!.mimeType).toBe('video/rtx');
	expect(consumableRtpParameters.codecs[1]!.payloadType).toBe(102);
	expect(consumableRtpParameters.codecs[1]!.clockRate).toBe(90000);
	expect(consumableRtpParameters.codecs[1]!.parameters).toEqual({ apt: 101 });

	expect(consumableRtpParameters.encodings?.[0]).toEqual({
		ssrc: rtpMapping.encodings[0]!.mappedSsrc,
		maxBitrate: 111111,
		scalabilityMode: 'L1T3',
	});
	expect(consumableRtpParameters.encodings?.[1]).toEqual({
		ssrc: rtpMapping.encodings[1]!.mappedSsrc,
		maxBitrate: 222222,
		scalabilityMode: 'L1T3',
	});
	expect(consumableRtpParameters.encodings?.[2]).toEqual({
		ssrc: rtpMapping.encodings[2]!.mappedSsrc,
		maxBitrate: 333333,
		scalabilityMode: 'L1T3',
	});

	expect(consumableRtpParameters.rtcp).toEqual({
		cname: rtpParameters.rtcp?.cname,
		reducedSize: true,
	});

	const remoteRtpCapabilities: mediasoup.types.RtpCapabilities = {
		codecs: [
			{
				kind: 'audio',
				mimeType: 'audio/opus',
				preferredPayloadType: 100,
				clockRate: 48000,
				channels: 2,
				parameters: {},
				rtcpFeedback: [],
			},
			{
				kind: 'video',
				mimeType: 'video/H264',
				preferredPayloadType: 101,
				clockRate: 90000,
				parameters: {
					'packetization-mode': 1,
					'profile-level-id': '4d0032',
					baz: 'LOLOLO',
				},
				rtcpFeedback: [
					{ type: 'nack', parameter: '' },
					{ type: 'nack', parameter: 'pli' },
					{ type: 'foo', parameter: 'FOO' },
				],
			},
			{
				kind: 'video',
				mimeType: 'video/rtx',
				preferredPayloadType: 102,
				clockRate: 90000,
				parameters: {
					apt: 101,
				},
				rtcpFeedback: [],
			},
		],
		headerExtensions: [
			{
				kind: 'audio',
				uri: 'urn:ietf:params:rtp-hdrext:sdes:mid',
				preferredId: 1,
				preferredEncrypt: false,
				direction: 'sendrecv',
			},
			{
				kind: 'video',
				uri: 'urn:ietf:params:rtp-hdrext:sdes:mid',
				preferredId: 1,
				preferredEncrypt: false,
				direction: 'sendrecv',
			},
			{
				kind: 'video',
				uri: 'urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id',
				preferredId: 2,
				preferredEncrypt: false,
				direction: 'sendrecv',
			},
			{
				kind: 'audio',
				uri: 'urn:ietf:params:rtp-hdrext:ssrc-audio-level',
				preferredId: 6,
				preferredEncrypt: false,
				direction: 'sendrecv',
			},
			{
				kind: 'video',
				uri: 'urn:3gpp:video-orientation',
				preferredId: 8,
				preferredEncrypt: false,
				direction: 'sendrecv',
			},
		],
	};

	const consumerRtpParameters = ortc.getConsumerRtpParameters({
		consumableRtpParameters,
		remoteRtpCapabilities,
		pipe: false,
		enableMid: true,
		enableRtx: true,
		enableBwe: true,
	});

	expect(consumerRtpParameters.codecs.length).toEqual(2);
	expect(consumerRtpParameters.codecs[0]).toEqual({
		mimeType: 'video/H264',
		payloadType: 101,
		clockRate: 90000,
		parameters: {
			foo: 1234,
			'packetization-mode': 1,
			'profile-level-id': '4d0032',
		},
		rtcpFeedback: [
			{ type: 'nack', parameter: '' },
			{ type: 'nack', parameter: 'pli' },
			{ type: 'foo', parameter: 'FOO' },
		],
	});
	expect(consumerRtpParameters.codecs[1]).toEqual({
		mimeType: 'video/rtx',
		payloadType: 102,
		clockRate: 90000,
		parameters: {
			apt: 101,
		},
		rtcpFeedback: [],
	});

	expect(consumerRtpParameters.encodings!.length).toBe(1);
	expect(typeof consumerRtpParameters.encodings![0]!.ssrc).toBe('number');
	expect(typeof consumerRtpParameters.encodings![0]!.rtx).toBe('object');
	expect(typeof consumerRtpParameters.encodings![0]!.rtx?.ssrc).toBe('number');
	expect(consumerRtpParameters.encodings![0]!.scalabilityMode).toBe('L3T3');
	expect(consumerRtpParameters.encodings![0]!.maxBitrate).toBe(333333);

	expect(consumerRtpParameters.headerExtensions).toEqual([
		{
			uri: 'urn:ietf:params:rtp-hdrext:sdes:mid',
			id: 1,
			encrypt: false,
			parameters: {},
		},
		{
			uri: 'urn:3gpp:video-orientation',
			id: 8,
			encrypt: false,
			parameters: {},
		},
	]);

	expect(consumerRtpParameters.rtcp).toEqual({
		cname: rtpParameters.rtcp?.cname,
		reducedSize: true,
	});

	const pipeConsumerRtpParameters = ortc.getPipeConsumerRtpParameters({
		consumableRtpParameters,
		enableRtx: false,
	});

	expect(pipeConsumerRtpParameters.codecs.length).toEqual(1);
	expect(pipeConsumerRtpParameters.codecs[0]).toEqual({
		mimeType: 'video/H264',
		payloadType: 101,
		clockRate: 90000,
		parameters: {
			foo: 1234,
			'packetization-mode': 1,
			'profile-level-id': '4d0032',
		},
		rtcpFeedback: [
			{ type: 'nack', parameter: 'pli' },
			{ type: 'ccm', parameter: 'fir' },
		],
	});

	expect(pipeConsumerRtpParameters.encodings!.length).toBe(3);
	expect(typeof pipeConsumerRtpParameters.encodings![0]!.ssrc).toBe('number');
	expect(pipeConsumerRtpParameters.encodings![0]!.rtx).toBeUndefined();
	expect(typeof pipeConsumerRtpParameters.encodings![0]!.maxBitrate).toBe(
		'number'
	);
	expect(pipeConsumerRtpParameters.encodings![0]!.scalabilityMode).toBe('L1T3');
	expect(typeof pipeConsumerRtpParameters.encodings![1]!.ssrc).toBe('number');
	expect(pipeConsumerRtpParameters.encodings![1]!.rtx).toBeUndefined();
	expect(typeof pipeConsumerRtpParameters.encodings![1]!.maxBitrate).toBe(
		'number'
	);
	expect(pipeConsumerRtpParameters.encodings![1]!.scalabilityMode).toBe('L1T3');
	expect(typeof pipeConsumerRtpParameters.encodings![2]!.ssrc).toBe('number');
	expect(pipeConsumerRtpParameters.encodings![2]!.rtx).toBeUndefined();
	expect(typeof pipeConsumerRtpParameters.encodings![2]!.maxBitrate).toBe(
		'number'
	);
	expect(pipeConsumerRtpParameters.encodings![2]!.scalabilityMode).toBe('L1T3');

	// The Dependency-Descriptor header extension is not added since this Producer
	// did not negotiate it, so there is none to forward.
	expect(pipeConsumerRtpParameters.headerExtensions).toEqual([
		{
			uri: 'urn:3gpp:video-orientation',
			id: 8,
			encrypt: false,
			parameters: {},
		},
		{
			uri: 'http://www.webrtc.org/experiments/rtp-hdrext/playout-delay',
			id: 10,
			encrypt: false,
			parameters: {},
		},
		{
			uri: 'urn:mediasoup:params:rtp-hdrext:packet-id',
			id: 11,
			encrypt: false,
			parameters: {},
		},
	]);

	expect(pipeConsumerRtpParameters.rtcp).toEqual({
		cname: rtpParameters.rtcp?.cname,
		reducedSize: true,
	});
});

test('getProducerRtpParametersMapping() writes the selected H264 profile-level-id into the Producer codec', () => {
	const mediaCodecs: mediasoup.types.RouterRtpCodecCapability[] = [
		{
			kind: 'video',
			mimeType: 'video/H264',
			clockRate: 90000,
			parameters: {
				'level-asymmetry-allowed': 1,
				'packetization-mode': 1,
				// Constrained Baseline, level 3.1.
				'profile-level-id': '42e01f',
			},
		},
	];

	const routerRtpCapabilities = ortc.generateRouterRtpCapabilities(mediaCodecs);

	const rtpParameters: mediasoup.types.RtpParameters = {
		codecs: [
			{
				mimeType: 'video/H264',
				payloadType: 111,
				clockRate: 90000,
				parameters: {
					'packetization-mode': 1,
					// Constrained Baseline, level 5.2.
					'profile-level-id': '42e034',
				},
			},
		],
		headerExtensions: [],
		encodings: [{ ssrc: 11111111 }],
		rtcp: {
			cname: 'qwerty1234',
		},
	};

	const rtpMapping = ortc.getProducerRtpParametersMapping(
		rtpParameters,
		routerRtpCapabilities
	);

	// Level asymmetry is not allowed by both codecs, so the lower level is
	// selected.
	expect(rtpParameters.codecs[0]!.parameters).toEqual({
		'packetization-mode': 1,
		'profile-level-id': '42e01f',
	});

	const consumableRtpParameters = ortc.getConsumableRtpParameters(
		'video',
		rtpParameters,
		routerRtpCapabilities,
		rtpMapping
	);

	expect(consumableRtpParameters.codecs[0]!.parameters).toEqual({
		'packetization-mode': 1,
		'profile-level-id': '42e01f',
	});
});

test('H265 codecs match if they have the same profile, tier and transmission mode', () => {
	type Parameters = Record<string, string | number>;

	const getProducerParameters = (
		routerParameters: Parameters,
		producerParameters: Parameters
	): unknown => {
		const routerRtpCapabilities = ortc.generateRouterRtpCapabilities([
			{
				kind: 'video',
				mimeType: 'video/H265',
				clockRate: 90000,
				parameters: routerParameters,
			},
		]);
		const rtpParameters: mediasoup.types.RtpParameters = {
			codecs: [
				{
					mimeType: 'video/h265',
					payloadType: 111,
					clockRate: 90000,
					parameters: producerParameters,
				},
			],
			headerExtensions: [],
			encodings: [{ ssrc: 11111111 }],
			rtcp: { cname: 'qwerty1234' },
		};

		ortc.getProducerRtpParametersMapping(rtpParameters, routerRtpCapabilities);

		return rtpParameters.codecs[0]!.parameters;
	};

	const main = { 'profile-id': 1, 'tier-flag': 0, 'tx-mode': 'SRST' };

	for (const [routerParameters, producerParameters] of [
		[{}, {}],
		// Values by default.
		[{}, main],
		[main, {}],
		// The level of the Producer is kept.
		[
			{ ...main, 'level-id': 93 },
			{ ...main, 'level-id': 153 },
		],
		[{ 'profile-id': 2 }, { 'profile-id': 2 }],
	] as [Parameters, Parameters][]) {
		expect(getProducerParameters(routerParameters, producerParameters)).toEqual(
			producerParameters
		);
	}

	for (const [routerParameters, producerParameters] of [
		[{}, { 'profile-id': 2 }],
		[{ 'profile-id': 2 }, main],
		[main, { 'tier-flag': 1 }],
		[main, { 'tx-mode': 'MRST' }],
	] as [Parameters, Parameters][]) {
		expect(() =>
			getProducerParameters(routerParameters, producerParameters)
		).toThrow(UnsupportedError);
	}
});

test('getProducerRtpParametersMapping() with a H264 profile-level-id parsed as a number succeeds', () => {
	const mediaCodecs: mediasoup.types.RouterRtpCodecCapability[] = [
		{
			kind: 'video',
			mimeType: 'video/H264',
			clockRate: 90000,
			parameters: {
				'packetization-mode': 1,
				'profile-level-id': '640032',
			},
		},
	];

	const routerRtpCapabilities = ortc.generateRouterRtpCapabilities(mediaCodecs);

	const rtpParameters: mediasoup.types.RtpParameters = {
		codecs: [
			{
				mimeType: 'video/H264',
				payloadType: 111,
				clockRate: 90000,
				parameters: {
					'packetization-mode': 1,
					'profile-level-id': 640032,
				},
			},
		],
		headerExtensions: [],
		encodings: [{ ssrc: 11111111 }],
		rtcp: {
			cname: 'qwerty1234',
		},
	};

	const rtpMapping = ortc.getProducerRtpParametersMapping(
		rtpParameters,
		routerRtpCapabilities
	);

	expect(rtpMapping.codecs).toEqual([
		{ payloadType: 111, mappedPayloadType: 100 },
	]);
	expect(rtpParameters.codecs[0]!.parameters).toEqual({
		'packetization-mode': 1,
		'profile-level-id': '640032',
	});
});

test('codecs, RTCP feedback fields and RTP header extensions unknown to mediasoup are ignored in the RTP capabilities of an endpoint', () => {
	const routerRtpCapabilities = ortc.generateRouterRtpCapabilities([
		{ kind: 'video', mimeType: 'video/VP8', clockRate: 90000 },
	]);

	const rtpParameters: mediasoup.types.RtpParameters = {
		codecs: [
			{
				mimeType: 'video/VP8',
				payloadType: 111,
				clockRate: 90000,
			},
		],
		headerExtensions: [
			// @ts-expect-error --- Testing purposes.
			{ uri: 'urn:foo', id: 1 },
			{ uri: 'urn:3gpp:video-orientation', id: 2 },
		],
		encodings: [{ ssrc: 11111111 }],
	};

	ortc.validateAndNormalizeRtpParameters(rtpParameters);

	const consumableRtpParameters = ortc.getConsumableRtpParameters(
		'video',
		rtpParameters,
		routerRtpCapabilities,
		ortc.getProducerRtpParametersMapping(rtpParameters, routerRtpCapabilities)
	);

	// What the application gave is not lost.
	expect(rtpParameters.headerExtensions!.length).toBe(2);

	const remoteRtpCapabilities: mediasoup.types.RtpCapabilities = {
		codecs: [
			{
				kind: 'video',
				mimeType: 'video/foo',
				preferredPayloadType: 110,
				clockRate: 90000,
			},
			// Its values are not valid.
			{
				kind: 'audio',
				mimeType: 'audio/telephone-event',
				preferredPayloadType: 109,
				clockRate: 0,
				channels: 1,
			},
			// @ts-expect-error --- The payload type is not told.
			{
				kind: 'video',
				mimeType: 'video/vp8',
				clockRate: 90000,
				rtcpFeedback: [
					// @ts-expect-error --- Testing purposes.
					{ type: 'nack', parameter: 'pli', payloadType: 96 },
				],
			},
		],
		headerExtensions: [
			// @ts-expect-error --- Testing purposes.
			{ kind: 'video', uri: 'urn:foo', preferredId: 3 },
			{ kind: 'video', uri: 'urn:3gpp:video-orientation', preferredId: 4 },
		],
	};

	expect(ortc.canConsume(consumableRtpParameters, remoteRtpCapabilities)).toBe(
		true
	);

	const consumerRtpParameters = ortc.getConsumerRtpParameters({
		consumableRtpParameters,
		remoteRtpCapabilities,
		pipe: false,
		enableMid: true,
		enableRtx: true,
		enableBwe: true,
	});

	expect(
		consumerRtpParameters.codecs.map(({ mimeType, payloadType }) => ({
			mimeType,
			payloadType,
		}))
	).toEqual([{ mimeType: 'video/VP8', payloadType: 100 }]);
	expect(consumerRtpParameters.headerExtensions).toEqual([
		{
			uri: 'urn:3gpp:video-orientation',
			id: 4,
			encrypt: false,
			parameters: {},
		},
	]);
});

test('getProducerRtpParametersMapping() with empty codec parameters succeeds', () => {
	for (const [mimeType, parameter] of [
		['video/VP9', 'profile-id'],
		['video/H264', 'packetization-mode'],
	] as const) {
		const caps = ortc.generateRouterRtpCapabilities([
			{ kind: 'video', mimeType, clockRate: 90000 },
		]);
		const getMapping = (
			value: unknown
		): mediasoup.types.RtpCodecsEncodingsMapping => {
			const rtpParameters: mediasoup.types.RtpParameters = {
				codecs: [
					{
						mimeType,
						payloadType: 111,
						clockRate: 90000,
						parameters: { [parameter]: value },
					},
				],
				encodings: [{ ssrc: 11111111 }],
			};

			ortc.validateAndNormalizeRtpParameters(rtpParameters);

			return ortc.getProducerRtpParametersMapping(rtpParameters, caps);
		};

		for (const value of ['', undefined]) {
			expect(getMapping(value).codecs).toEqual([
				{ payloadType: 111, mappedPayloadType: 100 },
			]);
		}

		expect(() => getMapping(1)).toThrow(UnsupportedError);
	}
});

test('getProducerRtpParametersMapping() with incompatible params throws UnsupportedError', () => {
	const mediaCodecs: mediasoup.types.RouterRtpCodecCapability[] = [
		{
			kind: 'audio',
			mimeType: 'audio/opus',
			clockRate: 48000,
			channels: 2,
		},
		{
			kind: 'video',
			mimeType: 'video/H264',
			clockRate: 90000,
			parameters: {
				'packetization-mode': 1,
				'profile-level-id': '640032',
			},
		},
	];

	const routerRtpCapabilities = ortc.generateRouterRtpCapabilities(mediaCodecs);

	const rtpParameters = {
		codecs: [
			{
				mimeType: 'video/VP8',
				payloadType: 120,
				clockRate: 90000,
				rtcpFeedback: [
					{ type: 'nack', parameter: '' },
					{ type: 'nack', parameter: 'fir' },
				],
			},
		],
		headerExtensions: [],
		encodings: [{ ssrc: 11111111 }],
		rtcp: {
			cname: 'qwerty1234',
		},
	};

	expect(() =>
		ortc.getProducerRtpParametersMapping(rtpParameters, routerRtpCapabilities)
	).toThrow(UnsupportedError);
});

test('getProducerRtpParametersMapping() with RTX apt pointing to a non media codec throws', () => {
	const mediaCodecs: mediasoup.types.RouterRtpCodecCapability[] = [
		{
			kind: 'video',
			mimeType: 'video/VP8',
			clockRate: 90000,
		},
	];

	const routerRtpCapabilities = ortc.generateRouterRtpCapabilities(mediaCodecs);

	// The apt parameter of the RTX codec is its own payload type, which is not a
	// media codec.
	const rtpParameters = {
		codecs: [
			{
				mimeType: 'video/VP8',
				payloadType: 111,
				clockRate: 90000,
			},
			{
				mimeType: 'video/rtx',
				payloadType: 112,
				clockRate: 90000,
				parameters: { apt: 112 },
			},
		],
		headerExtensions: [],
		encodings: [{ ssrc: 11111111 }],
		rtcp: {
			cname: 'qwerty1234',
		},
	};

	expect(() =>
		ortc.getProducerRtpParametersMapping(rtpParameters, routerRtpCapabilities)
	).toThrow(TypeError);
});

test('validateAndNormalizeRtpParameters() and validateAndNormalizeRtpCapabilities() with an integer parameter that does not fit in 32 bits throw TypeError', () => {
	const createRtpParameters = (
		codecValue: number,
		extValue: number
	): mediasoup.types.RtpParameters => ({
		codecs: [
			{
				mimeType: 'video/VP8',
				payloadType: 101,
				clockRate: 90000,
				parameters: { foo: codecValue },
			},
		],
		headerExtensions: [
			{
				uri: 'urn:ietf:params:rtp-hdrext:sdes:mid',
				id: 1,
				parameters: { bar: extValue },
			},
		],
		encodings: [{ ssrc: 11111111 }],
		rtcp: {
			cname: 'qwerty1234',
		},
	});

	const createRtpCapabilities = (
		codecValue: number
	): mediasoup.types.RtpCapabilities => ({
		codecs: [
			{
				kind: 'video',
				mimeType: 'video/VP8',
				preferredPayloadType: 101,
				clockRate: 90000,
				parameters: { foo: codecValue },
			},
		],
	});

	// The highest and the lowest values that fit in 32 bits are valid.
	expect(() =>
		ortc.validateAndNormalizeRtpParameters(
			createRtpParameters(2 ** 31 - 1, -(2 ** 31))
		)
	).not.toThrow();

	expect(() =>
		ortc.validateAndNormalizeRtpCapabilities(createRtpCapabilities(2 ** 31 - 1))
	).not.toThrow();

	// In a codec parameter.
	expect(() =>
		ortc.validateAndNormalizeRtpParameters(createRtpParameters(2 ** 31, 0))
	).toThrow(TypeError);

	// In a header extension parameter.
	expect(() =>
		ortc.validateAndNormalizeRtpParameters(
			createRtpParameters(0, -(2 ** 31) - 1)
		)
	).toThrow(TypeError);

	// In a codec capability parameter.
	expect(() =>
		ortc.validateAndNormalizeRtpCapabilities(createRtpCapabilities(2 ** 31))
	).toThrow(TypeError);
});

test('RED codecs reference the payload types of the codec they carry', () => {
	const opus = { mimeType: 'audio/opus', clockRate: 48000, channels: 2 };
	const red = { mimeType: 'audio/red', clockRate: 48000, channels: 2 };

	// RED is given before Opus, and its payload types are ignored.
	const caps = ortc.generateRouterRtpCapabilities([
		{ kind: 'audio', ...red, parameters: { '111/111': '' } },
		{ kind: 'audio', ...opus },
	]);

	expect(caps.codecs!.map(codec => [codec.mimeType, codec.parameters])).toEqual(
		[
			['audio/red', { '101/101': '' }],
			['audio/opus', {}],
		]
	);

	// Payload types may not be given.
	for (const [parameters, consumableParameters] of [
		[{ '111/111/111': '' }, { '101/101/101': '' }],
		[{}, { '101/101': '' }],
	]) {
		const rtpParameters: mediasoup.types.RtpParameters = {
			codecs: [
				{ ...red, payloadType: 63, parameters },
				{ ...opus, payloadType: 111 },
			],
			encodings: [{ ssrc: 11111111 }],
		};

		ortc.validateAndNormalizeRtpParameters(rtpParameters);

		const rtpMapping = ortc.getProducerRtpParametersMapping(
			rtpParameters,
			caps
		);
		const consumableRtpParameters = ortc.getConsumableRtpParameters(
			'audio',
			rtpParameters,
			caps,
			rtpMapping
		);

		expect(
			consumableRtpParameters.codecs.map(codec => [
				codec.mimeType,
				codec.payloadType,
				codec.parameters,
			])
		).toEqual([
			['audio/opus', 101, {}],
			['audio/red', 100, consumableParameters],
		]);
	}
});

test('RED codecs without the codec they carry throw', () => {
	const opus = { mimeType: 'audio/opus', clockRate: 48000, channels: 2 };
	const red = { mimeType: 'audio/red', clockRate: 48000, channels: 2 };

	expect(() =>
		ortc.generateRouterRtpCapabilities([{ kind: 'audio', ...red }])
	).toThrow(UnsupportedError);

	const caps = ortc.generateRouterRtpCapabilities([
		{ kind: 'audio', ...opus },
		{ kind: 'audio', ...red },
	]);

	for (const codecs of [
		[{ ...red, payloadType: 63 }],
		[
			{ ...opus, payloadType: 111 },
			{ ...red, payloadType: 63, parameters: { '112/112': '' } },
		],
	]) {
		const rtpParameters = { codecs, encodings: [{ ssrc: 11111111 }] };

		ortc.validateAndNormalizeRtpParameters(rtpParameters);

		expect(() =>
			ortc.getProducerRtpParametersMapping(rtpParameters, caps)
		).toThrow(TypeError);
	}
});

test('getConsumerRtpParameters() does not use congestion control feedback if a codec unknown to mediasoup lacks it', () => {
	const ccfb = { type: 'ack', parameter: 'ccfb' };
	const consumableRtpParameters: mediasoup.types.RtpParameters = {
		codecs: [
			{
				mimeType: 'video/VP8',
				payloadType: 101,
				clockRate: 90000,
				parameters: {},
				rtcpFeedback: [ccfb],
			},
		],
		headerExtensions: [],
		encodings: [{ ssrc: 11111111 }],
		rtcp: { cname: 'foo' },
	};

	for (const rtcpFeedback of [[ccfb], []]) {
		const { codecs } = ortc.getConsumerRtpParameters({
			consumableRtpParameters,
			remoteRtpCapabilities: {
				codecs: [
					{
						kind: 'video',
						mimeType: 'video/VP8',
						preferredPayloadType: 101,
						clockRate: 90000,
						parameters: {},
						rtcpFeedback: [ccfb],
					},
					{
						kind: 'video',
						mimeType: 'video/foo',
						preferredPayloadType: 110,
						clockRate: 90000,
						parameters: {},
						rtcpFeedback,
					},
				],
				headerExtensions: [],
			},
			pipe: false,
			enableMid: true,
			enableRtx: true,
			enableBwe: true,
		});

		expect(codecs[0]!.rtcpFeedback).toEqual(rtcpFeedback);
	}
});

test('getConsumerRtpParameters() negotiates a single BWE mechanism', () => {
	const absSendTime =
		'http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time';
	const transportWideCc =
		'http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01';
	const ccfb = { type: 'ack', parameter: 'ccfb' };
	const transportCc = { type: 'transport-cc', parameter: '' };
	const remb = { type: 'goog-remb', parameter: '' };
	const caps = ortc.generateRouterRtpCapabilities([
		{ kind: 'video', mimeType: 'video/VP8', clockRate: 90000 },
	]);
	const rtpParameters: mediasoup.types.RtpParameters = {
		codecs: [
			{ mimeType: 'video/VP8', payloadType: 111, clockRate: 90000 },
			{
				mimeType: 'video/rtx',
				payloadType: 112,
				clockRate: 90000,
				parameters: { apt: 111 },
			},
		],
		encodings: [{ ssrc: 11111111, rtx: { ssrc: 11111112 } }],
	};

	ortc.validateAndNormalizeRtpParameters(rtpParameters);

	const consumableRtpParameters = ortc.getConsumableRtpParameters(
		'video',
		rtpParameters,
		caps,
		ortc.getProducerRtpParametersMapping(rtpParameters, caps)
	);

	for (const {
		supported,
		audioSupported,
		enableBwe,
		rtcpFeedback,
		rtxRtcpFeedback,
		headerExtensions,
	} of [
		// It must be in all the codecs, including RTX.
		{
			supported: [remb, transportCc, ccfb],
			audioSupported: [transportCc, ccfb],
			enableBwe: true,
			rtcpFeedback: [ccfb],
			rtxRtcpFeedback: [ccfb],
			headerExtensions: [absSendTime],
		},
		{
			supported: [remb, transportCc],
			audioSupported: [transportCc],
			enableBwe: true,
			rtcpFeedback: [transportCc],
			rtxRtcpFeedback: [],
			headerExtensions: [absSendTime, transportWideCc],
		},
		// The endpoint would ignore it if some codec of the transport lacks it.
		{
			supported: [remb, transportCc, ccfb],
			audioSupported: [transportCc],
			enableBwe: true,
			rtcpFeedback: [transportCc],
			rtxRtcpFeedback: [],
			headerExtensions: [absSendTime, transportWideCc],
		},
		{
			supported: [remb, transportCc, ccfb],
			audioSupported: [transportCc, ccfb],
			enableBwe: false,
			rtcpFeedback: [],
			rtxRtcpFeedback: [],
			headerExtensions: [],
		},
	]) {
		const consumerRtpParameters = ortc.getConsumerRtpParameters({
			consumableRtpParameters,
			remoteRtpCapabilities: {
				codecs: [
					{
						kind: 'video',
						mimeType: 'video/VP8',
						preferredPayloadType: 100,
						clockRate: 90000,
						rtcpFeedback: supported,
					},
					{
						kind: 'video',
						mimeType: 'video/rtx',
						preferredPayloadType: 101,
						clockRate: 90000,
						parameters: { apt: 100 },
						rtcpFeedback: [],
					},
					{
						kind: 'audio',
						mimeType: 'audio/opus',
						preferredPayloadType: 102,
						clockRate: 48000,
						channels: 2,
						rtcpFeedback: audioSupported,
					},
				],
				headerExtensions: caps.headerExtensions!.filter(
					ext => ext.uri === absSendTime || ext.uri === transportWideCc
				),
			},
			pipe: false,
			enableMid: true,
			enableRtx: true,
			enableBwe,
		});

		expect(consumerRtpParameters.codecs.map(c => c.rtcpFeedback)).toEqual([
			rtcpFeedback,
			rtxRtcpFeedback,
		]);
		expect(consumerRtpParameters.headerExtensions!.map(ext => ext.uri)).toEqual(
			headerExtensions
		);
	}
});

describe('payload types and header extension ids of a Consumer', () => {
	const mediaCodecs: mediasoup.types.RouterRtpCodecCapability[] = [
		{ kind: 'audio', mimeType: 'audio/opus', clockRate: 48000, channels: 2 },
		{ kind: 'audio', mimeType: 'audio/red', clockRate: 48000, channels: 2 },
		{ kind: 'video', mimeType: 'video/VP8', clockRate: 90000 },
	];
	const midUri = 'urn:ietf:params:rtp-hdrext:sdes:mid';
	const twccUri =
		'http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01';

	function getConsumableRtpParameters(
		kind: mediasoup.types.MediaKind,
		caps: mediasoup.types.RtpCapabilities
	): mediasoup.types.RtpParameters {
		const rtpParameters: mediasoup.types.RtpParameters = {
			codecs:
				kind === 'audio'
					? [
							{
								mimeType: 'audio/opus',
								payloadType: 111,
								clockRate: 48000,
								channels: 2,
							},
							{
								mimeType: 'audio/red',
								payloadType: 63,
								clockRate: 48000,
								channels: 2,
							},
						]
					: [
							{ mimeType: 'video/VP8', payloadType: 96, clockRate: 90000 },
							{
								mimeType: 'video/rtx',
								payloadType: 97,
								clockRate: 90000,
								parameters: { apt: 96 },
							},
						],
			encodings: [{ ssrc: 11111111 }],
		};

		ortc.validateAndNormalizeRtpParameters(rtpParameters);

		return ortc.getConsumableRtpParameters(
			kind,
			rtpParameters,
			caps,
			ortc.getProducerRtpParametersMapping(rtpParameters, caps)
		);
	}

	function getResult(
		consumableRtpParameters: mediasoup.types.RtpParameters,
		remoteRtpCapabilities: mediasoup.types.RtpCapabilities
	): {
		codecs: unknown[];
		headerExtensions: unknown[];
		mapping: unknown[];
	} {
		ortc.validateAndNormalizeRtpCapabilities(remoteRtpCapabilities);

		const { codecs, headerExtensions } = ortc.getConsumerRtpParameters({
			consumableRtpParameters,
			remoteRtpCapabilities,
			pipe: false,
			enableMid: true,
			enableRtx: true,
			enableBwe: true,
		});

		return {
			codecs: codecs.map(codec => [codec.payloadType, codec.parameters]),
			headerExtensions: headerExtensions!.map(({ uri, id }) => [uri, id]),
			mapping: ortc
				.getConsumerRtpCodecsMapping(
					consumableRtpParameters,
					remoteRtpCapabilities
				)
				.map(({ payloadType, mappedPayloadType }) => [
					payloadType,
					mappedPayloadType,
				]),
		};
	}

	test('are the ones of the Router if they are given', () => {
		const caps = ortc.generateRouterRtpCapabilities(mediaCodecs);

		for (const kind of ['audio', 'video'] as const) {
			const consumable = getConsumableRtpParameters(kind, caps);
			const { codecs, headerExtensions, mapping } = getResult(consumable, caps);

			expect(codecs).toEqual(
				consumable.codecs.map(codec => [codec.payloadType, codec.parameters])
			);
			expect(headerExtensions).toEqual(
				consumable
					// It is not used along with congestion control feedback, which the
					// Router supports.
					.headerExtensions!.filter(({ uri }) => uri !== twccUri)
					.map(({ uri, id }) => [uri, id])
			);
			expect(mapping).toEqual(
				consumable.codecs.map(({ payloadType }) => [payloadType, payloadType])
			);
		}
	});

	test('are the ones of the Router even if other codec of the capabilities matches', () => {
		const h264 = (
			profileLevelId: string
		): mediasoup.types.RouterRtpCodecCapability => ({
			kind: 'video',
			mimeType: 'video/H264',
			clockRate: 90000,
			parameters: {
				'packetization-mode': 1,
				'profile-level-id': profileLevelId,
			},
		});
		// Same profile.
		const caps = ortc.generateRouterRtpCapabilities([
			h264('42e01f'),
			h264('42e034'),
		]);
		const consumable: mediasoup.types.RtpParameters = {
			codecs: [
				{
					mimeType: 'video/H264',
					payloadType: 102,
					clockRate: 90000,
					parameters: {
						'packetization-mode': 1,
						'profile-level-id': '42e034',
					},
				},
			],
			headerExtensions: [],
			encodings: [{ ssrc: 11111111 }],
		};

		expect(getResult(consumable, caps).mapping).toEqual([[102, 102]]);
	});

	test('are the ones of the remote side', () => {
		const caps = ortc.generateRouterRtpCapabilities(mediaCodecs);

		expect(
			getResult(getConsumableRtpParameters('video', caps), {
				codecs: [
					{
						kind: 'video',
						mimeType: 'video/rtx',
						preferredPayloadType: 121,
						clockRate: 90000,
						parameters: { apt: 120 },
					},
					{
						kind: 'video',
						mimeType: 'video/VP8',
						preferredPayloadType: 96,
						clockRate: 90000,
					},
					{
						kind: 'video',
						mimeType: 'video/rtx',
						preferredPayloadType: 97,
						clockRate: 90000,
						parameters: { apt: 96 },
					},
				],
				headerExtensions: [
					// Those of the other kind are ignored.
					{ kind: 'audio', uri: midUri, preferredId: 9 },
					{ kind: 'video', uri: midUri, preferredId: 4 },
					{ kind: 'video', uri: twccUri, preferredId: 1 },
					// It does not fit in one-byte headers.
					{
						kind: 'video',
						uri: 'urn:3gpp:video-orientation',
						preferredId: 15,
					},
				],
			})
		).toEqual({
			codecs: [
				[96, {}],
				[97, { apt: 96 }],
			],
			headerExtensions: [
				[midUri, 4],
				[twccUri, 1],
			],
			mapping: [
				[102, 96],
				[103, 97],
			],
		});

		expect(
			getResult(getConsumableRtpParameters('audio', caps), {
				codecs: [
					{
						kind: 'audio',
						mimeType: 'audio/red',
						preferredPayloadType: 63,
						clockRate: 48000,
						channels: 2,
						parameters: { '111/111': '' },
					},
					{
						kind: 'audio',
						mimeType: 'audio/opus',
						preferredPayloadType: 111,
						clockRate: 48000,
						channels: 2,
					},
				],
			})
		).toEqual({
			codecs: [
				[111, {}],
				[63, { '111/111': '' }],
			],
			headerExtensions: [],
			mapping: [
				[100, 111],
				[101, 63],
			],
		});
	});

	test('are the ones of the Router just in codecs whose payload type is not valid', () => {
		const caps = ortc.generateRouterRtpCapabilities(mediaCodecs);

		for (const preferredPayloadType of [undefined, 255]) {
			expect(
				getResult(getConsumableRtpParameters('video', caps), {
					codecs: [
						{
							kind: 'video',
							mimeType: 'video/VP8',
							preferredPayloadType: 96,
							clockRate: 90000,
						},
						{
							kind: 'video',
							mimeType: 'video/rtx',
							// @ts-expect-error --- Testing purposes.
							preferredPayloadType,
							clockRate: 90000,
							parameters: { apt: 96 },
						},
					],
				})
			).toEqual({
				codecs: [
					[96, {}],
					[103, { apt: 96 }],
				],
				headerExtensions: [],
				mapping: [
					[102, 96],
					[103, 103],
				],
			});
		}
	});

	test('are the ones of the Router if those of the remote side are repeated', () => {
		const caps = ortc.generateRouterRtpCapabilities(mediaCodecs);

		expect(
			getResult(getConsumableRtpParameters('video', caps), {
				codecs: [
					{
						kind: 'video',
						mimeType: 'video/VP8',
						preferredPayloadType: 96,
						clockRate: 90000,
					},
					{
						kind: 'video',
						mimeType: 'video/rtx',
						preferredPayloadType: 96,
						clockRate: 90000,
						parameters: { apt: 96 },
					},
				],
				headerExtensions: [
					{ kind: 'video', uri: midUri, preferredId: 1 },
					{ kind: 'video', uri: twccUri, preferredId: 1 },
				],
			})
		).toEqual({
			codecs: [
				[102, {}],
				[103, { apt: 102 }],
			],
			headerExtensions: [[midUri, 1]],
			mapping: [
				[102, 102],
				[103, 103],
			],
		});
	});
});
