use crate::prelude::*;
use futures_lite::future;
use std::env;
use std::net::{IpAddr, Ipv4Addr};

fn init() {
    let mut builder = env_logger::builder();

    if env::var(env_logger::DEFAULT_FILTER_ENV).is_err() {
        builder.filter_level(log::LevelFilter::Off);
    }

    let _ = builder.is_test(true).try_init();
}

async fn create_worker_and_router() -> (Worker, Router) {
    let worker_manager = WorkerManager::new();

    let worker = worker_manager
        .create_worker(WorkerSettings::default())
        .await
        .expect("Failed to create worker");

    let router = worker
        .create_router(RouterOptions::default())
        .await
        .expect("Failed to create router");

    (worker, router)
}

fn udp_listen_info() -> TransportListenInfo {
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

#[test]
fn plain_transport_methods_fail_if_closed() {
    init();

    future::block_on(async move {
        let (_worker, router) = create_worker_and_router().await;

        let plain_transport = router
            .create_plain_transport(PlainTransportOptions::new(udp_listen_info()))
            .await
            .expect("Failed to create Plain transport");

        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _handler = plain_transport.on_close(Box::new(move || {
            let _ = close_tx.send(());
        }));

        plain_transport.close();

        close_rx.await.expect("Failed to receive close event");

        assert!(plain_transport.closed());
        assert!(matches!(
            plain_transport.dump().await,
            Err(RequestError::NotFound { .. })
        ));
        assert!(matches!(
            plain_transport.get_stats().await,
            Err(RequestError::NotFound { .. })
        ));
        assert!(matches!(
            plain_transport
                .connect(PlainTransportRemoteParameters {
                    ip: None,
                    port: None,
                    rtcp_port: None,
                    srtp_parameters: None,
                })
                .await,
            Err(RequestError::NotFound { .. })
        ));
    });
}

#[test]
fn router_close_event() {
    init();

    future::block_on(async move {
        let (_worker, router) = create_worker_and_router().await;

        let plain_transport = router
            .create_plain_transport(PlainTransportOptions::new(udp_listen_info()))
            .await
            .expect("Failed to create Plain transport");

        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _handler = plain_transport.on_close(Box::new(move || {
            let _ = close_tx.send(());
        }));

        let (mut router_close_tx, router_close_rx) = async_oneshot::oneshot::<()>();

        let _handler = plain_transport.on_router_close(Box::new(move || {
            let _ = router_close_tx.send(());
        }));

        router.close();

        router_close_rx
            .await
            .expect("Failed to receive router_close event");
        close_rx.await.expect("Failed to receive close event");

        assert!(plain_transport.closed());
        assert!(matches!(
            plain_transport.dump().await,
            Err(RequestError::NotFound { .. })
        ));
    });
}

#[test]
fn worker_close_event() {
    init();

    future::block_on(async move {
        let (worker, router) = create_worker_and_router().await;

        let plain_transport = router
            .create_plain_transport(PlainTransportOptions::new(udp_listen_info()))
            .await
            .expect("Failed to create Plain transport");

        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _handler = plain_transport.on_close(Box::new(move || {
            let _ = close_tx.send(());
        }));

        let (mut router_close_tx, router_close_rx) = async_oneshot::oneshot::<()>();

        let _handler = plain_transport.on_router_close(Box::new(move || {
            let _ = router_close_tx.send(());
        }));

        worker.close();

        router_close_rx
            .await
            .expect("Failed to receive router_close event");
        close_rx.await.expect("Failed to receive close event");

        assert!(plain_transport.closed());
        assert!(matches!(
            plain_transport.dump().await,
            Err(RequestError::ChannelClosed)
        ));
    });
}

#[test]
fn sctp_stream_ids_are_released() {
    init();

    future::block_on(async move {
        let (_worker, router) = create_worker_and_router().await;
        let direct_transport = router
            .create_direct_transport(DirectTransportOptions::default())
            .await
            .expect("Failed to create direct transport");
        let data_producer = direct_transport
            .produce_data(DataProducerOptions::new_direct())
            .await
            .expect("Failed to produce data");
        let transport = router
            .create_plain_transport({
                let mut options = PlainTransportOptions::new(udp_listen_info());

                options.enable_sctp = true;

                options
            })
            .await
            .expect("Failed to create plain transport");
        let used = || {
            let used = transport.inner.used_sctp_stream_ids.lock();

            used.iter().filter(|is_used| **is_used).count()
        };
        let options = || DataConsumerOptions::new_sctp(data_producer.id());

        // Once the DataConsumer is closed.
        let data_consumer = transport
            .consume_data(options())
            .await
            .expect("Failed to consume data");

        assert_eq!(used(), 1);

        drop(data_consumer);

        assert_eq!(used(), 0);

        // If its creation is cancelled, once the worker creates it and is told to close it.
        for _ in 0..10 {
            let mut creation = transport.consume_data(options());

            // It may already complete if the worker is that fast.
            drop(future::poll_once(&mut creation).await);
        }

        // This response arrives after those ones.
        transport.dump().await.expect("Failed to dump transport");

        assert_eq!(used(), 0);
    });
}
