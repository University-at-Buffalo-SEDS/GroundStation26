//! Host-only SETTINGS framing. Codec capability is never application authority.
//! No physical write, permission, HEALTH, mode or recovery-budget mutation here.
use ring::{
    digest, hmac,
    rand::{SecureRandom, SystemRandom},
};
use std::collections::VecDeque;

pub(super) const KIND: u8 = 15;
const PROBE: u8 = 0x10;
const OFFER: u8 = 0x11;
const FRAGMENT: u8 = 0x12;
pub(super) const QUANTUM: usize = 92; // TOTAL UART bytes, not an inner payload MTU.
const OUTER: usize = super::RR_CRC_OVERHEAD + 4; // RR CRC form + UART4.
const FRAGMENT_HEADER: usize = 18; // tag + full receiver nonce + index.
const DATA: usize = QUANTUM - OUTER - FRAGMENT_HEADER;
const MAX_INNER: usize = paired_settings::auth::MAX_WIRE;
const PROBE_MS: u64 = 750;
const RETRY_MS: u64 = 375;
const UNUSED_MS: u64 = 2_000;
const RX_MS: u64 = 5_000;
const COOLDOWN_MS: u64 = 30_000;
const PROBE_CHARGE: usize = 47 + OUTER + 16; // body + RR/UART + air overhead.
const OFFER_CHARGE: usize = 45 + OUTER + 16;
const SETTINGS_KIND: u8 = 10;
/// A message of at most this many UART bytes is sent whole, in one write,
/// with no probe/offer handshake. Every RFD air packet costs about 45 ms
/// before its first byte, and the RRLS shares air the primary and the AV bay
/// keep nearly full (bench 2026-11-11: ~27 frames/s). At the 92 B quantum a
/// signed mode or clock message (250-400 B) took a probe, an offer and four
/// to six fragments, any one of which could collide, with no fragment retry
/// (GS: completed 0, expired 37). Whole, it is one air packet, far inside the
/// smallest MAX_DATA the profile allows (1028 B) and the RR frame limit.
/// Receivers are unchanged: whole SETTINGS frames are what every build
/// accepts (the framing layer's own legacy fallback), and larger messages
/// still use the 92 B framing protocol, so mixed builds interoperate.
const WHOLE_MAX: usize = 512;
const _: () = assert!(WHOLE_MAX >= QUANTUM && WHOLE_MAX <= 1028);
#[cfg(not(test))]
fn whole_max() -> usize {
    WHOLE_MAX
}
// The framing tests exercise the fragment protocol with 357-363 B messages;
// they keep the quantum as the whole-message bound unless a test opts in.
#[cfg(test)]
thread_local! {
    static TEST_WHOLE_MAX: std::cell::Cell<usize> = const { std::cell::Cell::new(QUANTUM) };
}
#[cfg(test)]
fn whole_max() -> usize {
    TEST_WHOLE_MAX.with(std::cell::Cell::get)
}
#[cfg(test)]
pub(super) fn use_production_whole_max_for_test() {
    TEST_WHOLE_MAX.with(|max| max.set(WHOLE_MAX));
}
/// Allocation identity is stable while the original Vec moves through queue /
/// active selection. No address is dereferenced and identical bytes are NOT identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OwnerId(usize, usize);
impl OwnerId {
    pub fn of(wire: &[u8]) -> Self {
        Self(wire.as_ptr() as usize, wire.len())
    }
}
const _: () = assert!(MAX_INNER.div_ceil(DATA) < 64);
type Hash = [u8; 16];
type Nonce = [u8; 16];

#[derive(Clone, Copy, Debug)]
pub(super) struct Context {
    pub mesh_ms: u64,
    pub continuous_ms: Option<u64>,
    pub session: Option<u32>,
    pub sequence: u32,
    pub peer_fresh: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Admission {
    Legacy,
    Fragmented,
    Busy,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Probe,
    Fragment(u8),
    Legacy,
}
#[derive(Debug)]
pub(super) struct Physical {
    pub body: Vec<u8>,
    pub action: Action,
}
#[derive(Default)]
pub(super) struct Incoming {
    pub reply: Option<Vec<u8>>,
    pub complete: Option<Vec<u8>>,
}
#[derive(Default)]
pub(super) struct Counters {
    pub rejected: u64,
    pub expired: u64,
    pub completed: u64,
    pub physical: u64,
    pub legacy: u64,
}
struct Nonces {
    key: Option<hmac::Key>,
    counter: u64,
    recent: VecDeque<Nonce>,
}
impl Nonces {
    fn new() -> Self {
        let mut seed = [0; 32];
        let key = SystemRandom::new()
            .fill(&mut seed)
            .ok()
            .map(|()| hmac::Key::new(hmac::HMAC_SHA256, &seed));
        Self {
            key,
            counter: 0,
            recent: VecDeque::with_capacity(16),
        }
    }
    fn next(&mut self, session: u32) -> Option<Nonce> {
        self.counter = self.counter.checked_add(1)?;
        let mut input = b"GS-SETTINGS-FRAME-v1\0".to_vec();
        input.extend(session.to_le_bytes());
        input.extend(self.counter.to_le_bytes());
        let tag = hmac::sign(self.key.as_ref()?, &input);
        let value: Nonce = tag.as_ref()[..16].try_into().ok()?;
        if value == [0; 16] || self.recent.contains(&value) {
            self.key = None;
            return None;
        }
        if self.recent.len() == 16 {
            self.recent.pop_front();
        }
        self.recent.push_back(value);
        Some(value)
    }
}
struct Tx {
    owner: OwnerId,
    at_mesh: u64,
    deadline_continuous: u64,
    context_expires: u64,
    own_bytes_s: u64,
    peer_bytes_s: u64,
    session: u32,
    sequence: u32,
    hash: Hash,
    length: usize,
    declared_remaining: u16,
    nonce: Nonce,
    receiver: Option<Nonce>,
    probes_completed: u8,
    probe_completed_at: Option<u64>,
    probe_frozen: bool,
    early_offer: Option<(Nonce, u64)>,
    counted_drain: Option<(Action, u64)>,
    next: u8,
    started: bool,
    failed: bool,
    legacy: bool,
}
struct Rx {
    session: u32,
    sequence: u32,
    sender: Nonce,
    receiver: Nonce,
    hash: Hash,
    length: usize,
    expires: u64,
    unused_expires: u64,
    started: bool,
    offer_pending: bool,
    offer_completions: u8,
    bitmap: u64,
    data: Vec<u8>,
    offer: Vec<u8>,
}
/// One logical TX parent, and RX reservations SHARING existing SETTINGS inbox slots.
pub(super) struct State {
    tx: Option<Box<Tx>>,
    rx: Vec<Rx>,
    nonces: Nonces,
    last: Option<(u64, u64, Option<u32>)>,
    unsupported: Option<(u32, u64)>,
    local_primary: bool,
    pub counters: Counters,
}
fn hash(bytes: &[u8]) -> Hash {
    digest::digest(&digest::SHA256, bytes).as_ref()[..16]
        .try_into()
        .unwrap()
}
fn fragments(length: usize) -> usize {
    length.div_ceil(DATA)
}
pub(super) fn wrap(body: &[u8]) -> Vec<u8> {
    super::encode(KIND, body)
}

fn u32_at(body: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        body.get(offset..offset + 4)?.try_into().ok()?,
    ))
}
fn u16_at(body: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        body.get(offset..offset + 2)?.try_into().ok()?,
    ))
}
fn nonce_at(body: &[u8], offset: usize) -> Option<Nonce> {
    body.get(offset..offset + 16)?.try_into().ok()
}
impl State {
    pub fn new(local_primary: bool) -> Self {
        Self {
            tx: None,
            rx: Vec::with_capacity(4),
            nonces: Nonces::new(),
            last: None,
            unsupported: None,
            local_primary,
            counters: Counters::default(),
        }
    }
    /// All epoch comparisons here use LOCAL continuous readings. Mesh at values
    /// are compared only with mesh values, then converted through a duration.
    pub fn observe(&mut self, c: Context) -> bool {
        let Some(now) = c.continuous_ms else {
            self.fail_closed();
            return false;
        };
        let valid = c.peer_fresh
            && c.session.is_some()
            && self.last.is_none_or(|(mesh, continuous, session)| {
                c.mesh_ms >= mesh && now >= continuous && session == c.session
                // Suspend/discontinuous mesh clock must not extend logical validity.
                && now.saturating_sub(continuous).abs_diff(c.mesh_ms.saturating_sub(mesh)) <= 250
            });
        if !valid {
            self.fail_closed();
        }
        if self
            .last
            .is_some_and(|(_, _, session)| session != c.session)
        {
            self.unsupported = None;
        }
        self.last = Some((c.mesh_ms, now, c.session));
        let before = self.rx.len();
        self.rx
            .retain(|r| now < r.expires && (r.started || now < r.unused_expires));
        self.counters.expired += (before - self.rx.len()) as u64;
        if self
            .unsupported
            .is_some_and(|(session, until)| Some(session) != c.session || now >= until)
        {
            self.unsupported = None;
        }
        self.release_early_offer(now);
        valid
    }
    fn release_early_offer(&mut self, now: u64) {
        let Some(tx) = self.tx.as_mut() else {
            return;
        };
        let Some((receiver, arrived)) = tx.early_offer else {
            return;
        };
        if tx.failed || now >= tx.deadline_continuous || now.saturating_sub(arrived) >= PROBE_MS {
            tx.early_offer = None;
            self.counters.rejected += 1;
            return;
        }
        let Some(complete) = tx.probe_completed_at.filter(|at| now >= *at) else {
            return;
        };
        tx.early_offer = None;
        if now < complete.saturating_add(PROBE_MS) && !tx.legacy {
            tx.receiver = Some(receiver);
        } else {
            self.counters.rejected += 1;
        }
    }
    fn fail_closed(&mut self) {
        if let Some(tx) = self.tx.as_mut() {
            tx.failed = true;
        }
        self.counters.expired += self.rx.len() as u64;
        self.rx.clear();
    }
    /// Minimum cost is an admission necessary condition, NEVER a service promise.
    /// Sender and peer budgets include both handshake owners and every frame16B.
    pub fn minimum_ms(length: usize, own_bytes_s: u64, peer_bytes_s: u64) -> Option<u64> {
        if own_bytes_s == 0 || peer_bytes_s == 0 {
            return None;
        }
        let own = length
            .checked_add(fragments(length).checked_mul(OUTER + FRAGMENT_HEADER + 16)?)?
            .checked_add(PROBE_CHARGE)?;
        (own as u64 * 1000)
            .div_ceil(own_bytes_s)
            .checked_add((OFFER_CHARGE as u64 * 1000).div_ceil(peer_bytes_s))
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "Original parent owner, mesh lifetime and independent own and peer capacities remain explicit"
    )]
    pub fn admit(
        &mut self,
        inner: &[u8],
        owner: OwnerId,
        at_mesh: u64,
        lifetime: u64,
        c: Context,
        own_bytes_s: u64,
        peer_bytes_s: u64,
    ) -> Admission {
        // Any accepted metadata parent, including an active one outside the
        // queue, excludes another parent even at identical timestamp/hash.
        if self.tx.is_some() {
            return Admission::Busy;
        }
        if inner.len() + OUTER <= whole_max() || inner.len() > MAX_INNER {
            return Admission::Legacy;
        }
        if !self.observe(c) {
            return Admission::Busy;
        }
        let now = c.continuous_ms.unwrap();
        let session = c.session.unwrap();
        if self
            .unsupported
            .is_some_and(|(s, until)| s == session && now < until)
        {
            return Admission::Legacy;
        }
        let Some(elapsed) = c.mesh_ms.checked_sub(at_mesh) else {
            return Admission::Busy;
        };
        let Some(remaining) = lifetime.checked_sub(elapsed).filter(|v| *v > 0) else {
            return Admission::Busy;
        };
        if Self::minimum_ms(inner.len(), own_bytes_s, peer_bytes_s)
            .is_none_or(|n| n > remaining.min(RX_MS))
        {
            return Admission::Legacy; // valid large message keeps legacy behavior/known limits.
        }
        let Some(nonce) = self.nonces.next(session) else {
            return Admission::Busy;
        };
        let Some(deadline) = now.checked_add(remaining) else {
            return Admission::Busy;
        };
        self.tx = Some(Box::new(Tx {
            owner,
            at_mesh,
            deadline_continuous: deadline,
            context_expires: now.saturating_add(remaining.min(RX_MS)),
            own_bytes_s,
            peer_bytes_s,
            session,
            sequence: c.sequence,
            hash: hash(inner),
            length: inner.len(),
            declared_remaining: remaining.min(u64::from(u16::MAX)) as u16,
            nonce,
            receiver: None,
            probes_completed: 0,
            probe_completed_at: None,
            probe_frozen: false,
            early_offer: None,
            counted_drain: None,
            next: 0,
            started: false,
            failed: false,
            legacy: false,
        }));
        Admission::Fragmented
    }
    pub fn cancel_unadmitted(&mut self, owner: OwnerId) {
        if self
            .tx
            .as_ref()
            .is_some_and(|t| t.owner == owner && !t.started)
        {
            self.tx = None;
        }
    }
    pub fn owns(&self, owner: OwnerId) -> bool {
        self.tx.as_ref().is_some_and(|t| t.owner == owner)
    }
    pub fn started(&self, owner: OwnerId) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|t| t.owner == owner && t.started)
    }
    pub fn failed(&self, owner: OwnerId, continuous: Option<u64>) -> bool {
        self.tx.as_ref().is_some_and(|t| {
            t.owner == owner && (t.failed || continuous.is_none_or(|n| n >= t.deadline_continuous))
        })
    }
    pub fn selectable(&self, owner: OwnerId) -> bool {
        let Some(tx) = self.tx.as_ref().filter(|t| t.owner == owner) else {
            return true;
        };
        let Some((_, now, _)) = self.last else {
            return false;
        };
        tx.failed
            || tx.legacy
            || tx.receiver.is_some()
            || tx.probes_completed == 0
            || tx
                .probe_completed_at
                .is_some_and(|at| now >= at.saturating_add(PROBE_MS))
            || (tx.probes_completed == 1
                && tx
                    .probe_completed_at
                    .is_some_and(|at| now >= at.saturating_add(RETRY_MS)))
    }
    pub fn physical(&mut self, inner: &[u8], owner: OwnerId, c: Context) -> Option<Physical> {
        if !self.observe(c) {
            return None;
        }
        let now = c.continuous_ms?;
        // A receiver context cannot outlive its own<=5s lease. Re-probe under
        // a NEW nonce and replay the complete opaque owner, never slide either
        // context or the original application deadline (clock may still be30s).
        let renew = self.tx.as_ref().is_some_and(|t| {
            t.owner == owner && t.receiver.is_some() && now >= t.context_expires && !t.failed
        });
        if renew {
            let tx = self.tx.as_mut().unwrap();
            let remaining = tx.deadline_continuous.saturating_sub(now);
            if Self::minimum_ms(tx.length, tx.own_bytes_s, tx.peer_bytes_s)
                .is_none_or(|n| n > remaining.min(RX_MS))
            {
                tx.legacy = true;
            } else if let Some(nonce) = self.nonces.next(tx.session) {
                tx.nonce = nonce;
                tx.receiver = None;
                tx.next = 0;
                tx.probes_completed = 0;
                tx.probe_completed_at = None;
                tx.probe_frozen = false;
                tx.early_offer = None;
                tx.counted_drain = None;
                tx.sequence = c.sequence;
                tx.context_expires = now.saturating_add(remaining.min(RX_MS));
                tx.declared_remaining = remaining.min(u64::from(u16::MAX)) as u16;
            } else {
                tx.failed = true;
            }
        }
        let tx = self.tx.as_mut().filter(|t| t.owner == owner)?;
        if tx.failed
            || c.mesh_ms < tx.at_mesh
            || now >= tx.deadline_continuous
            || tx.hash != hash(inner)
        {
            tx.failed = true;
            return None;
        }
        if tx.receiver.is_none()
            && tx
                .probe_completed_at
                .is_some_and(|at| now >= at.saturating_add(PROBE_MS))
        {
            tx.legacy = true;
            self.unsupported = Some((
                tx.session,
                tx.probe_completed_at
                    .unwrap()
                    .saturating_add(PROBE_MS + COOLDOWN_MS),
            ));
        }
        if tx.legacy {
            return Some(Physical {
                body: Vec::new(),
                action: Action::Legacy,
            });
        }
        if let Some(receiver) = tx.receiver {
            let offset = usize::from(tx.next) * DATA;
            if offset >= inner.len() {
                return None;
            }
            let mut body = Vec::with_capacity(FRAGMENT_HEADER + DATA);
            body.push(FRAGMENT);
            body.extend(receiver);
            body.push(tx.next);
            body.extend(&inner[offset..(offset + DATA).min(inner.len())]);
            return Some(Physical {
                body,
                action: Action::Fragment(tx.next),
            });
        }
        if tx.probes_completed >= 2
            || (tx.probes_completed == 1
                && tx
                    .probe_completed_at
                    .is_none_or(|at| now < at.saturating_add(RETRY_MS)))
        {
            return None;
        }
        if !tx.probe_frozen {
            let remaining = tx
                .deadline_continuous
                .saturating_sub(now)
                .min(u64::from(u16::MAX)) as u16;
            if tx.sequence != c.sequence || tx.declared_remaining != remaining {
                tx.early_offer = None;
            }
            tx.sequence = c.sequence;
            tx.declared_remaining = remaining;
        }
        let origin_kind = SETTINGS_KIND | if self.local_primary { 0 } else { 0x80 };
        let mut body = vec![PROBE, origin_kind];
        body.extend(tx.session.to_le_bytes());
        body.extend(tx.sequence.to_le_bytes());
        body.extend(tx.nonce);
        body.extend((tx.length as u16).to_le_bytes());
        body.extend(tx.hash);
        body.push(QUANTUM as u8);
        body.extend(tx.declared_remaining.to_le_bytes());
        Some(Physical {
            body,
            action: Action::Probe,
        })
    }
    /// Called ONLY after a complete counted physical write+drain. Partial error
    /// never advances index/attempt count and remains the same physical owner.
    pub fn complete_physical(
        &mut self,
        owner: OwnerId,
        action: Action,
        success: bool,
        c: Context,
    ) -> bool {
        self.observe(c);
        let Some(now) = c.continuous_ms else {
            return false;
        };
        let Some(tx) = self.tx.as_mut().filter(|t| t.owner == owner) else {
            return false;
        };
        if !success || tx.failed || now >= tx.deadline_continuous {
            return false;
        }
        let completed = match tx.counted_drain.take() {
            Some((kind, at)) if kind == action => at,
            Some(_) => {
                tx.failed = true;
                return false;
            }
            None => now,
        };
        if completed >= tx.deadline_continuous {
            tx.failed = true;
            return false;
        }
        tx.started = true;
        self.counters.physical += 1;
        match action {
            Action::Probe => {
                if tx.probes_completed >= 2 {
                    tx.failed = true;
                    return false;
                }
                tx.probe_frozen = true;
                if tx.probe_completed_at.is_none() {
                    tx.probe_completed_at = Some(completed);
                }
                tx.probes_completed += 1;
                self.release_early_offer(now);
                false
            }
            Action::Fragment(index) if index == tx.next => {
                tx.next += 1;
                usize::from(tx.next) == fragments(tx.length)
            }
            Action::Legacy => {
                self.counters.legacy += 1;
                true
            }
            _ => {
                tx.failed = true;
                false
            }
        }
    }
    pub fn note_counted_drain(&mut self, owner: OwnerId, action: Action, completed_at: u64) {
        if let Some(tx) = self.tx.as_mut().filter(|t| t.owner == owner) {
            tx.counted_drain = Some((action, completed_at));
        }
    }
    pub fn note_accepted_prefix(&mut self, owner: OwnerId, accepted: usize, action: Action) {
        if accepted > 0
            && let Some(tx) = self.tx.as_mut().filter(|t| t.owner == owner)
        {
            tx.started = true;
            if action == Action::Probe {
                tx.probe_frozen = true;
            }
        }
    }
    pub fn retire(&mut self, owner: OwnerId) {
        if self.owns(owner) {
            self.tx = None;
        }
    }
    pub fn reserved_bytes(&self) -> usize {
        let tx = if self.tx.is_some() {
            std::mem::size_of::<Tx>()
        } else {
            0
        };
        // Reserve simultaneous TX body/wrapped UART copy and RX OFFER reply/
        // wrapped copy. Completed data moves from RX into the inbox; it is
        // never cloned. This reservation remains inside the shared byte cap.
        std::mem::size_of::<Self>()
            + 4 * QUANTUM
            + self.rx.capacity() * std::mem::size_of::<Rx>()
            + self.nonces.recent.capacity() * std::mem::size_of::<Nonce>()
            + tx
            + self
                .rx
                .iter()
                .map(|r| r.data.capacity() + r.offer.capacity())
                .sum::<usize>()
    }
    pub fn rx_slots(&self) -> usize {
        self.rx.len()
    }
    /// Only an internally generated OFFER for a live, unused reservation owns
    /// this ordinary-service tag. This grants no application authority.
    pub fn offer_is_live(&self, body: &[u8], c: Context) -> bool {
        let Some(now) = c.continuous_ms else {
            return false;
        };
        c.peer_fresh
            && self.last.is_none_or(|(mesh, continuous, session)| {
                c.mesh_ms >= mesh
                    && now >= continuous
                    && session == c.session
                    && now
                        .saturating_sub(continuous)
                        .abs_diff(c.mesh_ms.saturating_sub(mesh))
                        <= 250
            })
            && self.rx.iter().any(|r| {
                Some(r.session) == c.session
                    && !r.started
                    && r.offer_completions < 2
                    && now < r.expires
                    && now < r.unused_expires
                    && r.offer == body
            })
    }
    pub fn offer_pending(&mut self, body: &[u8], pending: bool) {
        if let Some(rx) = self.rx.iter_mut().find(|r| r.offer == body) {
            rx.offer_pending = pending;
        }
    }
    pub fn offer_completed(&mut self, body: &[u8]) {
        if let Some(rx) = self.rx.iter_mut().find(|r| r.offer == body) {
            rx.offer_pending = false;
            rx.offer_completions = rx.offer_completions.saturating_add(1).min(2);
        }
    }
    pub fn diagnostics(&self) -> serde_json::Value {
        serde_json::json!({"enabled":true,"settings_only":true,"maximum_uart_bytes":QUANTUM,
            "rx_reservations":self.rx_slots(),"reserved_bytes":self.reserved_bytes(),
            "rejected":self.counters.rejected,"expired":self.counters.expired,
            "completed":self.counters.completed,"physical_frames":self.counters.physical,
            "legacy_fallbacks":self.counters.legacy})
    }
    pub fn incoming(
        &mut self,
        body: &[u8],
        c: Context,
        inbox_slots: usize,
        free_bytes: usize,
    ) -> Incoming {
        if !self.observe(c) {
            return Incoming::default();
        }

        match body.first().copied() {
            Some(PROBE) => self.probe(body, c, inbox_slots, free_bytes),
            Some(OFFER) => {
                self.offer(body, c);
                Incoming::default()
            }
            Some(FRAGMENT) => self.fragment(body, c),
            _ => {
                self.counters.rejected += 1;
                Incoming::default()
            }
        }
    }
    fn probe(&mut self, b: &[u8], c: Context, inbox_slots: usize, free_bytes: usize) -> Incoming {
        let expected_origin = SETTINGS_KIND | if self.local_primary { 0x80 } else { 0 };
        if b.len() != 47 || b[1] != expected_origin || b[44] != QUANTUM as u8 {
            self.counters.rejected += 1;
            return Incoming::default();
        }
        let session = u32_at(b, 2).unwrap();
        let sequence = u32_at(b, 6).unwrap();
        let sender = nonce_at(b, 10).unwrap();
        let length = usize::from(u16_at(b, 26).unwrap());
        let hash: Hash = b[28..44].try_into().unwrap();
        let remaining = u64::from(u16_at(b, 45).unwrap());
        if Some(session) != c.session
            || c.sequence.wrapping_sub(sequence) > 4
            || sender == [0; 16]
            || length + OUTER <= QUANTUM
            || length > MAX_INNER
            || remaining == 0
        {
            self.counters.rejected += 1;
            return Incoming::default();
        }
        if let Some(old) = self
            .rx
            .iter()
            .find(|r| r.session == session && r.sender == sender)
        {
            if old.hash == hash && old.length == length && old.sequence == sequence {
                return Incoming {
                    reply: (!old.offer_pending && !old.started && old.offer_completions < 2)
                        .then(|| old.offer.clone()),
                    complete: None,
                };
            }
            self.counters.rejected += 1;
            return Incoming::default();
        }
        let needed = length + 45;
        if inbox_slots + self.rx.len() >= 4 || needed > free_bytes {
            self.counters.rejected += 1;
            return Incoming::default();
        }
        let Some(receiver) = self.nonces.next(session) else {
            return Incoming::default();
        };
        let now = c.continuous_ms.unwrap();
        let lifetime = remaining.min(RX_MS);
        let mut offer = Vec::with_capacity(45);
        offer.extend([OFFER, b[1]]);
        offer.extend(session.to_le_bytes());
        offer.extend(sequence.to_le_bytes());
        offer.extend(sender);
        offer.extend(receiver);
        offer.push(QUANTUM as u8);
        offer.extend((length as u16).to_le_bytes());
        self.rx.push(Rx {
            session,
            sequence,
            sender,
            receiver,
            hash,
            length,
            expires: now.saturating_add(lifetime),
            unused_expires: now.saturating_add(UNUSED_MS.min(lifetime)),
            started: false,
            offer_pending: false,
            offer_completions: 0,
            bitmap: 0,
            data: vec![0; length],
            offer: offer.clone(),
        });
        Incoming {
            reply: Some(offer),
            complete: None,
        }
    }
    fn offer(&mut self, b: &[u8], c: Context) {
        let expected_origin = SETTINGS_KIND | if self.local_primary { 0 } else { 0x80 };
        if b.len() != 45 || b[1] != expected_origin || b[42] != QUANTUM as u8 {
            self.counters.rejected += 1;
            return;
        }
        let session = u32_at(b, 2).unwrap();
        let sequence = u32_at(b, 6).unwrap();
        let nonce = nonce_at(b, 10).unwrap();
        let receiver = nonce_at(b, 26).unwrap();
        let length = usize::from(u16_at(b, 43).unwrap());
        let Some(tx) = self.tx.as_mut() else {
            return;
        };
        let now = c.continuous_ms.unwrap();
        if tx.failed
            || tx.legacy
            || Some(session) != c.session
            || tx.session != session
            || tx.sequence != sequence
            || tx.nonce != nonce
            || tx.length != length
            || receiver == [0; 16]
            || now >= tx.deadline_continuous
            || tx
                .probe_completed_at
                .is_some_and(|at| now >= at.saturating_add(PROBE_MS))
        {
            self.counters.rejected += 1;
            return;
        }
        if tx.receiver.is_some_and(|old| old != receiver)
            || tx.early_offer.is_some_and(|(old, _)| old != receiver)
        {
            self.counters.rejected += 1;
            return;
        }
        if tx.probe_completed_at.is_none_or(|at| now < at) {
            // One bounded candidate, never support/fragment admission before
            // our own complete counted write AND physical-drain/model fence.
            if tx.early_offer.is_none() {
                tx.early_offer = Some((receiver, now));
            }
        } else {
            tx.receiver = Some(receiver);
        }
    }
    fn fragment(&mut self, b: &[u8], c: Context) -> Incoming {
        if !(FRAGMENT_HEADER + 1..=QUANTUM - OUTER).contains(&b.len()) {
            self.counters.rejected += 1;
            return Incoming::default();
        }
        let receiver = nonce_at(b, 1).unwrap();
        let index = usize::from(b[17]);
        let Some(position) = self
            .rx
            .iter()
            .position(|r| r.receiver == receiver && Some(r.session) == c.session)
        else {
            self.counters.rejected += 1;
            return Incoming::default();
        };
        let rx = &mut self.rx[position];
        let count = fragments(rx.length);
        let offset = index * DATA;
        let expected = (rx.length.saturating_sub(offset)).min(DATA);
        if index >= count || b.len() != FRAGMENT_HEADER + expected {
            self.counters.rejected += 1;
            return Incoming::default();
        }
        let bit = 1u64 << index;
        if rx.bitmap & bit != 0 {
            if rx.data[offset..offset + expected] != b[FRAGMENT_HEADER..] {
                self.rx.remove(position);
                self.counters.rejected += 1;
            }
            return Incoming::default();
        }
        rx.started = true;
        rx.data[offset..offset + expected].copy_from_slice(&b[FRAGMENT_HEADER..]);
        rx.bitmap |= bit;
        if rx.bitmap != (1u64 << count) - 1 {
            return Incoming::default();
        }
        let rx = self.rx.remove(position);
        if hash(&rx.data) != rx.hash {
            self.counters.rejected += 1;
            return Incoming::default();
        }
        self.counters.completed += 1;
        Incoming {
            reply: None,
            complete: Some(rx.data),
        }
    }
}

#[cfg(test)]
#[path = "settings_framing/tests.rs"]
mod tests;

#[cfg(test)]
#[allow(dead_code)]
struct OldRxLayout {
    session: u32,
    sequence: u32,
    sender: Nonce,
    receiver: Nonce,
    hash: Hash,
    length: usize,
    expires: u64,
    unused_expires: u64,
    started: bool,
    bitmap: u64,
    data: Vec<u8>,
    offer: Vec<u8>,
}

#[cfg(test)]
pub(super) fn reservation_layout_sizes() -> (usize, usize) {
    (
        std::mem::size_of::<Rx>(),
        std::mem::size_of::<OldRxLayout>(),
    )
}
#[cfg(test)]
pub(super) fn offer_reservation_snapshot(state: &State) -> Vec<(u64, u64, bool, bool, u8)> {
    state
        .rx
        .iter()
        .map(|r| {
            (
                r.expires,
                r.unused_expires,
                r.offer_pending,
                r.started,
                r.offer_completions,
            )
        })
        .collect()
}

#[cfg(test)]
mod sender_deadline_regression {
    use super::*;
    fn context(mesh: u64, epoch: u64) -> Context {
        Context {
            mesh_ms: mesh,
            continuous_ms: Some(epoch + mesh),
            session: Some(42),
            sequence: 0,
            peer_fresh: true,
        }
    }
    #[test]
    fn receiver_two_second_reservation_never_extends_sender_paid_probe_750ms() {
        let mut sender = State::new(true);
        let mut receiver = State::new(false);
        let data = vec![42; 363];
        let owner = OwnerId::of(&data);
        assert_eq!(
            sender.admit(&data, owner, 0, 5000, context(0, 1_000_000), 600, 1400),
            Admission::Fragmented
        );
        let probe = sender
            .physical(&data, owner, context(0, 1_000_000))
            .unwrap();
        sender.note_accepted_prefix(owner, 59, Action::Probe);
        sender.note_counted_drain(owner, Action::Probe, 1_000_000);
        sender.complete_physical(owner, Action::Probe, true, context(0, 1_000_000));
        let offer = receiver
            .incoming(&probe.body, context(10, 9_000_000), 0, 60000)
            .reply
            .unwrap();
        assert!(
            receiver.offer_is_live(&offer, context(750, 9_000_000)),
            "receiver context is still locally live"
        );
        sender.incoming(&offer, context(750, 1_000_000), 0, 60000);
        assert!(sender.tx.as_ref().unwrap().receiver.is_none());
        assert_eq!(
            sender.tx.as_ref().unwrap().probe_completed_at,
            Some(1_000_000)
        );
        assert_eq!(sender.tx.as_ref().unwrap().deadline_continuous, 1_005_000);
        assert_eq!(
            sender
                .physical(&data, owner, context(750, 1_000_000))
                .unwrap()
                .action,
            Action::Legacy
        );
        sender.incoming(&offer, context(751, 1_000_000), 0, 60000);
        assert!(
            sender.tx.as_ref().unwrap().receiver.is_none(),
            "late OFFER cannot resurrect negotiated support"
        );
        assert!(sender.tx.as_ref().unwrap().legacy);
    }
}
