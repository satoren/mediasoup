use crate::channel::{ChannelRequest, HandlerId, Registration};
use crate::error::{ms_new_error, ms_new_type_error, Result};
use crate::fbs::channel::{ChannelRequestBodyRef, ChannelRequestResponseBody};
use crate::fbs::rtc as fbs;
use crate::rtc::keys::WebRtcServerKey;
use crate::rtc::port_manager::Protocol;
use crate::rtc::web_rtc_listener::WebRtcListener;
use crate::shared::{Shared, SocketOwner};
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
        listen_infos: planus::Vector<'_, planus::Result<fbs::transport_types::ListenInfoRef<'_>>>,
    ) -> Result<Self> {
        if listen_infos.is_empty() {
            return Err(ms_new_type_error!(
                "WebRtcServer",
                "wrong listenInfos (empty array)"
            ));
        }

        let listener = Rc::new(WebRtcListener::new(
            shared,
            listen_infos,
            SocketOwner::WebRtcServer(key),
        )?);
        let registration = Registration::new(shared, id, HandlerId::WebRtcServer(key))?;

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

    pub(crate) fn handle_request(&mut self, request: &ChannelRequest<'_>) -> Result<()> {
        match request.body {
            ChannelRequestBodyRef::WebRtcServerDump(_) => {
                request.accept_with(ChannelRequestResponseBody::WebRtcServerDump(Box::new(
                    self.dump(),
                )));

                Ok(())
            }
            _ => Err(ms_new_error!(
                "HandleRequest",
                "unknown method '{}'",
                request.method
            )),
        }
    }

    fn dump(&self) -> fbs::WebRtcServerDump {
        let dump_sockets = |protocol| {
            self.listener
                .sockets()
                .filter(|socket| socket.protocol() == protocol)
                .map(|socket| fbs::WebRtcServerIpPort {
                    ip: socket.local_ip().to_string(),
                    port: socket.local_port(),
                })
                .collect()
        };

        fbs::WebRtcServerDump {
            id: self.id().to_owned(),
            udp_sockets: dump_sockets(Protocol::Udp),
            tcp_servers: dump_sockets(Protocol::Tcp),
            web_rtc_transport_ids: self.listener.transport_ids(),
            local_ice_username_fragments: self.listener.local_username_fragments_to_fbs(),
        }
    }
}

impl Drop for WebRtcServer {
    fn drop(&mut self) {
        self.shared.web_rtc_listeners.borrow_mut().remove(self.id());
    }
}
