//! Links between Workers that run in different threads of the same process.
//!
//! They let the media of a Router go to Transports handled by other threads. Each end of a link is a
//! Transport, and what is sent through it is moved to the thread of the other end. Nothing else is
//! shared between threads.

use crate::rtc::keys::{RouterKey, TransportKey};
use mio::{Registry, Token, Waker};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::{io, mem};

/// Packets waiting to be handled by a thread are dropped beyond it.
const MAX_QUEUED_LEN: usize = 16 * 1024 * 1024;

/// Identifies both ends of a link, which must be in different threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct LinkId(pub(crate) u64);

/// RTP or RTCP packet.
struct Message {
    link_id: LinkId,
    data: Vec<u8>,
}

#[derive(Default)]
struct Queue {
    messages: Vec<Message>,
    len: usize,
}

/// What other threads send to the one that owns it.
pub(crate) struct Inbox {
    queue: Mutex<Queue>,
    waker: Waker,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        // NOTE: It is always consistent, even if a thread panicked.
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns how many messages were dropped.
    fn push(&self, messages: &mut Vec<Message>) -> usize {
        let mut dropped = 0;
        let must_wake = {
            let mut queue = self.lock();
            let was_empty = queue.messages.is_empty();

            for message in messages.drain(..) {
                if queue.len + message.data.len() > MAX_QUEUED_LEN {
                    dropped += 1;
                } else {
                    queue.len += message.data.len();
                    queue.messages.push(message);
                }
            }

            was_empty && !queue.messages.is_empty()
        };

        // Otherwise it was already told and it has not taken them yet.
        if must_wake {
            // NOTE: It just fails if the system has no resources. Nothing can be done about it.
            let _ = self.waker.wake();
        }

        dropped
    }

    fn take(&self) -> Vec<Message> {
        mem::take(&mut *self.lock()).messages
    }
}

/// Ends of links that belong to a thread.
#[derive(Default)]
pub(crate) struct Links {
    /// `None` if there are no other threads.
    inbox: OnceCell<Arc<Inbox>>,
    ends: RefCell<HashMap<LinkId, (RouterKey, TransportKey)>>,
    /// What is being sent to each other thread.
    outboxes: RefCell<Vec<(Arc<Inbox>, Vec<Message>)>>,
    dropped: Cell<usize>,
}

impl Links {
    /// Returns what others need in order to send to this thread. `token` tells the event loop that
    /// [`Links::receive()`] must be called.
    #[cfg_attr(not(test), expect(dead_code, reason = "threads are not created yet"))]
    pub(crate) fn open(&self, registry: &Registry, token: Token) -> io::Result<Arc<Inbox>> {
        let inbox = Arc::new(Inbox {
            queue: Mutex::default(),
            waker: Waker::new(registry, token)?,
        });

        self.inbox
            .set(Arc::clone(&inbox))
            .map_err(|_| io::Error::from(io::ErrorKind::AlreadyExists))?;

        Ok(inbox)
    }

    /// Returns `false` if there is already one with the same id. It must never be replaced, since the
    /// media of a Router would go to other one.
    #[must_use]
    pub(crate) fn add_end(&self, id: LinkId, owner: (RouterKey, TransportKey)) -> bool {
        match self.ends.borrow_mut().entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(owner);

                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub(crate) fn remove_end(&self, id: LinkId) {
        self.ends.borrow_mut().remove(&id);
    }

    /// It is not sent until [`Links::flush()`] is called.
    pub(crate) fn send(&self, remote: &Arc<Inbox>, link_id: LinkId, data: Vec<u8>) {
        let mut outboxes = self.outboxes.borrow_mut();
        let message = Message { link_id, data };

        // NOTE: There are as many as threads.
        match outboxes
            .iter_mut()
            .find(|(inbox, _)| Arc::ptr_eq(inbox, remote))
        {
            Some((_, messages)) => messages.push(message),
            None => outboxes.push((Arc::clone(remote), vec![message])),
        }
    }

    pub(crate) fn flush(&self) {
        for (inbox, messages) in &mut *self.outboxes.borrow_mut() {
            if !messages.is_empty() {
                self.dropped.set(self.dropped.get() + inbox.push(messages));
            }
        }
    }

    /// Takes everything sent by other threads. The ones of links already closed are ignored.
    pub(crate) fn receive(&self, mut callback: impl FnMut((RouterKey, TransportKey), Vec<u8>)) {
        let Some(inbox) = self.inbox.get() else {
            return;
        };

        for Message { link_id, data } in inbox.take() {
            let owner = self.ends.borrow().get(&link_id).copied();

            if let Some(owner) = owner {
                callback(owner, data);
            }
        }
    }

    /// Packets not sent because the other thread was too busy.
    #[cfg(test)]
    pub(crate) fn dropped(&self) -> usize {
        self.dropped.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mio::{Events, Poll};
    use slotmap::KeyData;
    use std::time::Duration;

    const TOKEN: Token = Token(5);

    #[test]
    fn messages_go_to_their_end() {
        let mut poll = Poll::new().unwrap();
        let mut events = Events::with_capacity(4);
        let (sender, receiver) = (Links::default(), Links::default());
        let inbox = receiver.open(poll.registry(), TOKEN).unwrap();
        let owner = (
            RouterKey::from(KeyData::from_ffi(1)),
            TransportKey::from(KeyData::from_ffi(2)),
        );
        let received = || {
            let mut received = Vec::new();

            receiver.receive(|to, data| received.push((to, data)));
            received
        };

        assert!(receiver.open(poll.registry(), TOKEN).is_err());
        assert!(receiver.add_end(LinkId(1), owner));
        assert!(!receiver.add_end(LinkId(1), owner));
        sender.send(&inbox, LinkId(1), vec![1]);
        sender.send(&inbox, LinkId(2), vec![2]);
        sender.send(&inbox, LinkId(1), vec![3]);
        // Nothing is sent before.
        assert_eq!(received(), []);
        sender.flush();
        poll.poll(&mut events, Some(Duration::from_secs(10)))
            .unwrap();
        assert!(events.iter().any(|event| event.token() == TOKEN));
        assert_eq!(received(), [(owner, vec![1]), (owner, vec![3])]);

        receiver.remove_end(LinkId(1));
        sender.send(&inbox, LinkId(1), vec![4]);
        sender.flush();
        assert_eq!(received(), []);
    }

    #[test]
    fn queue_is_bounded() {
        let poll = Poll::new().unwrap();
        let (sender, receiver) = (Links::default(), Links::default());
        let inbox = receiver.open(poll.registry(), TOKEN).unwrap();

        for _ in 0..3 {
            sender.send(&inbox, LinkId(1), vec![0; MAX_QUEUED_LEN / 2]);
        }

        sender.flush();
        assert_eq!(sender.dropped(), 1);
        // There is room again.
        receiver.receive(|_, _| {});
        sender.send(&inbox, LinkId(1), vec![0; MAX_QUEUED_LEN]);
        sender.flush();
        assert_eq!(sender.dropped(), 1);
    }
}
