//! Pair extra hardware (docs/integration/device-pairing.md).
//!
//! An administrator picks a hardware kind and the station shows a one-time
//! code; the device (for example the HTFP UI) enters it and receives its own
//! credential. Today every kind receives a board data upload token
//! (`auth::upload_tokens`): the same token, permission and router scope an
//! administrator issues by hand, labelled `"<kind>: <device name>"`.
//!
//! - `GET /api/pairing/device-kinds` (administrator): the kinds below;
//! - `POST /api/pairing/device-codes` (administrator) `{kind, label?, ttl_hours?}`:
//!   a new code, shown once;
//! - `GET /api/pairing/device-codes/{id}` (administrator): waiting, claimed,
//!   expired or cancelled;
//! - `DELETE /api/pairing/device-codes/{id}` or
//!   `POST /api/pairing/device-codes/{id}/cancel` (administrator): cancel;
//! - `POST /api/pairing/claim` (no sign-in) `{code, kind, device_name, device_id}`:
//!   the device redeems the code for its token.
//!
//! The claim endpoint mints credentials without a sign-in, so: codes come
//! from the system CSPRNG, only an HMAC of each (under a per-process random
//! key) is kept and compared in constant time, a code is single use and
//! lives five minutes, a handful at most are live, claims are rate limited
//! per client address and in total, and five wrong codes while any is live
//! invalidate every live code. Codes and tokens never reach the log.
//!
//! Hardware kinds are data ingress only: a paired device gains no command,
//! sequencing or launch-clock authority.
use crate::auth::{AuthFailure, PairedDevice};
use crate::state::AppState;
use axum::{
    Json, Router,
    extract::{ConnectInfo, Path as UrlPath, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ring::hmac;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

pub const KINDS_PATH: &str = "/api/pairing/device-kinds";
pub const CODES_PATH: &str = "/api/pairing/device-codes";
pub const CLAIM_PATH: &str = "/api/pairing/claim";

/// Crockford base32 without I, L, O and U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// Symbols in a code (40 bits), shown as `XXXX-XXXX`.
pub const CODE_LEN: usize = 8;
/// A code is valid this long after it is shown.
pub const CODE_TTL_MS: i64 = 5 * 60_000;
/// Codes waiting for a device at once.
pub const MAX_LIVE_CODES: usize = 4;
/// A finished code (claimed, expired, cancelled) is still reported this long.
const KEEP_FINISHED_MS: i64 = 15 * 60_000;
/// Claim attempts per client address per window.
pub const CLAIMS_PER_ADDRESS: usize = 5;
/// Claim attempts from all clients together per window.
pub const CLAIMS_TOTAL: usize = 30;
pub const CLAIM_WINDOW_MS: i64 = 60_000;
/// Wrong codes while any code is live before every live code is invalidated.
pub const WRONG_CODES_BEFORE_INVALIDATION: u32 = 5;
/// Paired token lifetime (hours): default and limits.
pub const DEFAULT_TTL_HOURS: u64 = crate::auth::UPLOAD_TOKEN_MAX_TTL_HOURS;
const LABEL_MAX: usize = 64;
const DEVICE_NAME_MAX: usize = 64;
const DEVICE_ID_MAX: usize = 128;
const CLAIM_BODY_MAX: usize = 4096;

/// One kind of extra hardware the station pairs with.
#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
pub struct DeviceKind {
    /// Sent back by the device in its claim.
    pub kind: &'static str,
    pub label: &'static str,
    /// What its credential may do (permission field names).
    pub permissions: &'static [&'static str],
    pub description: &'static str,
    /// Shown beside the code: where the operator types it.
    pub instructions: &'static str,
}

/// The registry. A new kind is one entry here (and its permissions' scope).
pub const KINDS: &[DeviceKind] = &[DeviceKind {
    kind: "HTFP",
    label: "HTFP test-fire data board",
    permissions: &["upload_board_data"],
    description: "The external test-fire data board and its desktop UI (analog_tears). It streams live load and pressure data and uploads its launch files; data only: it never sequences, sets the launch clock or decides anything.",
    instructions: "Enter this code in the HTFP UI: Pair with station.",
}];

/// The kinds of hardware paired with this station now: an unexpired upload
/// token a device of that kind received by pairing exists. Revoking the
/// token (or its expiry) unpairs; pairing again pairs.
pub async fn paired_kinds(state: &AppState) -> std::collections::BTreeSet<String> {
    match state.auth.list_upload_tokens(&state.auth_db).await {
        Ok(tokens) => tokens
            .into_iter()
            .filter_map(|token| token.paired.map(|device| device.kind))
            .collect(),
        Err(error) => {
            log::warn!("paired devices unavailable: {error:?}");
            Default::default()
        }
    }
}

pub fn kind(name: &str) -> Option<&'static DeviceKind> {
    KINDS.iter().find(|k| k.kind == name)
}

/// The canonical form of a typed code: upper case, dashes and spaces
/// dropped, O read as 0 and I/L as 1. None unless exactly eight symbols.
pub fn normalize(input: &str) -> Option<String> {
    if input.len() > 4 * CODE_LEN {
        return None;
    }
    let mut out = String::with_capacity(CODE_LEN);
    for c in input.chars() {
        if c == '-' || c.is_whitespace() {
            continue;
        }
        let c = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        if !c.is_ascii() || !ALPHABET.contains(&(c as u8)) || out.len() == CODE_LEN {
            return None;
        }
        out.push(c);
    }
    (out.len() == CODE_LEN).then_some(out)
}

/// `XXXX-XXXX`.
pub fn display(code: &str) -> String {
    format!("{}-{}", &code[..CODE_LEN / 2], &code[CODE_LEN / 2..])
}

fn random(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .expect("secure random failure");
    bytes
}

/// Eight symbols from 40 random bits.
fn new_code() -> String {
    let bits = random(5)
        .iter()
        .fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
    (0..CODE_LEN)
        .map(|i| ALPHABET[((bits >> (5 * (CODE_LEN - 1 - i))) & 31) as usize] as char)
        .collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Waiting,
    /// Matched; the token is being issued.
    Claiming,
    Claimed {
        device_name: String,
        claimed_at_ms: i64,
        token_id: String,
    },
    Cancelled {
        reason: &'static str,
        at_ms: i64,
    },
}

struct Code {
    id: String,
    tag: hmac::Tag,
    kind: &'static DeviceKind,
    label: Option<String>,
    issuer: String,
    ttl_hours: u64,
    expires_at_ms: i64,
    phase: Phase,
}
impl Code {
    fn live(&self, now: i64) -> bool {
        self.phase == Phase::Waiting && now < self.expires_at_ms
    }
    /// When it stopped waiting, if it has.
    fn finished_at(&self, now: i64) -> Option<i64> {
        match &self.phase {
            Phase::Waiting if now >= self.expires_at_ms => Some(self.expires_at_ms),
            Phase::Waiting | Phase::Claiming => None,
            Phase::Claimed { claimed_at_ms, .. } => Some(*claimed_at_ms),
            Phase::Cancelled { at_ms, .. } => Some(*at_ms),
        }
    }
    fn view(&self, now: i64) -> CodeStatus {
        let (state, device_name, claimed_at_ms, token_id, reason) = match &self.phase {
            Phase::Waiting | Phase::Claiming if now >= self.expires_at_ms => {
                ("expired", None, None, None, None)
            }
            Phase::Waiting | Phase::Claiming => ("waiting", None, None, None, None),
            Phase::Claimed {
                device_name,
                claimed_at_ms,
                token_id,
            } => (
                "claimed",
                Some(device_name.clone()),
                Some(*claimed_at_ms),
                Some(token_id.clone()),
                None,
            ),
            Phase::Cancelled { reason, .. } => ("cancelled", None, None, None, Some(*reason)),
        };
        CodeStatus {
            id: self.id.clone(),
            kind: self.kind.kind,
            label: self.label.clone(),
            state,
            expires_at_ms: self.expires_at_ms,
            expires_in_ms: (self.expires_at_ms - now).max(0),
            device_name,
            claimed_at_ms,
            token_id,
            reason: reason.map(str::to_owned),
        }
    }
}

/// `POST /api/pairing/device-codes`: the code, shown once.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CreatedCode {
    pub id: String,
    /// `XXXX-XXXX`.
    pub code: String,
    pub kind: &'static str,
    pub label: Option<String>,
    pub expires_at_ms: i64,
    /// From the station's clock, for a countdown on a device whose clock differs.
    pub expires_in_ms: i64,
    /// Lifetime of the token the device will receive.
    pub ttl_hours: u64,
    pub instructions: &'static str,
}

/// `GET /api/pairing/device-codes/{id}`.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CodeStatus {
    pub id: String,
    pub kind: &'static str,
    pub label: Option<String>,
    /// `waiting`, `claimed`, `expired` or `cancelled`.
    pub state: &'static str,
    pub expires_at_ms: i64,
    pub expires_in_ms: i64,
    pub device_name: Option<String>,
    pub claimed_at_ms: Option<i64>,
    /// The upload token the device received (its public id).
    pub token_id: Option<String>,
    /// Why a code was cancelled.
    pub reason: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum CreateError {
    TooMany,
}

/// The outcome of a code typed on a device.
#[derive(Debug, PartialEq)]
pub enum Redeem {
    Matched {
        id: String,
        issuer: String,
        ttl_hours: u64,
    },
    /// Wrong, expired, used, cancelled or for another kind: one answer.
    Invalid {
        /// Wrong codes counted toward the invalidation (0: none was live).
        wrong: u32,
        /// Live codes this attempt invalidated.
        invalidated: usize,
    },
}

const BRUTE_FORCE_REASON: &str = "Too many wrong codes were entered on devices; show a new code.";
const CANCELLED_REASON: &str = "Cancelled by an administrator.";
const ISSUE_FAILED_REASON: &str = "The station could not issue the device's token.";

#[derive(Default)]
struct Inner {
    codes: Vec<Code>,
    by_address: HashMap<String, VecDeque<i64>>,
    total: VecDeque<i64>,
    wrong: u32,
    #[cfg(test)]
    audit: Vec<String>,
}

/// Live codes and claim limits (in `AppState`; lost on restart, as codes
/// last five minutes).
pub struct Registry {
    key: hmac::Key,
    inner: Mutex<Inner>,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, &random(32)),
            inner: Mutex::default(),
        }
    }
}

impl Registry {
    fn prune(inner: &mut Inner, now: i64) {
        inner.codes.retain(|c| {
            c.finished_at(now)
                .is_none_or(|at| now - at < KEEP_FINISHED_MS)
        });
        if !inner.codes.iter().any(|c| c.live(now)) {
            inner.wrong = 0;
        }
        let since = now - CLAIM_WINDOW_MS;
        while inner.total.front().is_some_and(|t| *t <= since) {
            inner.total.pop_front();
        }
        inner.by_address.retain(|_, times| {
            while times.front().is_some_and(|t| *t <= since) {
                times.pop_front();
            }
            !times.is_empty()
        });
    }

    /// Records one audit line: the station log (and, in tests, a list the
    /// tests search for secrets). Callers never pass a code or a token.
    fn audit(&self, inner: &mut Inner, warn: bool, line: String) {
        if warn {
            log::warn!("Device pairing: {line}");
        } else {
            log::info!("Device pairing: {line}");
        }
        #[cfg(test)]
        inner.audit.push(line);
        #[cfg(not(test))]
        let _ = inner;
    }

    pub fn create(
        &self,
        kind: &'static DeviceKind,
        label: Option<String>,
        issuer: &str,
        ttl_hours: u64,
        now: i64,
    ) -> Result<CreatedCode, CreateError> {
        let mut inner = self.inner.lock().unwrap();
        Self::prune(&mut inner, now);
        if inner.codes.iter().filter(|c| c.live(now)).count() >= MAX_LIVE_CODES {
            return Err(CreateError::TooMany);
        }
        let code = loop {
            let code = new_code();
            let tag = hmac::sign(&self.key, code.as_bytes());
            // Never two live codes alike.
            if !inner.codes.iter().any(|c| {
                c.live(now) && hmac::verify(&self.key, code.as_bytes(), c.tag.as_ref()).is_ok()
            }) {
                break (code, tag);
            }
        };
        let id: String = random(8).iter().map(|b| format!("{b:02x}")).collect();
        let expires_at_ms = now + CODE_TTL_MS;
        inner.codes.push(Code {
            id: id.clone(),
            tag: code.1,
            kind,
            label: label.clone(),
            issuer: issuer.to_owned(),
            ttl_hours,
            expires_at_ms,
            phase: Phase::Waiting,
        });
        self.audit(
            &mut inner,
            false,
            format!(
                "code {id} for {} created by {issuer:?}{} (valid 5 min, token {ttl_hours} h)",
                kind.kind,
                label
                    .as_deref()
                    .map(|l| format!(" labelled {l:?}"))
                    .unwrap_or_default()
            ),
        );
        Ok(CreatedCode {
            id,
            code: display(&code.0),
            kind: kind.kind,
            label,
            expires_at_ms,
            expires_in_ms: CODE_TTL_MS,
            ttl_hours,
            instructions: kind.instructions,
        })
    }

    pub fn status(&self, id: &str, now: i64) -> Option<CodeStatus> {
        let mut inner = self.inner.lock().unwrap();
        Self::prune(&mut inner, now);
        inner.codes.iter().find(|c| c.id == id).map(|c| c.view(now))
    }

    /// Cancels a waiting code; any other state is left as it is.
    pub fn cancel(&self, id: &str, by: &str, now: i64) -> Option<CodeStatus> {
        let mut inner = self.inner.lock().unwrap();
        Self::prune(&mut inner, now);
        let code = inner.codes.iter_mut().find(|c| c.id == id)?;
        let cancelled = code.live(now);
        if cancelled {
            code.phase = Phase::Cancelled {
                reason: CANCELLED_REASON,
                at_ms: now,
            };
        }
        let view = code.view(now);
        if cancelled {
            self.audit(&mut inner, false, format!("code {id} cancelled by {by:?}"));
        }
        Some(view)
    }

    /// Counts one claim attempt from `address`; `Err(retry_after_ms)` when
    /// this address or all clients together are over their limit.
    pub fn admit(&self, address: &str, now: i64) -> Result<(), i64> {
        let mut inner = self.inner.lock().unwrap();
        Self::prune(&mut inner, now);
        let mut retry = None::<i64>;
        if let Some(times) = inner.by_address.get(address)
            && times.len() >= CLAIMS_PER_ADDRESS
        {
            retry = Some(times[times.len() - CLAIMS_PER_ADDRESS] + CLAIM_WINDOW_MS - now);
        }
        if inner.total.len() >= CLAIMS_TOTAL {
            let total = inner.total[inner.total.len() - CLAIMS_TOTAL] + CLAIM_WINDOW_MS - now;
            retry = Some(retry.map_or(total, |r| r.max(total)));
        }
        if let Some(retry) = retry {
            return Err(retry.max(1));
        }
        inner
            .by_address
            .entry(address.to_owned())
            .or_default()
            .push_back(now);
        inner.total.push_back(now);
        Ok(())
    }

    /// Checks a typed code against every live code of `kind`. A match is
    /// used up at once (single use).
    pub fn redeem(&self, typed: &str, kind: &str, address: &str, now: i64) -> Redeem {
        let mut inner = self.inner.lock().unwrap();
        Self::prune(&mut inner, now);
        let normalized = normalize(typed);
        let mut found = None;
        if let Some(code) = &normalized {
            // Every live code is checked (constant-time HMAC compare each).
            for (index, c) in inner.codes.iter().enumerate() {
                let same = hmac::verify(&self.key, code.as_bytes(), c.tag.as_ref()).is_ok();
                if same && c.live(now) && c.kind.kind == kind && found.is_none() {
                    found = Some(index);
                }
            }
        }
        if let Some(index) = found {
            let code = &mut inner.codes[index];
            code.phase = Phase::Claiming;
            return Redeem::Matched {
                id: code.id.clone(),
                issuer: code.issuer.clone(),
                ttl_hours: code.ttl_hours,
            };
        }
        let live = inner.codes.iter().filter(|c| c.live(now)).count();
        if live == 0 {
            self.audit(
                &mut inner,
                true,
                format!("invalid code from {address} (no code is live)"),
            );
            return Redeem::Invalid {
                wrong: 0,
                invalidated: 0,
            };
        }
        inner.wrong += 1;
        let wrong = inner.wrong;
        self.audit(
            &mut inner,
            true,
            format!(
                "invalid code from {address} ({wrong} of {WRONG_CODES_BEFORE_INVALIDATION} wrong while a code is live)"
            ),
        );
        let mut invalidated = 0;
        if wrong >= WRONG_CODES_BEFORE_INVALIDATION {
            for c in inner.codes.iter_mut().filter(|c| c.live(now)) {
                c.phase = Phase::Cancelled {
                    reason: BRUTE_FORCE_REASON,
                    at_ms: now,
                };
                invalidated += 1;
            }
            inner.wrong = 0;
            self.audit(
                &mut inner,
                true,
                format!(
                    "{invalidated} live code(s) invalidated after {wrong} wrong codes (possible guessing; last from {address})"
                ),
            );
        }
        Redeem::Invalid { wrong, invalidated }
    }

    fn finish(&self, id: &str, outcome: Result<(&str, &str), ()>, line: String, now: i64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(code) = inner.codes.iter_mut().find(|c| c.id == id) {
            code.phase = match outcome {
                Ok((device_name, token_id)) => Phase::Claimed {
                    device_name: device_name.to_owned(),
                    claimed_at_ms: now,
                    token_id: token_id.to_owned(),
                },
                Err(()) => Phase::Cancelled {
                    reason: ISSUE_FAILED_REASON,
                    at_ms: now,
                },
            };
        }
        self.audit(&mut inner, outcome.is_err(), line);
    }

    #[cfg(test)]
    pub(crate) fn audit_lines(&self) -> Vec<String> {
        self.inner.lock().unwrap().audit.clone()
    }
}

// ---------------------------------------------------------------------------
// HTTP

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(KINDS_PATH, get(kinds))
        .route(CODES_PATH, post(create))
        .route("/api/pairing/device-codes/{id}", get(status).delete(cancel))
        .route("/api/pairing/device-codes/{id}/cancel", post(cancel))
        .route(CLAIM_PATH, post(claim))
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({"status": "error", "code": code, "message": message})),
    )
        .into_response()
}

async fn kinds(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = crate::admin::administrator(&state, &headers).await {
        return response;
    }
    Json(KINDS).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    kind: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    ttl_hours: Option<u64>,
}

async fn create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<CreateRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let principal = match crate::admin::administrator(&state, &headers).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let Json(request) = match body {
        Ok(body) => body,
        Err(err) => return error(StatusCode::BAD_REQUEST, "invalid_request", &err.body_text()),
    };
    let Some(kind) = kind(&request.kind) else {
        return error(
            StatusCode::BAD_REQUEST,
            "unknown_kind",
            "This station does not pair with that kind of hardware.",
        );
    };
    let label = request
        .label
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty());
    if label
        .as_ref()
        .is_some_and(|l| l.chars().count() > LABEL_MAX || l.chars().any(char::is_control))
    {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "The label must be at most 64 characters without control characters.",
        );
    }
    let ttl_hours = request.ttl_hours.unwrap_or(DEFAULT_TTL_HOURS);
    if !(crate::auth::UPLOAD_TOKEN_MIN_TTL_HOURS..=crate::auth::UPLOAD_TOKEN_MAX_TTL_HOURS)
        .contains(&ttl_hours)
    {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "ttl_hours must be 1-8760 (one hour to 365 days).",
        );
    }
    let issuer = principal.username.unwrap_or_default();
    match state
        .device_pairing
        .create(kind, label, &issuer, ttl_hours, now_ms())
    {
        Ok(created) => {
            let mut response = Json(created).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(CreateError::TooMany) => error(
            StatusCode::CONFLICT,
            "too_many_codes",
            "Four pairing codes are already waiting; cancel one or let it expire.",
        ),
    }
}

async fn status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(response) = crate::admin::administrator(&state, &headers).await {
        return response;
    }
    match state.device_pairing.status(&id, now_ms()) {
        Some(view) => Json(view).into_response(),
        None => error(StatusCode::NOT_FOUND, "not_found", "No such pairing code."),
    }
}

async fn cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let principal = match crate::admin::administrator(&state, &headers).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let by = principal.username.unwrap_or_default();
    match state.device_pairing.cancel(&id, &by, now_ms()) {
        Some(view) => Json(view).into_response(),
        None => error(StatusCode::NOT_FOUND, "not_found", "No such pairing code."),
    }
}

#[derive(Debug, Deserialize)]
struct ClaimRequest {
    code: String,
    kind: String,
    device_name: String,
    device_id: String,
}

/// `POST /api/pairing/claim`: the device's answer.
#[derive(Debug, Serialize)]
pub struct Claimed {
    pub token: String,
    pub token_id: String,
    pub kind: &'static str,
    pub expires_at_ms: i64,
    pub station_id: String,
    pub station_name: String,
    /// SHA-256 (hex) of the station's HTTPS leaf certificate (DER); null
    /// when HTTPS is off.
    pub tls_cert_sha256: Option<String>,
    pub http_port: u16,
    pub https_port: Option<u16>,
}

const INVALID_MESSAGE: &str =
    "This pairing code is not valid. Ask the station's administrator to show a new code.";

/// The client address the per-address limit counts (the TCP peer; a proxy's
/// forwarding headers are not trusted).
fn client_address(request: &Request) -> String {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| "unknown".to_owned(), |c| c.0.ip().to_string())
}

fn valid_device_name(name: &str) -> bool {
    let count = name.chars().count();
    (1..=DEVICE_NAME_MAX).contains(&count) && !name.chars().any(char::is_control)
}

fn valid_device_id(id: &str) -> bool {
    (1..=DEVICE_ID_MAX).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
}

async fn claim(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let address = client_address(&request);
    let now = now_ms();
    if let Err(retry_after_ms) = state.device_pairing.admit(&address, now) {
        log::debug!("Device pairing: claim from {address} refused (rate limit)");
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({
                "status": "error",
                "code": "rate_limited",
                "message": "Too many pairing attempts; wait and try again.",
                "retry_after_ms": retry_after_ms,
            })),
        )
            .into_response();
        let seconds = (retry_after_ms + 999) / 1000;
        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), CLAIM_BODY_MAX).await else {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "The claim is too large.",
        );
    };
    let Ok(body) = serde_json::from_slice::<ClaimRequest>(&bytes) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Send JSON {code, kind, device_name, device_id}.",
        );
    };
    let device_name = body.device_name.trim().to_owned();
    let device_id = body.device_id.trim().to_owned();
    let Some(kind) = kind(&body.kind) else {
        return error(
            StatusCode::BAD_REQUEST,
            "unknown_kind",
            "This station does not pair with that kind of hardware.",
        );
    };
    if !valid_device_name(&device_name) || !valid_device_id(&device_id) {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "device_name must be 1-64 characters without control characters; device_id 1-128 printable ASCII characters without spaces.",
        );
    }
    let (id, issuer, ttl_hours) = match state
        .device_pairing
        .redeem(&body.code, kind.kind, &address, now)
    {
        Redeem::Matched {
            id,
            issuer,
            ttl_hours,
        } => (id, issuer, ttl_hours),
        Redeem::Invalid { .. } => {
            return error(
                StatusCode::FORBIDDEN,
                "pairing_code_invalid",
                INVALID_MESSAGE,
            );
        }
    };
    let device = PairedDevice {
        kind: kind.kind.to_owned(),
        device_name: device_name.clone(),
        device_id: device_id.clone(),
    };
    match state
        .auth
        .issue_paired_upload_token(&state.auth_db, &issuer, device, Some(ttl_hours))
        .await
    {
        Ok((grant, revoked)) => {
            state.device_pairing.finish(
                &id,
                Ok((&device_name, &grant.id)),
                format!(
                    "code {id} claimed by {} device {device_name:?} (id {device_id:?}) from {address}; upload token {} issued for {issuer:?}, {revoked} earlier token(s) of this device revoked",
                    kind.kind, grant.id
                ),
                now,
            );
            let published = crate::web_server::published();
            let mut response = Json(Claimed {
                token: grant.token,
                token_id: grant.id,
                kind: kind.kind,
                expires_at_ms: grant.expires_at_ms,
                station_id: station_id(),
                station_name: crate::host_power::station_name(),
                tls_cert_sha256: published.tls_cert_sha256,
                http_port: published.http_port,
                https_port: published.https_port,
            })
            .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(failure) => {
            let reason = match &failure {
                AuthFailure::Unauthorized(m)
                | AuthFailure::Forbidden(m)
                | AuthFailure::Internal(m) => m.clone(),
            };
            state.device_pairing.finish(
                &id,
                Err(()),
                format!("code {id} matched but no token was issued: {reason}"),
                now,
            );
            match failure {
                AuthFailure::Internal(_) => error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "pairing_failed",
                    "The station could not issue the token; show a new code and try again.",
                ),
                _ => error(
                    StatusCode::FORBIDDEN,
                    "pairing_code_invalid",
                    INVALID_MESSAGE,
                ),
            }
        }
    }
}

/// The paired installation's station id, else this station's role.
fn station_id() -> String {
    crate::station_pairing::public()
        .map(|p| p.station_id)
        .unwrap_or_else(|| {
            if crate::rrls::is_rrls() {
                "rrls".into()
            } else {
                "primary".into()
            }
        })
}

#[cfg(test)]
mod tests;
