use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::ice::{AuthenticationResult, IceState, StunClass, StunPacket, StunPacketBuilder};
use crate::rtc::transport_tuple::{StoredTuple, TransportTuple};
use std::collections::VecDeque;

const MS_CLASS: &str = "RTC::ICE::IceServer";

const MAX_TUPLES: usize = 8;
const CONSENT_TIMEOUT_MIN_SEC: u8 = 10;
const CONSENT_TIMEOUT_MAX_SEC: u8 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IceServerEvent {
    SendStunPacket {
        packet: Vec<u8>,
        tuple: TransportTuple,
    },
    LocalUsernameFragmentAdded(String),
    LocalUsernameFragmentRemoved(String),
    TupleAdded(TransportTuple),
    TupleRemoved(TransportTuple),
    SelectedTuple(TransportTuple),
    Connected,
    Completed,
    Disconnected,
}

#[derive(Debug, Clone)]
struct Credentials {
    username_fragment: String,
    password: String,
}

/// ICE-Lite agent, so it is always controlled.
#[derive(Debug)]
pub(crate) struct IceServer {
    credentials: Credentials,
    /// Credentials previous to an ICE restart, valid until the peer uses the new ones.
    old_credentials: Option<Credentials>,
    state: IceState,
    /// Highest nomination received.
    remote_nomination: u32,
    /// The newest is the first one.
    tuples: Vec<StoredTuple>,
    /// It is always one of `tuples`.
    selected_tuple: Option<TransportTuple>,
    selected_tuple_changes: u32,
    /// `None` if the consent check is disabled.
    consent_timeout_us: Option<i64>,
    /// When the consent expires. `None` if the consent check is not running.
    consent_expires_at_us: Option<i64>,
    events: VecDeque<IceServerEvent>,
}

impl IceServer {
    /// `consent_timeout_sec` is 0 to disable the consent check.
    pub(crate) fn new(
        username_fragment: String,
        password: String,
        consent_timeout_sec: u8,
    ) -> Self {
        let consent_timeout_us = (consent_timeout_sec != 0).then(|| {
            let fixed = consent_timeout_sec.clamp(CONSENT_TIMEOUT_MIN_SEC, CONSENT_TIMEOUT_MAX_SEC);

            if fixed != consent_timeout_sec {
                ms_warn_tag!(
                    Ice,
                    "IceServer",
                    "consentTimeoutSec must be between {CONSENT_TIMEOUT_MIN_SEC} and {CONSENT_TIMEOUT_MAX_SEC} seconds, fixing it"
                );
            }

            i64::from(fixed) * 1_000_000
        });

        Self {
            events: VecDeque::from([IceServerEvent::LocalUsernameFragmentAdded(
                username_fragment.clone(),
            )]),
            credentials: Credentials {
                username_fragment,
                password,
            },
            old_credentials: None,
            state: IceState::New,
            remote_nomination: 0,
            tuples: Vec::new(),
            selected_tuple: None,
            selected_tuple_changes: 0,
            consent_timeout_us,
            consent_expires_at_us: None,
        }
    }

    pub(crate) fn username_fragment(&self) -> &str {
        &self.credentials.username_fragment
    }

    pub(crate) fn password(&self) -> &str {
        &self.credentials.password
    }

    pub(crate) fn state(&self) -> IceState {
        self.state
    }

    pub(crate) fn tuples(&self) -> &[StoredTuple] {
        &self.tuples
    }

    pub(crate) fn selected_tuple(&self) -> Option<&TransportTuple> {
        self.selected_tuple.as_ref()
    }

    /// Number of times the selected tuple has changed, counting also going from having none to
    /// having one and the other way around.
    pub(crate) fn selected_tuple_changes(&self) -> u32 {
        self.selected_tuple_changes
    }

    /// Whether the peer has authenticated the given tuple, so that data can be received from it.
    pub(crate) fn is_valid_tuple(&self, tuple: &TransportTuple) -> bool {
        // The selected one is by far the most used.
        self.selected_tuple.as_ref() == Some(tuple)
            || self.tuples.iter().any(|stored| stored.tuple == *tuple)
    }

    pub(crate) fn poll_event(&mut self) -> Option<IceServerEvent> {
        self.events.pop_front()
    }

    pub(crate) fn next_timeout(&self) -> Option<i64> {
        self.consent_expires_at_us
    }

    pub(crate) fn handle_timeout(&mut self, now_us: i64) {
        if self
            .consent_expires_at_us
            .is_none_or(|expires_at_us| now_us < expires_at_us)
        {
            return;
        }

        ms_warn_tag!(
            Ice,
            "OnTimer",
            "ICE consent expired due to timeout, moving to 'disconnected' state"
        );

        self.remove_all_tuples();
        self.set_disconnected();
    }

    /// Notifies about the removal of all credentials and tuples. Nothing else can be done with it.
    pub(crate) fn close(&mut self) {
        let credentials = self.credentials.username_fragment.clone();

        self.push(IceServerEvent::LocalUsernameFragmentRemoved(credentials));
        self.remove_old_credentials();
        self.remove_all_tuples();
        self.selected_tuple = None;
        self.consent_expires_at_us = None;
    }

    pub(crate) fn process_stun_packet(
        &mut self,
        packet: &StunPacket<'_>,
        tuple: &TransportTuple,
        now_us: i64,
    ) {
        // Indications are ignored, and so are responses since we do not send requests.
        if packet.class() != StunClass::Request {
            return;
        }

        if let Err((code, reason_phrase)) = self.check_request(packet) {
            ms_warn_tag!(
                Ice,
                "ProcessStunRequest",
                "invalid STUN request, {reason_phrase} => {code}"
            );

            self.push(IceServerEvent::SendStunPacket {
                packet: StunPacketBuilder::error_response(packet, code, reason_phrase)
                    .protect(None),
                tuple: tuple.clone(),
            });

            return;
        }

        let password = &self
            .old_credentials
            .as_ref()
            .unwrap_or(&self.credentials)
            .password;
        let response = StunPacketBuilder::success_response(packet)
            .xor_mapped_address(tuple.remote_address())
            .protect(Some(password));

        self.push(IceServerEvent::SendStunPacket {
            packet: response,
            tuple: tuple.clone(),
        });
        self.handle_tuple(tuple, packet.has_use_candidate(), packet.nomination());

        if self.is_connected() {
            self.start_consent_check(now_us);
        }
    }

    pub(crate) fn restart_ice(&mut self, username_fragment: String, password: String, now_us: i64) {
        self.remove_old_credentials();
        self.push(IceServerEvent::LocalUsernameFragmentAdded(
            username_fragment.clone(),
        ));

        // NOTE: The old username fragment is removed once we receive a request with the new one.
        self.old_credentials = Some(std::mem::replace(
            &mut self.credentials,
            Credentials {
                username_fragment,
                password,
            },
        ));
        self.remote_nomination = 0;

        // Give some time to the peer to establish ICE again.
        if self.consent_expires_at_us.is_some() {
            self.start_consent_check(now_us);
        }
    }

    pub(crate) fn remove_tuple(&mut self, tuple: &TransportTuple, now_us: i64) {
        let Some(index) = self.tuples.iter().position(|stored| stored.tuple == *tuple) else {
            return;
        };

        let removed = self.tuples.remove(index).tuple;
        let was_selected = self.selected_tuple.as_ref() == Some(&removed);

        self.push(IceServerEvent::TupleRemoved(removed));

        if !was_selected {
            return;
        }

        match self.tuples.first().map(|stored| stored.tuple.clone()) {
            Some(newest) if self.is_connected() => {
                self.set_selected_tuple(&newest);
                // Let the peer send new consent requests on the new selected tuple.
                self.start_consent_check(now_us);
            }
            _ => self.set_disconnected(),
        }
    }

    /// Selects the given tuple if it is a valid one and ICE is connected.
    pub(crate) fn may_force_selected_tuple(&mut self, tuple: &TransportTuple) {
        const FUNC: &str = "MayForceSelectedTuple";

        if !self.is_connected() {
            ms_warn_tag!(
                Ice,
                FUNC,
                "cannot force selected tuple if not in state 'connected' or 'completed'"
            );
        } else if !self.is_valid_tuple(tuple) {
            ms_warn_tag!(
                Ice,
                FUNC,
                "cannot force selected tuple if the given tuple was not already a valid one"
            );
        } else {
            self.set_selected_tuple(tuple);
        }
    }

    /// Returns the code and reason phrase of the error response if the request is not valid.
    fn check_request(&mut self, request: &StunPacket<'_>) -> Result<(), (u16, &'static str)> {
        if !request.is_binding() {
            return Err((400, "unknown method"));
        }

        if !request.has_fingerprint() {
            return Err((400, "missing FINGERPRINT attribute in STUN Binding request"));
        }

        if request.priority().is_none() {
            return Err((400, "missing PRIORITY attribute in STUN Binding request"));
        }

        let check = |credentials: &Credentials| {
            request.check_authentication(&credentials.username_fragment, &credentials.password)
        };

        match check(&self.credentials) {
            AuthenticationResult::Ok => {
                if self.old_credentials.is_some() {
                    ms_debug_tag!(Ice, "ProcessStunRequest", "new ICE credentials applied");

                    self.remove_old_credentials();
                }
            }
            AuthenticationResult::Unauthorized => {
                if self.old_credentials.as_ref().map(check) != Some(AuthenticationResult::Ok) {
                    return Err((401, "wrong authentication in STUN Binding request"));
                }

                ms_debug_tag!(Ice, "ProcessStunRequest", "using old ICE credentials");
            }
            AuthenticationResult::BadMessage => {
                return Err((400, "cannot check authentication in STUN Binding request"));
            }
        }

        // The peer must be controlling.
        if request.ice_controlled().is_some() {
            return Err((
                487,
                "invalid ICE-CONTROLLED attribute in STUN Binding request",
            ));
        }

        Ok(())
    }

    fn handle_tuple(
        &mut self,
        tuple: &TransportTuple,
        has_use_candidate: bool,
        nomination: Option<u32>,
    ) {
        const FUNC: &str = "HandleTuple";

        self.add_tuple(tuple);

        // A nomination not higher than the current one is ignored even if there is USE-CANDIDATE.
        let is_nominated = match nomination {
            Some(nomination) => nomination > self.remote_nomination,
            None => has_use_candidate,
        };

        if is_nominated {
            let was_completed = self.state == IceState::Completed;

            if !was_completed {
                ms_debug_tag!(
                    Ice,
                    FUNC,
                    "transition from state '{:?}' to 'completed' [hasUseCandidate:{has_use_candidate}, nomination:{nomination:?}]",
                    self.state
                );

                self.state = IceState::Completed;
            }

            self.set_selected_tuple(tuple);

            if let Some(nomination) = nomination {
                self.remote_nomination = nomination;
            }

            if !was_completed {
                self.push(IceServerEvent::Completed);
            }
        } else if !has_use_candidate && nomination.is_none() && !self.is_connected() {
            ms_debug_tag!(
                Ice,
                FUNC,
                "transition from state '{:?}' to 'connected'",
                self.state
            );

            self.state = IceState::Connected;
            self.set_selected_tuple(tuple);
            self.push(IceServerEvent::Connected);
        }
    }

    fn add_tuple(&mut self, tuple: &TransportTuple) {
        if self.is_valid_tuple(tuple) {
            return;
        }

        self.tuples
            .insert(0, StoredTuple::new(tuple.clone(), "tuple-ice"));
        self.push(IceServerEvent::TupleAdded(tuple.clone()));

        if self.tuples.len() <= MAX_TUPLES {
            return;
        }

        ms_warn_tag!(
            Ice,
            "AddTuple",
            "too many tuples, removing the oldest non-selected one"
        );

        let oldest_index = self.tuples.iter().rposition(|stored| {
            stored.tuple != *tuple && self.selected_tuple.as_ref() != Some(&stored.tuple)
        });

        if let Some(index) = oldest_index {
            let removed = self.tuples.remove(index).tuple;

            self.push(IceServerEvent::TupleRemoved(removed));
        }
    }

    /// The given tuple must be a stored one.
    fn set_selected_tuple(&mut self, tuple: &TransportTuple) {
        if self.selected_tuple.as_ref() == Some(tuple) {
            return;
        }

        self.selected_tuple = Some(tuple.clone());
        self.selected_tuple_changes += 1;
        self.push(IceServerEvent::SelectedTuple(tuple.clone()));
    }

    fn set_disconnected(&mut self) {
        self.selected_tuple = None;
        self.selected_tuple_changes += 1;
        self.state = IceState::Disconnected;
        self.remote_nomination = 0;
        self.consent_expires_at_us = None;
        self.push(IceServerEvent::Disconnected);
    }

    fn remove_all_tuples(&mut self) {
        self.events.extend(
            self.tuples
                .drain(..)
                .map(|stored| IceServerEvent::TupleRemoved(stored.tuple)),
        );
    }

    fn remove_old_credentials(&mut self) {
        if let Some(credentials) = self.old_credentials.take() {
            self.push(IceServerEvent::LocalUsernameFragmentRemoved(
                credentials.username_fragment,
            ));
        }
    }

    fn is_connected(&self) -> bool {
        matches!(self.state, IceState::Connected | IceState::Completed)
    }

    /// Starts or restarts it, if enabled.
    fn start_consent_check(&mut self, now_us: i64) {
        self.consent_expires_at_us = self
            .consent_timeout_us
            .map(|timeout_us| now_us + timeout_us);
    }

    fn push(&mut self, event: IceServerEvent) {
        self.events.push_back(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::port_manager::Protocol;
    use crate::rtc::transport_tuple::SocketId;

    const UFRAG: &str = "serverufrag";
    const PASSWORD: &str = "serverpassword";
    const SEC: i64 = 1_000_000;

    fn tuple(port: u16) -> TransportTuple {
        TransportTuple::new(
            Protocol::Udp,
            SocketId(1),
            "10.0.0.1:1000".parse().unwrap(),
            None,
            ([1, 2, 3, 4], port).into(),
        )
    }

    struct Tester {
        server: IceServer,
        now_us: i64,
    }

    impl Tester {
        fn new() -> Self {
            Self::with_consent_timeout(30)
        }

        fn with_consent_timeout(consent_timeout_sec: u8) -> Self {
            let mut server = IceServer::new(UFRAG.into(), PASSWORD.into(), consent_timeout_sec);

            assert_eq!(
                server.poll_event(),
                Some(IceServerEvent::LocalUsernameFragmentAdded(UFRAG.into()))
            );
            assert_eq!(server.poll_event(), None);

            Self { server, now_us: 0 }
        }

        /// Returns the STUN response and the events that follow it.
        fn process(&mut self, request: &[u8], port: u16) -> (Vec<u8>, Vec<IceServerEvent>) {
            let request = StunPacket::parse(request).unwrap();

            self.server
                .process_stun_packet(&request, &tuple(port), self.now_us);

            let mut events = self.events();
            let index = events
                .iter()
                .position(|event| matches!(event, IceServerEvent::SendStunPacket { .. }))
                .unwrap();
            let IceServerEvent::SendStunPacket { packet, tuple: to } = events.remove(index) else {
                unreachable!();
            };

            assert_eq!(to, tuple(port));

            (packet, events)
        }

        fn request(
            &mut self,
            port: u16,
            use_candidate: bool,
            nomination: Option<u32>,
        ) -> Vec<IceServerEvent> {
            let (response, events) = self.process(
                &request(UFRAG, use_candidate, nomination).protect(Some(PASSWORD)),
                port,
            );
            let response = StunPacket::parse(&response).unwrap();

            assert_eq!(response.class(), StunClass::SuccessResponse);
            assert_eq!(
                response.xor_mapped_address(),
                Some(tuple(port).remote_address())
            );
            assert_eq!(
                response.check_authentication("", PASSWORD),
                AuthenticationResult::Ok
            );

            events
        }

        fn events(&mut self) -> Vec<IceServerEvent> {
            std::iter::from_fn(|| self.server.poll_event()).collect()
        }

        fn selected_port(&self) -> Option<u16> {
            self.server
                .selected_tuple()
                .map(|tuple| tuple.remote_address().port())
        }
    }

    fn request(
        username_fragment: &str,
        use_candidate: bool,
        nomination: Option<u32>,
    ) -> StunPacketBuilder {
        let mut request = StunPacketBuilder::request(1)
            .username(&format!("{username_fragment}:clientufrag"))
            .priority(1000)
            .ice_controlling(1234);

        if use_candidate {
            request = request.use_candidate();
        }

        if let Some(nomination) = nomination {
            request = request.nomination(nomination);
        }

        request
    }

    #[test]
    fn transitions_from_new() {
        for (use_candidate, nomination, state, event) in [
            (false, None, IceState::Connected, IceServerEvent::Connected),
            (true, None, IceState::Completed, IceServerEvent::Completed),
            (
                false,
                Some(1),
                IceState::Completed,
                IceServerEvent::Completed,
            ),
        ] {
            let mut tester = Tester::new();

            assert_eq!(
                tester.request(1, use_candidate, nomination),
                [
                    IceServerEvent::TupleAdded(tuple(1)),
                    IceServerEvent::SelectedTuple(tuple(1)),
                    event
                ]
            );
            assert_eq!(tester.server.state(), state);
            assert!(tester.server.is_valid_tuple(&tuple(1)));
            assert!(!tester.server.is_valid_tuple(&tuple(2)));
            assert_eq!(tester.server.next_timeout(), Some(30 * SEC));
            assert!(tester.server.tuples()[0]
                .stats_id()
                .starts_with("tuple-ice-"));
        }

        // It is stored but not nominated.
        let mut tester = Tester::new();

        assert_eq!(
            tester.request(1, true, Some(0)),
            [IceServerEvent::TupleAdded(tuple(1))]
        );
        assert_eq!(tester.server.state(), IceState::New);
        assert_eq!(tester.server.next_timeout(), None);
    }

    #[test]
    fn close_notifies() {
        let mut tester = Tester::new();

        tester.request(1, false, None);
        tester.server.restart_ice("new".into(), "pass".into(), 0);
        tester.events();
        tester.server.close();

        assert_eq!(
            tester.events(),
            [
                IceServerEvent::LocalUsernameFragmentRemoved("new".into()),
                IceServerEvent::LocalUsernameFragmentRemoved(UFRAG.into()),
                IceServerEvent::TupleRemoved(tuple(1)),
            ]
        );
        assert_eq!(tester.server.next_timeout(), None);
    }

    #[test]
    fn invalid_requests_are_replied_with_an_error() {
        let base = || StunPacketBuilder::request(1).username(&format!("{UFRAG}:foo"));
        let mut tester = Tester::new();

        for (request, code) in [
            (request(UFRAG, false, None).protect(Some("wrong")), 401),
            (request("wrong", false, None).protect(Some(PASSWORD)), 401),
            // No PRIORITY.
            (base().ice_controlling(1).protect(Some(PASSWORD)), 400),
            // No FINGERPRINT.
            (base().priority(1).ice_controlling(1).build(), 400),
            // No MESSAGE-INTEGRITY.
            (base().priority(1).ice_controlling(1).protect(None), 400),
            (
                base().priority(1).ice_controlled(0).protect(Some(PASSWORD)),
                487,
            ),
            // TURN Allocate.
            (StunPacketBuilder::request(3).protect(Some(PASSWORD)), 400),
        ] {
            let (response, events) = tester.process(&request, 1);
            let response = StunPacket::parse(&response).unwrap();

            assert_eq!(response.class(), StunClass::ErrorResponse);
            assert_eq!(response.error_code().unwrap().0, code);
            assert_eq!(events, []);
            assert_eq!(tester.server.state(), IceState::New);
            assert!(!tester.server.is_valid_tuple(&tuple(1)));
        }

        // Anything but requests is ignored.
        let response = StunPacketBuilder::success_response(
            &StunPacket::parse(&StunPacketBuilder::request(1).protect(None)).unwrap(),
        )
        .protect(Some(PASSWORD));

        tester
            .server
            .process_stun_packet(&StunPacket::parse(&response).unwrap(), &tuple(1), 0);
        assert_eq!(tester.events(), []);
    }

    #[test]
    fn renomination_only_accepts_a_higher_nomination() {
        let mut tester = Tester::new();

        for (port, nomination, selected_port, changes) in [
            (1, Some(1), 1, 1),
            (2, Some(2), 2, 2),
            // Equal and lower ones.
            (1, Some(2), 2, 2),
            (1, Some(1), 2, 2),
            // Regular nomination.
            (1, None, 1, 3),
            // It is already the selected one.
            (1, None, 1, 3),
        ] {
            tester.request(port, true, nomination);

            assert_eq!(tester.server.state(), IceState::Completed);
            assert_eq!(tester.selected_port(), Some(selected_port));
            assert_eq!(tester.server.selected_tuple_changes(), changes);
        }
    }

    #[test]
    fn nomination_from_connected() {
        let mut tester = Tester::new();

        tester.request(1, false, None);

        assert_eq!(
            tester.request(2, true, Some(0)),
            [IceServerEvent::TupleAdded(tuple(2))]
        );
        assert_eq!(tester.server.state(), IceState::Connected);
        assert_eq!(
            tester.request(2, true, Some(1)),
            [
                IceServerEvent::SelectedTuple(tuple(2)),
                IceServerEvent::Completed
            ]
        );
        assert_eq!(tester.server.state(), IceState::Completed);
    }

    #[test]
    fn remove_tuple() {
        let mut tester = Tester::new();

        for port in 1..=3 {
            tester.request(port, false, None);
        }

        tester.now_us = 5 * SEC;

        // Not the selected one.
        tester.server.remove_tuple(&tuple(3), tester.now_us);
        assert_eq!(tester.events(), [IceServerEvent::TupleRemoved(tuple(3))]);
        assert_eq!(tester.server.next_timeout(), Some(30 * SEC));

        // Another one is selected.
        tester.server.remove_tuple(&tuple(1), tester.now_us);
        assert_eq!(
            tester.events(),
            [
                IceServerEvent::TupleRemoved(tuple(1)),
                IceServerEvent::SelectedTuple(tuple(2))
            ]
        );
        assert_eq!(tester.server.state(), IceState::Connected);
        assert_eq!(tester.server.selected_tuple_changes(), 2);
        assert_eq!(tester.server.next_timeout(), Some(35 * SEC));

        // Unknown.
        tester.server.remove_tuple(&tuple(1), tester.now_us);
        assert_eq!(tester.events(), []);

        tester.server.remove_tuple(&tuple(2), tester.now_us);
        assert_eq!(
            tester.events(),
            [
                IceServerEvent::TupleRemoved(tuple(2)),
                IceServerEvent::Disconnected
            ]
        );
        assert_eq!(tester.server.state(), IceState::Disconnected);
        assert_eq!(tester.server.selected_tuple(), None);
        assert_eq!(tester.server.selected_tuple_changes(), 3);
        assert_eq!(tester.server.next_timeout(), None);
    }

    #[test]
    fn too_many_tuples_removes_the_oldest_non_selected_one() {
        let mut tester = Tester::new();

        for port in 1..=8 {
            tester.request(port, false, None);
        }

        // The first one is the selected one.
        assert_eq!(
            tester.request(9, false, None),
            [
                IceServerEvent::TupleAdded(tuple(9)),
                IceServerEvent::TupleRemoved(tuple(2))
            ]
        );
        assert_eq!(tester.server.tuples().len(), 8);

        for port in 1..=9 {
            assert_eq!(tester.server.is_valid_tuple(&tuple(port)), port != 2);
        }
    }

    #[test]
    fn consent_expires() {
        let mut tester = Tester::new();

        tester.request(1, true, Some(4));

        // Each request restarts the consent timeout.
        tester.now_us = 20 * SEC;
        tester.server.handle_timeout(tester.now_us);
        tester.request(1, false, None);
        tester.server.handle_timeout(50 * SEC - 1);
        assert_eq!(tester.server.state(), IceState::Completed);

        tester.server.handle_timeout(50 * SEC);
        assert_eq!(
            tester.events(),
            [
                IceServerEvent::TupleRemoved(tuple(1)),
                IceServerEvent::Disconnected
            ]
        );
        assert_eq!(tester.server.state(), IceState::Disconnected);
        assert_eq!(tester.server.selected_tuple(), None);
        assert_eq!(tester.server.selected_tuple_changes(), 2);
        assert_eq!(tester.server.next_timeout(), None);

        // It can connect again, and the nomination was reset.
        tester.request(1, false, None);
        assert_eq!(tester.server.state(), IceState::Connected);
        tester.request(1, true, Some(1));
        assert_eq!(tester.server.state(), IceState::Completed);
    }

    #[test]
    fn consent_timeout_is_clamped() {
        for (consent_timeout_sec, expected) in
            [(0, None), (5, Some(10)), (30, Some(30)), (70, Some(60))]
        {
            let mut tester = Tester::with_consent_timeout(consent_timeout_sec);

            tester.request(1, false, None);
            assert_eq!(
                tester.server.next_timeout(),
                expected.map(|timeout_sec| timeout_sec * SEC)
            );
        }
    }

    #[test]
    fn restart_keeps_the_old_credentials_until_the_new_ones_are_used() {
        let mut tester = Tester::new();

        tester.request(1, false, None);
        tester.now_us = SEC;
        tester
            .server
            .restart_ice("newufrag".into(), "newpassword".into(), tester.now_us);

        assert_eq!(
            tester.events(),
            [IceServerEvent::LocalUsernameFragmentAdded(
                "newufrag".into()
            )]
        );
        assert_eq!(tester.server.next_timeout(), Some(31 * SEC));
        assert_eq!(tester.server.username_fragment(), "newufrag");
        assert_eq!(tester.server.password(), "newpassword");

        // The old credentials still work.
        assert_eq!(tester.request(1, false, None), []);

        // The new ones remove them.
        let new_request = request("newufrag", false, None).protect(Some("newpassword"));
        let (response, events) = tester.process(&new_request, 1);

        assert_eq!(
            StunPacket::parse(&response)
                .unwrap()
                .check_authentication("", "newpassword"),
            AuthenticationResult::Ok
        );
        assert_eq!(
            events,
            [IceServerEvent::LocalUsernameFragmentRemoved(UFRAG.into())]
        );

        let old_request = request(UFRAG, false, None).protect(Some(PASSWORD));
        let (response, _) = tester.process(&old_request, 1);

        assert_eq!(
            StunPacket::parse(&response)
                .unwrap()
                .error_code()
                .unwrap()
                .0,
            401
        );
        assert_eq!(tester.server.state(), IceState::Connected);
    }

    #[test]
    fn may_force_selected_tuple() {
        let mut tester = Tester::new();

        tester.request(1, false, None);
        tester.request(2, false, None);
        tester.server.may_force_selected_tuple(&tuple(3));
        assert_eq!(tester.events(), []);
        tester.server.may_force_selected_tuple(&tuple(2));
        assert_eq!(tester.events(), [IceServerEvent::SelectedTuple(tuple(2))]);
        assert_eq!(tester.selected_port(), Some(2));
    }
}
