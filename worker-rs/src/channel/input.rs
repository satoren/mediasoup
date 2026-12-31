use crate::protocol::OwnerMessage;
use std::sync::{Arc, Weak};

/// Messages for a Worker, given by its owner.
pub trait WorkerInput {
    /// Takes the next message, if any. It is called when the Worker starts and every time that
    /// `waker` is woken, until there are no more messages. The Worker may do other things between
    /// two calls.
    fn next(&mut self, waker: &Waker) -> Option<OwnerMessage>;
}

/// Lets the owner of a Worker tell it, from any thread, that there are messages for it.
#[derive(Debug, Clone)]
pub struct Waker(Weak<mio::Waker>);

impl Waker {
    pub(crate) fn new(waker: &Arc<mio::Waker>) -> Self {
        Self(Arc::downgrade(waker))
    }

    /// Returns `false` if the Worker already terminated.
    pub fn wake(&self) -> bool {
        self.0.upgrade().is_some_and(|waker| waker.wake().is_ok())
    }
}
