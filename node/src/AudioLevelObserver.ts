import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import type { ChannelNotification } from './channelTypes';
import type {
	AudioLevelObserverVolume,
	AudioLevelObserverEvents,
	AudioLevelObserverObserver,
	AudioLevelObserverObserverEvents,
	AudioLevelObserver,
} from './AudioLevelObserverTypes';
import type { RtpObserver } from './RtpObserverTypes';
import { RtpObserverConstructorOptions, RtpObserverImpl } from './RtpObserver';
import type { AppData } from './types';

type AudioLevelObserverConstructorOptions<AudioLevelObserverAppData> =
	RtpObserverConstructorOptions<AudioLevelObserverAppData>;

const logger = new Logger('AudioLevelObserver');

export class AudioLevelObserverImpl<
	AudioLevelObserverAppData extends AppData = AppData,
>
	extends RtpObserverImpl<
		AudioLevelObserverAppData,
		AudioLevelObserverEvents,
		AudioLevelObserverObserver
	>
	implements RtpObserver, AudioLevelObserver
{
	constructor(
		options: AudioLevelObserverConstructorOptions<AudioLevelObserverAppData>
	) {
		const observer: AudioLevelObserverObserver =
			new EnhancedEventEmitter<AudioLevelObserverObserverEvents>();

		super(options, observer);

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get type(): 'audiolevel' {
		return 'audiolevel';
	}

	override get observer(): AudioLevelObserverObserver {
		return super.observer;
	}

	private handleWorkerNotifications(): void {
		this.channel.on(
			this.internal.rtpObserverId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'audioLevelObserver.volumes': {
						const volumes: AudioLevelObserverVolume[] = [];

						for (const { producerId, volume } of notification.data.volumes) {
							const producer = this.getProducerById(producerId);

							// Ignore entries with no Producer (it may have been closed in the
							// meanwhile).
							if (producer) {
								volumes.push({ producer, volume });
							}
						}

						if (volumes.length > 0) {
							this.safeEmit('volumes', volumes);

							// Emit observer event.
							this.observer.safeEmit('volumes', volumes);
						}

						break;
					}

					case 'audioLevelObserver.silence': {
						this.safeEmit('silence');

						// Emit observer event.
						this.observer.safeEmit('silence');

						break;
					}

					default: {
						logger.error(`ignoring unknown event "${notification.event}"`);
					}
				}
			}
		);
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
