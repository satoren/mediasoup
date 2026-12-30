//! PlainTransport and PipeTransport, which talk with a known remote address.

use super::srtp_endpoint::{decrypt_srtcp, decrypt_srtp, encrypt_rtcp, encrypt_rtp, SrtpEndpoint};
use super::{SendOutcome, TransportEvent};
use crate::error::{ms_new_error, ms_new_type_error, Result};
use crate::fbs::channel::{ChannelNotificationBody, ChannelRequestResponseBody};
use crate::fbs::rtc as fbs;
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::net::PacketSource;
use crate::rtc::consts::{INCOMING_RTCP_PACKET_MAX_SIZE, INCOMING_RTP_PACKET_MAX_SIZE};
use crate::rtc::listen_socket::{ListenInfo, ListenSocket};
use crate::rtc::port_manager::Protocol;
use crate::rtc::rtcp;
use crate::rtc::rtp::packet::Packet;
use crate::rtc::srtp::SrtpCryptoSuite;
use crate::rtc::transport_tuple::{StoredTuple, TransportTuple};
use crate::shared::{Shared, SocketOwner};
use crate::utils::ip::parse_ip;
use std::net::SocketAddr;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::PlainTransport";

/// NOTE: PipeTransports only support this one.
const PIPE_CRYPTO_SUITE: SrtpCryptoSuite = SrtpCryptoSuite::AeadAes256Gcm;

/// Socket along with the remote address with which it talks.
struct Endpoint {
    socket: ListenSocket,
    announced_address: Option<Rc<str>>,
    tuple: Option<StoredTuple>,
}

impl Endpoint {
    fn new(shared: &Rc<Shared>, info: &ListenInfo, owner: SocketOwner) -> Result<Self> {
        Ok(Self {
            socket: ListenSocket::new(shared, info, owner)?,
            announced_address: info.announced_address.as_deref().map(Rc::from),
            tuple: None,
        })
    }

    fn tuple_to(&self, remote_address: SocketAddr) -> TransportTuple {
        TransportTuple::new(
            Protocol::Udp,
            self.socket.socket_id(),
            SocketAddr::new(self.socket.local_ip(), self.socket.local_port()),
            self.announced_address.clone(),
            remote_address,
        )
    }

    fn is_from_tuple(&self, source: &PacketSource) -> bool {
        self.tuple.as_ref().is_some_and(|stored| {
            stored.tuple.socket_id() == source.socket_id
                && stored.tuple.remote_address() == source.remote_address
        })
    }

    fn to_fbs(&self) -> fbs::TransportTuple {
        match &self.tuple {
            Some(stored) => stored.tuple.to_fbs(),
            None => fbs::TransportTuple {
                local_address: match &self.announced_address {
                    Some(address) => address.to_string(),
                    None => self.socket.local_ip().to_string(),
                },
                local_port: self.socket.local_port(),
                remote_ip: None,
                remote_port: None,
                protocol: fbs::transport_types::Protocol::Udp,
            },
        }
    }
}

enum Mode {
    Plain { comedia: bool, connect_called: bool },
    Pipe { rtx: bool },
}

pub(crate) struct PlainTransport {
    id: String,
    shared: Rc<Shared>,
    mode: Mode,
    /// For RTP and SCTP, and also for RTCP if there is not a specific one.
    rtp: Endpoint,
    rtcp: Option<Endpoint>,
    srtp: Option<SrtpEndpoint>,
}

impl PlainTransport {
    pub(crate) fn new_plain(
        shared: &Rc<Shared>,
        id: &str,
        owner: SocketOwner,
        options: fbs::PlainTransportOptionsRef<'_>,
    ) -> Result<Self> {
        const FUNC: &str = "PlainTransport";

        let listen_info = udp_listen_info(options.listen_info()?, "listen")?;
        let rtcp_listen_info = options
            .rtcp_listen_info()?
            .map(|info| udp_listen_info(info, "RTCP listen"))
            .transpose()?;
        let srtp = if options.enable_srtp()? {
            let crypto_suite = options
                .srtp_crypto_suite()?
                .ok_or_else(|| ms_new_type_error!(FUNC, "missing srtpCryptoSuite"))?;

            Some(SrtpEndpoint::new(crypto_suite))
        } else {
            None
        };

        Ok(Self {
            id: id.to_owned(),
            shared: Rc::clone(shared),
            mode: Mode::Plain {
                comedia: options.comedia()?,
                connect_called: false,
            },
            rtp: Endpoint::new(shared, &listen_info, owner)?,
            rtcp: rtcp_listen_info
                .map(|info| Endpoint::new(shared, &info, owner))
                .transpose()?,
            srtp,
        })
    }

    pub(crate) fn new_pipe(
        shared: &Rc<Shared>,
        id: &str,
        owner: SocketOwner,
        options: fbs::PipeTransportOptionsRef<'_>,
    ) -> Result<Self> {
        let listen_info = udp_listen_info(options.listen_info()?, "listen")?;

        Ok(Self {
            id: id.to_owned(),
            shared: Rc::clone(shared),
            mode: Mode::Pipe {
                rtx: options.enable_rtx()?,
            },
            rtp: Endpoint::new(shared, &listen_info, owner)?,
            rtcp: None,
            srtp: options
                .enable_srtp()?
                .then(|| SrtpEndpoint::new(PIPE_CRYPTO_SUITE)),
        })
    }

    pub(crate) fn is_pipe(&self) -> bool {
        matches!(self.mode, Mode::Pipe { .. })
    }

    fn is_comedia(&self) -> bool {
        matches!(self.mode, Mode::Plain { comedia: true, .. })
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.rtp.tuple.is_some()
    }

    pub(crate) fn crypto_suite_in_use(&self) -> Option<SrtpCryptoSuite> {
        self.srtp
            .as_ref()
            .filter(|srtp| srtp.is_ready())
            .map(SrtpEndpoint::crypto_suite)
    }

    /// Bytes added to each RTP packet by SRTP.
    pub(crate) fn rtp_trailer_len(&self) -> usize {
        self.srtp.as_ref().map_or(0, SrtpEndpoint::rtp_trailer_len)
    }

    /// Bytes added to each RTP packet by SRTP and by the network layers.
    pub(crate) fn packet_overhead(&self) -> usize {
        match &self.rtp.tuple {
            Some(stored) => stored.tuple.packet_overhead() + self.rtp_trailer_len(),
            None => 0,
        }
    }

    pub(crate) fn dump(&self, base: Box<fbs::TransportBaseDump>) -> ChannelRequestResponseBody {
        let tuple = Box::new(self.rtp.to_fbs());
        let srtp_parameters = self.srtp.as_ref().map(|srtp| Box::new(srtp.to_fbs()));

        match self.mode {
            Mode::Plain { comedia, .. } => {
                ChannelRequestResponseBody::PlainTransportDump(Box::new(fbs::PlainTransportDump {
                    base,
                    rtcp_mux: self.rtcp.is_none(),
                    comedia,
                    tuple,
                    rtcp_tuple: self.rtcp.as_ref().map(|rtcp| Box::new(rtcp.to_fbs())),
                    srtp_parameters,
                }))
            }
            Mode::Pipe { rtx } => {
                ChannelRequestResponseBody::PipeTransportDump(Box::new(fbs::PipeTransportDump {
                    base,
                    tuple,
                    rtx,
                    srtp_parameters,
                }))
            }
        }
    }

    pub(crate) fn tuple_stats(
        &self,
        timestamp: i64,
        transport_stats_id: &str,
    ) -> Vec<fbs::TransportTupleStats> {
        let rtp = self.rtp.tuple.as_ref().map(|stored| {
            stored.to_fbs_stats(
                timestamp,
                transport_stats_id,
                self.rtcp.as_ref().map(|_| false),
            )
        });
        let rtcp = self
            .rtcp
            .as_ref()
            .and_then(|rtcp| rtcp.tuple.as_ref())
            .map(|stored| stored.to_fbs_stats(timestamp, transport_stats_id, Some(true)));

        rtp.into_iter().chain(rtcp).collect()
    }

    pub(crate) fn connect_plain(
        &mut self,
        body: fbs::PlainTransportConnectRequestRef<'_>,
        events: &mut Vec<TransportEvent>,
    ) -> Result<ChannelRequestResponseBody> {
        const FUNC: &str = "HandleRequest";

        let Mode::Plain {
            comedia,
            connect_called,
        } = self.mode
        else {
            return Err(ms_new_error!(FUNC, "not a PlainTransport"));
        };

        if connect_called {
            return Err(ms_new_error!(FUNC, "connect() already called"));
        }

        // Validate everything before changing anything.
        let addresses = if comedia {
            None
        } else {
            let ip = body
                .ip()?
                .ok_or_else(|| ms_new_type_error!(FUNC, "missing ip"))?;
            let ip = parse_ip(ip)?;
            let port = body
                .port()?
                .ok_or_else(|| ms_new_type_error!(FUNC, "missing port"))?;
            let rtcp_port = body.rtcp_port()?;

            match (&self.rtcp, rtcp_port) {
                (None, Some(_)) => {
                    return Err(ms_new_type_error!(
                        FUNC,
                        "cannot set rtcpPort if rtcpListenInfo was not given"
                    ));
                }
                (Some(_), None) => {
                    return Err(ms_new_type_error!(
                        FUNC,
                        "missing rtcpPort (required if rtcpListenInfo was given)"
                    ));
                }
                _ => {}
            }

            Some((
                SocketAddr::new(ip, port),
                rtcp_port.map(|port| SocketAddr::new(ip, port)),
            ))
        };

        self.connect_srtp(body.srtp_parameters()?)?;

        // In comedia mode a received packet may have connected it already.
        let was_connected = self.is_connected();

        if let Some((address, rtcp_address)) = addresses {
            set_tuple(&mut self.rtp, address, "tuple-rtp");

            if let (Some(rtcp), Some(address)) = (&mut self.rtcp, rtcp_address) {
                set_tuple(rtcp, address, "tuple-rtcp");
            }
        }

        self.mode = Mode::Plain {
            comedia,
            connect_called: true,
        };

        if !was_connected && self.is_connected() {
            events.push(TransportEvent::Connected);
        } else if was_connected && self.srtp.is_some() {
            events.push(TransportEvent::PacketOverheadChanged);
        }

        let to_fbs = |endpoint: &Endpoint| {
            endpoint
                .tuple
                .as_ref()
                .map(|stored| Box::new(stored.tuple.to_fbs()))
        };

        Ok(ChannelRequestResponseBody::PlainTransportConnectResponse(
            Box::new(fbs::PlainTransportConnectResponse {
                tuple: to_fbs(&self.rtp),
                rtcp_tuple: self.rtcp.as_ref().and_then(to_fbs),
                srtp_parameters: self.srtp.as_ref().map(|srtp| Box::new(srtp.to_fbs())),
            }),
        ))
    }

    pub(crate) fn connect_pipe(
        &mut self,
        body: fbs::PipeTransportConnectRequestRef<'_>,
        events: &mut Vec<TransportEvent>,
    ) -> Result<ChannelRequestResponseBody> {
        const FUNC: &str = "HandleRequest";

        if !self.is_pipe() {
            return Err(ms_new_error!(FUNC, "not a PipeTransport"));
        }

        if self.is_connected() {
            return Err(ms_new_error!(FUNC, "connect() already called"));
        }

        let ip = parse_ip(body.ip()?)?;
        let port = body
            .port()?
            .ok_or_else(|| ms_new_type_error!(FUNC, "missing port"))?;
        let srtp_parameters = body.srtp_parameters()?;

        if let (Some(_), Some(parameters)) = (&self.srtp, &srtp_parameters) {
            if parameters.crypto_suite()? != PIPE_CRYPTO_SUITE {
                return Err(ms_new_type_error!(
                    FUNC,
                    "invalid/unsupported srtpParameters.cryptoSuite"
                ));
            }
        }

        self.connect_srtp(srtp_parameters)?;

        let tuple = set_tuple(&mut self.rtp, SocketAddr::new(ip, port), "tuple-rtp");

        events.push(TransportEvent::Connected);

        Ok(ChannelRequestResponseBody::PipeTransportConnectResponse(
            Box::new(fbs::PipeTransportConnectResponse {
                tuple: Box::new(tuple),
            }),
        ))
    }

    fn connect_srtp(
        &mut self,
        parameters: Option<fbs::srtp::types::SrtpParametersRef<'_>>,
    ) -> Result<()> {
        const FUNC: &str = "HandleRequest";

        match (&mut self.srtp, parameters) {
            (Some(srtp), Some(parameters)) => srtp.connect(parameters),
            (None, None) => Ok(()),
            (None, Some(_)) => Err(ms_new_type_error!(
                FUNC,
                "invalid srtpParameters (SRTP not enabled)"
            )),
            (Some(_), None) => Err(ms_new_type_error!(
                FUNC,
                "missing srtpParameters (SRTP enabled)"
            )),
        }
    }

    pub(crate) fn handle_packet(
        &mut self,
        source: &PacketSource,
        data: &[u8],
        events: &mut Vec<TransportEvent>,
    ) {
        if rtcp::is_rtcp(data) {
            events.push(TransportEvent::PacketReceived(data.len()));
            self.handle_rtcp(source, data, events);
        } else if Packet::is_rtp(data) {
            events.push(TransportEvent::PacketReceived(data.len()));
            self.handle_rtp(source, data, events);
        } else if super::is_sctp(data) {
            events.push(TransportEvent::PacketReceived(data.len()));
            self.handle_sctp(source, data, events);
        }
    }

    fn handle_rtp(&mut self, source: &PacketSource, data: &[u8], events: &mut Vec<TransportEvent>) {
        const FUNC: &str = "OnRtpDataReceived";

        if data.len() > INCOMING_RTP_PACKET_MAX_SIZE {
            ms_warn_tag!(
                Rtp,
                FUNC,
                "ignoring RTP packet exceeding maximum size [len:{}, max len:{}]",
                data.len(),
                INCOMING_RTP_PACKET_MAX_SIZE
            );

            return;
        }

        // Verify the origin of the packet before decrypting it, so that a packet coming from
        // elsewhere never touches the SRTP state. A packet that may set the tuple in comedia mode
        // is the exception: it only does it if it is authenticated.
        if !self.accepts(&self.rtp, source) {
            ms_debug_tag!(
                Rtp,
                FUNC,
                "ignoring RTP packet from unknown IP:port or while not connected"
            );

            return;
        }

        let mut data = data.to_vec();

        if let Some(srtp) = &mut self.srtp {
            let Some(session) = srtp.recv_session() else {
                return;
            };

            if !decrypt_srtp(session, &mut data) {
                match Packet::parse(data) {
                    Some(packet) => {
                        ms_warn_tag!(
                            Srtp,
                            FUNC,
                            "DecryptSrtp() failed [ssrc:{}, payloadType:{}, seq:{}]",
                            packet.ssrc(),
                            packet.payload_type(),
                            packet.sequence_number()
                        );
                        events.push(TransportEvent::RtpDecryptionFailed {
                            ssrc: packet.ssrc(),
                        });
                    }
                    None => ms_warn_tag!(
                        Srtp,
                        FUNC,
                        "DecryptSrtp() failed due to an invalid RTP packet"
                    ),
                }

                return;
            }
        }

        let Some(packet) = Packet::parse(data) else {
            ms_warn_tag!(Rtp, FUNC, "received data is not a valid RTP packet");

            return;
        };

        self.may_set_tuple(source, events);
        events.push(TransportEvent::Rtp(packet));
    }

    fn handle_rtcp(
        &mut self,
        source: &PacketSource,
        data: &[u8],
        events: &mut Vec<TransportEvent>,
    ) {
        const FUNC: &str = "OnRtcpDataReceived";

        if data.len() > INCOMING_RTCP_PACKET_MAX_SIZE {
            ms_warn_tag!(
                Rtcp,
                FUNC,
                "ignoring RTCP packet exceeding maximum size [len:{}, max len:{}]",
                data.len(),
                INCOMING_RTCP_PACKET_MAX_SIZE
            );

            return;
        }

        if !self.accepts(self.rtcp.as_ref().unwrap_or(&self.rtp), source) {
            ms_debug_tag!(
                Rtcp,
                FUNC,
                "ignoring RTCP packet from unknown IP:port or while not connected"
            );

            return;
        }

        let mut data = data.to_vec();

        if let Some(srtp) = &mut self.srtp {
            if !srtp
                .recv_session()
                .is_some_and(|session| decrypt_srtcp(session, &mut data))
            {
                return;
            }
        }

        let Some(packet) = rtcp::CompoundPacket::parse(&data) else {
            ms_warn_tag!(
                Rtcp,
                FUNC,
                "received data is not a valid RTCP compound or single packet"
            );

            return;
        };

        match &mut self.rtcp {
            None => self.may_set_tuple(source, events),
            Some(rtcp) if rtcp.tuple.is_none() => {
                ms_debug_tag!(Rtcp, FUNC, "setting RTCP tuple (comedia mode enabled)");

                let tuple = set_tuple(rtcp, source.remote_address, "tuple-rtcp");

                self.shared.channel.notify(
                    self.id.clone(),
                    ChannelNotificationBody::PlainTransportRtcpTuple(Box::new(
                        fbs::PlainTransportRtcpTupleNotification {
                            tuple: Box::new(tuple),
                        },
                    )),
                );
            }
            Some(_) => {}
        }

        events.push(TransportEvent::Rtcp(packet));
    }

    fn handle_sctp(
        &mut self,
        source: &PacketSource,
        data: &[u8],
        events: &mut Vec<TransportEvent>,
    ) {
        const FUNC: &str = "OnSctpDataReceived";

        if self.srtp.as_ref().is_some_and(|srtp| !srtp.is_ready()) {
            return;
        }

        if !self.accepts(&self.rtp, source) {
            ms_debug_tag!(
                Sctp,
                FUNC,
                "ignoring SCTP packet from unknown IP:port or while not connected"
            );

            return;
        }

        self.may_set_tuple(source, events);
        events.push(TransportEvent::Sctp(data.to_vec()));
    }

    /// Whether a packet can be received through the given endpoint.
    fn accepts(&self, endpoint: &Endpoint, source: &PacketSource) -> bool {
        match endpoint.tuple {
            Some(_) => endpoint.is_from_tuple(source),
            None => self.is_comedia(),
        }
    }

    /// Sets the tuple if it is not set yet, which only happens in comedia mode.
    fn may_set_tuple(&mut self, source: &PacketSource, events: &mut Vec<TransportEvent>) {
        if self.is_connected() {
            return;
        }

        ms_debug_tag!(Rtp, "SetTuple", "setting RTP tuple (comedia mode enabled)");

        let tuple = set_tuple(&mut self.rtp, source.remote_address, "tuple-rtp");

        self.shared.channel.notify(
            self.id.clone(),
            ChannelNotificationBody::PlainTransportTuple(Box::new(
                fbs::PlainTransportTupleNotification {
                    tuple: Box::new(tuple),
                },
            )),
        );
        events.push(TransportEvent::Connected);
    }

    pub(crate) fn send_rtp(&mut self, mut data: Vec<u8>) -> SendOutcome {
        let Some(stored) = &self.rtp.tuple else {
            return SendOutcome::NotConnected;
        };

        if let Some(srtp) = &mut self.srtp {
            if !srtp
                .send_session()
                .is_some_and(|session| encrypt_rtp(session, &mut data))
            {
                return SendOutcome::EncryptionFailed;
            }
        }

        send(&self.shared, &stored.tuple, &data)
    }

    pub(crate) fn send_rtcp(&mut self, mut data: Vec<u8>) -> SendOutcome {
        let tuple = match &self.rtcp {
            // Without RTCP-mux there is nowhere to send RTCP until its tuple is set.
            Some(rtcp) => rtcp.tuple.as_ref().filter(|_| self.is_connected()),
            None => self.rtp.tuple.as_ref(),
        };
        let Some(stored) = tuple else {
            return SendOutcome::NotConnected;
        };

        if let Some(srtp) = &mut self.srtp {
            if !srtp
                .send_session()
                .is_some_and(|session| encrypt_rtcp(session, &mut data))
            {
                return SendOutcome::EncryptionFailed;
            }
        }

        send(&self.shared, &stored.tuple, &data)
    }

    pub(crate) fn send_sctp(&self, data: &[u8]) -> SendOutcome {
        match &self.rtp.tuple {
            Some(stored) => send(&self.shared, &stored.tuple, data),
            None => SendOutcome::NotConnected,
        }
    }

    pub(crate) fn recv_stream_closed(&mut self, ssrc: u32) {
        if let Some(session) = self.srtp.as_mut().and_then(SrtpEndpoint::recv_session) {
            session.remove_stream(ssrc);
        }
    }

    pub(crate) fn send_stream_closed(&mut self, ssrc: u32) {
        if let Some(session) = self.srtp.as_mut().and_then(SrtpEndpoint::send_session) {
            session.remove_stream(ssrc);
        }
    }
}

fn send(shared: &Shared, tuple: &TransportTuple, data: &[u8]) -> SendOutcome {
    if shared
        .net
        .send(tuple.socket_id(), tuple.remote_address(), data)
    {
        SendOutcome::Sent(data.len())
    } else {
        SendOutcome::SocketFailed(data.len())
    }
}

fn set_tuple(
    endpoint: &mut Endpoint,
    remote_address: SocketAddr,
    stats_id_prefix: &str,
) -> fbs::TransportTuple {
    let stored = StoredTuple::new(endpoint.tuple_to(remote_address), stats_id_prefix);
    let tuple = stored.tuple.to_fbs();

    endpoint.tuple = Some(stored);

    tuple
}

fn udp_listen_info(
    info: fbs::transport_types::ListenInfoRef<'_>,
    name: &str,
) -> Result<ListenInfo> {
    let info = ListenInfo::from_fbs(info)?;

    if info.protocol() != Protocol::Udp {
        return Err(ms_new_type_error!(
            "PlainTransport",
            "unsupported {name} protocol"
        ));
    }

    Ok(info)
}
