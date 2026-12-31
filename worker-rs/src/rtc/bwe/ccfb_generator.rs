//! Generation of congestion control feedback (RFC 8888), so that the remote sender can estimate the
//! bandwidth and react to the congestion marks of L4S routers.

use super::receiver_transport_congestion_controller::ReceivedRtpPacket;
use crate::logger::ms_debug_tag;
use crate::rtc::consts::{IPV4_HEADER_SIZE, UDP_HEADER_SIZE};
use crate::rtc::ecn::Ecn;
use crate::rtc::rtcp::{Ccfb, CcfbArrival, CcfbStream};
use crate::utils::time::Ntp;
use std::collections::BTreeMap;

const MS_CLASS: &str = "RTC::BWE::CcfbGenerator";

/// Limits of the time between feedback packets.
const MIN_SEND_INTERVAL_US: i64 = 25_000;
const MAX_SEND_INTERVAL_US: i64 = 250_000;
/// Time given to a frame to be completely received before reporting about it.
const MAX_WAIT_FOR_MARKER_US: i64 = 25_000;
/// Maximum bitrate used by the feedback.
const MAX_FEEDBACK_BITRATE: i64 = 500_000;
/// Bytes that can be sent over that bitrate before being strictly limited to it.
const MAX_DEBT: i64 = MAX_FEEDBACK_BITRATE * MAX_SEND_INTERVAL_US / 8_000_000;
/// IPv4, UDP and SRTCP (authentication tag and index).
const FEEDBACK_PACKET_OVERHEAD: usize = IPV4_HEADER_SIZE + UDP_HEADER_SIZE + 14;

/// Number of sequence numbers before the highest one that may still be reported.
const REORDERING_WINDOW: i64 = 64;
/// Maximum distance between consecutive packets, beyond which they are not taken as lost. Sequence
/// numbers are up to the remote endpoint, and reporting lost packets takes as much as received ones.
const MAX_JUMP: i64 = 1024;
/// Streams are forgotten if nothing is received for this time.
const STREAM_TIMEOUT_US: i64 = 60_000_000;
/// Packets of others are not reported. SSRCs are up to the remote endpoint so they must be limited.
const MAX_STREAMS: usize = 1024;

#[derive(Debug, Clone, Copy)]
struct Arrival {
    at_us: i64,
    ecn: Ecn,
}

/// Packets of a stream, by unwrapped sequence number.
#[derive(Debug)]
struct Stream {
    arrivals: BTreeMap<i64, Arrival>,
    /// Older ones are ignored since they are forgotten.
    oldest_sequence_number: i64,
    highest_sequence_number: i64,
    /// First one of the next report. It is higher than the highest one if there is nothing to report.
    next_sequence_number: i64,
    /// Whether some packet was ignored since the last report due to its sequence number.
    ignored_packets: bool,
    last_received_us: i64,
}

impl Stream {
    fn new(sequence_number: u16, now_us: i64) -> Self {
        let sequence_number = i64::from(sequence_number);

        Self {
            arrivals: BTreeMap::new(),
            // Those sent before the first one that arrives may come later.
            oldest_sequence_number: sequence_number - REORDERING_WINDOW + 1,
            highest_sequence_number: sequence_number,
            next_sequence_number: sequence_number,
            ignored_packets: false,
            last_received_us: now_us,
        }
    }

    fn receive_packet(&mut self, sequence_number: u16, arrival: Arrival) {
        // NOTE: Unwrap it against the highest one, so that they never differ by more than half of the
        // sequence number space.
        let sequence_number = self.highest_sequence_number
            + i64::from(sequence_number.wrapping_sub(self.highest_sequence_number as u16) as i16);

        self.last_received_us = arrival.at_us;

        if sequence_number < self.oldest_sequence_number
            || sequence_number - self.highest_sequence_number > MAX_JUMP
        {
            self.ignored_packets = true;

            return;
        }

        match self.arrivals.get_mut(&sequence_number) {
            None => {
                self.arrivals.insert(sequence_number, arrival);
            }
            // The arrival time of a duplicated packet is the one of its first copy, but it is marked
            // if any of them is.
            Some(first) if arrival.ecn == Ecn::Ce && first.ecn != Ecn::Ce => first.ecn = Ecn::Ce,
            Some(_) => return,
        }

        self.highest_sequence_number = self.highest_sequence_number.max(sequence_number);
        // It could be already reported in another way, so do it again.
        self.next_sequence_number = self.next_sequence_number.min(sequence_number);
    }

    fn num_pending_packets(&self) -> usize {
        // NOTE: It includes the first one, which is pending since it was created.
        (self.highest_sequence_number - self.next_sequence_number + 1) as usize
    }

    fn pending_len(&self) -> usize {
        match self.num_pending_packets() {
            0 => 0,
            num_packets => CcfbStream::len_with(num_packets),
        }
    }

    /// Next pending packets, up to the given number of them.
    fn take_report(&mut self, ssrc: u32, max_packets: usize, now_us: i64) -> CcfbStream {
        let first = self.next_sequence_number;
        let end = first + max_packets.min(self.num_pending_packets()) as i64;
        let mut report = CcfbStream::new(ssrc, first as u16);
        let mut arrivals = self.arrivals.range(first..end).peekable();

        for sequence_number in first..end {
            report.push(
                arrivals
                    .next_if(|(received, _)| **received == sequence_number)
                    .map(|(_, arrival)| CcfbArrival {
                        ecn: arrival.ecn,
                        offset_us: Some((now_us - arrival.at_us).max(0)),
                    }),
            );
        }

        self.next_sequence_number = end;

        report
    }

    /// Everything pending was reported. Returns whether the stream must be kept.
    fn reported(&mut self, has_reported_packets: bool, now_us: i64) -> bool {
        // If all packets are ignored, most likely the sender started again from another one.
        if std::mem::take(&mut self.ignored_packets) && !has_reported_packets {
            return false;
        }

        self.oldest_sequence_number = self
            .oldest_sequence_number
            .max(self.highest_sequence_number - REORDERING_WINDOW + 1);
        self.arrivals = self.arrivals.split_off(&self.oldest_sequence_number);

        now_us - self.last_received_us < STREAM_TIMEOUT_US
    }
}

/// It keeps the arrival of each packet and reports about them once a whole frame was received or
/// shortly after.
#[derive(Debug)]
pub(crate) struct CcfbGenerator {
    max_rtcp_packet_len: usize,
    rtcp_sender_ssrc: u32,
    /// Difference between NTP time and the local clock.
    ntp_offset_us: i64,
    streams: BTreeMap<u32, Stream>,
    /// Length of the reports about all the pending packets.
    pending_len: usize,
    /// `None` if nothing was received since the last feedback.
    first_received_us: Option<i64>,
    marker_received: bool,
    last_sent_us: Option<i64>,
    /// Feedback cannot be sent before.
    next_allowed_us: i64,
    /// Bytes sent over the maximum bitrate.
    debt: i64,
}

impl CcfbGenerator {
    pub(crate) fn new(
        max_rtcp_packet_len: usize,
        rtcp_sender_ssrc: u32,
        ntp_offset_us: i64,
    ) -> Self {
        Self {
            max_rtcp_packet_len,
            rtcp_sender_ssrc,
            ntp_offset_us,
            streams: BTreeMap::new(),
            pending_len: 0,
            first_received_us: None,
            marker_received: false,
            last_sent_us: None,
            next_allowed_us: i64::MIN,
            debt: 0,
        }
    }

    /// Returns feedback about the previous packets if there is no room for this one. If too much feedback
    /// was already sent, they are not reported.
    pub(crate) fn receive_packet(
        &mut self,
        packet: &ReceivedRtpPacket,
        received_at_us: i64,
        now_us: i64,
    ) -> Vec<Ccfb> {
        // The most that any packet needs, not taking lost packets into account.
        let feedback = if self.pending_len + CcfbStream::len_with(1) > self.max_streams_len() {
            if self.debt_at(now_us) + self.pending_len as i64 <= MAX_DEBT {
                self.generate_feedback(now_us)
            } else {
                self.discard_pending_packets();

                Vec::new()
            }
        } else {
            Vec::new()
        };
        let num_streams = self.streams.len();
        let is_new = !self.streams.contains_key(&packet.ssrc);

        if is_new && num_streams >= MAX_STREAMS {
            ms_debug_tag!(
                Bwe,
                "ReceivePacket",
                "too many streams, packet not reported [ssrc:{}]",
                packet.ssrc
            );

            return feedback;
        }

        let stream = self
            .streams
            .entry(packet.ssrc)
            .or_insert_with(|| Stream::new(packet.sequence_number, received_at_us));

        if !is_new {
            self.pending_len -= stream.pending_len();
        }

        stream.receive_packet(
            packet.sequence_number,
            Arrival {
                at_us: received_at_us,
                ecn: packet.ecn,
            },
        );
        self.pending_len += stream.pending_len();
        self.first_received_us.get_or_insert(now_us);
        self.marker_received |= packet.marker;

        feedback
    }

    /// The stream is over.
    pub(crate) fn remove_stream(&mut self, ssrc: u32) {
        if let Some(stream) = self.streams.remove(&ssrc) {
            self.pending_len -= stream.pending_len();
        }
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        let first_received_us = self.first_received_us?;

        Some(self.next_allowed_us.max(if self.marker_received {
            first_received_us
        } else {
            first_received_us + MAX_WAIT_FOR_MARKER_US
        }))
    }

    /// Returns the feedback packets to be sent.
    pub(crate) fn handle_timeout(&mut self, now_us: i64) -> Vec<Ccfb> {
        if self.next_timeout().is_some_and(|next_us| next_us <= now_us) {
            self.generate_feedback(now_us)
        } else {
            Vec::new()
        }
    }

    fn max_streams_len(&self) -> usize {
        self.max_rtcp_packet_len.saturating_sub(Ccfb::MIN_LEN)
    }

    fn generate_feedback(&mut self, now_us: i64) -> Vec<Ccfb> {
        let max_len = self.max_streams_len();
        let mut packets = Vec::new();
        let mut reports = Vec::new();
        let mut len = 0;
        let new_packet = |streams| Ccfb {
            sender_ssrc: self.rtcp_sender_ssrc,
            streams,
            report_timestamp: Ntp::from_time_us(now_us + self.ntp_offset_us).to_compact(),
        };

        self.streams.retain(|ssrc, stream| {
            let has_pending_packets = stream.num_pending_packets() > 0;

            while stream.num_pending_packets() > 0 {
                let max_packets = CcfbStream::max_packets(max_len - len);

                if max_packets > 0 {
                    let report = stream.take_report(*ssrc, max_packets, now_us);

                    len += CcfbStream::len_with(report.packets().count());
                    reports.push(report);
                } else if len > 0 {
                    packets.push(new_packet(std::mem::take(&mut reports)));
                    len = 0;
                } else {
                    // NOTE: Nothing fits at all, which does not happen with any sensible maximum.
                    break;
                }
            }

            stream.reported(has_pending_packets, now_us)
        });

        if !reports.is_empty() {
            packets.push(new_packet(reports));
        }

        self.pending_len = 0;
        self.first_received_us = None;
        self.marker_received = false;
        self.feedback_sent(&packets, now_us);

        packets
    }

    fn discard_pending_packets(&mut self) {
        for stream in self.streams.values_mut() {
            stream.next_sequence_number = stream.highest_sequence_number + 1;
        }

        self.pending_len = 0;
    }

    /// Bytes sent over the maximum bitrate once the elapsed time is taken into account.
    fn debt_at(&self, now_us: i64) -> i64 {
        let elapsed_us = self.last_sent_us.map_or(0, |last_us| {
            (now_us - last_us).clamp(0, MAX_SEND_INTERVAL_US)
        });

        (self.debt - elapsed_us * MAX_FEEDBACK_BITRATE / 8_000_000).max(0)
    }

    /// Decides when feedback can be sent again.
    fn feedback_sent(&mut self, packets: &[Ccfb], now_us: i64) {
        use crate::rtc::rtcp::RtcpPacket;

        if packets.is_empty() {
            return;
        }

        let len: usize = packets
            .iter()
            .map(|packet| packet.len() + FEEDBACK_PACKET_OVERHEAD)
            .sum();

        self.debt = self.debt_at(now_us) + len as i64;
        self.last_sent_us = Some(now_us);
        self.next_allowed_us = now_us
            + (self.debt * 8_000_000 / MAX_FEEDBACK_BITRATE)
                .clamp(MIN_SEND_INTERVAL_US, MAX_SEND_INTERVAL_US);
        self.debt = self.debt.min(MAX_DEBT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::rtcp::RtcpPacket;

    const START_US: i64 = 100_000_000;
    const NTP_OFFSET_US: i64 = 3_900_000_000_000_000;
    const MS: i64 = 1000;

    fn generator() -> CcfbGenerator {
        CcfbGenerator::new(1200, 1234, NTP_OFFSET_US)
    }

    fn packet(ssrc: u32, sequence_number: u16, ecn: Ecn) -> ReceivedRtpPacket {
        ReceivedRtpPacket {
            ssrc,
            sequence_number,
            marker: false,
            ecn,
            is_video: true,
            len: 1000,
            payload_len: 980,
            wide_sequence_number: None,
            abs_send_time: None,
        }
    }

    /// Sequence number and offset in milliseconds.
    type Reported = (u16, Option<i64>);

    impl CcfbGenerator {
        fn receive(&mut self, ssrc: u32, sequence_number: u16, now_us: i64) {
            assert_eq!(
                self.receive_packet(&packet(ssrc, sequence_number, Ecn::Ect1), now_us, now_us),
                []
            );
        }

        /// Sequence numbers of each stream along with the offsets in milliseconds. They are
        /// truncated to units a bit shorter than a millisecond.
        fn report(&mut self, now_us: i64) -> Vec<(u32, Vec<Reported>)> {
            self.generate_feedback(now_us)
                .iter()
                .flat_map(|packet| &packet.streams)
                .map(|stream| {
                    (
                        stream.ssrc,
                        stream
                            .packets()
                            .map(|(sequence_number, arrival)| {
                                (
                                    sequence_number,
                                    arrival
                                        .map(|arrival| (arrival.offset_us.unwrap() + MS - 1) / MS),
                                )
                            })
                            .collect(),
                    )
                })
                .collect()
        }
    }

    #[test]
    fn when_feedback_is_sent() {
        let mut generator = generator();

        assert_eq!(generator.next_timeout(), None);
        generator.receive(1, 1, START_US);
        generator.receive(1, 2, START_US + 5 * MS);
        // The frame may not be complete.
        assert_eq!(generator.next_timeout(), Some(START_US + 25 * MS));
        assert_eq!(generator.handle_timeout(START_US + 24 * MS), []);
        assert_eq!(generator.handle_timeout(START_US + 25 * MS).len(), 1);
        assert_eq!(generator.next_timeout(), None);

        // Now it is complete, but it is too early.
        let last_sent_us = START_US + 25 * MS;

        generator.receive_packet(
            &ReceivedRtpPacket {
                marker: true,
                ..packet(1, 3, Ecn::NotEct)
            },
            last_sent_us + MS,
            last_sent_us + MS,
        );
        assert_eq!(generator.next_timeout(), Some(last_sent_us + 25 * MS));
        generator.handle_timeout(last_sent_us + 25 * MS);

        // Without waiting for others.
        let now_us = last_sent_us + 200 * MS;

        generator.receive_packet(
            &ReceivedRtpPacket {
                marker: true,
                ..packet(1, 4, Ecn::NotEct)
            },
            now_us,
            now_us,
        );
        assert!(generator.next_timeout().unwrap() <= now_us);
    }

    #[test]
    fn feedback() {
        let mut generator = generator();

        generator.receive(2, 65535, START_US);
        generator.receive(1, 7, START_US + 10 * MS);
        generator.receive(2, 1, START_US + 20 * MS);

        let packets = generator.handle_timeout(START_US + 25 * MS);

        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].sender_ssrc, 1234);
        assert_eq!(
            packets[0].report_timestamp,
            Ntp::from_time_us(START_US + 25 * MS + NTP_OFFSET_US).to_compact()
        );
        assert_eq!(
            packets[0].streams[0]
                .packets()
                .next()
                .unwrap()
                .1
                .unwrap()
                .ecn,
            Ecn::Ect1
        );

        let mut generator = self::generator();

        generator.receive(2, 65535, START_US);
        generator.receive(1, 7, START_US + 10 * MS);
        generator.receive(2, 1, START_US + 20 * MS);
        assert_eq!(
            generator.report(START_US + 25 * MS),
            [
                (1, vec![(7, Some(15))]),
                (2, vec![(65535, Some(25)), (0, None), (1, Some(5))]),
            ]
        );
        assert_eq!(generator.report(START_US + 50 * MS), []);

        // Those lost between two reports.
        generator.receive(1, 9, START_US + 50 * MS);
        assert_eq!(
            generator.report(START_US + 50 * MS),
            [(1, vec![(8, None), (9, Some(0))])]
        );
        // A late one is reported again along with the following ones, which are still received.
        generator.receive(1, 6, START_US + 60 * MS);
        assert_eq!(
            generator.report(START_US + 60 * MS),
            [(
                1,
                vec![(6, Some(0)), (7, Some(50)), (8, None), (9, Some(10))]
            )]
        );
    }

    #[test]
    fn duplicated_packets() {
        // Marks of each copy and the reported one.
        for (marks, expected) in [
            ([Ecn::Ect1, Ecn::NotEct], None),
            ([Ecn::Ce, Ecn::Ect1], None),
            ([Ecn::Ce, Ecn::Ce], None),
            // Something new to report.
            ([Ecn::Ect1, Ecn::Ce], Some(Ecn::Ce)),
        ] {
            let mut generator = generator();

            generator.receive_packet(&packet(1, 1, marks[0]), START_US, START_US);
            generator.generate_feedback(START_US);
            generator.receive_packet(&packet(1, 1, marks[1]), START_US + MS, START_US + MS);

            let packets = generator.generate_feedback(START_US + 500 * MS);
            let reported = packets.first().map(|packet| {
                let arrival = packet.streams[0].packets().next().unwrap().1.unwrap();

                // The one of the first copy.
                assert_eq!(arrival.offset_us, Some(500 * MS));

                arrival.ecn
            });

            assert_eq!(reported, expected, "{marks:?}");
        }
    }

    #[test]
    fn old_packets_are_ignored() {
        let mut generator = generator();

        generator.receive(1, 100, START_US);
        generator.receive(1, 200, START_US);
        generator.report(START_US);
        generator.receive(1, 136, START_US);
        assert_eq!(generator.pending_len, 0);
        generator.receive(1, 201, START_US);
        assert_eq!(generator.report(START_US), [(1, vec![(201, Some(0))])]);
        // It is the oldest one of the window.
        generator.receive(1, 138, START_US);
        assert_eq!(generator.report(START_US)[0].1.len(), 64);
    }

    #[test]
    fn restarted_streams() {
        for sequence_number in [10_000, 40_000] {
            let mut generator = generator();

            generator.receive(1, 20_000, START_US);
            generator.report(START_US);
            generator.receive(1, sequence_number, START_US);
            assert_eq!(generator.report(START_US), []);
            generator.receive(1, sequence_number + 1, START_US);
            assert_eq!(
                generator.report(START_US),
                [(1, vec![(sequence_number + 1, Some(0))])]
            );
        }
    }

    #[test]
    fn many_lost_packets() {
        let mut generator = generator();

        generator.receive(1, 0, START_US);
        generator.receive(2, 0, START_US);
        generator.receive(1, 1024, START_US);

        let packets = generator.generate_feedback(START_US);

        assert!(packets.iter().all(|packet| packet.len() <= 1200));
        assert_eq!(packets[0].len(), 1200);

        let sequence_numbers: Vec<_> = packets
            .iter()
            .flat_map(|packet| &packet.streams)
            .filter(|stream| stream.ssrc == 1)
            .flat_map(|stream| stream.packets().map(|(sequence_number, _)| sequence_number))
            .collect();

        assert_eq!(sequence_numbers, (0..=1024).collect::<Vec<_>>());
        // It takes a while to compensate them.
        generator.receive(1, 1025, START_US);
        assert_eq!(
            generator.next_timeout(),
            Some(START_US + generator.debt * 8 * MS / 500)
        );
    }

    /// The remote endpoint cannot make us send much more than what it sends.
    #[test]
    fn feedback_is_limited() {
        let mut generator = generator();
        let mut len = 0;

        // A packet per millisecond.
        for index in 0..10_000 {
            let now_us = START_US + i64::from(index) * MS;
            let packet = packet(1, (index as u16).wrapping_mul(1024), Ecn::Ect1);

            len += generator
                .receive_packet(&packet, now_us, now_us)
                .into_iter()
                .chain(generator.handle_timeout(now_us))
                .map(|packet| packet.len())
                .sum::<usize>();
        }

        assert!(len < 11 * 500_000 / 8, "{len}");
    }

    /// The deadline is always close to the current time.
    #[test]
    fn first_packet_with_marker() {
        let mut generator = generator();

        generator.receive_packet(
            &ReceivedRtpPacket {
                marker: true,
                ..packet(1, 1, Ecn::Ect1)
            },
            START_US,
            START_US,
        );
        assert_eq!(generator.next_timeout(), Some(START_US));
        assert_eq!(generator.handle_timeout(START_US).len(), 1);
    }

    /// Nothing waits if it does not fit.
    #[test]
    fn full_packets() {
        let mut generator = generator();
        let mut num_reported = 0;

        for index in 0..2000u32 {
            let packets = generator.receive_packet(
                &packet(index % 7, (index / 7) as u16, Ecn::Ce),
                START_US,
                START_US,
            );

            assert!(packets.len() <= 1);

            for packet in packets {
                assert!((1100..=1200).contains(&packet.len()), "{}", packet.len());
                num_reported += packet
                    .streams
                    .iter()
                    .map(|stream| stream.packets().count())
                    .sum::<usize>();
            }

            assert_eq!(
                generator.pending_len,
                generator
                    .streams
                    .values()
                    .map(Stream::pending_len)
                    .sum::<usize>()
            );
        }

        assert!((1400..2000).contains(&num_reported));
    }

    #[test]
    fn streams_are_forgotten() {
        let mut generator = generator();

        for ssrc in 0..2 * MAX_STREAMS as u32 {
            generator.receive_packet(&packet(ssrc, 1, Ecn::NotEct), START_US, START_US);
        }

        assert_eq!(generator.streams.len(), MAX_STREAMS);
        generator.remove_stream(7);
        assert_eq!(generator.streams.len(), MAX_STREAMS - 1);
        generator.generate_feedback(START_US);
        generator.receive(1, 2, START_US + STREAM_TIMEOUT_US);
        generator.generate_feedback(START_US + STREAM_TIMEOUT_US);
        assert_eq!(generator.streams.len(), 1);
        generator.remove_stream(1);
        assert_eq!((generator.pending_len, generator.streams.len()), (0, 0));
    }

    /// Nothing breaks no matter what is received.
    #[test]
    fn random_packets() {
        let mut generator = generator();
        let mut random = 1u32;
        let mut now_us = START_US;

        for _ in 0..200_000 {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);

            let sequence_number = if random & 0x100 == 0 {
                (random >> 16) as u16
            } else {
                (now_us / MS) as u16
            };

            generator.receive_packet(
                &packet(random >> 30, sequence_number, Ecn::from_bits(random as u8)),
                now_us,
                now_us,
            );
            now_us += i64::from(random >> 20 & 0xFFF);

            for packet in generator.handle_timeout(now_us) {
                assert!(packet.len() <= 1200);
            }

            assert!(generator
                .streams
                .values()
                .all(|stream| stream.arrivals.len() < 1000));
        }
    }
}
