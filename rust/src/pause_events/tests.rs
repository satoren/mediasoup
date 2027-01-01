use super::*;
use std::sync::Barrier;
use std::thread;

type Events = Arc<Mutex<Vec<&'static str>>>;

fn create() -> (Arc<PauseEvents>, Events) {
    let pause_events = Arc::new(PauseEvents::default());
    let events = Events::default();

    for (event, on_event) in [
        (
            "pause",
            PauseEvents::on_pause as fn(&PauseEvents, Callback) -> HandlerId,
        ),
        ("resume", PauseEvents::on_resume),
    ] {
        let events = Arc::clone(&events);

        on_event(&pause_events, Arc::new(move || events.lock().push(event))).detach();
    }

    (pause_events, events)
}

#[test]
fn later_changes_are_left_to_who_made_them() {
    let (pause_events, events) = create();
    let pause = pause_events.add(true);
    let resume = pause_events.add(false);

    pause_events.emit(pause);

    assert_eq!(*events.lock(), ["pause"]);

    pause_events.emit(resume);

    assert_eq!(*events.lock(), ["pause", "resume"]);
}

#[test]
fn previous_changes_are_emitted_first() {
    let (pause_events, events) = create();
    let pause = pause_events.add(true);
    let resume = pause_events.add(false);

    pause_events.emit(resume);

    assert_eq!(*events.lock(), ["pause", "resume"]);

    pause_events.emit(pause);

    assert_eq!(events.lock().len(), 2);
}

#[test]
fn dropped_changes_are_not_emitted() {
    let (pause_events, events) = create();

    drop(pause_events.add(true));
    pause_events.emit(pause_events.add(false));

    assert_eq!(*events.lock(), ["resume"]);
}

#[test]
fn changes_in_a_callback_are_emitted_at_once() {
    let (pause_events, events) = create();

    pause_events
        .on_pause({
            let pause_events = Arc::downgrade(&pause_events);
            let events = Arc::clone(&events);

            Arc::new(move || {
                let pause_events = pause_events.upgrade().unwrap();

                pause_events.emit(pause_events.add(false));

                assert!(events.lock().contains(&"resume"));
            })
        })
        .detach();

    pause_events.emit(pause_events.add(true));

    assert_eq!(events.lock().len(), 2);
}

#[test]
fn changes_are_emitted_once_with_many_threads() {
    const NUM_CHANGES: usize = 3000;
    const NUM_THREADS: usize = 3;

    let (pause_events, events) = create();
    let mut changes: Vec<Vec<_>> = (0..NUM_THREADS).map(|_| Vec::new()).collect();

    for i in 0..NUM_CHANGES {
        changes[i % NUM_THREADS].push(pause_events.add(i % 2 == 0));
    }

    let barrier = Barrier::new(NUM_THREADS);

    thread::scope(|scope| {
        for changes in changes {
            scope.spawn(|| {
                barrier.wait();

                for change in changes {
                    pause_events.emit(change);
                }
            });
        }
    });

    let events = events.lock();

    assert_eq!(events.len(), NUM_CHANGES);
    assert_eq!(
        events.iter().filter(|event| **event == "pause").count(),
        NUM_CHANGES / 2
    );
}
