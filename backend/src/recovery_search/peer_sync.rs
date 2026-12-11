//! The recovery search through an RRLS (docs/backend/recovery-search.md,
//! "Through an RRLS").
//!
//! Phones may talk to the RRLS instead of the primary. The primary owns the
//! merged searched area; a paired RRLS keeps a copy of it:
//!
//! - The RRLS stores its own phones' opt-ins, fixes and clears at once (so
//!   they answer and draw as usual) and forwards them to the primary in a
//!   signed `SYNC`: its searchers changed since the last acknowledged change
//!   number, their new fixes (one per user, device and sequence number, so a
//!   repeat changes nothing) and its pending clears. Nothing is lost while
//!   the link is down: the store itself is the buffer (bounded by the
//!   search's own limits), and the next `SYNC` after the link returns
//!   carries everything not yet acknowledged.
//! - The primary checks each forwarded user against its own accounts (the
//!   same `paired_proxy_actor` check relayed commands get), applies what
//!   that user may do and answers with a `DELTA`: its changes after the
//!   RRLS's cursor (session header, target area, searchers, fixes not
//!   forwarded by the RRLS itself, clears), packed into one small frame and
//!   continued in the next exchange. The RRLS mirrors them, so its
//!   `searched_area` (pushed over its `/ws`) is the primary's.
//! - With the primary unreachable (or in a takeover) the RRLS carries on with
//!   its own copy: uploads, opt-ins and clears keep working there, and a
//!   search can be started at the RRLS. While it follows a live primary
//!   search it refuses start, stop and settings (they belong to the primary).
//!
//! Only paired stations take part (the installation's signing key, the
//! current primary HEALTH session and a fresh nonce per exchange); an
//! unpaired RRLS keeps a local search only.
use super::clear::{self, Scope};
use super::*;
use wire::{DeltaBody, Fix, Group, Header, Meta, SyncBody, WireClear};

pub(crate) mod runtime;
pub(crate) mod wire;

/// The RRLS counts as linked this long after its last applied `DELTA`.
const LINK_FRESH: Duration = Duration::from_secs(30);
/// Forwarded clear ids the primary remembers (a repeat applies once).
const APPLIED_MAX: usize = 64;

/// What an RRLS has mirrored from and forwarded to the primary (saved with
/// the session).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PeerState {
    /// Primary change number mirrored up to.
    pub cursor: u64,
    /// Own change number the primary has acknowledged.
    pub forwarded: u64,
    /// Clears waiting for the primary (oldest first).
    pub pending_clears: Vec<PendingClear>,
    /// The session is the primary's.
    pub following: bool,
    /// Ask the primary for everything again.
    pub resync: bool,
}

impl PeerState {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct PendingClear {
    pub id: u64,
    pub scope: Scope,
    pub before_ms: i64,
    pub at_ms: i64,
    pub by: String,
}

/// In-memory link state (`Inner::link`).
#[derive(Default)]
pub(crate) struct Link {
    /// RRLS: when the last `DELTA` was applied.
    linked_at: Option<Instant>,
    /// Primary: forwarded clear ids already applied.
    applied: VecDeque<u64>,
}

impl Link {
    fn fresh(&self) -> bool {
        self.linked_at.is_some_and(|at| at.elapsed() < LINK_FRESH)
    }
}

/// A search following a live primary is started, stopped and set there.
pub(super) fn refuse_while_following(inner: &Inner) -> Result<(), Refusal> {
    if inner.forward && inner.session.peer.following && inner.link.fresh() {
        return Err(refusal(
            StatusCode::CONFLICT,
            "primary_owns_search",
            "The primary station runs this recovery search: start, stop or change it there.",
        ));
    }
    Ok(())
}

/// RRLS: a clear made here goes to the primary too.
pub(super) fn forward_clear(inner: &mut Inner, scope: &Scope, before_ms: i64, by: &str) {
    if !inner.forward {
        return;
    }
    let pending = &mut inner.session.peer.pending_clears;
    pending.push(PendingClear {
        id: rand::random::<u64>() >> 1,
        scope: scope.clone(),
        before_ms,
        at_ms: now_ms(),
        by: by.to_owned(),
    });
    if pending.len() > clear::PENDING_MAX {
        pending.remove(0);
    }
}

/// `primary_link` in an RRLS's status (null elsewhere).
pub(super) fn link_status(inner: &Inner) -> Value {
    if !inner.forward {
        return Value::Null;
    }
    let session = &inner.session;
    let waiting: usize = session
        .searchers
        .values()
        .flat_map(|s| s.points.values())
        .filter(|p| !p.peer && p.rev > session.peer.forwarded)
        .count();
    json!({
        "linked": inner.link.fresh(),
        "following": session.peer.following,
        "waiting_fixes": waiting,
        "waiting_clears": session.peer.pending_clears.len(),
    })
}

fn search_hash(session_id: Option<&str>) -> u32 {
    session_id.map_or(0, |id| {
        let d = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
        u32::from_le_bytes(d.as_ref()[..4].try_into().unwrap()) | 1
    })
}

fn key_id(key: &str) -> [u8; 6] {
    let d = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    d.as_ref()[..6].try_into().unwrap()
}

fn meta_of(s: &Searcher, opt_in: bool) -> Meta {
    Meta {
        username: s.username.clone(),
        device_id: s.device_id.clone(),
        name: s.name.clone(),
        platform: s.platform.clone(),
        color: (s.color % COLORS.len()) as u8,
        sharing: s.sharing,
        swath_width_m: s.swath_width_m,
        opted_in_ms: s.opted_in_ms,
        opted_out_ms: s.opted_out_ms,
        opt_in_id: if opt_in { s.opt_in_id.clone() } else { None },
    }
}

fn fix_of(seq: u64, p: &Point) -> Fix {
    Fix {
        seq,
        t_ms: p.t_ms,
        lat: p.lat,
        lon: p.lon,
        acc_m: p.acc_m,
    }
}

/// One change to pack: a searcher's metadata (`seq` None), a fix or a clear.
enum Item<'a> {
    Searcher(&'a String, Option<u64>),
    Clear(usize),
}

/// Packs changes in change-number order into groups within the body budget
/// (at least one). Returns the groups, the clear indexes, and the change
/// number everything up to which is included (None: all of it).
fn pack<'a>(
    session: &'a Session,
    mut items: Vec<(u64, Item<'a>)>,
    mut used: usize,
    budget: usize,
    clear_size: impl Fn(usize) -> usize,
    with_meta: impl Fn(&Searcher) -> Option<Meta>,
) -> (Vec<Group>, Vec<usize>, Option<u64>) {
    items.sort_by_key(|(rev, _)| *rev);
    let mut groups: Vec<(String, Group)> = Vec::new();
    let mut clears = Vec::new();
    let mut upto = None;
    let mut count = 0usize;
    for (_, item) in &items {
        let cost = match item {
            Item::Clear(i) => clear_size(*i),
            Item::Searcher(key, seq) => {
                let known = groups.iter().any(|(k, _)| k == *key);
                let meta = if known {
                    0
                } else {
                    with_meta(&session.searchers[*key]).map_or(0, |m| wire::size_of(|w| w.meta(&m)))
                        + wire::GROUP_BOUND
                };
                meta + if seq.is_some() { wire::FIX_BOUND } else { 0 }
            }
        };
        if count > 0 && used + cost > budget {
            upto = Some(items[count - 1].0);
            break;
        }
        used += cost;
        count += 1;
        match item {
            Item::Clear(i) => clears.push(*i),
            Item::Searcher(key, seq) => {
                let s = &session.searchers[*key];
                let index = match groups.iter().position(|(k, _)| k == *key) {
                    Some(i) => i,
                    None => {
                        groups.push((
                            (*key).clone(),
                            Group {
                                id: key_id(key),
                                meta: with_meta(s),
                                fixes: Vec::new(),
                            },
                        ));
                        groups.len() - 1
                    }
                };
                if let Some(seq) = seq {
                    groups[index].1.fixes.push(fix_of(*seq, &s.points[seq]));
                }
            }
        }
    }
    (groups.into_iter().map(|(_, g)| g).collect(), clears, upto)
}

// ---------------------------------------------------------------------------
// RRLS side

/// What one `SYNC` covers, kept until its `DELTA` acknowledges it.
#[derive(Clone, Debug, PartialEq)]
struct Sent {
    pub upto: u64,
    pub clear_ids: Vec<u64>,
}

/// RRLS: its next `SYNC` body.
fn build_sync(session: &Session, budget: usize) -> (SyncBody, Sent) {
    let fwd = session.peer.forwarded;
    let mut items = Vec::new();
    for (key, s) in &session.searchers {
        if s.peer {
            continue;
        }
        if s.meta_rev > fwd {
            items.push((s.meta_rev, Item::Searcher(key, None)));
        }
        for (seq, p) in &s.points {
            if !p.peer && p.rev > fwd {
                items.push((p.rev, Item::Searcher(key, Some(*seq))));
            }
        }
    }
    let clears: Vec<WireClear> = session
        .peer
        .pending_clears
        .iter()
        .map(|c| WireClear {
            id: c.id,
            scope: c.scope.clone(),
            before_ms: c.before_ms,
            at_ms: c.at_ms,
            by: c.by.clone(),
        })
        .collect();
    let used = 16
        + clears
            .iter()
            .map(|c| wire::size_of(|w| w.clear(c)))
            .sum::<usize>();
    let (groups, _, upto) = pack(
        session,
        items,
        used,
        budget,
        |_| 0,
        |s| Some(meta_of(s, true)),
    );
    let following = session.peer.following && !session.peer.resync;
    (
        SyncBody {
            search: search_hash(session.session_id.as_deref()),
            cursor: if following { session.peer.cursor } else { 0 },
            groups,
            clears: clears.clone(),
        },
        Sent {
            upto: upto.unwrap_or(session.rev),
            clear_ids: clears.iter().map(|c| c.id).collect(),
        },
    )
}

/// RRLS: applies the primary's `DELTA` to an acknowledged `SYNC`.
fn apply_delta(inner: &mut Inner, sent: &Sent, delta: &DeltaBody) {
    let peer = &mut inner.session.peer;
    peer.forwarded = peer.forwarded.max(sent.upto);
    peer.pending_clears
        .retain(|c| !sent.clear_ids.contains(&c.id));
    inner.link.linked_at = Some(Instant::now());
    if let Some(h) = &delta.header {
        if h.session_id.is_none() {
            // The primary has no search: a local one (started here while it
            // was unreachable) carries on.
            inner.session.peer.following = false;
            Store::bump(inner);
            return;
        }
        if h.session_id != inner.session.session_id {
            inner.session = Session {
                session_id: h.session_id.clone(),
                peer: PeerState {
                    following: true,
                    ..PeerState::default()
                },
                ..Session::default()
            };
        }
        let s = &mut inner.session;
        s.active = h.active;
        s.started_ms = h.started_ms;
        s.started_by = h.started_by.clone();
        s.stopped_ms = h.stopped_ms;
        s.stopped_by = h.stopped_by.clone();
        s.settings.swath_width_m = h.swath_width_m;
        s.cleared_ms = h.cleared_ms;
        s.cleared_by = h.cleared_by.clone();
        s.peer.following = true;
        if !h.active {
            for searcher in s.searchers.values_mut() {
                searcher.sharing = false;
            }
        }
    } else if !inner.session.peer.following {
        return;
    }
    let s = &mut inner.session;
    if delta.reset {
        s.searchers.retain(|_, searcher| !searcher.peer);
        for searcher in s.searchers.values_mut() {
            searcher.points.retain(|_, p| !p.peer);
        }
        s.peer.resync = false;
    }
    if let Some(target) = &delta.target {
        s.target = target.clone();
    }
    for g in &delta.groups {
        if !mirror_group(s, g) {
            s.peer.resync = true;
        }
    }
    for c in &delta.clears {
        clear::apply(s, &c.scope, c.before_ms);
        if c.scope == Scope::All {
            s.cleared_ms = Some(c.at_ms);
            s.cleared_by = Some(c.by.clone());
        }
    }
    if !s.peer.resync {
        s.peer.cursor = delta.next;
    }
    Store::bump(inner);
}

/// RRLS: one mirrored searcher. False when it is unknown and came without
/// its metadata (the RRLS then asks for everything again).
fn mirror_group(s: &mut Session, g: &Group) -> bool {
    let key = match &g.meta {
        Some(m) => key_of(&m.username, &m.device_id),
        None => match s.searchers.keys().find(|k| key_id(k) == g.id) {
            Some(k) => k.clone(),
            None => return g.fixes.is_empty(),
        },
    };
    if let Some(m) = &g.meta {
        let searcher = s.searchers.entry(key.clone()).or_insert_with(|| Searcher {
            username: m.username.clone(),
            device_id: m.device_id.clone(),
            name: m.name.clone(),
            platform: m.platform.clone(),
            color: usize::from(m.color),
            sharing: false,
            opt_in_id: None,
            opted_in_ms: None,
            opted_out_ms: None,
            swath_width_m: None,
            points: BTreeMap::new(),
            last_upload_ms: None,
            recent: VecDeque::new(),
            meta_rev: 0,
            peer: true,
            cleared_before_ms: None,
        });
        // The primary picks colours; this station's own devices keep the
        // rest of their state (it is theirs to forward).
        searcher.color = usize::from(m.color);
        if searcher.peer {
            searcher.name = m.name.clone();
            searcher.platform = m.platform.clone();
            searcher.sharing = m.sharing;
            searcher.swath_width_m = m.swath_width_m;
            searcher.opted_in_ms = m.opted_in_ms;
            searcher.opted_out_ms = m.opted_out_ms;
        }
    }
    let pending = s.peer.pending_clears.clone();
    let mut rev = s.rev;
    let searcher = s.searchers.get_mut(&key).expect("present");
    for f in &g.fixes {
        let cleared = pending.iter().any(|c| {
            f.t_ms <= c.before_ms
                && match &c.scope {
                    Scope::All => true,
                    Scope::User(u) => searcher.username.to_lowercase() == *u,
                    Scope::Device(k) => *k == key,
                }
        });
        let cleared = cleared || searcher.cleared_before_ms.is_some_and(|b| f.t_ms <= b);
        // A peer's no-fix point (0, 0 or not a number) is never stored.
        if cleared
            || searcher.points.contains_key(&f.seq)
            || !crate::geo_valid::valid_lat_lon(f.lat, f.lon)
        {
            continue;
        }
        rev += 1;
        searcher.points.insert(
            f.seq,
            Point {
                t_ms: f.t_ms,
                lat: f.lat,
                lon: f.lon,
                acc_m: f.acc_m,
                rev,
                peer: true,
            },
        );
    }
    s.rev = rev;
    true
}

// ---------------------------------------------------------------------------
// Primary side

/// Primary: applies an RRLS's `SYNC` (users already checked against this
/// station's accounts: `actors` maps a lowercase username to its principal,
/// None when refused) and answers with its changes. Returns the answer and
/// whether anything changed here.
fn answer(
    inner: &mut Inner,
    sync: &SyncBody,
    actors: &BTreeMap<String, Option<AuthPrincipal>>,
    now_ms: i64,
    budget: usize,
) -> (DeltaBody, bool) {
    let same = sync.search != 0 && sync.search == search_hash(inner.session.session_id.as_deref());
    let mut changed = false;
    if same {
        for g in &sync.groups {
            changed |= accept_group(&mut inner.session, g, actors, now_ms);
        }
        for c in &sync.clears {
            if inner.link.applied.contains(&c.id) {
                continue;
            }
            let allowed = actors
                .get(&c.by.to_lowercase())
                .and_then(Option::as_ref)
                .is_some_and(|p| clear::may_clear(p, &c.scope));
            if !allowed {
                log::warn!(
                    "Recovery search: a clear forwarded by the RRLS for {} was refused.",
                    c.by
                );
                continue;
            }
            if let Scope::Device(key) = &c.scope
                && let Some(s) = inner.session.searchers.get_mut(key)
            {
                s.sharing = false;
                s.opt_in_id = None;
            }
            clear::record(
                &mut inner.session,
                c.scope.clone(),
                c.before_ms,
                c.at_ms,
                &c.by,
            );
            inner.link.applied.push_back(c.id);
            if inner.link.applied.len() > APPLIED_MAX {
                inner.link.applied.pop_front();
            }
            changed = true;
        }
    }
    if changed {
        Store::bump(inner);
    }
    let cursor = if same { sync.cursor } else { 0 };
    (build_delta(&inner.session, cursor, budget), changed)
}

/// Primary: one forwarded searcher (its metadata and new fixes).
fn accept_group(
    session: &mut Session,
    g: &Group,
    actors: &BTreeMap<String, Option<AuthPrincipal>>,
    now_ms: i64,
) -> bool {
    let Some(m) = &g.meta else {
        return false;
    };
    let lower = m.username.to_lowercase();
    if !actors.get(&lower).is_some_and(Option::is_some) || !valid_device_id(&m.device_id) {
        return false;
    }
    let key = key_of(&m.username, &m.device_id);
    let mut changed = false;
    if m.sharing && session.active && m.opt_in_id.is_some() {
        if !session.searchers.contains_key(&key) {
            let mine = session
                .searchers
                .values()
                .filter(|s| s.username.to_lowercase() == lower)
                .count();
            if mine >= MAX_DEVICES_PER_USER || session.searchers.len() >= MAX_DEVICES {
                return false;
            }
            let color = control::user_color(session, &m.username);
            session.searchers.insert(
                key.clone(),
                Searcher {
                    username: m.username.clone(),
                    device_id: m.device_id.clone(),
                    name: String::new(),
                    platform: String::new(),
                    color,
                    sharing: false,
                    opt_in_id: None,
                    opted_in_ms: None,
                    opted_out_ms: None,
                    swath_width_m: None,
                    points: BTreeMap::new(),
                    last_upload_ms: None,
                    recent: VecDeque::new(),
                    meta_rev: 0,
                    peer: true,
                    cleared_before_ms: None,
                },
            );
        }
        let s = session.searchers.get_mut(&key).expect("present");
        let name = clean_text(&m.name, NAME_MAX).unwrap_or_else(|| m.username.clone());
        let platform = clean_text(&m.platform, 16).unwrap_or_else(|| "web".into());
        let width = m.swath_width_m.filter(|w| SWATH_RANGE_M.contains(w));
        if !s.sharing
            || s.opt_in_id != m.opt_in_id
            || s.name != name
            || s.platform != platform
            || s.swath_width_m != width
        {
            if !s.sharing || s.opt_in_id != m.opt_in_id {
                s.opted_in_ms = m.opted_in_ms.or(Some(now_ms));
                s.opted_out_ms = None;
            }
            (s.sharing, s.opt_in_id, s.name, s.platform, s.swath_width_m) =
                (true, m.opt_in_id.clone(), name, platform, width);
            changed = true;
        }
    } else if !m.sharing
        && let Some(s) = session.searchers.get_mut(&key)
        && s.sharing
    {
        s.sharing = false;
        s.opt_in_id = None;
        s.opted_out_ms = m.opted_out_ms.or(Some(now_ms));
        changed = true;
    }
    if changed {
        let rev = session.next_rev();
        if let Some(s) = session.searchers.get_mut(&key) {
            s.meta_rev = rev;
        }
    }
    if g.fixes.is_empty() || !Store::accepting(session, now_ms) {
        return changed;
    }
    let stopped_ms = session.stopped_ms.filter(|_| !session.active);
    let total: usize = session.searchers.values().map(|s| s.points.len()).sum();
    let Some(s) = session.searchers.get_mut(&key) else {
        return changed;
    };
    if s.opt_in_id.is_none() || (!s.sharing && stopped_ms.is_none()) {
        return changed;
    }
    let earliest = s.opted_in_ms.unwrap_or(i64::MAX) - CLOCK_SKEW_MS;
    let latest = stopped_ms.map_or(now_ms, |t| t.min(now_ms)) + CLOCK_SKEW_MS;
    let points = g
        .fixes
        .iter()
        .map(|f| TrackPoint {
            seq: f.seq,
            t_ms: f.t_ms,
            lat: f.lat,
            lon: f.lon,
            acc_m: f.acc_m.map(f64::from),
        })
        .collect();
    let room = MAX_POINTS_TOTAL.saturating_sub(total);
    let (accepted, ..) =
        tracks_routes::insert_points(s, &mut session.rev, points, earliest..=latest, room, true);
    if accepted > 0 {
        s.last_upload_ms = Some(now_ms);
    }
    changed || accepted > 0
}

fn header_of(s: &Session) -> Header {
    Header {
        session_id: s.session_id.clone(),
        active: s.active,
        started_ms: s.started_ms,
        started_by: s.started_by.clone(),
        stopped_ms: s.stopped_ms,
        stopped_by: s.stopped_by.clone(),
        swath_width_m: s.settings.swath_width_m,
        cleared_ms: s.cleared_ms,
        cleared_by: s.cleared_by.clone(),
    }
}

/// Primary: its changes after `cursor` (everything when 0), one frame's worth.
fn build_delta(session: &Session, cursor: u64, budget: usize) -> DeltaBody {
    let mut c = cursor;
    if c > session.rev || (c > 0 && c < session.clear_floor) {
        c = 0;
    }
    let header = (c == 0 || session.header_rev > c).then(|| header_of(session));
    let target = (c == 0 || session.target_rev > c)
        .then(|| session.target.as_ref().map(wire::fitted_target));
    let mut used = 24
        + header
            .as_ref()
            .map_or(0, |h| h.session_id.as_ref().map_or(8, |id| id.len() + 64))
        + match &target {
            Some(Some(t)) => wire::size_of(|w| w.target(t)),
            _ => 0,
        };
    let mut items = Vec::new();
    for (key, s) in &session.searchers {
        if c == 0 || s.meta_rev > c {
            items.push((s.meta_rev, Item::Searcher(key, None)));
        }
        for (seq, p) in &s.points {
            // The RRLS keeps the fixes it forwarded itself.
            if (c == 0 || p.rev > c) && !p.peer {
                items.push((p.rev, Item::Searcher(key, Some(*seq))));
            }
        }
    }
    let clears: Vec<WireClear> = session
        .clears
        .iter()
        .filter(|e| e.rev > c)
        .map(|e| WireClear {
            id: e.rev,
            scope: e.scope.clone(),
            before_ms: e.before_ms,
            at_ms: e.at_ms,
            by: e.by.clone(),
        })
        .collect();
    for (i, e) in clears.iter().enumerate() {
        items.push((e.id, Item::Clear(i)));
    }
    if session.session_id.is_none() {
        items.clear();
        used = 0;
    }
    let sizes: Vec<usize> = clears
        .iter()
        .map(|e| wire::size_of(|w| w.clear(e)))
        .collect();
    let (groups, clear_indexes, upto) = pack(
        session,
        items,
        used,
        budget,
        |i| sizes[i],
        |s| (c == 0 || s.meta_rev > c).then(|| meta_of(s, false)),
    );
    DeltaBody {
        header,
        target,
        reset: c == 0,
        groups,
        clears: clear_indexes
            .into_iter()
            .map(|i| clears[i].clone())
            .collect(),
        next: upto.unwrap_or(session.rev),
        more: upto.is_some(),
    }
}

#[cfg(test)]
#[path = "peer_sync_tests.rs"]
mod tests;
