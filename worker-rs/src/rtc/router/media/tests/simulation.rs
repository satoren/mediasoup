//! Whole Routers whose viewers are behind limited links, in virtual time. It tells how the media is seen
//! in lots of different conditions, rather than in the ones that each fix was made for.
//!
//! Results change a bit each time, since the Worker uses some random numbers.
//!
//! What is simulated is just what is outside of the Worker: browsers that send simulcast, links, and
//! browsers that decode what arrives.

mod link;
mod report;
mod scenario;
mod sender;
mod viewer;

use super::*;
use link::Link;
use report::Report;
use scenario::{Scenario, Source};
use sender::Sender;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use viewer::Viewer;

const MS: i64 = 1000;
/// Time that the estimate has to grow before anything is measured.
const WARM_UP_MS: i64 = 8000;
const RTP_HEADERS_LEN: usize = 28;

/// Index of a viewer.
type ViewerId = usize;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    /// A frame is captured, which all the senders do at once.
    Frame,
    /// A packet of a sender reaches the Router.
    Media(Vec<u8>),
    KeyFrameRequest(u32),
    SenderReports,
    /// A packet reaches a viewer.
    Arrival(ViewerId, Vec<u8>),
    ViewerTimer(ViewerId),
    /// RTCP of a viewer reaches the Router.
    Feedback(ViewerId, Vec<u8>),
    /// The queue of the links is measured.
    Sample,
}

struct Simulation {
    tester: Tester,
    start_us: i64,
    events: BinaryHeap<Reverse<(i64, u64, Event)>>,
    num_events: u64,
    senders: Vec<Sender>,
    viewers: Vec<(Viewer, Link)>,
    /// Whether to print what happens to the first viewer.
    trace: bool,
}

impl Simulation {
    fn run(scenario: &Scenario) -> Report {
        let mut this = Self::new(scenario);
        let end_us = this.start_us + (WARM_UP_MS + scenario.duration_ms) * MS;

        for event in [Event::Frame, Event::SenderReports, Event::Sample] {
            this.schedule(this.start_us, event);
        }

        for viewer in 0..this.viewers.len() {
            this.schedule(this.start_us, Event::ViewerTimer(viewer));
        }

        while let Some(Reverse((at_us, _, event))) = this.events.pop() {
            if at_us > end_us {
                break;
            }

            this.advance_to(at_us);
            this.handle(event, scenario);
            this.transmit();
        }

        let duration_ms = scenario.duration_ms;
        let key_frames = this
            .senders
            .iter()
            .map(|sender| sender.num_key_frames)
            .sum::<usize>() as f64
            / this.senders.len() as f64;

        Report::new(
            scenario,
            key_frames * 1000.0 / (WARM_UP_MS + duration_ms) as f64,
            &this.viewers,
            this.start_us + WARM_UP_MS * MS,
            end_us,
        )
    }

    fn new(scenario: &Scenario) -> Self {
        let mut tester = Tester::new();

        // Otherwise most of the time is spent in them.
        settings::apply(settings::Settings::default()).unwrap();
        logger::set_channel(None);

        let senders: Vec<_> = (0..scenario.num_videos)
            .map(|index| Sender::new(index, scenario))
            .collect();

        for sender in &senders {
            tester.produce(sender.produce_request());
        }

        let viewers = (0..scenario.num_viewers)
            .map(|index| {
                let viewer = Viewer::new(index, &mut tester, &senders, scenario);

                (viewer, Link::new(scenario, index, tester.now_us))
            })
            .collect();

        Self {
            start_us: tester.now_us,
            tester,
            events: BinaryHeap::new(),
            num_events: 0,
            senders,
            viewers,
            trace: std::env::var_os("TRACE").is_some(),
        }
    }

    fn schedule(&mut self, at_us: i64, event: Event) {
        // Those at the same time happen in order.
        self.num_events += 1;
        self.events.push(Reverse((at_us, self.num_events, event)));
    }

    fn advance_to(&mut self, at_us: i64) {
        while self.tester.run_next_timer(at_us) {
            self.transmit();
        }

        self.tester.now_us = at_us;
    }

    /// Takes whatever the Router has just sent.
    fn transmit(&mut self) {
        let now_us = self.tester.now_us;

        for index in 0..self.viewers.len() {
            while let Some(data) = self.viewers[index].0.sent_by_router() {
                let is_media = Packet::is_rtp(&data);

                if let Some(arrival_us) =
                    self.viewers[index]
                        .1
                        .send(data.len() + RTP_HEADERS_LEN, is_media, now_us)
                {
                    self.schedule(arrival_us, Event::Arrival(index, data));
                }
            }
        }

        for packet in self.tester.take().rtcp {
            if let rtcp::Packet::Pli(pli) = packet {
                self.schedule(
                    now_us + sender::DELAY_US,
                    Event::KeyFrameRequest(pli.media_ssrc),
                );
            }
        }
    }

    fn handle(&mut self, event: Event, scenario: &Scenario) {
        let now_us = self.tester.now_us;

        match event {
            Event::Frame => {
                let packets: Vec<_> = self
                    .senders
                    .iter_mut()
                    .flat_map(|sender| sender.capture(now_us - self.start_us))
                    .collect();

                for (delay_us, data) in packets {
                    self.schedule(now_us + delay_us, Event::Media(data));
                }

                self.schedule(now_us + sender::FRAME_INTERVAL_US, Event::Frame);
            }
            Event::Media(data) => self.tester.receive(&Packet::parse(data).unwrap()),
            Event::KeyFrameRequest(ssrc) => {
                for sender in &mut self.senders {
                    sender.request_key_frame(ssrc, now_us);
                }
            }
            Event::SenderReports => {
                let reports: Vec<_> = self
                    .senders
                    .iter()
                    .flat_map(|sender| sender.reports(now_us - self.start_us))
                    .collect();

                for report in reports {
                    self.tester.receive_rtcp("send", report);
                }

                self.schedule(now_us + 500 * MS, Event::SenderReports);
            }
            Event::Arrival(index, data) => {
                self.viewers[index]
                    .0
                    .receive(data, now_us, now_us - self.start_us);
                self.send_feedback(index, scenario);
            }
            Event::ViewerTimer(index) => {
                self.viewers[index].0.handle_timeout(now_us);
                self.send_feedback(index, scenario);
                self.schedule(
                    now_us + viewer::TIMER_INTERVAL_US,
                    Event::ViewerTimer(index),
                );
            }
            Event::Feedback(index, data) => {
                let id = self.viewers[index].0.id.clone();

                for packet in rtcp::CompoundPacket::parse(&data).unwrap().packets {
                    self.tester.receive_rtcp(&id, packet);
                }
            }
            Event::Sample => {
                for (_, link) in &mut self.viewers {
                    link.sample(now_us);
                }
                if self.trace && (now_us - self.start_us) % (500 * MS) == 0 {
                    self.print_state();
                }

                self.schedule(now_us + link::SAMPLE_INTERVAL_US, Event::Sample);
            }
        }
    }

    fn print_state(&self) {
        const INTERVAL_US: i64 = 500 * MS;

        let now_us = self.tester.now_us;
        let (viewer, link) = &self.viewers[0];
        let bwe = &self.tester.router.transports[self.tester.transport(&viewer.id)].bwe;
        let available_bitrate = bwe
            .sender
            .as_ref()
            .map_or(0, |sender| sender.controller.available_bitrate());
        let sent_bytes: usize = link
            .sent
            .iter()
            .rev()
            .take_while(|(at_us, ..)| *at_us > now_us - INTERVAL_US)
            .map(|(_, len, _)| len)
            .sum();
        // Number of shown frames and the last layer of each video.
        let videos: Vec<_> = viewer
            .videos
            .iter()
            .map(|video| {
                let shown = video.shown.iter().rev();
                let num_shown = shown
                    .take_while(|it| it.at_us > now_us - INTERVAL_US)
                    .count();

                (num_shown, video.shown.last().map(|it| it.layer))
            })
            .collect();

        println!(
            "{:6} ms, kbps: capacity {:5} available {:5} sent {:5}, queue {:4} ms, shown {videos:?}",
            (now_us - self.start_us) / MS - WARM_UP_MS,
            link.capacity(now_us) / 1000,
            available_bitrate / 1000,
            sent_bytes as i64 * 8 * 1000 / INTERVAL_US,
            link.queue.last().unwrap().1 / MS,
        );
    }

    fn send_feedback(&mut self, index: ViewerId, scenario: &Scenario) {
        let now_us = self.tester.now_us;

        for packet in self.viewers[index].0.take_rtcp() {
            let mut compound = rtcp::CompoundPacket::default();

            compound.push(packet);
            self.schedule(
                now_us + scenario.delay_ms * MS,
                Event::Feedback(index, compound.to_vec()),
            );
        }
    }
}

/// What the simulation is expected to be at least. Otherwise what it tells about worse links is useless.
#[test]
// What is sent through the loopback interface is not received right away everywhere.
#[cfg_attr(not(target_os = "linux"), ignore)]
fn stable_links() {
    for seed in (0..5).map(|index| index * 6) {
        let scenario = Scenario {
            loss_percent: 0,
            jitter_ms: 0,
            ..Scenario::random(Source::Camera, seed)
        };
        let report = Simulation::run(&scenario);

        assert_eq!(scenario.kind, scenario::Kind::Stable);
        assert!(report.fps > 19.0, "{scenario:?} {report:?}");
        assert!(report.frozen_s < 1.0, "{scenario:?} {report:?}");
        assert!(report.queue_s < 0.1, "{scenario:?} {report:?}");
    }
}

/// The video must come back soon once the link does.
#[test]
#[cfg_attr(not(target_os = "linux"), ignore)]
fn outages() {
    for seed in 0..5 {
        let scenario = Scenario {
            kind: scenario::Kind::Outage,
            capacities: vec![(0, 2_300_000), (2000, 30_000), (3700, 2_300_000)],
            loss_percent: 0,
            jitter_ms: 0,
            num_videos: 1,
            ..Scenario::random(Source::Camera, seed)
        };
        let report = Simulation::run(&scenario);

        // It includes the outage.
        assert!(report.longest_freeze_s < 3.0, "{scenario:?} {report:?}");
    }
}

/// The queue of the link must be drained soon, so that the key frames of the lower layers get through.
#[test]
#[cfg_attr(not(target_os = "linux"), ignore)]
fn sudden_falls() {
    // The estimate falls as much as in an outage if the second one is a tenth of the first one.
    for (capacity, max_queue_s, max_freeze_s) in [(1_000_000, 0.3, 1.6), (600_000, 1.6, 2.0)] {
        let reports: Vec<_> = (0..6)
            .map(|seed| {
                Simulation::run(&Scenario {
                    kind: scenario::Kind::Fall,
                    capacities: vec![(0, 7_600_000), (2000, capacity)],
                    loss_percent: 0,
                    jitter_ms: 0,
                    max_queue_ms: 300,
                    num_videos: 3,
                    num_viewers: 1,
                    ..Scenario::random(Source::Camera, seed)
                })
            })
            .collect();
        let average =
            |column: report::Column| reports.iter().map(column).sum::<f64>() / reports.len() as f64;
        let (queue_s, freeze_s) = (average(|it| it.queue_s), average(|it| it.longest_freeze_s));

        assert!(queue_s < max_queue_s, "{capacity} {reports:?}");
        assert!(freeze_s < max_freeze_s, "{capacity} {reports:?}");
    }
}

/// A screen must be seen if its lowest temporal layer fits in the link, even if its key frames take long
/// to go through.
#[test]
#[cfg_attr(not(target_os = "linux"), ignore)]
fn screen_in_narrow_links() {
    for (seed, capacity) in (0..).zip([1_500_000, 1_800_000, 2_100_000]) {
        let scenario = Scenario {
            kind: scenario::Kind::Stable,
            capacities: vec![(0, capacity)],
            loss_percent: 0,
            jitter_ms: 0,
            max_queue_ms: 300,
            num_viewers: 1,
            ..Scenario::random(Source::Screen, seed)
        };
        let report = Simulation::run(&scenario);

        assert!(report.fps > 3.0, "{scenario:?} {report:?}");
        assert!(report.frozen_s < 4.0, "{scenario:?} {report:?}");
    }
}

/// Not a test, but a tool to compare changes. Set `SIMULATIONS` to the number of scenarios, and `KIND` to
/// the index of a [`scenario::Kind`] to run just those ones. Set `SCREEN` to share a screen instead of
/// cameras. To see just one set `SIMULATION` to its seed, and `TRACE` to know what happens in it.
/// `DETAILS` prints all of them:
///
///     SIMULATIONS=300 cargo test --release -p mediasoup-worker --lib simulate_many -- --ignored --nocapture
#[test]
#[ignore = "it takes long"]
fn simulate_many() {
    let number = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|it| it.parse::<u64>().unwrap())
    };
    let source = if std::env::var_os("SCREEN").is_some() {
        Source::Screen
    } else {
        Source::Camera
    };
    let seeds: Vec<_> = match number("SIMULATION") {
        Some(seed) => vec![seed],
        None => (1..=number("SIMULATIONS").unwrap_or(60))
            .filter(|seed| {
                number("KIND").is_none_or(|kind| seed % scenario::Kind::ALL.len() as u64 == kind)
            })
            .collect(),
    };
    let num_threads = std::thread::available_parallelism().map_or(1, usize::from);
    let mut reports: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..num_threads)
            .map(|thread| {
                let seeds = &seeds;

                scope.spawn(move || {
                    seeds
                        .iter()
                        .skip(thread)
                        .step_by(num_threads)
                        .map(|seed| Simulation::run(&Scenario::random(source, *seed)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();

        threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect()
    });

    reports.sort_by_key(|report| (report.kind, report.seed));
    print!("{:24}", "");

    for (name, _) in Report::COLUMNS {
        print!("{name:>9}");
    }

    println!();

    let print_row = |name: String, value: &dyn Fn(report::Column) -> f64| {
        print!("{name:24}");

        for (_, column) in Report::COLUMNS {
            print!("{:9.2}", value(column));
        }

        println!();
    };

    for kind in scenario::Kind::ALL {
        let reports: Vec<_> = reports.iter().filter(|it| it.kind == kind).collect();

        if reports.is_empty() {
            continue;
        }

        print_row(format!("{kind:?} mean"), &|column| {
            reports.iter().map(|it| column(it)).sum::<f64>() / reports.len() as f64
        });
        print_row(format!("{kind:?} p90"), &|column| {
            let mut values: Vec<_> = reports.iter().map(|it| column(it)).collect();

            values.sort_by(f64::total_cmp);
            values[values.len() * 9 / 10]
        });
    }

    if std::env::var_os("DETAILS").is_some() || seeds.len() == 1 {
        for report in &reports {
            println!("{:?}", Scenario::random(source, report.seed));
            print_row(format!("{:?} {}", report.kind, report.seed), &|column| {
                column(report)
            });
        }
    }
}
