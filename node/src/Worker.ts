import * as process from 'node:process';
import type { Buffer } from 'node:buffer';
import { version } from './';
import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import { Channel } from './Channel';
import type { ChannelNotification } from './channelTypes';
import { loadNativeAddon } from './nativeWorker';
import type { NativeWorkerExit, NativeWorkerSettings } from './nativeWorker';
import type {
	WorkerSettings,
	WorkerUpdateableSettings,
	WorkerResourceUsage,
	WorkerDump,
	WorkerEvents,
	WorkerObserver,
	WorkerObserverEvents,
	Worker,
} from './WorkerTypes';
import type { RouterOptions, Router } from './RouterTypes';
import { RouterImpl } from './Router';
import type { WebRtcServerOptions, WebRtcServer } from './WebRtcServerTypes';
import { WebRtcServerImpl } from './WebRtcServer';
import type { RouterRtpCodecCapability } from './rtpTypes';
import { WorkerClosedError } from './errors';
import type { AppData } from './types';
import * as utils from './utils';
import * as ortc from './ortc';
import * as protocolConversions from './protocolConversions';

const logger = new Logger('Worker');

export class WorkerImpl<WorkerAppData extends AppData = AppData>
	extends EnhancedEventEmitter<WorkerEvents>
	implements Worker
{
	// Unique identifier.
	readonly #id: string = utils.generateUUIDv4();

	// PID of this process, in which the worker thread runs.
	readonly #pid: number = process.pid;

	// Channel instance.
	readonly #channel: Channel;

	// Closed flag.
	#closed = false;

	// Whether the worker thread is running.
	#running = false;

	// Died flag.
	#died = false;

	// Worker thread terminated flag.
	#subprocessClosed = false;

	// Custom app data.
	#appData: WorkerAppData;

	// Routers set.
	readonly #routers: Set<Router> = new Set();

	// WebRtcServers set.
	readonly #webRtcServers: Set<WebRtcServer> = new Set();

	// Observer instance.
	readonly #observer: WorkerObserver =
		new EnhancedEventEmitter<WorkerObserverEvents>();

	constructor({
		logLevel,
		logTags,
		rtcMinPort,
		rtcMaxPort,
		dtlsCertificateFile,
		dtlsPrivateKeyFile,
		numThreads,
		workerBin,
		appData,
	}: WorkerSettings<WorkerAppData>) {
		super();

		logger.debug('constructor()');

		const settings: NativeWorkerSettings = {};

		if (typeof logLevel === 'string' && logLevel) {
			settings.logLevel = logLevel;
		}

		if (Array.isArray(logTags)) {
			settings.logTags = logTags.filter(logTag => typeof logTag === 'string');
		}

		if (typeof rtcMinPort === 'number' && !Number.isNaN(rtcMinPort)) {
			settings.rtcMinPort = rtcMinPort;
		}

		if (typeof rtcMaxPort === 'number' && !Number.isNaN(rtcMaxPort)) {
			settings.rtcMaxPort = rtcMaxPort;
		}

		if (typeof dtlsCertificateFile === 'string' && dtlsCertificateFile) {
			settings.dtlsCertificateFile = dtlsCertificateFile;
		}

		if (typeof dtlsPrivateKeyFile === 'string' && dtlsPrivateKeyFile) {
			settings.dtlsPrivateKeyFile = dtlsPrivateKeyFile;
		}

		if (typeof numThreads === 'number') {
			settings.numThreads = numThreads;
		}

		logger.debug(
			`starting worker thread [id:${this.#id}]: ${JSON.stringify(settings)}`
		);

		// This may throw.
		const { NativeWorker } = loadNativeAddon(workerBin);
		const nativeWorker = new NativeWorker(settings, version, this.onOutput);

		this.#channel = new Channel({ nativeWorker, workerId: this.#id });

		this.#appData = appData ?? ({} as WorkerAppData);

		// Listen for 'running' notification.
		this.#channel.once(
			String(this.#pid),
			(notification: ChannelNotification) => {
				if (!this.#running && notification.event === 'worker.running') {
					this.#running = true;

					logger.debug(`worker thread running [id:${this.#id}]`);

					this.emit('@success');
				}
			}
		);

		this.handleListenerError();
	}

	get id(): string {
		return this.#id;
	}

	get pid(): number {
		return this.#pid;
	}

	get closed(): boolean {
		return this.#closed;
	}

	get died(): boolean {
		return this.#died;
	}

	get subprocessClosed(): boolean {
		return this.#subprocessClosed;
	}

	get appData(): WorkerAppData {
		return this.#appData;
	}

	set appData(appData: WorkerAppData) {
		this.#appData = appData;
	}

	get observer(): WorkerObserver {
		return this.#observer;
	}

	/**
	 * Just for testing purposes.
	 */
	get channelForTesting(): Channel {
		return this.#channel;
	}

	/**
	 * Just for testing purposes.
	 */
	get routersForTesting(): Set<Router> {
		return this.#routers;
	}

	/**
	 * Just for testing purposes.
	 */
	get webRtcServersForTesting(): Set<WebRtcServer> {
		return this.#webRtcServers;
	}

	close(): void {
		if (this.#closed) {
			return;
		}

		logger.debug('close()');

		this.#closed = true;

		// Close every Router.
		for (const router of this.#routers) {
			router.workerClosed();
		}
		this.#routers.clear();

		// Close every WebRtcServer.
		for (const webRtcServer of this.#webRtcServers) {
			webRtcServer.workerClosed();
		}
		this.#webRtcServers.clear();

		// Tell the worker thread to terminate.
		this.#channel.notify('worker.close', '');

		// Close the Channel instance now.
		this.#channel.close();

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	async dump(): Promise<WorkerDump> {
		logger.debug('dump()');

		// Send the request and wait for the response.
		return this.#channel.request('worker.dump', '');
	}

	async getResourceUsage(): Promise<WorkerResourceUsage> {
		logger.debug('getResourceUsage()');

		return this.#channel.request('worker.getResourceUsage', '');
	}

	async updateSettings({
		logLevel,
		logTags,
	}: WorkerUpdateableSettings<WorkerAppData> = {}): Promise<void> {
		logger.debug('updateSettings()');

		// The worker keeps the current value of those that are not given.
		await this.#channel.request('worker.updateSettings', '', {
			logLevel,
			logTags,
		});
	}

	async createRouter<RouterAppData extends AppData = AppData>({
		mediaCodecs,
		appData,
	}: RouterOptions<RouterAppData> = {}): Promise<Router<RouterAppData>> {
		logger.debug('createRouter()');

		if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		// Clone given media codecs to not modify input data.
		const clonedMediaCodecs = structuredClone<
			RouterRtpCodecCapability[] | undefined
		>(mediaCodecs);

		// This may throw.
		const rtpCapabilities =
			ortc.generateRouterRtpCapabilities(clonedMediaCodecs);

		const routerId = utils.generateUUIDv4();

		await this.#channel.request('worker.createRouter', '', { routerId });

		this.assertNotClosed();

		const data = { rtpCapabilities };
		const router: Router<RouterAppData> = new RouterImpl({
			internal: {
				routerId,
			},
			data,
			channel: this.#channel,
			appData,
		});

		this.#routers.add(router);
		router.on('@close', () => this.#routers.delete(router));

		// Emit observer event.
		this.#observer.safeEmit('newrouter', router);

		return router;
	}

	async createWebRtcServer<WebRtcServerAppData extends AppData = AppData>({
		listenInfos,
		appData,
	}: WebRtcServerOptions<WebRtcServerAppData>): Promise<
		WebRtcServer<WebRtcServerAppData>
	> {
		logger.debug('createWebRtcServer()');

		if (appData && typeof appData !== 'object') {
			throw new TypeError('if given, appData must be an object');
		}

		const webRtcServerId = utils.generateUUIDv4();

		await this.#channel.request('worker.createWebRtcServer', '', {
			webRtcServerId,
			listenInfos: listenInfos.map(protocolConversions.listenInfoToJson),
		});

		this.assertNotClosed();

		const webRtcServer: WebRtcServer<WebRtcServerAppData> =
			new WebRtcServerImpl({
				internal: { webRtcServerId },
				channel: this.#channel,
				appData,
			});

		this.#webRtcServers.add(webRtcServer);
		webRtcServer.on('@close', () => this.#webRtcServers.delete(webRtcServer));

		// Emit observer event.
		this.#observer.safeEmit('newwebrtcserver', webRtcServer);

		return webRtcServer;
	}

	/**
	 * To be called once the worker creates something, since this Worker may have
	 * been closed in the meanwhile.
	 */
	private assertNotClosed(): void {
		if (this.#closed) {
			throw new WorkerClosedError('Worker closed');
		}
	}

	// NOTE: Arrow method on purpose.
	private onOutput = (
		messages: string | null,
		payloads: Buffer | null,
		exit: NativeWorkerExit | null
	): void => {
		if (messages) {
			this.#channel.receive(messages, payloads);
		}

		if (exit !== null) {
			// NOTE: The Channel emits notifications later (see
			// Channel.processNotification()), so do the same here.
			setImmediate(() => this.onExit(exit));
		}
	};

	private onExit({ error, wrongSettings }: NativeWorkerExit): void {
		logger.debug(`worker thread terminated [id:${this.#id}, error:${error}]`);

		if (!this.#closed) {
			if (this.#running) {
				logger.error(
					`worker thread died unexpectedly [id:${this.#id}, error:${error}]`
				);

				this.workerDied(new Error(`[id:${this.#id}, error:${error}]`));
			} else if (wrongSettings) {
				logger.error(`worker thread failed [id:${this.#id}]: ${error}`);

				this.close();
				this.emit('@failure', new TypeError(error));
			} else {
				logger.error(
					`worker thread failed unexpectedly [id:${this.#id}, error:${error}]`
				);

				this.close();
				this.emit('@failure', new Error(`[id:${this.#id}, error:${error}]`));
			}
		}

		if (!this.#subprocessClosed) {
			this.#subprocessClosed = true;

			logger.debug(`emitting 'subprocessclose' event`);

			this.safeEmit('subprocessclose');
		}
	}

	private workerDied(error: Error): void {
		if (this.#closed) {
			return;
		}

		logger.debug(`workerDied() [error:${error.toString()}]`);

		this.#closed = true;
		this.#subprocessClosed = true;
		this.#died = true;

		// Close the Channel instance.
		this.#channel.close();

		// Close every Router.
		for (const router of this.#routers) {
			router.workerClosed();
		}
		this.#routers.clear();

		// Close every WebRtcServer.
		for (const webRtcServer of this.#webRtcServers) {
			webRtcServer.workerClosed();
		}
		this.#webRtcServers.clear();

		logger.debug(`workerDied() | emitting 'died' and 'subprocessclose' events`);

		this.safeEmit('died', error);
		this.safeEmit('subprocessclose');

		// Emit observer event.
		this.#observer.safeEmit('close');
	}

	private handleListenerError(): void {
		this.on('listenererror', (eventName, error) => {
			logger.error(
				`event listener threw an error [eventName:${eventName}]:`,
				error
			);
		});
	}
}
