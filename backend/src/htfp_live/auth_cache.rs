//! Upload authorization for the ingest without a database wait per batch.
//! A token the session database accepted is trusted for `FRESH`; after that
//! each batch is still served from memory while a background check
//! re-reads the database (at most one at a time per token), and a token not
//! confirmed for `MAX_AGE` is checked inline again. A revoked or expired
//! token, or an issuer who lost the permission, is refused within about
//! `FRESH` of the next batch. Only the first batch (or one after a long
//! pause) waits for the session database.
use crate::auth::Permission;
use crate::state::AppState;
use axum::http::HeaderMap;
use axum::response::Response;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(10);
const MAX_AGE: Duration = Duration::from_secs(60);
/// Tokens remembered at once (one HTFP streams at a time).
const MAX_TOKENS: usize = 8;

struct Entry {
    confirmed: Instant,
    expires_at_ms: Option<i64>,
    refreshing: bool,
}

static CACHE: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);

fn cache() -> MutexGuard<'static, Option<HashMap<String, Entry>>> {
    CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_ms() -> i64 {
    crate::telemetry_task::displayed_network_utc_ms()
}

enum Cached {
    Fresh,
    Stale,
    Miss,
}

fn lookup(token: &str) -> Cached {
    let mut guard = cache();
    let map = guard.get_or_insert_with(HashMap::new);
    let Some(entry) = map.get_mut(token) else {
        return Cached::Miss;
    };
    let age = entry.confirmed.elapsed();
    if age >= MAX_AGE || entry.expires_at_ms.is_some_and(|t| t <= now_ms()) {
        map.remove(token);
        return Cached::Miss;
    }
    if age < FRESH {
        return Cached::Fresh;
    }
    if entry.refreshing {
        return Cached::Fresh;
    }
    entry.refreshing = true;
    Cached::Stale
}

fn confirm(token: &str, expires_at_ms: Option<i64>) {
    let mut guard = cache();
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= MAX_TOKENS && !map.contains_key(token) {
        map.clear();
    }
    map.insert(
        token.to_string(),
        Entry {
            confirmed: Instant::now(),
            expires_at_ms,
            refreshing: false,
        },
    );
}

fn forget(token: &str) {
    if let Some(map) = cache().as_mut() {
        map.remove(token);
    }
}

async fn check(state: &Arc<AppState>, headers: &HeaderMap) -> Result<Option<i64>, Response> {
    crate::web::authorize_headers(state, headers, Permission::UploadBoardData)
        .await
        .map(|principal| principal.expires_at_ms)
}

/// `Permission::UploadBoardData` for an ingest request.
pub(super) async fn authorize(state: &Arc<AppState>, headers: &HeaderMap) -> Result<(), Response> {
    let Some(token) = crate::web::bearer_token_from_headers(headers)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
    else {
        return check(state, headers).await.map(|_| ());
    };
    match lookup(&token) {
        Cached::Fresh => Ok(()),
        Cached::Stale => {
            let state = state.clone();
            let headers = headers.clone();
            tokio::spawn(async move {
                match check(&state, &headers).await {
                    Ok(expires) => confirm(&token, expires),
                    Err(_) => forget(&token),
                }
            });
            Ok(())
        }
        Cached::Miss => {
            let expires = check(state, headers).await?;
            confirm(&token, expires);
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *cache() = None;
}
