//! Response to the requests of statistics.

use crate::channel::ResponseData;

pub(crate) use mediasoup_types::Stats;

/// They are ordered by type.
pub(crate) fn stats_response(mut stats: Vec<Stats>) -> ResponseData {
    stats.sort_by_key(position);

    ResponseData::Stats(stats)
}

fn position(stats: &Stats) -> usize {
    match stats {
        Stats::Transport(_) => 0,
        Stats::Tuple(_) => 1,
        Stats::Certificate(_) => 2,
        Stats::InboundRtp(_) => 3,
        Stats::RemoteOutboundRtp(_) => 4,
        Stats::OutboundRtp(_) => 5,
        Stats::RemoteInboundRtp(_) => 6,
        Stats::Codec(_) => 7,
        Stats::SctpTransport(_) => 8,
        Stats::DataProducer(_) => 9,
        Stats::DataConsumer(_) => 10,
        // It is marked as non exhaustive.
        _ => usize::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mediasoup_types::{CertificateStats, DtlsFingerprintAlgorithm, TransportStats};

    /// Regardless of the order in which they are given, which is kept within the same type.
    #[test]
    fn stats_are_sorted_by_type() {
        let transport = Stats::Transport(TransportStats::default());
        let certificate = |id: &str| {
            Stats::Certificate(CertificateStats {
                id: id.to_owned(),
                timestamp: 0,
                fingerprint: String::new(),
                fingerprint_algorithm: DtlsFingerprintAlgorithm::Sha256,
                base64_certificate: String::new(),
            })
        };

        assert_eq!(
            stats_response(vec![certificate("b"), transport.clone(), certificate("a")]),
            ResponseData::Stats(vec![transport, certificate("b"), certificate("a")])
        );
    }
}
