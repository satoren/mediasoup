//! Response to the requests of statistics.

use crate::fbs::channel::ChannelRequestResponseBody;
use crate::fbs::rtc as fbs;

pub(crate) use fbs::StatsCollectorStatsData as Stats;

/// They are ordered by type, as in the union.
pub(crate) fn stats_response(mut stats: Vec<Stats>) -> ChannelRequestResponseBody {
    stats.sort_by_key(position);

    ChannelRequestResponseBody::StatsCollectorGetStatsResponse(Box::new(
        fbs::StatsCollectorGetStatsResponse {
            stats: stats
                .into_iter()
                .map(|data| fbs::StatsCollectorStats { data })
                .collect(),
        },
    ))
}

fn position(stats: &Stats) -> usize {
    match stats {
        Stats::TransportStats(_) => 0,
        Stats::TransportTupleStats(_) => 1,
        Stats::DtlsCertificateStats(_) => 2,
        Stats::InboundRtpStats(_) => 3,
        Stats::RemoteOutboundRtpStats(_) => 4,
        Stats::OutboundRtpStats(_) => 5,
        Stats::RemoteInboundRtpStats(_) => 6,
        Stats::CodecStats(_) => 7,
        Stats::SctpTransportStats(_) => 8,
        Stats::DataProducerStats(_) => 9,
        Stats::DataConsumerStats(_) => 10,
    }
}
