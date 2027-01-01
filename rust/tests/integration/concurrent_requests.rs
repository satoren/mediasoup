//! What the library tells about an entity must match what the worker has, no matter how requests are
//! made. There is no counterpart in Node, which has a single thread and whose promises cannot be
//! cancelled and are resolved in the order of the responses.

use futures_lite::future;
use mediasoup::prelude::*;
use std::future::Future;
use std::mem;
use std::num::{NonZeroU32, NonZeroU8};
use std::pin::pin;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

const NUM_ROUNDS: usize = 1000;

struct Context {
    _worker: Worker,
    observer: AudioLevelObserver,
    active_speaker_observer: ActiveSpeakerObserver,
    producer: Producer,
    consumer: Consumer,
    data_producer: DataProducer,
    data_consumer: DataConsumer,
}

async fn create_context() -> Context {
    let worker = WorkerManager::new()
        .create_worker(WorkerSettings::default())
        .await
        .expect("Failed to create worker");
    let router = worker
        .create_router(RouterOptions::new(vec![RouterRtpCodecCapability::Audio {
            mime_type: MimeTypeAudio::Opus,
            preferred_payload_type: None,
            clock_rate: NonZeroU32::new(48000).unwrap(),
            channels: NonZeroU8::new(2).unwrap(),
            parameters: RtpCodecParametersParameters::default(),
            rtcp_feedback: vec![],
        }]))
        .await
        .expect("Failed to create router");
    let observer = router
        .create_audio_level_observer(AudioLevelObserverOptions::default())
        .await
        .expect("Failed to create observer");
    let active_speaker_observer = router
        .create_active_speaker_observer(ActiveSpeakerObserverOptions::default())
        .await
        .expect("Failed to create active speaker observer");
    let transport = router
        .create_direct_transport(DirectTransportOptions::default())
        .await
        .expect("Failed to create transport");
    let producer = transport
        .produce(ProducerOptions::new(
            MediaKind::Audio,
            RtpParameters {
                codecs: vec![RtpCodecParameters::Audio {
                    mime_type: MimeTypeAudio::Opus,
                    payload_type: 111,
                    clock_rate: NonZeroU32::new(48000).unwrap(),
                    channels: NonZeroU8::new(2).unwrap(),
                    parameters: RtpCodecParametersParameters::default(),
                    rtcp_feedback: vec![],
                }],
                encodings: vec![RtpEncodingParameters {
                    ssrc: Some(1),
                    ..RtpEncodingParameters::default()
                }],
                ..RtpParameters::default()
            },
        ))
        .await
        .expect("Failed to produce");
    let consumer = transport
        .consume(ConsumerOptions::new(
            producer.id(),
            router.rtp_capabilities().clone(),
        ))
        .await
        .expect("Failed to consume");
    let data_producer = transport
        .produce_data(DataProducerOptions::new_direct())
        .await
        .expect("Failed to produce data");
    let data_consumer = transport
        .consume_data(DataConsumerOptions::new_direct(data_producer.id(), None))
        .await
        .expect("Failed to consume data");

    Context {
        _worker: worker,
        observer,
        active_speaker_observer,
        producer,
        consumer,
        data_producer,
        data_consumer,
    }
}

impl Context {
    /// Checks everything that the requests change. RTP observers cannot be dumped.
    async fn check(&self) {
        let producer = self.producer.dump().await.expect("Failed to dump producer");
        let consumer = self.consumer.dump().await.expect("Failed to dump consumer");
        let data_producer = self
            .data_producer
            .dump()
            .await
            .expect("Failed to dump data producer");
        let data_consumer = self
            .data_consumer
            .dump()
            .await
            .expect("Failed to dump data consumer");
        let mut subchannels = data_consumer.subchannels;
        let mut expected_subchannels = self.data_consumer.subchannels();

        subchannels.sort_unstable();
        expected_subchannels.sort_unstable();

        assert_eq!(self.producer.paused(), producer.paused);
        assert_eq!(self.consumer.paused(), consumer.paused);
        assert_eq!(self.consumer.producer_paused(), consumer.producer_paused);
        assert_eq!(self.consumer.priority(), consumer.priority);
        assert_eq!(self.data_producer.paused(), data_producer.paused);
        assert_eq!(self.data_consumer.paused(), data_consumer.paused);
        assert_eq!(
            self.data_consumer.data_producer_paused(),
            data_consumer.data_producer_paused
        );
        assert_eq!(expected_subchannels, subchannels);
    }

    async fn pause(&self) -> Result<(), RequestError> {
        self.producer.pause().await?;
        self.consumer.pause().await?;
        self.consumer.set_priority(2).await?;
        self.data_producer.pause().await?;
        self.data_consumer.pause().await?;
        self.data_consumer.set_subchannels(vec![1, 2]).await
    }

    async fn resume(&self) -> Result<(), RequestError> {
        self.producer.resume().await?;
        self.consumer.resume().await?;
        self.consumer.set_priority(3).await?;
        self.data_producer.resume().await?;
        self.data_consumer.resume().await?;
        self.data_consumer.set_subchannels(vec![3]).await
    }
}

#[test]
fn state_matches_the_worker_after_requests_from_many_threads() {
    let context = future::block_on(create_context());
    let barrier = Barrier::new(2);

    for _ in 0..NUM_ROUNDS {
        thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                future::block_on(context.pause()).expect("Failed to pause");
            });
            scope.spawn(|| {
                barrier.wait();
                future::block_on(context.resume()).expect("Failed to resume");
            });
        });

        future::block_on(context.check());
    }
}

/// Drops the future at different times once the request is sent.
async fn cancel<F: Future>(context: &Context, mut request: impl FnMut() -> F) {
    for micros in [0, 20, 100, 500] {
        let mut request = pin!(request());

        drop(future::poll_once(&mut request).await);
        // Not async, so nothing is processed in the meanwhile.
        thread::sleep(Duration::from_micros(micros));
    }

    // The worker may be too busy to take any of the others.
    let mut request = pin!(request());

    drop(future::poll_once(&mut request).await);
    context
        .producer
        .dump()
        .await
        .expect("Failed to dump producer");
}

#[test]
fn state_matches_the_worker_after_cancelling_requests() {
    future::block_on(async move {
        let context = create_context().await;

        cancel(&context, || context.observer.pause()).await;
        cancel(&context, || context.producer.pause()).await;
        cancel(&context, || context.consumer.pause()).await;
        cancel(&context, || context.consumer.set_priority(2)).await;
        cancel(&context, || context.data_producer.pause()).await;
        cancel(&context, || context.data_consumer.pause()).await;
        cancel(&context, || {
            context.data_consumer.set_subchannels(vec![1, 2])
        })
        .await;

        context.check().await;

        // Otherwise nothing was tested.
        assert!(context.producer.paused());
        assert!(context.observer.paused());

        cancel(&context, || context.observer.resume()).await;
        cancel(&context, || context.producer.resume()).await;
        cancel(&context, || context.consumer.resume()).await;
        cancel(&context, || context.data_producer.resume()).await;
        cancel(&context, || context.data_consumer.resume()).await;

        context.check().await;

        assert!(!context.producer.paused());
        assert!(!context.observer.paused());
    });
}

type Events = Arc<Mutex<Vec<&'static str>>>;

fn add_to(events: &Events, event: &'static str) -> Box<dyn Fn() + Send + Sync> {
    let events = Arc::clone(events);

    Box::new(move || events.lock().unwrap().push(event))
}

/// Sends both requests, but waits for the second one first.
async fn wait_in_reverse_order(
    first: impl Future<Output = Result<(), RequestError>>,
    second: impl Future<Output = Result<(), RequestError>>,
) {
    let mut first = pin!(first);
    let first_result = future::poll_once(&mut first).await;

    second.await.expect("Second request failed");

    match first_result {
        Some(result) => result,
        None => first.await,
    }
    .expect("First request failed");
}

#[test]
fn events_are_emitted_in_the_order_of_the_changes() {
    macro_rules! check {
        ($entity:expr) => {
            let events = Events::default();
            let _handlers = [
                $entity.on_pause(add_to(&events, "pause")),
                $entity.on_resume(add_to(&events, "resume")),
            ];

            wait_in_reverse_order($entity.pause(), $entity.resume()).await;

            assert_eq!(
                *events.lock().unwrap(),
                ["pause", "resume"],
                stringify!($entity)
            );
        };
    }

    future::block_on(async move {
        let context = create_context().await;

        check!(context.observer);
        check!(context.active_speaker_observer);
        check!(context.producer);
        check!(context.consumer);
        check!(context.data_producer);
        check!(context.data_consumer);
    });
}

#[test]
fn events_of_cancelled_requests_are_not_emitted() {
    future::block_on(async move {
        let context = create_context().await;
        let events = Events::default();
        let _handlers = [
            context.producer.on_pause(add_to(&events, "pause")),
            context.producer.on_resume(add_to(&events, "resume")),
        ];

        for cancel_before_response in [false, true] {
            let mut pause = Some(Box::pin(context.producer.pause()));
            let is_done = future::poll_once(pause.as_mut().unwrap()).await.is_some();

            if cancel_before_response {
                pause.take();
            }

            // The worker replies to this one later.
            context.producer.dump().await.expect("Failed to dump");
            drop(pause);

            // Unless it was cancelled before the worker took it.
            let is_paused = context.producer.paused();

            assert!(is_paused || cancel_before_response);

            context.producer.resume().await.expect("Failed to resume");

            let events = mem::take(&mut *events.lock().unwrap());

            assert_eq!(events.contains(&"pause"), is_done);
            assert_eq!(events.contains(&"resume"), is_paused);
        }
    });
}

/// The worker notifies that the producer is paused before the consumer is seen as resumed.
#[test]
fn events_of_consumers_and_their_producers_are_emitted_in_the_order_of_the_changes() {
    macro_rules! check {
        ($consumer:expr, $producer:expr) => {
            let events = Events::default();

            $consumer.pause().await.expect("Failed to pause");

            let _handlers = [
                $consumer.on_pause(add_to(&events, "pause")),
                $consumer.on_resume(add_to(&events, "resume")),
            ];

            wait_in_reverse_order($consumer.resume(), async {
                $producer.pause().await?;
                // The notification comes before this response.
                $consumer.dump().await.map(|_| ())
            })
            .await;

            assert_eq!(
                *events.lock().unwrap(),
                ["resume", "pause"],
                stringify!($consumer)
            );
        };
    }

    future::block_on(async move {
        let context = create_context().await;

        check!(context.consumer, context.producer);
        check!(context.data_consumer, context.data_producer);
    });
}
