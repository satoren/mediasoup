use crate::prelude::*;
use futures_lite::future;
use mediasoup_worker::protocol::WorkerNotification;
use parking_lot::Mutex;
use std::env;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

#[derive(Debug, PartialEq)]
struct CustomAppData {
    foo: u8,
    bar: &'static str,
}

fn init() {
    let mut builder = env_logger::builder();

    if env::var(env_logger::DEFAULT_FILTER_ENV).is_err() {
        builder.filter_level(log::LevelFilter::Off);
    }

    let _ = builder.is_test(true).try_init();
}

fn data_producer_options1() -> DataProducerOptions {
    let mut options = DataProducerOptions::new_sctp(SctpStreamParameters::new_ordered(666));

    options.label = "foo".to_string();
    options.protocol = "bar".to_string();
    options.app_data = AppData::new(CustomAppData { foo: 1, bar: "2" });

    options
}

fn data_producer_options2() -> DataProducerOptions {
    let mut options =
        DataProducerOptions::new_sctp(SctpStreamParameters::new_unordered_with_retransmits(777, 3));

    options.label = "foo".to_string();
    options.protocol = "bar".to_string();
    options.paused = true;
    options.app_data = AppData::new(CustomAppData { foo: 1, bar: "2" });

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

async fn create_context() -> (Worker, Router, WebRtcTransport, WebRtcTransport) {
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

    (worker, router, webrtc_transport1, webrtc_transport2)
}

#[test]
fn data_producer_close_succeeds() {
    init();

    future::block_on(async move {
        let (_worker, router, webrtc_transport1, _webrtc_transport2) = create_context().await;

        let data_producer1 = webrtc_transport1
            .produce_data(data_producer_options1())
            .await
            .expect("Failed to produce data");

        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _handler = data_producer1.on_close(move || {
            let _ = close_tx.send(());
        });

        data_producer1.close();

        close_rx.await.expect("Failed to receive close event");

        assert!(data_producer1.closed());
        assert!(matches!(
            data_producer1.dump().await,
            Err(RequestError::NotFound { .. })
        ));

        let router_dump = router.dump().await.expect("Failed to dump router");

        assert!(router_dump
            .map_data_producer_id_data_consumer_ids
            .is_empty());
        assert!(router_dump.map_data_consumer_id_data_producer_id.is_empty());

        let webrtc_transport1_dump = webrtc_transport1
            .dump()
            .await
            .expect("Failed to dump WebRTC transport");

        assert_eq!(
            webrtc_transport1_dump.base.id,
            webrtc_transport1.id().to_string()
        );
        assert!(webrtc_transport1_dump.base.data_producer_ids.is_empty());
        assert!(webrtc_transport1_dump.base.data_consumer_ids.is_empty());
    });
}

#[test]
fn data_producer_methods_fail_if_closed() {
    init();

    future::block_on(async move {
        let (_worker, _router, webrtc_transport1, _webrtc_transport2) = create_context().await;

        let data_producer1 = webrtc_transport1
            .produce_data(data_producer_options1())
            .await
            .expect("Failed to produce data");

        data_producer1.close();

        assert!(matches!(
            data_producer1.dump().await,
            Err(RequestError::NotFound { .. })
        ));
        assert!(matches!(
            data_producer1.get_stats().await,
            Err(RequestError::NotFound { .. })
        ));
    });
}

#[test]
fn remote_close_event() {
    init();

    future::block_on(async move {
        let (_worker, _router, webrtc_transport1, webrtc_transport2) = create_context().await;
        let data_producer = webrtc_transport1
            .produce_data(data_producer_options1())
            .await
            .expect("Failed to produce data");
        let events = Arc::new(Mutex::new(Vec::new()));

        let _remote_close_handler = data_producer.on_remote_close({
            let events = Arc::clone(&events);
            let data_producer = data_producer.downgrade();

            move || {
                assert!(data_producer.upgrade().unwrap().closed());
                events.lock().push("remote_close");
            }
        });
        let _close_handler = data_producer.on_close({
            let events = Arc::clone(&events);

            move || events.lock().push("close")
        });

        // Simulate a notification coming through the channel.
        for _ in 0..2 {
            data_producer.inner().channel.emit_for_testing(
                data_producer.id().into(),
                &WorkerNotification::DataProducerRemoteClose,
            );
        }

        data_producer.close();

        assert_eq!(*events.lock(), ["remote_close", "close"]);
        assert!(data_producer.closed());

        // The transport and the router forgot it.
        assert!(matches!(
            webrtc_transport2
                .consume_data(DataConsumerOptions::new_sctp(data_producer.id()))
                .await,
            Err(ConsumeDataError::DataProducerNotFound(_))
        ));
    });
}

#[test]
fn transport_close_event() {
    init();

    future::block_on(async move {
        let (_worker, _router, _webrtc_transport1, webrtc_transport2) = create_context().await;

        let data_producer2 = webrtc_transport2
            .produce_data(data_producer_options2())
            .await
            .expect("Failed to produce data");

        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _close_handler = data_producer2.on_close(move || {
            let _ = close_tx.send(());
        });

        let (mut transport_close_tx, transport_close_rx) = async_oneshot::oneshot::<()>();

        let _transport_close_handler = data_producer2.on_transport_close(move || {
            let _ = transport_close_tx.send(());
        });

        webrtc_transport2.close();

        transport_close_rx
            .await
            .expect("Failed to receive transport_close event");
        close_rx.await.expect("Failed to receive close event");

        assert!(data_producer2.closed());
        assert!(matches!(
            data_producer2.dump().await,
            Err(RequestError::NotFound { .. })
        ));
    });
}
