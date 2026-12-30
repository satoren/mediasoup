//! Media entities.

// NOTE: Most of these modules are not used by any Transport yet. Remove it once they all are.
#![allow(dead_code)]

pub(crate) mod bwe;
pub(crate) mod consts;
pub(crate) mod dtls;
pub(crate) mod ice;
pub(crate) mod listen_socket;
pub(crate) mod port_manager;
pub(crate) mod rate_calculator;
pub(crate) mod remote_capture_time_estimator;
pub(crate) mod remote_clock_offset_estimator;
pub(crate) mod router;
pub(crate) mod rtcp;
pub(crate) mod rtp;
pub(crate) mod rtt_calculator;
pub(crate) mod sctp;
pub(crate) mod srtp;
pub(crate) mod web_rtc_server;
