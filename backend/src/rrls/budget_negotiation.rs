//! Context-bound recovery budget negotiation used by Mesh and UART admission.
//! All returned frames must use ordinary charged admission; no air-credit API.
//! Existing HEALTH/READY payloads and readiness leases remain unchanged.
const KIND: u8 = 13;
const RF_KIND: u8 = 14;
/// CRC-form RR markers of the two kinds (super::encode's layout, built in place).
const MARKER: u8 = super::RR_CRC_BASE + KIND;
const RF_MARKER: u8 = super::RR_CRC_BASE + RF_KIND;
const LEASE_MS: u64 = 2_000;
/// Primary without any observed RRLS: after this long on the direct path with
/// no relay budget message, use the confirmed-direct share. Much longer than
/// LEASE_MS, so a relay that once held the high share has already dropped it.
pub(crate) const NO_RELAY_DIRECT_MS: u64 = 30_000;
const OFFER_HISTORY: usize = 3;
const RETRY_MS: u64 = 1_000;
const MAX_RETRY_MS: u64 = 8_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Nonce([u8; 16]);
impl Nonce {
    pub(crate) fn new(bytes: [u8; 16]) -> Option<Self> {
        bytes.iter().any(|b| *b != 0).then_some(Self(bytes))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Profile {
    pub(crate) baud: u32,
    pub(crate) usable_bps: u32,
    pub(crate) rf_share: u8,
    pub(crate) overhead: u16,
    pub(crate) burst_ms: u16,
    pub(crate) gap_ms: u16,
    pub(crate) flags: u8,
}
impl Profile {
    #[cfg(test)]
    pub(crate) const MATCHED: Self = Self {
        baud: 115_200,
        usable_bps: 32_000,
        rf_share: 35,
        overhead: 16,
        burst_ms: 100,
        gap_ms: 55,
        flags: 0,
    };
    /// The shipped profile's tuple (backend/comms/rfd-profile.json).
    #[cfg(test)]
    pub(crate) fn shipped() -> Self {
        crate::comms::rfd_profile::Profile::parse(include_bytes!("../../comms/rfd-profile.json"))
            .unwrap()
            .recovery_budget_tuple()
            .unwrap()
    }
    pub(crate) fn valid(self) -> bool {
        self.baud > 0
            && self.baud <= 2_000_000
            && (1200..=1_000_000).contains(&self.usable_bps)
            && (1..=100).contains(&self.rf_share)
            && self.overhead <= 256
            && (1..=500).contains(&self.burst_ms)
            && (1..=1000).contains(&self.gap_ms)
            && self.flags & !Self::TURN_CADENCE == 0
    }
    pub(crate) fn matches(self, expected: Self) -> bool {
        self == expected && self.valid()
    }
    /// Flags bit 3: the link takes air turns (profile transport.turn_period_ms).
    /// Bits 0-2 are RF's flow control, LoRa scheduler and UART format mismatch,
    /// each of which still disqualifies the tuple.
    pub(crate) const TURN_CADENCE: u8 = 8;
    /// Why `self` (a peer's tuple) does not match `expected`, for the log;
    /// None when it matches.
    pub(crate) fn mismatch_reason(self, expected: Self) -> Option<String> {
        if self.matches(expected) {
            return None;
        }
        if !self.valid() {
            return Some(format!(
                "peer tuple is invalid or uses unknown flags 0x{:02x}",
                self.flags
            ));
        }
        let peer_turns = self.flags & Self::TURN_CADENCE != 0;
        let own_turns = expected.flags & Self::TURN_CADENCE != 0;
        if peer_turns != own_turns
            && (Self {
                flags: expected.flags,
                ..self
            }) == expected
        {
            return Some(if own_turns {
                "peer does not declare the air turn cadence (flags bit 3): its firmware or profile predates turn-taking; ship GS, RRLS and RF together".into()
            } else {
                "peer declares the air turn cadence (flags bit 3) and this station does not: ship GS, RRLS and RF together".into()
            });
        }
        Some(format!(
            "peer tuple {self:?} differs from expected {expected:?}"
        ))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shares {
    primary_direct: u8,
    primary_fallback: u8,
    relay_base: u8,
    relay_high: u8,
}
impl Shares {
    pub(crate) const CANDIDATE: Self = Self {
        primary_direct: 25,
        primary_fallback: 15,
        relay_base: 35,
        relay_high: 50,
    };
    pub(crate) fn valid(self, profile: Profile) -> bool {
        // RF share 100: the profile does not partition the air. The modem
        // arbitrates it and every host charges the air it hears from the
        // others to its own pacing, so the shares only bound relay service.
        if profile.rf_share == 100 {
            return profile.valid()
                && self.primary_fallback <= self.primary_direct
                && self.relay_base <= self.relay_high
                && u16::from(self.primary_direct) + u16::from(self.relay_high) <= 100;
        }
        // Legacy RF40 cannot expand; old healthy25+RF40+base35 remains bounded.
        profile.valid()
            && u16::from(self.primary_direct) + 40 + u16::from(self.relay_base) <= 100
            && u16::from(self.primary_fallback)
                + u16::from(profile.rf_share)
                + u16::from(self.relay_high)
                <= 100
            && u16::from(self.primary_direct)
                + u16::from(profile.rf_share)
                + u16::from(self.relay_base)
                <= 100
            && self.primary_fallback <= self.primary_direct
            && self.relay_base <= self.relay_high
    }
}
pub(crate) fn newer(a: u32, b: u32) -> bool {
    let delta = a.wrapping_sub(b);
    delta != 0 && delta <= i32::MAX as u32
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Health {
    pub(crate) seq: u32,
    pub(crate) direct: bool,
}
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct History {
    entries: [Option<Health>; 4],
    next: usize,
    latest: Option<Health>,
    last_false: Option<u32>,
    phase_start: Option<u32>,
}
impl History {
    pub(crate) fn add(&mut self, health: Health) -> bool {
        if self.latest.is_some_and(|old| !newer(health.seq, old.seq)) {
            return false;
        }
        if self.latest.is_none_or(|old| old.direct != health.direct) {
            self.phase_start = Some(health.seq);
        }
        self.entries[self.next] = Some(health);
        self.next = (self.next + 1) % 4;
        self.latest = Some(health);
        if !health.direct {
            self.last_false = Some(health.seq);
        }
        true
    }
    pub(crate) fn has(&self, seq: u32, direct: bool) -> bool {
        self.entries.contains(&Some(Health { seq, direct }))
    }
    pub(crate) fn belongs(&self, seq: u32, direct: bool) -> bool {
        self.current(direct)
            && self
                .phase_start
                .is_some_and(|start| seq == start || newer(seq, start))
            && self
                .latest
                .is_some_and(|latest| self.has(seq, direct) || newer(latest.seq, seq))
    }
    pub(crate) fn current(&self, direct: bool) -> bool {
        self.latest.is_some_and(|h| h.direct == direct)
    }
    pub(crate) fn after_false(&self, seq: u32) -> bool {
        self.last_false.is_none_or(|old| newer(seq, old))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Context {
    pub(crate) session: u32,
    pub(crate) seq: u32,
    pub(crate) nonce: Nonce,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Message {
    Offer {
        context: Context,
        rf_reply: [u8; 39],
    },
    Grant(Context),
    HighAck(Context),
    Revoke(Context),
    BaseAck {
        revoke: Context,
        relay_nonce: Nonce,
    },
}
impl Message {
    fn context(self) -> Context {
        match self {
            Self::Offer { context, .. } => context,
            Self::Grant(c) | Self::HighAck(c) | Self::Revoke(c) => c,
            Self::BaseAck { revoke, .. } => revoke,
        }
    }
}
#[derive(Clone, Copy)]
pub(crate) struct Frame {
    bytes: [u8; 70],
    len: usize,
}
impl Frame {
    pub(crate) fn wire(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}
pub(crate) fn crc(bytes: &[u8]) -> u32 {
    let mut c = u32::MAX;
    for b in bytes {
        c ^= u32::from(*b);
        for _ in 0..8 {
            c = (c >> 1) ^ (0xedb8_8320u32.wrapping_mul(c & 1));
        }
    }
    !c
}
pub(crate) fn u32le(b: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(b.try_into().ok()?))
}
pub(crate) fn u16le(b: &[u8]) -> Option<u16> {
    Some(u16::from_le_bytes(b.try_into().ok()?))
}
pub(crate) fn rf_query(nonce: Nonce) -> [u8; 23] {
    let mut b = [0; 23];
    b[..3].copy_from_slice(&[RF_MARKER, 1, 0]);
    b[3..19].copy_from_slice(&nonce.0);
    let checksum = crc(&b[..19]);
    b[19..].copy_from_slice(&checksum.to_le_bytes());
    b
}
/// A tuple mismatch disables the negotiated relay budget (the conservative
/// role share applies); say why, once per distinct reason.
pub(crate) fn log_profile_mismatch(reason: &str) {
    static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_deref() != Some(reason) {
        log::warn!(
            "RF recovery profile does not match this station's; using the conservative relay share: {reason}"
        );
        *last = Some(reason.to_string());
    }
}
pub(crate) fn rf_profile(reply: &[u8; 39], nonce: Nonce) -> Option<Profile> {
    if reply[..3] != [RF_MARKER, 1, 1]
        || reply[3..19] != nonce.0
        || crc(&reply[..35]) != u32le(&reply[35..])?
    {
        return None;
    }
    let p = Profile {
        baud: u32le(&reply[19..23])?,
        usable_bps: u32le(&reply[23..27])?,
        rf_share: reply[27],
        overhead: u16le(&reply[28..30])?,
        burst_ms: u16le(&reply[30..32])?,
        gap_ms: u16le(&reply[32..34])?,
        flags: reply[34],
    };
    (p.baud != 0
        && p.baud <= 2_000_000
        && (1200..=1_000_000).contains(&p.usable_bps)
        && (1..=100).contains(&p.rf_share)
        && p.overhead <= 256
        && (1..=500).contains(&p.burst_ms)
        && (1..=1000).contains(&p.gap_ms)
        && p.flags & !15 == 0)
        .then_some(p)
}
pub(crate) fn encode(message: Message) -> Frame {
    let c = message.context();
    let mut f = Frame {
        bytes: [0; 70],
        len: 31,
    };
    let tag = match message {
        Message::Offer { .. } => 0,
        Message::Grant(_) => 1,
        Message::HighAck(_) => 2,
        Message::Revoke(_) => 3,
        Message::BaseAck { .. } => 4,
    };
    f.bytes[..3].copy_from_slice(&[MARKER, 1, tag]);
    f.bytes[3..7].copy_from_slice(&c.session.to_le_bytes());
    f.bytes[7..11].copy_from_slice(&c.seq.to_le_bytes());
    f.bytes[11..27].copy_from_slice(&c.nonce.0);
    match message {
        Message::Offer { rf_reply, .. } => {
            f.bytes[27..66].copy_from_slice(&rf_reply);
            f.len = 70;
        }
        Message::BaseAck { relay_nonce, .. } => {
            f.bytes[27..43].copy_from_slice(&relay_nonce.0);
            f.len = 47;
        }
        _ => {}
    }
    let checksum = crc(&f.bytes[..f.len - 4]);
    f.bytes[f.len - 4..f.len].copy_from_slice(&checksum.to_le_bytes());
    f
}
pub(crate) fn decode(bytes: &[u8]) -> Option<Message> {
    if bytes.len() < 31
        || bytes[..2] != [MARKER, 1]
        || crc(&bytes[..bytes.len() - 4]) != u32le(&bytes[bytes.len() - 4..])?
    {
        return None;
    }
    let c = Context {
        session: u32le(&bytes[3..7])?,
        seq: u32le(&bytes[7..11])?,
        nonce: Nonce::new(bytes[11..27].try_into().ok()?)?,
    };
    match (bytes[2], bytes.len()) {
        (0, 70) => {
            let reply = bytes[27..66].try_into().ok()?;
            rf_profile(&reply, c.nonce)?;
            Some(Message::Offer {
                context: c,
                rf_reply: reply,
            })
        }
        (1, 31) => Some(Message::Grant(c)),
        (2, 31) => Some(Message::HighAck(c)),
        (3, 31) => Some(Message::Revoke(c)),
        (4, 47) => Some(Message::BaseAck {
            revoke: c,
            relay_nonce: Nonce::new(bytes[27..43].try_into().ok()?)?,
        }),
        _ => None,
    }
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Retry {
    attempts: u8,
    due: u64,
}
impl Retry {
    pub(crate) fn ready(self, now: u64) -> bool {
        now >= self.due
    }
    // Call only for an actual FULL successfully drained physical write. Busy,
    // partial/error/no-op never complete a proof, grant airtime or renew a lease.
    pub(crate) fn committed(&mut self, now: u64) {
        let delay = RETRY_MS
            .saturating_mul(1u64 << self.attempts.min(3))
            .min(MAX_RETRY_MS);
        self.attempts = self.attempts.saturating_add(1);
        self.due = now.saturating_add(delay);
    }
}
pub(crate) struct Primary {
    session: u32,
    shares: Shares,
    expected: Profile,
    history: History,
    clock: Option<u64>,
    share: u8,
    revoke: Option<Context>,
    completed_health: Option<(Health, u64)>,
    grant: Option<Context>,
    grant_done: Option<Context>,
    retry: Retry,
    /// Start of the current issued-direct phase, primary clock.
    direct_since: Option<u64>,
    /// Last relay-originated budget message (Offer, HighAck or BaseAck).
    relay_seen: Option<u64>,
}
impl Primary {
    pub(crate) fn new(session: u32, shares: Shares, expected: Profile) -> Option<Self> {
        shares.valid(expected).then_some(Self {
            session,
            shares,
            expected,
            history: History::default(),
            clock: None,
            share: shares.primary_fallback,
            revoke: None,
            completed_health: None,
            grant: None,
            grant_done: None,
            retry: Retry::default(),
            direct_since: None,
            relay_seen: None,
        })
    }
    /// No RRLS has been heard and the direct path has held long enough that
    /// any relay is at its base share: direct share fits without a handshake.
    fn alone(&self, now: u64) -> bool {
        let aged = |at: u64| now >= at && now - at >= NO_RELAY_DIRECT_MS;
        self.history.current(true)
            && self.grant.is_none()
            && self.direct_since.is_some_and(aged)
            && self.relay_seen.is_none_or(aged)
    }
    fn effective_share(&self, now: u64) -> u8 {
        if self.alone(now) {
            self.shares.primary_direct
        } else {
            self.share
        }
    }
    pub(crate) fn time(&mut self, now: u64) -> bool {
        if self.clock.is_some_and(|old| now < old) {
            self.history = History::default();
            self.direct_since = None;
            self.relay_seen = None;
            self.share = self.shares.primary_fallback;
            self.revoke = None;
            self.completed_health = None;
            self.grant = None;
            self.grant_done = None;
            self.retry = Retry::default();
            self.clock = Some(now);
            return false;
        }
        self.clock = Some(now);
        true
    }
    pub(crate) fn health_issued(&mut self, health: Health, now: u64) -> bool {
        if !self.time(now) {
            return false;
        }
        let previous_direct = self.history.current(true);
        if !self.history.add(health) {
            return false;
        }
        if !health.direct {
            self.direct_since = None;
        } else if !previous_direct {
            self.direct_since = Some(now);
        }
        if !health.direct {
            self.share = self.shares.primary_fallback;
            self.revoke = None;
            self.completed_health = None;
            if previous_direct {
                self.grant_done = None;
            }
        } else {
            self.grant = None;
        }
        true
    }
    fn full_health_written(&mut self, session: u32, health: Health, now: u64) {
        if !self.time(now)
            || session != self.session
            || !health.direct
            || !self.history.belongs(health.seq, true)
            || !self.history.after_false(health.seq)
        {
            return;
        }
        if self
            .completed_health
            .is_none_or(|(old, _)| newer(health.seq, old.seq))
        {
            self.completed_health = Some((health, now));
        }
    }
    fn completed_revoke_reference(&self, owned: Context, now: u64) -> Option<Context> {
        if !self.owns_revoke(owned) {
            return None;
        }
        let (health, at) = self.completed_health?;
        if now < at || now.saturating_sub(at) >= LEASE_MS {
            return None;
        }
        let context = Context {
            seq: health.seq,
            ..owned
        };
        self.owns_revoke(context).then_some(context)
    }
    pub(crate) fn start_revoke(&mut self, challenge: Nonce, now: u64) -> Option<Message> {
        if !self.time(now)
            || !self.history.current(true)
            || self.share == self.shares.primary_direct
        {
            return None;
        }
        if self.revoke.is_some() {
            return self.retry_message(now);
        }
        let seq = self.history.latest?.seq;
        if !self.history.after_false(seq) {
            return None;
        }
        self.share = self.shares.primary_fallback;
        let context = Context {
            session: self.session,
            seq,
            nonce: challenge,
        };
        self.revoke = Some(context);
        self.grant = None;
        self.retry = Retry::default();
        Some(Message::Revoke(context))
    }
    // One challenge owns the uninterrupted issued-true phase, including delayed
    // replies to an earlier retry. Refreshing its wire seq never renews authority.
    fn owns_revoke(&self, context: Context) -> bool {
        self.revoke.is_some_and(|owned| {
            context.session == self.session
                && context.session == owned.session
                && context.nonce == owned.nonce
                && (context.seq == owned.seq || newer(context.seq, owned.seq))
                && self.history.belongs(context.seq, true)
                && self.history.after_false(context.seq)
        })
    }
    pub(crate) fn incoming(&mut self, message: Message, now: u64) -> Option<Message> {
        if !self.time(now) {
            return None;
        }
        if matches!(
            message,
            Message::Offer { .. } | Message::HighAck(_) | Message::BaseAck { .. }
        ) {
            // Any RRLS on air: back to the negotiated share and handshake.
            self.relay_seen = Some(now);
        }
        match message {
            Message::Offer { context, rf_reply }
                if context.session == self.session
                    && self.history.current(false)
                    && self.history.belongs(context.seq, false)
                    && self.grant_done != Some(context)
                    && rf_profile(&rf_reply, context.nonce)?.matches(self.expected) =>
            {
                self.share = self.shares.primary_fallback;
                self.revoke = None;
                if self.grant != Some(context) {
                    self.grant = Some(context);
                    self.retry = Retry::default();
                }
                self.retry.ready(now).then_some(Message::Grant(context))
            }
            Message::HighAck(context)
                if self.grant == Some(context) && self.history.current(false) =>
            {
                self.share = self.shares.primary_fallback;
                self.grant_done = Some(context);
                self.grant = None;
                None
            }
            Message::BaseAck { revoke, .. } if self.owns_revoke(revoke) => {
                self.share = self.shares.primary_direct;
                self.revoke = None;
                self.grant = None;
                None
            }
            _ => None,
        }
    }
    pub(crate) fn share(&mut self, now: u64) -> u8 {
        self.time(now);
        self.effective_share(now)
    }
    pub(crate) fn retry_message(&mut self, now: u64) -> Option<Message> {
        if !self.time(now) || !self.retry.ready(now) {
            return None;
        }
        self.revoke
            .filter(|_| self.history.current(true))
            .and_then(|owned| {
                self.history.latest.map(|health| {
                    Message::Revoke(Context {
                        seq: health.seq,
                        ..owned
                    })
                })
            })
            .or_else(|| self.grant.map(Message::Grant))
    }
    pub(crate) fn committed(&mut self, message: Message, now: u64, full_drained: bool) {
        if !self.time(now) || !full_drained {
            return;
        }
        if matches!(message,Message::Revoke(c)if self.owns_revoke(c))
            || matches!(message,Message::Grant(c)if self.grant==Some(c))
        {
            self.retry.committed(now);
        }
    }
}
pub(crate) struct Relay {
    shares: Shares,
    expected: Profile,
    nonce: Nonce,
    nonce_live: bool,
    session: Option<u32>,
    history: History,
    last_health: Option<u64>,
    clock: Option<u64>,
    rf_reply: Option<[u8; 39]>,
    high: bool,
    offered: Option<Context>,
    grant: Option<Context>,
    revoke: Option<Context>,
    base_ack: Option<Message>,
    response_pending: bool,
    retry: Retry,
    response_retry: Retry,
    query_retry: Retry,
    offered_seqs: [Option<u32>; 3],
}
impl Relay {
    pub(crate) fn new(nonce: Nonce, shares: Shares, expected: Profile) -> Option<Self> {
        shares.valid(expected).then_some(Self {
            shares,
            expected,
            nonce,
            nonce_live: true,
            session: None,
            history: History::default(),
            last_health: None,
            clock: None,
            rf_reply: None,
            high: false,
            offered: None,
            grant: None,
            revoke: None,
            base_ack: None,
            response_pending: false,
            retry: Retry::default(),
            response_retry: Retry::default(),
            query_retry: Retry::default(),
            offered_seqs: [None; 3],
        })
    }
    // Fresh entropy is injected by the owner (SystemRandom), never inferred from
    // clock/session. Repeated/zero nonce fails closed with no expansion enabled.
    pub(crate) fn rotate(&mut self, next: Nonce) -> bool {
        self.high = false;
        self.rf_reply = None;
        self.offered = None;
        self.grant = None;
        self.revoke = None;
        self.base_ack = None;
        self.response_pending = false;
        self.retry = Retry::default();
        self.response_retry = Retry::default();
        self.query_retry = Retry::default();
        self.offered_seqs = [None; 3];
        self.nonce_live = next != self.nonce;
        if !self.nonce_live {
            return false;
        }
        self.nonce = next;
        true
    }
    pub(crate) fn time(&mut self, now: u64, next: Nonce) -> bool {
        let reset = self.clock.is_some_and(|old| now < old)
            || self
                .last_health
                .is_some_and(|last| now.saturating_sub(last) >= LEASE_MS);
        self.clock = Some(now);
        if reset {
            self.rotate(next);
            self.session = None;
            self.history = History::default();
            self.last_health = None;
            return false;
        }
        true
    }
    pub(crate) fn health(&mut self, session: u32, health: Health, now: u64, next: Nonce) -> bool {
        let reset = !self.time(now, next);
        if self.session != Some(session) {
            if (!reset || !self.nonce_live) && !self.rotate(next) {
                return false;
            }
            self.session = Some(session);
            self.history = History::default();
        }
        let previous_fallback = self.history.current(false);
        let previous_direct = self.history.current(true);
        if !self.history.add(health) {
            return false;
        }
        self.last_health = Some(now);
        if health.direct && previous_fallback && !self.rotate(next) {
            return false;
        }
        if health.direct {
            self.high = false;
            self.offered = None;
            self.grant = None;
        }
        if !health.direct && previous_direct {
            self.revoke = None;
            self.base_ack = None;
            self.response_pending = false;
            self.response_retry = Retry::default();
            self.retry = Retry::default();
            self.query_retry = Retry::default();
        }
        true
    }
    pub(crate) fn profile_observed(&mut self, reply: [u8; 39]) -> Option<Profile> {
        if !self.nonce_live {
            return None;
        }
        let profile = rf_profile(&reply, self.nonce)?;
        self.rf_reply = Some(reply);
        if let Some(reason) = profile.mismatch_reason(self.expected) {
            log_profile_mismatch(&reason);
            self.high = false;
            self.grant = None;
            self.offered = None;
        }
        Some(profile)
    }
    pub(crate) fn share(&mut self, now: u64, next: Nonce) -> u8 {
        self.time(now, next);
        if self.high && self.history.current(false) {
            self.shares.relay_high
        } else {
            self.shares.relay_base
        }
    }
    pub(crate) fn offer(&mut self, now: u64, next: Nonce) -> Option<Message> {
        if !self.time(now, next)
            || !self.nonce_live
            || !self.history.current(false)
            || self.high
            || !self.retry.ready(now)
        {
            return None;
        }
        let context = Context {
            session: self.session?,
            seq: self.history.latest?.seq,
            nonce: self.nonce,
        };
        let reply = self.rf_reply?;
        if !rf_profile(&reply, self.nonce)?.matches(self.expected) {
            return None;
        }
        self.offered = Some(context);
        Some(Message::Offer {
            context,
            rf_reply: reply,
        })
    }
    pub(crate) fn incoming(&mut self, message: Message, now: u64, next: Nonce) -> Option<Message> {
        if !self.time(now, next) {
            return None;
        }
        match message {
            Message::Grant(context)
                if self.nonce_live
                    && Some(context.session) == self.session
                    && context.nonce == self.nonce
                    && self.history.current(false)
                    && self.history.belongs(context.seq, false)
                    && (self.offered_seqs.contains(&Some(context.seq))
                        || self.grant == Some(context))
                    && self.rf_reply.is_some_and(|reply| {
                        rf_profile(&reply, self.nonce).is_some_and(|p| p.matches(self.expected))
                    }) =>
            {
                if !self.high {
                    self.response_retry = Retry::default();
                }
                self.high = true;
                self.grant = Some(context);
                self.offered = None;
                self.base_ack = None;
                if self.response_retry.ready(now) {
                    self.response_pending = true;
                    Some(Message::HighAck(context))
                } else {
                    None
                }
            }
            Message::Revoke(context)
                if Some(context.session) == self.session
                    && self.history.current(true)
                    && self.history.belongs(context.seq, true)
                    && self.history.after_false(context.seq) =>
            {
                // Decrease and rotate before constructing the acknowledgement.
                if self.revoke.is_some_and(|owned| {
                    owned.session == context.session && owned.nonce == context.nonce
                }) {
                    if self.response_retry.ready(now) {
                        self.response_pending = true;
                        return self.base_ack;
                    }
                    return None;
                }
                if !self.rotate(next) {
                    return None;
                }
                let ack = Message::BaseAck {
                    revoke: context,
                    relay_nonce: self.nonce,
                };
                self.revoke = Some(context);
                self.base_ack = Some(ack);
                self.response_pending = true;
                Some(ack)
            }
            _ => None,
        }
    }
    pub(crate) fn pending_response(&mut self, now: u64, next: Nonce) -> Option<Message> {
        if !self.time(now, next) || !self.response_pending || !self.response_retry.ready(now) {
            return None;
        }
        self.base_ack
            .or_else(|| self.grant.filter(|_| self.high).map(Message::HighAck))
    }
    pub(crate) fn profile_query(&mut self, now: u64, next: Nonce) -> Option<[u8; 23]> {
        if !self.time(now, next)
            || !self.nonce_live
            || self.history.latest.is_none()
            || self.rf_reply.is_some()
            || !self.query_retry.ready(now)
        {
            return None;
        }
        Some(rf_query(self.nonce))
    }
    pub(crate) fn query_committed(
        &mut self,
        query: &[u8],
        now: u64,
        next: Nonce,
        full_drained: bool,
    ) {
        if self.time(now, next) && full_drained && query == rf_query(self.nonce) {
            self.query_retry.committed(now);
        }
    }
    pub(crate) fn committed(
        &mut self,
        message: Message,
        now: u64,
        next: Nonce,
        full_drained: bool,
    ) {
        if !self.time(now, next) || !full_drained {
            return;
        }
        if let Message::Offer { context, .. } = message
            && self.offered == Some(context)
        {
            self.offered_seqs[usize::from(self.retry.attempts) % OFFER_HISTORY] = Some(context.seq);
            self.retry.committed(now);
        }
        if matches!(message,Message::HighAck(c)if self.grant==Some(c))
            || self.base_ack == Some(message)
        {
            self.response_pending = false;
            self.response_retry.committed(now);
        }
    }
}

/// One logical pending handshake. The physical owner uses Mesh's existing
/// accounted queue; this state contains only fixed metadata, no hidden Vec.
enum State {
    Primary(Primary),
    Relay(Relay),
}
pub(crate) struct Driver {
    state: State,
    next: Option<Nonce>,
    entropy: fn() -> Option<Nonce>,
}
impl Driver {
    pub(crate) fn new(
        primary: bool,
        session: u32,
        expected: Profile,
        entropy: fn() -> Option<Nonce>,
    ) -> Option<Self> {
        let nonce = entropy()?;
        let next = entropy()?;
        if nonce == next {
            return None;
        }
        let state = if primary {
            State::Primary(Primary::new(session, Shares::CANDIDATE, expected)?)
        } else {
            State::Relay(Relay::new(nonce, Shares::CANDIDATE, expected)?)
        };
        Some(Self {
            state,
            next: Some(next),
            entropy,
        })
    }
    fn renew(&mut self) {
        let Some(next) = self.next else {
            return;
        };
        let consumed = match &self.state {
            State::Primary(p) => p.revoke.is_some_and(|c| c.nonce == next),
            State::Relay(r) => r.nonce == next,
        };
        if consumed {
            self.next = (self.entropy)().filter(|n| *n != next);
        }
    }
    pub(crate) fn health(&mut self, session: u32, seq: u32, direct: bool, now: u64) {
        let Some(next) = self.next else {
            return;
        };
        match &mut self.state {
            State::Primary(p) => {
                p.health_issued(Health { seq, direct }, now);
            }
            State::Relay(r) => {
                r.health(session, Health { seq, direct }, now, next);
            }
        }
        self.renew();
    }
    pub(crate) fn expected(&self) -> Profile {
        match &self.state {
            State::Primary(p) => p.expected,
            State::Relay(r) => r.expected,
        }
    }
    pub(crate) fn fail_closed(&mut self) {
        self.next = None;
        match &mut self.state {
            State::Primary(p) => {
                p.share = p.shares.primary_fallback;
                p.revoke = None;
                p.grant = None;
            }
            State::Relay(r) => {
                r.high = false;
                r.grant = None;
                r.rf_reply = None;
            }
        }
    }
    pub(crate) fn peek_share(&self, now: u64) -> u8 {
        if self.next.is_none() {
            return match self.state {
                State::Primary(_) => 15,
                State::Relay(_) => 35,
            };
        }
        match &self.state {
            State::Primary(p) => {
                if p.clock.is_some_and(|old| now < old) {
                    15
                } else {
                    p.effective_share(now)
                }
            }
            State::Relay(r) => {
                if r.high
                    && r.nonce_live
                    && r.history.current(false)
                    && r.clock.is_none_or(|old| now >= old)
                    && r.last_health
                        .is_some_and(|last| now.saturating_sub(last) < LEASE_MS)
                {
                    r.shares.relay_high
                } else {
                    r.shares.relay_base
                }
            }
        }
    }
    pub(crate) fn share(&mut self, now: u64) -> u8 {
        let Some(next) = self.next else {
            return match self.state {
                State::Primary(_) => 15,
                State::Relay(_) => 35,
            };
        };
        let share = match &mut self.state {
            State::Primary(p) => p.share(now),
            State::Relay(r) => r.share(now, next),
        };
        self.renew();
        share
    }
    pub(crate) fn incoming(&mut self, bytes: &[u8], now: u64) {
        let Some(next) = self.next else {
            return;
        };
        if super::kind_of(bytes) == Some(RF_KIND) {
            if let State::Relay(r) = &mut self.state
                && let Ok(reply) = <&[u8; 39]>::try_from(bytes)
            {
                r.time(now, next);
                r.profile_observed(*reply);
            }
        } else if let Some(message) = decode(bytes) {
            match &mut self.state {
                State::Primary(p) => {
                    p.incoming(message, now);
                }
                State::Relay(r) => {
                    r.incoming(message, now, next);
                }
            }
        }
        self.renew();
    }
    pub(crate) fn prepare(&mut self, now: u64) -> Option<Frame> {
        let next = self.next?;
        let frame = match &mut self.state {
            State::Primary(p) => {
                let message = p.retry_message(now).or_else(|| p.start_revoke(next, now))?;
                encode(message)
            }
            State::Relay(r) => {
                if let Some(message) = r.pending_response(now, next) {
                    encode(message)
                } else if let Some(query) = r.profile_query(now, next) {
                    let mut f = Frame {
                        bytes: [0; 70],
                        len: 23,
                    };
                    f.bytes[..23].copy_from_slice(&query);
                    f
                } else {
                    encode(r.offer(now, next)?)
                }
            }
        };
        self.renew();
        Some(frame)
    }
    pub(crate) fn full_health_written(&mut self, session: u32, seq: u32, direct: bool, now: u64) {
        if let State::Primary(p) = &mut self.state {
            p.full_health_written(session, Health { seq, direct }, now);
        }
    }
    pub(crate) fn refresh_unreserved_revoke(&self, bytes: &[u8], now: u64) -> Option<Frame> {
        let (State::Primary(p), Some(Message::Revoke(context))) = (&self.state, decode(bytes))
        else {
            return None;
        };
        Some(encode(Message::Revoke(
            p.completed_revoke_reference(context, now)?,
        )))
    }
    pub(crate) fn unreserved_revoke_ready(&self, bytes: &[u8], now: u64) -> bool {
        let Some(Message::Revoke(context)) = decode(bytes) else {
            return true;
        };
        matches!(&self.state,State::Primary(p)if p.completed_revoke_reference(context,now)==Some(context))
    }
    pub(crate) fn valid(&mut self, bytes: &[u8], now: u64) -> bool {
        self.share(now);
        if self.next.is_none() {
            return false;
        }
        if super::kind_of(bytes) == Some(RF_KIND) {
            return matches!(&self.state,State::Relay(r)if r.nonce_live && r.history.latest.is_some()&&r.rf_reply.is_none()&&bytes==rf_query(r.nonce));
        }
        let Some(message) = decode(bytes) else {
            return false;
        };
        match (&self.state, message) {
            (State::Primary(p), Message::Grant(c)) => {
                p.grant == Some(c) && p.history.current(false)
            }
            (State::Primary(p), Message::Revoke(c)) => p.owns_revoke(c),
            (State::Relay(r), Message::Offer { context, .. }) => {
                r.offered == Some(context)
                    && r.history.current(false)
                    && r.nonce_live
                    && context.nonce == r.nonce
            }
            (State::Relay(r), Message::HighAck(c)) => {
                r.high && r.grant == Some(c) && r.history.current(false)
            }
            (State::Relay(r), Message::BaseAck { .. }) => {
                r.base_ack == Some(message) && r.history.current(true)
            }
            _ => false,
        }
    }
    pub(crate) fn committed(&mut self, bytes: &[u8], now: u64, full_drained: bool) {
        let Some(next) = self.next else {
            return;
        };
        match &mut self.state {
            State::Primary(p) => {
                if let Some(message) = decode(bytes) {
                    p.committed(message, now, full_drained);
                }
            }
            State::Relay(r) => {
                if super::kind_of(bytes) == Some(RF_KIND) {
                    r.query_committed(bytes, now, next, full_drained);
                } else if let Some(message) = decode(bytes) {
                    r.committed(message, now, next, full_drained);
                }
            }
        }
        self.renew();
    }
}

#[cfg(test)]
mod tests;
