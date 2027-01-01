//! Callbacks of the "pause" and "resume" events.

#[cfg(test)]
mod tests;

use event_listener_primitives::{Bag, HandlerId};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;

type Callback = Arc<dyn Fn() + Send + Sync>;

/// Calls the callbacks in the order in which the state changes.
///
/// A request changes the state in the thread of the worker, but the callbacks are called by who
/// waits for the response, since they may wait for the worker. Who waits for the response of a later
/// request may be the first one that runs, so it also calls the callbacks of the previous changes.
///
/// Nobody waits for the callbacks that are running in other threads, since it could be a deadlock. So
/// callbacks called from several threads at once may overlap, and a request may complete while its
/// callbacks are running in the thread of a later one.
#[derive(Default)]
pub(crate) struct PauseEvents {
    pause: Bag<Callback>,
    resume: Bag<Callback>,
    changes: Arc<Mutex<Changes>>,
}

#[derive(Default)]
struct Changes {
    num_added: u64,
    /// Changes whose callbacks were not called yet: position and whether it became paused.
    pending: VecDeque<(u64, bool)>,
}

/// If it is dropped, because the request was cancelled, its callbacks are not called.
pub(crate) struct Change {
    position: u64,
    changes: Arc<Mutex<Changes>>,
}

impl Drop for Change {
    fn drop(&mut self) {
        self.changes
            .lock()
            .pending
            .retain(|(position, _)| *position != self.position);
    }
}

impl PauseEvents {
    pub(crate) fn on_pause(&self, callback: Callback) -> HandlerId {
        self.pause.add(callback)
    }

    pub(crate) fn on_resume(&self, callback: Callback) -> HandlerId {
        self.resume.add(callback)
    }

    /// To be called when the state changes. It does not call any callback.
    pub(crate) fn add(&self, paused: bool) -> Change {
        let mut changes = self.changes.lock();

        changes.num_added += 1;

        let position = changes.num_added;

        changes.pending.push_back((position, paused));

        Change {
            position,
            changes: Arc::clone(&self.changes),
        }
    }

    /// Calls the callbacks of the previous changes, if nobody did it yet, and of the given one.
    pub(crate) fn emit(&self, change: Change) {
        while let Some(paused) = self.take_until(change.position) {
            if paused {
                self.pause.call_simple();
            } else {
                self.resume.call_simple();
            }
        }
    }

    fn take_until(&self, last_position: u64) -> Option<bool> {
        let mut changes = self.changes.lock();
        let (position, _) = changes.pending.front()?;

        if *position > last_position {
            return None;
        }

        changes.pending.pop_front().map(|(_, paused)| paused)
    }
}
