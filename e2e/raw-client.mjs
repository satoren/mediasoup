/* global window, document, AudioContext, MediaStream, RTCPeerConnection */

// Code that runs in the page, which uses neither mediasoup-client nor the values
// that the Router prefers. As any WebRTC endpoint that offers, it chooses the
// MIDs, the payload types and the ids of the RTP header extensions of everything
// that it sends and receives, all of it in a single RTCPeerConnection.
import * as sdpTransform from 'sdp-transform';

let pc;
const tracks = {};
const messages = [];
const channels = {};

async function rpc(method, data = {}) {
	const { result, error } = await window.rpc(method, data);

	if (error) {
		throw new Error(`${method}: ${error}`);
	}

	return result;
}

function createVideoTrack() {
	const canvas = document.createElement('canvas');

	canvas.width = 640;
	canvas.height = 360;

	const context = canvas.getContext('2d');
	let frame = 0;

	setInterval(() => {
		++frame;
		context.fillStyle = `hsl(${frame % 360} 60% 50%)`;
		context.fillRect(0, 0, 640, 360);
		context.fillStyle = 'white';
		context.fillRect((frame * 5) % 640, 150, 60, 60);
	}, 33);

	return canvas.captureStream(30).getVideoTracks()[0];
}

function createAudioTrack() {
	const context = new AudioContext();
	const oscillator = context.createOscillator();
	const destination = context.createMediaStreamDestination();

	oscillator.connect(destination);
	oscillator.start();

	return destination.stream.getAudioTracks()[0];
}

/**
 * Codecs of a media section of an offer. What is called `payloadType` in RTP
 * parameters is `preferredPayloadType` in RTP capabilities.
 */
function getCodecs(section, payloadTypeKey) {
	return section.rtp.map(({ payload, codec, rate, encoding }) => ({
		kind: section.type,
		mimeType: `${section.type}/${codec}`,
		[payloadTypeKey]: payload,
		clockRate: rate,
		channels: section.type === 'audio' ? Number(encoding ?? 1) : undefined,
		parameters: sdpTransform.parseParams(
			section.fmtp.find(fmtp => fmtp.payload === payload)?.config ?? ''
		),
		rtcpFeedback: (section.rtcpFb ?? [])
			.filter(fb => fb.payload === payload)
			.map(({ type, subtype }) => ({ type, parameter: subtype })),
	}));
}

function getSendParameters(section, routerRtpCapabilities) {
	const codecs = getCodecs(section, 'payloadType');
	const [{ payloadType }] = codecs;

	return {
		mid: String(section.mid),
		// Just the preferred one along with its RTX.
		codecs: codecs.filter(
			codec =>
				codec.payloadType === payloadType ||
				(/\/rtx$/i.test(codec.mimeType) && codec.parameters.apt === payloadType)
		),
		// An answer cannot have the ones that the Router does not support.
		headerExtensions: section.ext
			.filter(({ uri }) =>
				routerRtpCapabilities.headerExtensions.some(
					ext => ext.kind === section.type && ext.uri === uri
				)
			)
			.map(({ value, uri }) => ({ id: value, uri })),
		// The SSRC of RTX is optional.
		encodings: section.rids?.map(({ id }) => ({ rid: id })) ?? [
			{ ssrc: section.ssrcs[0].id },
		],
		rtcp: { cname: section.ssrcs?.[0].value },
	};
}

function getReceiveCapabilities(section) {
	return {
		codecs: getCodecs(section, 'preferredPayloadType'),
		headerExtensions: section.ext.map(({ value, uri }) => ({
			kind: section.type,
			preferredId: value,
			uri,
		})),
	};
}

function createAnswer(offer, transport, answers) {
	const { iceParameters, iceCandidates, dtlsParameters } = transport;
	const { algorithm, value } = dtlsParameters.fingerprints.find(
		fingerprint => fingerprint.algorithm === 'sha-256'
	);
	const lines = [
		'v=0',
		'o=- 1 1 IN IP4 0.0.0.0',
		's=-',
		't=0 0',
		'a=ice-lite',
		`a=group:BUNDLE ${offer.media.map(({ mid }) => mid).join(' ')}`,
	];

	for (const section of offer.media) {
		const { direction, rtpParameters } = answers[section.mid];
		const formats =
			rtpParameters?.codecs.map(codec => codec.payloadType).join(' ') ??
			section.payloads;

		lines.push(
			`m=${section.type} 7 ${section.protocol} ${formats}`,
			'c=IN IP4 127.0.0.1',
			`a=mid:${section.mid}`,
			`a=ice-ufrag:${iceParameters.usernameFragment}`,
			`a=ice-pwd:${iceParameters.password}`,
			...iceCandidates.map(
				({ foundation, protocol, priority, address, port, type }) =>
					`a=candidate:${foundation} 1 ${protocol} ${priority} ${address} ${port} typ ${type}`
			),
			'a=end-of-candidates',
			`a=fingerprint:${algorithm} ${value}`,
			'a=setup:passive'
		);

		if (!rtpParameters) {
			lines.push('a=sctp-port:5000', 'a=max-message-size:262144');

			continue;
		}

		lines.push('a=rtcp-mux', 'a=rtcp-rsize', `a=${direction}`);

		for (const codec of rtpParameters.codecs) {
			const { payloadType, mimeType, clockRate } = codec;
			const name = mimeType.split('/')[1];
			const config = Object.entries(codec.parameters)
				.map(([key, param]) => (param === '' ? key : `${key}=${param}`))
				.join(';');

			lines.push(
				`a=rtpmap:${payloadType} ${name}/${clockRate}${codec.channels > 1 ? `/${codec.channels}` : ''}`,
				...(config ? [`a=fmtp:${payloadType} ${config}`] : []),
				...codec.rtcpFeedback.map(({ type, parameter }) =>
					`a=rtcp-fb:${payloadType} ${type} ${parameter ?? ''}`.trim()
				)
			);
		}

		for (const { id, uri } of rtpParameters.headerExtensions) {
			lines.push(`a=extmap:${id} ${uri}`);
		}

		if (direction === 'sendonly') {
			const [{ ssrc, rtx }] = rtpParameters.encodings;
			const { cname } = rtpParameters.rtcp;

			lines.push(`a=msid:${section.mid} ${section.mid}`);

			if (rtx) {
				lines.push(`a=ssrc-group:FID ${ssrc} ${rtx.ssrc}`);
			}

			// NOTE: The browser takes the first one as the one of the media.
			lines.push(`a=ssrc:${ssrc} cname:${cname}`);

			if (rtx) {
				lines.push(`a=ssrc:${rtx.ssrc} cname:${cname}`);
			}
		} else if (section.rids) {
			lines.push(
				...section.rids.map(({ id }) => `a=rid:${id} recv`),
				`a=simulcast:recv ${section.rids.map(({ id }) => id).join(';')}`
			);
		}
	}

	return `${lines.join('\r\n')}\r\n`;
}

window.start = async ({ mimeType, encodings }) => {
	const routerRtpCapabilities = await rpc('getCapabilities');
	const isPreferred = codec =>
		codec.mimeType === mimeType &&
		(mimeType !== 'video/H264' ||
			/packetization-mode=1;profile-level-id=42e01f/.test(codec.sdpFmtpLine));

	pc = new RTCPeerConnection();

	const video = pc.addTransceiver(createVideoTrack(), {
		direction: 'sendonly',
		sendEncodings: encodings,
	});

	pc.addTransceiver(createAudioTrack(), { direction: 'sendonly' });
	video.setCodecPreferences(
		window.RTCRtpSender.getCapabilities('video').codecs.sort(
			(a, b) => isPreferred(b) - isPreferred(a)
		)
	);

	for (const kind of ['video', 'audio']) {
		const { receiver } = pc.addTransceiver(kind, { direction: 'recvonly' });
		const element = document.createElement(kind);

		element.autoplay = true;
		element.srcObject = new MediaStream([receiver.track]);
		document.body.append(element);
		tracks[kind] = receiver;
	}

	// Announced in-band, as browsers do unless told otherwise.
	channels.send = pc.createDataChannel('chat');

	await pc.setLocalDescription();

	const offer = sdpTransform.parse(pc.localDescription.sdp);
	const transport = await rpc('createTransport');
	const [{ type, hash }] = [offer.fingerprint ?? offer.media[0].fingerprint];
	const answers = {};
	const producerIds = {};

	await rpc('connect', {
		transportId: transport.id,
		dtlsParameters: {
			role: 'client',
			fingerprints: [{ algorithm: type, value: hash }],
		},
	});

	for (const section of offer.media) {
		if (section.direction === 'sendonly') {
			const rtpParameters = getSendParameters(section, routerRtpCapabilities);
			const { id } = await rpc('produce', {
				transportId: transport.id,
				kind: section.type,
				rtpParameters,
			});

			producerIds[section.type] = id;
			answers[section.mid] = { direction: 'recvonly', rtpParameters };
		} else if (section.direction === 'recvonly') {
			const { rtpParameters } = await rpc('consume', {
				transportId: transport.id,
				producerId: producerIds[section.type],
				rtpCapabilities: getReceiveCapabilities(section),
				mid: String(section.mid),
			});

			answers[section.mid] = { direction: 'sendonly', rtpParameters };
		} else {
			answers[section.mid] = {};
		}
	}

	await pc.setRemoteDescription({
		type: 'answer',
		sdp: createAnswer(offer, transport, answers),
	});

	for (const kind of ['video', 'audio']) {
		await rpc('resumeConsumer', { kind });
	}

	if (channels.send.readyState !== 'open') {
		await new Promise(resolve => (channels.send.onopen = resolve));
	}

	const { id: dataProducerId } = await rpc('produceData', {
		transportId: transport.id,
		sctpStreamParameters: { streamId: channels.send.id, ordered: true },
	});
	const { sctpStreamParameters } = await rpc('consumeData', {
		transportId: transport.id,
		dataProducerId,
	});

	channels.recv = pc.createDataChannel('chat', {
		negotiated: true,
		id: sctpStreamParameters.streamId,
	});
	channels.recv.binaryType = 'arraybuffer';
	channels.recv.onmessage = ({ data }) =>
		messages.push(typeof data === 'string' ? data : data.byteLength);
};

window.sendMessages = (count, binarySize) => {
	for (let i = 0; i < count; ++i) {
		channels.send.send(`message ${i}`);
	}

	channels.send.send(new Uint8Array(binarySize).buffer);
};

window.closeDataProducer = () => channels.send.close();

window.getState = async () => {
	const getInbound = async kind =>
		[...(await tracks[kind].getStats()).values()].find(
			entry => entry.type === 'inbound-rtp'
		);
	const video = await getInbound('video');
	const audio = await getInbound('audio');

	return {
		connectionStates: [pc.connectionState],
		framesDecoded: video?.framesDecoded ?? 0,
		audioPackets: audio?.packetsReceived ?? 0,
		audioEnergy: audio?.totalAudioEnergy ?? 0,
		dataChannelStates: [channels.send.readyState, channels.recv.readyState],
		messages,
	};
};
