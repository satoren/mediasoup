//! Response to the requests of statistics.

use crate::fbs::channel::ChannelRequestResponseBody;
use crate::fbs::rtc as fbs;

pub(crate) use fbs::StatsCollectorStatsData as Stats;

pub(crate) fn stats_response(stats: Vec<Stats>) -> ChannelRequestResponseBody {
    ChannelRequestResponseBody::StatsCollectorGetStatsResponse(Box::new(
        fbs::StatsCollectorGetStatsResponse {
            stats: stats
                .into_iter()
                .map(|data| fbs::StatsCollectorStats { data })
                .collect(),
        },
    ))
}
