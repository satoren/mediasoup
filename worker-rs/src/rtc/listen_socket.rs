use crate::error::{ms_new_error, ms_new_type_error, Result};
use crate::logger::ms_debug_tag;
use crate::net::SocketId;
use crate::protocol;
use crate::rtc::port_manager::{PortManager, PortRangeKey, Protocol, SharedPort, SocketFlags};
use crate::settings;
use crate::shared::{Shared, SocketOwner};
use crate::threads::lock;
use crate::utils::ip::{parse_ip, ScopedIp};
use std::io;
use std::net::IpAddr;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::ListenSocket";

/// Where to listen, as requested by the other side of the channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListenInfo {
    protocol: Protocol,
    ip: ScopedIp,
    port: u16,
    /// Difference between `port` and the requested one.
    port_offset: u16,
    port_range: (u16, u16),
    flags: SocketFlags,
    send_buffer_size: u32,
    recv_buffer_size: u32,
    pub(crate) announced_address: Option<String>,
    pub(crate) expose_internal_ip: bool,
    tcp_validation_timeout_ms: u32,
}

impl ListenInfo {
    pub(crate) fn new(info: &protocol::ListenInfo) -> Result<Self> {
        Ok(Self {
            protocol: info.protocol.into(),
            ip: parse_ip(&info.ip)?,
            port: info.port,
            port_offset: 0,
            port_range: (info.port_range.min, info.port_range.max),
            flags: SocketFlags {
                ipv6_only: info.flags.ipv6_only,
                udp_reuse_port: info.flags.udp_reuse_port,
            },
            send_buffer_size: info.send_buffer_size,
            recv_buffer_size: info.recv_buffer_size,
            // As in C++, an empty one is the same as none.
            announced_address: info
                .announced_address
                .clone()
                .filter(|address| !address.is_empty()),
            expose_internal_ip: info.expose_internal_ip,
            tcp_validation_timeout_ms: info.tcp_validation_timeout_ms,
        })
    }

    pub(crate) fn protocol(&self) -> Protocol {
        self.protocol
    }

    fn has_fixed_port(&self) -> bool {
        let has_range = self.port_range.0 != 0 && self.port_range.1 != 0;

        self.port != 0 && !has_range
    }

    /// Those that will be used by the given number of threads, unless they are taken from a range. To
    /// be called before [`Self::set_thread()`].
    pub(crate) fn ports_of_threads(
        &self,
        num_threads: usize,
    ) -> impl Iterator<Item = (Protocol, SharedPort)> + '_ {
        (self.port..=u16::MAX)
            .zip(0..)
            .take(if self.has_fixed_port() {
                num_threads
            } else {
                0
            })
            .map(|(port, offset)| {
                let port = SharedPort {
                    ip: self.ip,
                    ipv6_only: self.flags.ipv6_only,
                    port,
                    offset,
                };

                (self.protocol, port)
            })
    }

    /// Each thread needs its own port. If a single one is given, they use it and the next ones.
    pub(crate) fn set_thread(&mut self, thread: usize) -> Result<()> {
        if self.has_fixed_port() {
            (self.port, self.port_offset) = u16::try_from(thread)
                .ok()
                .and_then(|thread| Some((self.port.checked_add(thread)?, thread)))
                .ok_or_else(|| {
                    ms_new_type_error!(
                        "ListenInfo",
                        "no port for all threads [port:{}, thread:{thread}]",
                        self.port
                    )
                })?;
        }

        Ok(())
    }
}

/// UDP socket or TCP server, which is closed when dropped.
pub(crate) struct ListenSocket {
    /// `None` until it is given to the event loop.
    socket_id: Option<SocketId>,
    protocol: Protocol,
    local_ip: IpAddr,
    local_port: u16,
    port_range_key: Option<PortRangeKey>,
    shared_port: Option<SharedPort>,
    shared: Rc<Shared>,
}

impl ListenSocket {
    /// `reserved` are ports that must not be taken from a range.
    pub(crate) fn new(
        shared: &Rc<Shared>,
        info: &ListenInfo,
        owner: SocketOwner,
        reserved: &[(Protocol, SharedPort)],
    ) -> Result<Self> {
        const FUNC: &str = "ListenSocket";

        let ListenInfo {
            protocol,
            ip,
            port,
            port_offset,
            flags,
            ..
        } = *info;
        let port_range = match info.port_range {
            (min, max) if min != 0 && max != 0 => Some((min, max)),
            _ if port != 0 => None,
            // NOTE: This is to allow deprecated usage of worker port range.
            _ => Some(settings::rtc_port_range()),
        };
        let (socket, port_range_key, shared_port, local_port) = match port_range {
            Some(port_range) => {
                let (socket, key, port) = lock(&shared.port_manager)
                    .bind_in_range(protocol, ip, port_range, flags, reserved)?;

                (socket, Some(key), None, port)
            }
            None if protocol == Protocol::Udp && flags.udp_reuse_port => {
                let (socket, shared_port) =
                    lock(&shared.port_manager).bind_shared(ip, port, port_offset, flags)?;

                (socket, None, Some(shared_port), port)
            }
            None => (
                PortManager::bind(protocol, ip, port, flags)?,
                None,
                None,
                port,
            ),
        };
        // From now on, the port is released in case of failure.
        let mut this = Self {
            socket_id: None,
            protocol,
            local_ip: ip.ip,
            local_port,
            port_range_key,
            shared_port,
            shared: Rc::clone(shared),
        };
        let socket_error =
            |error: io::Error| ms_new_error!(FUNC, "cannot get or set socket buffer size: {error}");

        if info.send_buffer_size != 0 {
            socket
                .set_send_buffer_size(to_buffer_size(info.send_buffer_size)?)
                .map_err(socket_error)?;
        }

        if info.recv_buffer_size != 0 {
            socket
                .set_recv_buffer_size(to_buffer_size(info.recv_buffer_size)?)
                .map_err(socket_error)?;
        }

        ms_debug_tag!(
            Info,
            FUNC,
            "{protocol} socket buffer sizes [send:{}, recv:{}]",
            socket.send_buffer_size().map_err(socket_error)?,
            socket.recv_buffer_size().map_err(socket_error)?
        );

        this.socket_id = Some(
            match protocol {
                Protocol::Udp => shared.net.add_udp_socket(socket, owner),
                Protocol::Tcp => shared.net.add_tcp_server(
                    socket,
                    owner,
                    i64::from(info.tcp_validation_timeout_ms) * 1000,
                ),
            }
            .map_err(|error| ms_new_error!(FUNC, "cannot listen: {error}"))?,
        );

        Ok(this)
    }

    pub(crate) fn socket_id(&self) -> SocketId {
        self.socket_id.expect("it is always set once created")
    }

    pub(crate) fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub(crate) fn local_ip(&self) -> IpAddr {
        self.local_ip
    }

    pub(crate) fn local_port(&self) -> u16 {
        self.local_port
    }
}

impl Drop for ListenSocket {
    fn drop(&mut self) {
        // NOTE: It must be closed before its port is released.
        if let Some(socket_id) = self.socket_id {
            self.shared.net.close(socket_id, self.shared.clock.now_us());
        }

        if let Some(key) = &self.port_range_key {
            lock(&self.shared.port_manager).unbind(key, self.local_port);
        }

        if let Some(port) = self.shared_port {
            lock(&self.shared.port_manager).unbind_shared(port);
        }
    }
}

/// The operating system takes it as a signed integer.
fn to_buffer_size(size: u32) -> Result<usize> {
    i32::try_from(size)
        .map(|size| size as usize)
        .map_err(|_| ms_new_type_error!("to_buffer_size", "invalid size: {size}"))
}
