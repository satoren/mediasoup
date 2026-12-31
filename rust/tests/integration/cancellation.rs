//! Dropping the future that creates something, such as when it takes too long, must not leave it in
//! the worker. There is no counterpart in Node, whose promises cannot be cancelled.

use futures_lite::future;
use mediasoup::prelude::*;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::num::{NonZeroU32, NonZeroU8};
use std::pin::pin;
use std::time::Duration;

fn listen_info() -> TransportListenInfo {
    TransportListenInfo {
        protocol: TransportProtocol::Udp,
        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        announced_address: None,
        expose_internal_ip: None,
        port: None,
        port_range: None,
        flags: None,
        send_buffer_size: None,
        recv_buffer_size: None,
        tcp_validation_timeout_ms: None,
    }
}

fn media_codecs() -> Vec<RouterRtpCodecCapability> {
    vec![RouterRtpCodecCapability::Audio {
        mime_type: MimeTypeAudio::Opus,
        preferred_payload_type: None,
        clock_rate: NonZeroU32::new(48000).unwrap(),
        channels: NonZeroU8::new(2).unwrap(),
        parameters: RtpCodecParametersParameters::default(),
        rtcp_feedback: vec![],
    }]
}

fn producer_options(ssrc: u32) -> ProducerOptions {
    ProducerOptions::new(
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
                ssrc: Some(ssrc),
                ..RtpEncodingParameters::default()
            }],
            ..RtpParameters::default()
        },
    )
}

async fn create_router() -> (Worker, Router) {
    let worker = WorkerManager::new()
        .create_worker(WorkerSettings::default())
        .await
        .expect("Failed to create worker");
    let router = worker
        .create_router(RouterOptions::new(media_codecs()))
        .await
        .expect("Failed to create router");

    (worker, router)
}

/// Cancels the given creations at different times: at once, about when the worker processes the
/// request, and once the response arrived.
async fn cancel<F: Future>(mut create: impl FnMut() -> F) {
    for micros in [0, 0, 0, 20, 50, 100, 200, 500, 30_000] {
        let mut creation = pin!(create());

        // It may already complete if the worker is that fast, so what was created is dropped.
        drop(future::poll_once(&mut creation).await);

        // Not async, so nothing is processed in the meanwhile.
        std::thread::sleep(Duration::from_micros(micros));
    }
}

/// Waits for the worker to close everything.
async fn wait_until<F: Future<Output = bool>>(mut condition: impl FnMut() -> F) {
    for _ in 0..200 {
        if condition().await {
            return;
        }

        async_io::Timer::after(Duration::from_millis(10)).await;
    }

    panic!("Something was leaked in the worker");
}

#[test]
fn cancelled_creations_do_not_leak_routers_nor_webrtc_servers() {
    future::block_on(async move {
        let (worker, router) = create_router().await;

        cancel(|| worker.create_router(RouterOptions::new(media_codecs()))).await;
        cancel(|| {
            worker.create_webrtc_server(WebRtcServerOptions::new(WebRtcServerListenInfos::new(
                listen_info(),
            )))
        })
        .await;

        wait_until(|| async {
            let dump = worker.dump().await.expect("Failed to dump worker");

            dump.router_ids == [router.id().to_string()] && dump.webrtc_server_ids.is_empty()
        })
        .await;
    });
}

#[test]
fn cancelled_creations_do_not_leak_transports_nor_rtp_observers() {
    future::block_on(async move {
        let (_worker, router) = create_router().await;

        cancel(|| {
            router.create_webrtc_transport(WebRtcTransportOptions::new(
                WebRtcTransportListenInfos::new(listen_info()),
            ))
        })
        .await;
        cancel(|| router.create_plain_transport(PlainTransportOptions::new(listen_info()))).await;
        cancel(|| router.create_pipe_transport(PipeTransportOptions::new(listen_info()))).await;
        cancel(|| router.create_direct_transport(DirectTransportOptions::default())).await;
        cancel(|| router.create_audio_level_observer(AudioLevelObserverOptions::default())).await;
        cancel(|| router.create_active_speaker_observer(ActiveSpeakerObserverOptions::default()))
            .await;

        wait_until(|| async {
            let dump = router.dump().await.expect("Failed to dump router");

            dump.transport_ids.is_empty() && dump.rtp_observer_ids.is_empty()
        })
        .await;
    });
}

#[test]
fn cancelled_creations_do_not_leak_what_is_in_a_transport() {
    future::block_on(async move {
        let (_worker, router) = create_router().await;
        let transport = router
            .create_plain_transport({
                let mut options = PlainTransportOptions::new(listen_info());

                options.enable_sctp = true;

                options
            })
            .await
            .expect("Failed to create transport");
        let producer = transport
            .produce(producer_options(1))
            .await
            .expect("Failed to produce");
        let data_producer = transport
            .produce_data(DataProducerOptions::new_sctp(
                SctpStreamParameters::new_ordered(1),
            ))
            .await
            .expect("Failed to produce data");

        cancel(|| transport.produce(producer_options(2))).await;
        cancel(|| {
            transport.consume(ConsumerOptions::new(
                producer.id(),
                router.rtp_capabilities().clone(),
            ))
        })
        .await;
        cancel(|| {
            transport.produce_data(DataProducerOptions::new_sctp(
                SctpStreamParameters::new_ordered(2),
            ))
        })
        .await;
        cancel(|| transport.consume_data(DataConsumerOptions::new_sctp(data_producer.id()))).await;

        wait_until(|| async {
            let dump = transport.dump().await.expect("Failed to dump transport");

            dump.base.producer_ids == [producer.id().to_string()]
                && dump.base.consumer_ids.is_empty()
                && dump.base.data_producer_ids == [data_producer.id().to_string()]
                && dump.base.data_consumer_ids.is_empty()
        })
        .await;
    });
}

#[test]
fn cancelling_a_creation_that_fails_does_not_close_what_has_the_same_id() {
    future::block_on(async move {
        let (_worker, router) = create_router().await;
        let transport = router
            .create_direct_transport(DirectTransportOptions::default())
            .await
            .expect("Failed to create transport");
        let id = ProducerId::new();
        let options = |ssrc| {
            let mut options = producer_options(ssrc);

            options.id = Some(id);

            options
        };
        let mut creation1 = pin!(transport.produce(options(1)));

        let result = future::poll_once(&mut creation1).await;

        // They fail, since the other one was sent before.
        cancel(|| transport.produce(options(2))).await;

        let producer = match result {
            Some(result) => result,
            None => creation1.await,
        }
        .expect("Failed to produce");

        // This request is processed after closing whatever is closed due to the cancellation.
        router.dump().await.expect("Failed to dump router");
        producer.dump().await.expect("Failed to dump producer");
    });
}
