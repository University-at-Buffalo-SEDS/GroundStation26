//! Primary-owned control from an authenticated recovery station.
//! Local RRLS hardware execution remains denied, including when offline.
pub(crate) mod recovery;
pub(crate) mod retained_config;
pub(crate) mod simulated_primary;
mod wire;

mod execute;
mod start;
mod submit;
pub use execute::*;
pub(crate) use start::*;
pub(crate) use submit::*;
// Staged coordinator seam; this module does not authorize reset completion.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn begin_primary_recovery() -> anyhow::Result<Option<recovery::Barrier>> {
    recovery::begin_primary_recovery()
}
use crate::{rrls::Role, station_mode::Mode, station_pairing::Pairing};
use anyhow::{Result, ensure};
use std::collections::VecDeque;
pub(crate) use wire::Operation;
use wire::{Envelope, Message, Outcome};
#[cfg(test)]
pub(crate) use wire::MAX_ABORT_REQUEST_WIRE;
pub(crate) use wire::is_abort_request_unchecked;

const MAX_RESULTS: usize = 64;
const SEQUENCE_WINDOW: u32 = 4;
/// A reply that exactly matches the RRLS's own outstanding query or request
/// is accepted up to this many periods after it was sealed: the request's own
/// timeout. Over a hidden-node relay one GS-RRLS round trip can take 4 s.
const LATE_REPLY_WINDOW: u32 = SEQUENCE_WINDOW * 2;
/// RRLS discovery while it holds no capability: one query per step, each
/// step jittered by DISCOVERY_JITTER_PERCENT, then every 8 s for as long as
/// it lasts. The air the RRLS shares with the primary and the AV bay is busy
/// most of the time (no carrier sense in the shipped profile), so the old
/// burst of three queries in one second shared one busy period and was then
/// followed by 30 s of silence with every RRLS button disabled.
const DISCOVERY_STEPS_MS: [u64; 5] = [500, 1_000, 2_000, 4_000, 8_000];
const DISCOVERY_JITTER_PERCENT: u64 = 30;
/// A discovery query keeps its nonce this long, so the answer to an earlier
/// copy still counts; later steps seal a fresh nonce. Well inside the reply's
/// own LATE_REPLY_WINDOW.
const DISCOVERY_NONCE_MS: u64 = 3_000;
fn discovery_delay(step: u8) -> u64 {
    jittered(
        DISCOVERY_STEPS_MS[usize::from(step).min(DISCOVERY_STEPS_MS.len() - 1)],
        DISCOVERY_JITTER_PERCENT,
    )
}
/// `base` plus or minus `percent` of it, uniformly.
fn jittered(base: u64, percent: u64) -> u64 {
    let spread = base * percent / 100;
    base - spread + rand::random::<u64>() % (2 * spread + 1)
}
/// RRLS live view of the primary's control observation (fill boards
/// included), and the RRLS's only presence at the primary while idle (the
/// primary shows it Offline once its last verified exchange is 15 s old).
/// One signed QueryObserve per period; an unanswered one is sent again with
/// a fresh nonce up to REFRESH_RETRIES times, REFRESH_REPLY_MS plus 200 to
/// 700 ms apart, and the period halves while no exchange has been verified
/// for REFRESH_STALE_MS. Replies are bound to their nonce and their ages are
/// source age plus the elapsed upper bound since that query, so a lost or
/// late reply only lets rows go stale.
pub(crate) const OBSERVE_REFRESH_MS: u64 = 10_000;
const REFRESH_STALE_MS: u64 = 10_000;
const REFRESH_STALE_PERIOD_MS: u64 = 5_000;
const REFRESH_REPLY_MS: u64 = 1_500;
/// How long a queued HOST_CONTROL frame (query, request copy or the
/// primary's reply) may wait for the radio: the RRLS's own reply window.
/// Later, the RRLS has re-asked with a fresh nonce.
pub(crate) const HOST_CONTROL_REPLY_MS: u64 = REFRESH_REPLY_MS;
const REFRESH_RETRIES: u8 = 3;
fn refresh_retry_delay() -> u64 {
    REFRESH_REPLY_MS + 200 + rand::random::<u64>() % 501
}
/// Period of the observe refresh: shorter while the RRLS has not verified an
/// exchange (Capability or Result) recently.
fn observe_refresh_period(now: u64, last_exchange: Option<u64>) -> u64 {
    if last_exchange
        .and_then(|at| now.checked_sub(at))
        .is_some_and(|age| age < REFRESH_STALE_MS)
    {
        OBSERVE_REFRESH_MS
    } else {
        REFRESH_STALE_PERIOD_MS
    }
}
fn observe_refresh_due(
    now: u64,
    last: Option<u64>,
    link_idle_direct: bool,
    idle: bool,
    period: u64,
) -> bool {
    link_idle_direct
        && idle
        && last.is_none_or(|last| now.checked_sub(last).is_none_or(|age| age >= period))
}
/// An unanswered refresh copy is sent again, with a fresh nonce, after its
/// own delay; at most REFRESH_RETRIES times per refresh.
fn refresh_retry_due(
    now: u64,
    copies: u8,
    sent: Option<(u64, u64)>,
    link_idle_direct: bool,
    idle: bool,
) -> bool {
    link_idle_direct
        && idle
        && (1..=REFRESH_RETRIES).contains(&copies)
        && sent.is_some_and(|(at, delay)| now.checked_sub(at).is_none_or(|age| age >= delay))
}
/// A pending request is sent again only after its previous copy had a full
/// turn of the shared air (RRLS -> primary -> RRLS, about 400 ms), with up to
/// 150 ms of jitter from the request's own random id so copies do not lock
/// onto a periodic sender. Copies stop at REQUEST_COPIES or once the sealed
/// HEALTH sequence leaves the primary's SEQUENCE_WINDOW; freshness is unchanged.
/// A capability kept across a lost transport is restored only if the same
/// primary session returns within this long; after it, discovery runs again.
const CACHED_CAPABILITY_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const REQUEST_RESEND_MS: u64 = 400;
const REQUEST_COPIES: u8 = 5;
/// What makes two copies one request: everything the RRLS signed except the
/// HEALTH sequence it sealed that copy with.
fn request_content(envelope: &wire::Envelope) -> [u8; 16] {
    wire::contract_digest(
        format!(
            "{}|{}|{:?}|{:?}",
            envelope.issuer, envelope.session, envelope.boot, envelope.message
        )
        .as_bytes(),
    )
}
/// Whether the RRLS sends another copy of a pending request first sealed at
/// HEALTH sequence `first`, given its current view `view`, and the sequence
/// that copy is sealed with.
///
/// Every copy is sealed afresh with the current view, so each one is as fresh
/// as the RRLS can make it when it leaves. Copies used to repeat the first
/// seal: queueing, air time and missed HEALTH aged the later copies past the
/// primary's SEQUENCE_WINDOW and the primary refused them as stale (fullnet
/// B-fix: 7 of 12 RRLS commands). The primary recognises a copy by its request
/// ID and contents (`request_content`), so a request still runs once, and each
/// copy must still be within SEQUENCE_WINDOW when it arrives: replay
/// protection is unchanged. Copies continue while a result can still arrive.
fn request_copy_sequence(first: u32, view: u32, attempts: u8) -> Option<u32> {
    let age = view.wrapping_sub(first);
    (attempts < REQUEST_COPIES && age <= LATE_REPLY_WINDOW).then_some(view)
}
fn request_resend_delay(id: &[u8; 16], attempts: u8) -> u64 {
    REQUEST_RESEND_MS + u64::from(id[usize::from(attempts) % id.len()]) % 151
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Transport {
    pub session: u32,
    pub sequence: u32,
}
impl Transport {
    fn accepts(&self, envelope: &Envelope, primary: bool) -> bool {
        if self.session != envelope.session {
            return false;
        }
        let age = self.sequence.wrapping_sub(envelope.sequence);
        if primary {
            age != 0 && age <= SEQUENCE_WINDOW
        } else {
            age <= SEQUENCE_WINDOW
        }
    }
}
fn note_rejected_frame(role: Role, reason: &str) {
    static LAST: std::sync::Mutex<Vec<(String, std::time::Instant)>> =
        std::sync::Mutex::new(Vec::new());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    last.retain(|(_, at)| at.elapsed() < std::time::Duration::from_secs(10));
    if last.iter().any(|(seen, _)| seen == reason) || last.len() >= 16 {
        return;
    }
    last.push((reason.to_string(), std::time::Instant::now()));
    log::warn!("paired control frame rejected ({role:?}): {reason}");
}
struct Cached {
    request: [u8; 16],
    digest: [u8; 16],
    /// `request_content`: the same request in every copy, whatever its seal.
    content: [u8; 16],
    sequence: u32,
    reply: Option<Vec<u8>>,
}
#[derive(Clone)]
struct VerifiedRequest {
    admission: std::sync::Arc<recovery::Admission>,
    envelope: Envelope,
    digest: [u8; 16],
    pub actor: String,
    pub operation: Operation,
    plumbing_origin_utc_ms: Option<u64>,
    launch_revision: Option<u64>,
}
enum Received {
    Reply(Vec<u8>),
    Execute(VerifiedRequest),
    Capability {
        boot: [u8; 16],
        mode: Mode,
        observation: Vec<u8>,
    },
    Result {
        boot: [u8; 16],
        request: [u8; 16],
        digest: [u8; 16],
        outcome: Outcome,
        observation: Vec<u8>,
    },
    Pending,
}
struct Runtime {
    admission: std::sync::Arc<recovery::Admission>,
    role: Role,
    boot: [u8; 16],
    session: Option<u32>,
    query: Option<[u8; 16]>,
    /// RRLS: the query whose Capability it already accepted. The RRLS re-sends
    /// an unanswered query every period and the primary answers each copy, so
    /// later copies of the same answer are dropped quietly, not as rejections.
    answered_query: Option<[u8; 16]>,
    /// RRLS: the request it last sealed, until its result is accepted. Only
    /// this request's result may arrive after the normal sequence window.
    awaiting: std::cell::Cell<Option<[u8; 16]>>,
    capability: Option<([u8; 16], Mode, u64)>,
    /// RRLS: the capability verified under a primary session, kept while the
    /// transport is briefly lost (HEALTH unheard for PROXY_LEASE_MS) and
    /// restored if the same session returns. A new session means the primary
    /// restarted, and it is dropped. The primary still checks boot, mode,
    /// sequence freshness, nonce and signature on every request.
    /// Restored only within CACHED_CAPABILITY_TTL of the loss, and the worker
    /// re-verifies it with an immediate observe refresh.
    cached_capability: Option<(u32, ([u8; 16], Mode, u64), std::time::Instant)>,
    results: VecDeque<Cached>,
    observation: Vec<u8>,
    extended_observation: bool,
    readiness_demand: bool,
    readiness_seen: VecDeque<(u32, [u8; 16])>,
    readiness_last: Option<std::time::Instant>,
}
fn nonce() -> [u8; 16] {
    loop {
        let value = rand::random::<[u8; 16]>();
        if value != [0; 16] {
            return value;
        }
    }
}
impl Runtime {
    pub(crate) fn new(role: Role) -> Self {
        let admission = recovery::Admission::new();
        Self {
            boot: admission.boot(),
            admission,
            role,
            session: None,
            query: None,
            answered_query: None,
            awaiting: std::cell::Cell::new(None),
            capability: None,
            cached_capability: None,
            results: VecDeque::new(),
            observation: Vec::new(),
            extended_observation: false,
            readiness_demand: false,
            readiness_seen: VecDeque::new(),
            readiness_last: None,
        }
    }
    fn synchronize_recovery(&mut self) -> bool {
        let boot = self.admission.boot();
        if self.role != Role::Primary || self.boot == boot {
            return false;
        }
        self.boot = boot;
        self.query = None;
        self.capability = None;
        self.results.clear();
        self.extended_observation = false;
        self.readiness_demand = false;
        self.readiness_seen.clear();
        self.readiness_last = None;
        true
    }
    pub(crate) fn connect(&mut self, transport: Option<Transport>) {
        let session = transport.map(|view| view.session);
        if self.session != session {
            if self.role == Role::Primary {
                self.admission.rotate_transport();
                self.boot = self.admission.boot();
            }
            if self.role == Role::Rrls {
                if let (Some(old), Some(capability)) = (self.session, self.capability) {
                    self.cached_capability = Some((old, capability, std::time::Instant::now()));
                }
            }
            self.session = session;
            self.query = None;
            self.capability = match (self.cached_capability, session) {
                (Some((cached, capability, lost)), Some(now))
                    if cached == now && lost.elapsed() < CACHED_CAPABILITY_TTL =>
                {
                    Some(capability)
                }
                _ => None,
            };
            if session.is_some() {
                self.cached_capability = None;
            }
            self.results.clear();
            self.extended_observation = false;
            self.readiness_demand = false;
            self.readiness_seen.clear();
            self.readiness_last = None;
        }
    }
    fn peer<'a>(&self, pairing: &'a Pairing) -> Result<&'a str> {
        let role = if self.role == Role::Primary {
            "rrls"
        } else {
            "primary"
        };
        let peers: Vec<_> = pairing
            .public
            .peers
            .iter()
            .filter(|peer| peer.role == role)
            .collect();
        ensure!(
            peers.len() == 1,
            "Command proxy requires exactly one paired counterparty"
        );
        Ok(&peers[0].id)
    }
    pub(crate) fn query(&mut self, pairing: &Pairing, transport: Transport) -> Result<Vec<u8>> {
        self.query_for_readiness(pairing, transport, false)
    }
    fn query_for_readiness(
        &mut self,
        pairing: &Pairing,
        transport: Transport,
        readiness: bool,
    ) -> Result<Vec<u8>> {
        ensure!(
            self.role == Role::Rrls && self.session == Some(transport.session),
            "Only connected recovery queries primary control"
        );
        let request = *self.query.get_or_insert_with(nonce);
        wire::seal(
            pairing,
            self.peer(pairing)?,
            &Envelope {
                issuer: pairing.public.station_id.clone(),
                session: transport.session,
                sequence: transport.sequence,
                request,
                boot: [0; 16],
                message: if readiness {
                    Message::QueryReadiness
                } else {
                    Message::Query
                },
            },
        )
    }
    fn query_observe(&mut self, pairing: &Pairing, transport: Transport) -> Result<Vec<u8>> {
        ensure!(
            self.role == Role::Rrls && self.session == Some(transport.session),
            "Only connected recovery queries primary control"
        );
        let request = *self.query.get_or_insert_with(nonce);
        wire::seal(
            pairing,
            self.peer(pairing)?,
            &Envelope {
                issuer: pairing.public.station_id.clone(),
                session: transport.session,
                sequence: transport.sequence,
                request,
                boot: [0; 16],
                message: Message::QueryObserve,
            },
        )
    }
    fn take_readiness_demand(&mut self) -> bool {
        std::mem::take(&mut self.readiness_demand)
    }
    pub(crate) fn request(
        &self,
        pairing: &Pairing,
        transport: Transport,
        mode: Mode,
        request: [u8; 16],
        actor: String,
        operation: Operation,
    ) -> Result<Vec<u8>> {
        self.request_with_plumbing_origin(pairing, transport, mode, request, actor, operation, None)
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "Session, actor, operation and original plumbing evidence remain independent"
    )]
    pub(crate) fn request_with_plumbing_origin(
        &self,
        pairing: &Pairing,
        transport: Transport,
        mode: Mode,
        request: [u8; 16],
        actor: String,
        operation: Operation,
        plumbing_origin_utc_ms: Option<u64>,
    ) -> Result<Vec<u8>> {
        self.request_with_origins(
            pairing,
            transport,
            mode,
            request,
            actor,
            operation,
            plumbing_origin_utc_ms,
            None,
        )
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "Session, actor, operation and original plumbing and launch evidence remain independent"
    )]
    pub(crate) fn request_with_origins(
        &self,
        pairing: &Pairing,
        transport: Transport,
        mode: Mode,
        request: [u8; 16],
        actor: String,
        operation: Operation,
        plumbing_origin_utc_ms: Option<u64>,
        launch_origin: Option<crate::primary_mirror::LaunchOrigin>,
    ) -> Result<Vec<u8>> {
        ensure!(
            self.role == Role::Rrls && self.session == Some(transport.session),
            "Only connected recovery requests primary control"
        );
        let (boot, primary_mode, _) = self
            .capability
            .ok_or_else(|| anyhow::anyhow!("Primary capability is not verified"))?;
        ensure!(primary_mode == mode, "Primary mode changed");
        if matches!(&operation,Operation::Command(name) if wire::launch_command(name)) {
            let origin=launch_origin.ok_or_else(||anyhow::anyhow!("Original primary launch proof is missing; check readiness and make a new explicit request"))?;
            ensure!(
                origin.boot == boot && origin.session == transport.session,
                "Primary boot/session changed after launch ingress"
            );
        } else {
            ensure!(launch_origin.is_none(), "Unexpected launch origin");
        }
        self.awaiting.set(Some(request));
        wire::seal(
            pairing,
            self.peer(pairing)?,
            &Envelope {
                issuer: pairing.public.station_id.clone(),
                session: transport.session,
                sequence: transport.sequence,
                request,
                boot,
                message: Message::Request {
                    launch_revision: launch_origin.map(|origin| origin.revision),
                    mode,
                    actor,
                    operation,
                    plumbing_origin_utc_ms,
                },
            },
        )
    }
    pub(crate) fn receive(
        &mut self,
        pairing: &Pairing,
        transport: Transport,
        local_mode: Mode,
        bytes: &[u8],
    ) -> Result<Received> {
        self.synchronize_recovery();
        ensure!(
            self.session == Some(transport.session),
            "Disconnected control transport"
        );
        let primary = self.role == Role::Primary;
        let envelope = wire::open(pairing, bytes, if primary { "rrls" } else { "primary" })?;
        // Over a hidden-node relay the RRLS can hear a reply after its view
        // moved past the window. It still takes one that exactly matches its
        // own outstanding query or request, until that exchange's timeout.
        // The primary's request freshness is unchanged.
        let own_late_reply = !primary
            && transport.session == envelope.session
            && transport.sequence.wrapping_sub(envelope.sequence) <= LATE_REPLY_WINDOW
            && match envelope.message {
                Message::Capability { .. } => self.query == Some(envelope.request),
                Message::Reply { .. } => self.awaiting.get() == Some(envelope.request),
                _ => false,
            };
        if !primary
            && transport.session == envelope.session
            && matches!(envelope.message, Message::Capability { .. })
            && self.query.is_none()
            && self.answered_query == Some(envelope.request)
        {
            return Ok(Received::Pending);
        }
        // On-air diagnosis of request freshness: the sealed HEALTH sequence
        // against this station's current one (age 1..=SEQUENCE_WINDOW accepted).
        log::debug!(
            "paired control frame ({}) session {} sequence {} vs current {} age {}",
            if primary { "primary" } else { "rrls" },
            envelope.session,
            envelope.sequence,
            transport.sequence,
            transport.sequence.wrapping_sub(envelope.sequence)
        );
        ensure!(
            transport.accepts(&envelope, primary) || own_late_reply,
            "Stale primary connection contract (sequence {} vs current {}, session {})",
            envelope.sequence,
            transport.sequence,
            envelope.session == transport.session
        );
        match envelope.message.clone() {
            Message::Query | Message::QueryObserve | Message::QueryReadiness => {
                ensure!(
                    primary && envelope.boot == [0; 16],
                    "Unexpected control query"
                );
                // A legacy query explicitly selects legacy replies too, even
                // after a peer restart that retained the same transport session.
                self.extended_observation = !matches!(envelope.message, Message::Query);
                if matches!(envelope.message, Message::QueryReadiness) {
                    let identity = (envelope.session, envelope.request);
                    let unseen = !self.readiness_seen.contains(&identity);
                    if unseen {
                        if self.readiness_seen.len() >= 16 {
                            self.readiness_seen.pop_front();
                        }
                        self.readiness_seen.push_back(identity);
                        if self
                            .readiness_last
                            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(5))
                        {
                            self.readiness_last = Some(std::time::Instant::now());
                            self.readiness_demand = true;
                        }
                    }
                }
                let reply = Envelope {
                    issuer: pairing.public.station_id.clone(),
                    boot: self.boot,
                    message: Message::Capability {
                        mode: local_mode,
                        commands: supported_commands_mask_for_peer(self.extended_observation),
                        observation: if matches!(envelope.message, Message::Query) {
                            crate::primary_mirror::legacy_observation(&self.observation)
                        } else {
                            self.observation.clone()
                        },
                    },
                    ..envelope.clone()
                };
                Ok(Received::Reply(wire::seal(
                    pairing,
                    &envelope.issuer,
                    &reply,
                )?))
            }
            Message::Capability {
                mode,
                commands,
                observation,
            } => {
                ensure!(
                    !primary && self.query == Some(envelope.request) && envelope.boot != [0; 16],
                    "Unsolicited primary capability"
                );
                self.query = None;
                self.answered_query = Some(envelope.request);
                self.capability = Some((envelope.boot, mode, commands));
                Ok(Received::Capability {
                    boot: envelope.boot,
                    mode,
                    observation,
                })
            }
            Message::Request {
                launch_revision,
                mode,
                actor,
                operation,
                plumbing_origin_utc_ms,
            } => {
                let manual_stop = matches!(&operation, Operation::Command(name) if name == "Abort");
                // A signed, fresh Abort from the paired RRLS is never refused for a
                // renewed boot or a mode change (a Reset all renews the boot while
                // the RRLS still holds the old one): re-applying a stop is safe.
                ensure!(
                    primary && (manual_stop || (envelope.boot == self.boot && mode == local_mode)),
                    "Wrong primary boot or mode"
                );
                ensure!(
                    self.admission.request_allowed(envelope.boot, manual_stop),
                    "Primary recovery is pending"
                );
                let digest = wire::contract_digest(bytes);
                let content = request_content(&envelope);
                if let Some(previous) = self
                    .results
                    .iter()
                    .find(|item| item.request == envelope.request)
                {
                    // A copy sealed afresh (request_copy_sequence) is the same
                    // request: the cached result, never a second execution.
                    ensure!(
                        previous.content == content,
                        "Request ID reused with different contents"
                    );
                    return Ok(previous
                        .reply
                        .as_ref()
                        .map_or(Received::Pending, |reply| Received::Reply(reply.clone())));
                }
                self.results.retain(|item| {
                    transport.sequence.wrapping_sub(item.sequence) <= SEQUENCE_WINDOW * 2
                });
                ensure!(
                    self.results.len() < MAX_RESULTS,
                    "Primary request cache is busy"
                );
                self.results.push_back(Cached {
                    request: envelope.request,
                    digest,
                    content,
                    sequence: envelope.sequence,
                    reply: None,
                });
                Ok(Received::Execute(VerifiedRequest {
                    admission: self.admission.clone(),
                    envelope,
                    digest,
                    actor,
                    operation,
                    plumbing_origin_utc_ms,
                    launch_revision,
                }))
            }
            Message::Reply {
                digest,
                outcome,
                observation,
            } => {
                ensure!(
                    !primary
                        && self
                            .capability
                            .is_some_and(|(boot, _, _)| boot == envelope.boot),
                    "Wrong primary result boot"
                );
                if self.awaiting.get() == Some(envelope.request) {
                    self.awaiting.set(None);
                } else {
                    ensure!(!own_late_reply, "Stale primary connection contract");
                }
                Ok(Received::Result {
                    boot: envelope.boot,
                    request: envelope.request,
                    digest,
                    outcome,
                    observation,
                })
            }
        }
    }
    pub(crate) fn finish(
        &mut self,
        pairing: &Pairing,
        request: VerifiedRequest,
        outcome: Outcome,
    ) -> Result<Vec<u8>> {
        ensure!(
            self.role == Role::Primary,
            "Only primary completes a request"
        );
        self.synchronize_recovery();
        let manual_stop = matches!(&request.operation, Operation::Command(name) if name == "Abort");
        ensure!(
            request.envelope.boot == self.boot || manual_stop,
            "Proxy capability was revoked"
        );
        let reply = Envelope {
            issuer: pairing.public.station_id.clone(),
            message: Message::Reply {
                digest: request.digest,
                outcome,
                observation: if self.extended_observation {
                    self.observation.clone()
                } else {
                    crate::primary_mirror::legacy_observation(&self.observation)
                },
            },
            ..request.envelope.clone()
        };
        let bytes = wire::seal(pairing, &request.envelope.issuer, &reply)?;
        let entry = self
            .results
            .iter_mut()
            .find(|item| item.request == request.envelope.request && item.digest == request.digest)
            .ok_or_else(|| anyhow::anyhow!("Expired request owner"))?;
        entry.reply = Some(bytes.clone());
        Ok(bytes)
    }
}

#[cfg(test)]
mod observe_refresh_tests;

#[cfg(test)]
mod tests;

pub(crate) const MAX_WIRE: usize = wire::MAX_WIRE;
pub(crate) fn wire_boundary(bytes: &[u8]) -> Option<u64> {
    (bytes.len() >= 132 && bytes.len() <= MAX_WIRE && bytes.starts_with(b"CP\x01") && bytes[3] <= 3)
        .then(|| u64::from_le_bytes(wire::contract_digest(bytes)[..8].try_into().unwrap()))
}

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(test)]
mod anonymous_abort_tests;
#[cfg(test)]
mod handler_tests;
#[cfg(test)]
mod proxy_freshness_tests;

#[cfg(test)]
mod recovery_wire_tests {
    use super::*;
    #[test]
    fn delayed_signed_request_and_cached_completion_are_revoked_by_barrier() {
        let (_root, p, r, mut primary, mut rr, pv, rv) = tests::connected();
        let bytes = rr
            .request_with_origins(
                &r,
                rv,
                Mode::Hitl,
                [71; 16],
                "operator".into(),
                Operation::Command("Launch".into()),
                None,
                Some(crate::primary_mirror::LaunchOrigin {
                    revision: 0,
                    boot: rr.capability.unwrap().0,
                    session: rv.session,
                }),
            )
            .unwrap();
        let Received::Execute(work) = primary.receive(&p, pv, Mode::Hitl, &bytes).unwrap() else {
            panic!("verified")
        };
        let barrier = primary.admission.begin().unwrap();
        assert!(barrier.is_quiescent());
        assert!(primary.receive(&p, pv, Mode::Hitl, &bytes).is_err());
        assert!(primary.finish(&p, work, Outcome::Queued).is_err());
        assert!(primary.results.is_empty());
        let query_during = rr.query(&r, rv).unwrap();
        let Received::Reply(cap_during) =
            primary.receive(&p, pv, Mode::Hitl, &query_during).unwrap()
        else {
            panic!("barrier cap")
        };
        rr.receive(&r, rv, Mode::Normal, &cap_during).unwrap();
        let during = rr
            .request_with_origins(
                &r,
                rv,
                Mode::Hitl,
                [73; 16],
                "operator".into(),
                Operation::Command("Launch".into()),
                None,
                Some(crate::primary_mirror::LaunchOrigin {
                    revision: 0,
                    boot: rr.capability.unwrap().0,
                    session: rv.session,
                }),
            )
            .unwrap();
        assert!(primary.receive(&p, pv, Mode::Hitl, &during).is_err());
        barrier.reopen_after_verified_recovery().unwrap();
        assert!(primary.receive(&p, pv, Mode::Hitl, &during).is_err());
        assert!(primary.receive(&p, pv, Mode::Hitl, &bytes).is_err());
        let query = rr.query(&r, rv).unwrap();
        let Received::Reply(cap) = primary.receive(&p, pv, Mode::Hitl, &query).unwrap() else {
            panic!("new cap")
        };
        rr.receive(&r, rv, Mode::Normal, &cap).unwrap();
        let fresh = rr
            .request_with_origins(
                &r,
                rv,
                Mode::Hitl,
                [72; 16],
                "operator".into(),
                Operation::Command("Launch".into()),
                None,
                Some(crate::primary_mirror::LaunchOrigin {
                    revision: 0,
                    boot: rr.capability.unwrap().0,
                    session: rv.session,
                }),
            )
            .unwrap();
        assert!(matches!(
            primary.receive(&p, pv, Mode::Hitl, &fresh).unwrap(),
            Received::Execute(_)
        ));
    }
}

#[cfg(test)]
mod board_abort_readiness_tests;

#[cfg(test)]
mod cross_build_tests;

// Its tests still carry their own per-build cfgs (normal build only).
#[cfg(test)]
mod rrls_required_proof_tests;
