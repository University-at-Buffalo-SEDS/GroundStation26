//! Read-only raw telemetry feed for external controllers, overlays and
//! scripts (docs/backend/raw-stream-feed.md).
//!
//! * `GET /api/stream/raw/catalog`: every stream seen since start, with rates
//!   and latest values;
//! * `GET /api/stream/raw/ws`: WebSocket, `hello`, then `rows` batches,
//!   `status` every second and `bye` when access ends;
//! * `GET /api/stream/raw`: the same as NDJSON over one HTTP response;
//! * `POST|GET /api/admin/stream-tokens`, `POST /api/admin/stream-tokens/{id}/revoke`:
//!   administrators issue, list and revoke "stream viewer" tokens.
//!
//! The feed reads only the live telemetry fan-out (`AppState::ws_tx`). It has
//! no command path: a stream viewer token is refused by every other endpoint
//! (`auth::authorize_token` and [`scope_stream_tokens`]).
use crate::auth::{AuthFailure, Permission, StreamGrant, StreamScope};
use crate::state::AppState;
use crate::types::TelemetryRow;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;

mod feed;
mod serve;
pub(crate) use feed::*;
pub use serve::*;

pub const SCHEMA: &str = "gs26.raw-stream.v1";
pub const FEED_PATH: &str = "/api/stream/raw";
pub const WS_PATH: &str = "/api/stream/raw/ws";
pub const CATALOG_PATH: &str = "/api/stream/raw/catalog";
const TOKENS_PATH: &str = "/api/admin/stream-tokens";

pub const DEFAULT_MAX_HZ: f64 = 50.0;
pub const MIN_MAX_HZ: f64 = 0.1;
pub const MAX_MAX_HZ: f64 = 1000.0;
pub const DEFAULT_MAX_ROWS_PER_S: u32 = 5_000;
pub const MAX_MAX_ROWS_PER_S: u32 = 20_000;
/// Rows a connection may have waiting; beyond it the oldest are dropped.
pub const QUEUE_ROWS: usize = 4_096;
pub const FLUSH_MS: u64 = 50;
pub const STATUS_MS: u64 = 1_000;
/// How often an open feed re-checks its token (revocation, expiry, issuer).
pub const AUTH_RECHECK_MS: u64 = 1_000;
/// A client that accepts no data for this long is disconnected.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Distinct (type, sender) streams tracked per connection and in the catalog.
const MAX_STREAMS: usize = 4_096;
const MAX_FILTER_ITEMS: usize = 64;

/// Row types never sent on the feed: anything that could carry people,
/// accounts or device locations. The live fan-out carries none of these
/// today (the proximity lock publishes names and states only, and no device
/// position is held server side); the list keeps it that way if one appears.
const DENIED_EXACT: &[&str] = &["GS_PROXIMITY_LOCK"];
const DENIED_FRAGMENTS: &[&str] = &[
    "USER",
    "DEVICE_LOCATION",
    "PERSONNEL",
    "PROXIMITY",
    "STATION_POSITION",
];

pub(crate) fn denied(data_type: &str) -> bool {
    DENIED_EXACT.contains(&data_type) || DENIED_FRAGMENTS.iter().any(|f| data_type.contains(f))
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(FEED_PATH, get(ndjson_feed))
        .route(WS_PATH, get(ws_feed))
        .route(CATALOG_PATH, get(catalog))
        .route(TOKENS_PATH, get(list_tokens).post(issue_token))
        .route("/api/admin/stream-tokens/{id}/revoke", post(revoke_token))
}

// ---------------------------------------------------------------------------
// Router scope for stream viewer tokens

fn stream_token_allowed(method: &Method, path: &str) -> bool {
    matches!(
        (method.as_str(), path),
        ("GET", FEED_PATH)
            | ("GET", WS_PATH)
            | ("GET", CATALOG_PATH)
            | ("POST", "/api/auth/logout")
    )
}

fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    query?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| percent_decode(value))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = (bytes[i] == b'%' && i + 3 <= bytes.len())
            .then(|| std::str::from_utf8(&bytes[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (decoded, bytes[i]) {
            (Some(byte), _) => {
                out.push(byte);
                i += 3;
                continue;
            }
            (None, b'+') => out.push(b' '),
            (None, byte) => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Router layer: a stream viewer token (header or `?token=`) reaches only the
/// feed endpoints and its own logout; everything else answers 403.
pub async fn scope_stream_tokens(request: Request, next: Next) -> Response {
    let header_stream = crate::web::bearer_token_from_headers(request.headers())
        .is_some_and(crate::auth::is_stream_token);
    let query_stream = query_param(request.uri().query(), "token")
        .as_deref()
        .is_some_and(crate::auth::is_stream_token);
    let allowed = stream_token_allowed(request.method(), request.uri().path())
        // Logout takes its token only from the header.
        && !(query_stream && request.uri().path() == "/api/auth/logout");
    if (header_stream || query_stream) && !allowed {
        return (
            StatusCode::FORBIDDEN,
            crate::auth::STREAM_TOKEN_SCOPE_MESSAGE,
        )
            .into_response();
    }
    next.run(request).await
}

fn auth_failure(err: AuthFailure) -> Response {
    match err {
        AuthFailure::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg).into_response(),
        AuthFailure::Forbidden(msg) => (StatusCode::FORBIDDEN, msg).into_response(),
        AuthFailure::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Tokens

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueRequest {
    label: String,
    #[serde(default)]
    ttl_hours: Option<u64>,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    senders: Vec<String>,
    #[serde(default)]
    max_hz: Option<f64>,
}

#[derive(Serialize)]
struct TokenListEntry {
    #[serde(flatten)]
    info: crate::auth::StreamTokenInfo,
    last_used_ms: Option<i64>,
}

static LAST_USED: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();

fn note_used(id: &str) {
    if let Ok(mut map) = LAST_USED.get_or_init(Default::default).lock() {
        if map.len() > 1024 && !map.contains_key(id) {
            map.clear();
        }
        map.insert(id.to_string(), now_ms());
    }
}

fn last_used(id: &str) -> Option<i64> {
    LAST_USED.get()?.lock().ok()?.get(id).copied()
}

async fn issue_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<IssueRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let principal = match crate::admin::administrator(&state, &headers).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let Json(request) = match body {
        Ok(body) => body,
        Err(err) => return (StatusCode::BAD_REQUEST, err.body_text()).into_response(),
    };
    let scope = StreamScope {
        label: request.label,
        types: request
            .types
            .iter()
            .map(|t| t.trim().to_ascii_uppercase())
            .collect(),
        senders: request.senders,
        max_hz: request.max_hz,
    };
    match state
        .auth
        .issue_stream_token(&state.auth_db, &principal, scope, request.ttl_hours)
        .await
    {
        Ok(grant) => {
            log::info!(
                "Stream viewer token {} ({:?}) issued by {}",
                grant.id,
                grant.label,
                grant.issuer
            );
            Json(grant).into_response()
        }
        Err(AuthFailure::Forbidden(msg)) if !msg.contains("administrator") => {
            (StatusCode::BAD_REQUEST, msg).into_response()
        }
        Err(err) => auth_failure(err),
    }
}

async fn list_tokens(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = crate::admin::administrator(&state, &headers).await {
        return response;
    }
    match state.auth.list_stream_tokens(&state.auth_db).await {
        Ok(tokens) => Json(
            tokens
                .into_iter()
                .map(|info| TokenListEntry {
                    last_used_ms: last_used(&info.id),
                    info,
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(err) => auth_failure(err),
    }
}

#[derive(Serialize)]
struct Revoked {
    revoked: u64,
}

async fn revoke_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let principal = match crate::admin::administrator(&state, &headers).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    match state.auth.revoke_stream_token(&state.auth_db, &id).await {
        Ok(revoked) => {
            log::info!(
                "Stream viewer token {id} revoked by {} ({revoked} removed)",
                principal.username.as_deref().unwrap_or("?")
            );
            Json(Revoked { revoked }).into_response()
        }
        Err(AuthFailure::Forbidden(msg)) => (StatusCode::BAD_REQUEST, msg).into_response(),
        Err(err) => auth_failure(err),
    }
}

// ---------------------------------------------------------------------------
// Viewer authorization

#[derive(Clone, Debug)]
enum Viewer {
    Stream { grant: StreamGrant, token: String },
    Session { token: Option<String> },
}

impl Viewer {
    fn scope(&self) -> Option<&StreamScope> {
        match self {
            Viewer::Stream { grant, .. } => Some(&grant.scope),
            Viewer::Session { .. } => None,
        }
    }

    fn hello_json(&self) -> serde_json::Value {
        match self {
            Viewer::Stream { grant, .. } => serde_json::json!({
                "kind": "stream_token",
                "id": grant.id,
                "label": grant.scope.label,
                "expires_at_ms": grant.expires_at_ms,
            }),
            Viewer::Session { .. } => serde_json::json!({"kind": "session"}),
        }
    }
}

/// The header token wins over `?token=`; a stream viewer token or any
/// session with view-data permission may read the feed.
async fn authorize_viewer(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<Viewer, AuthFailure> {
    let token = crate::web::bearer_token_from_headers(headers)
        .map(str::to_string)
        .or_else(|| {
            query_token
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        });
    recheck(state, token).await
}

async fn recheck(state: &Arc<AppState>, token: Option<String>) -> Result<Viewer, AuthFailure> {
    match token {
        Some(token) if crate::auth::is_stream_token(&token) => {
            let grant = state.auth.authorize_stream(&state.auth_db, &token).await?;
            note_used(&grant.id);
            Ok(Viewer::Stream { grant, token })
        }
        token => {
            state
                .auth
                .authorize_token(&state.auth_db, token.as_deref(), Permission::ViewData)
                .await?;
            Ok(Viewer::Session { token })
        }
    }
}

fn token_of(viewer: &Viewer) -> Option<String> {
    match viewer {
        Viewer::Stream { token, .. } => Some(token.clone()),
        Viewer::Session { token } => token.clone(),
    }
}

// ---------------------------------------------------------------------------
// Filters

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Filter {
    pub types: Vec<String>,
    pub senders: Vec<String>,
    pub scope_types: Vec<String>,
    pub scope_senders: Vec<String>,
    pub max_hz: f64,
    pub max_rows_per_s: u32,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            types: Vec::new(),
            senders: Vec::new(),
            scope_types: Vec::new(),
            scope_senders: Vec::new(),
            max_hz: DEFAULT_MAX_HZ,
            max_rows_per_s: DEFAULT_MAX_ROWS_PER_S,
        }
    }
}

fn pattern_matches(pattern: &str, value: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => {
            value.len() >= prefix.len() && value[..prefix.len()].eq_ignore_ascii_case(prefix)
        }
        None => pattern.eq_ignore_ascii_case(value),
    }
}

fn list_matches(list: &[String], value: &str) -> bool {
    list.is_empty() || list.iter().any(|p| pattern_matches(p, value))
}

/// Type filters saved before the ox tank PT rename (stream tokens, OBS
/// overlays, scripts) name FUEL_TANK_PRESSURE; rows carry OX_TANK_PRESSURE.
fn type_list_matches(list: &[String], data_type: &str) -> bool {
    list.is_empty()
        || list.iter().any(|p| {
            pattern_matches(p, data_type)
                || pattern_matches(
                    crate::telemetry_schema::canonical_type_name(&p.to_ascii_uppercase()),
                    data_type,
                )
        })
}

fn parse_list(raw: Option<&String>, name: &str, upper: bool) -> Result<Vec<String>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let mut out: Vec<String> = Vec::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !crate::auth::valid_stream_filter_item(item) {
            return Err(format!("invalid {name} entry {item:?}"));
        }
        let item = if upper {
            item.to_ascii_uppercase()
        } else {
            item.to_string()
        };
        if !out.contains(&item) {
            out.push(item);
        }
    }
    if out.len() > MAX_FILTER_ITEMS {
        return Err(format!("at most {MAX_FILTER_ITEMS} {name} entries"));
    }
    Ok(out)
}

#[cfg(test)]
#[path = "raw_stream_tests.rs"]
mod tests;
