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
#[derive(Default)]
pub(crate) struct PauseEvents {
    pause: Bag<Callback>,
    resume: Bag<Callback>,
    changes: Mutex<Changes>,
}

/// A change of the state, by its position among all of them.
#[derive(Copy, Clone)]
pub(crate) struct Change(u64);

#[derive(Default)]
struct Changes {
    num_added: u64,
    /// The callbacks of these first ones must be called.
    num_to_emit: u64,
    /// Whether it became paused or resumed in the last ones, whose callbacks were not called yet.
    pending: VecDeque<bool>,
    emitting: bool,
}

/// Lets others call callbacks when dropped, even if a callback panics.
struct EmittingGuard<'a>(&'a Mutex<Changes>);

impl Drop for EmittingGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().emitting = false;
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
        changes.pending.push_back(paused);

        Change(changes.num_added)
    }

    /// Calls the callbacks of the given change and of the previous ones, if not done yet.
    ///
    /// If other callbacks are running, in other thread or because one of them called this, they are
    /// left to who is calling those. Waiting for it could be a deadlock.
    pub(crate) fn emit(&self, Change(position): Change) {
        {
            let mut changes = self.changes.lock();

            changes.num_to_emit = changes.num_to_emit.max(position);
        }

        while let Some((paused, _guard)) = self.next() {
            if paused {
                self.pause.call_simple();
            } else {
                self.resume.call_simple();
            }
        }
    }

    fn next(&self) -> Option<(bool, EmittingGuard<'_>)> {
        let mut changes = self.changes.lock();
        let num_emitted = changes.num_added - changes.pending.len() as u64;

        if changes.emitting || num_emitted >= changes.num_to_emit {
            return None;
        }

        let paused = changes.pending.pop_front()?;

        changes.emitting = true;

        Some((paused, EmittingGuard(&self.changes)))
    }
}
