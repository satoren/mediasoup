//! The thread of a worker must terminate even if it is the one that drops the last reference to the
//! worker and to its manager, which waits for the threads of its workers. There is no counterpart
//! in Node, in which nothing is closed when it is not referenced anymore.

use futures_lite::future;
use mediasoup::prelude::*;
use parking_lot::Mutex;
use std::cell::RefCell;
use std::sync::{mpsc, Arc};
use std::time::Duration;

struct NotifyOnDrop(mpsc::Sender<()>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

thread_local! {
    static ON_EXIT: RefCell<Option<NotifyOnDrop>> = const { RefCell::new(None) };
}

struct Context {
    _worker: Worker,
    data_producer: DataProducer,
    data_consumer: DataConsumer,
    thread_exit: mpsc::Receiver<()>,
}

async fn create_context() -> Context {
    let (sender, thread_exit) = mpsc::channel();
    let sender = Mutex::new(sender);
    let mut settings = WorkerSettings::default();

    settings.thread_initializer = Some(Arc::new(move || {
        ON_EXIT.set(Some(NotifyOnDrop(sender.lock().clone())));
    }));

    let worker = WorkerManager::new()
        .create_worker(settings)
        .await
        .expect("Failed to create worker");
    let transport = worker
        .create_router(RouterOptions::default())
        .await
        .expect("Failed to create router")
        .create_direct_transport(DirectTransportOptions::default())
        .await
        .expect("Failed to create transport");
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
        data_producer,
        data_consumer,
        thread_exit,
    }
}

fn assert_thread_terminates(thread_exit: &mpsc::Receiver<()>) {
    thread_exit
        .recv_timeout(Duration::from_secs(10))
        .expect("The thread of the worker did not terminate");
}

#[test]
fn everything_can_be_dropped_in_a_callback() {
    let Context {
        _worker,
        data_producer,
        data_consumer,
        thread_exit,
    } = future::block_on(create_context());
    let everything = Arc::new(Mutex::new(None));
    let mut everything_guard = everything.lock();

    data_consumer
        .on_message({
            let everything = Arc::clone(&everything);

            move |_, _| {
                let everything = everything.lock().take();

                drop(everything);
            }
        })
        .detach();

    let DataProducer::Direct(direct_data_producer) = &data_producer else {
        unreachable!();
    };

    direct_data_producer
        .send(&b"foo"[..], None, None, None, None)
        .expect("Failed to send message");

    *everything_guard = Some((_worker, data_producer, data_consumer));
    drop(everything_guard);

    assert_thread_terminates(&thread_exit);
}

#[test]
fn everything_can_be_dropped_after_cancelling_a_request() {
    // What happens depends on whether the worker already took the request.
    for _ in 0..20 {
        let context = future::block_on(create_context());

        future::block_on(async {
            let mut pause = Box::pin(context.data_producer.pause());

            assert!(future::poll_once(&mut pause).await.is_none());
        });

        let Context {
            _worker,
            data_producer,
            data_consumer,
            thread_exit,
        } = context;

        drop((_worker, data_producer, data_consumer));

        assert_thread_terminates(&thread_exit);
    }
}
