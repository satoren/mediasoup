// Tests of the whole path of the media with a real browser, whose ICE, DTLS, SRTP
// and SCTP implementations are not the ones of the worker.
//
// NOTE: The worker is the one that the Node library uses by default, unless the
// MEDIASOUP_WORKER_BIN environment variable is given.
/* global window */
import * as assert from 'node:assert/strict';
import * as dgram from 'node:dgram';
import * as path from 'node:path';
import { once } from 'node:events';
import { createRequire } from 'node:module';
import { isDeepStrictEqual } from 'node:util';
import { after, before, describe, test } from 'node:test';
import * as esbuild from 'esbuild';
import { chromium } from 'playwright';

const mediasoup = createRequire(import.meta.url)('../node/lib/index.js');

const IP = '127.0.0.1';
const TIMEOUT_MS = 30000;
const MEDIA_CODECS = [
	{ kind: 'audio', mimeType: 'audio/opus', clockRate: 48000, channels: 2 },
	{ kind: 'video', mimeType: 'video/VP8', clockRate: 90000 },
	{
		kind: 'video',
		mimeType: 'video/VP9',
		clockRate: 90000,
		parameters: { 'profile-id': 0 },
	},
	{ kind: 'video', mimeType: 'video/AV1', clockRate: 90000 },
	{
		kind: 'video',
		mimeType: 'video/H264',
		clockRate: 90000,
		parameters: {
			'packetization-mode': 1,
			'profile-level-id': '42e01f',
			'level-asymmetry-allowed': 1,
		},
	},
];
const SIMULCAST = [
	{ rid: 'r0', scaleResolutionDownBy: 2, maxBitrate: 200000 },
	{ rid: 'r1', scaleResolutionDownBy: 1, maxBitrate: 800000 },
].map(encoding => ({ ...encoding, scalabilityMode: 'L1T3' }));
const svc = scalabilityMode => [{ scalabilityMode, maxBitrate: 2000000 }];

let browser;
// It offers congestion control feedback (RFC 8888) instead of Transport-CC.
let browserWithCcfb;
/** By name of the file. */
const clientCodes = {};

/**
 * Forwards UDP datagrams to the given port dropping some of them in both
 * directions.
 */
async function createLossyRelay(port, loss) {
	const front = dgram.createSocket('udp4');
	const backs = new Map();

	front.on('message', (data, { address, port: clientPort }) => {
		let back = backs.get(clientPort);

		if (!back) {
			back = dgram.createSocket('udp4');
			back.on('message', reply => {
				if (Math.random() >= loss) {
					front.send(reply, clientPort, address);
				}
			});
			backs.set(clientPort, back);
		}

		if (Math.random() >= loss) {
			back.send(data, port, IP);
		}
	});
	front.bind(0, IP);

	await once(front, 'listening');

	return {
		port: front.address().port,
		close: () => {
			front.close();

			for (const back of backs.values()) {
				back.close();
			}
		},
	};
}

/**
 * Starts a call and returns what is needed to check it. Everything is closed once
 * the test ends.
 */
async function startCall(
	t,
	{
		mimeType,
		encodings,
		protocol = 'udp',
		loss,
		client = 'client.mjs',
		withCcfb = false,
		workerDtlsRole = 'auto',
	}
) {
	const worker = await mediasoup.createWorker({ logLevel: 'warn' });
	const transports = new Map();
	const producers = {};
	const consumers = {};
	const relays = [];
	let diedError;

	worker.on('died', error => {
		diedError = error;
	});

	const context = await (withCcfb ? browserWithCcfb : browser).newContext();

	t.after(async () => {
		await context.close();
		worker.close();
		relays.forEach(relay => relay.close());

		assert.equal(diedError, undefined, 'worker died');
	});

	const router = await worker.createRouter({ mediaCodecs: MEDIA_CODECS });
	// In TCP, use a WebRtcServer in order to cover it as well.
	const webRtcServer =
		protocol === 'tcp'
			? await worker.createWebRtcServer({ listenInfos: [{ protocol, ip: IP }] })
			: undefined;

	const handlers = {
		getCapabilities: () => router.rtpCapabilities,
		createTransport: async ({ direction }) => {
			const transport = await router.createWebRtcTransport({
				...(webRtcServer
					? { webRtcServer, enableUdp: false, enableTcp: true }
					: { listenInfos: [{ protocol, ip: IP }] }),
				enableSctp: true,
				initialAvailableOutgoingBitrate: 1500000,
				enableL4s: withCcfb,
			});
			const iceCandidates = transport.iceCandidates.map(candidate => ({
				...candidate,
			}));

			transports.set(transport.id, transport);

			if (loss) {
				const relay = await createLossyRelay(iceCandidates[0].port, loss);

				relays.push(relay);
				iceCandidates[0].port = relay.port;
			}

			return {
				id: transport.id,
				iceParameters: transport.iceParameters,
				iceCandidates,
				dtlsParameters: {
					...transport.dtlsParameters,
					// NOTE: The browser is always the client when receiving, since it
					// chooses it when answering the offers of mediasoup-client.
					role: direction === 'send' ? workerDtlsRole : 'auto',
				},
				sctpParameters: transport.sctpParameters,
			};
		},
		connect: async ({ transportId, dtlsParameters }) => {
			await transports.get(transportId).connect({ dtlsParameters });
		},
		restartIce: ({ transportId }) => transports.get(transportId).restartIce(),
		produce: async ({ transportId, kind, rtpParameters }) => {
			producers[kind] = await transports
				.get(transportId)
				.produce({ kind, rtpParameters });

			return { id: producers[kind].id };
		},
		consume: async ({ transportId, producerId, rtpCapabilities, mid }) => {
			const consumer = await transports
				.get(transportId)
				.consume({ producerId, rtpCapabilities, mid, paused: true });

			consumers[consumer.kind] = consumer;

			return {
				id: consumer.id,
				producerId,
				kind: consumer.kind,
				rtpParameters: consumer.rtpParameters,
			};
		},
		resumeConsumer: async ({ kind }) => {
			await consumers[kind].resume();
		},
		produceData: async ({ transportId, sctpStreamParameters }) => {
			producers.data = await transports
				.get(transportId)
				.produceData({ sctpStreamParameters });

			return { id: producers.data.id };
		},
		consumeData: async ({ transportId, dataProducerId }) => {
			consumers.data = await transports
				.get(transportId)
				.consumeData({ dataProducerId });

			const { id, sctpStreamParameters } = consumers.data;

			return { id, dataProducerId, sctpStreamParameters };
		},
	};

	const page = await context.newPage();

	page.on('pageerror', error => t.diagnostic(`page error: ${error.message}`));
	await page.exposeFunction('rpc', async (method, data) => {
		try {
			return { result: await handlers[method](data) };
		} catch (error) {
			return { error: error.message };
		}
	});
	await page.goto('about:blank');
	await page.addScriptTag({ content: clientCodes[client] });
	await page.evaluate(options => window.start(options), {
		mimeType,
		encodings,
		withCcfb,
	});

	const getState = () => page.evaluate(() => window.getState());

	return { page, transports, producers, consumers, getState };
}

/**
 * Waits for the condition to be met by the state of the page.
 */
async function waitFor(getState, what, condition) {
	const deadline = Date.now() + TIMEOUT_MS;
	let state;

	do {
		state = await getState();

		if (condition(state)) {
			return state;
		}

		await sleep(200);
	} while (Date.now() < deadline);

	const { messages, ...rest } = state;

	assert.fail(
		`timeout waiting for ${what}: ${JSON.stringify({ ...rest, messages: messages.length })}`
	);
}

function sleep(ms) {
	return new Promise(resolve => setTimeout(resolve, ms));
}

/**
 * Checks that audio and video are being received from now on.
 */
async function checkMediaFlows(getState) {
	const { framesDecoded, audioPackets, audioEnergy } = await getState();

	await waitFor(
		getState,
		'media to flow',
		state =>
			state.framesDecoded >= framesDecoded + 30 &&
			state.audioPackets >= audioPackets + 50 &&
			state.audioEnergy > audioEnergy
	);
}

/**
 * Checks that video stops being received while audio goes on.
 */
async function checkVideoStops(getState) {
	let previous = await getState();

	await waitFor(getState, 'video to stop', state => {
		// The state is taken every 200 ms, so consider a whole second.
		if (state.framesDecoded !== previous.framesDecoded) {
			previous = state;
		}

		return state.audioPackets >= previous.audioPackets + 50;
	});
}

async function checkMessages({ page, getState }) {
	const count = 100;
	const binarySize = 200000;

	await page.evaluate(
		([a, b]) => window.sendMessages(a, b),
		[count, binarySize]
	);

	const { messages } = await waitFor(
		getState,
		'messages',
		state => state.messages.length === count + 1
	);

	assert.deepEqual(messages, [
		...Array.from({ length: count }, (_, i) => `message ${i}`),
		binarySize,
	]);
}

/**
 * Checks that the application is told that the browser closed a data channel.
 */
async function checkRemoteClosure({ page }, dataEntity, functionName) {
	const remoteClosed = once(dataEntity, 'remoteclose', {
		signal: AbortSignal.timeout(TIMEOUT_MS),
	});

	await page.evaluate(name => window[name](), functionName);
	await remoteClosed;

	assert.ok(dataEntity.closed);
}

/**
 * Otherwise the worker did not close its side of them.
 */
async function checkDataChannelsAreClosed(getState) {
	await waitFor(
		getState,
		'data channels to be closed',
		({ dataChannelStates }) =>
			dataChannelStates.every(state => state === 'closed')
	);
}

/**
 * Checks that lost packets are retransmitted in both directions.
 */
async function checkRetransmissions({ producers, consumers, getState }) {
	const sum = (stats, key) =>
		stats.reduce((total, entry) => total + (entry[key] ?? 0), 0);

	await waitFor(
		async () => ({
			...(await getState()),
			received: sum(
				await producers.video.getStats(),
				'retransmittedPacketsReceived'
			),
			sent: sum(await consumers.video.getStats(), 'retransmittedPacketsSent'),
		}),
		'retransmissions',
		({ received, sent }) => received > 0 && sent > 0
	);
}

describe('mediasoup with Chromium', { timeout: 10 * 60000 }, () => {
	before(async () => {
		for (const client of ['client.mjs', 'raw-client.mjs']) {
			const { outputFiles } = await esbuild.build({
				entryPoints: [path.join(import.meta.dirname, client)],
				bundle: true,
				format: 'iife',
				write: false,
			});

			clientCodes[client] = outputFiles[0].text;
		}

		const args = ['--autoplay-policy=no-user-gesture-required'];

		browser = await chromium.launch({ args });
		browserWithCcfb = await chromium.launch({
			args: [
				...args,
				'--force-fieldtrials=WebRTC-RFC8888CongestionControlFeedback/Enabled,offer:true/',
			],
		});
	});

	after(async () => {
		await browser?.close();
		await browserWithCcfb?.close();
	});

	for (const protocol of ['udp', 'tcp']) {
		test(`a call over ${protocol} works, including pauses and ICE restart`, async t => {
			const call = await startCall(t, {
				mimeType: 'video/VP8',
				encodings: SIMULCAST,
				protocol,
			});
			const { page, transports, producers, consumers, getState } = call;

			await checkMediaFlows(getState);
			await checkMessages(call);

			await consumers.video.pause();
			await checkVideoStops(getState);
			await consumers.video.resume();
			await checkMediaFlows(getState);

			await producers.video.pause();
			await checkVideoStops(getState);
			await producers.video.resume();
			await checkMediaFlows(getState);

			await page.evaluate(() => window.restartIce());
			await checkMediaFlows(getState);

			const { connectionStates } = await getState();

			assert.deepEqual(connectionStates, ['connected', 'connected']);

			for (const transport of transports.values()) {
				assert.equal(transport.dtlsState, 'connected');
				assert.equal(transport.iceSelectedTuple.protocol, protocol);
			}

			await checkRemoteClosure(call, consumers.data, 'closeDataConsumer');
			await checkRemoteClosure(call, producers.data, 'closeDataProducer');
			await checkDataChannelsAreClosed(getState);
		});
	}

	for (const workerDtlsRole of ['server', 'client']) {
		test(`DTLS 1.3 works with the worker as ${workerDtlsRole}`, async t => {
			const call = await startCall(t, {
				mimeType: 'video/VP8',
				encodings: SIMULCAST,
				workerDtlsRole,
			});

			await checkMediaFlows(call.getState);
			await checkMessages(call);

			// The first one is that through which the browser sends.
			for (const [index, transport] of [
				...call.transports.values(),
			].entries()) {
				const [stats] = await transport.getStats();

				assert.equal(stats.dtlsRole, index === 0 ? workerDtlsRole : 'server');
				assert.equal(stats.tlsVersion, 'FEFC');
				assert.equal(stats.dtlsCipher, 'TLS_AES_128_GCM_SHA256');
				assert.equal(stats.tlsGroup, 'X25519MLKEM768');
			}
		});
	}

	for (const [mimeType, encodings] of [
		['video/H264', SIMULCAST],
		['video/VP9', svc('L2T3_KEY')],
		['video/AV1', svc('L2T3')],
	]) {
		test(`spatial layers of ${mimeType} can be switched`, async t => {
			const { consumers, getState } = await startCall(t, {
				mimeType,
				encodings,
			});
			// NOTE: Do not check the size of the video, since the browser reduces it if
			// it lacks CPU or bitrate.
			const waitForLayer = spatialLayer =>
				waitFor(
					async () => ({
						...(await getState()),
						layers: consumers.video.currentLayers,
					}),
					`spatial layer ${spatialLayer}`,
					({ layers }) => layers?.spatialLayer === spatialLayer
				);

			await waitForLayer(1);
			await checkMediaFlows(getState);
			await consumers.video.setPreferredLayers({ spatialLayer: 0 });
			await waitForLayer(0);
			await checkMediaFlows(getState);
			await consumers.video.setPreferredLayers({ spatialLayer: 1 });
			await waitForLayer(1);
			await checkMediaFlows(getState);
		});
	}

	test('the browser can stop sending the layers that nobody wants', async t => {
		const { page, producers, consumers, getState } = await startCall(t, {
			mimeType: 'video/VP8',
			encodings: SIMULCAST,
		});
		const waitForActiveLayers = (...expected) =>
			waitFor(
				() => producers.video.score.map(({ score }) => score > 0),
				`active layers [${expected}]`,
				active => isDeepStrictEqual(active, expected)
			);
		const setMaxSpatialLayer = layers =>
			page.evaluate(
				spatialLayer => window.setMaxSpatialLayer(spatialLayer),
				layers?.spatialLayer ?? -1
			);
		let changes = setMaxSpatialLayer(producers.video.wantedLayers);

		producers.video.on('wantedlayerschange', layers => {
			// NOTE: One by one, since mediasoup-client ignores the layer that it had
			// while it is being changed.
			changes = changes.then(() => setMaxSpatialLayer(layers));
		});

		await waitForActiveLayers(true, true);
		await consumers.video.setPreferredLayers({ spatialLayer: 0 });
		await waitForActiveLayers(true, false);
		await checkMediaFlows(getState);

		await consumers.video.setPreferredLayers({ spatialLayer: 1 });
		await waitForActiveLayers(true, true);
		await waitFor(
			() => consumers.video.currentLayers,
			'spatial layer 1',
			layers => layers?.spatialLayer === 1
		);
		await checkMediaFlows(getState);

		await consumers.video.pause();
		await waitForActiveLayers(false, false);
		await consumers.video.resume();
		await waitForActiveLayers(true, true);
		await checkMediaFlows(getState);
		await changes;
	});

	test('congestion control feedback and L4S work in both directions', async t => {
		const { transports, producers, consumers, getState } = await startCall(t, {
			mimeType: 'video/VP8',
			encodings: SIMULCAST,
			withCcfb: true,
		});
		const getFeedback = ({ rtpParameters }) =>
			rtpParameters.codecs[0].rtcpFeedback.map(({ type }) => type);

		for (const kind of ['audio', 'video']) {
			assert.ok(getFeedback(producers[kind]).includes('ack'));
			assert.ok(getFeedback(consumers[kind]).includes('ack'));
			assert.ok(!getFeedback(consumers[kind]).includes('transport-cc'));
		}

		await checkMediaFlows(getState);

		// NOTE: The first one is the one that receives from the browser.
		const [recvTransport, sendTransport] = transports.values();
		const getTransportStats = async transport =>
			(await transport.getStats()).find(({ type }) => type === 'transport');

		await waitFor(
			async () => ({
				...(await getState()),
				recv: await getTransportStats(recvTransport),
				send: await getTransportStats(sendTransport),
			}),
			'feedback',
			({ recv, send, ccfbReceived, packetsWithEct1 }) =>
				recv.ccfbMessagesSent > 20 &&
				recv.ccfbMessagesReceived === 0 &&
				send.ccfbMessagesReceived > 20 &&
				send.ccfbMessagesSent === 0 &&
				// It is probed with the feedback.
				send.availableOutgoingBitrate > 1500000 &&
				ccfbReceived > 20 &&
				packetsWithEct1 > 100
		);
		await checkMediaFlows(getState);
	});

	test('lost packets are retransmitted in both directions', async t => {
		const call = await startCall(t, {
			mimeType: 'video/VP8',
			encodings: SIMULCAST,
			loss: 0.05,
		});

		await checkMediaFlows(call.getState);
		await checkMessages(call);
		await checkRetransmissions(call);
		await checkMediaFlows(call.getState);
	});

	for (const [mimeType, encodings] of [
		['video/VP8', SIMULCAST],
		['video/H264', SIMULCAST],
		['video/VP9', svc('L2T3_KEY')],
	]) {
		test(`a call with ${mimeType} works without mediasoup-client`, async t => {
			const call = await startCall(t, {
				client: 'raw-client.mjs',
				mimeType,
				encodings,
				loss: 0.02,
			});
			const { transports, producers, consumers, getState } = call;
			const [transport] = transports.values();

			await checkMediaFlows(getState);
			await checkMessages(call);
			await checkRetransmissions(call);

			// The browser does not number header extensions as the Router does, but
			// they are needed to estimate the bitrate.
			assert.ok(
				consumers.video.rtpParameters.headerExtensions.some(({ uri }) =>
					uri.endsWith('transport-wide-cc-extensions-01')
				)
			);

			// If the browser did not understand them, everything would look lost and
			// this would go down to the minimum.
			const [{ availableOutgoingBitrate }] = await transport.getStats();

			assert.ok(
				availableOutgoingBitrate > 300000,
				`availableOutgoingBitrate: ${availableOutgoingBitrate}`
			);
			await checkMediaFlows(getState);

			// It closes the DataConsumer as well.
			await checkRemoteClosure(call, producers.data, 'closeDataProducer');
			await checkDataChannelsAreClosed(getState);
		});
	}
});
