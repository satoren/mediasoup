import * as os from 'node:os';
// NOTE: Default import since the namespace doesn't have `listenerCount()`.
import process from 'node:process';
import * as path from 'node:path';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import * as mediasoup from '../';
import { enhancedOnce } from '../enhancedEvents';
import { WorkerClosedError } from '../errors';
import type { WorkerEvents } from '../types';
import type { WorkerImpl } from '../Worker';

const execFileAsync = promisify(execFile);

test('mediasoup.workerBin matches mediasoup-worker absolute path', () => {
	const workerBin = process.env['MEDIASOUP_WORKER_BIN']
		? process.env['MEDIASOUP_WORKER_BIN']
		: process.env['MEDIASOUP_BUILDTYPE'] === 'Debug'
			? path.join(
					__dirname,
					'..',
					'..',
					'..',
					'worker',
					'out',
					'Debug',
					'mediasoup-worker.node'
				)
			: path.join(
					__dirname,
					'..',
					'..',
					'..',
					'worker',
					'out',
					'Release',
					'mediasoup-worker.node'
				);

	expect(mediasoup.workerBin).toBe(workerBin);
});

test('logs tell the id of the Worker', async () => {
	const onDebug = jest.fn();

	mediasoup.setLogEventListeners({ ondebug: onDebug });

	try {
		const workers = await Promise.all(
			[1, 2].map(() =>
				mediasoup.createWorker({ logLevel: 'debug', logTags: ['info'] })
			)
		);
		const [worker1, worker2] = workers;

		expect(worker1!.id).not.toBe(worker2!.id);

		for (const worker of workers) {
			// This is logged by the worker thread.
			expect(onDebug).toHaveBeenCalledWith(
				'mediasoup:Channel',
				expect.stringMatching(`^\\[id:${worker.id}\\] .*<configuration>`)
			);

			worker.close();

			await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');
		}
	} finally {
		mediasoup.setLogEventListeners();
	}
}, 2000);

test('mediasoup.createWorker() succeeds', async () => {
	const onObserverNewWorker = jest.fn();

	mediasoup.observer.once('newworker', onObserverNewWorker);

	const worker1 = await mediasoup.createWorker();

	expect(onObserverNewWorker).toHaveBeenCalledTimes(1);
	expect(onObserverNewWorker).toHaveBeenCalledWith(worker1);
	expect(worker1.constructor.name).toBe('WorkerImpl');
	expect(typeof worker1.id).toBe('string');
	expect(typeof worker1.pid).toBe('number');
	expect(worker1.closed).toBe(false);
	expect(worker1.subprocessClosed).toBe(false);
	expect(worker1.died).toBe(false);

	worker1.close();

	await enhancedOnce<WorkerEvents>(worker1, 'subprocessclose');

	expect(worker1.closed).toBe(true);
	expect(worker1.subprocessClosed).toBe(true);
	expect(worker1.died).toBe(false);

	const worker2 = await mediasoup.createWorker<{ foo: number; bar?: string }>({
		logLevel: 'debug',
		logTags: ['info'],
		rtcMinPort: 1,
		rtcMaxPort: 9999,
		dtlsCertificateFile: path.join(__dirname, 'data', 'dtls-cert.pem'),
		dtlsPrivateKeyFile: path.join(__dirname, 'data', 'dtls-key.pem'),
		appData: { foo: 456 },
	});

	expect(worker2.constructor.name).toBe('WorkerImpl');
	expect(typeof worker2.pid).toBe('number');
	expect(worker2.closed).toBe(false);
	expect(worker2.subprocessClosed).toBe(false);
	expect(worker2.died).toBe(false);
	expect(worker2.appData).toEqual({ foo: 456 });

	worker2.close();

	await enhancedOnce<WorkerEvents>(worker2, 'subprocessclose');

	expect(worker2.closed).toBe(true);
	expect(worker2.subprocessClosed).toBe(true);
	expect(worker2.died).toBe(false);
}, 2000);

test('mediasoup.createWorker() with numThreads succeeds', async () => {
	const worker = await mediasoup.createWorker({ numThreads: 3 });
	const webRtcServer = await worker.createWebRtcServer({
		listenInfos: [{ protocol: 'udp', ip: '127.0.0.1' }],
	});

	// Each thread has its own port.
	const { udpSockets } = await webRtcServer.dump();
	const ports = udpSockets.map(({ port }) => port);

	expect(new Set(ports).size).toBe(3);

	for (let i = 0; i < 3; ++i) {
		const router = await worker.createRouter();
		const transport = await router.createWebRtcTransport({ webRtcServer });

		expect(ports).toContain(transport.iceCandidates[0]!.port);
	}

	const { routerIds, webRtcServerIds } = await worker.dump();

	expect(routerIds.length).toBe(3);
	expect(webRtcServerIds).toEqual([webRtcServer.id]);

	// Enough Transports to need several threads.
	const router = await worker.createRouter();
	const transports = await Promise.all(
		Array.from({ length: 60 }, () => router.createDirectTransport())
	);
	const dataProducer = await transports[0]!.produceData();
	const dataConsumers = await Promise.all(
		transports.map(transport =>
			transport.consumeData({ dataProducerId: dataProducer.id })
		)
	);
	const messages = Promise.all(
		dataConsumers.map(
			dataConsumer =>
				new Promise<string>(resolve => {
					dataConsumer.on('message', message => resolve(message.toString()));
				})
		)
	);

	dataProducer.send('hello');

	expect(new Set(await messages)).toEqual(new Set(['hello']));

	const dump = await router.dump();

	// Nothing else than what was created.
	expect(dump.transportIds.length).toBe(60);
	expect(dump.mapDataProducerIdDataConsumerIds.length).toBe(1);
	expect(dump.mapDataProducerIdDataConsumerIds[0]!.values.length).toBe(60);

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');

	expect(worker.died).toBe(false);
}, 2000);

test('mediasoup.createWorker() with wrong settings rejects with TypeError', async () => {
	// @ts-expect-error --- Testing purposes.
	await expect(mediasoup.createWorker({ logLevel: 'chicken' })).rejects.toThrow(
		TypeError
	);

	await expect(
		mediasoup.createWorker({ rtcMinPort: 1000, rtcMaxPort: 999 })
	).rejects.toThrow(TypeError);

	// Port is from 0 to 65535.
	await expect(
		mediasoup.createWorker({ rtcMinPort: 1000, rtcMaxPort: 65536 })
	).rejects.toThrow(TypeError);

	await expect(
		mediasoup.createWorker({ dtlsCertificateFile: '/notfound/cert.pem' })
	).rejects.toThrow(TypeError);

	await expect(
		mediasoup.createWorker({ dtlsPrivateKeyFile: '/notfound/priv.pem' })
	).rejects.toThrow(TypeError);

	await expect(mediasoup.createWorker({ numThreads: 0 })).rejects.toThrow(
		/numThreads/
	);

	await expect(mediasoup.createWorker({ numThreads: 1.5 })).rejects.toThrow(
		/numThreads/
	);

	// The error tells what is wrong.
	await expect(
		mediasoup.createWorker({
			dtlsCertificateFile: '/notfound/cert.pem',
			dtlsPrivateKeyFile: 'node/src/test/data/dtls-key.pem',
		})
	).rejects.toThrow(/dtlsCertificateFile/);

	await expect(
		mediasoup.createWorker({
			dtlsCertificateFile: 'node/src/test/data/dtls-cert.pem',
			dtlsPrivateKeyFile: '/notfound/priv.pem',
		})
	).rejects.toThrow(/dtlsPrivateKeyFile/);

	await expect(
		// @ts-expect-error --- Testing purposes.
		mediasoup.createWorker({ appData: 'NOT-AN-OBJECT' })
	).rejects.toBeInstanceOf(TypeError);
}, 2000);

test('mediasoup.createWorker() with wrong `workerBin` rejects with Error', async () => {
	await expect(
		mediasoup.createWorker({ workerBin: '/tmp/foo/mediasoup-worker.node' })
	).rejects.toBeInstanceOf(Error);
}, 2000);

test('mediasoup.createWorker() with `workerBin` relative to the current directory succeeds', async () => {
	const worker = await mediasoup.createWorker({
		workerBin: path.relative(process.cwd(), mediasoup.workerBin),
	});

	expect(worker.closed).toBe(false);

	worker.close();
}, 2000);

test('worker.updateSettings() succeeds', async () => {
	const worker = await mediasoup.createWorker();

	await expect(
		worker.updateSettings({ logLevel: 'debug', logTags: ['ice'] })
	).resolves.toBeUndefined();

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');
}, 2000);

test('worker.updateSettings() with wrong settings rejects with TypeError', async () => {
	const worker = await mediasoup.createWorker();

	// @ts-expect-error --- Testing purposes.
	await expect(worker.updateSettings({ logLevel: 'chicken' })).rejects.toThrow(
		TypeError
	);

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');
}, 2000);

test('worker.updateSettings() rejects with WorkerClosedError if closed', async () => {
	const worker = await mediasoup.createWorker();

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');

	await expect(worker.updateSettings({ logLevel: 'error' })).rejects.toThrow(
		WorkerClosedError
	);
}, 2000);

test('worker.dump() succeeds', async () => {
	const worker = await mediasoup.createWorker({
		// Just for testing purposes. This does nothing since by default
		// `mediasoup.workerBin` is used.
		workerBin: mediasoup.workerBin,
	});

	await expect(worker.dump()).resolves.toMatchObject({
		pid: worker.pid,
		routerIds: [],
		webRtcServerIds: [],
		channelMessageHandlers: {
			channelRequestHandlers: [],
			channelNotificationHandlers: [],
		},
	});

	worker.close();
}, 2000);

test('worker.dump() rejects with WorkerClosedError if closed', async () => {
	const worker = await mediasoup.createWorker();

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');

	await expect(worker.dump()).rejects.toThrow(WorkerClosedError);
}, 2000);

test('worker.getResourceUsage() succeeds', async () => {
	const worker = await mediasoup.createWorker();

	await expect(worker.getResourceUsage()).resolves.toMatchObject({});

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');
}, 2000);

test('worker.close() succeeds', async () => {
	const worker = await mediasoup.createWorker({ logLevel: 'warn' });
	const onObserverClose = jest.fn();

	worker.observer.once('close', onObserverClose);
	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');

	expect(onObserverClose).toHaveBeenCalledTimes(1);
	expect(worker.closed).toBe(true);
	expect(worker.subprocessClosed).toBe(true);
	expect(worker.died).toBe(false);
}, 2000);

test('worker.getResourceUsage() does not include the usage of other threads', async () => {
	// Other platforms do not provide it.
	if (!['linux', 'win32'].includes(os.platform())) {
		return;
	}

	const worker = await mediasoup.createWorker();
	const { ru_utime: before } = await worker.getResourceUsage();
	const end = Date.now() + 500;

	while (Date.now() < end) {
		// Keep the main thread busy.
	}

	const { ru_utime: after } = await worker.getResourceUsage();

	expect(after - before).toBeLessThan(250);

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');
}, 2000);

test('many concurrent requests get their responses, even if big', async () => {
	const worker = await mediasoup.createWorker();
	const routers = await Promise.all(
		Array.from({ length: 1000 }, () => worker.createRouter())
	);
	// More than 8 MiB in total.
	const dumps = await Promise.all(
		Array.from({ length: 300 }, () => worker.dump())
	);
	const routerIds = routers.map(router => router.id).sort();

	for (const dump of dumps) {
		expect(dump.routerIds.sort()).toEqual(routerIds);
	}

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');
}, 20000);

test('Worker emits "died" if the worker thread terminated unexpectedly', async () => {
	const worker1 = await mediasoup.createWorker({ logLevel: 'warn' });
	const worker2 = await mediasoup.createWorker({ logLevel: 'warn' });
	const router = await worker1.createRouter();
	const onObserverClose = jest.fn();
	const onDied = jest.fn(() => {
		expect(worker1.closed).toBe(true);
		// It must be emitted after 'died'.
		expect(onObserverClose).not.toHaveBeenCalled();
	});
	const onRouterWorkerClose = jest.fn();

	worker1.on('died', onDied);
	worker1.observer.once('close', onObserverClose);
	router.on('workerclose', onRouterWorkerClose);

	// Make the thread terminate without the Worker knowing it.
	const channel = (worker1 as WorkerImpl).channelForTesting;

	channel.notify('worker.close', '');

	const pendingRequest = worker1.dump();

	await Promise.all([
		enhancedOnce<WorkerEvents>(worker1, 'subprocessclose'),
		expect(pendingRequest).rejects.toThrow(WorkerClosedError),
	]);

	expect(onDied).toHaveBeenCalledTimes(1);
	expect(onObserverClose).toHaveBeenCalledTimes(1);
	expect(onRouterWorkerClose).toHaveBeenCalledTimes(1);
	expect(worker1.closed).toBe(true);
	expect(worker1.subprocessClosed).toBe(true);
	expect(worker1.died).toBe(true);

	// Others are not affected.
	await expect(worker2.dump()).resolves.toMatchObject({ pid: process.pid });

	worker2.close();

	await enhancedOnce<WorkerEvents>(worker2, 'subprocessclose');
}, 5000);

test('Workers do not handle the signals of the process', async () => {
	const getListenerCounts = (): number[] => [
		process.listenerCount('SIGINT'),
		process.listenerCount('SIGTERM'),
	];
	const listenerCounts = getListenerCounts();
	const worker = await mediasoup.createWorker();
	const listenerCountsWithWorker = getListenerCounts();

	worker.close();

	await enhancedOnce<WorkerEvents>(worker, 'subprocessclose');

	// Otherwise Node would not terminate when receiving them.
	expect(listenerCountsWithWorker).toEqual(listenerCounts);
}, 2000);

test('process.exit() and worker_threads termination do not hang nor crash with running Workers', async () => {
	const script = (end: string): string => `
		const { NativeWorker } = require(${JSON.stringify(mediasoup.workerBin)});
		let running = 0;

		for (let i = 0; i < 4; ++i) {
			const worker = new NativeWorker([], 'test', data => {
				if (data && ++running === 4) { ${end} }
			});
		}
	`;
	const mainScript = `
		const { Worker } = require('node:worker_threads');
		const script = ${JSON.stringify(script("require('node:worker_threads').parentPort.postMessage('running');"))};
		const thread = new Worker(script, { eval: true });

		thread.on('message', async () => {
			await thread.terminate();
			console.log('terminated');
		});
	`;

	await expect(
		execFileAsync(process.execPath, ['-e', script('process.exit(7);')])
	).rejects.toMatchObject({ code: 7, signal: null, stderr: '' });

	await expect(
		execFileAsync(process.execPath, ['-e', mainScript])
	).resolves.toMatchObject({ stdout: 'terminated\n', stderr: '' });
}, 10000);
