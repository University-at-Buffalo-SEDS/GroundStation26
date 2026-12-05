//! Clearing the searched area (docs/backend/recovery-search.md, "Clearing").
//!
//! A signed-in user may clear their own searched area (every device of
//! theirs); an administrator may clear any user's, or all of it. A clear
//! removes the fixes recorded up to its time (`before_ms`): fixes recorded
//! after it (a device that keeps sharing, a batch recorded later that was
//! waiting for signal) stay. The same entry is replayed on the paired station
//! (`peer_sync`), where it removes the same fixes, so replaying it twice
//! changes nothing.
use super::*;

/// Clears kept for the paired station to replay.
pub(super) const LOG_MAX: usize = 32;
/// Clears an RRLS keeps for the primary while their link is down.
pub(super) const PENDING_MAX: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub(crate) enum Scope {
    All,
    /// A user, by lowercase username.
    User(String),
    /// One device, by searcher key (an opt-out that deleted its track).
    Device(String),
}

impl Scope {
    fn covers(&self, key: &str, s: &Searcher) -> bool {
        match self {
            Scope::All => true,
            Scope::User(lower) => s.username.to_lowercase() == *lower,
            Scope::Device(k) => k == key,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ClearEntry {
    pub rev: u64,
    pub scope: Scope,
    pub before_ms: i64,
    pub at_ms: i64,
    /// The username that cleared.
    pub by: String,
}

/// The searched-area legend id of a user (`searched_area.rs`).
pub(super) fn user_id(lower: &str) -> String {
    public_id(&format!("user:{lower}"))
}

/// Removes the fixes in `scope` recorded at or before `before_ms`; a
/// searcher left without fixes that no longer shares is forgotten. Returns
/// how many fixes were removed.
pub(super) fn apply(session: &mut Session, scope: &Scope, before_ms: i64) -> usize {
    let mut removed = 0;
    for (key, s) in session.searchers.iter_mut() {
        if scope.covers(key, s) {
            s.cleared_before_ms = Some(s.cleared_before_ms.map_or(before_ms, |b| b.max(before_ms)));
            let before = s.points.len();
            s.points.retain(|_, p| p.t_ms > before_ms);
            removed += before - s.points.len();
        }
    }
    session
        .searchers
        .retain(|key, s| !scope.covers(key, s) || s.sharing || !s.points.is_empty());
    removed
}

/// Applies a clear and logs it for the paired station.
pub(super) fn record(
    session: &mut Session,
    scope: Scope,
    before_ms: i64,
    at_ms: i64,
    by: &str,
) -> usize {
    let removed = apply(session, &scope, before_ms);
    let rev = session.next_rev();
    if scope == Scope::All {
        session.cleared_ms = Some(at_ms);
        session.cleared_by = Some(by.to_owned());
        session.header_rev = rev;
    }
    session.clears.push(ClearEntry {
        rev,
        scope,
        before_ms,
        at_ms,
        by: by.to_owned(),
    });
    if session.clears.len() > LOG_MAX {
        session.clear_floor = session.clears.remove(0).rev;
    }
    removed
}

/// A clear made here covers everything stored now: its time is now, or the
/// newest stored fix in its scope when a device clock runs ahead.
pub(super) fn before_now(session: &Session, scope: &Scope, now_ms: i64) -> i64 {
    session
        .searchers
        .iter()
        .filter(|(key, s)| scope.covers(key, s))
        .flat_map(|(_, s)| s.points.values().map(|p| p.t_ms))
        .fold(now_ms, i64::max)
}

/// Whether `principal` may clear `scope`: their own user or device, or (an
/// administrator) anything.
pub(super) fn may_clear(principal: &AuthPrincipal, scope: &Scope) -> bool {
    let Some(user) = signed_in(principal) else {
        return false;
    };
    let lower = user.to_lowercase();
    principal.is_admin()
        || match scope {
            Scope::All => false,
            Scope::User(u) => *u == lower,
            Scope::Device(key) => key.starts_with(&format!("{lower}:")),
        }
}

/// The caller has a searched area of their own to clear.
pub(super) fn has_own_area(principal: &AuthPrincipal, session: &Session) -> bool {
    signed_in(principal).is_some_and(|user| {
        let lower = user.to_lowercase();
        session
            .searchers
            .values()
            .any(|s| s.username.to_lowercase() == lower)
    })
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ClearQuery {
    /// A searched-area legend user id; absent: everything.
    pub(super) user: Option<String>,
}

/// The scope a `DELETE /api/recovery_search/tracks` names.
fn scope_of(
    principal: &AuthPrincipal,
    session: &Session,
    user: Option<&str>,
) -> Result<Scope, Refusal> {
    let Some(id) = user else {
        return Ok(Scope::All);
    };
    if let Some(own) = signed_in(principal).map(|u| u.to_lowercase())
        && user_id(&own) == id
    {
        return Ok(Scope::User(own));
    }
    session
        .searchers
        .values()
        .map(|s| s.username.to_lowercase())
        .find(|lower| user_id(lower) == id)
        .map(Scope::User)
        .ok_or_else(|| {
            refusal(
                StatusCode::NOT_FOUND,
                "unknown_user",
                "Nobody with that id has a searched area.",
            )
        })
}

/// `DELETE /api/recovery_search/tracks[?user=<id>]`. Returns the fixes removed.
pub(crate) fn clear_tracks(
    state: &AppState,
    principal: &AuthPrincipal,
    user: Option<&str>,
    now_ms: i64,
) -> Result<usize, Refusal> {
    let actor = signed_in(principal).ok_or_else(|| {
        refusal(
            StatusCode::FORBIDDEN,
            "sign_in",
            "Sign in to clear your searched area.",
        )
    })?;
    let (scope, removed) = {
        let mut inner = state.recovery_search.inner.lock().unwrap();
        let scope = scope_of(principal, &inner.session, user)?;
        if !may_clear(principal, &scope) {
            return Err(refusal(
                StatusCode::FORBIDDEN,
                "forbidden",
                "You may clear only your own searched area; an administrator may clear anyone's, or all of it.",
            ));
        }
        let before = before_now(&inner.session, &scope, now_ms);
        let removed = record(&mut inner.session, scope.clone(), before, now_ms, &actor);
        peer_sync::forward_clear(&mut inner, &scope, before, &actor);
        Store::bump(&mut inner);
        (scope, removed)
    };
    save_now(state);
    let what = match &scope {
        Scope::All => "the whole searched area".to_owned(),
        Scope::User(u) if u.eq_ignore_ascii_case(&actor) => "their own searched area".to_owned(),
        Scope::User(u) => format!("{u}'s searched area"),
        Scope::Device(_) => "a device's track".to_owned(),
    };
    audit(
        state,
        format!("Recovery search: {actor} cleared {what} ({removed} fixes)."),
        false,
    );
    Ok(removed)
}
