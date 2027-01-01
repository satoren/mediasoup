use crate::prelude::*;
use futures_lite::future;
use mediasoup_worker::protocol::WorkerNotification;
use parking_lot::Mutex;
use std::env;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

struct Context {
    _worker: Worker,
    router: Router,
    _webrtc_transport1: WebRtcTransport,
    webrtc_transport2: WebRtcTransport,
    sctp_data_producer: DataProducer,
}

fn init() {
    let mut builder = env_logger::builder();

    if env::var(env_logger::DEFAULT_FILTER_ENV).is_err() {
        builder.filter_level(log::LevelFilter::Off);
    }

    let _ = builder.is_test(true).try_init();
}

fn sctp_data_producer_options() -> DataProducerOptions {
    let mut options = DataProducerOptions::new_sctp(
        SctpStreamParameters::new_unordered_with_life_time(12345, 5000),
    );

    options.label = "foo".to_string();
    options.protocol = "bar".to_string();

    options
}

async fn create_webrtc_transport(router: &Router) -> WebRtcTransport {
    router
        .create_webrtc_transport({
            let mut webrtc_transport_options =
                WebRtcTransportOptions::new(WebRtcTransportListenInfos::new(TransportListenInfo {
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
                }));

            webrtc_transport_options.enable_sctp = true;

            webrtc_transport_options
        })
        .await
        .expect("Failed to create WebRTC transport")
}

async fn create_context() -> Context {
    let worker_manager = WorkerManager::new();

    let worker = worker_manager
        .create_worker(WorkerSettings::default())
        .await
        .expect("Failed to create worker");

    let router = worker
        .create_router(RouterOptions::default())
        .await
        .expect("Failed to create router");

    let webrtc_transport1 = create_webrtc_transport(&router).await;
    let webrtc_transport2 = create_webrtc_transport(&router).await;

    let sctp_data_producer = webrtc_transport1
        .produce_data(sctp_data_producer_options())
        .await
        .expect("Failed to produce data");

    Context {
        _worker: worker,
        router,
        _webrtc_transport1: webrtc_transport1,
        webrtc_transport2,
        sctp_data_producer,
    }
}

async fn consume_data(ctx: &Context) -> DataConsumer {
    ctx.webrtc_transport2
        .consume_data(DataConsumerOptions::new_sctp(ctx.sctp_data_producer.id()))
        .await
        .expect("Failed to consume data")
}

#[test]
fn data_consumer_close_succeeds() {
    init();

    future::block_on(async move {
        let ctx = create_context().await;
        let data_consumer = consume_data(&ctx).await;
        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _handler = data_consumer.on_close(move || {
            let _ = close_tx.send(());
        });

        data_consumer.close();

        close_rx.await.expect("Failed to receive close event");

        assert!(data_consumer.closed());
        assert!(matches!(
            data_consumer.dump().await,
            Err(RequestError::NotFound { .. })
        ));

        let router_dump = ctx.router.dump().await.expect("Failed to dump router");

        assert!(router_dump
            .map_data_producer_id_data_consumer_ids
            .contains(&DumpEntries {
                key: ctx.sctp_data_producer.id().to_string(),
                values: vec![]
            }));
        assert!(router_dump.map_data_consumer_id_data_producer_id.is_empty());

        let webrtc_transport2_dump = ctx
            .webrtc_transport2
            .dump()
            .await
            .expect("Failed to dump WebRTC transport");

        assert_eq!(
            webrtc_transport2_dump.base.id,
            ctx.webrtc_transport2.id().to_string()
        );
        assert!(webrtc_transport2_dump.base.data_producer_ids.is_empty());
        assert!(webrtc_transport2_dump.base.data_consumer_ids.is_empty());
    });
}

#[test]
fn data_consumer_methods_fail_if_closed() {
    init();

    future::block_on(async move {
        let ctx = create_context().await;
        let data_consumer = consume_data(&ctx).await;

        data_consumer.close();

        assert!(matches!(
            data_consumer.dump().await,
            Err(RequestError::NotFound { .. })
        ));
        assert!(matches!(
            data_consumer.get_stats().await,
            Err(RequestError::NotFound { .. })
        ));
    });
}

#[test]
fn data_producer_close_event() {
    init();

    future::block_on(async move {
        let ctx = create_context().await;
        let data_consumer = consume_data(&ctx).await;
        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _close_handler = data_consumer.on_close(move || {
            let _ = close_tx.send(());
        });

        let (mut data_producer_close_tx, data_producer_close_rx) = async_oneshot::oneshot::<()>();

        let _data_producer_close_handler = data_consumer.on_data_producer_close(move || {
            let _ = data_producer_close_tx.send(());
        });

        ctx.sctp_data_producer.close();

        data_producer_close_rx
            .await
            .expect("Failed to receive data_producer_close event");
        close_rx.await.expect("Failed to receive close event");

        assert!(data_consumer.closed());
        assert!(matches!(
            data_consumer.dump().await,
            Err(RequestError::NotFound { .. })
        ));
    });
}

#[test]
fn remote_close_event() {
    init();

    future::block_on(async move {
        let ctx = create_context().await;
        let data_consumer = consume_data(&ctx).await;
        let events = Arc::new(Mutex::new(Vec::new()));

        let _remote_close_handler = data_consumer.on_remote_close({
            let events = Arc::clone(&events);
            let data_consumer = data_consumer.downgrade();

            move || {
                assert!(data_consumer.upgrade().unwrap().closed());
                events.lock().push("remote_close");
            }
        });
        let _close_handler = data_consumer.on_close({
            let events = Arc::clone(&events);

            move || events.lock().push("close")
        });

        // Simulate a notification coming through the channel.
        for _ in 0..2 {
            data_consumer.inner().channel.emit_for_testing(
                data_consumer.id().into(),
                &WorkerNotification::DataConsumerRemoteClose,
            );
        }

        data_consumer.close();

        assert_eq!(*events.lock(), ["remote_close", "close"]);
        assert!(data_consumer.closed());
    });
}

#[test]
fn transport_close_event() {
    init();

    future::block_on(async move {
        let ctx = create_context().await;
        let data_consumer = consume_data(&ctx).await;
        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _close_handler = data_consumer.on_close(move || {
            let _ = close_tx.send(());
        });

        let (mut transport_close_tx, transport_close_rx) = async_oneshot::oneshot::<()>();

        let _transport_close_handler = data_consumer.on_transport_close(move || {
            let _ = transport_close_tx.send(());
        });

        ctx.webrtc_transport2.close();

        transport_close_rx
            .await
            .expect("Failed to receive transport_close event");
        close_rx.await.expect("Failed to receive close event");

        assert!(data_consumer.closed());
        assert!(matches!(
            data_consumer.dump().await,
            Err(RequestError::NotFound { .. })
        ));

        let router_dump = ctx.router.dump().await.expect("Failed to dump router");

        assert!(router_dump
            .map_data_producer_id_data_consumer_ids
            .contains(&DumpEntries {
                key: ctx.sctp_data_producer.id().to_string(),
                values: vec![]
            }));
        assert!(router_dump.map_data_consumer_id_data_producer_id.is_empty());
    });
}
