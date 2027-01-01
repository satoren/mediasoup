//! A pipe transport represents a network path through which RTP, RTCP (optionally secured with
//! SRTP) and SCTP (DataChannel) is transmitted. Pipe transports are intended to
//! intercommunicate two [`Router`] instances collocated on the same host or
//! on separate hosts.
//!
//! # Notes on usage
//! When calling [`PipeTransport::consume`], all RTP streams
//! of the [`Producer`] are transmitted verbatim (in contrast to what
//! happens in [`WebRtcTransport`](crate::webrtc_transport::WebRtcTransport) and
//! [`PlainTransport`](crate::plain_transport::PlainTransport) in which a single and continuous RTP
//! stream is sent to the consuming endpoint).
//!
//! [`Producer`]: crate::producer::Producer

#[cfg(test)]
mod tests;

use crate::channel::{expect_response, Channel};
use crate::consumer::Consumer;
use crate::router::Router;
use crate::transport::{
    Inner, InnerOptions, SctpData, Transport, TransportGeneric, TransportImpl, TransportState,
};
use async_executor::Executor;
use async_trait::async_trait;
use event_listener_primitives::HandlerId;
use log::debug;
use mediasoup_worker::protocol::*;
use mediasoup_worker::types::{
    AppData, ConsumeError, ConsumerOptions, PipeConsumerOptions, PipeTransportDump,
    PipeTransportRemoteParameters, RequestError, RtpCapabilities, SctpNegotiatedCapabilities,
    SctpParameters, SctpState, SrtpParameters, TransportId, TransportTuple, TransportType,
};
use parking_lot::Mutex;
use std::fmt;
use std::sync::{Arc, Weak};

/// Data of the transport, as received when it was created and updated later.
pub(crate) struct State {
    tuple: Mutex<TransportTuple>,
    rtx: bool,
    srtp_parameters: Mutex<Option<SrtpParameters>>,
}

impl TransportState for State {
    const TYPE: TransportType = TransportType::Pipe;

    fn handle_notification(&self, _notification: &WorkerNotification) -> bool {
        false
    }
}

/// A pipe transport represents a network path through which RTP, RTCP (optionally secured with
/// SRTP) and SCTP (DataChannel) is transmitted. Pipe transports are intended to intercommunicate
/// two [`Router`] instances collocated on the same host or on separate hosts.
///
/// # Notes on usage
/// When calling [`PipeTransport::consume`], all RTP streams of the [`Producer`] are transmitted
/// verbatim (in contrast to what happens in [`WebRtcTransport`](crate::webrtc_transport::WebRtcTransport)
/// and [`PlainTransport`](crate::plain_transport::PlainTransport) in which a single and continuous
/// RTP stream is sent to the consuming endpoint).
///
/// [`Producer`]: crate::producer::Producer
#[derive(Clone)]
#[must_use = "Transport will be closed on drop, make sure to keep it around for as long as needed"]
pub struct PipeTransport {
    inner: Arc<Inner<State>>,
}

impl fmt::Debug for PipeTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt("PipeTransport", f)
    }
}

#[async_trait]
impl TransportGeneric for PipeTransport {
    type Dump = PipeTransportDump;
    #[doc(hidden)]
    async fn dump(&self) -> Result<Self::Dump, RequestError> {
        debug!("dump()");

        let ResponseData::PipeTransportDump(dump) = self.dump_impl().await? else {
            panic!("Wrong message from worker [method:dump]");
        };

        Ok(*dump)
    }
}

impl TransportImpl for PipeTransport {
    type State = State;

    fn inner(&self) -> &Arc<Inner<State>> {
        &self.inner
    }
}

impl PipeTransport {
    pub(crate) fn new(
        id: TransportId,
        executor: Arc<Executor<'static>>,
        channel: Channel,
        dump: PipeTransportDump,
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
            sctp: SctpData::new(dump.base.sctp_parameters, dump.base.sctp_state),
            state: State {
                tuple: Mutex::new(dump.tuple),
                rtx: dump.rtx,
                srtp_parameters: Mutex::new(dump.srtp_parameters),
            },
        });

        Self { inner }
    }

    /// Create a pipe Consumer.
    ///
    /// Transport will be kept alive as long as at least one consumer instance is alive.
    pub async fn consume(
        &self,
        pipe_consumer_options: PipeConsumerOptions,
    ) -> Result<Consumer, ConsumeError> {
        debug!("consume()");

        let PipeConsumerOptions {
            producer_id,
            app_data,
            ..
        } = pipe_consumer_options;

        let mut consumer_options = ConsumerOptions::new(producer_id, RtpCapabilities::default());

        consumer_options.app_data = app_data;

        self.consume_impl(consumer_options, self.inner.shared.state.rtx)
            .await
    }

    /// Provide the [`PipeTransport`] with remote parameters.
    pub async fn connect(
        &self,
        remote_parameters: PipeTransportRemoteParameters,
    ) -> Result<(), RequestError> {
        debug!("connect()");

        let shared = Arc::clone(&self.inner.shared);

        self.inner
            .channel
            .request_updating(
                RequestBody::PipeTransportConnect(PipeTransportConnectRequest {
                    ip: remote_parameters.ip.to_string(),
                    port: remote_parameters.port,
                    srtp_parameters: remote_parameters.srtp_parameters,
                }),
                self.id(),
                move |response| {
                    *shared.state.tuple.lock() = expect_response!(
                        response,
                        ResponseData::PipeTransportConnect { tuple } => tuple.clone()
                    );
                },
            )
            .await
    }

    /// Set maximum incoming bitrate for media streams sent by the remote endpoint over this
    /// transport.
    pub async fn set_max_incoming_bitrate(&self, bitrate: u64) -> Result<(), RequestError> {
        debug!("set_max_incoming_bitrate() [bitrate:{}]", bitrate);

        self.set_max_incoming_bitrate_impl(bitrate).await
    }

    /// Set maximum outgoing bitrate for media streams sent to the remote endpoint over this
    /// transport.
    pub async fn set_max_outgoing_bitrate(&self, bitrate: u64) -> Result<(), RequestError> {
        debug!("set_max_outgoing_bitrate() [bitrate:{}]", bitrate);

        self.set_max_outgoing_bitrate_impl(bitrate).await
    }

    /// Set minimum outgoing bitrate for media streams sent to the remote endpoint over this
    /// transport.
    pub async fn set_min_outgoing_bitrate(&self, bitrate: u64) -> Result<(), RequestError> {
        debug!("set_min_outgoing_bitrate() [bitrate:{}]", bitrate);

        self.set_min_outgoing_bitrate_impl(bitrate).await
    }

    /// The transport tuple. It refers to both RTP and RTCP since pipe transports use RTCP-mux by
    /// design.
    ///
    /// # Notes on usage
    /// * Once the pipe transport is created, `transport.tuple()` will contain information about
    ///   its `local_address`, `local_port` and `protocol`.
    /// * Information about `remote_ip` and `remote_port` will be set after calling `connect()`
    ///   method.
    #[must_use]
    pub fn tuple(&self) -> TransportTuple {
        self.inner.shared.state.tuple.lock().clone()
    }

    /// Local SCTP parameters. Or `None` if SCTP is not enabled.
    #[must_use]
    pub fn sctp_parameters(&self) -> Option<SctpParameters> {
        self.inner.shared.sctp.parameters
    }

    /// Current SCTP state. Or `None` if SCTP is not enabled.
    #[must_use]
    pub fn sctp_state(&self) -> Option<SctpState> {
        *self.inner.shared.sctp.state.lock()
    }

    /// SCTP negotiated capabilities. Or `None` if SCTP is not connected.
    #[must_use]
    pub fn sctp_negotiated_capabilities(&self) -> Option<SctpNegotiatedCapabilities> {
        *self.inner.shared.sctp.negotiated_capabilities.lock()
    }

    /// Local SRTP parameters representing the crypto suite and key material used to encrypt sending
    /// RTP and SRTP. Those parameters must be given to the paired `PipeTransport` in the
    /// `connect()` method.
    #[must_use]
    pub fn srtp_parameters(&self) -> Option<SrtpParameters> {
        self.inner.shared.state.srtp_parameters.lock().clone()
    }

    /// Callback is called when the transport SCTP state changes.
    pub fn on_sctp_state_change<F: Fn(SctpState) + Send + Sync + 'static>(
        &self,
        callback: F,
    ) -> HandlerId {
        self.inner
            .shared
            .handlers
            .sctp_state_change
            .add(Arc::new(callback))
    }

    /// Downgrade `PipeTransport` to [`WeakPipeTransport`] instance.
    #[must_use]
    pub fn downgrade(&self) -> WeakPipeTransport {
        WeakPipeTransport {
            inner: Arc::downgrade(&self.inner),
        }
    }

    /// Closes the PipeTransport, so that the Router closes the other PipeTransport of the pair
    /// when one of them is closed.
    pub(crate) fn close(&self) {
        self.inner.close(true);
    }
}

/// [`WeakPipeTransport`] doesn't own pipe transport instance on mediasoup-worker and will not
/// prevent one from being destroyed once last instance of regular [`PipeTransport`] is dropped.
///
/// [`WeakPipeTransport`] vs [`PipeTransport`] is similar to [`Weak`] vs [`Arc`].
#[derive(Clone)]
pub struct WeakPipeTransport {
    inner: Weak<Inner<State>>,
}

impl fmt::Debug for WeakPipeTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakPipeTransport").finish()
    }
}

impl WeakPipeTransport {
    /// Attempts to upgrade `WeakPipeTransport` to [`PipeTransport`] if last instance of one
    /// wasn't dropped yet.
    #[must_use]
    pub fn upgrade(&self) -> Option<PipeTransport> {
        let inner = self.inner.upgrade()?;

        Some(PipeTransport { inner })
    }
}
