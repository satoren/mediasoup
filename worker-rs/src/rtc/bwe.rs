//! Bandwidth estimation.

pub(crate) mod aimd_rate_control;
pub(crate) mod alr_detector;
pub(crate) mod bitrate_allocator;
pub(crate) mod bitrate_prober;
pub(crate) mod ccfb_adapter;
pub(crate) mod ccfb_generator;
pub(crate) mod delay_based_bwe;
pub(crate) mod ect1_policy;
pub(crate) mod feedback_adapter;
pub(crate) mod inter_arrival;
pub(crate) mod inter_arrival_delta;
pub(crate) mod interval_budget;
pub(crate) mod l4s_controller;
pub(crate) mod link_capacity_estimator;
#[cfg(test)]
mod link_simulator;
pub(crate) mod loss_based_controller;
pub(crate) mod outage_detector;
pub(crate) mod overuse_detector;
pub(crate) mod overuse_estimator;
pub(crate) mod pacer;
pub(crate) mod probe_bitrate_estimator;
pub(crate) mod probe_controller;
pub(crate) mod probe_packet_generator;
pub(crate) mod probing_scheduler;
pub(crate) mod receiver_transport_congestion_controller;
pub(crate) mod remb_generator;
pub(crate) mod remote_bitrate_estimator_abs_send_time;
pub(crate) mod retransmission_limiter;
pub(crate) mod robust_throughput_estimator;
pub(crate) mod send_packet_history;
pub(crate) mod sender_transport_congestion_controller;
pub(crate) mod target_rate_controller;
pub(crate) mod transport_wide_cc_feedback_generator;
pub(crate) mod trendline_estimator;
pub(crate) mod types;
