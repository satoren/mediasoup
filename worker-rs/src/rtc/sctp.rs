//! SCTP over DTLS or UDP (RFC 9260, RFC 3758, RFC 6525, RFC 8260 and RFC 9653).
//!
//! It is modelled on dcSCTP, as the C++ implementation is. An [`Association`] does not perform any
//! I/O nor read the clock:
//!
//! - `Association::new(SctpOptions, is_data_channel)`.
//! - `connect(now_us)`: call it once the Transport is ready for SCTP traffic, it does nothing if
//!   already called. Received data starts the association too.
//! - `receive(&[u8], now_us)`: a packet from the peer.
//! - `next_timeout()` and `handle_timeout(now_us)`.
//! - `send_message(Message, &SendMessageOptions, now_us)` and `send_many_messages()`, that return
//!   `SendMessageStatus`.
//! - `reset_streams(&[u16], now_us)`, that returns `ResetStreamsStatus`.
//! - `close()` sends an ABORT (this is what Transports use) and `shutdown(now_us)` closes it
//!   gracefully.
//! - `poll_transmit()`: packets to be sent.
//! - `poll_event()`: every [`AssociationEvent`].
//! - `association_state()`, `metrics()`, `is_data_channel()`, `negotiated_max_outbound_streams()`,
//!   `negotiated_max_inbound_streams()`, `total_buffered_amount()`, `stream_buffered_amount()`,
//!   `stream_buffered_amount_low_threshold()`, `set_stream_buffered_amount_low_threshold()`,
//!   `stream_priority()`, `set_stream_priority()` and `set_max_send_message_size()`.
//! - `to_fbs()`, `negotiated_capabilities_to_fbs()` and `AssociationState::to_fbs()`.
//!
//! `poll_transmit()` and `poll_event()` must be drained after calling anything that changes the
//! association, including `close()`. There are no more events after `Closed` or `Failed` except
//! errors, and the association cannot be used again.

mod association;
mod options;
mod packet;
mod rx;
mod timer;
mod tx;
mod types;

// NOTE: Remove it once Transports use them.
#[allow(unused_imports)]
pub(crate) use {
    association::Association,
    options::{SctpOptions, SendMessageOptions},
    packet::is_sctp,
    types::{
        AssociationEvent, AssociationMetrics, AssociationState, ErrorKind, Message,
        ResetStreamsStatus, SctpImplementation, SctpStreamParameters, SendMessageStatus,
        ZeroChecksumMethod,
    },
};

type Events = std::collections::VecDeque<AssociationEvent>;
