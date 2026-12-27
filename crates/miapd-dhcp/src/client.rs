//! The IA_PD client state machine: a pure "core" that
//! decides transitions given messages/timer expiries (unit-testable
//! without I/O), driven by a thin async loop that owns the real
//! transport and timers.

use crate::message::{Dhcp6MessageExt, IaPdLease, MessageFactory, ServerResponse};
use crate::retransmit::{RetransmitParams, RetransmitTimer};
use crate::transport::Dhcp6Transport;
use dhcproto::v6::{self, MessageType};
use dhcproto::{Decodable, Decoder, Encodable, Encoder};
use miapd_core::lease::LeaseTimer;
use miapd_core::types::{DelegatedPrefix, Duid, LifetimeSeconds, PreferredLifetime, ValidLifetime};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// Everything the daemon core needs to persist/act on a lease: enough to
/// rebuild a [`BoundLease`] and to plan/apply downstream state, without
/// exposing the DHCP client's internal `Instant` bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseSnapshot {
    pub prefix: DelegatedPrefix,
    pub server_duid: Duid,
    pub t1: LeaseTimer,
    pub t2: LeaseTimer,
    pub preferred: PreferredLifetime,
    pub valid: ValidLifetime,
}

/// Emitted to the daemon core on every state change worth reacting to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseEvent {
    Acquired(LeaseSnapshot),
    Renewed(LeaseSnapshot),
    Changed {
        old: DelegatedPrefix,
        new: LeaseSnapshot,
    },
    Lost,
}

/// A currently-bound (or being-renewed/rebound) lease, plus when it was
/// acquired — the reference point T1/T2/valid-lifetime deadlines are
/// computed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundLease {
    pub server_duid: Duid,
    pub prefix: DelegatedPrefix,
    pub t1: LeaseTimer,
    pub t2: LeaseTimer,
    pub preferred_lifetime: PreferredLifetime,
    pub valid_lifetime: ValidLifetime,
    pub acquired_at: Instant,
}

impl BoundLease {
    /// RFC 8415 §18.2.4: if the server didn't specify T1, the client
    /// chooses a sensible value — half the preferred lifetime is the
    /// commonly recommended default.
    pub fn t1_duration(&self) -> Duration {
        match self.t1 {
            LeaseTimer::Seconds(s) => Duration::from_secs(s as u64),
            LeaseTimer::ClientChoice => self.preferred_duration().mul_f64(0.5),
        }
    }

    /// As `t1_duration`, but 0.8 * preferred lifetime per the same
    /// guidance.
    pub fn t2_duration(&self) -> Duration {
        match self.t2 {
            LeaseTimer::Seconds(s) => Duration::from_secs(s as u64),
            LeaseTimer::ClientChoice => self.preferred_duration().mul_f64(0.8),
        }
    }

    fn preferred_duration(&self) -> Duration {
        self.preferred_lifetime
            .0
            .as_duration()
            .unwrap_or(Duration::from_secs(3600))
    }

    fn valid_duration(&self) -> Duration {
        self.valid_lifetime
            .0
            .as_duration()
            .unwrap_or(Duration::from_secs(u32::MAX as u64))
    }

    pub fn t1_deadline(&self) -> Instant {
        self.acquired_at + self.t1_duration()
    }

    pub fn t2_deadline(&self) -> Instant {
        self.acquired_at + self.t2_duration()
    }

    pub fn valid_deadline(&self) -> Instant {
        self.acquired_at + self.valid_duration()
    }

    pub fn snapshot(&self) -> LeaseSnapshot {
        LeaseSnapshot {
            prefix: self.prefix,
            server_duid: self.server_duid.clone(),
            t1: self.t1,
            t2: self.t2,
            preferred: self.preferred_lifetime,
            valid: self.valid_lifetime,
        }
    }
}

/// RFC 8415 §18: `Soliciting -> Requesting -> Bound -> Renewing (T1) ->
/// Rebinding (T2) -> (Bound | Soliciting)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientState {
    Soliciting,
    Requesting {
        server_duid: Duid,
        advertised: v6::IAPrefix,
    },
    Bound(BoundLease),
    Renewing(BoundLease),
    Rebinding(BoundLease),
}

/// Just the name of a [`ClientState`], stripped of its payload — what the
/// daemon publishes via `status_set` through the watch channel
/// [`Dhcp6Client::run`] updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientStateName {
    Soliciting,
    Requesting,
    Bound,
    Renewing,
    Rebinding,
}

impl fmt::Display for ClientStateName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Soliciting => "Soliciting",
            Self::Requesting => "Requesting",
            Self::Bound => "Bound",
            Self::Renewing => "Renewing",
            Self::Rebinding => "Rebinding",
        })
    }
}

impl ClientState {
    pub fn name(&self) -> ClientStateName {
        match self {
            Self::Soliciting => ClientStateName::Soliciting,
            Self::Requesting { .. } => ClientStateName::Requesting,
            Self::Bound(_) => ClientStateName::Bound,
            Self::Renewing(_) => ClientStateName::Renewing,
            Self::Rebinding(_) => ClientStateName::Rebinding,
        }
    }
}

/// The result of feeding one received message through [`Dhcp6Client::on_message`].
// `Ignored` is intentionally much smaller than `Transition`: this is
// returned once per received DHCPv6 message (a handful of times per
// lease lifetime), not in a hot loop, so boxing the payload to shrink the
// enum isn't worth the call-site indirection.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum StepOutcome {
    /// The message didn't apply to the current state (wrong type, no
    /// usable prefix) — ignore and keep waiting/retransmitting. The xid
    /// is checked by the caller before this is consulted.
    Ignored,
    /// The state machine moved to `next`, optionally emitting a
    /// `LeaseEvent` for the daemon core.
    Transition {
        next: ClientState,
        event: Option<LeaseEvent>,
    },
}

/// The IA_PD client for one upstream solicitation. Owns no I/O itself —
/// [`Self::on_message`] and [`Self::message_to_send`] are pure; [`Self::run`]
/// is the thin async shell that drives them against a real transport.
pub struct Dhcp6Client {
    pub factory: MessageFactory,
    pub state: ClientState,
}

impl Dhcp6Client {
    pub fn new(factory: MessageFactory) -> Self {
        Self {
            factory,
            state: ClientState::Soliciting,
        }
    }

    /// Resume from a persisted lease — survive a daemon restart without
    /// a full re-solicit.
    pub fn resume(factory: MessageFactory, lease: BoundLease) -> Self {
        Self {
            factory,
            state: ClientState::Bound(lease),
        }
    }

    /// The message to (re)send for the current state, or `None` while
    /// idle (Bound, waiting for T1).
    pub fn message_to_send(&self, xid: [u8; 3], elapsed: Duration) -> Option<v6::Message> {
        match &self.state {
            ClientState::Soliciting => Some(self.factory.solicit(xid, elapsed)),
            ClientState::Requesting {
                server_duid,
                advertised,
            } => Some(self.factory.request(xid, elapsed, server_duid, advertised)),
            ClientState::Bound(_) => None,
            ClientState::Renewing(lease) => {
                Some(
                    self.factory
                        .renew(xid, elapsed, &lease.server_duid, &lease.prefix),
                )
            }
            ClientState::Rebinding(lease) => Some(self.factory.rebind(xid, elapsed, &lease.prefix)),
        }
    }

    /// Feed one received message through the state machine.
    pub fn on_message(&self, msg: &v6::Message) -> StepOutcome {
        match (&self.state, msg.msg_type()) {
            (ClientState::Soliciting, MessageType::Advertise) => self.on_advertise(msg),
            (ClientState::Requesting { .. }, MessageType::Reply) => self.on_request_reply(msg),
            (ClientState::Renewing(lease), MessageType::Reply)
            | (ClientState::Rebinding(lease), MessageType::Reply) => {
                self.on_renew_reply(lease, msg)
            }
            _ => StepOutcome::Ignored,
        }
    }

    fn on_advertise(&self, msg: &v6::Message) -> StepOutcome {
        let Some(server_duid) = msg.server_duid() else {
            return StepOutcome::Ignored;
        };
        let Some(advertised) = msg.advertised_iaprefix() else {
            return StepOutcome::Ignored;
        };
        if msg.iapd_lease().is_err() {
            return StepOutcome::Ignored;
        }
        StepOutcome::Transition {
            next: ClientState::Requesting {
                server_duid,
                advertised,
            },
            event: None,
        }
    }

    fn on_request_reply(&self, msg: &v6::Message) -> StepOutcome {
        let ClientState::Requesting { server_duid, .. } = &self.state else {
            return StepOutcome::Ignored;
        };
        match msg.iapd_lease() {
            Ok(lease) => {
                let bound = BoundLease {
                    server_duid: msg.server_duid().unwrap_or_else(|| server_duid.clone()),
                    prefix: lease.prefix,
                    t1: LeaseTimer::from_raw(lease.t1),
                    t2: LeaseTimer::from_raw(lease.t2),
                    preferred_lifetime: lease.preferred_lifetime,
                    valid_lifetime: lease.valid_lifetime,
                    acquired_at: Instant::now(),
                };
                let event = LeaseEvent::Acquired(bound.snapshot());
                StepOutcome::Transition {
                    next: ClientState::Bound(bound),
                    event: Some(event),
                }
            }
            // NoPrefixAvail or similar: fall back to soliciting (RFC 8415 §18.2.10.1).
            Err(_) => StepOutcome::Transition {
                next: ClientState::Soliciting,
                event: None,
            },
        }
    }

    fn on_renew_reply(&self, current: &BoundLease, msg: &v6::Message) -> StepOutcome {
        match msg.iapd_lease() {
            Ok(IaPdLease {
                prefix,
                t1,
                t2,
                preferred_lifetime,
                valid_lifetime,
            }) => {
                // Lifetime = 0 means the prefix was withdrawn: treat as
                // release of that prefix; trigger downstream withdrawal
                // + migration.
                if valid_lifetime.0 == LifetimeSeconds::Finite(0) {
                    return StepOutcome::Transition {
                        next: ClientState::Soliciting,
                        event: Some(LeaseEvent::Lost),
                    };
                }

                let bound = BoundLease {
                    server_duid: msg
                        .server_duid()
                        .unwrap_or_else(|| current.server_duid.clone()),
                    prefix,
                    t1: LeaseTimer::from_raw(t1),
                    t2: LeaseTimer::from_raw(t2),
                    preferred_lifetime,
                    valid_lifetime,
                    acquired_at: Instant::now(),
                };

                let event = if bound.prefix != current.prefix {
                    LeaseEvent::Changed {
                        old: current.prefix,
                        new: bound.snapshot(),
                    }
                } else {
                    LeaseEvent::Renewed(bound.snapshot())
                };

                StepOutcome::Transition {
                    next: ClientState::Bound(bound),
                    event: Some(event),
                }
            }
            Err(_) => StepOutcome::Transition {
                next: ClientState::Soliciting,
                event: Some(LeaseEvent::Lost),
            },
        }
    }

    /// T1 has elapsed while Bound: start renewing with the granting
    /// server.
    pub fn begin_renew(&mut self) {
        if let ClientState::Bound(lease) = &self.state {
            self.state = ClientState::Renewing(lease.clone());
        }
    }

    /// T2 has elapsed while Renewing with no Reply: fall back to
    /// rebinding with any server.
    pub fn begin_rebind(&mut self) {
        if let ClientState::Renewing(lease) = &self.state {
            self.state = ClientState::Rebinding(lease.clone());
        }
    }

    /// The valid lifetime has elapsed while Rebinding with no Reply: the
    /// lease is gone.
    pub fn expire(&mut self) -> LeaseEvent {
        self.state = ClientState::Soliciting;
        LeaseEvent::Lost
    }
}

enum PhaseOutcome {
    Transitioned,
    GaveUp,
}

impl Dhcp6Client {
    /// Send-and-retransmit loop for one phase (Soliciting, Requesting,
    /// Renewing, or Rebinding), until the state's enum variant changes
    /// (a reply was processed) or the retransmission schedule is
    /// exhausted.
    ///
    /// Only the retransmission timer triggers a send. A datagram that
    /// doesn't move the state machine — another transaction's xid, an
    /// Advertise carrying NoPrefixAvail, anything undecodable — is
    /// dropped and the wait resumes for the rest of the interval;
    /// resending on every such datagram turns a server that answers
    /// with a refusal into a packet storm.
    async fn run_phase(
        &mut self,
        transport: &dyn Dhcp6Transport,
        events: &mpsc::Sender<LeaseEvent>,
        response_tx: &watch::Sender<Option<ServerResponse>>,
        mut timer: RetransmitTimer,
    ) -> PhaseOutcome {
        let phase_start = Instant::now();
        let starting = std::mem::discriminant(&self.state);
        // One transaction per phase: retransmissions keep the xid, so a
        // late reply to an earlier send still matches.
        let xid: [u8; 3] = rand::random();
        loop {
            if let Some(msg) = self.message_to_send(xid, phase_start.elapsed()) {
                let mut buf = Vec::new();
                if msg.encode(&mut Encoder::new(&mut buf)).is_ok() {
                    if let Err(e) = transport.send(&buf).await {
                        tracing::warn!(error = %e, "dhcpv6 send failed");
                    }
                }
            }

            let deadline = Instant::now() + timer.current();
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match transport.recv(remaining).await {
                    Ok(Some(bytes)) => {
                        let Ok(reply) = v6::Message::decode(&mut Decoder::new(&bytes)) else {
                            continue;
                        };
                        if reply.xid() != xid {
                            continue;
                        }
                        if let Some(response) = ServerResponse::describe(&reply) {
                            let _ = response_tx.send(Some(response));
                        }
                        if let StepOutcome::Transition { next, event } = self.on_message(&reply) {
                            self.state = next;
                            if let Some(event) = event {
                                let _ = events.send(event).await;
                            }
                            if std::mem::discriminant(&self.state) != starting {
                                return PhaseOutcome::Transitioned;
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        // A failing socket can error instantly; sit out
                        // the interval so it can't spin or resend early.
                        tracing::warn!(error = %e, "dhcpv6 recv failed");
                        tokio::time::sleep_until(deadline).await;
                        break;
                    }
                }
            }

            if timer.retransmit().is_none() {
                return PhaseOutcome::GaveUp;
            }
        }
    }

    /// Drive the client forever: solicit, request, sit Bound until T1,
    /// renew, rebind if needed, repeat. Emits [`LeaseEvent`]s to `events`
    /// as the daemon core's view of what happened, and keeps `state_tx`
    /// current with the state machine's position (only distinct values
    /// wake watchers).
    pub async fn run(
        mut self,
        transport: Arc<dyn Dhcp6Transport>,
        events: mpsc::Sender<LeaseEvent>,
        state_tx: watch::Sender<ClientStateName>,
        response_tx: watch::Sender<Option<ServerResponse>>,
    ) -> ! {
        loop {
            let name = self.state.name();
            state_tx.send_if_modified(|current| {
                if *current == name {
                    false
                } else {
                    *current = name;
                    true
                }
            });
            match &self.state {
                ClientState::Soliciting => {
                    // SOL_MAX_RC/MRD are both 0 (unbounded) per RFC 8415 —
                    // this phase only ever returns via Transitioned.
                    self.run_phase(
                        transport.as_ref(),
                        &events,
                        &response_tx,
                        RetransmitTimer::new(RetransmitParams::SOLICIT),
                    )
                    .await;
                }
                ClientState::Requesting { .. } => {
                    if let PhaseOutcome::GaveUp = self
                        .run_phase(
                            transport.as_ref(),
                            &events,
                            &response_tx,
                            RetransmitTimer::new(RetransmitParams::REQUEST),
                        )
                        .await
                    {
                        self.state = ClientState::Soliciting;
                    }
                }
                ClientState::Bound(lease) => {
                    tokio::time::sleep_until(lease.t1_deadline()).await;
                    self.begin_renew();
                }
                ClientState::Renewing(lease) => {
                    let mrd = lease
                        .t2_deadline()
                        .saturating_duration_since(Instant::now());
                    if let PhaseOutcome::GaveUp = self
                        .run_phase(
                            transport.as_ref(),
                            &events,
                            &response_tx,
                            RetransmitTimer::new(RetransmitParams::renew(mrd)),
                        )
                        .await
                    {
                        self.begin_rebind();
                    }
                }
                ClientState::Rebinding(lease) => {
                    let mrd = lease
                        .valid_deadline()
                        .saturating_duration_since(Instant::now());
                    if let PhaseOutcome::GaveUp = self
                        .run_phase(
                            transport.as_ref(),
                            &events,
                            &response_tx,
                            RetransmitTimer::new(RetransmitParams::rebind(mrd)),
                        )
                        .await
                    {
                        let event = self.expire();
                        let _ = events.send(event).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::MockTransport;
    use miapd_core::types::{Iaid, PrefixHintLen};
    use std::time::Duration as StdDuration;

    fn factory() -> MessageFactory {
        MessageFactory {
            client_duid: Duid::new(vec![0, 3, 0, 1, 1, 2, 3, 4, 5, 6]),
            iaid: Iaid::new(1),
            prefix_hint_len: PrefixHintLen::new(56).unwrap(),
        }
    }

    fn advertise(server_duid: &[u8], prefix: &str, prefix_len: u8) -> v6::Message {
        let mut msg = v6::Message::new(MessageType::Advertise);
        msg.opts_mut()
            .insert(v6::DhcpOption::ServerId(server_duid.to_vec()));
        let mut ia_opts = v6::DhcpOptions::new();
        ia_opts.insert(v6::DhcpOption::IAPrefix(v6::IAPrefix {
            preferred_lifetime: 1800,
            valid_lifetime: 3600,
            prefix_len,
            prefix_ip: prefix.parse().unwrap(),
            opts: v6::DhcpOptions::new(),
        }));
        msg.opts_mut().insert(v6::DhcpOption::IAPD(v6::IAPD {
            id: 1,
            t1: 900,
            t2: 1440,
            opts: ia_opts,
        }));
        msg
    }

    /// An Advertise refusing delegation the way a carrier gateway sends
    /// it: server id plus a top-level NoPrefixAvail status, no IA_PD.
    fn refused_advertise(server_duid: &[u8]) -> v6::Message {
        let mut msg = v6::Message::new(MessageType::Advertise);
        msg.opts_mut()
            .insert(v6::DhcpOption::ServerId(server_duid.to_vec()));
        msg.opts_mut()
            .insert(v6::DhcpOption::StatusCode(v6::StatusCode {
                status: v6::Status::NoPrefixAvail,
                msg: String::new(),
            }));
        msg
    }

    fn encoded(msg: &v6::Message) -> Vec<u8> {
        let mut buf = Vec::new();
        msg.encode(&mut Encoder::new(&mut buf)).unwrap();
        buf
    }

    fn reply_with(
        server_duid: &[u8],
        prefix: &str,
        prefix_len: u8,
        t1: u32,
        t2: u32,
        valid: u32,
    ) -> v6::Message {
        let mut msg = v6::Message::new(MessageType::Reply);
        msg.opts_mut()
            .insert(v6::DhcpOption::ServerId(server_duid.to_vec()));
        let mut ia_opts = v6::DhcpOptions::new();
        ia_opts.insert(v6::DhcpOption::IAPrefix(v6::IAPrefix {
            preferred_lifetime: valid / 2,
            valid_lifetime: valid,
            prefix_len,
            prefix_ip: prefix.parse().unwrap(),
            opts: v6::DhcpOptions::new(),
        }));
        msg.opts_mut().insert(v6::DhcpOption::IAPD(v6::IAPD {
            id: 1,
            t1,
            t2,
            opts: ia_opts,
        }));
        msg
    }

    #[test]
    fn soliciting_transitions_to_requesting_on_advertise() {
        let client = Dhcp6Client::new(factory());
        let adv = advertise(&[9, 9, 9], "2001:db8:abcd::", 56);
        match client.on_message(&adv) {
            StepOutcome::Transition { next, event } => {
                assert!(event.is_none());
                assert!(matches!(next, ClientState::Requesting { .. }));
            }
            StepOutcome::Ignored => panic!("expected transition"),
        }
    }

    #[test]
    fn soliciting_ignores_advertise_without_server_id() {
        let client = Dhcp6Client::new(factory());
        let mut adv = advertise(&[9, 9, 9], "2001:db8:abcd::", 56);
        adv.opts_mut().remove(v6::OptionCode::ServerId);
        assert!(matches!(client.on_message(&adv), StepOutcome::Ignored));
    }

    #[test]
    fn requesting_transitions_to_bound_on_reply_with_acquired_event() {
        let mut client = Dhcp6Client::new(factory());
        client.state = ClientState::Requesting {
            server_duid: Duid::new(vec![9, 9, 9]),
            advertised: v6::IAPrefix {
                preferred_lifetime: 0,
                valid_lifetime: 0,
                prefix_len: 56,
                prefix_ip: "2001:db8:abcd::".parse().unwrap(),
                opts: v6::DhcpOptions::new(),
            },
        };
        let reply = reply_with(&[9, 9, 9], "2001:db8:abcd::", 56, 900, 1440, 3600);
        match client.on_message(&reply) {
            StepOutcome::Transition { next, event } => {
                assert!(matches!(next, ClientState::Bound(_)));
                match event {
                    Some(LeaseEvent::Acquired(snapshot)) => {
                        assert_eq!(snapshot.prefix.net(), "2001:db8:abcd::/56".parse().unwrap());
                    }
                    other => panic!("expected Acquired, got {other:?}"),
                }
            }
            StepOutcome::Ignored => panic!("expected transition"),
        }
    }

    #[test]
    fn requesting_falls_back_to_soliciting_on_no_prefix_avail() {
        let mut client = Dhcp6Client::new(factory());
        client.state = ClientState::Requesting {
            server_duid: Duid::new(vec![9, 9, 9]),
            advertised: v6::IAPrefix {
                preferred_lifetime: 0,
                valid_lifetime: 0,
                prefix_len: 56,
                prefix_ip: "2001:db8:abcd::".parse().unwrap(),
                opts: v6::DhcpOptions::new(),
            },
        };
        let mut reply = v6::Message::new(MessageType::Reply);
        reply.opts_mut().insert(v6::DhcpOption::IAPD(v6::IAPD {
            id: 1,
            t1: 0,
            t2: 0,
            opts: {
                let mut opts = v6::DhcpOptions::new();
                opts.insert(v6::DhcpOption::StatusCode(v6::StatusCode {
                    status: v6::Status::NoPrefixAvail,
                    msg: "none left".into(),
                }));
                opts
            },
        }));

        match client.on_message(&reply) {
            StepOutcome::Transition { next, event } => {
                assert!(matches!(next, ClientState::Soliciting));
                assert!(event.is_none());
            }
            StepOutcome::Ignored => panic!("expected transition"),
        }
    }

    fn bound_lease() -> BoundLease {
        BoundLease {
            server_duid: Duid::new(vec![9, 9, 9]),
            prefix: DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap()),
            t1: LeaseTimer::Seconds(900),
            t2: LeaseTimer::Seconds(1440),
            preferred_lifetime: PreferredLifetime(LifetimeSeconds::Finite(1800)),
            valid_lifetime: ValidLifetime(LifetimeSeconds::Finite(3600)),
            acquired_at: Instant::now(),
        }
    }

    #[test]
    fn renewing_same_prefix_emits_renewed() {
        let mut client = Dhcp6Client::new(factory());
        client.state = ClientState::Renewing(bound_lease());
        let reply = reply_with(&[9, 9, 9], "2001:db8:abcd::", 56, 900, 1440, 7200);
        match client.on_message(&reply) {
            StepOutcome::Transition { next, event } => {
                assert!(matches!(next, ClientState::Bound(_)));
                assert!(matches!(event, Some(LeaseEvent::Renewed(_))));
            }
            StepOutcome::Ignored => panic!("expected transition"),
        }
    }

    #[test]
    fn renewing_different_prefix_emits_changed() {
        let mut client = Dhcp6Client::new(factory());
        client.state = ClientState::Renewing(bound_lease());
        let reply = reply_with(&[9, 9, 9], "2001:db8:beef::", 56, 900, 1440, 3600);
        match client.on_message(&reply) {
            StepOutcome::Transition { next, event } => {
                assert!(matches!(next, ClientState::Bound(_)));
                match event {
                    Some(LeaseEvent::Changed { old, new }) => {
                        assert_eq!(old.net(), "2001:db8:abcd::/56".parse().unwrap());
                        assert_eq!(new.prefix.net(), "2001:db8:beef::/56".parse().unwrap());
                    }
                    other => panic!("expected Changed, got {other:?}"),
                }
            }
            StepOutcome::Ignored => panic!("expected transition"),
        }
    }

    #[test]
    fn renew_reply_with_zeroed_old_and_live_new_prefix_emits_changed_not_lost() {
        // RFC 8415 §18.2.10.1: a migrating server may return the old
        // prefix with zero lifetimes alongside the new delegation in one
        // Reply. That must take the graceful Changed path, not Lost.
        let mut client = Dhcp6Client::new(factory());
        client.state = ClientState::Renewing(bound_lease());

        let mut reply = v6::Message::new(MessageType::Reply);
        reply
            .opts_mut()
            .insert(v6::DhcpOption::ServerId(vec![9, 9, 9]));
        let mut ia_opts = v6::DhcpOptions::new();
        // Old prefix, withdrawn (zero lifetimes), listed first.
        ia_opts.insert(v6::DhcpOption::IAPrefix(v6::IAPrefix {
            preferred_lifetime: 0,
            valid_lifetime: 0,
            prefix_len: 56,
            prefix_ip: "2001:db8:abcd::".parse().unwrap(),
            opts: v6::DhcpOptions::new(),
        }));
        // New delegation, live.
        ia_opts.insert(v6::DhcpOption::IAPrefix(v6::IAPrefix {
            preferred_lifetime: 1800,
            valid_lifetime: 3600,
            prefix_len: 56,
            prefix_ip: "2001:db8:beef::".parse().unwrap(),
            opts: v6::DhcpOptions::new(),
        }));
        reply.opts_mut().insert(v6::DhcpOption::IAPD(v6::IAPD {
            id: 1,
            t1: 900,
            t2: 1440,
            opts: ia_opts,
        }));

        match client.on_message(&reply) {
            StepOutcome::Transition { next, event } => {
                assert!(matches!(next, ClientState::Bound(_)));
                match event {
                    Some(LeaseEvent::Changed { old, new }) => {
                        assert_eq!(old.net(), "2001:db8:abcd::/56".parse().unwrap());
                        assert_eq!(new.prefix.net(), "2001:db8:beef::/56".parse().unwrap());
                    }
                    other => panic!("expected Changed, got {other:?}"),
                }
            }
            StepOutcome::Ignored => panic!("expected transition"),
        }
    }

    #[test]
    fn zero_valid_lifetime_is_treated_as_lost() {
        let mut client = Dhcp6Client::new(factory());
        client.state = ClientState::Rebinding(bound_lease());
        let reply = reply_with(&[9, 9, 9], "2001:db8:abcd::", 56, 900, 1440, 0);
        match client.on_message(&reply) {
            StepOutcome::Transition { next, event } => {
                assert!(matches!(next, ClientState::Soliciting));
                assert!(matches!(event, Some(LeaseEvent::Lost)));
            }
            StepOutcome::Ignored => panic!("expected transition"),
        }
    }

    #[test]
    fn expire_resets_to_soliciting_and_emits_lost() {
        let mut client = Dhcp6Client::new(factory());
        client.state = ClientState::Rebinding(bound_lease());
        let event = client.expire();
        assert!(matches!(event, LeaseEvent::Lost));
        assert!(matches!(client.state, ClientState::Soliciting));
    }

    #[tokio::test]
    async fn full_exchange_reaches_bound_and_emits_acquired() {
        let mock = Arc::new(MockTransport::new());
        mock.push_reply(encoded(&advertise(&[9, 9, 9], "2001:db8:abcd::", 56)));
        mock.push_reply(encoded(&reply_with(
            &[9, 9, 9],
            "2001:db8:abcd::",
            56,
            900,
            1440,
            3600,
        )));

        let (tx, mut rx) = mpsc::channel(8);
        let (state_tx, state_rx) = watch::channel(ClientStateName::Soliciting);
        let (response_tx, response_rx) = watch::channel(None);
        let client = Dhcp6Client::new(factory());
        let transport: Arc<dyn Dhcp6Transport> = mock.clone();
        let handle = tokio::spawn(client.run(transport, tx, state_tx, response_tx));

        let event = tokio::time::timeout(StdDuration::from_secs(2), rx.recv())
            .await
            .expect("did not receive a lease event in time")
            .expect("channel closed unexpectedly");

        match event {
            LeaseEvent::Acquired(snapshot) => {
                assert_eq!(snapshot.prefix.net(), "2001:db8:abcd::/56".parse().unwrap());
            }
            other => panic!("expected Acquired, got {other:?}"),
        }

        // The state watch must have progressed to Bound alongside the
        // Acquired event.
        tokio::time::timeout(StdDuration::from_secs(2), async {
            let mut state_rx = state_rx;
            while *state_rx.borrow() != ClientStateName::Bound {
                state_rx.changed().await.expect("state channel closed");
            }
        })
        .await
        .expect("client never reported Bound");

        // The last server response seen must be the Reply's lease.
        let response = response_rx
            .borrow()
            .clone()
            .expect("no server response recorded");
        assert_eq!(response.kind, crate::message::ServerResponseKind::Reply);
        assert_eq!(
            response.outcome.unwrap().prefix.net(),
            "2001:db8:abcd::/56".parse().unwrap()
        );

        handle.abort();

        let sent = mock.sent();
        assert!(
            sent.len() >= 2,
            "expected at least a Solicit and a Request to be sent"
        );
    }

    /// Spawn `client.run` against `mock`, returning the task handle, the
    /// lease-event receiver, and the state watch.
    fn spawn_client(
        mock: &Arc<MockTransport>,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::Receiver<LeaseEvent>,
        watch::Receiver<ClientStateName>,
    ) {
        let (tx, rx) = mpsc::channel(8);
        let (state_tx, state_rx) = watch::channel(ClientStateName::Soliciting);
        let (response_tx, _response_rx) = watch::channel(None);
        let transport: Arc<dyn Dhcp6Transport> = mock.clone();
        let handle = tokio::spawn(async move {
            Dhcp6Client::new(factory())
                .run(transport, tx, state_tx, response_tx)
                .await
        });
        (handle, rx, state_rx)
    }

    fn xid_of(datagram: &[u8]) -> [u8; 3] {
        [datagram[1], datagram[2], datagram[3]]
    }

    // A gateway that answers every Solicit with NoPrefixAvail used to get
    // a fresh Solicit per refusal (~300/s against a real one).
    #[tokio::test(start_paused = true)]
    async fn refusals_do_not_trigger_extra_solicits() {
        let mock = Arc::new(MockTransport::new());
        for _ in 0..50 {
            mock.push_reply(encoded(&refused_advertise(&[9, 9, 9])));
        }
        let (handle, mut rx, state_rx) = spawn_client(&mock);

        // SOL_TIMEOUT is 1 s with up to 10% jitter: inside the first
        // interval only the initial Solicit may go out.
        tokio::time::sleep(StdDuration::from_millis(800)).await;
        assert_eq!(mock.sent().len(), 1, "refusals must not cause resends");

        // Retransmits then follow the backoff: ~1 s, then ~2 s later.
        tokio::time::sleep(StdDuration::from_millis(2_700)).await;
        let sent = mock.sent();
        assert!(
            (2..=3).contains(&sent.len()),
            "expected backoff-paced retransmits, got {} sends",
            sent.len()
        );
        assert!(
            sent.iter().all(|d| xid_of(d) == xid_of(&sent[0])),
            "retransmissions must reuse the transaction id"
        );
        assert_eq!(*state_rx.borrow(), ClientStateName::Soliciting);
        assert!(rx.try_recv().is_err(), "no lease event expected");
        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn advertise_for_another_transaction_is_ignored() {
        let mock = Arc::new(MockTransport::new());
        let (handle, _rx, state_rx) = spawn_client(&mock);

        // Let the first Solicit go out, then queue a valid Advertise whose
        // xid doesn't match it; the client sees it on its next recv.
        tokio::time::sleep(StdDuration::from_millis(10)).await;
        let solicit_xid = xid_of(&mock.sent()[0]);
        let mut foreign = advertise(&[9, 9, 9], "2001:db8:abcd::", 56);
        foreign.set_xid([solicit_xid[0] ^ 0xff, solicit_xid[1], solicit_xid[2]]);
        mock.push_incoming(encoded(&foreign));

        tokio::time::sleep(StdDuration::from_millis(2_500)).await;
        assert_eq!(*state_rx.borrow(), ClientStateName::Soliciting);
        handle.abort();
    }
}
