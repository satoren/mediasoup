//! Tests with two associations connected through a simulated network.

use super::*;
use crate::rtc::sctp::packet::parameter::{
    OutgoingSsnResetRequest, ReconfigurationResponse, ReconfigurationResult,
};
use crate::rtc::sctp::packet::tests::build_packet;
use crate::rtc::sctp::packet::user_data::UserData;
use std::collections::{BinaryHeap, VecDeque};

const START_US: i64 = 1_000_000_000;
const MS: i64 = 1000;
const PPID: u32 = 53;

fn test_options() -> SctpOptions {
    SctpOptions {
        // Makes heartbeats more predictable.
        heartbeat_interval_include_rtt: false,
        ..Default::default()
    }
}

/// Association with the packets and events that it generated.
struct Peer {
    association: Association,
    packets: VecDeque<Vec<u8>>,
    events: Vec<AssociationEvent>,
}

impl Peer {
    /// By default it only connects if told, so that the handshake is predictable.
    fn new(options: SctpOptions) -> Self {
        let mut association = Association::new(options, true);

        association.connect_on_received_data = false;

        Self {
            association,
            packets: VecDeque::new(),
            events: Vec::new(),
        }
    }

    fn drain(&mut self) {
        while let Some(packet) = self.association.poll_transmit() {
            assert!(packet.len() <= self.association.options.max_packet_len());
            self.packets.push_back(packet);
        }

        while let Some(event) = self.association.poll_event() {
            self.events.push(event);
        }
    }

    fn call<T>(&mut self, f: impl FnOnce(&mut Association) -> T) -> T {
        let result = f(&mut self.association);

        self.drain();

        result
    }

    fn state(&self) -> AssociationState {
        self.association.association_state()
    }

    fn metrics(&self) -> AssociationMetrics {
        self.association.metrics().unwrap()
    }

    /// Payload protocol ids of the received messages.
    fn take_ppids(&mut self) -> Vec<u32> {
        self.take_messages()
            .iter()
            .map(|message| message.ppid)
            .collect()
    }

    fn take_messages(&mut self) -> Vec<Message> {
        self.take_events()
            .into_iter()
            .filter_map(|event| match event {
                AssociationEvent::MessageReceived(message) => Some(message),
                _ => None,
            })
            .collect()
    }

    fn take_events(&mut self) -> Vec<AssociationEvent> {
        mem::take(&mut self.events)
    }

    fn has_error(&self, expected_kind: ErrorKind) -> bool {
        self.events.iter().any(
            |event| matches!(event, AssociationEvent::Error { kind, .. } if *kind == expected_kind),
        )
    }

    /// Kind of the only `Closed` or `Failed` event, being `true` in the latter.
    fn closure(&self) -> Option<(ErrorKind, bool)> {
        let mut closures = self.events.iter().filter_map(|event| match event {
            AssociationEvent::Closed { kind, .. } => Some((*kind, false)),
            AssociationEvent::Failed { kind, .. } => Some((*kind, true)),
            _ => None,
        });
        let closure = closures.next();

        assert_eq!(closures.next(), None);

        closure
    }

    fn sent_chunk_types(&mut self) -> Vec<String> {
        self.packets
            .drain(..)
            .map(|packet| chunk_names(&packet))
            .collect()
    }
}

/// Names of the chunks of the packet.
fn chunk_names(packet: &[u8]) -> String {
    Packet::parse(packet)
        .unwrap()
        .chunks
        .iter()
        .map(|chunk| {
            format!("{chunk:?}")
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("+")
}

struct Test {
    now_us: i64,
    a: Peer,
    z: Peer,
}

impl Test {
    fn new() -> Self {
        Self::with_options(test_options(), test_options())
    }

    fn with_options(a: SctpOptions, z: SctpOptions) -> Self {
        Self {
            now_us: START_US,
            a: Peer::new(a),
            z: Peer::new(z),
        }
    }

    fn connected() -> Self {
        Self::connected_with(test_options(), test_options())
    }

    fn connected_with(a: SctpOptions, z: SctpOptions) -> Self {
        let mut test = Self::with_options(a, z);

        test.connect();

        for peer in [&mut test.a, &mut test.z] {
            peer.events.clear();
        }

        test
    }

    fn connect(&mut self) {
        self.a.call(|a| a.connect(self.now_us));
        self.exchange();
        for peer in [&self.a, &self.z] {
            assert_eq!(peer.state(), AssociationState::Connected);
            assert_eq!(
                peer.events
                    .iter()
                    .filter(|event| **event == AssociationEvent::Connected)
                    .count(),
                1
            );
        }
    }

    fn a_to_z(&mut self) {
        let packet = self.a.packets.pop_front().unwrap();

        self.z.call(|z| z.receive(&packet, self.now_us));
    }

    fn z_to_a(&mut self) {
        let packet = self.z.packets.pop_front().unwrap();

        self.a.call(|a| a.receive(&packet, self.now_us));
    }

    /// Delivers packets until no one sends more.
    fn exchange(&mut self) {
        while !self.a.packets.is_empty() || !self.z.packets.is_empty() {
            if !self.a.packets.is_empty() {
                self.a_to_z();
            }
            if !self.z.packets.is_empty() {
                self.z_to_a();
            }
        }
    }

    fn advance(&mut self, us: i64) {
        self.now_us += us;
        self.a.call(|a| a.handle_timeout(self.now_us));
        self.z.call(|z| z.handle_timeout(self.now_us));
    }

    /// Delivers packets and lets the timers expire during the given time.
    fn exchange_during(&mut self, us: i64) {
        let end_us = self.now_us + us;

        loop {
            self.exchange();

            let next_timeout = [&self.a, &self.z]
                .iter()
                .filter_map(|peer| peer.association.next_timeout())
                .min();

            match next_timeout.filter(|time| *time <= end_us) {
                Some(time) => {
                    assert!(time > self.now_us);
                    self.advance(time - self.now_us);
                }
                None => break,
            }
        }

        self.now_us = end_us;
    }

    fn send(&mut self, stream_id: u16, ppid: u32, len: usize) {
        self.send_with(stream_id, ppid, len, &SendMessageOptions::default());
    }

    fn send_with(&mut self, stream_id: u16, ppid: u32, len: usize, options: &SendMessageOptions) {
        let status = self.a.call(|a| {
            a.send_message(
                Message::new(stream_id, ppid, vec![7; len]),
                options,
                self.now_us,
            )
        });

        assert_eq!(status, SendMessageStatus::Success);
    }

    /// Makes A receive a packet of Z with the given chunks.
    fn inject(&mut self, chunks: &[Chunk<'_>]) {
        let tag = self
            .a
            .association
            .tcb
            .as_ref()
            .unwrap()
            .parameters
            .local_verification_tag;

        self.inject_with_tag(tag, chunks);
    }

    fn inject_with_tag(&mut self, tag: u32, chunks: &[Chunk<'_>]) {
        let packet = build_packet(tag, chunks);

        self.a.call(|a| a.receive(&packet, self.now_us));
    }

    fn a_parameters(&self) -> TcbParameters {
        self.a.association.tcb.as_ref().unwrap().parameters
    }
}

fn zero_checksum(method: ZeroChecksumMethod) -> SctpOptions {
    SctpOptions {
        zero_checksum_method: method,
        ..test_options()
    }
}

fn without_interleaving() -> SctpOptions {
    SctpOptions {
        enable_message_interleaving: false,
        ..test_options()
    }
}

fn rtx_limit(max_retransmissions: u16) -> SendMessageOptions {
    SendMessageOptions {
        max_retransmissions: Some(max_retransmissions),
        ..Default::default()
    }
}

/// Data chunk with a complete message.
fn data_chunk(tsn: u32, stream_id: u16, ssn: u16, payload: &[u8]) -> Chunk<'_> {
    Chunk::Data(DataChunk {
        tsn,
        immediate_ack: false,
        user_data: UserData {
            stream_id,
            ssn,
            payload,
            is_beginning: true,
            is_end: true,
            ..Default::default()
        },
    })
}

/// Parameter of a RE-CONFIG chunk.
fn reset_request(
    request_seq: u32,
    sender_last_assigned_tsn: u32,
    stream_ids: &[u16],
) -> Parameter<'static> {
    Parameter::OutgoingSsnResetRequest(OutgoingSsnResetRequest {
        request_seq,
        response_seq: 0,
        sender_last_assigned_tsn,
        stream_ids: stream_ids.to_vec(),
    })
}

fn init_chunk(initiate_tag: u32, number_of_outbound_streams: u16) -> InitChunk<'static> {
    InitChunk {
        initiate_tag,
        a_rwnd: 65535,
        number_of_outbound_streams,
        number_of_inbound_streams: 10,
        initial_tsn: 5000,
        parameters: vec![],
    }
}

fn plain_cookie(
    local_verification_tag: u32,
    remote_verification_tag: u32,
    tie_tag: u64,
) -> StateCookie {
    StateCookie {
        local_verification_tag,
        remote_verification_tag,
        local_initial_tsn: 1000,
        remote_initial_tsn: 5000,
        remote_a_rwnd: 65535,
        tie_tag,
        remote_capabilities: Capabilities::default(),
        created_at_us: 0,
    }
}

// Handshake.

#[test]
fn handshake() {
    let mut test = Test::new();

    assert_eq!(test.a.state(), AssociationState::New);
    assert_eq!(test.a.association.metrics(), None);
    assert_eq!(test.a.association.next_timeout(), None);
    test.a.call(|a| a.connect(test.now_us));
    assert_eq!(test.a.state(), AssociationState::Connecting);
    assert_eq!(test.a.events, [AssociationEvent::Connecting]);
    // Again, so it does nothing.
    test.a.call(|a| a.connect(test.now_us));
    assert_eq!(test.a.packets.len(), 1);

    for (is_from_a, chunks) in [
        (true, "Init"),
        (false, "InitAck"),
        (true, "CookieEcho"),
        (false, "CookieAck"),
    ] {
        let peer = if is_from_a { &test.a } else { &test.z };

        assert_eq!(chunk_names(&peer.packets[0]), chunks);
        if is_from_a {
            test.a_to_z();
        } else {
            test.z_to_a();
        }
    }

    assert_eq!(
        test.a.events,
        [AssociationEvent::Connecting, AssociationEvent::Connected]
    );
    assert_eq!(test.z.events, [AssociationEvent::Connected]);
    assert!(test.a.packets.is_empty() && test.z.packets.is_empty());
}

#[test]
fn simultaneous_connections() {
    // Both of them connect, as Transports do.
    let mut test = Test::new();

    test.a.call(|a| a.connect(test.now_us));
    test.z.call(|z| z.connect(test.now_us));
    test.exchange();
    for peer in [&test.a, &test.z] {
        assert_eq!(peer.state(), AssociationState::Connected);
        assert_eq!(
            peer.events,
            [AssociationEvent::Connecting, AssociationEvent::Connected]
        );
        assert_eq!(
            peer.metrics().peer_implementation,
            SctpImplementation::Mediasoup
        );
    }
    test.send(1, PPID, 10);
    test.exchange();
    assert_eq!(test.z.take_ppids(), [PPID]);

    // The other one connects when it receives something.
    let mut test = Test::new();

    test.z.association.connect_on_received_data = true;
    test.a.call(|a| a.connect(test.now_us));
    test.exchange();
    for peer in [&test.a, &test.z] {
        assert_eq!(peer.state(), AssociationState::Connected);
    }

    // The INIT of A is lost.
    let mut test = Test::new();

    test.a.call(|a| a.connect(test.now_us));
    test.a.packets.clear();
    test.z.call(|z| z.connect(test.now_us));
    test.exchange();
    for peer in [&test.a, &test.z] {
        assert_eq!(peer.state(), AssociationState::Connected);
    }
}

#[test]
fn lost_handshake_packets() {
    for lost_packet in 0..4 {
        let mut test = Test::new();

        test.a.call(|a| a.connect(test.now_us));
        for index in 0..=lost_packet {
            let (from, to) = if index % 2 == 0 {
                (&mut test.a, &mut test.z)
            } else {
                (&mut test.z, &mut test.a)
            };
            let packet = from.packets.pop_front().unwrap();

            if index < lost_packet {
                to.call(|to| to.receive(&packet, test.now_us));
            }
        }
        assert_ne!(test.a.state(), AssociationState::Connected);
        test.exchange_during(2_000 * MS);
        assert_eq!(test.a.state(), AssociationState::Connected);
        assert_eq!(test.z.state(), AssociationState::Connected);
        assert_eq!(test.a.closure(), None);
    }
}

#[test]
fn unanswered_handshake() {
    for (chunks, reaches_peer) in [("Init", false), ("CookieEcho", true)] {
        let mut test = Test::new();

        test.a.call(|a| a.connect(test.now_us));
        if reaches_peer {
            test.a_to_z();
            test.z_to_a();
        }
        assert_eq!(test.a.sent_chunk_types(), [chunks]);
        for retransmission in 0..8 {
            test.advance(((1000 * MS) << retransmission) - 1);
            assert!(test.a.packets.is_empty());
            test.advance(1);
            assert_eq!(test.a.sent_chunk_types(), [chunks]);
        }
        test.advance((1000 * MS) << 8);
        assert_eq!(test.a.state(), AssociationState::Closed);
        assert_eq!(test.a.closure(), Some((ErrorKind::TooManyRetries, true)));
        assert_eq!(test.a.association.next_timeout(), None);
    }
}

#[test]
fn negotiation() {
    for (a_enabled, z_enabled) in [(true, true), (true, false), (false, true), (false, false)] {
        let options = |enabled| SctpOptions {
            enable_message_interleaving: enabled,
            enable_partial_reliability: enabled,
            ..test_options()
        };
        let test = Test::connected_with(options(a_enabled), options(z_enabled));

        for peer in [&test.a, &test.z] {
            let metrics = peer.metrics();

            assert_eq!(metrics.uses_message_interleaving, a_enabled && z_enabled);
            assert_eq!(metrics.uses_partial_reliability, a_enabled && z_enabled);
            assert!(metrics.uses_re_config);
            assert!(!metrics.uses_zero_checksum);
        }
    }

    let test = Test::connected_with(
        SctpOptions {
            announced_max_inbound_streams: 12,
            announced_max_outbound_streams: 45,
            ..test_options()
        },
        SctpOptions {
            announced_max_inbound_streams: 23,
            announced_max_outbound_streams: 34,
            ..test_options()
        },
    );

    assert_eq!(test.a.association.negotiated_max_inbound_streams(), 12);
    assert_eq!(test.a.association.negotiated_max_outbound_streams(), 23);
    assert_eq!(test.z.association.negotiated_max_inbound_streams(), 23);
    assert_eq!(test.z.association.negotiated_max_outbound_streams(), 12);
    assert_eq!(
        test.a
            .association
            .dump_negotiated_capabilities()
            .negotiated_max_outbound_streams,
        23
    );
    // It is only known if the peer sent an INIT-ACK.
    assert_eq!(
        test.a.metrics().peer_implementation,
        SctpImplementation::Mediasoup
    );
    assert_eq!(
        test.z.metrics().peer_implementation,
        SctpImplementation::Unknown
    );
}

#[test]
fn zero_checksums() {
    let has_zero_checksum = |packet: &[u8]| Packet::parse(packet).unwrap().checksum == 0;

    for method in [
        ZeroChecksumMethod::SctpOverDtls,
        ZeroChecksumMethod::TrustedNetwork,
    ] {
        let mut test = Test::with_options(zero_checksum(method), zero_checksum(method));

        test.a.call(|a| a.connect(test.now_us));
        assert!(!has_zero_checksum(&test.a.packets[0]));
        test.a_to_z();
        // INIT-ACK.
        assert!(has_zero_checksum(&test.z.packets[0]));
        test.z_to_a();
        // COOKIE-ECHO.
        assert!(!has_zero_checksum(&test.a.packets[0]));
        test.a_to_z();
        // COOKIE-ACK.
        assert!(has_zero_checksum(&test.z.packets[0]));
        test.z_to_a();
        test.send(1, PPID, 1000);
        assert!(has_zero_checksum(&test.a.packets[0]));
        test.a_to_z();
        assert!(has_zero_checksum(&test.z.packets[0]));
        assert_eq!(test.z.take_ppids(), [PPID]);
        assert!(test.a.metrics().uses_zero_checksum && test.z.metrics().uses_zero_checksum);
    }

    // It is not used if both methods are different.
    let mut test = Test::connected_with(
        zero_checksum(ZeroChecksumMethod::SctpOverDtls),
        zero_checksum(ZeroChecksumMethod::TrustedNetwork),
    );

    test.send(1, PPID, 1000);
    assert!(!has_zero_checksum(&test.a.packets[0]));

    // And it is not accepted if disabled.
    let mut test = Test::connected();

    test.send(1, PPID, 1000);
    test.a.packets[0][8..12].fill(0);
    test.a_to_z();
    assert!(test.z.has_error(ErrorKind::ParseFailed));
    assert_eq!(test.z.take_ppids(), []);
}

#[test]
fn authenticated_cookies() {
    let options = SctpOptions {
        require_authenticated_cookie: true,
        ..test_options()
    };

    Test::connected_with(options.clone(), options.clone());

    // A forged cookie is only accepted without authentication.
    for (options, is_accepted) in [(test_options(), true), (options.clone(), false)] {
        let mut test = Test::with_options(options, test_options());
        let cookie = plain_cookie(1, 2, 0).write(None);

        test.inject_with_tag(1, &[Chunk::CookieEcho(&cookie)]);
        assert_eq!(test.a.state() == AssociationState::Connected, is_accepted);
        assert_eq!(test.a.has_error(ErrorKind::ParseFailed), !is_accepted);
        assert_eq!(test.a.packets.is_empty(), !is_accepted);
    }

    // Stale cookie.
    for (delay_us, is_accepted) in [
        (VALID_COOKIE_LIFE_US, true),
        (VALID_COOKIE_LIFE_US + 5, false),
    ] {
        let mut test = Test::with_options(test_options(), options.clone());

        test.a.call(|a| a.connect(test.now_us));
        test.a_to_z();
        test.z_to_a();
        test.now_us += delay_us;
        test.a_to_z();

        if is_accepted {
            assert_eq!(test.z.state(), AssociationState::Connected);
        } else {
            assert_eq!(test.z.state(), AssociationState::New);
            assert!(test.z.has_error(ErrorKind::WrongSequence));

            let packet = Packet::parse(&test.z.packets[0]).unwrap();

            assert_eq!(
                packet.chunks,
                [Chunk::OperationError(vec![ErrorCause::StaleCookie(5)])]
            );
            assert_eq!(
                packet.verification_tag,
                test.a_parameters().local_verification_tag
            );
        }
    }
}

/// Makes A connect and receive an INIT-ACK with the given cookie.
fn reply_to_init(cookie: Option<&[u8]>) -> Test {
    let mut test = Test::new();

    test.a.call(|a| a.connect(test.now_us));
    test.a.packets.clear();

    let mut chunk = init_chunk(1234, 10);

    chunk.initial_tsn = 1;
    chunk.parameters.extend(cookie.map(Parameter::StateCookie));
    test.inject_with_tag(test.a.association.local_init.0, &[Chunk::InitAck(chunk)]);

    test
}

#[test]
fn wrong_cookies_in_init_ack() {
    // The biggest one that fits in a COOKIE-ECHO is accepted.
    for (cookie, is_accepted) in [
        (None, false),
        (Some(&[][..]), false),
        (Some(&[1; 1172]), true),
        (Some(&[1; 1173]), false),
    ] {
        let mut test = reply_to_init(cookie);

        if is_accepted {
            assert_eq!(test.a.state(), AssociationState::Connecting);
            assert_eq!(test.a.sent_chunk_types(), ["CookieEcho"]);
        } else {
            assert_eq!(test.a.closure(), Some((ErrorKind::ProtocolViolation, true)));
            assert_eq!(test.a.sent_chunk_types(), ["Abort"]);
        }
    }
}

#[test]
fn init_ack_without_initiate_tag() {
    let mut test = Test::new();

    test.a.call(|a| a.connect(test.now_us));
    test.a.packets.clear();

    let mut chunk = init_chunk(0, 10);

    chunk.parameters.push(Parameter::StateCookie(&[1]));
    test.inject_with_tag(test.a.association.local_init.0, &[Chunk::InitAck(chunk)]);
    assert_eq!(test.a.closure(), Some((ErrorKind::ProtocolViolation, true)));
    assert_eq!(test.a.sent_chunk_types(), ["Abort"]);
}

#[test]
fn sack_that_does_not_fit_with_cookie_echo() {
    let mut test = reply_to_init(Some(&[1; 1172]));

    assert_eq!(test.a.sent_chunk_types(), ["CookieEcho"]);
    // The first DATA chunk is acked right away.
    test.inject(&[data_chunk(1, 0, 0, &[1])]);
    assert_eq!(test.a.sent_chunk_types(), ["Sack"]);
    test.inject(&[data_chunk(2, 0, 1, &[1])]);
    assert!(test.a.packets.is_empty());
    // NOTE: Here both timers expire.
    test.advance(1000 * MS);
    assert_eq!(test.a.packets[0].len(), 1188);
    assert_eq!(test.a.sent_chunk_types(), ["CookieEcho", "Sack"]);
}

#[test]
fn unexpected_cookie_echoes() {
    const NEW_LOCAL_TAG: u32 = 0x5566_7788;
    const NEW_REMOTE_TAG: u32 = 0x1122_3344;

    // Z restarts with the same A.
    let mut test = Test::connected();

    test.z = Peer::new(test_options());
    test.z.call(|z| z.connect(test.now_us));
    test.exchange();
    assert_eq!(test.a.events, [AssociationEvent::Restarted]);
    assert_eq!(test.z.state(), AssociationState::Connected);
    test.send(1, PPID, 5000);
    test.exchange();
    assert_eq!(test.z.take_ppids(), [PPID]);

    // `None` means the same value as in the TCB of A.
    for (local_tag, remote_tag, tie_tag, is_accepted) in [
        // A) Restart.
        (Some(NEW_LOCAL_TAG), Some(NEW_REMOTE_TAG), None, true),
        (Some(NEW_LOCAL_TAG), Some(NEW_REMOTE_TAG), Some(1), false),
        // B) Simultaneous associations.
        (None, Some(NEW_REMOTE_TAG), Some(0), true),
        // C) Late cookie.
        (Some(NEW_LOCAL_TAG), None, Some(0), false),
        // None of them.
        (Some(NEW_LOCAL_TAG), None, Some(1234), false),
        // D) Duplicated.
        (None, None, Some(0), true),
    ] {
        let mut test = Test::connected();
        let parameters = test.a_parameters();
        let local_tag = local_tag.unwrap_or(parameters.local_verification_tag);
        let cookie = plain_cookie(
            local_tag,
            remote_tag.unwrap_or(parameters.remote_verification_tag),
            tie_tag.unwrap_or(parameters.tie_tag),
        )
        .write(None);

        test.inject_with_tag(local_tag, &[Chunk::CookieEcho(&cookie)]);
        assert_eq!(test.a.state(), AssociationState::Connected);
        assert_eq!(
            test.a.sent_chunk_types(),
            if is_accepted {
                vec!["CookieAck"]
            } else {
                vec![]
            }
        );
        assert_eq!(
            test.a.events.contains(&AssociationEvent::Restarted),
            is_accepted && local_tag == NEW_LOCAL_TAG
        );

        // Chunks after a rejected one are not processed.
        let mut test = Test::connected();

        test.inject_with_tag(
            1,
            &[
                Chunk::CookieEcho(&cookie[1..]),
                Chunk::Abort {
                    t: false,
                    error_causes: vec![],
                },
            ],
        );
        assert_eq!(test.a.state(), AssociationState::Connected);
        assert!(test.a.has_error(ErrorKind::ParseFailed));

        // They never set up an association that is shutting down.
        for sends_shutdown_ack in [false, true] {
            let mut test = Test::connected();
            let parameters = test.a_parameters();

            if sends_shutdown_ack {
                test.z.call(|z| z.shutdown(test.now_us));
                test.z_to_a();
                assert_eq!(test.a.sent_chunk_types(), ["ShutdownAck"]);
            } else {
                test.a.call(|a| a.shutdown(test.now_us));
                assert_eq!(test.a.sent_chunk_types(), ["Shutdown"]);
            }

            let local_tag = match local_tag {
                NEW_LOCAL_TAG => NEW_LOCAL_TAG,
                _ => parameters.local_verification_tag,
            };
            let cookie = plain_cookie(
                local_tag,
                remote_tag.unwrap_or(parameters.remote_verification_tag),
                tie_tag.unwrap_or(parameters.tie_tag),
            )
            .write(None);

            test.inject_with_tag(local_tag, &[Chunk::CookieEcho(&cookie)]);
            assert_eq!(test.a.state(), AssociationState::ShuttingDown);
            assert_eq!(
                test.a.sent_chunk_types(),
                match (is_accepted, remote_tag, sends_shutdown_ack) {
                    (true, Some(_), true) => vec!["ShutdownAck+OperationError"],
                    (true, Some(_), false) => vec!["OperationError"],
                    (true, None, _) => vec!["CookieAck"],
                    (false, _, _) => vec![],
                }
            );
        }
    }

    // Nor a closed one.
    let mut test = Test::connected();

    test.a.call(Association::close);
    test.a.packets.clear();
    test.inject_with_tag(1, &[Chunk::CookieEcho(&plain_cookie(1, 2, 0).write(None))]);
    assert_eq!(test.a.state(), AssociationState::Closed);
    assert!(test.a.packets.is_empty());
}

#[test]
fn inits_without_streams() {
    let mut test = Test::connected();
    let chunks = [Chunk::Init(init_chunk(0x1122_3344, 0))];

    test.inject_with_tag(0, &chunks);
    assert_eq!(test.a.state(), AssociationState::Connected);

    let packet = test.a.packets.pop_front().unwrap();
    let packet = Packet::parse(&packet).unwrap();

    assert_eq!(packet.verification_tag, 0x1122_3344);
    assert!(matches!(packet.chunks[..], [Chunk::Abort { t: false, .. }]));

    test.a.call(Association::close);
    test.a.packets.clear();
    test.inject_with_tag(0, &chunks);
    assert!(test.a.packets.is_empty());
    assert_eq!(test.a.closure(), Some((ErrorKind::Success, false)));

    // The initiate tag cannot be 0.
    let mut test = Test::new();

    test.inject_with_tag(0, &[Chunk::Init(init_chunk(0, 1))]);
    assert!(test.a.packets.is_empty());
}

// Shutdown and abort.

#[test]
fn shutdown() {
    let mut test = Test::connected();

    test.send(1, PPID, 20000);
    test.a.call(|a| a.shutdown(test.now_us));
    assert_eq!(test.a.state(), AssociationState::ShuttingDown);
    // Again, so it does nothing.
    test.a.call(|a| a.shutdown(test.now_us));

    let status = test
        .a
        .call(|a| a.send_message(Message::new(1, 1, [1]), &Default::default(), test.now_us));

    assert_eq!(status, SendMessageStatus::ErrorShuttingDown);
    test.exchange_during(1000 * MS);
    assert_eq!(test.a.closure(), Some((ErrorKind::Success, false)));
    assert_eq!(test.z.closure(), Some((ErrorKind::Success, false)));
    for peer in [&test.a, &test.z] {
        assert_eq!(peer.state(), AssociationState::Closed);
        assert_eq!(peer.association.next_timeout(), None);
    }
    assert_eq!(test.z.take_ppids(), [PPID]);

    // It cannot be used again.
    test.a.call(|a| a.connect(test.now_us));
    assert!(test.a.packets.is_empty());
}

#[test]
fn shutdown_without_being_connected() {
    let mut test = Test::new();

    test.a.call(|a| a.shutdown(test.now_us));
    assert_eq!(test.a.state(), AssociationState::New);
    test.a.call(|a| a.connect(test.now_us));
    test.a.call(|a| a.shutdown(test.now_us));
    assert_eq!(test.a.closure(), Some((ErrorKind::Success, false)));

    // The COOKIE-ACK is lost.
    let mut test = Test::new();

    test.a.call(|a| a.connect(test.now_us));
    test.a_to_z();
    test.z_to_a();
    test.a_to_z();
    test.z.packets.clear();
    test.a.call(|a| a.shutdown(test.now_us));
    // Nothing else can be sent until the peer replies to the COOKIE-ECHO.
    assert!(test.a.packets.is_empty());
    test.exchange_during(2000 * MS);
    for peer in [&test.a, &test.z] {
        assert_eq!(peer.state(), AssociationState::Closed);
        assert_eq!(peer.closure(), Some((ErrorKind::Success, false)));
    }
    assert!(!test.a.events.contains(&AssociationEvent::Connected));
}

#[test]
fn shutdown_with_lost_cookie_echo() {
    // Data to be sent, all of it before the shutdown. The biggest one takes several packets.
    for len in [0, 10, 20_000] {
        let mut test = Test::new();

        test.a.call(|a| a.connect(test.now_us));
        if len > 0 {
            test.send(1, PPID, len);
        }
        test.a_to_z();
        test.z_to_a();
        assert_eq!(test.a.packets.len(), 1);
        test.a.packets.clear();
        test.a.call(|a| a.shutdown(test.now_us));
        assert_eq!(test.a.state(), AssociationState::ShuttingDown);
        assert!(test.a.packets.is_empty());
        test.exchange_during(10_000 * MS);
        for peer in [&test.a, &test.z] {
            assert_eq!(peer.closure(), Some((ErrorKind::Success, false)), "{len}");
            assert_eq!(peer.association.next_timeout(), None);
        }
        assert_eq!(test.z.take_ppids().len(), usize::from(len > 0));
    }

    // The peer is gone.
    let mut test = reply_to_init(Some(&[1]));

    test.a.call(|a| a.shutdown(test.now_us));
    for _ in 0..100 {
        let Some(time_us) = test.a.association.next_timeout() else {
            break;
        };

        test.advance(time_us - test.now_us);
    }
    assert_eq!(test.a.closure(), Some((ErrorKind::TooManyRetries, false)));
    assert!(test
        .a
        .sent_chunk_types()
        .iter()
        .all(|chunks| chunks == "CookieEcho"));
}

#[test]
fn unanswered_shutdown() {
    for (chunks, is_requested_by_peer) in [("Shutdown", false), ("ShutdownAck", true)] {
        let mut test = Test::connected();

        if is_requested_by_peer {
            test.z.call(|z| z.shutdown(test.now_us));
            test.z_to_a();
        } else {
            test.a.call(|a| a.shutdown(test.now_us));
        }
        assert_eq!(test.a.sent_chunk_types(), [chunks]);
        if is_requested_by_peer {
            // The SHUTDOWN-COMPLETE may have been lost, so an INIT is replied with the same chunk.
            test.inject_with_tag(0, &[Chunk::Init(init_chunk(1, 1))]);
            assert_eq!(test.a.sent_chunk_types(), [chunks]);
        }
        for retransmission in 0..10 {
            test.advance((500 * MS) << retransmission);
            assert_eq!(test.a.sent_chunk_types(), [chunks]);
        }
        test.advance((500 * MS) << 10);
        assert_eq!(test.a.closure(), Some((ErrorKind::TooManyRetries, false)));
        assert_eq!(test.a.sent_chunk_types(), ["Abort"]);
    }
}

#[test]
fn close() {
    let mut test = Test::connected();

    test.a.call(Association::close);
    assert_eq!(test.a.closure(), Some((ErrorKind::Success, false)));
    assert_eq!(test.a.association.next_timeout(), None);
    assert_eq!(test.a.association.negotiated_max_inbound_streams(), 0);
    test.exchange();
    assert_eq!(
        test.z.events,
        [AssociationEvent::Closed {
            kind: ErrorKind::PeerReported,
            message: "USER-INITIATED-ABORT (12) reason:\"close() called\"".into()
        }]
    );

    // Again, so it does nothing.
    test.a.call(Association::close);
    assert!(test.a.packets.is_empty());

    // There is no peer yet.
    let mut test = Test::new();

    test.a.call(Association::close);
    assert_eq!(test.a.state(), AssociationState::New);
    test.a.call(|a| a.connect(test.now_us));
    test.a.packets.clear();
    test.a.call(Association::close);
    assert!(test.a.packets.is_empty());
    assert_eq!(test.a.closure(), Some((ErrorKind::Success, false)));
}

#[test]
fn verification_tags() {
    let abort = |t| Chunk::Abort {
        t,
        error_causes: vec![],
    };
    let connected = Test::connected();
    let TcbParameters {
        local_verification_tag: local,
        remote_verification_tag: remote,
        ..
    } = connected.a_parameters();

    for (tag, chunk, is_closed) in [
        (local, abort(false), true),
        (local, abort(true), false),
        (remote, abort(true), true),
        (remote, abort(false), false),
        (0, abort(true), false),
    ] {
        let mut test = Test::connected();
        // Use the tags of this association.
        let parameters = test.a_parameters();
        let tag = match tag {
            0 => 0,
            tag if tag == local => parameters.local_verification_tag,
            _ => parameters.remote_verification_tag,
        };

        test.inject_with_tag(tag, &[chunk]);
        assert_eq!(test.a.state() == AssociationState::Closed, is_closed);
        assert_eq!(test.a.has_error(ErrorKind::ParseFailed), !is_closed);
    }

    // Unexpected SHUTDOWN-ACK: reply with its same tag.
    let mut test = Test::connected();

    test.inject(&[Chunk::ShutdownAck]);
    assert_eq!(
        Packet::parse(&test.a.packets[0]).unwrap().chunks,
        [Chunk::ShutdownComplete { t: true }]
    );
    assert_eq!(test.a.state(), AssociationState::Connected);
}

// Data.

#[test]
fn messages_queued_before_connecting() {
    let mut test = Test::new();

    // They go in the packet with the COOKIE-ECHO.
    test.send(1, PPID, 10);
    test.a.call(|a| a.connect(test.now_us));
    test.a_to_z();
    test.z_to_a();
    assert_eq!(chunk_names(&test.a.packets[0]), "CookieEcho+IData");
    test.exchange();
    assert_eq!(test.z.take_ppids(), [PPID]);
}

#[test]
fn message_sizes() {
    for options in [test_options(), without_interleaving()] {
        for unordered in [false, true] {
            let mut test = Test::connected_with(options.clone(), options.clone());
            let send_options = SendMessageOptions {
                unordered,
                ..Default::default()
            };

            for len in [1, 2, 3, 4, 1155, 1156, 1157, 1160, 1161, 5000, 256 * 1024] {
                let payload = (0..len).map(|index| index as u8).collect::<Vec<_>>();
                let message = Message::new(3, PPID, payload);
                let status = test
                    .a
                    .call(|a| a.send_message(message.clone(), &send_options, test.now_us));

                assert_eq!(status, SendMessageStatus::Success);
                test.exchange_during(1000 * MS);
                assert_eq!(test.z.take_messages(), [message]);
            }
            assert_eq!(test.a.metrics().unack_data_count, 0);
            assert_eq!(test.a.metrics().rtx_packets_count, 0);
        }
    }
}

#[test]
fn numbers_wrap_around() {
    for options in [test_options(), without_interleaving()] {
        let mut test = Test::with_options(options.clone(), options);

        // Replace the initial TSN and wait for the INIT to be sent again.
        test.a.call(|a| a.connect(test.now_us));
        test.a.packets.clear();
        test.a.association.local_init.1 = u32::MAX - 2;
        test.advance(1000 * MS);
        test.exchange();
        assert_eq!(test.a.state(), AssociationState::Connected);

        // There are more messages than SSNs.
        for batch in 0..660 {
            let messages = (0..100).map(|index| Message::new(1, batch * 100 + index, [1]));

            test.a
                .call(|a| a.send_many_messages(messages, &Default::default(), test.now_us));
            // Lose some packet.
            if batch % 50 == 0 {
                test.a.packets.pop_front();
            }
            test.exchange_during(500 * MS);
        }
        assert!(test.z.take_ppids().into_iter().eq(0..66000));
    }
}

#[test]
fn rejected_messages() {
    let mut test = Test::with_options(
        SctpOptions {
            max_send_message_size: 100,
            max_message_overhead: 10,
            max_send_buffer_size: 300,
            per_stream_send_queue_limit: 200,
            ..test_options()
        },
        test_options(),
    );
    let mut send = |stream_id, len| {
        let status = test.a.call(|a| {
            a.send_message(
                Message::new(stream_id, PPID, vec![0; len]),
                &SendMessageOptions {
                    lifecycle_id: Some(9),
                    ..Default::default()
                },
                test.now_us,
            )
        });
        let has_error = test
            .a
            .events
            .iter()
            .any(|event| matches!(event, AssociationEvent::Error { .. }));

        assert_eq!(has_error, status != SendMessageStatus::Success);
        assert_eq!(
            test.a
                .events
                .contains(&AssociationEvent::LifecycleMessageEnd(9)),
            has_error
        );
        test.a.events.clear();

        status
    };

    assert_eq!(send(1, 0), SendMessageStatus::ErrorMessageEmpty);
    assert_eq!(send(1, 111), SendMessageStatus::ErrorMessageTooLarge);
    assert_eq!(send(1, 110), SendMessageStatus::Success);
    assert_eq!(send(1, 110), SendMessageStatus::Success);
    assert_eq!(send(1, 1), SendMessageStatus::ErrorResourceExhaustion);
    assert_eq!(send(2, 110), SendMessageStatus::Success);
    assert_eq!(send(3, 1), SendMessageStatus::ErrorResourceExhaustion);
    assert_eq!(test.a.association.stream_buffered_amount(1), 220);
    assert_eq!(test.a.association.stream_buffered_amount(9), 0);
    assert_eq!(test.a.association.total_buffered_amount(), 330);
}

#[test]
fn many_messages_go_in_few_packets() {
    let mut test = Test::connected();
    let messages = (0..100).map(|_| Message::new(1, PPID, [1, 2]));
    let statuses = test
        .a
        .call(|a| a.send_many_messages(messages, &Default::default(), test.now_us));

    assert_eq!(statuses, [SendMessageStatus::Success; 100]);
    assert_eq!(test.a.packets.len(), 3);
    test.exchange();
    assert_eq!(test.z.take_ppids(), [PPID; 100]);
}

#[test]
fn too_large_received_messages_are_dropped() {
    let mut test = Test::connected_with(
        test_options(),
        SctpOptions {
            max_receive_message_size: 1000,
            max_message_overhead: 10,
            ..test_options()
        },
    );

    test.send(1, 1, 1011);
    test.send(1, 2, 1010);
    test.exchange();
    assert_eq!(test.z.take_ppids(), [2]);

    // The receiver window can hold the biggest message.
    let association = Association::new(
        SctpOptions {
            max_receive_message_size: 1_000_000,
            max_message_overhead: 100,
            max_receiver_window_buffer_size: 65536,
            ..test_options()
        },
        false,
    );
    let parameters = association.dump_parameters();

    assert!(parameters.max_receiver_window_buffer_size > 1_111_000);
    assert_eq!(parameters.max_receive_message_size, 1_000_000);
    assert_eq!(parameters.port, 5000);
    assert!(!parameters.is_data_channel);
}

#[test]
fn buffered_amounts() {
    let low = AssociationEvent::StreamBufferedAmountLow(1);
    let mut test = Test::connected();

    // The default threshold is 0.
    test.send(1, PPID, 10);
    assert_eq!(test.a.take_events(), std::slice::from_ref(&low));
    test.exchange();

    test.a
        .call(|a| a.set_stream_buffered_amount_low_threshold(1, 3000));
    assert_eq!(
        test.a.association.stream_buffered_amount_low_threshold(1),
        3000
    );
    assert_eq!(
        test.a.association.stream_buffered_amount_low_threshold(2),
        0
    );
    assert_eq!(test.a.take_events(), []);
    test.send(1, PPID, 20000);
    assert!(test.a.association.stream_buffered_amount(1) > 3000);
    assert_eq!(test.a.take_events(), []);
    test.exchange();
    assert_eq!(test.a.take_events(), std::slice::from_ref(&low));

    // The threshold is raised above the amount.
    let mut test = Test::with_options(
        SctpOptions {
            default_stream_buffered_amount_low_threshold: 5,
            total_buffered_amount_low_threshold: 8,
            ..test_options()
        },
        test_options(),
    );

    test.send(1, PPID, 10);
    assert_eq!(
        test.a.association.stream_buffered_amount_low_threshold(1),
        5
    );
    test.a
        .call(|a| a.set_stream_buffered_amount_low_threshold(1, 9));
    assert_eq!(test.a.take_events(), []);
    test.a
        .call(|a| a.set_stream_buffered_amount_low_threshold(1, 10));
    assert_eq!(test.a.take_events(), [low]);
    test.connect();
    assert!(test
        .a
        .events
        .contains(&AssociationEvent::TotalBufferedAmountLow));
}

#[test]
fn metrics() {
    let mut test = Test::connected();
    let initial_a_rwnd = 5 * 1024 * 1024 * 9 / 10;

    assert_eq!(
        test.a.metrics(),
        AssociationMetrics {
            tx_packets_count: 2,
            tx_messages_count: 0,
            rx_packets_count: 2,
            rx_messages_count: 0,
            rtx_packets_count: 0,
            rtx_bytes_count: 0,
            cwnd_bytes: 11910,
            srtt_ms: None,
            unack_data_count: 0,
            peer_rwnd_bytes: 5 * 1024 * 1024,
            peer_implementation: SctpImplementation::Mediasoup,
            negotiated_max_outbound_streams: 65535,
            negotiated_max_inbound_streams: 65535,
            uses_partial_reliability: true,
            uses_message_interleaving: true,
            uses_re_config: true,
            uses_zero_checksum: false,
        }
    );
    test.send(1, PPID, 2);
    assert_eq!(test.a.metrics().unack_data_count, 1);
    test.a_to_z();
    test.now_us += 2 * MS;
    test.z_to_a();
    assert_eq!(test.a.metrics().srtt_ms, Some(2));
    assert_eq!(test.a.metrics().unack_data_count, 0);
    assert_eq!(test.a.metrics().peer_rwnd_bytes, initial_a_rwnd);
    assert_eq!(test.a.metrics().tx_packets_count, 3);
    assert_eq!(test.a.metrics().rx_packets_count, 3);
    assert_eq!(test.a.metrics().tx_messages_count, 1);
    assert_eq!(test.z.metrics().rx_packets_count, 3);
    assert_eq!(test.z.metrics().rx_messages_count, 1);

    test.send(1, PPID, 1191 * 2 + 1);
    assert_eq!(test.a.metrics().unack_data_count, 3);
    test.a_to_z();
    test.a_to_z();
    test.z_to_a();
    assert_eq!(test.a.metrics().unack_data_count, 1);
    assert!(test.a.metrics().peer_rwnd_bytes < initial_a_rwnd);
    test.a_to_z();
    test.advance(200 * MS);
    test.exchange();
    assert_eq!(test.a.metrics().unack_data_count, 0);
    assert_eq!(test.a.metrics().peer_rwnd_bytes, initial_a_rwnd);
    assert_eq!(test.z.metrics().rx_messages_count, 2);
}

#[test]
fn delayed_acks() {
    let mut test = Test::connected();

    // With a big congestion window the SACK is not requested, so it is delayed.
    test.a.association.options.immediate_sack_under_cwnd_mtus = 0;
    test.a
        .association
        .tcb
        .as_mut()
        .unwrap()
        .options
        .immediate_sack_under_cwnd_mtus = 0;
    test.send(1, PPID, 2);
    test.exchange();
    test.send(1, PPID, 2);
    test.a_to_z();
    assert!(test.z.packets.is_empty());
    // It is bundled with data.
    test.z
        .call(|z| z.send_message(Message::new(1, 1, [1]), &Default::default(), test.now_us));
    assert_eq!(chunk_names(&test.z.packets[0]), "Sack+IData");
}

#[test]
fn stream_priorities() {
    let mut test = Test::new();

    assert_eq!(test.a.association.stream_priority(1), 256);
    for (stream_id, priority) in [(1, 700), (2, 200), (3, 100)] {
        test.a.association.set_stream_priority(stream_id, priority);
        assert_eq!(test.a.association.stream_priority(stream_id), priority);
    }

    for (len, count) in [(10, 3), (1191 * 20, 2)] {
        let mut test = Test::new();

        for (stream_id, priority) in [(1, 700), (2, 200), (3, 100)] {
            test.a.association.set_stream_priority(stream_id, priority);
        }
        test.send(3, 301, len);
        test.send(1, 101, len);
        test.send(2, 201, len);
        for index in 1..count {
            test.send(1, 101 + index, len);
        }
        test.connect();
        test.exchange();
        assert_eq!(
            test.z.take_ppids(),
            [&[101, 102, 103][..count as usize], &[201, 301]].concat()
        );
    }

    // A message with higher priority interrupts the one being sent.
    let mut test = Test::connected();

    test.a.association.set_stream_priority(2, 128);
    test.a.association.set_stream_priority(1, 512);
    test.send(2, 201, 1191 * 20);
    test.send(1, 101, 10);
    test.send(1, 102, 1191 * 20);
    test.exchange();
    assert_eq!(test.z.take_ppids(), [101, 102, 201]);
}

// Loss and partial reliability.

#[test]
fn normal_retransmission() {
    let mut test = Test::connected();

    test.send(1, PPID, 10);
    test.a.packets.clear();
    test.advance(500 * MS - 1);
    assert!(test.a.packets.is_empty());
    test.advance(1);
    assert_eq!(test.a.sent_chunk_types(), ["IData"]);
    // The timeout is doubled every time.
    test.advance(1000 * MS);
    assert_eq!(test.a.packets.len(), 1);
    test.exchange();
    assert_eq!(test.z.take_ppids(), [PPID]);
    assert_eq!(test.a.metrics().rtx_packets_count, 2);
    assert_eq!(test.a.metrics().rtx_bytes_count, 2 * 32);
}

#[test]
fn fast_retransmission() {
    for packets in [5, 20] {
        let mut test = Test::connected();

        test.send(1, PPID, 1191 * packets);
        test.a_to_z();
        // The second packet is lost.
        test.a.packets.pop_front();
        test.exchange();
        // It took no time, and it was only retransmitted once.
        assert_eq!(test.z.take_ppids(), [PPID]);
        assert_eq!(test.a.metrics().rtx_packets_count, 1);
        assert_eq!(test.a.metrics().rtx_bytes_count, 1176);
    }
}

#[test]
fn unreachable_peer() {
    let mut test = Test::connected();

    test.send(1, PPID, 10);
    for retransmission in 0..=10 {
        assert_eq!(test.a.state(), AssociationState::Connected);
        test.a.packets.clear();
        test.now_us += (500 * MS) << retransmission;
        test.a.call(|a| a.handle_timeout(test.now_us));
        test.a.packets.clear();
    }
    assert_eq!(test.a.closure(), Some((ErrorKind::TooManyRetries, false)));
    assert_eq!(test.a.association.next_timeout(), None);
}

#[test]
fn limited_retransmissions() {
    for options in [test_options(), without_interleaving()] {
        for is_reported_by_sacks in [false, true] {
            let mut test = Test::connected_with(options.clone(), options.clone());
            let with_id = |lifecycle_id| SendMessageOptions {
                lifecycle_id: Some(lifecycle_id),
                ..rtx_limit(0)
            };

            test.send_with(1, 51, 1000, &with_id(1));
            test.send_with(1, 52, 1000, &with_id(2));
            test.send_with(1, 53, 1000, &with_id(3));
            if is_reported_by_sacks {
                test.send_with(1, 54, 1000, &with_id(4));
                test.send_with(1, 55, 1000, &with_id(5));
            }
            test.a_to_z();
            test.a.packets.pop_front();
            test.exchange();
            if !is_reported_by_sacks {
                // Three SACKs would report the loss, but there are fewer, so wait for the T3-rtx
                // timer.
                assert_eq!(test.z.take_ppids(), [51]);
                test.exchange_during(1000 * MS);
                assert_eq!(test.z.take_ppids(), [53]);
            } else {
                assert_eq!(test.z.take_ppids(), [51, 53, 54, 55]);
                test.exchange_during(1000 * MS);
            }
            assert_eq!(test.a.metrics().rtx_packets_count, 0);

            let events = test.a.take_events();
            let events_of = |id| {
                events
                    .iter()
                    .filter(|event| match event {
                        AssociationEvent::LifecycleMessageFullySent(lifecycle_id)
                        | AssociationEvent::LifecycleMessageExpired { lifecycle_id, .. }
                        | AssociationEvent::LifecycleMessageDelivered(lifecycle_id)
                        | AssociationEvent::LifecycleMessageEnd(lifecycle_id) => {
                            *lifecycle_id == id
                        }
                        _ => false,
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };

            for id in [1, 3] {
                assert_eq!(
                    events_of(id),
                    [
                        AssociationEvent::LifecycleMessageFullySent(id),
                        AssociationEvent::LifecycleMessageDelivered(id),
                        AssociationEvent::LifecycleMessageEnd(id),
                    ]
                );
            }
            assert_eq!(
                events_of(2),
                [
                    AssociationEvent::LifecycleMessageFullySent(2),
                    AssociationEvent::LifecycleMessageExpired {
                        lifecycle_id: 2,
                        maybe_delivered: true
                    },
                    AssociationEvent::LifecycleMessageEnd(2),
                ]
            );
        }
    }
}

#[test]
fn abandoned_while_being_sent() {
    for options in [test_options(), without_interleaving()] {
        let mut test = Test::connected_with(options.clone(), options);

        // It does not fit in the congestion window.
        test.send_with(
            1,
            51,
            1191 * 20,
            &SendMessageOptions {
                lifecycle_id: Some(1),
                ..rtx_limit(0)
            },
        );
        test.send(1, 52, 10);
        test.a_to_z();
        test.a.packets.pop_front();
        test.exchange_during(1000 * MS);
        assert!(test
            .a
            .events
            .contains(&AssociationEvent::LifecycleMessageExpired {
                lifecycle_id: 1,
                maybe_delivered: false
            }));
        // The next one is delivered.
        assert_eq!(test.z.take_ppids(), [52]);
        assert_eq!(test.a.association.total_buffered_amount(), 0);
    }
}

#[test]
fn lifetimes() {
    let mut test = Test::new();
    let options = |lifetime_us, lifecycle_id| SendMessageOptions {
        lifetime_us: Some(lifetime_us),
        lifecycle_id: Some(lifecycle_id),
        ..Default::default()
    };

    // Expired in the send queue.
    test.send_with(1, 51, 10, &options(10 * MS, 1));
    test.send_with(1, 52, 10, &options(11 * MS, 2));
    test.now_us += 10 * MS + 1;
    test.connect();
    assert_eq!(test.z.take_ppids(), [52]);
    assert!(test
        .a
        .events
        .contains(&AssociationEvent::LifecycleMessageExpired {
            lifecycle_id: 1,
            maybe_delivered: false
        }));

    // Expired before being retransmitted.
    test.a.events.clear();
    test.send_with(1, 53, 10, &options(100 * MS, 3));
    test.a.packets.clear();
    test.exchange_during(1000 * MS);
    assert!(test
        .a
        .events
        .contains(&AssociationEvent::LifecycleMessageExpired {
            lifecycle_id: 3,
            maybe_delivered: true
        }));
    test.send(1, 54, 10);
    test.exchange();
    assert_eq!(test.z.take_ppids(), [54]);

    // They are ignored without partial reliability.
    let without_partial_reliability = SctpOptions {
        enable_partial_reliability: false,
        ..test_options()
    };
    let mut test = Test::connected_with(without_partial_reliability, test_options());

    test.send_with(1, 55, 10, &options(0, 5));
    test.a.packets.clear();
    test.exchange_during(500 * MS);
    assert_eq!(test.z.take_ppids(), [55]);
}

#[test]
fn duplicate_forward_tsns_are_rate_limited() {
    let mut test = Test::connected();
    let send = |test: &mut Test, ppid| {
        test.send_with(1, ppid, 10, &rtx_limit(0));

        test.a.packets.pop_front().unwrap()
    };
    let deliver_and_ack = |test: &mut Test, packet: &[u8]| {
        test.z.call(|z| z.receive(packet, test.now_us));
        test.z_to_a();
    };
    let forward_tsn = |packet: &[u8]| match &Packet::parse(packet).unwrap().chunks[..] {
        [Chunk::IForwardTsn(chunk), ..] => chunk.new_cumulative_tsn,
        chunks => panic!("{chunks:?}"),
    };
    let first_tsn = test.a_parameters().local_initial_tsn;

    // The first one is lost.
    let packets = [51, 52, 53, 54].map(|ppid| send(&mut test, ppid));

    test.advance(50 * MS);
    for packet in &packets[1..] {
        deliver_and_ack(&mut test, packet);
    }
    assert_eq!(forward_tsn(&test.a.packets[0]), first_tsn);
    test.exchange();

    // Other one is lost. The FORWARD-TSN advances so it is sent.
    send(&mut test, 55);
    for ppid in [56, 57, 58] {
        let packet = send(&mut test, ppid);

        deliver_and_ack(&mut test, &packet);
    }
    assert_eq!(
        forward_tsn(&test.a.packets.pop_front().unwrap()),
        first_tsn.wrapping_add(4)
    );

    // That one was lost, and it is not sent again until some time passes.
    let packet = send(&mut test, 59);

    deliver_and_ack(&mut test, &packet);
    assert!(test.a.packets.is_empty());
    test.advance(200 * MS);

    let packet = send(&mut test, 60);

    assert_eq!(chunk_names(&packet), "IForwardTsn+IData");
    assert_eq!(forward_tsn(&packet), first_tsn.wrapping_add(4));
}

#[test]
fn unnegotiated_forward_tsn() {
    let mut test = Test::connected_with(
        SctpOptions {
            enable_partial_reliability: false,
            ..test_options()
        },
        test_options(),
    );

    test.inject(&[Chunk::ForwardTsn(ForwardTsnChunk {
        new_cumulative_tsn: 1,
        skipped_streams: vec![],
    })]);
    assert_eq!(
        test.a.closure(),
        Some((ErrorKind::ProtocolViolation, false))
    );
    assert_eq!(test.a.state(), AssociationState::Closed);
    assert_eq!(test.a.association.next_timeout(), None);
    test.exchange();
    assert_eq!(test.z.closure(), Some((ErrorKind::PeerReported, false)));
}

/// Xorshift generator, so that tests are reproducible.
struct Random(u64);

impl Random {
    fn next(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;

        self.0 % limit
    }
}

/// Packets in the network: arrival time (negated, so that the first one is the greatest), order,
/// whether it goes to Z, and data.
type Network = BinaryHeap<(i64, u64, bool, Vec<u8>)>;

impl Test {
    /// Moves packets with the given percentage of loss and of duplicates, and with random delays,
    /// until everything is delivered or the given time passes.
    fn exchange_through_bad_network(
        &mut self,
        random: &mut Random,
        loss: u64,
        duplicates: u64,
        us: i64,
    ) {
        let end_us = self.now_us + us;
        let mut network = Network::new();
        let mut order = 0;

        while self.now_us < end_us {
            for (peer, is_from_a) in [(&mut self.a, true), (&mut self.z, false)] {
                for packet in peer.packets.drain(..) {
                    let copies = if random.next(100) < loss {
                        0
                    } else if random.next(100) < duplicates {
                        2
                    } else {
                        1
                    };

                    for _ in 0..copies {
                        let delay_us = 10 * MS + random.next(20_000) as i64;

                        order += 1;
                        network.push((
                            -(self.now_us + delay_us),
                            u64::MAX - order,
                            is_from_a,
                            packet.clone(),
                        ));
                    }
                }
            }

            let arrival_us = network.peek().map(|(time, ..)| -time);
            let timeouts = [&self.a, &self.z].map(|peer| peer.association.next_timeout());
            let Some(time_us) = timeouts.into_iter().chain([arrival_us]).flatten().min() else {
                break;
            };

            self.now_us = self.now_us.max(time_us);

            while let Some((_, _, is_from_a, packet)) = network
                .peek()
                .is_some_and(|(time, ..)| -time <= self.now_us)
                .then(|| network.pop())
                .flatten()
            {
                let to = if is_from_a { &mut self.z } else { &mut self.a };

                to.call(|to| to.receive(&packet, self.now_us));
            }

            self.advance(0);
        }
    }
}

#[test]
fn bad_network() {
    for seed in 1..=12 {
        for options in [test_options(), without_interleaving()] {
            let options = SctpOptions {
                zero_checksum_method: if seed % 2 == 0 {
                    ZeroChecksumMethod::SctpOverDtls
                } else {
                    ZeroChecksumMethod::None
                },
                // So that the association is not closed due to consecutive losses.
                max_retransmissions: None,
                max_init_retransmissions: None,
                timer_max_backoff_timeout_us: Some(3000 * MS),
                ..options
            };
            let mut random = Random(seed);
            let mut test = Test::with_options(options.clone(), options);

            test.z.association.connect_on_received_data = true;
            test.a.call(|a| a.connect(test.now_us));

            // Reliable messages in both directions and in several streams.
            let messages = (0..40)
                .map(|index| {
                    let len = 1 + random.next(20_000) as usize;

                    Message::new(index % 4, u32::from(index), vec![index as u8; len])
                })
                .collect::<Vec<_>>();

            for message in &messages {
                for peer in [&mut test.a, &mut test.z] {
                    peer.call(|peer| {
                        peer.send_message(
                            message.clone(),
                            &SendMessageOptions {
                                unordered: message.stream_id == 3,
                                ..Default::default()
                            },
                            test.now_us,
                        )
                    });
                }
            }
            test.exchange_through_bad_network(&mut random, 10, 10, 120_000 * MS);

            for peer in [&mut test.a, &mut test.z] {
                assert_eq!(peer.state(), AssociationState::Connected);

                let received = peer.take_messages();

                assert_eq!(received.len(), messages.len());
                for stream_id in 0..4 {
                    let of_stream = |messages: &[Message]| {
                        messages
                            .iter()
                            .filter(|message| message.stream_id == stream_id)
                            .cloned()
                            .collect::<Vec<_>>()
                    };
                    let mut received = of_stream(&received);

                    // This one is unordered.
                    if stream_id == 3 {
                        received.sort_by_key(|message| message.ppid);
                    }
                    assert!(received == of_stream(&messages));
                }
                assert_eq!(peer.metrics().unack_data_count, 0);
            }
        }
    }
}

#[test]
fn unreliable_messages_in_bad_network() {
    for seed in 1..=12 {
        for options in [test_options(), without_interleaving()] {
            let options = SctpOptions {
                max_retransmissions: None,
                ..options
            };
            let mut random = Random(seed);
            let mut test = Test::connected_with(options.clone(), options);

            for ppid in 0..200 {
                let send_options = match ppid % 4 {
                    0 => rtx_limit(0),
                    1 => rtx_limit(1),
                    2 => SendMessageOptions {
                        lifetime_us: Some(50 * MS),
                        ..Default::default()
                    },
                    _ => SendMessageOptions {
                        unordered: true,
                        ..rtx_limit(0)
                    },
                };
                let len = 1 + random.next(3000) as usize;

                test.send_with((ppid % 4) as u16, ppid, len, &send_options);
                if ppid % 10 == 0 {
                    test.exchange_through_bad_network(&mut random, 15, 5, 30 * MS);
                }
            }
            test.exchange_through_bad_network(&mut random, 15, 5, 60_000 * MS);

            let ppids = test.z.take_ppids();

            assert!(ppids.len() < 200 && ppids.len() > 60, "{}", ppids.len());
            for stream in 0..3 {
                let of_stream = ppids.iter().filter(|ppid| *ppid % 4 == stream);

                assert!(of_stream.is_sorted());
            }

            // The association still works.
            test.send(0, 1000, 5000);
            test.exchange_through_bad_network(&mut random, 0, 0, 60_000 * MS);
            assert_eq!(test.z.take_ppids(), [1000]);
            assert_eq!(test.a.metrics().unack_data_count, 0);
        }
    }
}

// Heartbeats.

#[test]
fn heartbeats() {
    let mut test = Test::connected();

    test.advance(30_000 * MS - 1);
    assert!(test.a.packets.is_empty());
    test.advance(1);
    assert_eq!(chunk_names(&test.a.packets[0]), "HeartbeatRequest");
    assert_eq!(chunk_names(&test.z.packets[0]), "HeartbeatRequest");
    test.z.packets.clear();
    test.now_us += 7 * MS;
    test.a_to_z();
    assert_eq!(chunk_names(&test.z.packets[0]), "HeartbeatAck");
    test.z_to_a();
    assert_eq!(test.a.metrics().srtt_ms, Some(7));
    assert_eq!(test.a.events, []);

    // They are not sent if disabled.
    let options = SctpOptions {
        heartbeat_interval_us: 0,
        ..test_options()
    };
    let test = Test::connected_with(options.clone(), options);

    assert_eq!(test.a.association.next_timeout(), None);
}

#[test]
fn unanswered_heartbeats() {
    for is_last_one_answered in [false, true] {
        let mut test = Test::connected();
        let mut interval_us = 30_000 * MS;

        for _ in 0..10 {
            test.advance(interval_us);
            assert_eq!(test.a.sent_chunk_types(), ["HeartbeatRequest"]);
            test.advance(1000 * MS);
            interval_us = 29_000 * MS;
        }
        test.advance(interval_us);
        test.z.packets.clear();
        if is_last_one_answered {
            test.exchange();
        }
        test.now_us += 1000 * MS;
        test.a.call(|a| a.handle_timeout(test.now_us));
        assert_eq!(
            test.a.closure(),
            (!is_last_one_answered).then_some((ErrorKind::TooManyRetries, false))
        );
    }
}

#[test]
fn received_heartbeats() {
    let mut test = Test::connected();
    // All the parameters are echoed.
    let parameters = [0, 1, 0, 6, 1, 2, 0, 0, 0x99, 0, 0, 5, 1];

    test.inject(&[Chunk::HeartbeatRequest(&parameters)]);
    assert_eq!(
        Packet::parse(&test.a.packets.pop_front().unwrap())
            .unwrap()
            .chunks,
        [Chunk::HeartbeatAck(&parameters)]
    );

    for (len, is_echoed) in [(1168, true), (1169, false)] {
        let parameter = Parameter::HeartbeatInfo(&vec![1; len]).to_bytes();

        test.inject(&[Chunk::HeartbeatRequest(&parameter)]);
        assert_eq!(test.a.sent_chunk_types().len(), usize::from(is_echoed));
    }

    // Wrong replies do not change the RTT.
    for (info, has_error) in [
        (None, true),
        (Some(&[][..]), true),
        (Some(&[0; 7]), true),
        (Some(&[0; 8]), false),
        (Some(&[0xFF; 8]), false),
        (Some(&(START_US + 1).to_be_bytes()), false),
    ] {
        let parameter = info.map_or(vec![], |info| Parameter::HeartbeatInfo(info).to_bytes());

        test.inject(&[Chunk::HeartbeatAck(&parameter)]);
        assert_eq!(test.a.has_error(ErrorKind::ParseFailed), has_error);
        assert_eq!(test.a.metrics().srtt_ms, None);
        test.a.events.clear();
    }
}

// Stream resets.

#[test]
fn reset_streams() {
    let mut test = Test::new();

    assert_eq!(
        test.a.association.reset_streams(&[1], test.now_us),
        ResetStreamsStatus::NotConnected
    );
    test.connect();
    test.send(1, 1, 2);
    test.send(2, 2, 2);
    test.exchange();
    assert_eq!(test.z.take_ppids(), [1, 2]);
    test.a.events.clear();

    let status = test.a.call(|a| a.reset_streams(&[2, 1], test.now_us));

    assert_eq!(status, ResetStreamsStatus::Performed);
    // Messages wait until the reset is performed. The other streams are not affected.
    test.send(1, 3, 2);
    test.send(4, 4, 2);
    assert_eq!(test.a.association.stream_buffered_amount(1), 2);
    test.exchange();
    assert_eq!(
        test.a.events[..2],
        [
            AssociationEvent::StreamBufferedAmountLow(4),
            AssociationEvent::StreamsResetPerformed(vec![1, 2]),
        ]
    );
    assert_eq!(
        test.z.events[0],
        AssociationEvent::InboundStreamsReset(vec![1, 2])
    );
    assert_eq!(test.z.take_ppids(), [4, 3]);
}

#[test]
fn reset_streams_with_data() {
    for options in [test_options(), without_interleaving()] {
        for lost_packet in 0..6 {
            let mut test = Test::connected_with(options.clone(), options.clone());

            // The first message is being sent, so it is completed before the reset. The second one
            // is discarded.
            test.send(1, 1, 1191 * 15);
            test.send(1, 2, 10);
            test.a.call(|a| a.reset_streams(&[1], test.now_us));
            test.send(1, 3, 10);
            test.a.packets.remove(lost_packet);
            test.exchange_during(10_000 * MS);
            test.send(1, 4, 10);
            test.exchange_during(10_000 * MS);
            assert!(test
                .a
                .events
                .contains(&AssociationEvent::StreamsResetPerformed(vec![1])));

            // The reset is reported just after the first message.
            let events = test.z.take_events();

            assert_eq!(events.len(), 4, "{lost_packet}");
            assert_eq!(events[1], AssociationEvent::InboundStreamsReset(vec![1]));
            for (event, ppid) in [(&events[0], 1), (&events[2], 3), (&events[3], 4)] {
                assert!(
                    matches!(event, AssociationEvent::MessageReceived(message) if message.ppid == ppid)
                );
            }
        }
    }
}

#[test]
fn unanswered_reset() {
    let mut test = Test::connected();

    test.a.call(|a| a.reset_streams(&[1], test.now_us));

    let packet = test.a.packets.pop_front().unwrap();

    // The very same request is sent again.
    test.advance(500 * MS);
    assert_eq!(test.a.packets.pop_front().unwrap(), packet);
    for retransmission in 1..10 {
        test.now_us += (500 * MS) << retransmission;
        // Skip heartbeats.
        test.a
            .association
            .tcb
            .as_mut()
            .unwrap()
            .heartbeat
            .interval_timer
            .stop();
        test.a.call(|a| a.handle_timeout(test.now_us));
        assert_eq!(test.a.packets.pop_front().unwrap(), packet);
    }
    test.now_us += (500 * MS) << 10;
    test.a.call(|a| a.handle_timeout(test.now_us));
    assert_eq!(test.a.closure(), Some((ErrorKind::TooManyRetries, false)));
}

/// Sends a request to reset the stream 42 and makes A receive a response with the given result.
fn reply_to_reset_request(result: Result<ReconfigurationResult, u32>) -> Test {
    let mut test = Test::connected();
    let request_seq = test.a_parameters().local_initial_tsn;

    test.a.call(|a| a.reset_streams(&[42], test.now_us));
    // Other one while there is an ongoing request.
    test.a.call(|a| a.reset_streams(&[43], test.now_us));
    assert_eq!(test.a.sent_chunk_types(), ["ReConfig"]);
    test.inject(&[Chunk::ReConfig(vec![Parameter::ReconfigurationResponse(
        ReconfigurationResponse {
            response_seq: request_seq,
            result,
            next_tsns: None,
        },
    )])]);

    test
}

#[test]
fn reset_responses() {
    let test = reply_to_reset_request(Ok(ReconfigurationResult::SuccessPerformed));

    assert_eq!(
        test.a.events,
        [AssociationEvent::StreamsResetPerformed(vec![42])]
    );
    // The pending one is sent.
    assert_eq!(test.a.packets.len(), 1);

    let mut test = reply_to_reset_request(Ok(ReconfigurationResult::Denied));

    assert_eq!(
        test.a.events,
        [AssociationEvent::StreamsResetFailed {
            stream_ids: vec![42],
            message: "DENIED",
        }]
    );
    assert_eq!(test.a.packets.len(), 1);
    // The stream is resumed.
    test.a.packets.clear();
    test.send(42, 1, 10);
    assert_eq!(test.a.sent_chunk_types(), ["IData"]);

    // Unknown result, so the request is sent again.
    let mut test = reply_to_reset_request(Err(99));

    assert!(test.a.has_error(ErrorKind::ParseFailed));
    assert!(test.a.packets.is_empty());
    test.advance(500 * MS);
    assert_eq!(test.a.sent_chunk_types(), ["ReConfig"]);

    // In progress, so the request is sent again as many times as needed.
    let mut test = reply_to_reset_request(Ok(ReconfigurationResult::InProgress));

    assert!(test.a.packets.is_empty() && test.a.events.is_empty());
    test.advance(500 * MS);
    test.exchange();
    assert_eq!(
        test.a.events,
        [
            AssociationEvent::StreamsResetPerformed(vec![42]),
            AssociationEvent::StreamsResetPerformed(vec![43])
        ]
    );
}

#[test]
fn reset_of_many_streams() {
    // 12 bytes of the packet + 4 of the chunk + 16 of the parameter + 2 per stream.
    const MAX_STREAMS: usize = 578;

    for (count, num_requests) in [(MAX_STREAMS, 1), (MAX_STREAMS + 1, 2), (MAX_STREAMS * 3, 3)] {
        let mut test = Test::connected();
        let stream_ids = (0..count as u16).collect::<Vec<_>>();

        test.a.call(|a| a.reset_streams(&stream_ids, test.now_us));
        // There can only be one request at a time.
        assert_eq!(test.a.packets.len(), 1);
        assert_eq!(test.a.packets[0].len(), 1188);
        test.exchange();

        let requests = stream_ids.chunks(MAX_STREAMS).map(<[_]>::to_vec);

        assert_eq!(requests.len(), num_requests);
        assert_eq!(
            test.a.events,
            requests
                .clone()
                .map(AssociationEvent::StreamsResetPerformed)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            test.z.events,
            requests
                .map(AssociationEvent::InboundStreamsReset)
                .collect::<Vec<_>>()
        );
    }
}

/// The streams of all abandoned messages do not fit in a single FORWARD-TSN.
#[test]
fn messages_abandoned_in_many_streams() {
    for options in [test_options(), without_interleaving()] {
        let mut test = Test::connected_with(
            SctpOptions {
                initial_cwnd_mtus: 50,
                max_burst: 50,
                ..options.clone()
            },
            options,
        );

        for stream_id in 0..1000 {
            test.send_with(stream_id, 1, 10, &rtx_limit(0));
        }
        assert!(test.a.packets.len() > 1);
        test.a.packets.clear();
        // The T3-rtx timer expires just once.
        test.exchange_during(2000 * MS);
        for stream_id in 0..1000 {
            test.send(stream_id, 2, 10);
        }
        test.exchange();
        assert_eq!(test.z.take_ppids(), [2; 1000]);
        assert_eq!(test.a.closure(), None);
    }
}

#[test]
fn forward_tsn_is_not_repeated_with_less_room() {
    let mut test = Test::connected_with(
        SctpOptions {
            initial_cwnd_mtus: 50,
            max_burst: 50,
            ..without_interleaving()
        },
        without_interleaving(),
    );
    let first_tsn = test.a_parameters().remote_initial_tsn;
    let take_forward_tsns = |test: &mut Test| {
        mem::take(&mut test.a.packets)
            .iter()
            .flat_map(|packet| Packet::parse(packet).unwrap().chunks)
            .filter(|chunk| matches!(chunk, Chunk::ForwardTsn(_)))
            .count()
    };

    for stream_id in 0..1000 {
        test.send_with(stream_id, 1, 10, &rtx_limit(0));
    }
    test.a.packets.clear();

    let timeout_us = test.a.association.next_timeout().unwrap();

    test.advance(timeout_us - test.now_us);
    assert_eq!(take_forward_tsns(&mut test), 1);

    // The SACK of this data goes along with the message, so there is less room in that packet.
    for index in 0..10 {
        test.inject(&[data_chunk(
            first_tsn.wrapping_add(index),
            1,
            index as u16,
            &[1],
        )]);
        test.send(0, 2, 10);
    }
    assert_eq!(take_forward_tsns(&mut test), 0);
}

#[test]
fn received_reset_requests() {
    for stream_ids in [vec![], vec![1]] {
        let mut test = Test::connected_with(without_interleaving(), without_interleaving());
        let first_tsn = test.a_parameters().remote_initial_tsn;
        let tsn = |index| first_tsn.wrapping_add(index);
        let request = |sequence_index, tsn_index| {
            Chunk::ReConfig(vec![Parameter::OutgoingSsnResetRequest(
                OutgoingSsnResetRequest {
                    request_seq: tsn(sequence_index),
                    response_seq: 0,
                    sender_last_assigned_tsn: tsn(tsn_index),
                    stream_ids: stream_ids.clone(),
                },
            )])
        };
        // Result of the response sent.
        let take_result = |test: &mut Test| {
            let packets = mem::take(&mut test.a.packets);

            packets
                .iter()
                .flat_map(|packet| Packet::parse(packet).unwrap().chunks)
                .find_map(|chunk| match chunk {
                    Chunk::ReConfig(parameters) => match &parameters[..] {
                        [Parameter::ReconfigurationResponse(response)] => response.result.ok(),
                        _ => None,
                    },
                    _ => None,
                })
        };
        let payload = |event: &AssociationEvent| match event {
            AssociationEvent::MessageReceived(message) => message.payload[0],
            event => panic!("{event:?}"),
        };
        let reset = AssociationEvent::InboundStreamsReset(stream_ids.clone());

        test.inject(&[data_chunk(tsn(0), 1, 0, &[1])]);
        assert_eq!(payload(&test.a.take_events()[0]), 1);
        // The TSN 1 was not received.
        test.inject(&[request(0, 1)]);
        assert_eq!(
            take_result(&mut test),
            Some(ReconfigurationResult::InProgress)
        );
        // Sent after the reset.
        test.inject(&[data_chunk(tsn(2), 1, 0, &[3])]);
        assert_eq!(test.a.take_events(), []);
        test.inject(&[data_chunk(tsn(1), 1, 1, &[2])]);

        let events = test.a.take_events();

        assert_eq!(payload(&events[0]), 2);
        assert_eq!(events[1], reset);
        assert_eq!(payload(&events[2]), 3);
        assert_eq!(events.len(), 3);

        // The peer sends the same request again, so the streams are not reset again. But they are if
        // it has other number, because it was already told that the previous one was performed.
        for (sequence_index, is_performed_again) in [(0, false), (0, false), (1, true), (1, false)]
        {
            test.inject(&[request(sequence_index, 1)]);
            assert_eq!(
                take_result(&mut test),
                Some(ReconfigurationResult::SuccessPerformed)
            );
            assert_eq!(
                test.a.take_events().contains(&reset),
                is_performed_again,
                "{sequence_index}"
            );
        }

        // Wrong sequence number.
        test.inject(&[request(9, 1)]);
        assert_eq!(
            take_result(&mut test),
            Some(ReconfigurationResult::ErrorBadSequenceNumber)
        );

        // New request.
        test.inject(&[request(2, 2)]);
        assert_eq!(
            take_result(&mut test),
            Some(ReconfigurationResult::SuccessPerformed)
        );
        assert_eq!(test.a.take_events(), [reset]);

        // Not supported.
        test.inject(&[Chunk::ReConfig(vec![Parameter::IncomingSsnResetRequest {
            request_seq: tsn(3),
            stream_ids: vec![1],
        }])]);
        assert_eq!(
            take_result(&mut test),
            Some(ReconfigurationResult::SuccessNothingToDo)
        );
        assert_eq!(test.a.take_events(), []);
    }
}

#[test]
fn request_performed_while_the_peer_waits() {
    // The peer retries with a new number a request that was performed when leaving the deferred
    // reset, so it is not performed again.
    let mut test = Test::connected_with(without_interleaving(), without_interleaving());
    let first_tsn = test.a_parameters().remote_initial_tsn;
    let request = |request_seq| {
        Chunk::ReConfig(vec![Parameter::OutgoingSsnResetRequest(
            OutgoingSsnResetRequest {
                request_seq,
                response_seq: 0,
                sender_last_assigned_tsn: first_tsn,
                stream_ids: vec![1],
            },
        )])
    };

    test.inject(&[request(first_tsn)]);
    test.inject(&[data_chunk(first_tsn, 1, 0, &[1])]);
    test.inject(&[data_chunk(first_tsn.wrapping_add(1), 1, 0, &[2])]);
    test.inject(&[request(first_tsn.wrapping_add(1))]);
    test.inject(&[data_chunk(first_tsn.wrapping_add(2), 1, 1, &[3])]);

    let events = test.a.take_events();

    assert_eq!(events.len(), 4);
    assert_eq!(events[1], AssociationEvent::InboundStreamsReset(vec![1]));
}

#[test]
fn invalid_re_configs() {
    let mut test = Test::connected();
    let sequence = Parameter::SsnTsnResetRequest { request_seq: 1 };

    for parameters in [
        vec![],
        vec![Parameter::ForwardTsnSupported],
        vec![reset_request(1, 0, &[1]), reset_request(2, 0, &[2])],
        vec![sequence.clone(), sequence.clone()],
        vec![sequence.clone(), sequence.clone(), sequence],
    ] {
        test.a.events.clear();
        test.inject(&[Chunk::ReConfig(parameters)]);
        assert!(test.a.has_error(ErrorKind::ParseFailed));
        assert!(test.a.packets.is_empty());
    }
}

#[test]
fn forward_tsns_during_deferred_reset_are_bounded() {
    let mut test = Test::connected_with(without_interleaving(), without_interleaving());
    let first_tsn = test.a_parameters().remote_initial_tsn;

    test.inject(&[Chunk::ReConfig(vec![Parameter::OutgoingSsnResetRequest(
        OutgoingSsnResetRequest {
            request_seq: first_tsn,
            response_seq: 0,
            sender_last_assigned_tsn: first_tsn.wrapping_add(1),
            stream_ids: vec![1],
        },
    )])]);
    for index in 2..200 {
        test.inject(&[Chunk::ForwardTsn(ForwardTsnChunk {
            new_cumulative_tsn: first_tsn.wrapping_add(index),
            skipped_streams: vec![Default::default(); 290],
        })]);
    }

    let tcb = test.a.association.tcb.as_ref().unwrap();

    assert_eq!(tcb.reassembly_queue.queued_bytes(), 0);
}

// Unexpected and wrong packets.

#[test]
fn unknown_chunks() {
    let abort = Chunk::Abort {
        t: false,
        error_causes: vec![],
    };

    for (chunk_type, is_reported, can_skip) in [
        (0x3F, false, false),
        (0x4F, true, false),
        (0x8F, false, true),
        (0xCF, true, true),
    ] {
        let mut test = Test::connected();
        let tag = test.a_parameters().local_verification_tag;
        let mut packet = build_packet(tag, &[Chunk::CookieEcho(&[1, 2, 3]), abort.clone()]);

        // Change the type of the first chunk.
        packet[12] = chunk_type;

        let packet = {
            let chunks = Packet::parse(&packet).unwrap().chunks;

            build_packet(tag, &chunks)
        };

        test.a.call(|a| a.receive(&packet, test.now_us));
        assert_eq!(test.a.state() == AssociationState::Closed, can_skip);
        assert_eq!(test.a.has_error(ErrorKind::ParseFailed), is_reported);
        assert_eq!(test.a.packets.len(), usize::from(is_reported));
        if is_reported {
            test.a_to_z();
            assert!(test.z.has_error(ErrorKind::PeerReported));
        }
    }

    // It is not sent back if it does not fit.
    for (len, is_sent) in [(1164, true), (1165, false)] {
        let mut test = Test::connected();
        let tag = test.a_parameters().local_verification_tag;
        let mut packet = build_packet(tag, &[Chunk::CookieEcho(&vec![0; len])]);

        packet[12] = 0xFF;

        let packet = {
            let chunks = Packet::parse(&packet).unwrap().chunks;

            build_packet(tag, &chunks)
        };

        test.a.call(|a| a.receive(&packet, test.now_us));
        assert!(test.a.has_error(ErrorKind::ParseFailed));
        assert_eq!(!test.a.packets.is_empty(), is_sent);
    }
}

#[test]
fn data_without_payload() {
    let mut test = Test::connected();
    let tsn = test.a_parameters().remote_initial_tsn;

    test.inject(&[data_chunk(tsn, 1, 0, &[])]);
    assert!(test.a.has_error(ErrorKind::ProtocolViolation));
    assert_eq!(
        Packet::parse(&test.a.packets[0]).unwrap().chunks,
        [Chunk::OperationError(vec![ErrorCause::NoUserData(tsn)])]
    );
}

#[test]
fn exhausted_reassembly_queue() {
    let options = SctpOptions {
        max_receive_message_size: 1000,
        max_receiver_window_buffer_size: 2000,
        ..without_interleaving()
    };
    let mut test = Test::connected_with(options.clone(), options);
    let first_tsn = test.a_parameters().remote_initial_tsn;
    let fragment = |index, len, is_beginning| {
        Chunk::Data(DataChunk {
            tsn: first_tsn.wrapping_add(index),
            immediate_ack: false,
            user_data: UserData {
                payload: &[0; 1000][..len],
                is_beginning,
                ..Default::default()
            },
        })
    };

    test.inject(&[fragment(1, 1000, false)]);
    test.inject(&[fragment(2, 900, false)]);
    assert_eq!(test.a.events, []);
    // Above the watermark only the next TSN is accepted.
    test.inject(&[fragment(4, 100, false)]);
    test.inject(&[fragment(0, 100, true)]);
    assert_eq!(test.a.state(), AssociationState::Connected);
    assert_eq!(test.a.events, []);
    // And nothing if it is full.
    test.a.packets.clear();
    test.inject(&[fragment(3, 100, false)]);
    assert_eq!(
        test.a.closure(),
        Some((ErrorKind::ResourceExhaustion, false))
    );
    assert_eq!(test.a.sent_chunk_types(), ["Abort"]);
}

#[test]
fn chunks_received_without_association() {
    let mut test = Test::new();

    for chunk in [
        data_chunk(1, 1, 0, &[1]),
        Chunk::Sack(SackChunk::default()),
        Chunk::HeartbeatRequest(&[]),
        Chunk::HeartbeatAck(&[]),
        Chunk::ReConfig(vec![]),
        Chunk::Shutdown { cumulative_tsn: 1 },
        Chunk::ShutdownAck,
        Chunk::CookieAck,
        Chunk::InitAck(init_chunk(1, 1)),
        Chunk::OperationError(vec![]),
    ] {
        test.a.events.clear();
        // There is no way to know the right tag.
        test.inject_with_tag(1, std::slice::from_ref(&chunk));
        assert!(test.a.has_error(ErrorKind::ParseFailed), "{chunk:?}");
        test.a
            .call(|a| a.handle_chunk(&Packet::parse(&[0; 12]).unwrap(), &chunk, START_US));
        assert_eq!(test.a.state(), AssociationState::New);
    }
}

#[test]
fn malicious_packets_do_not_panic() {
    let mut random = Random(0xDEAD_BEEF);
    let zero_checksum = zero_checksum(ZeroChecksumMethod::SctpOverDtls);

    for round in 0..300 {
        // Zero checksums make mutated packets be processed.
        let options = SctpOptions {
            enable_message_interleaving: round % 2 == 0,
            max_receive_message_size: 5000,
            max_receiver_window_buffer_size: 10_000,
            ..zero_checksum.clone()
        };
        let mut test = Test::with_options(options.clone(), options);
        let mut captured = Vec::new();

        if round % 5 != 0 {
            test.connect();
        }
        if round % 7 == 0 {
            test.a.call(|a| a.shutdown(test.now_us));
        }

        for step in 0..60 {
            // Keep both of them busy, so that there are packets of all kinds.
            for (peer, seed) in [(&mut test.a, step), (&mut test.z, step + 1)] {
                let len = 1 + random.next(4000) as usize;
                let message = Message::new(seed % 5, 1, vec![1; len]);
                let options = match seed % 3 {
                    0 => rtx_limit(0),
                    1 => SendMessageOptions {
                        unordered: true,
                        lifetime_us: Some(MS),
                        ..Default::default()
                    },
                    _ => Default::default(),
                };

                peer.call(|peer| {
                    peer.send_message(message, &options, test.now_us);
                    if seed % 6 == 0 {
                        peer.reset_streams(&[seed % 5], test.now_us);
                    }
                });
                captured.extend(peer.packets.iter().cloned());
            }

            let mut packet = if captured.is_empty() || random.next(10) == 0 {
                (0..12 + random.next(20) * 4)
                    .map(|_| random.next(256) as u8)
                    .collect()
            } else {
                captured[random.next(captured.len() as u64) as usize].clone()
            };

            for _ in 0..random.next(4) {
                let index = random.next(packet.len() as u64) as usize;

                // Leave the tag as is, otherwise almost all packets are discarded.
                if !(4..8).contains(&index) {
                    packet[index] = random.next(256) as u8;
                }
            }
            if random.next(5) == 0 {
                packet.truncate(random.next(packet.len() as u64 + 1) as usize);
            }
            if packet.len() >= 12 {
                packet[8..12].fill(0);
            }

            // Both of them, since the tag is only right for one.
            test.a.call(|a| a.receive(&packet, test.now_us));
            test.z.call(|z| z.receive(&packet, test.now_us));
            for peer in [&mut test.a, &mut test.z] {
                if random.next(3) == 0 {
                    peer.packets.pop_front();
                }
            }
            if step % 4 == 0 {
                if !test.a.packets.is_empty() {
                    test.a_to_z();
                }
                if !test.z.packets.is_empty() {
                    test.z_to_a();
                }
            }
            test.advance(random.next(300_000) as i64);
            for peer in [&test.a, &test.z] {
                let queued_bytes = peer
                    .association
                    .tcb
                    .as_ref()
                    .map_or(0, |tcb| tcb.reassembly_queue.queued_bytes());

                assert!(queued_bytes <= 10_000 + 1200);
            }
        }
    }
}

#[test]
fn shutdown_when_already_shutting_down() {
    // Requested by the peer.
    let mut test = Test::connected();

    test.z.call(|z| z.shutdown(test.now_us));
    test.z_to_a();
    assert_eq!(test.a.sent_chunk_types(), ["ShutdownAck"]);
    test.a.call(|a| a.shutdown(test.now_us));
    assert!(test.a.packets.is_empty());

    // Waiting for data to be acknowledged.
    let mut test = Test::connected();

    test.send(1, PPID, 2);
    assert_eq!(test.a.sent_chunk_types(), ["IData"]);
    for _ in 0..2 {
        test.a.call(|a| a.shutdown(test.now_us));
        assert_eq!(test.a.state(), AssociationState::ShuttingDown);
        assert!(test.a.packets.is_empty());
    }

    // The peer restarts in the meantime.
    let cookie = plain_cookie(0x5566_7788, 0x1122_3344, test.a_parameters().tie_tag).write(None);

    test.inject_with_tag(0x5566_7788, &[Chunk::CookieEcho(&cookie)]);
    assert_eq!(test.a.state(), AssociationState::ShuttingDown);

    let packet = test.a.packets.pop_front().unwrap();

    assert_eq!(
        Packet::parse(&packet).unwrap().chunks,
        [Chunk::OperationError(vec![
            ErrorCause::CookieReceivedWhileShuttingDown
        ])]
    );
}

#[test]
fn chunks_after_a_cookie_echo_that_matches_no_case() {
    let mut test = Test::connected();
    let tag = 0x1234_5678;
    let cookie = plain_cookie(tag, test.a_parameters().remote_verification_tag, 1234).write(None);

    test.inject_with_tag(
        tag,
        &[
            Chunk::CookieEcho(&cookie),
            Chunk::Abort {
                t: false,
                error_causes: vec![],
            },
        ],
    );
    assert_eq!(test.a.state(), AssociationState::Connected);
    assert!(test.a.packets.is_empty());
}

#[test]
fn retransmitted_message_that_is_too_large() {
    let options = SctpOptions {
        max_receive_message_size: 100,
        ..test_options()
    };
    let mut test = Test::connected_with(test_options(), options);

    test.send(1, 51, 200);
    test.send(1, 52, 10);
    test.a.packets.pop_front();
    test.a_to_z();
    assert_eq!(test.z.take_ppids(), []);
    test.exchange_during(10_000 * MS);
    assert_eq!(test.z.take_ppids(), [52]);
}

/// Streams can only be notified if their messages were rejected because of their own limit.
#[test]
fn notifications_after_rejected_messages() {
    let is_low = |test: &Test, stream_id| {
        let event = AssociationEvent::StreamBufferedAmountLow(stream_id);

        test.a.events.contains(&event)
    };
    let count_total_low = |test: &Test| {
        let events = test.a.events.iter();

        events
            .filter(|event| **event == AssociationEvent::TotalBufferedAmountLow)
            .count()
    };
    let send = |test: &mut Test, stream_id, len| {
        let message = Message::new(stream_id, PPID, vec![0; len]);

        test.a
            .call(|a| a.send_message(message, &Default::default(), test.now_us))
    };

    // Other stream fills the send buffer.
    let options = SctpOptions {
        max_send_buffer_size: 4000,
        total_buffered_amount_low_threshold: 3000,
        ..test_options()
    };
    let mut test = Test::with_options(options, test_options());

    for _ in 0..4 {
        assert_eq!(send(&mut test, 2, 1000), SendMessageStatus::Success);
    }
    assert_eq!(
        send(&mut test, 1, 10),
        SendMessageStatus::ErrorResourceExhaustion
    );
    assert_eq!(count_total_low(&test), 0);
    test.connect();
    assert_eq!(test.a.association.stream_buffered_amount(2), 0);
    assert_eq!(count_total_low(&test), 1);
    assert!(is_low(&test, 2) && !is_low(&test, 1));

    // The stream reaches its limit.
    let options = SctpOptions {
        max_send_buffer_size: 4000,
        per_stream_send_queue_limit: 1000,
        default_stream_buffered_amount_low_threshold: 500,
        ..test_options()
    };
    let mut test = Test::with_options(options, test_options());

    for status in [
        SendMessageStatus::Success,
        SendMessageStatus::Success,
        SendMessageStatus::ErrorResourceExhaustion,
    ] {
        assert_eq!(send(&mut test, 1, 600), status);
    }
    assert!(!is_low(&test, 1));
    test.connect();
    assert_eq!(test.a.association.stream_buffered_amount(1), 0);
    assert!(is_low(&test, 1));
    assert_eq!(count_total_low(&test), 0);
}

#[test]
fn heartbeats_with_different_intervals() {
    let options = |heartbeat_interval_us| SctpOptions {
        heartbeat_interval_us,
        ..test_options()
    };
    let mut test = Test::connected_with(options(1000 * MS), options(1100 * MS));

    test.advance(1000 * MS);
    assert_eq!(chunk_names(&test.a.packets[0]), "HeartbeatRequest");
    assert!(test.z.packets.is_empty());
    test.a_to_z();
    test.z_to_a();
    test.advance(100 * MS);
    assert_eq!(chunk_names(&test.z.packets[0]), "HeartbeatRequest");
    test.z_to_a();
    assert_eq!(chunk_names(&test.a.packets[0]), "HeartbeatAck");
}

#[test]
fn reset_request_bundled_with_other_chunks() {
    // It needs 4 bytes for the chunk, 16 for the parameter and 2 per stream, plus the padding.
    for (len, available_len, expected_stream_ids) in [
        (1140, 20, &[][..]),
        (1136, 24, &[40, 41]),
        (1132, 28, &[40, 41, 42, 43]),
        (1128, 32, &[40, 41, 42, 43, 44]),
    ] {
        let mut test = Test::connected();
        let (tcb, mut ctx) = test.a.association.tcb(test.now_us).unwrap();

        for stream_ids in [&[42][..], &[43, 44, 41], &[42, 40]] {
            tcb.reset_streams(&mut ctx, stream_ids);
        }

        let mut packet = tcb.create_packet();

        packet.add(&data_chunk(1, 1, 0, &vec![0; len]));
        assert_eq!(packet.available_len(), available_len);
        assert!(tcb.should_send_stream_reset_request(&ctx));
        tcb.add_stream_reset_request(&mut ctx, &mut packet);
        assert_eq!(
            tcb.should_send_stream_reset_request(&ctx),
            expected_stream_ids.is_empty()
        );

        let packet = packet.build(/*write_checksum*/ true);
        let chunks = Packet::parse(&packet).unwrap().chunks;

        // All those that fit go in a single request.
        match &chunks[1..] {
            [Chunk::ReConfig(parameters)] => {
                let [Parameter::OutgoingSsnResetRequest(request)] = &parameters[..] else {
                    panic!("{parameters:?}");
                };

                assert_eq!(request.stream_ids, expected_stream_ids);
            }
            chunks => assert!(expected_stream_ids.is_empty() && chunks.is_empty()),
        }
    }
}

#[test]
fn reset_performed_after_an_unknown_result() {
    let mut test = reply_to_reset_request(Err(7));
    let request_seq = test.a_parameters().local_initial_tsn;

    assert!(test.a.has_error(ErrorKind::ParseFailed));
    test.a.events.clear();
    test.inject(&[Chunk::ReConfig(vec![Parameter::ReconfigurationResponse(
        ReconfigurationResponse::new(request_seq, ReconfigurationResult::SuccessPerformed),
    )])]);
    assert_eq!(
        test.a.events,
        [AssociationEvent::StreamsResetPerformed(vec![42])]
    );
}

#[test]
fn deferred_reset_of_some_streams() {
    let mut test = Test::connected_with(without_interleaving(), without_interleaving());
    let first_tsn = test.a_parameters().remote_initial_tsn;
    let tsn = |index| first_tsn.wrapping_add(index);

    test.inject(&[Chunk::ReConfig(vec![reset_request(
        tsn(0),
        tsn(2),
        &[1, 2],
    )])]);
    assert_eq!(test.a.sent_chunk_types(), ["ReConfig"]);
    assert_eq!(test.a.events, []);

    // The last three messages were sent after the reset, but the stream 3 is not affected.
    test.inject(&[
        data_chunk(tsn(0), 1, 0, &[1]),
        data_chunk(tsn(1), 2, 0, &[2]),
        data_chunk(tsn(2), 3, 0, &[3]),
        data_chunk(tsn(3), 1, 0, &[4]),
        data_chunk(tsn(4), 2, 0, &[5]),
        data_chunk(tsn(5), 3, 1, &[6]),
    ]);

    let message = |stream_id, content| {
        AssociationEvent::MessageReceived(Message::new(stream_id, 0, [content]))
    };

    assert_eq!(
        test.a.take_events(),
        [
            message(1, 1),
            message(2, 2),
            message(3, 3),
            message(3, 6),
            AssociationEvent::InboundStreamsReset(vec![1, 2]),
            message(1, 4),
            message(2, 5),
        ]
    );
}
