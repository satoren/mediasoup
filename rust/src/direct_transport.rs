//! A direct transport represents a direct connection between the mediasoup Rust process and a
//! [`Router`] instance in a mediasoup-worker thread.
//!
//! A direct transport can be used to directly send and receive data messages from/to Rust by
//! means of [`DataProducer`]s and [`DataConsumer`]s of type `Direct` created on a direct
//! transport.
//! Direct messages sent by a [`DataProducer`] in a direct
//! transport can be consumed by endpoints connected through a SCTP capable transport
//! ([`WebRtcTransport`](crate::webrtc_transport::WebRtcTransport),
//! [`PlainTransport`](crate::plain_transport::PlainTransport),
//! [`PipeTransport`](crate::pipe_transport::PipeTransport) and also by the Rust application by
//! means of a [`DataConsumer`] created on a [`DirectTransport`] (and vice-versa: messages sent
//! over SCTP/DataChannel can be consumed by the Rust application by means of a [`DataConsumer`]
//! created on a [`DirectTransport`]).
//!
//! A direct transport can also be used to inject and directly consume RTP and RTCP packets in
//! Rust by using the [`DirectProducer::send`](crate::producer::DirectProducer::send) and
//! [`Consumer::on_rtp`](crate::consumer::Consumer::on_rtp) API (plus
//! [`DirectTransport::send_rtcp`] and [`DirectTransport::on_rtcp`] API).
//!
//! [`DataProducer`]: crate::data_producer::DataProducer
//! [`DataConsumer`]: crate::data_consumer::DataConsumer

#[cfg(test)]
mod tests;

use crate::channel::Channel;
use crate::consumer::Consumer;
use crate::router::Router;
use crate::transport::{
    Inner, InnerOptions, SctpData, Transport, TransportGeneric, TransportImpl, TransportState,
};
use async_executor::Executor;
use async_trait::async_trait;
use event_listener_primitives::{Bag, HandlerId};
use log::debug;
use mediasoup_worker::protocol::*;
use mediasoup_worker::types::{
    AppData, ConsumeError, ConsumerOptions, DirectTransportDump, NotificationError, RequestError,
    TransportId, TransportType,
};
use std::fmt;
use std::sync::{Arc, Weak};

type RtcpCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;

#[derive(Default)]
pub(crate) struct State {
    on_rtcp: Bag<RtcpCallback>,
}

impl TransportState for State {
    const TYPE: TransportType = TransportType::Direct;

    fn handle_notification(&self, notification: &WorkerNotification) -> bool {
        match notification {
            WorkerNotification::DirectTransportRtcp { data } => {
                self.on_rtcp.call(|callback| {
                    callback(data);
                });

                true
            }
            _ => false,
        }
    }
}

/// A direct transport represents a direct connection between the mediasoup Rust process and a
/// [`Router`] instance in a mediasoup-worker thread.
///
/// A direct transport can be used to directly send and receive data messages from/to Rust by means
/// of [`DataProducer`]s and [`DataConsumer`]s of type `Direct` created on a direct transport.
/// Direct messages sent by a [`DataProducer`] in a direct transport can be consumed by endpoints
/// connected through a SCTP capable transport ([`WebRtcTransport`](crate::webrtc_transport::WebRtcTransport),
/// [`PlainTransport`](crate::plain_transport::PlainTransport), [`PipeTransport`](crate::pipe_transport::PipeTransport)
/// and also by the Rust application by means of a [`DataConsumer`] created on a [`DirectTransport`]
/// (and vice-versa: messages sent over SCTP/DataChannel can be consumed by the Rust application by
/// means of a [`DataConsumer`] created on a [`DirectTransport`]).
///
/// A direct transport can also be used to inject and directly consume RTP and RTCP packets in Rust
/// by using the [`DirectProducer::send`](crate::producer::DirectProducer::send) and
/// [`Consumer::on_rtp`] API (plus [`DirectTransport::send_rtcp`] and [`DirectTransport::on_rtcp`]
/// API).
///
/// [`DataProducer`]: crate::data_producer::DataProducer
/// [`DataConsumer`]: crate::data_consumer::DataConsumer
#[derive(Clone)]
#[must_use = "Transport will be closed on drop, make sure to keep it around for as long as needed"]
pub struct DirectTransport {
    inner: Arc<Inner<State>>,
}

impl fmt::Debug for DirectTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt("DirectTransport", f)
    }
}

#[async_trait]
impl TransportGeneric for DirectTransport {
    type Dump = DirectTransportDump;
    /// Dump Transport.
    #[doc(hidden)]
    async fn dump(&self) -> Result<Self::Dump, RequestError> {
        debug!("dump()");

        let ResponseData::DirectTransportDump(dump) = self.dump_impl().await? else {
            panic!("Wrong message from worker [method:dump]");
        };

        Ok(*dump)
    }
}

impl TransportImpl for DirectTransport {
    type State = State;

    fn inner(&self) -> &Arc<Inner<State>> {
        &self.inner
    }
}

impl DirectTransport {
    pub(crate) fn new(
        id: TransportId,
        executor: Arc<Executor<'static>>,
        channel: Channel,
        app_data: AppData,
        router: Router,
    ) -> Self {
        let inner = Inner::new(InnerOptions {
            id,
            executor,
            channel,
            enable_bwe: false,
            app_data,
            webrtc_server: None,
            router,
            sctp: SctpData::new(None, None),
            state: State::default(),
        });

        Self { inner }
    }

    /// Instructs the router to send audio or video RTP (or SRTP depending on the transport).
    /// This is the way to extract media from mediasoup.
    ///
    /// Transport will be kept alive as long as at least one consumer instance is alive.
    ///
    /// # Notes on usage
    /// Check the [RTP Parameters and Capabilities](https://mediasoup.org/documentation/v3/mediasoup/rtp-parameters-and-capabilities/)
    /// section for more details (TypeScript-oriented, but concepts apply here as well).
    ///
    /// When creating a consumer it's recommended to set [`ConsumerOptions::paused`] to `true`, then
    /// transmit the consumer parameters to the consuming endpoint and, once the consuming endpoint
    /// has created its local side consumer, unpause the server side consumer using the
    /// [`Consumer::resume()`] method.
    ///
    /// Reasons for create the server side consumer in `paused` mode:
    /// * If the remote endpoint is a WebRTC browser or application and it receives a RTP packet of
    ///   the new consumer before the remote [`RTCPeerConnection`](https://developer.mozilla.org/en-US/docs/Web/API/RTCPeerConnection)
    ///   is ready to process it (this is, before the remote consumer is created in the remote
    ///   endpoint) it may happen that the `RTCPeerConnection` will wrongly associate the SSRC of
    ///   the received packet to an already existing SDP `m=` section, so the imminent creation of
    ///   the new consumer and its associated `m=` section will fail.
    ///   * Related [issue](https://github.com/versatica/libmediasoupclient/issues/57).
    /// * Also, when creating a video consumer, this is an optimization to make it possible for the
    ///   consuming endpoint to render the video as far as possible. If the server side consumer was
    ///   created with `paused: false`, mediasoup will immediately request a key frame to the
    ///   producer and that key frame may reach the consuming endpoint even before it's ready to
    ///   consume it, generating "black" video until the device requests a keyframe by itself.
    pub async fn consume(
        &self,
        consumer_options: ConsumerOptions,
    ) -> Result<Consumer, ConsumeError> {
        debug!("consume()");

        self.consume_impl(consumer_options, /* rtx */ false).await
    }

    /// Send a RTCP packet from the Rust process.
    ///
    /// * `rtcp_packet` - Bytes containing a valid RTCP packet (can be a compound packet).
    pub fn send_rtcp(&self, rtcp_packet: Vec<u8>) -> Result<(), NotificationError> {
        self.inner.channel.notify(
            OwnerNotification::TransportSendRtcp { data: rtcp_packet },
            self.id(),
        )
    }

    /// Callback is called when the direct transport receives a RTCP packet from its router.
    pub fn on_rtcp<F: Fn(&[u8]) + Send + Sync + 'static>(&self, callback: F) -> HandlerId {
        self.inner.shared.state.on_rtcp.add(Arc::new(callback))
    }

    /// Downgrade `DirectTransport` to [`WeakDirectTransport`] instance.
    #[must_use]
    pub fn downgrade(&self) -> WeakDirectTransport {
        WeakDirectTransport {
            inner: Arc::downgrade(&self.inner),
        }
    }

    #[cfg(test)]
    pub(crate) fn close(&self) {
        self.inner.close(true);
    }
}

/// [`WeakDirectTransport`] doesn't own direct transport instance on mediasoup-worker and will not
/// prevent one from being destroyed once last instance of regular [`DirectTransport`] is dropped.
///
/// [`WeakDirectTransport`] vs [`DirectTransport`] is similar to [`Weak`] vs [`Arc`].
#[derive(Clone)]
pub struct WeakDirectTransport {
    inner: Weak<Inner<State>>,
}

impl fmt::Debug for WeakDirectTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakDirectTransport").finish()
    }
}

impl WeakDirectTransport {
    /// Attempts to upgrade `WeakDirectTransport` to [`DirectTransport`] if last instance of one
    /// wasn't dropped yet.
    #[must_use]
    pub fn upgrade(&self) -> Option<DirectTransport> {
        let inner = self.inner.upgrade()?;

        Some(DirectTransport { inner })
    }
}
