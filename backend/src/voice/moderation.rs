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
use crate::auth::Permission;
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
    /// Remaining disable for `user` at `now`; an expired one is cleared.
    pub(crate) fn disabled_for(&mut self, user: &str, now: Instant) -> Option<Duration> {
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
        account.disabled_by = by.to_owned();
    }
    /// Lifts a disable; `false` when there was none.
    pub(crate) fn enable(&mut self, user: &str) -> bool {
        let lifted = self
            .accounts
            .get_mut(&key(user))
            .and_then(|a| a.disabled_until.take())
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
        let until = a.disabled_until.filter(|until| *until > now).map(|until| {
            wall.saturating_add(i64::try_from(millis(until - now)).unwrap_or(i64::MAX))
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
    /// disable (a clock behind at boot) is cut to that. An account already
    /// changed in this run keeps its current state.
    pub(crate) fn restore(&mut self, user: &str, stored: Stored, wall: i64, now: Instant) {
        if self.accounts.contains_key(&key(user)) {
            return;
        }
        let longest = DISABLE_MINUTES.1 * 60_000;
        let disabled_until = stored
            .disabled_until_ms
            .filter(|until| *until > wall)
            .map(|until| {
                let left = u64::try_from(until - wall).unwrap_or(0).min(longest);
                now + Duration::from_millis(left)
            });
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
                disabled_by: if disabled_until.is_some() {
                    stored.disabled_by
                } else {
                    String::new()
                },
            },
        );
        self.forget_if_clear(user);
    }
    /// After a kick, refuse this device group's automatic rejoin.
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
                let (name, by) = self
                    .accounts
                    .get(&user)
                    .map(|a| (a.name.clone(), a.disabled_by.clone()))
                    .unwrap_or_default();
                out.push(serde_json::json!({"user":name,"remaining_ms":millis(left),"by":by}));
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

fn refuse(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({"error":message}))).into_response()
}

/// `POST /api/voice/moderation`: application administrators only. The
/// caller is authorized before the body is read.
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
    let caller = principal
        .username
        .clone()
        .unwrap_or_else(|| "an anonymous caller".into());
    if !principal.is_admin() {
        audit(
            &state,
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
    state.ready().await;
    match apply(&state, &caller, request, Instant::now()).await {
        Ok(done) => {
            persist(&state, &done.target).await;
            if done.changed {
                audit(&state, done.summary.clone());
            } else {
                log::info!("{}", done.summary);
            }
            Json(serde_json::json!({"ok":true,"summary":done.summary})).into_response()
        }
        Err((status, message)) => {
            if status == StatusCode::FORBIDDEN {
                audit(
                    &state,
                    format!("Voice moderation refused: {caller} tried to {what}: {message}"),
                );
            }
            refuse(status, &message)
        }
    }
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

/// The station's accounts as the accounts file says, re-read only when the
/// file changes (size or modification time).
#[derive(Debug, Default)]
pub(crate) struct Accounts {
    stamp: Option<(std::time::SystemTime, u64)>,
    /// By `key`: the spelling and whether it is an enabled administrator.
    /// `None`: the file could not be read.
    users: Option<HashMap<String, (String, bool)>>,
}

/// The account named `user` (any case): `Err` when the accounts file cannot
/// be read now, `Ok(None)` when there is no such account.
pub(crate) fn lookup(state: &VoiceState, user: &str) -> Result<Option<(String, bool)>, ()> {
    let mut accounts = state.accounts.lock().unwrap_or_else(|e| e.into_inner());
    let stamp = std::fs::metadata(state.app.auth.path())
        .ok()
        .and_then(|m| Some((m.modified().ok()?, m.len())));
    if stamp.is_none() || stamp != accounts.stamp || accounts.users.is_none() {
        accounts.stamp = stamp;
        accounts.users = state.app.auth.load_users_file().ok().map(|file| {
            file.users
                .into_iter()
                .map(|u| {
                    let admin = !u.disabled && u.roles.contains(&crate::auth::StreamRole::Admin);
                    (key(&u.username), (u.username, admin))
                })
                .collect()
        });
        if accounts.users.is_none() {
            accounts.stamp = None;
        }
    }
    let users = accounts.users.as_ref().ok_or(())?;
    Ok(users.get(&key(user)).cloned())
}

/// Whether `user` is an enabled administrator per the accounts file
/// (`None`: the file cannot be read now).
pub(crate) fn account_admin(state: &VoiceState, user: &str) -> Option<bool> {
    lookup(state, user)
        .ok()
        .map(|found| found.is_some_and(|(_, admin)| admin))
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
        (None, Some(user)) if !user.trim().is_empty() => match lookup(state, user) {
            Ok(Some((name, admin))) => (name, admin),
            Ok(None) => return Err((StatusCode::NOT_FOUND, "No such account".into())),
            Err(()) => return Err(accounts_unavailable()),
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
            || match account_admin(state, &target) {
                Some(admin) => admin,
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
pub(crate) async fn persist(state: &VoiceState, user: &str) {
    let _order = state.persist.lock().await;
    let stored = {
        let moderation = state.moderation.lock().unwrap_or_else(|e| e.into_inner());
        moderation.stored(user, super::moderation_store::now_ms(), Instant::now())
    };
    super::moderation_store::save(&state.app.auth_db, user, stored).await;
}

/// Removes a participant at once (its audio stops with this call); the
/// notice is the last message its connection sends before it closes.
fn remove(peers: &mut BTreeMap<u32, Peer>, id: u32, notice: serde_json::Value) {
    if let Some(peer) = peers.remove(&id) {
        crate::radio_voice::release(id);
        let _ = peer.ctl.try_send(text(notice));
    }
}

/// One line in the station's messages and the log, like a confirmed setting
/// change. The row waits for room in the database queue rather than being
/// dropped when it is busy.
fn audit(state: &VoiceState, summary: String) {
    log::info!("{summary}");
    let app = state.app.clone();
    tokio::spawn(async move { crate::web::persist_message_db_waiting(&app, summary).await });
}

#[cfg(test)]
mod unit {
    use super::*;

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
            wall,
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
        after.restore("bob", stored.clone(), wall + 240_000, later);
        let left = after.disabled_for("bob", later).unwrap();
        assert_eq!(left, Duration::from_secs(360));
        // Back after 11 minutes: the disable ended while down; the mute stays.
        let mut late = Moderation::default();
        late.restore("bob", stored, wall + 660_000, later);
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
