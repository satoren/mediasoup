//! Channel between the Worker and the Node or Rust library that owns it.
//!
//! The event loop takes messages from a [`WorkerInput`], given by the owner, while everyone writes
//! them to a shared [`ChannelSocket`].

mod input;
mod message;
mod methods;
mod producer;
mod registrator;
mod request;

pub use input::{Waker, WorkerInput};
pub use message::{InputMessage, Response, ResponseData, WorkerMessage};
pub(crate) use producer::ChannelSocket;
pub(crate) use registrator::{ChannelMessageRegistrator, HandlerId, Registration, RouterEntity};
pub(crate) use request::ChannelRequest;
