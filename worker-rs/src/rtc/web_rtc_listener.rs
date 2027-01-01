//! Sockets of a WebRtcServer, or those of a WebRtcTransport that has its own ones.

use crate::error::{ms_new_type_error, Result};
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::net::{PacketSource, SocketId};
use crate::protocol;
use crate::rtc::ice::{IceCandidate, StunPacket};
use crate::rtc::keys::{RouterKey, TransportKey};
use crate::rtc::listen_socket::{ListenInfo, ListenSocket};
use crate::rtc::port_manager::Protocol;
use crate::rtc::transport_tuple::TransportTuple;
use crate::shared::{Shared, SocketOwner};
use crate::types::{self as types, WebRtcServerDumpIceUsernameFragment};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::WebRtcServer";

const MAX_LISTEN_INFOS: usize = 100;

const CANDIDATE_DEFAULT_LOCAL_PRIORITY: u32 = 10000;
/// Difference between a socket and the next one.
const CANDIDATE_LOCAL_PRIORITY_STEP: u32 = 100;
const CANDIDATE_PREFERRED_PROTOCOL_BONUS: u32 = 1000;
/// There are just "host" candidates so it is fixed.
const CANDIDATE_TYPE_PREFERENCE: u32 = 64;
/// It is always 1 since non rtcp-mux is not supported.
const CANDIDATE_COMPONENT: u32 = 1;

type Key = (RouterKey, TransportKey);

struct Socket {
    socket: ListenSocket,
    announced_address: Option<Rc<str>>,
    expose_internal_ip: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CandidateOptions {
    pub(crate) enable_udp: bool,
    pub(crate) enable_tcp: bool,
    pub(crate) prefer_udp: bool,
    pub(crate) prefer_tcp: bool,
}

impl Default for CandidateOptions {
    fn default() -> Self {
        Self {
            enable_udp: true,
            enable_tcp: true,
            prefer_udp: false,
            prefer_tcp: false,
        }
    }
}

/// How to find the WebRtcTransport of a received packet.
#[derive(Default)]
struct Table {
    /// With their ids.
    transports: HashMap<Key, String>,
    local_username_fragments: HashMap<String, Key>,
    tuples: HashMap<TransportTuple, Key>,
    /// TCP connections of the tuples.
    connections: HashMap<SocketId, Key>,
}

pub(crate) struct WebRtcListener {
    sockets: Vec<Socket>,
    table: RefCell<Table>,
}

impl WebRtcListener {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        infos: &[protocol::ListenInfo],
        owner: SocketOwner,
    ) -> Result<Self> {
        const FUNC: &str = "WebRtcListener";

        if infos.len() > MAX_LISTEN_INFOS {
            return Err(ms_new_type_error!(
                FUNC,
                "too many listenInfos [max:{MAX_LISTEN_INFOS}]"
            ));
        }

        let infos = infos
            .iter()
            .map(ListenInfo::new)
            .collect::<Result<Vec<_>>>()?;
        // The other threads will listen later, so a port taken from a range may be one of theirs.
        let reserved: Vec<_> = match (owner, shared.threads.threads()) {
            (SocketOwner::WebRtcServer(_), Some(threads)) => infos
                .iter()
                .flat_map(|info| info.ports_of_threads(threads.count()))
                .collect(),
            _ => Vec::new(),
        };
        let sockets = infos
            .into_iter()
            .map(|mut info| {
                if matches!(owner, SocketOwner::WebRtcServer(_)) {
                    info.set_thread(shared.threads.index())?;
                }

                Ok(Socket {
                    socket: ListenSocket::new(shared, &info, owner, &reserved)?,
                    announced_address: info.announced_address.as_deref().map(Rc::from),
                    expose_internal_ip: info.expose_internal_ip,
                })
            })
            .collect::<Result<_>>()?;

        Ok(Self {
            sockets,
            table: RefCell::default(),
        })
    }

    pub(crate) fn sockets(&self) -> impl Iterator<Item = &ListenSocket> {
        self.sockets.iter().map(|socket| &socket.socket)
    }

    pub(crate) fn candidates(&self, options: CandidateOptions) -> Vec<types::IceCandidate> {
        let mut candidates = Vec::new();

        for (index, socket) in (0..).zip(&self.sockets) {
            let protocol = socket.socket.protocol();
            let (enabled, preferred) = match protocol {
                Protocol::Udp => (options.enable_udp, options.prefer_udp),
                Protocol::Tcp => (options.enable_tcp, options.prefer_tcp),
            };

            if !enabled {
                continue;
            }

            let mut local_preference = CANDIDATE_DEFAULT_LOCAL_PRIORITY
                .saturating_sub(CANDIDATE_LOCAL_PRIORITY_STEP * index);

            if preferred {
                local_preference += CANDIDATE_PREFERRED_PROTOCOL_BONUS;
            }

            let priority = candidate_priority(local_preference);
            let internal_ip = socket.socket.local_ip().to_string();
            let mut add = |address, priority| {
                candidates.push(
                    IceCandidate::new(protocol, address, socket.socket.local_port(), priority)
                        .dump(),
                );
            };

            match &socket.announced_address {
                Some(address) => {
                    add(address.to_string(), priority);

                    if socket.expose_internal_ip {
                        add(internal_ip, priority - 1000);
                    }
                }
                None => add(internal_ip, priority),
            }
        }

        candidates
    }

    pub(crate) fn tuple(&self, source: &PacketSource) -> TransportTuple {
        let announced_address = self
            .sockets
            .iter()
            .find(|socket| socket.socket.socket_id() == source.listener_id)
            .and_then(|socket| socket.announced_address.clone());

        TransportTuple::new(
            source.protocol,
            source.socket_id,
            source.local_address,
            announced_address,
            source.remote_address,
        )
    }

    /// WebRtcTransport that must handle the given packet.
    pub(crate) fn transport_for_packet(&self, source: &PacketSource, data: &[u8]) -> Option<Key> {
        const FUNC: &str = "OnPacketReceived";

        let table = self.table.borrow();

        if let Some(key) = table.tuples.get(&self.tuple(source)) {
            return Some(*key);
        }

        if !StunPacket::is_stun(data) {
            ms_warn_tag!(
                Ice,
                FUNC,
                "ignoring received non STUN data from unknown tuple"
            );

            return None;
        }

        let Some(packet) = StunPacket::parse(data) else {
            ms_warn_tag!(Ice, FUNC, "ignoring wrong STUN packet received");

            return None;
        };
        // It has the username fragments of both sides separated by a colon, being ours the first.
        let username = packet.username().unwrap_or_default();
        let fragment = username.split(|byte| *byte == b':').next()?;
        let key = std::str::from_utf8(fragment)
            .ok()
            .and_then(|fragment| table.local_username_fragments.get(fragment).copied());

        if key.is_none() {
            ms_warn_tag!(
                Ice,
                FUNC,
                "ignoring received STUN packet with unknown remote ICE usernameFragment"
            );
        }

        key
    }

    pub(crate) fn transport_for_connection(&self, socket_id: SocketId) -> Option<Key> {
        self.table.borrow().connections.get(&socket_id).copied()
    }

    pub(crate) fn transports(&self) -> Vec<Key> {
        self.table.borrow().transports.keys().copied().collect()
    }

    pub(crate) fn transport_ids(&self) -> Vec<String> {
        self.table.borrow().transports.values().cloned().collect()
    }

    pub(crate) fn dump_local_username_fragments(&self) -> Vec<WebRtcServerDumpIceUsernameFragment> {
        let table = self.table.borrow();

        table
            .local_username_fragments
            .iter()
            .map(|(fragment, key)| WebRtcServerDumpIceUsernameFragment {
                local_ice_username_fragment: fragment.clone(),
                webrtc_transport_id: table.transports.get(key).cloned().unwrap_or_default(),
            })
            .collect()
    }

    pub(crate) fn add_transport(&self, key: Key, id: &str) {
        self.table
            .borrow_mut()
            .transports
            .insert(key, id.to_owned());
    }

    pub(crate) fn remove_transport(&self, key: Key) {
        self.table.borrow_mut().transports.remove(&key);
    }

    pub(crate) fn add_username_fragment(&self, fragment: String, key: Key) {
        self.table
            .borrow_mut()
            .local_username_fragments
            .insert(fragment, key);
    }

    pub(crate) fn remove_username_fragment(&self, fragment: &str) {
        self.table
            .borrow_mut()
            .local_username_fragments
            .remove(fragment);
    }

    pub(crate) fn add_tuple(&self, tuple: TransportTuple, key: Key) {
        let mut table = self.table.borrow_mut();

        if table.tuples.contains_key(&tuple) {
            ms_warn_tag!(
                Ice,
                "OnWebRtcTransportTransportTupleAdded",
                "tuple key already exists in the table"
            );

            return;
        }

        if tuple.protocol() == Protocol::Tcp {
            table.connections.insert(tuple.socket_id(), key);
        }

        table.tuples.insert(tuple, key);
    }

    pub(crate) fn remove_tuple(&self, tuple: &TransportTuple, key: Key) {
        let mut table = self.table.borrow_mut();

        if table.tuples.get(tuple) != Some(&key) {
            ms_debug_tag!(
                Ice,
                "OnWebRtcTransportTransportTupleRemoved",
                "tuple key not found in the table"
            );

            return;
        }

        table.tuples.remove(tuple);

        if tuple.protocol() == Protocol::Tcp {
            table.connections.remove(&tuple.socket_id());
        }
    }
}

/// Formula recommended in RFC 8445 section 5.1.2.1.
fn candidate_priority(local_preference: u32) -> u32 {
    (CANDIDATE_TYPE_PREFERENCE << 24) + (local_preference << 8) + (256 - CANDIDATE_COMPONENT)
}
