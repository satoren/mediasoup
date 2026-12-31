//! Channel between the Worker and the Node or Rust library that owns it.
//!
//! It is made of a [`ConsumerSocket`], owned by the event loop, from which messages are read, and
//! of a [`ChannelSocket`], shared by everyone, to which they are written.

mod consumer;
mod methods;
mod producer;
mod registrator;
mod request;

pub(crate) use consumer::{ConsumerSocket, ReadStatus};
pub(crate) use producer::ChannelSocket;
pub(crate) use registrator::{ChannelMessageRegistrator, HandlerId, Registration, RouterEntity};
pub(crate) use request::{ChannelRequest, Reply};

/// Maximum length of a message, including the 4 bytes of its size prefix.
const MESSAGE_MAX_LEN: usize = 8_388_608;
const SIZE_PREFIX_LEN: usize = 4;
