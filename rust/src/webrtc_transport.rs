//! A WebRTC transport represents a network path negotiated by both, a WebRTC endpoint and
//! mediasoup, via ICE and DTLS procedures. A WebRTC transport may be used to receive media, to
//! send media or to both receive and send. There is no limitation in mediasoup. However, due to
//! their design, mediasoup-client and libmediasoupclient require separate WebRTC transports for
//! sending and receiving.
//!
//! # Notes on usage
//! The WebRTC transport implementation of mediasoup is
//! [ICE Lite](https://tools.ietf.org/html/rfc5245#section-2.7), meaning that it does not
//! initiate ICE connections but expects ICE Binding Requests from endpoints.

#[cfg(test)]
mod tests;

use crate::channel::{expect_response, Channel};
use crate::consumer::Consumer;
use crate::router::Router;
use crate::transport::{
    Inner, InnerOptions, SctpData, Transport, TransportGeneric, TransportImpl, TransportState,
};
use crate::webrtc_server::WebRtcServer;
use async_executor::Executor;
use async_trait::async_trait;
use event_listener_primitives::{Bag, BagOnce, HandlerId};
use log::debug;
use mediasoup_worker::protocol::*;
use mediasoup_worker::types::{
    AppData, ConsumeError, ConsumerOptions, DtlsParameters, DtlsState, IceCandidate, IceParameters,
    IceRole, IceState, RequestError, SctpNegotiatedCapabilities, SctpParameters, SctpState,
    TransportId, TransportTuple, TransportType, WebRtcTransportDump,
    WebRtcTransportRemoteParameters,
};
use parking_lot::Mutex;
use std::fmt;
use std::sync::{Arc, Weak};

/// Data of the transport, as received when it was created and updated by later notifications.
pub(crate) struct State {
    ice_role: IceRole,
    ice_parameters: Mutex<IceParameters>,
    ice_candidates: Vec<IceCandidate>,
    ice_state: Mutex<IceState>,
    ice_selected_tuple: Mutex<Option<TransportTuple>>,
    dtls_parameters: Mutex<DtlsParameters>,
    dtls_state: Mutex<DtlsState>,
    dtls_remote_cert: Mutex<Option<String>>,
    handlers: Handlers,
}

#[derive(Default)]
#[allow(clippy::type_complexity)]
struct Handlers {
    ice_state_change: Bag<Arc<dyn Fn(IceState) + Send + Sync>>,
    ice_selected_tuple_change: Bag<Arc<dyn Fn(&TransportTuple) + Send + Sync>, TransportTuple>,
    dtls_state_change: Bag<Arc<dyn Fn(DtlsState) + Send + Sync>>,
    webrtc_server_close: BagOnce<Box<dyn FnOnce() + Send>>,
}

impl TransportState for State {
    const TYPE: TransportType = TransportType::WebRtc;

    fn handle_notification(&self, notification: &WorkerNotification) -> bool {
        match notification {
            WorkerNotification::WebRtcTransportIceStateChange { ice_state } => {
                *self.ice_state.lock() = *ice_state;

                self.handlers.ice_state_change.call(|callback| {
                    callback(*ice_state);
                });
            }
            WorkerNotification::WebRtcTransportIceSelectedTupleChange { tuple } => {
                self.ice_selected_tuple.lock().replace(tuple.clone());

                self.handlers.ice_selected_tuple_change.call_simple(tuple);
            }
            WorkerNotification::WebRtcTransportDtlsStateChange {
                dtls_state,
                remote_cert,
            } => {
                *self.dtls_state.lock() = *dtls_state;

                if *dtls_state == DtlsState::Connected {
                    self.dtls_remote_cert.lock().clone_from(remote_cert);
                }

                self.handlers.dtls_state_change.call(|callback| {
                    callback(*dtls_state);
                });
            }
            _ => return false,
        }

        true
    }

    fn handle_closed(&self) {
        *self.ice_state.lock() = IceState::Closed;
        self.ice_selected_tuple.lock().take();
        *self.dtls_state.lock() = DtlsState::Closed;
    }
}

/// A [`WebRtcTransport`] represents a network path negotiated by both, a WebRTC endpoint and
/// mediasoup, via ICE and DTLS procedures. A [`WebRtcTransport`] may be used to receive media, to
/// send media or to both receive and send. There is no limitation in mediasoup. However, due to
/// their design, mediasoup-client and libmediasoupclient require separate [`WebRtcTransport`]s for
/// sending and receiving.
///
/// # Notes on usage
/// The [`WebRtcTransport`] implementation of mediasoup is
/// [ICE Lite](https://tools.ietf.org/html/rfc5245#section-2.7), meaning that it does not initiate
/// ICE connections but expects ICE Binding Requests from endpoints.
#[derive(Clone)]
#[must_use = "Transport will be closed on drop, make sure to keep it around for as long as needed"]
pub struct WebRtcTransport {
    inner: Arc<Inner<State>>,
}

impl fmt::Debug for WebRtcTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt("WebRtcTransport", f)
    }
}

#[async_trait]
impl TransportGeneric for WebRtcTransport {
    type Dump = WebRtcTransportDump;

    #[doc(hidden)]
    async fn dump(&self) -> Result<Self::Dump, RequestError> {
        debug!("dump()");

        let ResponseData::WebRtcTransportDump(dump) = self.dump_impl().await? else {
            panic!("Wrong message from worker [method:dump]");
        };

        Ok(*dump)
    }
}

impl TransportImpl for WebRtcTransport {
    type State = State;

    fn inner(&self) -> &Arc<Inner<State>> {
        &self.inner
    }
}

impl WebRtcTransport {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: TransportId,
        executor: Arc<Executor<'static>>,
        channel: Channel,
        dump: WebRtcTransportDump,
        enable_bwe: bool,
        app_data: AppData,
        router: Router,
        webrtc_server: Option<WebRtcServer>,
    ) -> Self {
        let inner = Inner::new(InnerOptions {
            id,
            executor,
            channel,
            enable_bwe,
            app_data,
            webrtc_server,
            router,
            sctp: SctpData::new(dump.base.sctp_parameters, dump.base.sctp_state),
            state: State {
                ice_role: dump.ice_role,
                ice_parameters: Mutex::new(dump.ice_parameters),
                ice_candidates: dump.ice_candidates,
                ice_state: Mutex::new(dump.ice_state),
                ice_selected_tuple: Mutex::new(dump.ice_selected_tuple),
                dtls_parameters: Mutex::new(dump.dtls_parameters),
                dtls_state: Mutex::new(dump.dtls_state),
                dtls_remote_cert: Mutex::new(None),
                handlers: Handlers::default(),
            },
        });

        if let Some(webrtc_server) = &inner.webrtc_server {
            // NOTE: The callback is called in place if the WebRTC server is already closed.
            inner.keep_parent_close_handler(webrtc_server.on_children_close({
                let inner_weak = Arc::downgrade(&inner);

                move || {
                    if let Some(inner) = inner_weak.upgrade() {
                        inner.close_with_event(false, || {
                            inner
                                .shared
                                .state
                                .handlers
                                .webrtc_server_close
                                .call_simple();
                        });
                    }
                }
            }));
        }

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

    /// Provide the [`WebRtcTransport`] with remote parameters.
    ///
    /// # Example
    /// ```rust
    /// use mediasoup::prelude::*;
    ///
    /// # async fn f(
    /// #     webrtc_transport: WebRtcTransport,
    /// # ) -> Result<(), Box<dyn std::error::Error>> {
    /// webrtc_transport
    ///     .connect(WebRtcTransportRemoteParameters {
    ///         dtls_parameters: DtlsParameters {
    ///             role: Some(DtlsRole::Server),
    ///             fingerprints: vec![DtlsFingerprint {
    ///                 algorithm: DtlsFingerprintAlgorithm::Sha256,
    ///                 value: "E5:F5:CA:A7:2D:93:E6:16:AC:21:09:9F:23:51:62:8C:D0:66:E9:0C:22:54:2B:82:0C:DF:E0:C5:2C:7E:CD:53"
    ///                     .to_string(),
    ///             }],
    ///         },
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn connect(
        &self,
        remote_parameters: WebRtcTransportRemoteParameters,
    ) -> Result<(), RequestError> {
        debug!("connect()");

        let shared = Arc::clone(&self.inner.shared);

        self.inner
            .channel
            .request_updating(
                RequestBody::WebRtcTransportConnect(WebRtcTransportConnectRequest {
                    dtls_parameters: remote_parameters.dtls_parameters,
                }),
                self.id(),
                move |response| {
                    let dtls_local_role = expect_response!(
                        response,
                        ResponseData::WebRtcTransportConnect { dtls_local_role } => *dtls_local_role
                    );

                    shared.state.dtls_parameters.lock().role = Some(dtls_local_role);
                },
            )
            .await
    }

    /// WebRTC server used during creation of this transport.
    pub fn webrtc_server(&self) -> &Option<WebRtcServer> {
        &self.inner.webrtc_server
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

    /// Local ICE role. Due to the mediasoup ICE Lite design, this is always `Controlled`.
    #[must_use]
    pub fn ice_role(&self) -> IceRole {
        self.inner.shared.state.ice_role
    }

    /// Local ICE parameters.
    #[must_use]
    pub fn ice_parameters(&self) -> IceParameters {
        self.inner.shared.state.ice_parameters.lock().clone()
    }

    /// Local ICE candidates.
    #[must_use]
    pub fn ice_candidates(&self) -> &Vec<IceCandidate> {
        &self.inner.shared.state.ice_candidates
    }

    /// Current ICE state.
    #[must_use]
    pub fn ice_state(&self) -> IceState {
        *self.inner.shared.state.ice_state.lock()
    }

    /// The selected transport tuple if ICE is in `Connected` or `Completed` state. It is `None` if
    /// ICE is not established (no working candidate pair was found).
    #[must_use]
    pub fn ice_selected_tuple(&self) -> Option<TransportTuple> {
        self.inner.shared.state.ice_selected_tuple.lock().clone()
    }

    /// Local DTLS parameters.
    #[must_use]
    pub fn dtls_parameters(&self) -> DtlsParameters {
        self.inner.shared.state.dtls_parameters.lock().clone()
    }

    /// Current DTLS state.
    #[must_use]
    pub fn dtls_state(&self) -> DtlsState {
        *self.inner.shared.state.dtls_state.lock()
    }

    /// The remote certificate in PEM format. It is `Some` once the DTLS state becomes `Connected`.
    ///
    /// # Notes on usage
    /// The application may want to inspect the remote certificate for authorization purposes by
    /// using some certificates utility.
    #[must_use]
    pub fn dtls_remote_cert(&self) -> Option<String> {
        self.inner.shared.state.dtls_remote_cert.lock().clone()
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

    /// Restarts the ICE layer by generating new local ICE parameters that must be signaled to the
    /// remote endpoint.
    pub async fn restart_ice(&self) -> Result<IceParameters, RequestError> {
        debug!("restart_ice()");

        let shared = Arc::clone(&self.inner.shared);

        self.inner
            .channel
            .request_updating(
                RequestBody::WebRtcTransportRestartIce,
                self.id(),
                move |response| {
                    let ice_parameters = expect_response!(
                        response,
                        ResponseData::WebRtcTransportRestartIce(parameters) => parameters
                    );

                    *shared.state.ice_parameters.lock() = ice_parameters.clone();

                    ice_parameters.clone()
                },
            )
            .await
    }

    /// Callback is called when the WebRTC server used during creation of this transport is closed
    /// for whatever reason.
    /// The transport itself is also closed. `on_transport_close` callbacks are also called on all
    /// its producers and consumers.
    pub fn on_webrtc_server_close(
        &self,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> HandlerId {
        self.inner
            .shared
            .state
            .handlers
            .webrtc_server_close
            .add(callback)
    }

    /// Callback is called when the transport ICE state changes.
    pub fn on_ice_state_change<F: Fn(IceState) + Send + Sync + 'static>(
        &self,
        callback: F,
    ) -> HandlerId {
        self.inner
            .shared
            .state
            .handlers
            .ice_state_change
            .add(Arc::new(callback))
    }

    /// Callback is called after ICE state becomes `Completed` and when the ICE selected tuple
    /// changes.
    pub fn on_ice_selected_tuple_change<F: Fn(&TransportTuple) + Send + Sync + 'static>(
        &self,
        callback: F,
    ) -> HandlerId {
        self.inner
            .shared
            .state
            .handlers
            .ice_selected_tuple_change
            .add(Arc::new(callback))
    }

    /// Callback is called when the transport DTLS state changes.
    pub fn on_dtls_state_change<F: Fn(DtlsState) + Send + Sync + 'static>(
        &self,
        callback: F,
    ) -> HandlerId {
        self.inner
            .shared
            .state
            .handlers
            .dtls_state_change
            .add(Arc::new(callback))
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

    /// Downgrade `WebRtcTransport` to [`WeakWebRtcTransport`] instance.
    #[must_use]
    pub fn downgrade(&self) -> WeakWebRtcTransport {
        WeakWebRtcTransport {
            inner: Arc::downgrade(&self.inner),
        }
    }

    #[cfg(test)]
    pub(crate) fn close(&self) {
        self.inner.close(true);
    }
}

/// [`WeakWebRtcTransport`] doesn't own [`WebRtcTransport`] instance on mediasoup-worker and will
/// not prevent one from being destroyed once last instance of regular [`WebRtcTransport`] is
/// dropped.
///
/// [`WeakWebRtcTransport`] vs [`WebRtcTransport`] is similar to [`Weak`] vs [`Arc`].
#[derive(Clone)]
pub struct WeakWebRtcTransport {
    inner: Weak<Inner<State>>,
}

impl fmt::Debug for WeakWebRtcTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakWebRtcTransport").finish()
    }
}

impl WeakWebRtcTransport {
    /// Attempts to upgrade `WeakWebRtcTransport` to [`WebRtcTransport`] if last instance of one
    /// wasn't dropped yet.
    #[must_use]
    pub fn upgrade(&self) -> Option<WebRtcTransport> {
        let inner = self.inner.upgrade()?;

        Some(WebRtcTransport { inner })
    }
}
