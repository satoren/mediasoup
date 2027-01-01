//! RTP packets, streams and codecs.

pub(crate) mod codecs;
pub(crate) mod consumer_mapping;
pub(crate) mod packet;
pub(crate) mod packet_pool;
pub(crate) mod parameters;
pub(crate) mod red;
pub(crate) mod retransmission_buffer;
pub(crate) mod rtp_rate_calculator;
pub(crate) mod rtp_stream;
pub(crate) mod rtp_stream_recv;
pub(crate) mod rtp_stream_send;
pub(crate) mod rtx_stream_recv;
