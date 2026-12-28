//! Administrator moderation of other voice chat participants: kick, a
//! time-boxed disable, mute and deafen. Enforced by the station, not the
//! client: a muted account's frames are dropped and it cannot take the floor,
//! a deafened one is sent no audio, a disabled one cannot join until the
//! disable ends or an administrator lifts it, and a kicked session's
//! automatic rejoin is refused until it joins again by hand.
//!
//! Mute, deafen and disable belong to the account (every session of that
//! user, and a rejoin cannot shed them); kick removes one session and the
//! watch it linked (its `voice_device_group`). Mute, deafen and disable are
//! kept across a station restart (`moderation_store`); kick fences are not.
//! Administrators are not moderated: not by each other, not by themselves.
//! Each action is audited to the station's
//! messages like a confirmed setting change. Nothing here touches commands,
//! ABORT or Launch; it only decides which voice frames are relayed.
use super::{Peer, VoiceState, rebalance, text};
use crate::{auth::Permission, state::AppState};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

/// Shortest and longest disable an administrator may set.
pub(crate) const DISABLE_MINUTES: (u64, u64) = (1, 24 * 60);
/// Kick fences kept (oldest dropped first) and how long one lasts.
const MAX_FENCES: usize = 256;
const FENCE_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Default)]
struct Account {
    /// The account as the accounts file spells it (lists, audit).
    name: String,
    muted: bool,
    deafened: bool,
    disabled_until: Option<Instant>,
    disabled_by: String,
    /// A restored disable's stored end (wall-clock ms) while the station's
    /// clock is not synced yet: kept in force (at most the longest disable)
    /// and judged once the clock is synced (`Moderation::resolve_clock`).
    pending_end_ms: Option<i64>,
}

/// Where the station's wall-clock time comes from (`Moderation::wall`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Clock {
    /// The station's corrected UTC once synced (GPS, NTP, or held after
    /// either); `None` before: the Pi has no real-time clock.
    #[default]
    Station,
    /// The host clock, as if synced (tests).
    #[cfg(test)]
    Host,
    /// Never synced (tests).
    #[cfg(test)]
    Unsynced,
}

/// The key an account is kept under: usernames compare without case, as
/// the accounts file and sign-in do.
pub(crate) fn key(user: &str) -> String {
    user.trim().to_ascii_lowercase()
}

/// The station's moderation state.
#[derive(Debug, Default)]
pub(crate) struct Moderation {
    /// By `key`.
    accounts: HashMap<String, Account>,
    /// Device groups whose automatic rejoin is refused after a kick.
    fences: VecDeque<(String, Instant)>,
    pub(crate) clock: Clock,
}

/// One account's state as stored (`moderation_store`): the disable's end is
/// absolute wall-clock time, so a restart keeps the remaining time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stored {
    pub name: String,
    pub muted: bool,
    pub deafened: bool,
    pub disabled_until_ms: Option<i64>,
    pub disabled_by: String,
}

/// What an account is subject to now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Flags {
    pub muted: bool,
    pub deafened: bool,
}

impl Moderation {
    pub(crate) fn flags(&self, user: &str) -> Flags {
        self.accounts
            .get(&key(user))
            .map(|a| Flags {
                muted: a.muted,
                deafened: a.deafened,
            })
            .unwrap_or_default()
    }
    /// Station UTC in ms, `None` while the station's clock is not synced.
    pub(crate) fn wall(&self) -> Option<i64> {
        match self.clock {
            Clock::Station => super::moderation_store::station_utc_ms(),
            #[cfg(test)]
            Clock::Host => Some(super::moderation_store::now_ms()),
            #[cfg(test)]
            Clock::Unsynced => None,
        }
    }
    /// Judges restored disables kept while the clock was not synced, once
    /// it is: one that has ended is lifted, the rest keep their remaining
    /// time (at most the longest disable).
    fn resolve_clock(&mut self, now: Instant) {
        if !self.accounts.values().any(|a| a.pending_end_ms.is_some()) {
            return;
        }
        let Some(wall) = self.wall() else {
            return;
        };
        let longest = DISABLE_MINUTES.1 * 60_000;
        let mut ended = Vec::new();
        for (user, account) in &mut self.accounts {
            let Some(end) = account.pending_end_ms.take() else {
                continue;
            };
            if account.disabled_until.is_none() {
                continue;
            }
            if end > wall {
                let left = u64::try_from(end - wall).unwrap_or(0).min(longest);
                account.disabled_until = Some(now + Duration::from_millis(left));
            } else {
                account.disabled_until = None;
                account.disabled_by.clear();
                ended.push(user.clone());
            }
        }
        for user in ended {
            self.forget_if_clear(&user);
        }
    }
    /// Remaining disable for `user` at `now`; an expired one is cleared.
    pub(crate) fn disabled_for(&mut self, user: &str, now: Instant) -> Option<Duration> {
        self.resolve_clock(now);
        let user = &key(user);
        let account = self.accounts.get_mut(user)?;
        let until = account.disabled_until?;
        if until <= now {
            account.disabled_until = None;
            self.forget_if_clear(user);
            return None;
        }
        Some(until - now)
    }
    pub(crate) fn disabled_until(&self, user: &str) -> Option<Instant> {
        self.accounts.get(&key(user)).and_then(|a| a.disabled_until)
    }
    fn entry(&mut self, user: &str) -> &mut Account {
        let account = self.accounts.entry(key(user)).or_default();
        account.name = user.trim().to_owned();
        account
    }
    pub(crate) fn set_muted(&mut self, user: &str, muted: bool) -> bool {
        let account = self.entry(user);
        let changed = account.muted != muted;
        account.muted = muted;
        self.forget_if_clear(user);
        changed
    }
    pub(crate) fn set_deafened(&mut self, user: &str, deafened: bool) -> bool {
        let account = self.entry(user);
        let changed = account.deafened != deafened;
        account.deafened = deafened;
        self.forget_if_clear(user);
        changed
    }
    pub(crate) fn disable(&mut self, user: &str, until: Instant, by: &str) {
        let account = self.entry(user);
        account.disabled_until = Some(until);
        account.pending_end_ms = None;
        account.disabled_by = by.to_owned();
    }
    /// Lifts a disable; `false` when there was none.
    pub(crate) fn enable(&mut self, user: &str) -> bool {
        let lifted = self
            .accounts
            .get_mut(&key(user))
            .and_then(|a| {
                a.pending_end_ms = None;
                a.disabled_until.take()
            })
            .is_some();
        self.forget_if_clear(user);
        lifted
    }
    fn forget_if_clear(&mut self, user: &str) {
        let user = &key(user);
        if self
            .accounts
            .get(user)
            .is_some_and(|a| !a.muted && !a.deafened && a.disabled_until.is_none())
        {
            self.accounts.remove(user);
        }
    }
    /// `user`'s state to store (`None` when nothing is left), with the
    /// disable's end as wall-clock ms (`wall` is the wall clock at `now`).
    pub(crate) fn stored(&self, user: &str, wall: i64, now: Instant) -> Option<Stored> {
        let a = self.accounts.get(&key(user))?;
        // A restored end not judged yet is kept as it was stored.
        let until = a.disabled_until.filter(|until| *until > now).map(|until| {
            a.pending_end_ms.unwrap_or_else(|| {
                wall.saturating_add(i64::try_from(millis(until - now)).unwrap_or(i64::MAX))
            })
        });
        (a.muted || a.deafened || until.is_some()).then(|| Stored {
            name: a.name.clone(),
            muted: a.muted,
            deafened: a.deafened,
            disabled_until_ms: until,
            disabled_by: if until.is_some() {
                a.disabled_by.clone()
            } else {
                String::new()
            },
        })
    }
    /// Restores a stored account at start-up; a disable that has ended by
    /// `wall` is dropped, and one that seems to last longer than the longest
    /// disable (a clock behind at boot) is cut to that. With no synced clock
    /// yet (`wall` `None`) a stored disable stays in force until the clock
    /// is synced and judges it (at most the longest disable). An account
    /// already changed in this run keeps its current state.
    pub(crate) fn restore(&mut self, user: &str, stored: Stored, wall: Option<i64>, now: Instant) {
        if self.accounts.contains_key(&key(user)) {
            return;
        }
        let longest = DISABLE_MINUTES.1 * 60_000;
        let (disabled_until, pending_end_ms) = match (stored.disabled_until_ms, wall) {
            (None, _) => (None, None),
            (Some(until), Some(wall)) if until > wall => {
                let left = u64::try_from(until - wall).unwrap_or(0).min(longest);
                (Some(now + Duration::from_millis(left)), None)
            }
            (Some(_), Some(_)) => (None, None),
            (Some(until), None) => (Some(now + Duration::from_millis(longest)), Some(until)),
        };
        let name = if stored.name.is_empty() {
            user.to_owned()
        } else {
            stored.name.clone()
        };
        self.accounts.insert(
            key(user),
            Account {
                name,
                muted: stored.muted,
                deafened: stored.deafened,
                disabled_until,
                pending_end_ms,
                disabled_by: if disabled_until.is_some() {
                    stored.disabled_by
                } else {
                    String::new()
                },
            },
        );
        self.forget_if_clear(user);
    }
    /// After a kick, refuse this device group's (or account-on-device
    /// fence's, `device_fence`) automatic rejoin.
    pub(crate) fn fence(&mut self, group: &str, now: Instant) {
        self.fences.retain(|(g, _)| g != group);
        self.fences.push_back((group.to_owned(), now));
        while self.fences.len() > MAX_FENCES {
            self.fences.pop_front();
        }
    }
    pub(crate) fn fenced(&mut self, group: &str, now: Instant) -> bool {
        self.fences
            .retain(|(_, at)| now.saturating_duration_since(*at) < FENCE_TTL);
        self.fences.iter().any(|(g, _)| g == group)
    }
    /// A join by hand after a kick is allowed and ends the fence.
    pub(crate) fn unfence(&mut self, group: &str) {
        self.fences.retain(|(g, _)| g != group);
    }
    /// Disabled accounts with their remaining time, for administrators.
    pub(crate) fn disabled_list(&mut self, now: Instant) -> Vec<serde_json::Value> {
        let users: Vec<String> = self.accounts.keys().cloned().collect();
        let mut out = Vec::new();
        for user in users {
            if let Some(left) = self.disabled_for(&user, now) {
                let (name, by, pending) = self
                    .accounts
                    .get(&user)
                    .map(|a| (a.name.clone(), a.disabled_by.clone(), a.pending_end_ms))
                    .unwrap_or_default();
                let mut entry =
                    serde_json::json!({"user":name,"remaining_ms":millis(left),"by":by});
                if let Some(end) = pending {
                    // Kept until the station's clock can judge it.
                    entry["clock_synced"] = false.into();
                    entry["ends_at_ms"] = end.into();
                    entry["note"] =
                        format!("ends at {} (clock not yet synced)", utc_text(end)).into();
                }
                out.push(entry);
            }
        }
        out.sort_by(|a, b| a["user"].as_str().cmp(&b["user"].as_str()));
        out
    }
    /// Muted or deafened accounts (in the call or not), for administrators.
    pub(crate) fn restricted_list(&self) -> Vec<serde_json::Value> {
        let mut out: Vec<_> = self
            .accounts
            .iter()
            .filter(|(_, a)| a.muted || a.deafened)
            .map(|(_, a)| serde_json::json!({"user":a.name,"muted":a.muted,"deafened":a.deafened}))
            .collect();
        out.sort_by(|a, b| a["user"].as_str().cmp(&b["user"].as_str()));
        out
    }
}

pub(crate) fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// "Voice disabled for 10 min" (rounded up to the minute).
pub(crate) fn disabled_text(left: Duration) -> String {
    let minutes = left.as_secs().div_ceil(60).max(1);
    format!("Voice disabled for {minutes} min by an admin")
}

pub(crate) const KICKED_TEXT: &str = "Removed from the call by an admin";

/// Sent with stream audio held back from a deafened account (crew audio off,
/// commentary kept; `VoiceHub::crew_audible`).
pub(crate) const STREAM_DEAFENED_TEXT: &str =
    "Deafened by an admin · crew audio is off in the stream";

/// Sent when commentary cannot be judged: the stored moderation cannot be
/// read now (fails closed).
pub(crate) const UNAVAILABLE_TEXT: &str =
    "Voice moderation cannot be read now; commentary is off until it can";

/// What an account may do on programme commentary now (`commentary`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Speak {
    /// Heard (or an administrator: never moderated).
    Allowed,
    /// Connected, its audio dropped at the station.
    Muted,
    /// Not admitted until the disable ends or is lifted.
    Disabled(Duration),
    /// The stored moderation cannot be read: refused (fails closed).
    Unavailable,
}

/// Judges `account` for programme commentary: administrators (the signed-in
/// principal, or the account per the accounts file) are exempt; anyone else
/// is held to the account's mute and disable, and refused while the stored
/// moderation cannot be read. Returns the verdict, whether the account is
/// exempt, and its flags (default when exempt).
pub(crate) async fn commentary(
    state: &VoiceState,
    principal_admin: bool,
    account: &str,
) -> (Speak, bool, Flags) {
    // Without the accounts file the account is not exempt (fails closed).
    let exempt = principal_admin || account_admin(state, account).await == Some(true);
    if exempt {
        return (Speak::Allowed, true, Flags::default());
    }
    if !state.ready().await {
        return (Speak::Unavailable, false, Flags::default());
    }
    let mut moderation = state.moderation.lock().unwrap_or_else(|e| e.into_inner());
    let flags = moderation.flags(account);
    let speak = match moderation.disabled_for(account, Instant::now()) {
        Some(left) => Speak::Disabled(left),
        None if flags.muted => Speak::Muted,
        None => Speak::Allowed,
    };
    (speak, false, flags)
}

impl Moderation {
    /// Whether `user`'s audio may be heard at `now`: neither muted nor
    /// disabled (checked for every commentary frame, so a change applies at
    /// once).
    pub(crate) fn may_speak(&mut self, user: &str, now: Instant) -> bool {
        !self.flags(user).muted && self.disabled_for(user, now).is_none()
    }
}

/// The refusal a disabled account gets (watches do not retry it: no "full").
pub(crate) fn disabled_refusal(left: Duration) -> serde_json::Value {
    serde_json::json!({"type":"error","code":"disabled","message":disabled_text(left),"remaining_ms":millis(left)})
}

pub(crate) fn kicked_refusal() -> serde_json::Value {
    serde_json::json!({"type":"error","code":"kicked","message":KICKED_TEXT})
}

/// The participant's own moderation state, sent on join and on change.
pub(crate) fn state_message(flags: Flags) -> axum::extract::ws::Message {
    text(serde_json::json!({"type":"moderation","muted":flags.muted,"deafened":flags.deafened}))
}

/// Applies the account's flags to one participant and enforces them.
pub(crate) fn apply_flags(id: u32, peer: &mut Peer, flags: Flags) {
    peer.server_muted = flags.muted;
    peer.deafened = flags.deafened;
    if flags.muted {
        peer.wants_since = None;
        peer.radio_enabled = false;
        crate::radio_voice::release(id);
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Kick,
    Mute,
    Unmute,
    Deafen,
    Undeafen,
    Disable,
    Enable,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub action: Action,
    /// A participant in the call (its roster `id`).
    #[serde(default)]
    pub peer: Option<u32>,
    /// An account, for one not in the call (lifting a disable, unmuting).
    #[serde(default)]
    pub user: Option<String>,
    /// Disable length.
    #[serde(default)]
    pub minutes: Option<u64>,
}

pub(crate) fn refuse(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({"error":message}))).into_response()
}

/// `POST /api/voice/moderation`: application administrators only. An
/// anonymous caller is refused before any work, every caller is held to a
/// request budget (`Guard::allow`), and the body is read only for an
/// administrator.
pub(crate) async fn post(
    State(state): State<Arc<VoiceState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state.app, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(response) => return response,
        };
    let Some(caller) = principal.username.clone().filter(|_| !principal.anonymous) else {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in to moderate voice chat");
    };
    if !state.guard.allow(&caller, Instant::now()) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many moderation requests; wait a moment",
        );
    }
    if !principal.is_admin() {
        refused(
            &state,
            &caller,
            format!("Voice moderation refused: {caller} is not an administrator"),
        );
        return refuse(
            StatusCode::FORBIDDEN,
            "Only an administrator can moderate voice chat",
        );
    }
    let request: Request = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "Send {action, peer | user, minutes?}",
            );
        }
    };
    let what = format!(
        "{} {}",
        request.action.verb(),
        match (&request.peer, &request.user) {
            (Some(id), _) => format!("participant {id}"),
            (None, Some(user)) => user.trim().to_owned(),
            _ => String::new(),
        }
    );
    if !state.ready().await {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "The stored voice moderation cannot be read now; try again",
        );
    }
    match apply(&state, &caller, request, Instant::now()).await {
        Ok(mut done) => {
            // Applied in memory either way; a refused write is said.
            let saved = persist(&state, &done.target).await;
            if !saved {
                done.summary.push_str(NOT_SAVED);
            }
            if done.changed {
                audit(&state, done.summary.clone());
            } else {
                log::info!("{}", done.summary);
            }
            Json(serde_json::json!({"ok":true,"summary":done.summary,"saved":saved}))
                .into_response()
        }
        Err((status, message)) => {
            if status == StatusCode::FORBIDDEN {
                refused(
                    &state,
                    &caller,
                    format!("Voice moderation refused: {caller} tried to {what}: {message}"),
                );
            }
            refuse(status, &message)
        }
    }
}

/// A client's device id: 1 to 64 letters, digits, `-` or `_`.
pub(crate) fn valid_device(device: &str) -> bool {
    (1..=64).contains(&device.len())
        && device
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The kick fence of `account` on the client's `device`: it outlives a
/// renewed session (a new token, so a new device group).
pub(crate) fn device_fence(account: &str, device: &str) -> String {
    format!("device:{}|{device}", key(account))
}

/// `ms` (Unix) as "2026-12-27 14:05 UTC".
fn utc_text(ms: i64) -> String {
    let format = time::macros::format_description!("[year]-[month]-[day] [hour]:[minute] UTC");
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|t| t.format(format).ok())
        .unwrap_or_else(|| format!("{ms} ms"))
}

/// What `apply` did.
pub(crate) struct Done {
    pub summary: String,
    /// The account, as the accounts file spells it.
    pub target: String,
    /// `false` for a repeated request that changed nothing (not audited).
    pub changed: bool,
}

impl Action {
    fn verb(&self) -> &'static str {
        match self {
            Action::Kick => "kick",
            Action::Mute => "mute",
            Action::Unmute => "unmute",
            Action::Deafen => "deafen",
            Action::Undeafen => "undeafen",
            Action::Disable => "disable",
            Action::Enable => "lift the disable of",
        }
    }
}

/// By `key`: the accounts file's spelling and whether it is an enabled
/// administrator.
pub(crate) type Users = Arc<HashMap<String, (String, bool)>>;

/// The station's accounts as the accounts file says, re-read only when the
/// file changes (inode, size or modification time).
#[derive(Debug, Default)]
pub(crate) struct Accounts {
    stamp: Option<(std::time::SystemTime, u64, u64)>,
    /// `None`: not read yet, or the file could not be read.
    users: Option<Users>,
}

fn stamp_of(meta: &std::fs::Metadata) -> Option<(std::time::SystemTime, u64, u64)> {
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((meta.modified().ok()?, meta.len(), inode))
}

/// The station's accounts (`None` when the file cannot be read now). The
/// file is read off the async threads and without holding a lock.
pub(crate) async fn accounts(state: &VoiceState) -> Option<Users> {
    let path = state.app.auth.path().to_path_buf();
    let stamp = tokio::fs::metadata(&path)
        .await
        .ok()
        .and_then(|m| stamp_of(&m));
    {
        let cached = state.accounts.lock().unwrap_or_else(|e| e.into_inner());
        if stamp.is_some() && cached.stamp == stamp {
            if let Some(users) = &cached.users {
                return Some(users.clone());
            }
        }
    }
    let auth = state.app.auth.clone();
    let users: Option<Users> = tokio::task::spawn_blocking(move || auth.load_users_file().ok())
        .await
        .ok()
        .flatten()
        .map(|file| {
            Arc::new(
                file.users
                    .into_iter()
                    .map(|u| {
                        let admin =
                            !u.disabled && u.roles.contains(&crate::auth::StreamRole::Admin);
                        (key(&u.username), (u.username, admin))
                    })
                    .collect(),
            )
        });
    let mut cached = state.accounts.lock().unwrap_or_else(|e| e.into_inner());
    cached.stamp = users.as_ref().and(stamp);
    cached.users = users.clone();
    users
}

/// Whether `user` is an enabled administrator per the accounts file
/// (`None`: the file cannot be read now).
pub(crate) async fn account_admin(state: &VoiceState, user: &str) -> Option<bool> {
    accounts(state)
        .await
        .map(|users| users.get(&key(user)).is_some_and(|(_, admin)| *admin))
}

fn accounts_unavailable() -> (StatusCode, String) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "The station's accounts cannot be read now; try again".into(),
    )
}

/// `GET /api/voice/moderation`: the disabled, muted and deafened accounts.
pub(crate) async fn get(State(state): State<Arc<VoiceState>>, headers: HeaderMap) -> Response {
    match crate::web::authorize_headers(&state.app, &headers, Permission::ViewData).await {
        Ok(p) if p.is_admin() => {}
        Ok(_) => {
            return refuse(
                StatusCode::FORBIDDEN,
                "Only an administrator can moderate voice chat",
            );
        }
        Err(response) => return response,
    }
    state.ready().await;
    let mut moderation = state.moderation.lock().unwrap_or_else(|e| e.into_inner());
    let body = list_message_value(&mut moderation, Instant::now());
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

pub(crate) fn list_message_value(moderation: &mut Moderation, now: Instant) -> serde_json::Value {
    serde_json::json!({"type":"moderation_list","disabled":moderation.disabled_list(now),"restricted":moderation.restricted_list()})
}

/// Sends every administrator in the call the moderation list.
pub(crate) fn send_lists(peers: &BTreeMap<u32, Peer>, moderation: &mut Moderation, now: Instant) {
    let message = text(list_message_value(moderation, now));
    for peer in peers.values().filter(|p| p.priority) {
        let _ = peer.ctl.try_send(message.clone());
    }
}

/// Applies one action.
pub(crate) async fn apply(
    state: &VoiceState,
    admin: &str,
    request: Request,
    now: Instant,
) -> Result<Done, (StatusCode, String)> {
    let bad = |m: &str| Err((StatusCode::BAD_REQUEST, m.to_owned()));
    // Read before the call's lock (the file read never holds it).
    let users = accounts(state).await;
    let mut peers = state.peers.lock().await;
    // A participant, or an account resolved to the accounts file's spelling.
    let (target, peer_admin) = match (request.peer, request.user.as_deref()) {
        (Some(id), _) => match peers.get(&id) {
            Some(p) => (p.account.clone(), p.account_admin),
            None => {
                return Err((
                    StatusCode::NOT_FOUND,
                    "That participant left the call".into(),
                ));
            }
        },
        (None, Some(user)) if !user.trim().is_empty() => match &users {
            Some(users) => match users.get(&key(user)) {
                Some((name, admin)) => (name.clone(), *admin),
                None => return Err((StatusCode::NOT_FOUND, "No such account".into())),
            },
            None => return Err(accounts_unavailable()),
        },
        _ => return bad("Name a participant (peer) or an account (user)"),
    };
    if target.eq_ignore_ascii_case(admin) {
        return bad("You cannot moderate yourself");
    }
    // Administrators are not moderated by each other: no kick, mute, deafen
    // or disable. Lifting what an older station left on one stays possible.
    // Without the accounts file this fails closed.
    let restricts = matches!(
        request.action,
        Action::Kick | Action::Mute | Action::Deafen | Action::Disable
    );
    if restricts {
        let in_call = peer_admin
            || peers
                .values()
                .any(|p| p.account_admin && p.account.eq_ignore_ascii_case(&target));
        let admin_target = in_call
            || match &users {
                Some(users) => users.get(&key(&target)).is_some_and(|(_, admin)| *admin),
                None => return Err(accounts_unavailable()),
            };
        if admin_target {
            return Err((
                StatusCode::FORBIDDEN,
                "Administrators cannot be moderated".into(),
            ));
        }
    }
    let mut moderation = state.moderation.lock().unwrap_or_else(|e| e.into_inner());
    let summary = match request.action {
        Action::Kick => {
            let Some(id) = request.peer else {
                return bad("Kick needs a participant in the call (peer)");
            };
            let group = peers[&id].group.clone();
            let ids: Vec<u32> = peers
                .iter()
                .filter(|(_, p)| p.group == group)
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                if let Some(fence) = peers.get(&id).and_then(|p| p.device_fence.clone()) {
                    moderation.fence(&fence, now);
                }
                remove(&mut peers, id, kicked_refusal());
            }
            moderation.fence(&group, now);
            format!("Voice moderation: {admin} removed {target} from the call")
        }
        Action::Disable => {
            let minutes = request.minutes.unwrap_or(10);
            if !(DISABLE_MINUTES.0..=DISABLE_MINUTES.1).contains(&minutes) {
                return bad("Disable for 1 to 1440 minutes");
            }
            let left = Duration::from_secs(minutes * 60);
            moderation.disable(&target, now + left, admin);
            let ids: Vec<u32> = peers
                .iter()
                .filter(|(_, p)| p.account.eq_ignore_ascii_case(&target))
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                remove(&mut peers, id, disabled_refusal(left));
            }
            format!("Voice moderation: {admin} disabled voice for {target} for {minutes} min")
        }
        Action::Enable => {
            if !moderation.enable(&target) {
                return bad("That account's voice is not disabled");
            }
            format!("Voice moderation: {admin} lifted the voice disable of {target}")
        }
        Action::Mute | Action::Unmute | Action::Deafen | Action::Undeafen => {
            let (changed, verb) = match request.action {
                Action::Mute => (moderation.set_muted(&target, true), "muted"),
                Action::Unmute => (moderation.set_muted(&target, false), "unmuted"),
                Action::Deafen => (moderation.set_deafened(&target, true), "deafened"),
                _ => (moderation.set_deafened(&target, false), "undeafened"),
            };
            let flags = moderation.flags(&target);
            for (id, peer) in peers
                .iter_mut()
                .filter(|(_, p)| p.account.eq_ignore_ascii_case(&target) && !p.account_admin)
            {
                apply_flags(*id, peer, flags);
                let _ = peer.ctl.try_send(state_message(flags));
            }
            if !changed {
                // Repeated request: state confirmed, nothing to audit twice.
                return Ok(Done {
                    summary: format!("Voice moderation: {target} already {verb}"),
                    target,
                    changed: false,
                });
            }
            format!("Voice moderation: {admin} {verb} {target} in voice chat")
        }
    };
    rebalance(&mut peers, state.limits.max_talkers, &state.claims);
    super::roster(&peers);
    send_lists(&peers, &mut moderation, now);
    drop(moderation);
    drop(peers);
    // A freed place or a lifted disable admits those waiting.
    state.lobby.notify_waiters();
    Ok(Done {
        summary,
        target,
        changed: true,
    })
}

/// Stores `user`'s state now. Writes are serialized and each stores the
/// state at the time it runs, so the last write is the current state.
pub(crate) async fn persist(state: &VoiceState, user: &str) -> bool {
    let _order = state.persist.lock().await;
    let stored = {
        let moderation = state.moderation.lock().unwrap_or_else(|e| e.into_inner());
        let wall = moderation
            .wall()
            .unwrap_or_else(super::moderation_store::now_ms);
        moderation.stored(user, wall, Instant::now())
    };
    super::moderation_store::save(state, user, stored).await
}

/// Appended to a summary whose state the database refused to store.
pub(crate) const NOT_SAVED: &str =
    " (not saved: the station's database refused the write; it applies until the station restarts)";

/// Removes a participant at once (its audio stops with this call); the
/// notice is the last message its connection sends before it closes.
fn remove(peers: &mut BTreeMap<u32, Peer>, id: u32, notice: serde_json::Value) {
    if let Some(peer) = peers.remove(&id) {
        crate::radio_voice::release(id);
        let _ = peer.ctl.try_send(text(notice));
    }
}

/// Moderation rows waiting for room in the station's database queue, at
/// most this many (the oldest is dropped, with a log line, past that).
pub(crate) const AUDIT_BUFFER: usize = 32;
/// Moderation requests per caller: a burst of this many, then one a second.
pub(crate) const REQUEST_BURST: f64 = 10.0;
/// Refused attempts by one caller write one row per this period.
pub(crate) const REFUSAL_PERIOD: Duration = Duration::from_secs(60);

/// Keeps the moderation endpoint from competing with the station's shared
/// database queue (telemetry, flight state, recorder control): a request
/// budget per caller, refusal rows collapsed per caller, and a small audit
/// buffer written only while the queue is at most half full (the rule
/// confirmed setting changes follow, `settings_access::audit_queue_has_room`).
#[derive(Default)]
pub(crate) struct Guard {
    budget: std::sync::Mutex<HashMap<String, (f64, Instant)>>,
    refusals: std::sync::Mutex<HashMap<String, (Instant, u32)>>,
    rows: Arc<AuditRows>,
}

#[derive(Default)]
struct AuditRows {
    queue: std::sync::Mutex<VecDeque<String>>,
    wake: tokio::sync::Notify,
    started: std::sync::OnceLock<()>,
}

impl Guard {
    /// Takes one request from `caller`'s budget; `false` when it is spent.
    pub(crate) fn allow(&self, caller: &str, now: Instant) -> bool {
        let mut budget = self.budget.lock().unwrap_or_else(|e| e.into_inner());
        let refill = |(tokens, at): (f64, Instant)| {
            (tokens + now.saturating_duration_since(at).as_secs_f64()).min(REQUEST_BURST)
        };
        if budget.len() > 256 {
            budget.retain(|_, entry| refill(*entry) < REQUEST_BURST);
        }
        let entry = budget.entry(key(caller)).or_insert((REQUEST_BURST, now));
        let tokens = refill(*entry);
        if tokens < 1.0 {
            return false;
        }
        *entry = (tokens - 1.0, now);
        true
    }

    /// The row for a refused attempt by `caller`, or `None` when one was
    /// written within `REFUSAL_PERIOD` (counted, and reported with the next).
    fn refusal_row(&self, caller: &str, row: String, now: Instant) -> Option<String> {
        let mut refusals = self.refusals.lock().unwrap_or_else(|e| e.into_inner());
        if refusals.len() > 256 {
            refusals.retain(|_, (since, _)| now.saturating_duration_since(*since) < REFUSAL_PERIOD);
        }
        let caller_key = key(caller);
        if let Some((since, count)) = refusals.get_mut(&caller_key) {
            if now.saturating_duration_since(*since) < REFUSAL_PERIOD {
                *count += 1;
                return None;
            }
        }
        let before = refusals
            .insert(caller_key, (now, 0))
            .map(|(_, count)| count)
            .unwrap_or(0);
        Some(if before > 0 {
            format!("{row} ({before} more refused attempts by {caller} in the minute before)")
        } else {
            row
        })
    }

    fn push(&self, app: &Arc<AppState>, row: String) {
        {
            let mut queue = self.rows.queue.lock().unwrap_or_else(|e| e.into_inner());
            if queue.len() >= AUDIT_BUFFER {
                if let Some(dropped) = queue.pop_front() {
                    log::warn!("voice moderation audit buffer full; row not stored: {dropped}");
                }
            }
            queue.push_back(row);
        }
        let rows = self.rows.clone();
        let app = app.clone();
        self.rows.started.get_or_init(move || {
            tokio::spawn(write_rows(app, rows));
        });
        self.rows.wake.notify_one();
    }
}

/// Writes buffered rows while the database queue is at most half full.
async fn write_rows(app: Arc<AppState>, rows: Arc<AuditRows>) {
    loop {
        let next = rows
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        let Some(row) = next else {
            rows.wake.notified().await;
            continue;
        };
        if crate::settings_access::audit_queue_has_room(&app.db_queue_tx) {
            crate::web::persist_message_db_only(&app, row);
        } else {
            {
                let mut queue = rows.queue.lock().unwrap_or_else(|e| e.into_inner());
                if queue.len() < AUDIT_BUFFER {
                    queue.push_front(row);
                } else {
                    log::warn!("voice moderation audit buffer full; row not stored: {row}");
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// One line in the station's messages and the log, like a confirmed setting
/// change (`Guard`: buffered, never competing with the database queue).
pub(crate) fn audit(state: &VoiceState, summary: String) {
    log::info!("{summary}");
    state.guard.push(&state.app, summary);
}

/// A refused attempt: always logged; one row per caller per `REFUSAL_PERIOD`.
pub(crate) fn refused(state: &VoiceState, caller: &str, summary: String) {
    log::info!("{summary}");
    if let Some(row) = state.guard.refusal_row(caller, summary, Instant::now()) {
        state.guard.push(&state.app, row);
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    /// Without a synced clock (the Pi has no RTC) a restored disable stays
    /// in force, shown to administrators with its stored end, and is judged
    /// once the clock is synced: an ended one is lifted, a running one keeps
    /// its time. An administrator can lift it meanwhile.
    #[test]
    fn a_restored_disable_waits_for_the_synced_clock_to_be_judged() {
        let now = Instant::now();
        let end = 1_000_000_000_000;
        let stored = |by: &str| Stored {
            name: by.into(),
            disabled_until_ms: Some(end),
            disabled_by: "ada".into(),
            ..Default::default()
        };
        let mut m = Moderation {
            clock: Clock::Unsynced,
            ..Default::default()
        };
        m.restore("bob", stored("bob"), None, now);
        m.restore("carl", stored("carl"), None, now);
        m.restore("dan", stored("dan"), None, now);
        assert_eq!(
            m.disabled_for("bob", now),
            Some(Duration::from_secs(DISABLE_MINUTES.1 * 60))
        );
        let list = m.disabled_list(now);
        assert_eq!(list[0]["clock_synced"], false);
        assert_eq!(list[0]["ends_at_ms"], end);
        assert_eq!(
            list[0]["note"],
            "ends at 2001-09-09 01:46 UTC (clock not yet synced)"
        );
        // Stored again as it was, not from the unsynced clock.
        assert_eq!(
            m.stored("bob", 5, now).unwrap().disabled_until_ms,
            Some(end)
        );
        assert!(m.enable("dan"), "an administrator can lift it");
        assert_eq!(m.disabled_for("dan", now), None);
        // Synced: the host clock is far past `end` (bob, carl ended).
        m.clock = Clock::Host;
        assert_eq!(m.disabled_for("bob", now), None);
        assert!(m.disabled_list(now).is_empty());
        assert_eq!(m.stored("carl", 5, now), None);
    }

    #[test]
    fn a_pending_disable_still_running_when_the_clock_syncs_keeps_its_time() {
        let now = Instant::now();
        let mut m = Moderation {
            clock: Clock::Unsynced,
            ..Default::default()
        };
        let end = super::super::moderation_store::now_ms() + 600_000;
        m.restore(
            "bob",
            Stored {
                disabled_until_ms: Some(end),
                ..Default::default()
            },
            None,
            now,
        );
        m.clock = Clock::Host;
        let left = m.disabled_for("bob", now).unwrap();
        assert!(
            left <= Duration::from_secs(600) && left > Duration::from_secs(590),
            "{left:?}"
        );
        assert!(m.disabled_list(now)[0].get("note").is_none());
    }

    #[test]
    fn each_caller_gets_a_burst_of_ten_then_one_request_a_second() {
        let guard = Guard::default();
        let now = Instant::now();
        for _ in 0..10 {
            assert!(guard.allow("bob", now));
        }
        assert!(!guard.allow("BOB", now), "the same account in any case");
        assert!(
            guard.allow("carl", now),
            "another caller has its own budget"
        );
        assert!(!guard.allow("bob", now + Duration::from_millis(900)));
        assert!(guard.allow("bob", now + Duration::from_millis(1100)));
        assert!(!guard.allow("bob", now + Duration::from_millis(1200)));
    }

    #[test]
    fn refusals_write_one_row_per_caller_per_minute_with_a_count() {
        let guard = Guard::default();
        let now = Instant::now();
        assert_eq!(
            guard.refusal_row("bob", "r".into(), now).as_deref(),
            Some("r")
        );
        for i in 1..=5 {
            assert_eq!(
                guard.refusal_row("bob", "r".into(), now + Duration::from_secs(i)),
                None
            );
        }
        assert_eq!(
            guard.refusal_row("carl", "c".into(), now).as_deref(),
            Some("c")
        );
        assert_eq!(
            guard
                .refusal_row("bob", "r".into(), now + REFUSAL_PERIOD)
                .as_deref(),
            Some("r (5 more refused attempts by bob in the minute before)")
        );
    }

    #[test]
    fn a_restored_disable_never_lasts_longer_than_the_longest_disable() {
        let now = Instant::now();
        let wall = 1_000_000;
        let mut m = Moderation::default();
        // The station's clock was three days behind when it stored it.
        m.restore(
            "Bob",
            Stored {
                name: "Bob".into(),
                disabled_until_ms: Some(wall + 3 * 24 * 3_600_000),
                disabled_by: "ada".into(),
                ..Default::default()
            },
            Some(wall),
            now,
        );
        let left = m.disabled_for("bob", now).unwrap();
        assert_eq!(left, Duration::from_secs(DISABLE_MINUTES.1 * 60));
        assert_eq!(m.disabled_list(now)[0]["user"], "Bob");
    }

    #[test]
    fn stored_state_keeps_the_absolute_end_and_drops_an_ended_disable() {
        let now = Instant::now();
        let wall = 1_000_000;
        let mut m = Moderation::default();
        m.set_muted("bob", true);
        m.disable("bob", now + Duration::from_secs(600), "ada");
        let stored = m.stored("bob", wall, now).unwrap();
        assert_eq!(stored.disabled_until_ms, Some(wall + 600_000));
        assert!(stored.muted && !stored.deafened);
        assert_eq!(stored.disabled_by, "ada");
        // Back after 4 minutes: 6 left.
        let mut after = Moderation::default();
        let later = Instant::now();
        after.restore("bob", stored.clone(), Some(wall + 240_000), later);
        let left = after.disabled_for("bob", later).unwrap();
        assert_eq!(left, Duration::from_secs(360));
        // Back after 11 minutes: the disable ended while down; the mute stays.
        let mut late = Moderation::default();
        late.restore("bob", stored, Some(wall + 660_000), later);
        assert_eq!(late.disabled_for("bob", later), None);
        assert!(late.flags("bob").muted);
        assert!(late.disabled_list(later).is_empty());
        // Nothing left: nothing to store.
        m.set_muted("bob", false);
        m.enable("bob");
        assert_eq!(m.stored("bob", wall, now), None);
    }

    #[test]
    fn a_disable_expires_on_its_own_and_can_be_lifted_early() {
        let mut m = Moderation::default();
        let t0 = Instant::now();
        m.disable("bob", t0 + Duration::from_secs(600), "admin");
        assert_eq!(
            m.disabled_for("bob", t0 + Duration::from_secs(1)),
            Some(Duration::from_secs(599))
        );
        assert_eq!(m.disabled_list(t0)[0]["remaining_ms"], 600_000);
        // Expired: nothing left, and the account is forgotten.
        assert_eq!(m.disabled_for("bob", t0 + Duration::from_secs(600)), None);
        assert!(m.accounts.is_empty());
        m.disable("bob", t0 + Duration::from_secs(600), "admin");
        assert!(m.enable("bob"));
        assert!(!m.enable("bob"));
        assert_eq!(m.disabled_for("bob", t0), None);
    }

    #[test]
    fn mute_and_deafen_belong_to_the_account_until_an_admin_lifts_them() {
        let mut m = Moderation::default();
        assert!(m.set_muted("bob", true));
        assert!(!m.set_muted("bob", true));
        assert!(m.set_deafened("bob", true));
        assert_eq!(
            m.flags("bob"),
            Flags {
                muted: true,
                deafened: true
            }
        );
        assert_eq!(m.flags("ada"), Flags::default());
        m.set_muted("bob", false);
        m.set_deafened("bob", false);
        assert!(m.accounts.is_empty());
    }

    #[test]
    fn a_kick_fences_automatic_rejoin_until_a_join_by_hand_or_an_hour() {
        let mut m = Moderation::default();
        let t0 = Instant::now();
        m.fence("g1", t0);
        assert!(m.fenced("g1", t0 + Duration::from_secs(5)));
        assert!(!m.fenced("g2", t0));
        m.unfence("g1");
        assert!(!m.fenced("g1", t0));
        m.fence("g1", t0);
        assert!(!m.fenced("g1", t0 + FENCE_TTL));
        for i in 0..(MAX_FENCES + 10) {
            m.fence(&format!("g{i}"), t0);
        }
        assert_eq!(m.fences.len(), MAX_FENCES);
    }

    #[test]
    fn notices_name_the_reason_and_never_say_full() {
        assert_eq!(
            disabled_text(Duration::from_secs(600)),
            "Voice disabled for 10 min by an admin"
        );
        assert_eq!(
            disabled_text(Duration::from_secs(61)),
            "Voice disabled for 2 min by an admin"
        );
        // Watches retry errors that contain "full"; these must not.
        for v in [disabled_refusal(Duration::from_secs(5)), kicked_refusal()] {
            assert!(
                !v["message"]
                    .as_str()
                    .unwrap()
                    .to_lowercase()
                    .contains("full")
            );
        }
    }
}
