use crate::channel::{ChannelRequest, HandlerId, Registration, ResponseData};
use crate::error::{ms_new_error, ms_new_type_error, Result};
use crate::fbs::channel::ChannelRequestBody;
use crate::fbs::rtc as fbs;
use crate::rtc::keys::WebRtcServerKey;
use crate::rtc::port_manager::Protocol;
use crate::rtc::web_rtc_listener::WebRtcListener;
use crate::shared::{Shared, SocketOwner};
use crate::types::{WebRtcServerDump, WebRtcServerDumpIpPort};
use std::rc::Rc;

const MS_CLASS: &str = "RTC::WebRtcServer";

/// Listens on behalf of the WebRtcTransports created with it, which must be closed before it.
pub(crate) struct WebRtcServer {
    registration: Registration,
    shared: Rc<Shared>,
    pub(crate) listener: Rc<WebRtcListener>,
}

impl WebRtcServer {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        key: WebRtcServerKey,
        id: &str,
        listen_infos: &[fbs::transport_types::ListenInfo],
    ) -> Result<Self> {
        if listen_infos.is_empty() {
            return Err(ms_new_type_error!(
                "WebRtcServer",
                "wrong listenInfos (empty array)"
            ));
        }

        // NOTE: Before the listener, so no sockets are created if the id already exists.
        let registration = Registration::new(shared, id, HandlerId::WebRtcServer(key))?;
        let listener = Rc::new(WebRtcListener::new(
            shared,
            listen_infos,
            SocketOwner::WebRtcServer(key),
        )?);

        shared
            .web_rtc_listeners
            .borrow_mut()
            .insert(id.to_owned(), Rc::clone(&listener));

        Ok(Self {
            registration,
            shared: Rc::clone(shared),
            listener,
        })
    }

    pub(crate) fn id(&self) -> &str {
        self.registration.id()
    }

    pub(crate) fn handle_request(
        &mut self,
        request: &ChannelRequest<'_>,
        body: &ChannelRequestBody,
    ) -> Result<()> {
        match body {
            ChannelRequestBody::WebRtcServerDump(_) => {
                request.accept_with_data(ResponseData::WebRtcServerDump(Box::new(self.dump())));

                Ok(())
            }
            _ => Err(ms_new_error!(
                "HandleRequest",
                "unknown method '{}'",
                request.method
            )),
        }
    }

    fn dump(&self) -> WebRtcServerDump {
        let dump_sockets = |protocol| {
            self.listener
                .sockets()
                .filter(|socket| socket.protocol() == protocol)
                .map(|socket| WebRtcServerDumpIpPort {
                    ip: socket.local_ip(),
                    port: socket.local_port(),
                })
                .collect()
        };

        WebRtcServerDump {
            id: self.id().to_owned(),
            udp_sockets: dump_sockets(Protocol::Udp),
            tcp_servers: dump_sockets(Protocol::Tcp),
            webrtc_transport_ids: self.listener.transport_ids(),
            local_ice_username_fragments: self.listener.dump_local_username_fragments(),
        }
    }
}

impl Drop for WebRtcServer {
    fn drop(&mut self) {
        self.shared.web_rtc_listeners.borrow_mut().remove(self.id());
    }
}
