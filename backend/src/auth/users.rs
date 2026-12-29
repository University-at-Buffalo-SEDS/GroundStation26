//! Username normalization, user file handling and admin routes.

use super::*;

pub(super) fn normalize_username(username: &str) -> String {
    username.trim().to_ascii_lowercase()
}
pub(super) fn cleanup_expired_login_challenges() {
    let cutoff = now_ms() - LOGIN_CHALLENGE_TTL_MS;
    if let Ok(mut challenges) = PENDING_LOGIN_CHALLENGES.lock() {
        challenges.retain(|_, challenge| challenge.issued_at_ms >= cutoff);
    }
}
pub(super) fn consume_login_challenge(
    challenge_id: &str,
    expected_username_normalized: &str,
) -> Result<PendingLoginChallenge, AuthFailure> {
    cleanup_expired_login_challenges();
    let challenge = PENDING_LOGIN_CHALLENGES
        .lock()
        .map_err(|_| AuthFailure::Internal("failed to access login challenges".to_string()))?
        .remove(challenge_id)
        .ok_or_else(|| AuthFailure::Unauthorized("invalid username or password".to_string()))?;

    if challenge.username_normalized != expected_username_normalized {
        return Err(AuthFailure::Unauthorized(
            "invalid username or password".to_string(),
        ));
    }
    if challenge.issued_at_ms + LOGIN_CHALLENGE_TTL_MS < now_ms() {
        return Err(AuthFailure::Unauthorized(
            "invalid username or password".to_string(),
        ));
    }
    Ok(challenge)
}
pub(super) fn auth_proof_message(
    username_normalized: &str,
    challenge_id: &str,
    server_nonce_b64: &str,
    client_nonce_b64: &str,
    remember_me: bool,
) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&AuthProofPayload {
        username: username_normalized,
        challenge_id,
        server_nonce_b64,
        client_nonce_b64,
        remember_me,
    })
    .map_err(|e| e.to_string())
}
pub(super) fn verify_login_proof(
    record: &PasswordHashRecord,
    username_normalized: &str,
    challenge_id: &str,
    server_nonce_b64: &str,
    client_nonce_b64: &str,
    remember_me: bool,
    proof_b64: &str,
) -> Result<(), String> {
    if record.algorithm != default_password_algorithm() {
        return Err("unsupported password hash algorithm".to_string());
    }
    let verifier = B64
        .decode(record.hash_b64.as_bytes())
        .map_err(|e| e.to_string())?;
    let message = auth_proof_message(
        username_normalized,
        challenge_id,
        server_nonce_b64,
        client_nonce_b64,
        remember_me,
    )?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, &verifier);
    let provided = URL_SAFE_NO_PAD
        .decode(proof_b64.as_bytes())
        .map_err(|e| e.to_string())?;
    hmac::verify(&key, &message, &provided).map_err(|_| "invalid login proof".to_string())
}
#[allow(dead_code)]
pub fn create_password_hash(password: &str) -> Result<PasswordHashRecord, String> {
    let salt = generate_random_bytes(16);
    let hash = derive_pbkdf2(password.as_bytes(), &salt, DEFAULT_PBKDF2_ITERATIONS)?;
    Ok(PasswordHashRecord {
        algorithm: default_password_algorithm(),
        iterations: DEFAULT_PBKDF2_ITERATIONS,
        salt_b64: B64.encode(salt),
        hash_b64: B64.encode(hash),
    })
}
#[allow(dead_code)]
pub(super) fn derive_pbkdf2(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
) -> Result<[u8; PBKDF2_OUTPUT_LEN], String> {
    let mut out = [0u8; PBKDF2_OUTPUT_LEN];
    let iterations = NonZeroU32::new(iterations.max(1))
        .ok_or_else(|| "invalid PBKDF2 iteration count".to_string())?;
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        salt,
        password,
        &mut out,
    );
    Ok(out)
}
pub(super) fn intersect_commands(source: &[String], destination: &[String]) -> Vec<String> {
    if source.is_empty() {
        destination.to_vec()
    } else if destination.is_empty() {
        source.to_vec()
    } else {
        source
            .iter()
            .filter(|c| destination.contains(c))
            .cloned()
            .collect()
    }
}
/// Watch tokens: `gsw1.` + 32 random bytes. Only a SHA-256 digest is
/// stored, so the sessions table never holds a usable watch credential.
pub const WATCH_TOKEN_PREFIX: &str = "gsw1.";
pub(super) const WATCH_ROW_PREFIX: &str = "gsw1h:";
/// `watch|<device id>|<parent session fingerprint>`
pub(super) const WATCH_SESSION_PREFIX: &str = "watch|";
pub const WATCH_SESSION_TYPE: &str = "watch";
/// Most commands one watch token may carry: the watch Actions page offers
/// every watch-eligible command of the mode (plus the per-page buttons).
pub const MAX_WATCH_COMMANDS: usize = 64;
/// Upper bound on a watch token's life, even with a longer session TTL.
pub(super) const WATCH_TOKEN_MAX_TTL_SECONDS: u64 = 60 * 60 * 24 * 30;
pub(super) const NO_WATCH_COMMANDS: &str = "__no_watch_commands__";
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WatchTokenGrant {
    pub token: String,
    pub device_id: String,
    pub expires_at_ms: i64,
    pub commands: Vec<String>,
    /// The watch may join voice chat (`/api/voice/ws`). Only for an account
    /// with the voice transmit permission, rechecked on every use.
    pub voice: bool,
}
/// Stored grant: the plain command array (no voice), or
/// `{"commands":[…],"voice":true}` when voice chat was granted.
pub(super) fn watch_grant_json(commands: &[String], voice: bool) -> serde_json::Result<String> {
    if voice {
        serde_json::to_string(&serde_json::json!({"commands": commands, "voice": true}))
    } else {
        serde_json::to_string(commands)
    }
}
pub(super) fn parse_watch_grant(json: &str) -> (Vec<String>, bool) {
    #[derive(Deserialize)]
    struct Grant {
        #[serde(default)]
        commands: Vec<String>,
        #[serde(default)]
        voice: bool,
    }
    if let Ok(commands) = serde_json::from_str::<Vec<String>>(json) {
        return (commands, false);
    }
    serde_json::from_str::<Grant>(json)
        .map(|g| (g.commands, g.voice))
        .unwrap_or_default()
}
/// Groups a voice participant with the other devices of the same person:
/// a phone session's own fingerprint, or for a watch token the fingerprint of
/// the phone session that issued it. Voice chat never relays audio between
/// members of one group (no echo loop between a phone and its watch).
pub async fn voice_device_group(db: &SqlitePool, token: &str) -> String {
    if !is_watch_token(token) {
        return token_fingerprint(token);
    }
    let session_type: Option<String> =
        sqlx::query_scalar("SELECT session_type FROM auth_sessions WHERE token = ? LIMIT 1")
            .bind(watch_row_key(token))
            .fetch_optional(db)
            .await
            .ok()
            .flatten();
    session_type
        .as_deref()
        .and_then(|t| t.strip_prefix(WATCH_SESSION_PREFIX))
        .and_then(|rest| rest.rsplit_once('|'))
        .map(|(_, parent)| parent.to_string())
        // Unknown issuer: a group of its own, so nothing is suppressed.
        .unwrap_or_else(|| format!("watch:{}", token_fingerprint(token)))
}
pub fn is_watch_token(token: &str) -> bool {
    token.trim().starts_with(WATCH_TOKEN_PREFIX)
}
pub(super) fn sha256_hex(text: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
pub(super) fn watch_row_key(token: &str) -> String {
    format!("{WATCH_ROW_PREFIX}{}", sha256_hex(token.trim()))
}
/// Account and paired sessions: `gsa1h:<hex>`.
pub(super) const SESSION_ROW_PREFIX: &str = "gsa1h:";
/// Every `auth_sessions.token` value starts with one of these: the table
/// holds only SHA-256 digests, never a token.
const ROW_KEY_PREFIXES: [&str; 4] = [
    SESSION_ROW_PREFIX,
    STREAM_ROW_PREFIX,
    WATCH_ROW_PREFIX,
    super::upload_tokens::UPLOAD_ROW_PREFIX,
];
/// The `auth_sessions.token` value (primary key) for a presented token: its
/// SHA-256 digest. Issue, lookup, logout, revoke and expiry all use this.
pub fn session_row_key(token: &str) -> String {
    let token = token.trim();
    if is_stream_token(token) {
        stream_row_key(token)
    } else if is_watch_token(token) {
        watch_row_key(token)
    } else if is_upload_token(token) {
        super::upload_tokens::upload_row_key(token)
    } else {
        format!("{SESSION_ROW_PREFIX}{}", sha256_hex(token))
    }
}
fn is_row_key(stored: &str) -> bool {
    ROW_KEY_PREFIXES.iter().any(|p| stored.starts_with(p))
}
/// One-time, idempotent startup migration: rows written before session
/// tokens were hashed hold the raw token; replace each with its digest. The
/// digest is what the holder's token now looks up, so nobody is signed out,
/// and paired-session tombstones (logout of a portable session) stay in
/// force. Digest rows are left alone, so a second run changes nothing.
/// Returns how many rows were rewritten; no token is logged.
pub async fn hash_raw_session_rows(db: &SqlitePool) -> Result<u64, sqlx::Error> {
    // Take the write lock at once: a second station process starting at the
    // same moment waits for it instead of failing on a lock upgrade.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let stored: Vec<String> = sqlx::query_scalar("SELECT token FROM auth_sessions")
        .fetch_all(&mut *tx)
        .await?;
    let mut rewritten = 0;
    for raw in stored.iter().filter(|t| !is_row_key(t)) {
        let key = session_row_key(raw);
        // A digest row for the same token already exists (a downgrade, then
        // an upgrade again): keep one row, revoked if either row is revoked,
        // so a paired session signed out on the older build stays out.
        sqlx::query(
            "UPDATE auth_sessions SET session_type='revoked', can_view_data=0, can_send_commands=0, \
             expires_at_ms=MAX(expires_at_ms, (SELECT expires_at_ms FROM auth_sessions WHERE token = ?)) \
             WHERE token = ? AND EXISTS(SELECT 1 FROM auth_sessions WHERE token = ? AND session_type='revoked')",
        )
        .bind(raw)
        .bind(&key)
        .bind(raw)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM auth_sessions WHERE token = ? AND EXISTS(SELECT 1 FROM auth_sessions WHERE token = ?)")
            .bind(raw)
            .bind(&key)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE auth_sessions SET token = ? WHERE token = ?")
            .bind(&key)
            .bind(raw)
            .execute(&mut *tx)
            .await?;
        rewritten += 1;
    }
    tx.commit().await?;
    Ok(rewritten)
}
/// Identifies the phone session that issued a watch token without storing it.
pub(super) fn token_fingerprint(token: &str) -> String {
    sha256_hex(token.trim())[..32].to_string()
}
pub(super) fn valid_watch_device_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
/// Deduplicated, order-preserving, at most [`MAX_WATCH_COMMANDS`].
pub(super) fn grant_watch_commands(
    requested: &[String],
    allowed: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for cmd in requested {
        let cmd = cmd.trim();
        if cmd.is_empty() || cmd.len() > 64 || out.iter().any(|c| c == cmd) || !allowed(cmd) {
            continue;
        }
        out.push(cmd.to_string());
        if out.len() == MAX_WATCH_COMMANDS {
            break;
        }
    }
    out
}
pub(super) async fn revoke_watch_children(
    db: &SqlitePool,
    parent_token: &str,
) -> Result<(), AuthFailure> {
    if parent_token.trim().is_empty() {
        return Ok(());
    }
    let suffix = format!("|{}", token_fingerprint(parent_token));
    sqlx::query(
        "DELETE FROM auth_sessions WHERE substr(session_type, 1, ?) = ? AND substr(session_type, -?) = ?",
    )
    .bind(WATCH_SESSION_PREFIX.len() as i64)
    .bind(WATCH_SESSION_PREFIX)
    .bind(suffix.len() as i64)
    .bind(&suffix)
    .execute(db)
    .await
    .map_err(|e| AuthFailure::Internal(format!("failed to revoke watch tokens: {e}")))?;
    Ok(())
}
pub(super) fn generate_token() -> String {
    URL_SAFE_NO_PAD.encode(generate_random_bytes(32))
}
pub(super) fn generate_random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    let rng = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&rng, &mut bytes).expect("secure random failure");
    bytes
}
pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
pub(super) fn default_users_file_version() -> u32 {
    USERS_FILE_VERSION
}
pub(super) fn default_session_ttl_seconds() -> u64 {
    DEFAULT_SESSION_TTL_SECONDS
}
pub(super) fn default_password_algorithm() -> String {
    "pbkdf2_sha256".to_string()
}
// ---------------------------------------------------------------------------
// Stream viewer tokens (docs/backend/raw-stream-feed.md)

/// Stream viewer tokens: `gss1.` + 32 random bytes. Only a SHA-256 digest is
/// stored (`gss1h:<hex>`), so the sessions table never holds the credential.
pub const STREAM_TOKEN_PREFIX: &str = "gss1.";
pub(super) const STREAM_ROW_PREFIX: &str = "gss1h:";
/// `stream|<public id>`
pub(super) const STREAM_SESSION_PREFIX: &str = "stream|";
pub const STREAM_TOKEN_SCOPE_MESSAGE: &str = "stream viewer tokens only read the raw stream feed";
pub const STREAM_TOKEN_MIN_TTL_HOURS: u64 = 1;
pub const STREAM_TOKEN_MAX_TTL_HOURS: u64 = 8760;
pub const STREAM_TOKEN_DEFAULT_TTL_HOURS: u64 = 720;
pub(super) const STREAM_LABEL_MAX: usize = 80;
pub(super) const STREAM_SCOPE_MAX_ITEMS: usize = 64;
pub fn is_stream_token(token: &str) -> bool {
    token.trim().starts_with(STREAM_TOKEN_PREFIX)
}
pub(super) fn stream_row_key(token: &str) -> String {
    format!("{STREAM_ROW_PREFIX}{}", sha256_hex(token.trim()))
}
/// What a stream viewer token may read: filters the feed can only narrow.
/// Empty lists mean every type / every sender.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StreamScope {
    pub label: String,
    #[serde(default)]
    pub types: Vec<String>,
    #[serde(default)]
    pub senders: Vec<String>,
    /// Per-stream rate cap (Hz) the token can never exceed.
    #[serde(default)]
    pub max_hz: Option<f64>,
}
impl StreamScope {
    /// Trims, deduplicates and bounds the scope; refuses malformed entries.
    pub fn normalized(mut self) -> Result<Self, String> {
        self.label = self.label.trim().to_string();
        if self.label.is_empty() || self.label.chars().count() > STREAM_LABEL_MAX {
            return Err(format!("label must be 1-{STREAM_LABEL_MAX} characters"));
        }
        if self.label.chars().any(char::is_control) {
            return Err("label must not contain control characters".into());
        }
        for (name, list) in [("types", &mut self.types), ("senders", &mut self.senders)] {
            let mut out: Vec<String> = Vec::new();
            for item in list.iter() {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if !valid_stream_filter_item(item) {
                    return Err(format!("invalid {name} entry {item:?}"));
                }
                if !out.iter().any(|seen| seen == item) {
                    out.push(item.to_string());
                }
            }
            if out.len() > STREAM_SCOPE_MAX_ITEMS {
                return Err(format!("at most {STREAM_SCOPE_MAX_ITEMS} {name} entries"));
            }
            *list = out;
        }
        if let Some(hz) = self.max_hz
            && !(hz.is_finite() && (0.1..=1000.0).contains(&hz))
        {
            return Err("max_hz must be 0.1-1000".into());
        }
        Ok(self)
    }
}
/// `A-Z a-z 0-9 _ - . @ :` with an optional trailing `*` (prefix match).
pub fn valid_stream_filter_item(item: &str) -> bool {
    let body = item.strip_suffix('*').unwrap_or(item);
    (1..=64).contains(&item.len())
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@' | b':'))
}
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StreamTokenGrant {
    pub id: String,
    /// Shown once; only its digest is stored.
    pub token: String,
    pub label: String,
    pub issuer: String,
    pub created_ms: i64,
    pub expires_at_ms: i64,
    pub types: Vec<String>,
    pub senders: Vec<String>,
    pub max_hz: Option<f64>,
}
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StreamTokenInfo {
    pub id: String,
    pub label: String,
    pub issuer: String,
    pub created_ms: i64,
    pub expires_at_ms: i64,
    pub types: Vec<String>,
    pub senders: Vec<String>,
    pub max_hz: Option<f64>,
}
/// A valid stream viewer token: its public id, scope and expiry.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamGrant {
    pub id: String,
    pub issuer: String,
    pub scope: StreamScope,
    pub expires_at_ms: i64,
}
pub(super) fn valid_stream_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
impl AuthManager {
    /// Issues a stream viewer token. Only a signed-in application
    /// administrator (never a watch or stream token) may issue one.
    pub async fn issue_stream_token(
        &self,
        db: &SqlitePool,
        issuer: &AuthPrincipal,
        scope: StreamScope,
        ttl_hours: Option<u64>,
    ) -> Result<StreamTokenGrant, AuthFailure> {
        if !issuer.is_admin() {
            return Err(AuthFailure::Forbidden(
                "Application administrator required".into(),
            ));
        }
        let username = issuer
            .username
            .clone()
            .ok_or_else(|| AuthFailure::Forbidden("Application administrator required".into()))?;
        let scope = scope.normalized().map_err(AuthFailure::Forbidden)?;
        let ttl = ttl_hours.unwrap_or(STREAM_TOKEN_DEFAULT_TTL_HOURS);
        if !(STREAM_TOKEN_MIN_TTL_HOURS..=STREAM_TOKEN_MAX_TTL_HOURS).contains(&ttl) {
            return Err(AuthFailure::Forbidden(format!(
                "ttl_hours must be {STREAM_TOKEN_MIN_TTL_HOURS}-{STREAM_TOKEN_MAX_TTL_HOURS}"
            )));
        }
        let now = now_ms();
        let expires_at_ms = now.saturating_add(ttl as i64 * 3_600_000);
        let id: String = generate_random_bytes(8)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let token = format!("{STREAM_TOKEN_PREFIX}{}", generate_token());
        let scope_json = serde_json::to_string(&scope)
            .map_err(|e| AuthFailure::Internal(format!("failed to serialize scope: {e}")))?;
        sqlx::query(
            r#"
            INSERT INTO auth_sessions (
                token, username, session_type, can_view_data, can_send_commands, allowed_commands_json, created_at_ms, expires_at_ms
            )
            VALUES (?, ?, ?, 1, 0, ?, ?, ?)
            "#,
        )
        .bind(stream_row_key(&token))
        .bind(&username)
        .bind(format!("{STREAM_SESSION_PREFIX}{id}"))
        .bind(scope_json)
        .bind(now)
        .bind(expires_at_ms)
        .execute(db)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to store stream token: {e}")))?;
        Ok(StreamTokenGrant {
            id,
            token,
            label: scope.label,
            issuer: username,
            created_ms: now,
            expires_at_ms,
            types: scope.types,
            senders: scope.senders,
            max_hz: scope.max_hz,
        })
    }

    /// Every unexpired stream viewer token (never the token itself).
    pub async fn list_stream_tokens(
        &self,
        db: &SqlitePool,
    ) -> Result<Vec<StreamTokenInfo>, AuthFailure> {
        self.cleanup_expired_sessions(db).await?;
        let rows = sqlx::query(
            "SELECT username, session_type, allowed_commands_json, created_at_ms, expires_at_ms FROM auth_sessions WHERE substr(session_type, 1, ?) = ? ORDER BY created_at_ms",
        )
        .bind(STREAM_SESSION_PREFIX.len() as i64)
        .bind(STREAM_SESSION_PREFIX)
        .fetch_all(db)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to list stream tokens: {e}")))?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = row
                    .get::<String, _>("session_type")
                    .strip_prefix(STREAM_SESSION_PREFIX)?
                    .to_string();
                let scope: StreamScope =
                    serde_json::from_str(&row.get::<String, _>("allowed_commands_json")).ok()?;
                Some(StreamTokenInfo {
                    id,
                    label: scope.label,
                    issuer: row.get("username"),
                    created_ms: row.get("created_at_ms"),
                    expires_at_ms: row.get("expires_at_ms"),
                    types: scope.types,
                    senders: scope.senders,
                    max_hz: scope.max_hz,
                })
            })
            .collect())
    }

    /// Revokes one stream viewer token by its public id.
    pub async fn revoke_stream_token(&self, db: &SqlitePool, id: &str) -> Result<u64, AuthFailure> {
        if !valid_stream_id(id) {
            return Err(AuthFailure::Forbidden("invalid stream token id".into()));
        }
        let result = sqlx::query("DELETE FROM auth_sessions WHERE session_type = ?")
            .bind(format!("{STREAM_SESSION_PREFIX}{id}"))
            .execute(db)
            .await
            .map_err(|e| AuthFailure::Internal(format!("failed to revoke stream token: {e}")))?;
        Ok(result.rows_affected())
    }

    /// Resolves a stream viewer token. It is valid while its row exists, it
    /// has not expired and its issuer is still an enabled administrator.
    pub async fn authorize_stream(
        &self,
        db: &SqlitePool,
        token: &str,
    ) -> Result<StreamGrant, AuthFailure> {
        let invalid = || AuthFailure::Unauthorized("invalid or revoked stream token".into());
        if !is_stream_token(token) {
            return Err(invalid());
        }
        let row = sqlx::query(
            "SELECT username, session_type, allowed_commands_json, expires_at_ms FROM auth_sessions WHERE token = ? LIMIT 1",
        )
        .bind(stream_row_key(token))
        .fetch_optional(db)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to query session: {e}")))?
        .ok_or_else(invalid)?;
        let id = row
            .get::<String, _>("session_type")
            .strip_prefix(STREAM_SESSION_PREFIX)
            .map(str::to_string)
            .ok_or_else(invalid)?;
        let expires_at_ms = row.get::<i64, _>("expires_at_ms");
        if expires_at_ms <= now_ms() {
            return Err(AuthFailure::Unauthorized("stream token expired".into()));
        }
        let config = self
            .load_users_file()
            .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
        let username = row.get::<String, _>("username");
        let issuer = config
            .users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(&username) && !u.disabled)
            .filter(|u| u.roles.contains(&StreamRole::Admin))
            .ok_or_else(|| {
                AuthFailure::Unauthorized(
                    "stream token issuer is no longer an administrator".into(),
                )
            })?;
        let scope: StreamScope =
            serde_json::from_str(&row.get::<String, _>("allowed_commands_json"))
                .map_err(|_| invalid())?;
        Ok(StreamGrant {
            id,
            issuer: issuer.username.clone(),
            scope,
            expires_at_ms,
        })
    }
}
