/* global window, document, AudioContext, MediaStream */

// Code that runs in the page. A single endpoint sends media through a transport
// and receives it back through another one.
import { Device } from 'mediasoup-client';

let device;
let sendTransport;
let recvTransport;
let dataProducer;
let dataConsumer;
let withCcfb = false;
const producers = {};
const consumers = {};
const messages = [];

async function rpc(method, data = {}) {
	const { result, error } = await window.rpc(method, data);

	if (error) {
		throw new Error(`${method}: ${error}`);
	}

	return result;
}

/**
 * mediasoup-client neither answers with congestion control feedback for RTX, so
 * the browser ignores it in the media that it sends, nor removes Transport-CC.
 */
function useCcfbWhenSending() {
	const { prototype } = window.RTCPeerConnection;
	const { setRemoteDescription } = prototype;

	prototype.setRemoteDescription = function ({ type, sdp }) {
		if (type === 'answer') {
			sdp = sdp
				.split('\r\n')
				.filter(line => !/ack ccfb|transport-cc|transport-wide-cc/.test(line))
				.join('\r\n')
				// The attribute goes at the end of each media section.
				.split(/(?=^m=)/m)
				.map(section =>
					/^m=(audio|video)/.test(section)
						? `${section}a=rtcp-fb:* ack ccfb\r\n`
						: section
				)
				.join('');
		}

		return setRemoteDescription.call(this, { type, sdp });
	};
}

function useJustCcfb({ codecs, headerExtensions, ...rest }) {
	return {
		...rest,
		codecs: codecs.map(codec => ({
			...codec,
			rtcpFeedback: [
				...codec.rtcpFeedback.filter(
					({ type }) => type !== 'transport-cc' && type !== 'ack'
				),
				{ type: 'ack', parameter: 'ccfb' },
			],
		})),
		headerExtensions: headerExtensions.filter(
			({ uri }) => !uri.includes('transport-wide-cc')
		),
	};
}

async function createTransport(direction) {
	const options = await rpc('createTransport', { direction });
	const transport =
		direction === 'send'
			? device.createSendTransport(options)
			: device.createRecvTransport(options);
	const forward = method => (data, callback, errback) =>
		rpc(method, { transportId: transport.id, ...data }).then(callback, errback);

	transport.on('connect', forward('connect'));

	if (direction === 'send') {
		transport.on('produce', ({ rtpParameters, ...data }, ...callbacks) =>
			forward('produce')(
				{
					...data,
					rtpParameters: withCcfb ? useJustCcfb(rtpParameters) : rtpParameters,
				},
				...callbacks
			)
		);
		transport.on('producedata', forward('produceData'));
	}

	return transport;
}

function createVideoTrack() {
	const canvas = document.createElement('canvas');

	canvas.width = 640;
	canvas.height = 360;

	const context = canvas.getContext('2d');
	let frame = 0;

	setInterval(() => {
		++frame;

		// Something simple to encode, so the browser does not disable any layer.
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

async function consume(producer) {
	const consumer = await recvTransport.consume(
		await rpc('consume', {
			transportId: recvTransport.id,
			producerId: producer.id,
			rtpCapabilities: device.rtpCapabilities,
		})
	);
	const element = document.createElement(consumer.kind);

	element.autoplay = true;
	element.srcObject = new MediaStream([consumer.track]);
	document.body.append(element);
	consumers[consumer.kind] = consumer;

	await rpc('resumeConsumer', { kind: consumer.kind });
}

async function waitForOpen(dataEntity) {
	if (dataEntity.readyState !== 'open') {
		await new Promise(resolve => dataEntity.on('open', resolve));
	}
}

window.start = async ({ mimeType, encodings, ...options }) => {
	withCcfb = options.withCcfb;

	if (withCcfb) {
		useCcfbWhenSending();
	}

	// NOTE: A headless browser is not detected.
	device = await Device.factory({ handlerName: 'Chrome111' });

	await device.load({ routerRtpCapabilities: await rpc('getCapabilities') });

	sendTransport = await createTransport('send');
	recvTransport = await createTransport('recv');

	const codec = device.rtpCapabilities.codecs.find(
		entry => entry.mimeType.toLowerCase() === mimeType.toLowerCase()
	);

	if (!codec) {
		throw new Error(`the browser does not support ${mimeType}`);
	}

	producers.video = await sendTransport.produce({
		track: createVideoTrack(),
		codec,
		encodings,
	});
	producers.audio = await sendTransport.produce({ track: createAudioTrack() });

	await consume(producers.video);
	await consume(producers.audio);

	dataProducer = await sendTransport.produceData({ ordered: true });

	dataConsumer = await recvTransport.consumeData(
		await rpc('consumeData', {
			transportId: recvTransport.id,
			dataProducerId: dataProducer.id,
		})
	);

	dataConsumer.on('message', message =>
		messages.push(typeof message === 'string' ? message : message.byteLength)
	);

	await waitForOpen(dataProducer);
	await waitForOpen(dataConsumer);
};

window.sendMessages = (count, binarySize) => {
	for (let i = 0; i < count; ++i) {
		dataProducer.send(`message ${i}`);
	}

	dataProducer.send(new Uint8Array(binarySize).buffer);
};

window.closeDataProducer = () => dataProducer.close();

window.closeDataConsumer = () => dataConsumer.close();

window.setMaxSpatialLayer = spatialLayer =>
	producers.video.setMaxSpatialLayer(spatialLayer);

window.restartIce = async () => {
	for (const transport of [sendTransport, recvTransport]) {
		await transport.restartIce({
			iceParameters: await rpc('restartIce', { transportId: transport.id }),
		});
	}
};

window.getState = async () => {
	const getInbound = async kind =>
		[...(await consumers[kind].getStats()).values()].find(
			entry => entry.type === 'inbound-rtp'
		);
	const video = await getInbound('video');
	const audio = await getInbound('audio');
	const sendTransportStats = [
		...(await sendTransport.getStats()).values(),
	].find(entry => entry.type === 'transport');

	return {
		connectionStates: [
			sendTransport.connectionState,
			recvTransport.connectionState,
		],
		framesDecoded: video?.framesDecoded ?? 0,
		audioPackets: audio?.packetsReceived ?? 0,
		audioEnergy: audio?.totalAudioEnergy ?? 0,
		// NOTE: Its name is misspelled in some versions of Chromium, such as 153.
		ccfbReceived:
			sendTransportStats?.ccfbMessagesReceived ??
			sendTransportStats?.ccbfMessagesReceived ??
			0,
		packetsWithEct1: video?.packetsReceivedWithEct1 ?? 0,
		dataChannelStates: [dataProducer.readyState, dataConsumer.readyState],
		messages,
	};
};
