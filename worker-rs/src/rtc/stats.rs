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

#[cfg(test)]
mod tests {
    use super::*;

    /// Regardless of the order in which they are given, which is kept within the same type.
    #[test]
    fn stats_are_sorted_by_type() {
        let transport = |id: &str| {
            Stats::TransportTupleStats(Box::new(fbs::TransportTupleStats {
                id: id.to_owned(),
                ..Default::default()
            }))
        };
        let sorted = vec![
            Stats::TransportStats(Box::default()),
            transport("b"),
            transport("a"),
            Stats::DtlsCertificateStats(Box::default()),
            Stats::InboundRtpStats(Box::default()),
            Stats::RemoteOutboundRtpStats(Box::default()),
            Stats::OutboundRtpStats(Box::default()),
            Stats::RemoteInboundRtpStats(Box::default()),
            Stats::CodecStats(Box::default()),
            Stats::SctpTransportStats(Box::default()),
            Stats::DataProducerStats(Box::default()),
            Stats::DataConsumerStats(Box::default()),
        ];
        let mut unsorted = sorted.clone();

        unsorted.reverse();
        // Those of the same type.
        unsorted.swap(9, 10);

        let ChannelRequestResponseBody::StatsCollectorGetStatsResponse(response) =
            stats_response(unsorted)
        else {
            panic!("not stats");
        };
        let stats: Vec<_> = response.stats.into_iter().map(|stats| stats.data).collect();

        assert_eq!(stats, sorted);
    }
}
