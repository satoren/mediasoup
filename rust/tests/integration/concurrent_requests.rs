//! What the library tells about an entity must match what the worker has, no matter how requests are
//! made. There is no counterpart in Node, which has a single thread and whose promises cannot be
//! cancelled.

use futures_lite::future;
use mediasoup::prelude::*;
use std::future::Future;
use std::num::{NonZeroU32, NonZeroU8};
use std::pin::pin;
use std::sync::Barrier;
use std::thread;
use std::time::Duration;

const NUM_ROUNDS: usize = 1000;

struct Context {
    _worker: Worker,
    observer: AudioLevelObserver,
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
async fn cancel<F: Future>(mut request: impl FnMut() -> F) {
    for micros in [0, 20, 100, 500] {
        let mut request = pin!(request());

        drop(future::poll_once(&mut request).await);
        // Not async, so nothing is processed in the meanwhile.
        thread::sleep(Duration::from_micros(micros));
    }
}

#[test]
fn state_matches_the_worker_after_cancelling_requests() {
    future::block_on(async move {
        let context = create_context().await;

        cancel(|| context.observer.pause()).await;
        cancel(|| context.producer.pause()).await;
        cancel(|| context.consumer.pause()).await;
        cancel(|| context.consumer.set_priority(2)).await;
        cancel(|| context.data_producer.pause()).await;
        cancel(|| context.data_consumer.pause()).await;
        cancel(|| context.data_consumer.set_subchannels(vec![1, 2])).await;

        context.check().await;

        // Otherwise nothing was tested.
        assert!(context.producer.paused());
        assert!(context.observer.paused());

        cancel(|| context.observer.resume()).await;
        cancel(|| context.producer.resume()).await;
        cancel(|| context.consumer.resume()).await;
        cancel(|| context.data_producer.resume()).await;
        cancel(|| context.data_consumer.resume()).await;

        context.check().await;

        assert!(!context.producer.paused());
        assert!(!context.observer.paused());
    });
}
