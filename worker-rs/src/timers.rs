//! Timers of the event loop.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::Hash;

/// Deadlines of a set of targets, at most one of each.
///
/// Targets are told when the time comes and then they must be scheduled again with whatever they
/// wait for next.
#[derive(Debug)]
pub(crate) struct Timers<T> {
    deadlines: HashMap<T, i64>,
    /// It may have entries not longer valid, which are those that do not match `deadlines`.
    queue: BinaryHeap<Reverse<(i64, T)>>,
}

impl<T> Default for Timers<T>
where
    T: Copy + Eq + Hash + Ord,
{
    fn default() -> Self {
        Self {
            deadlines: HashMap::new(),
            queue: BinaryHeap::new(),
        }
    }
}

impl<T> Timers<T>
where
    T: Copy + Eq + Hash + Ord,
{
    /// Replaces the deadline of the target, being `None` if it does not wait for anything.
    pub(crate) fn schedule(&mut self, target: T, deadline_us: Option<i64>) {
        let Some(deadline_us) = deadline_us else {
            self.deadlines.remove(&target);

            return;
        };

        if self.deadlines.insert(target, deadline_us) != Some(deadline_us) {
            self.queue.push(Reverse((deadline_us, target)));
        }

        // Deadlines that are continuously moved must not make it grow forever.
        if self.queue.len() > 64 + self.deadlines.len() * 4 {
            self.queue = self
                .deadlines
                .iter()
                .map(|(target, deadline_us)| Reverse((*deadline_us, *target)))
                .collect();
        }
    }

    pub(crate) fn next_deadline(&mut self) -> Option<i64> {
        while let Some(Reverse((deadline_us, target))) = self.queue.peek() {
            if self.deadlines.get(target) == Some(deadline_us) {
                return Some(*deadline_us);
            }

            self.queue.pop();
        }

        None
    }

    /// Takes the next target whose time has come.
    pub(crate) fn pop_expired(&mut self, now_us: i64) -> Option<T> {
        if self.next_deadline()? > now_us {
            return None;
        }

        let Reverse((_, target)) = self.queue.pop()?;

        self.deadlines.remove(&target);

        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_expire_in_order() {
        let mut timers = Timers::default();

        timers.schedule('a', Some(30));
        timers.schedule('b', Some(10));
        timers.schedule('c', Some(20));
        timers.schedule('d', Some(5));
        // Moved later, earlier and removed.
        timers.schedule('b', Some(25));
        timers.schedule('a', Some(15));
        timers.schedule('d', None);

        assert_eq!(timers.next_deadline(), Some(15));
        assert_eq!(timers.pop_expired(14), None);
        assert_eq!(timers.pop_expired(24), Some('a'));
        assert_eq!(timers.pop_expired(24), Some('c'));
        assert_eq!(timers.pop_expired(24), None);
        assert_eq!(timers.pop_expired(100), Some('b'));
        assert_eq!(timers.pop_expired(100), None);
        assert_eq!(timers.next_deadline(), None);
    }

    #[test]
    fn it_does_not_grow_when_deadlines_are_moved() {
        let mut timers = Timers::default();

        for deadline_us in 0..10000 {
            timers.schedule('a', Some(deadline_us));
        }

        assert!(timers.queue.len() < 100);
        assert_eq!(timers.next_deadline(), Some(9999));
        assert_eq!(timers.pop_expired(9999), Some('a'));
        assert_eq!(timers.pop_expired(9999), None);
    }
}
