//! Board data upload tokens (docs/integration/external-board-sd-format.md).
//!
//! An unattended board client (the HTFP UI, a script beside a test stand)
//! holds one of these instead of an account session. It grants exactly one
//! permission, [`Permission::UploadBoardData`], and the router lets it reach
//! only the board-data upload endpoints (`board_upload::scope_upload_tokens`).

use super::*;

/// Upload tokens: `gsu1.` + 32 random bytes. Only a SHA-256 digest is stored
/// (`gsu1h:<hex>`), so the sessions table never holds the credential.
pub const UPLOAD_TOKEN_PREFIX: &str = "gsu1.";
pub(super) const UPLOAD_ROW_PREFIX: &str = "gsu1h:";
/// `upload|<public id>`
const UPLOAD_SESSION_PREFIX: &str = "upload|";
pub const UPLOAD_TOKEN_SCOPE_MESSAGE: &str = "board data upload tokens only upload board data";
pub const UPLOAD_TOKEN_MIN_TTL_HOURS: u64 = 1;
pub const UPLOAD_TOKEN_MAX_TTL_HOURS: u64 = 8760;
pub const UPLOAD_TOKEN_DEFAULT_TTL_HOURS: u64 = 720;
const UPLOAD_LABEL_MAX: usize = 80;

pub fn is_upload_token(token: &str) -> bool {
    token.trim().starts_with(UPLOAD_TOKEN_PREFIX)
}
pub(super) fn upload_row_key(token: &str) -> String {
    format!("{UPLOAD_ROW_PREFIX}{}", sha256_hex(token.trim()))
}
fn valid_upload_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct UploadScope {
    label: String,
    /// Set on a token a device received by pairing (`device_pairing`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<PairedDevice>,
}

/// The device a paired upload token was issued to
/// (docs/integration/device-pairing.md). Not a secret.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PairedDevice {
    pub kind: String,
    pub device_name: String,
    pub device_id: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct UploadTokenGrant {
    pub id: String,
    /// Shown once; only its digest is stored.
    pub token: String,
    pub label: String,
    pub issuer: String,
    pub created_ms: i64,
    pub expires_at_ms: i64,
    /// Always `["upload_board_data"]`.
    pub permissions: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct UploadTokenInfo {
    pub id: String,
    pub label: String,
    pub issuer: String,
    pub created_ms: i64,
    pub expires_at_ms: i64,
    pub permissions: Vec<&'static str>,
    /// The paired device, for a token issued by pairing; null for one an
    /// administrator issued by hand.
    pub paired: Option<PairedDevice>,
}

fn granted() -> Vec<&'static str> {
    vec![Permission::UploadBoardData.field_name()]
}

impl AuthManager {
    /// Issues a board data upload token. Only a signed-in application
    /// administrator may issue one.
    pub async fn issue_upload_token(
        &self,
        db: &SqlitePool,
        issuer: &AuthPrincipal,
        label: &str,
        ttl_hours: Option<u64>,
    ) -> Result<UploadTokenGrant, AuthFailure> {
        if !issuer.is_admin() {
            return Err(AuthFailure::Forbidden(
                "Application administrator required".into(),
            ));
        }
        let username = issuer
            .username
            .clone()
            .ok_or_else(|| AuthFailure::Forbidden("Application administrator required".into()))?;
        self.store_upload_token(db, &username, label, ttl_hours, None)
            .await
    }

    /// Issues the upload token a paired device claimed with its code
    /// (`device_pairing`). `issuer` is the administrator who created the
    /// code; it must still be an enabled administrator. A token issued
    /// earlier to the same device (`kind` and `device_id`) is revoked first.
    pub async fn issue_paired_upload_token(
        &self,
        db: &SqlitePool,
        issuer: &str,
        device: PairedDevice,
        ttl_hours: Option<u64>,
    ) -> Result<(UploadTokenGrant, u64), AuthFailure> {
        let config = self
            .load_users_file()
            .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
        if !config.users.iter().any(|u| {
            u.username.eq_ignore_ascii_case(issuer)
                && !u.disabled
                && u.roles.contains(&StreamRole::Admin)
        }) {
            return Err(AuthFailure::Forbidden(
                "the administrator who created the pairing code is no longer an administrator"
                    .into(),
            ));
        }
        let revoked = self
            .revoke_paired_device_tokens(db, &device.kind, &device.device_id)
            .await?;
        let label = format!("{}: {}", device.kind, device.device_name);
        let label: String = label.chars().take(UPLOAD_LABEL_MAX).collect();
        let grant = self
            .store_upload_token(db, issuer, &label, ttl_hours, Some(device))
            .await?;
        Ok((grant, revoked))
    }

    /// Revokes every upload token paired to this device.
    pub async fn revoke_paired_device_tokens(
        &self,
        db: &SqlitePool,
        kind: &str,
        device_id: &str,
    ) -> Result<u64, AuthFailure> {
        let mut revoked = 0;
        for token in self.list_upload_tokens(db).await? {
            if token
                .paired
                .as_ref()
                .is_some_and(|d| d.kind == kind && d.device_id == device_id)
            {
                revoked += self.revoke_upload_token(db, &token.id).await?;
            }
        }
        Ok(revoked)
    }

    async fn store_upload_token(
        &self,
        db: &SqlitePool,
        username: &str,
        label: &str,
        ttl_hours: Option<u64>,
        device: Option<PairedDevice>,
    ) -> Result<UploadTokenGrant, AuthFailure> {
        let username = username.to_string();
        let label = label.trim().to_string();
        if label.is_empty() || label.chars().count() > UPLOAD_LABEL_MAX {
            return Err(AuthFailure::Forbidden(format!(
                "label must be 1-{UPLOAD_LABEL_MAX} characters"
            )));
        }
        if label.chars().any(char::is_control) {
            return Err(AuthFailure::Forbidden(
                "label must not contain control characters".into(),
            ));
        }
        let ttl = ttl_hours.unwrap_or(UPLOAD_TOKEN_DEFAULT_TTL_HOURS);
        if !(UPLOAD_TOKEN_MIN_TTL_HOURS..=UPLOAD_TOKEN_MAX_TTL_HOURS).contains(&ttl) {
            return Err(AuthFailure::Forbidden(format!(
                "ttl_hours must be {UPLOAD_TOKEN_MIN_TTL_HOURS}-{UPLOAD_TOKEN_MAX_TTL_HOURS}"
            )));
        }
        let now = now_ms();
        let expires_at_ms = now.saturating_add(ttl as i64 * 3_600_000);
        let id: String = generate_random_bytes(8)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let token = format!("{UPLOAD_TOKEN_PREFIX}{}", generate_token());
        let scope = serde_json::to_string(&UploadScope {
            label: label.clone(),
            device,
        })
        .map_err(|e| AuthFailure::Internal(format!("failed to serialize scope: {e}")))?;
        sqlx::query(
            r#"
            INSERT INTO auth_sessions (
                token, username, session_type, can_view_data, can_send_commands, allowed_commands_json, created_at_ms, expires_at_ms
            )
            VALUES (?, ?, ?, 0, 0, ?, ?, ?)
            "#,
        )
        .bind(upload_row_key(&token))
        .bind(&username)
        .bind(format!("{UPLOAD_SESSION_PREFIX}{id}"))
        .bind(scope)
        .bind(now)
        .bind(expires_at_ms)
        .execute(db)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to store upload token: {e}")))?;
        Ok(UploadTokenGrant {
            id,
            token,
            label,
            issuer: username,
            created_ms: now,
            expires_at_ms,
            permissions: granted(),
        })
    }

    /// Every unexpired upload token (never the token itself).
    pub async fn list_upload_tokens(
        &self,
        db: &SqlitePool,
    ) -> Result<Vec<UploadTokenInfo>, AuthFailure> {
        self.cleanup_expired_sessions(db).await?;
        let rows = sqlx::query(
            "SELECT username, session_type, allowed_commands_json, created_at_ms, expires_at_ms FROM auth_sessions WHERE substr(session_type, 1, ?) = ? ORDER BY created_at_ms",
        )
        .bind(UPLOAD_SESSION_PREFIX.len() as i64)
        .bind(UPLOAD_SESSION_PREFIX)
        .fetch_all(db)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to list upload tokens: {e}")))?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = row
                    .get::<String, _>("session_type")
                    .strip_prefix(UPLOAD_SESSION_PREFIX)?
                    .to_string();
                let scope: UploadScope =
                    serde_json::from_str(&row.get::<String, _>("allowed_commands_json")).ok()?;
                Some(UploadTokenInfo {
                    id,
                    label: scope.label,
                    issuer: row.get("username"),
                    created_ms: row.get("created_at_ms"),
                    expires_at_ms: row.get("expires_at_ms"),
                    permissions: granted(),
                    paired: scope.device,
                })
            })
            .collect())
    }

    /// Revokes one upload token by its public id.
    pub async fn revoke_upload_token(&self, db: &SqlitePool, id: &str) -> Result<u64, AuthFailure> {
        if !valid_upload_id(id) {
            return Err(AuthFailure::Forbidden("invalid upload token id".into()));
        }
        let result = sqlx::query("DELETE FROM auth_sessions WHERE session_type = ?")
            .bind(format!("{UPLOAD_SESSION_PREFIX}{id}"))
            .execute(db)
            .await
            .map_err(|e| AuthFailure::Internal(format!("failed to revoke upload token: {e}")))?;
        Ok(result.rows_affected())
    }

    /// An upload token resolves to a principal holding only
    /// `upload_board_data`: no roles, no view, no commands. It is valid while
    /// its row exists, it has not expired and its issuer is still an enabled
    /// administrator.
    pub(super) async fn authorize_upload_token(
        &self,
        db: &SqlitePool,
        token: &str,
        required: Permission,
    ) -> Result<AuthPrincipal, AuthFailure> {
        let invalid = || AuthFailure::Unauthorized("invalid or revoked upload token".into());
        let row = sqlx::query(
            "SELECT username, session_type, expires_at_ms FROM auth_sessions WHERE token = ? LIMIT 1",
        )
        .bind(upload_row_key(token))
        .fetch_optional(db)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to query session: {e}")))?
        .ok_or_else(invalid)?;
        let session_type = row.get::<String, _>("session_type");
        if !session_type.starts_with(UPLOAD_SESSION_PREFIX) {
            return Err(invalid());
        }
        let expires_at_ms = row.get::<i64, _>("expires_at_ms");
        if expires_at_ms <= now_ms() {
            return Err(AuthFailure::Unauthorized("upload token expired".into()));
        }
        let config = self
            .load_users_file()
            .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
        let username = row.get::<String, _>("username");
        config
            .users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(&username) && !u.disabled)
            .filter(|u| u.roles.contains(&StreamRole::Admin))
            .ok_or_else(|| {
                AuthFailure::Unauthorized(
                    "upload token issuer is no longer an administrator".into(),
                )
            })?;
        let principal = AuthPrincipal {
            roles: Vec::new(),
            username: Some(username),
            permissions: Permissions {
                upload_board_data: true,
                ..Permissions::default()
            },
            expires_at_ms: Some(expires_at_ms),
            anonymous: false,
            session_type: Some(session_type),
            command_access: CommandAccess {
                allowed_commands: vec![NO_UPLOAD_TOKEN_COMMANDS.into()],
            },
            calibration_access: CalibrationAccess::default(),
        };
        if !principal.permissions.allows(required) {
            return Err(AuthFailure::Forbidden(UPLOAD_TOKEN_SCOPE_MESSAGE.into()));
        }
        Ok(principal)
    }
}

/// Command allow-list entry that names no command (empty would mean all).
const NO_UPLOAD_TOKEN_COMMANDS: &str = "-";
