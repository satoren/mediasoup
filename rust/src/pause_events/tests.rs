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
    pause_events.emit(pause);

    assert_eq!(*events.lock(), ["pause", "resume"]);
}

#[test]
fn changes_in_a_callback() {
    let (pause_events, events) = create();

    pause_events
        .on_pause({
            let pause_events = Arc::downgrade(&pause_events);
            let events = Arc::clone(&events);

            Arc::new(move || {
                let pause_events = pause_events.upgrade().unwrap();

                pause_events.emit(pause_events.add(false));
                events.lock().push("end of pause");
            })
        })
        .detach();

    pause_events.emit(pause_events.add(true));

    // Callbacks of the same event have no order.
    let events = events.lock();

    assert_eq!(events.len(), 3);
    assert_eq!(events[2], "resume");
}

/// The changes left to who calls the callback that panics are not lost.
#[test]
fn panic_in_a_callback() {
    let (pause_events, events) = create();

    pause_events
        .on_pause({
            let pause_events = Arc::downgrade(&pause_events);

            Arc::new(move || {
                let pause_events = pause_events.upgrade().unwrap();

                pause_events.emit(pause_events.add(false));
                panic!("expected by the test");
            })
        })
        .detach();

    let pause = pause_events.add(true);

    panic::catch_unwind(AssertUnwindSafe(|| pause_events.emit(pause))).unwrap_err();

    assert_eq!(events.lock().last(), Some(&"resume"));

    pause_events.emit(pause_events.add(false));

    assert_eq!(
        events
            .lock()
            .iter()
            .filter(|event| **event == "resume")
            .count(),
        2
    );
}

#[test]
fn many_threads() {
    const NUM_CHANGES: usize = 30_000;
    const NUM_THREADS: usize = 3;

    let (pause_events, events) = create();
    let changes: Vec<_> = (0..NUM_CHANGES)
        .map(|i| pause_events.add(i % 2 == 0))
        .collect();
    let barrier = Barrier::new(NUM_THREADS);

    thread::scope(|scope| {
        for i in 0..NUM_THREADS {
            let (pause_events, changes, barrier) = (&pause_events, &changes, &barrier);

            scope.spawn(move || {
                barrier.wait();

                for change in changes.iter().skip(i).step_by(NUM_THREADS) {
                    pause_events.emit(*change);
                }
            });
        }
    });

    let events = events.lock();

    assert_eq!(events.len(), NUM_CHANGES);
    assert!(events
        .iter()
        .enumerate()
        .all(|(i, event)| *event == ["pause", "resume"][i % 2]));
}
