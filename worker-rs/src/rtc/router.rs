use crate::channel::{ChannelRequest, HandlerId};
use crate::error::{ms_new_error, ms_new_not_found_error, Result};
use crate::fbs::channel::{ChannelRequestBodyRef, ChannelRequestResponseBody};
use crate::fbs::rtc as fbs;
use crate::shared::Shared;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Router";

/// NOTE: Transports and RTP observers have not been ported yet.
pub(crate) struct Router {
    id: String,
    shared: Rc<Shared>,
}

impl Router {
    pub(crate) fn new(shared: &Rc<Shared>, id: &str) -> Result<Self> {
        shared
            .registrator
            .register_request_handler(id, HandlerId::Router(id.to_owned()))?;

        Ok(Self {
            id: id.to_owned(),
            shared: Rc::clone(shared),
        })
    }

    pub(crate) fn handle_request(&mut self, request: &ChannelRequest<'_>) -> Result<()> {
        const FUNC: &str = "HandleRequest";

        let method = request.method;

        match request.body {
            ChannelRequestBodyRef::RouterDump(_) => {
                request.accept_with(ChannelRequestResponseBody::RouterDump(Box::new(
                    self.dump(),
                )));

                Ok(())
            }
            ChannelRequestBodyRef::RouterCreateWebRtcTransport(_)
            | ChannelRequestBodyRef::RouterCreatePlainTransport(_)
            | ChannelRequestBodyRef::RouterCreatePipeTransport(_)
            | ChannelRequestBodyRef::RouterCreateDirectTransport(_)
            | ChannelRequestBodyRef::RouterCreateActiveSpeakerObserver(_)
            | ChannelRequestBodyRef::RouterCreateAudioLevelObserver(_) => Err(ms_new_error!(
                FUNC,
                "method '{method}' not supported by the Rust worker yet"
            )),
            ChannelRequestBodyRef::RouterCloseTransport(_) => Err(ms_new_not_found_error!(
                FUNC,
                "Transport not found [method:{method}]"
            )),
            ChannelRequestBodyRef::RouterCloseRtpObserver(_) => Err(ms_new_not_found_error!(
                FUNC,
                "RtpObserver not found [method:{method}]"
            )),
            _ => Err(ms_new_error!(FUNC, "unknown method '{method}'")),
        }
    }

    fn dump(&self) -> fbs::RouterDump {
        fbs::RouterDump {
            id: self.id.clone(),
            transport_ids: Vec::new(),
            rtp_observer_ids: Vec::new(),
            map_producer_id_consumer_ids: Vec::new(),
            map_consumer_id_producer_id: Vec::new(),
            map_producer_id_observer_ids: Vec::new(),
            map_data_producer_id_data_consumer_ids: Vec::new(),
            map_data_consumer_id_data_producer_id: Vec::new(),
        }
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        self.shared.registrator.unregister_handler(&self.id);
    }
}
