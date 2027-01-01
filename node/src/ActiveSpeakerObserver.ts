import { Logger } from './Logger';
import { EnhancedEventEmitter } from './enhancedEvents';
import type { ChannelNotification } from './channelTypes';
import type {
	ActiveSpeakerObserverDominantSpeaker,
	ActiveSpeakerObserverEvents,
	ActiveSpeakerObserverObserver,
	ActiveSpeakerObserverObserverEvents,
	ActiveSpeakerObserver,
} from './ActiveSpeakerObserverTypes';
import type { RtpObserver } from './RtpObserverTypes';
import { RtpObserverConstructorOptions, RtpObserverImpl } from './RtpObserver';
import type { AppData } from './types';

type RtpObserverObserverConstructorOptions<ActiveSpeakerObserverAppData> =
	RtpObserverConstructorOptions<ActiveSpeakerObserverAppData>;

const logger = new Logger('ActiveSpeakerObserver');

export class ActiveSpeakerObserverImpl<
	ActiveSpeakerObserverAppData extends AppData = AppData,
>
	extends RtpObserverImpl<
		ActiveSpeakerObserverAppData,
		ActiveSpeakerObserverEvents,
		ActiveSpeakerObserverObserver
	>
	implements RtpObserver, ActiveSpeakerObserver
{
	constructor(
		options: RtpObserverObserverConstructorOptions<ActiveSpeakerObserverAppData>
	) {
		const observer: ActiveSpeakerObserverObserver =
			new EnhancedEventEmitter<ActiveSpeakerObserverObserverEvents>();

		super(options, observer);

		this.handleWorkerNotifications();
		this.handleListenerError();
	}

	get type(): 'activespeaker' {
		return 'activespeaker';
	}

	override get observer(): ActiveSpeakerObserverObserver {
		return super.observer;
	}

	private handleWorkerNotifications(): void {
		this.channel.on(
			this.internal.rtpObserverId,
			(notification: ChannelNotification) => {
				switch (notification.event) {
					case 'activeSpeakerObserver.dominantSpeaker': {
						const producer = this.getProducerById(notification.data.producerId);

						if (!producer) {
							break;
						}

						const dominantSpeaker: ActiveSpeakerObserverDominantSpeaker = {
							producer,
						};

						this.safeEmit('dominantspeaker', dominantSpeaker);
						this.observer.safeEmit('dominantspeaker', dominantSpeaker);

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
