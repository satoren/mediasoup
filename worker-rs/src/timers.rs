//! Timers of the event loop.

use rustc_hash::FxHashMap;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::hash::Hash;

#[derive(Debug, Clone, Copy)]
struct Deadline {
    deadline_us: i64,
    /// Time of its valid entry in the queue, which is not later than the deadline. It avoids queueing
    /// deadlines that are continuously postponed.
    queued_us: i64,
}

/// Deadlines of a set of targets, at most one of each.
///
/// Targets are told when the time comes and then they must be scheduled again with whatever they
/// wait for next.
///
/// NOTE: Each packet sent schedules something, so targets are hashed in a fast way that is not safe against
/// collisions made on purpose. They must be given by the Worker rather than by the network.
#[derive(Debug)]
pub(crate) struct Timers<T> {
    deadlines: FxHashMap<T, Deadline>,
    /// It may have entries no longer valid, which are those that do not match `deadlines`.
    queue: BinaryHeap<Reverse<(i64, T)>>,
}

impl<T: Ord> Default for Timers<T> {
    fn default() -> Self {
        Self {
            deadlines: FxHashMap::default(),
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

        match self.deadlines.get_mut(&target) {
            Some(deadline) if deadline.queued_us <= deadline_us => {
                deadline.deadline_us = deadline_us;
            }
            _ => self.enqueue(target, deadline_us),
        }

        // Entries no longer valid must not accumulate.
        if self.queue.len() > 64 + self.deadlines.len() * 4 {
            self.queue = self
                .deadlines
                .iter()
                .map(|(target, deadline)| Reverse((deadline.queued_us, *target)))
                .collect();
        }
    }

    fn enqueue(&mut self, target: T, deadline_us: i64) {
        self.deadlines.insert(
            target,
            Deadline {
                deadline_us,
                queued_us: deadline_us,
            },
        );
        self.queue.push(Reverse((deadline_us, target)));
    }

    pub(crate) fn next_deadline(&mut self) -> Option<i64> {
        while let Some(Reverse((queued_us, target))) = self.queue.peek().copied() {
            match self.deadlines.get(&target) {
                Some(deadline) if deadline.queued_us == queued_us => {
                    if deadline.deadline_us == queued_us {
                        return Some(queued_us);
                    }

                    let deadline_us = deadline.deadline_us;

                    self.queue.pop();
                    self.enqueue(target, deadline_us);
                }
                _ => {
                    self.queue.pop();
                }
            }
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
    fn removed_targets_can_be_scheduled_again() {
        let mut timers = Timers::default();

        timers.schedule('a', Some(10));
        timers.schedule('a', None);
        timers.schedule('a', Some(20));
        assert_eq!(timers.next_deadline(), Some(20));
        assert_eq!(timers.pop_expired(20), Some('a'));
        assert_eq!(timers.pop_expired(20), None);
    }

    #[test]
    fn it_does_not_grow_when_deadlines_are_moved() {
        let mut timers = Timers::default();

        for deadline_us in 0..10000 {
            timers.schedule('a', Some(deadline_us));
            timers.schedule('b', Some(10000 - deadline_us));
        }

        assert!(timers.queue.len() < 100);
        assert_eq!(timers.pop_expired(9999), Some('b'));
        assert_eq!(timers.pop_expired(9998), None);
        assert_eq!(timers.pop_expired(9999), Some('a'));
        assert_eq!(timers.pop_expired(9999), None);
    }
}
