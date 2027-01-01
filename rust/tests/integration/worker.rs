use futures_lite::future;
use mediasoup::prelude::*;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::env;
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroUsize;
use std::sync::Arc;

fn init() {
    let mut builder = env_logger::builder();

    if env::var(env_logger::DEFAULT_FILTER_ENV).is_err() {
        builder.filter_level(log::LevelFilter::Off);
    }

    let _ = builder.is_test(true).try_init();
}

#[test]
fn create_worker_succeeds() {
    init();

    future::block_on(async move {
        #[derive(Debug, PartialEq)]
        struct CustomAppData {
            foo: u32,
        }

        let worker_manager = WorkerManager::new();
        let new_worker_ids = Arc::new(Mutex::new(Vec::<WorkerId>::new()));

        let _handler = worker_manager.on_new_worker({
            let new_worker_ids = Arc::clone(&new_worker_ids);

            move |worker| {
                new_worker_ids.lock().push(worker.id());
            }
        });

        let worker1 = worker_manager
            .create_worker(WorkerSettings::default())
            .await
            .expect("Failed to create worker");

        assert_eq!(*new_worker_ids.lock(), vec![worker1.id()]);
        assert!(!worker1.closed());

        let worker2 = worker_manager
            .create_worker({
                let mut settings = WorkerSettings::default();

                settings.log_level = WorkerLogLevel::Debug;
                settings.log_tags = vec![WorkerLogTag::Info];
                settings.dtls_files = Some(WorkerDtlsFiles {
                    certificate: "tests/integration/data/dtls-cert.pem".into(),
                    private_key: "tests/integration/data/dtls-key.pem".into(),
                });
                settings.app_data = AppData::new(CustomAppData { foo: 456 });

                settings
            })
            .await
            .expect("Failed to create worker");

        assert_ne!(worker2.id(), worker1.id());
        assert!(!worker2.closed());
        assert_eq!(
            worker2.app_data().downcast_ref::<CustomAppData>(),
            Some(&CustomAppData { foo: 456 }),
        );
    });
}

#[test]
fn create_worker_with_num_threads_succeeds() {
    init();

    future::block_on(async move {
        let worker = WorkerManager::new()
            .create_worker({
                let mut settings = WorkerSettings::default();

                settings.num_threads = NonZeroUsize::new(3).unwrap();

                settings
            })
            .await
            .expect("Failed to create worker");
        let webrtc_server = worker
            .create_webrtc_server(WebRtcServerOptions::new(WebRtcServerListenInfos::new(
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
                },
            )))
            .await
            .expect("Failed to create WebRTC server");

        // Each thread has its own port.
        let ports = webrtc_server
            .dump()
            .await
            .expect("Failed to dump WebRTC server")
            .udp_sockets
            .iter()
            .map(|socket| socket.port)
            .collect::<HashSet<_>>();

        assert_eq!(ports.len(), 3);

        let mut transports = vec![];

        for _ in 0..3 {
            let router = worker
                .create_router(RouterOptions::default())
                .await
                .expect("Failed to create router");
            let transport = router
                .create_webrtc_transport(WebRtcTransportOptions::new_with_server(
                    webrtc_server.id(),
                ))
                .await
                .expect("Failed to create WebRTC transport");

            assert!(ports.contains(&transport.ice_candidates()[0].port));
            transports.push(transport);
        }

        let dump = worker.dump().await.expect("Failed to dump worker");

        assert_eq!(dump.router_ids.len(), 3);
        assert_eq!(dump.webrtc_server_ids, vec![webrtc_server.id().to_string()]);

        // Enough transports to need several threads.
        let router = worker
            .create_router(RouterOptions::default())
            .await
            .expect("Failed to create router");
        let mut direct_transports = vec![];

        for _ in 0..60 {
            direct_transports.push(
                router
                    .create_direct_transport(DirectTransportOptions::default())
                    .await
                    .expect("Failed to create Direct transport"),
            );
        }

        let data_producer = direct_transports[0]
            .produce_data(DataProducerOptions::new_direct())
            .await
            .expect("Failed to produce data");
        let mut data_consumers = vec![];
        let mut messages = vec![];

        for direct_transport in &direct_transports {
            let data_consumer = direct_transport
                .consume_data(DataConsumerOptions::new_direct(data_producer.id(), None))
                .await
                .expect("Failed to consume data");
            let (message_tx, message_rx) = async_oneshot::oneshot::<Vec<u8>>();
            let handler = data_consumer.on_message({
                let message_tx = Mutex::new(Some(message_tx));

                move |message, _ppid| {
                    if let Some(mut message_tx) = message_tx.lock().take() {
                        let _ = message_tx.send(message.to_vec());
                    }
                }
            });

            data_consumers.push((data_consumer, handler));
            messages.push(message_rx);
        }

        let DataProducer::Direct(direct_data_producer) = &data_producer else {
            panic!("Expected direct data producer");
        };

        direct_data_producer
            .send("hello", None, None, None, None)
            .expect("Failed to send message");

        for message in messages {
            assert_eq!(message.await.expect("Failed to receive message"), b"hello");
        }

        let dump = router.dump().await.expect("Failed to dump router");

        // Nothing else than what was created.
        assert_eq!(dump.transport_ids.len(), 60);
        assert_eq!(dump.map_data_producer_id_data_consumer_ids.len(), 1);
        assert_eq!(
            dump.map_data_producer_id_data_consumer_ids[0].values.len(),
            60
        );
    });
}

#[test]
fn create_worker_with_wrong_settings_fails() {
    init();

    future::block_on(async move {
        let worker_manager = WorkerManager::new();

        let error = worker_manager
            .create_worker({
                let mut settings = WorkerSettings::default();

                settings.dtls_files = Some(WorkerDtlsFiles {
                    certificate: "/notfound/cert.pem".into(),
                    private_key: "tests/integration/data/dtls-key.pem".into(),
                });

                settings
            })
            .await
            .unwrap_err();

        assert!(error.to_string().contains("dtlsCertificateFile"), "{error}");

        let error = worker_manager
            .create_worker({
                let mut settings = WorkerSettings::default();

                settings.dtls_files = Some(WorkerDtlsFiles {
                    certificate: "tests/integration/data/dtls-cert.pem".into(),
                    private_key: "/notfound/priv.pem".into(),
                });

                settings
            })
            .await
            .unwrap_err();

        assert!(error.to_string().contains("dtlsPrivateKeyFile"), "{error}");

        // Zero is not possible.
        let error = worker_manager
            .create_worker({
                let mut settings = WorkerSettings::default();

                settings.num_threads = NonZeroUsize::MAX;

                settings
            })
            .await
            .unwrap_err();

        assert!(error.to_string().contains("numThreads"), "{error}");
    });
}

#[test]
fn update_settings_succeeds() {
    init();

    future::block_on(async move {
        let worker_manager = WorkerManager::new();

        let worker = worker_manager
            .create_worker(WorkerSettings::default())
            .await
            .expect("Failed to create worker");

        worker
            .update_settings({
                let mut settings = WorkerUpdateableSettings::default();

                settings.log_level = Some(WorkerLogLevel::Debug);
                settings.log_tags = Some(vec![WorkerLogTag::Ice]);

                settings
            })
            .await
            .expect("Failed to update worker settings");
    });
}

#[test]
fn dump_succeeds() {
    init();

    future::block_on(async move {
        let worker_manager = WorkerManager::new();

        let worker = worker_manager
            .create_worker(WorkerSettings::default())
            .await
            .expect("Failed to create worker");

        let dump = worker.dump().await.expect("Failed to dump worker");

        assert!(dump.router_ids.is_empty());
        assert!(dump.webrtc_server_ids.is_empty());
        assert_eq!(
            dump.channel_message_handlers,
            WorkerDumpChannelMessageHandlers {
                channel_request_handlers: vec![],
                channel_notification_handlers: vec![],
            }
        );
    });
}

#[test]
fn drop_closes_worker() {
    init();

    future::block_on(async move {
        let worker_manager = WorkerManager::new();

        let worker = worker_manager
            .create_worker(WorkerSettings::default())
            .await
            .expect("Failed to create worker");

        let (mut close_tx, close_rx) = async_oneshot::oneshot::<()>();

        let _handler = worker.on_close(move || {
            let _ = close_tx.send(());
        });

        drop(worker);

        close_rx.await.expect("Failed to receive close event");
    });
}
