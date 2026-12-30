use crate::channel::{ChannelRequest, HandlerId};
use crate::error::{ms_new_error, ms_new_type_error, Result};
use crate::fbs::channel::{ChannelRequestBodyRef, ChannelRequestResponseBody};
use crate::fbs::rtc as fbs;
use crate::rtc::listen_socket::{ListenInfo, ListenSocket};
use crate::rtc::port_manager::Protocol;
use crate::shared::Shared;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::WebRtcServer";

const MAX_LISTEN_INFOS: usize = 100;

/// NOTE: WebRtcTransports have not been ported yet, so it just listens.
pub(crate) struct WebRtcServer {
    id: String,
    sockets: Vec<ListenSocket>,
    shared: Rc<Shared>,
}

impl WebRtcServer {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        id: &str,
        listen_infos: planus::Vector<'_, planus::Result<fbs::transport_types::ListenInfoRef<'_>>>,
    ) -> Result<Self> {
        const FUNC: &str = "WebRtcServer";

        if listen_infos.is_empty() {
            return Err(ms_new_type_error!(FUNC, "wrong listenInfos (empty array)"));
        }

        if listen_infos.len() > MAX_LISTEN_INFOS {
            return Err(ms_new_type_error!(
                FUNC,
                "too many listenInfos [max:{MAX_LISTEN_INFOS}]"
            ));
        }

        let sockets = listen_infos
            .iter()
            .map(|info| ListenSocket::new(shared, &ListenInfo::from_fbs(info?)?))
            .collect::<Result<Vec<_>>>()?;

        shared
            .registrator
            .register_request_handler(id, HandlerId::WebRtcServer(id.to_owned()))?;

        Ok(Self {
            id: id.to_owned(),
            sockets,
            shared: Rc::clone(shared),
        })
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
            self.sockets
                .iter()
                .filter(|socket| socket.protocol() == protocol)
                .map(|socket| fbs::WebRtcServerIpPort {
                    ip: socket.local_ip().to_string(),
                    port: socket.local_port(),
                })
                .collect()
        };

        fbs::WebRtcServerDump {
            id: self.id.clone(),
            udp_sockets: dump_sockets(Protocol::Udp),
            tcp_servers: dump_sockets(Protocol::Tcp),
            web_rtc_transport_ids: Vec::new(),
            local_ice_username_fragments: Vec::new(),
        }
    }
}

impl Drop for WebRtcServer {
    fn drop(&mut self) {
        self.shared.registrator.unregister_handler(&self.id);
    }
}
