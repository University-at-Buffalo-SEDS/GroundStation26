//! The `AuthManager`: users, sessions and paired principals.

use super::*;

impl AuthManager {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_cleanup_ms: Arc::default(),
            session_changes: Arc::default(),
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn ensure_file(&self) -> Result<(), String> {
        if self.path.exists() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let raw = serde_json::to_string_pretty(&UsersFile::default()).map_err(|e| e.to_string())?;
        fs::write(&self.path, raw).map_err(|e| e.to_string())
    }

    /// Serialize every in-process account edit and atomically replace the file.
    pub fn update_users<T>(
        &self,
        update: impl FnOnce(&mut UsersFile) -> Result<T, String>,
    ) -> Result<T, String> {
        static WRITE: Mutex<()> = Mutex::new(());
        let _guard = WRITE
            .lock()
            .map_err(|_| "Account update lock unavailable")?;
        let mut config = self.load_users_file()?;
        let previous = session_changes::access_snapshot(&config);
        let result = update(&mut config)?;
        let parent = self.path.parent().ok_or("Missing accounts directory")?;
        let temporary = parent.join(format!(
            ".users-{}.upload",
            URL_SAFE_NO_PAD.encode(generate_random_bytes(12))
        ));
        let save = (|| -> Result<(), String> {
            let mut options = std::fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary).map_err(|e| e.to_string())?;
            use std::io::Write;
            file.write_all(&serde_json::to_vec_pretty(&config).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
            std::fs::rename(&temporary, &self.path).map_err(|e| e.to_string())?;
            std::fs::File::open(parent)
                .and_then(|file| file.sync_all())
                .map_err(|e| e.to_string())
        })();
        if save.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        save?;
        self.session_changes
            .publish(&previous, &session_changes::access_snapshot(&config));
        Ok(result)
    }

    pub fn load_users_file(&self) -> Result<UsersFile, String> {
        self.ensure_file()?;
        let raw = fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        let mut config = serde_json::from_str::<UsersFile>(&raw).map_err(|e| e.to_string())?;
        config.anonymous = config.anonymous.normalized();
        config.anonymous_command_access = config.anonymous_command_access.normalized();
        config.anonymous_calibration_access = config.anonymous_calibration_access.normalized();
        // The anonymous actor's name is reserved: such an entry is skipped,
        // never matched to a session or a forwarded request.
        let (skipped, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut config.users)
            .into_iter()
            .partition(|user| super::reserved_username(&user.username));
        config.users = kept;
        // Every request reads the file: say it at most once a minute.
        static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
        if !skipped.is_empty()
            && LAST.lock().is_ok_and(|mut last| {
                let due = last.is_none_or(|at| at.elapsed().as_secs() >= 60);
                if due {
                    *last = Some(std::time::Instant::now());
                }
                due
            })
        {
            let names: Vec<&str> = skipped.iter().map(|user| user.username.as_str()).collect();
            let only_admin = skipped
                .iter()
                .any(|user| user.roles.contains(&StreamRole::Admin) && !user.disabled)
                && !config
                    .users
                    .iter()
                    .any(|user| user.roles.contains(&StreamRole::Admin) && !user.disabled);
            log::error!(
                "users.json: skipped the account(s) {names:?}: that name is reserved for anonymous Abort requests; edit users.json to rename it; the next account save removes it.{}",
                if only_admin {
                    " It was the only administrator: no administrator account is left until it is renamed."
                } else {
                    ""
                }
            );
        }
        for user in &mut config.users {
            user.permissions = user.permissions.normalized();
            user.command_access = user.command_access.clone().normalized();
            user.calibration_access = user.calibration_access.normalized();
        }
        Ok(config)
    }

    pub async fn create_login_challenge(
        &self,
        req: LoginChallengeRequest,
    ) -> Result<LoginChallengeResponse, AuthFailure> {
        let requested_username = req.username.trim();
        if requested_username.is_empty() {
            return Err(AuthFailure::Unauthorized(
                "invalid username or password".to_string(),
            ));
        }

        let config = self
            .load_users_file()
            .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
        let user = config
            .users
            .iter()
            .find(|user| user.username.eq_ignore_ascii_case(requested_username));

        let salt_b64 = user
            .map(|user| user.password.salt_b64.clone())
            .unwrap_or_else(|| B64.encode(generate_random_bytes(16)));
        let iterations = user
            .map(|user| user.password.iterations.max(1))
            .unwrap_or(DEFAULT_PBKDF2_ITERATIONS);
        let algorithm = user
            .map(|user| user.password.algorithm.clone())
            .unwrap_or_else(default_password_algorithm);

        cleanup_expired_login_challenges();
        let challenge_id = URL_SAFE_NO_PAD.encode(generate_random_bytes(LOGIN_CHALLENGE_BYTES));
        let server_nonce_b64 = URL_SAFE_NO_PAD.encode(generate_random_bytes(LOGIN_CHALLENGE_BYTES));
        let pending = PendingLoginChallenge {
            username_normalized: normalize_username(requested_username),
            server_nonce_b64: server_nonce_b64.clone(),
            issued_at_ms: now_ms(),
        };
        if let Ok(mut challenges) = PENDING_LOGIN_CHALLENGES.lock() {
            challenges.insert(challenge_id.clone(), pending);
        }

        Ok(LoginChallengeResponse {
            challenge_id,
            algorithm,
            iterations,
            salt_b64,
            server_nonce_b64,
        })
    }

    pub async fn login(
        &self,
        db: &SqlitePool,
        req: LoginRequest,
    ) -> Result<LoginResponse, AuthFailure> {
        let requested_username = req.username.trim();
        let username_normalized = normalize_username(requested_username);
        if requested_username.is_empty() || req.challenge_id.trim().is_empty() {
            return Err(AuthFailure::Unauthorized(
                "invalid username or password".to_string(),
            ));
        }

        let challenge = consume_login_challenge(req.challenge_id.trim(), &username_normalized)?;
        let config = self
            .load_users_file()
            .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
        let user = config
            .users
            .iter()
            .find(|user| user.username.eq_ignore_ascii_case(requested_username))
            .ok_or_else(|| AuthFailure::Unauthorized("invalid username or password".to_string()))?;

        if user.disabled {
            return Err(AuthFailure::Forbidden("user is disabled".to_string()));
        }
        verify_login_proof(
            &user.password,
            &username_normalized,
            req.challenge_id.trim(),
            &challenge.server_nonce_b64,
            req.client_nonce_b64.trim(),
            req.remember_me,
            req.proof_b64.trim(),
        )
        .map_err(|_| AuthFailure::Unauthorized("invalid username or password".to_string()))?;

        create_session_for_user(db, &config, user, req.remember_me).await
    }

    pub async fn logout(&self, db: &SqlitePool, token: &str) -> Result<(), AuthFailure> {
        let token = token.trim();
        if is_stream_token(token) {
            // A stream viewer signing itself out removes only its own row.
            sqlx::query("DELETE FROM auth_sessions WHERE token = ?")
                .bind(stream_row_key(token))
                .execute(db)
                .await
                .map_err(|e| {
                    AuthFailure::Internal(format!("failed to remove stream token: {e}"))
                })?;
            return Ok(());
        }
        if is_watch_token(token) {
            // A watch signing itself out removes only its own row.
            sqlx::query("DELETE FROM auth_sessions WHERE token = ?")
                .bind(watch_row_key(token))
                .execute(db)
                .await
                .map_err(|e| AuthFailure::Internal(format!("failed to remove watch token: {e}")))?;
            return Ok(());
        }
        // Signing out a phone session also revokes the watch tokens it issued.
        revoke_watch_children(db, token).await?;
        if token.starts_with("paired1.") {
            let pairing = crate::station_pairing::Pairing::load()
                .ok()
                .flatten()
                .ok_or_else(|| AuthFailure::Unauthorized("unpaired session".into()))?;
            let claims = pairing
                .verify(token, now_ms())
                .map_err(|_| AuthFailure::Unauthorized("invalid paired session".into()))?;
            // A destination may validate a portable session without a local row.
            // Keep a tombstone until expiry so logout cannot resurrect it.
            sqlx::query("INSERT INTO auth_sessions (token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES (?,?,'revoked',0,0,'[]',?,?) ON CONFLICT(token) DO UPDATE SET session_type='revoked',can_view_data=0,can_send_commands=0")
                .bind(session_row_key(token)).bind(claims.username).bind(now_ms()).bind(claims.expires_at_ms)
                .execute(db).await.map_err(|_| AuthFailure::Internal("failed to revoke paired session".into()))?;
            return Ok(());
        }
        sqlx::query("DELETE FROM auth_sessions WHERE token = ?")
            .bind(session_row_key(token))
            .execute(db)
            .await
            .map_err(|e| AuthFailure::Internal(format!("failed to remove session: {e}")))?;
        Ok(())
    }

    pub(super) fn authorize_paired(
        &self,
        token: &str,
        row: Option<&sqlx::sqlite::SqliteRow>,
        required: Permission,
    ) -> Result<AuthPrincipal, AuthFailure> {
        let unauthorized = || AuthFailure::Unauthorized("invalid or revoked paired session".into());
        let pairing = crate::station_pairing::Pairing::load()
            .ok()
            .flatten()
            .ok_or_else(unauthorized)?;
        let claims = pairing
            .verify(token, now_ms())
            .map_err(|_| unauthorized())?;
        if row.is_some_and(|r| r.get::<String, _>("session_type") == "revoked")
            || claims.issuer == pairing.public.station_id && row.is_none()
        {
            return Err(unauthorized());
        }
        let config = self
            .load_users_file()
            .map_err(|_| AuthFailure::Internal("could not load accounts".into()))?;
        paired_principal(
            &config,
            &claims,
            &pairing.public.station_id,
            required,
            now_ms(),
        )
    }

    /// Resolve the primary's CURRENT local grant for one authenticated paired
    /// proxy assertion. The caller must already verify the narrowly signed
    /// actor/operation envelope; this method creates no login or session.
    pub(crate) fn paired_proxy_actor(
        &self,
        username: &str,
        required: Permission,
    ) -> Result<AuthPrincipal, AuthFailure> {
        let config = self
            .load_users_file()
            .map_err(|_| AuthFailure::Internal("could not load accounts".into()))?;
        let user = config
            .users
            .iter()
            .find(|user| !user.disabled && user.username.eq_ignore_ascii_case(username))
            .ok_or_else(|| AuthFailure::Forbidden("paired actor is unavailable".into()))?;
        let permissions = user.permissions.for_roles(&user.roles);
        if !permissions.allows(required) {
            return Err(AuthFailure::Forbidden(
                "paired actor lacks local permission".into(),
            ));
        }
        let (command_access, calibration_access) = configured_user_access(&config, &user.username);
        Ok(AuthPrincipal {
            roles: user.roles.clone(),
            username: Some(user.username.clone()),
            permissions,
            expires_at_ms: None,
            anonymous: false,
            session_type: Some("paired_command_assertion".into()),
            command_access,
            calibration_access,
        }
        .with_role_authority())
    }

    pub async fn authorize_token(
        &self,
        db: &SqlitePool,
        token: Option<&str>,
        required: Permission,
    ) -> Result<AuthPrincipal, AuthFailure> {
        // Every token's own expiry is checked below. The cleanup writes to the
        // session database: no request, an Abort least of all, waits for it.
        self.cleanup_expired_sessions_in_background(db);

        if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
            let token = token.trim();
            if is_stream_token(token) {
                // Stream viewer tokens are checked only by the raw stream feed
                // (`authorize_stream`); every other endpoint refuses them.
                return Err(AuthFailure::Forbidden(STREAM_TOKEN_SCOPE_MESSAGE.into()));
            }
            if is_watch_token(token) {
                return self.authorize_watch(db, token, required).await;
            }
            if is_upload_token(token) {
                return self.authorize_upload_token(db, token, required).await;
            }
            let row = sqlx::query(
                r#"
                SELECT username, session_type, can_view_data, can_send_commands, expires_at_ms
                     , allowed_commands_json
                FROM auth_sessions
                WHERE token = ?
                LIMIT 1
                "#,
            )
            .bind(session_row_key(token))
            .fetch_optional(db)
            .await
            .map_err(|e| AuthFailure::Internal(format!("failed to query session: {e}")))?;

            if token.starts_with("paired1.") {
                return self.authorize_paired(token, row.as_ref(), required);
            }
            let Some(row) = row else {
                return Err(AuthFailure::Unauthorized(
                    "invalid session token".to_string(),
                ));
            };

            let expires_at_ms = row.get::<i64, _>("expires_at_ms");
            if expires_at_ms <= now_ms() {
                let _ = sqlx::query("DELETE FROM auth_sessions WHERE token = ?")
                    .bind(session_row_key(token))
                    .execute(db)
                    .await;
                return Err(AuthFailure::Unauthorized(
                    "session token expired".to_string(),
                ));
            }

            let mut permissions = Permissions {
                view_data: row.get::<i64, _>("can_view_data") != 0,
                send_commands: row.get::<i64, _>("can_send_commands") != 0,
                set_system_time: false,
                voice_transmit: false,
                camera_publish: false,
                sign_checklists: false,
                upload_board_data: false,
                simulator_settings: false,
            }
            .normalized();

            let config = self
                .load_users_file()
                .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
            let username = row.get::<String, _>("username");
            let user = config
                .users
                .iter()
                .find(|u| u.username.eq_ignore_ascii_case(&username) && !u.disabled)
                .ok_or_else(|| AuthFailure::Unauthorized("Account disabled or removed".into()))?;
            // Application admins inherit full application access through
            // `with_role_authority`. Removing that role or disabling the
            // account is checked against the current file.
            let current = user.permissions.for_roles(&user.roles);
            permissions.view_data &= current.view_data;
            permissions.send_commands &= current.send_commands;
            permissions.set_system_time = current.set_system_time;
            permissions.voice_transmit = current.voice_transmit && current.view_data;
            permissions.camera_publish = current.camera_publish && current.view_data;
            permissions.sign_checklists = current.sign_checklists && current.view_data;
            permissions.upload_board_data = current.upload_board_data;
            permissions.simulator_settings = current.simulator_settings && current.view_data;
            let (command_access, calibration_access) = configured_user_access(&config, &username);
            let principal = AuthPrincipal {
                roles: user.roles.clone(),
                username: Some(username),
                permissions,
                expires_at_ms: Some(expires_at_ms),
                anonymous: false,
                session_type: Some(row.get::<String, _>("session_type")),
                command_access,
                calibration_access,
            }
            .with_role_authority();
            if !principal.permissions.allows(required) {
                return Err(AuthFailure::Forbidden(
                    "session does not have the required permission".into(),
                ));
            }
            return Ok(principal);
        }

        self.anonymous_principal(required)
    }

    /// The anonymous principal this station's `users.json` grants (its
    /// `anonymous` permissions and `anonymous_command_access`), or
    /// `Unauthorized` when anonymous access lacks `required`. Every
    /// tokenless request resolves here; the RRLS manual Abort proxy uses the
    /// same rule for an anonymous or unnamed operator's Abort.
    pub fn anonymous_principal(&self, required: Permission) -> Result<AuthPrincipal, AuthFailure> {
        let config = self
            .load_users_file()
            .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
        let mut permissions = config.anonymous.normalized();
        permissions.set_system_time = false;
        permissions.voice_transmit = false;
        permissions.camera_publish = false;
        permissions.sign_checklists = false;
        // Anonymous access never uploads or streams board data.
        permissions.upload_board_data = false;
        // Anonymous access never edits the simulator settings (the entry is signed).
        permissions.simulator_settings = false;
        if !permissions.allows(required) {
            return Err(AuthFailure::Unauthorized(
                "authentication required".to_string(),
            ));
        }

        Ok(AuthPrincipal {
            roles: Vec::new(),
            username: None,
            permissions,
            expires_at_ms: None,
            anonymous: true,
            session_type: None,
            command_access: config.anonymous_command_access,
            calibration_access: config.anonymous_calibration_access,
        })
    }

    /// Why this station's anonymous access may not send `Abort`, or `None`
    /// when it may: anonymous command permission and an
    /// `anonymous_command_access` that allows it, exactly as a tokenless Abort
    /// on the primary is admitted.
    pub fn anonymous_abort_refusal(&self) -> Option<String> {
        match self.anonymous_principal(Permission::SendCommands) {
            Ok(principal) if principal.allows_command_name("Abort") => None,
            Ok(_) => Some("this station's anonymous command access does not allow Abort".into()),
            Err(AuthFailure::Internal(error)) => Some(error),
            Err(_) => Some("anonymous access on this station has no command permission".into()),
        }
    }

    pub async fn session_status(
        &self,
        db: &SqlitePool,
        token: Option<&str>,
    ) -> Result<SessionStatus, AuthFailure> {
        // A token that was sent but no longer resolves must be reported as 401,
        // exactly as every data endpoint does, so clients drop it and sign in
        // again instead of looking "anonymous" here while all other requests fail.
        let presented = token.is_some_and(|token| !token.trim().is_empty());
        match self.authorize_token(db, token, Permission::ViewData).await {
            Ok(principal) => Ok(principal.session_status()),
            Err(AuthFailure::Unauthorized(message)) if presented => {
                Err(AuthFailure::Unauthorized(message))
            }
            Err(AuthFailure::Unauthorized(_)) => {
                let config = self.load_users_file().map_err(|e| {
                    AuthFailure::Internal(format!("failed to load users.json: {e}"))
                })?;
                Ok(AuthPrincipal {
                    roles: Vec::new(),
                    username: None,
                    permissions: Permissions {
                        voice_transmit: false,
                        camera_publish: false,
                        sign_checklists: false,
                        upload_board_data: false,
                        simulator_settings: false,
                        ..config.anonymous.normalized()
                    },
                    expires_at_ms: None,
                    anonymous: true,
                    session_type: None,
                    command_access: config.anonymous_command_access,
                    calibration_access: config.anonymous_calibration_access,
                }
                .session_status())
            }
            Err(err) => Err(err),
        }
    }

    /// Issues a watch token for the account behind `parent_token` (a normal
    /// phone session). The token may read data and send only the granted
    /// commands: `requested` filtered to watch-eligible commands the account
    /// may send now. One token per account and `device_id`; issuing again
    /// replaces it. It never outlives the parent session, and signing the
    /// parent out revokes it.
    pub async fn issue_watch_token(
        &self,
        db: &SqlitePool,
        parent_token: &str,
        principal: &AuthPrincipal,
        device_id: &str,
        requested: &[String],
        want_voice: bool,
        eligible: impl Fn(&str) -> bool,
    ) -> Result<WatchTokenGrant, AuthFailure> {
        let parent_token = parent_token.trim();
        if principal.anonymous || is_watch_token(parent_token) || parent_token.is_empty() {
            return Err(AuthFailure::Forbidden(
                "sign in on the phone to link a watch".into(),
            ));
        }
        let username = principal
            .username
            .clone()
            .ok_or_else(|| AuthFailure::Forbidden("sign in on the phone to link a watch".into()))?;
        if !valid_watch_device_id(device_id) {
            return Err(AuthFailure::Forbidden("invalid watch device id".into()));
        }
        let commands = grant_watch_commands(requested, |cmd| {
            eligible(cmd) && principal.allows_command_name(cmd)
        });
        // Voice chat only for an account that may talk on the voice channel now.
        let voice = want_voice && principal.permissions.allows(Permission::VoiceTransmit);
        let config = self
            .load_users_file()
            .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
        let now = now_ms();
        let ttl_ms = (config.session_ttl_seconds.min(WATCH_TOKEN_MAX_TTL_SECONDS) as i64) * 1000;
        let expires_at_ms = principal
            .expires_at_ms
            .unwrap_or(i64::MAX)
            .min(now.saturating_add(ttl_ms));
        if expires_at_ms <= now {
            return Err(AuthFailure::Unauthorized("session token expired".into()));
        }
        let token = format!("{WATCH_TOKEN_PREFIX}{}", generate_token());
        let session_type = format!(
            "{WATCH_SESSION_PREFIX}{device_id}|{}",
            token_fingerprint(parent_token)
        );
        let device_prefix = format!("{WATCH_SESSION_PREFIX}{device_id}|");
        let commands_json = watch_grant_json(&commands, voice)
            .map_err(|e| AuthFailure::Internal(format!("failed to serialize commands: {e}")))?;
        let mut tx = db
            .begin()
            .await
            .map_err(|e| AuthFailure::Internal(format!("failed to start transaction: {e}")))?;
        sqlx::query(
            "DELETE FROM auth_sessions WHERE username = ? COLLATE NOCASE AND substr(session_type, 1, ?) = ?",
        )
        .bind(&username)
        .bind(device_prefix.len() as i64)
        .bind(&device_prefix)
        .execute(&mut *tx)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to replace watch token: {e}")))?;
        sqlx::query(
            r#"
            INSERT INTO auth_sessions (
                token, username, session_type, can_view_data, can_send_commands, allowed_commands_json, created_at_ms, expires_at_ms
            )
            VALUES (?, ?, ?, 1, ?, ?, ?, ?)
            "#,
        )
        .bind(watch_row_key(&token))
        .bind(&username)
        .bind(&session_type)
        .bind(!commands.is_empty() as i64)
        .bind(commands_json)
        .bind(now)
        .bind(expires_at_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to store watch token: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| AuthFailure::Internal(format!("failed to store watch token: {e}")))?;
        Ok(WatchTokenGrant {
            token,
            device_id: device_id.to_string(),
            expires_at_ms,
            commands,
            voice,
        })
    }

    /// Revokes the account's watch tokens: one device, or all of them.
    /// Returns how many were removed.
    pub async fn revoke_watch_tokens(
        &self,
        db: &SqlitePool,
        username: &str,
        device_id: Option<&str>,
    ) -> Result<u64, AuthFailure> {
        let prefix = match device_id {
            Some(id) if valid_watch_device_id(id) => format!("{WATCH_SESSION_PREFIX}{id}|"),
            Some(_) => return Err(AuthFailure::Forbidden("invalid watch device id".into())),
            None => WATCH_SESSION_PREFIX.to_string(),
        };
        let result = sqlx::query(
            "DELETE FROM auth_sessions WHERE username = ? COLLATE NOCASE AND substr(session_type, 1, ?) = ?",
        )
        .bind(username)
        .bind(prefix.len() as i64)
        .bind(&prefix)
        .execute(db)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to revoke watch tokens: {e}")))?;
        Ok(result.rows_affected())
    }

    /// A watch token resolves to a narrow principal: no roles (so no
    /// administrator authority), view data, and only the granted commands
    /// that are still watch-eligible and still allowed for the account. The
    /// router additionally limits watch tokens to the watch endpoints.
    pub(super) async fn authorize_watch(
        &self,
        db: &SqlitePool,
        token: &str,
        required: Permission,
    ) -> Result<AuthPrincipal, AuthFailure> {
        let row = sqlx::query(
            r#"
            SELECT username, session_type, can_view_data, can_send_commands, expires_at_ms, allowed_commands_json
            FROM auth_sessions
            WHERE token = ?
            LIMIT 1
            "#,
        )
        .bind(watch_row_key(token))
        .fetch_optional(db)
        .await
        .map_err(|e| AuthFailure::Internal(format!("failed to query session: {e}")))?
        .ok_or_else(|| AuthFailure::Unauthorized("invalid or revoked watch token".into()))?;
        if !row
            .get::<String, _>("session_type")
            .starts_with(WATCH_SESSION_PREFIX)
        {
            return Err(AuthFailure::Unauthorized(
                "invalid or revoked watch token".into(),
            ));
        }
        let expires_at_ms = row.get::<i64, _>("expires_at_ms");
        if expires_at_ms <= now_ms() {
            return Err(AuthFailure::Unauthorized("watch token expired".into()));
        }
        let config = self
            .load_users_file()
            .map_err(|e| AuthFailure::Internal(format!("failed to load users.json: {e}")))?;
        let username = row.get::<String, _>("username");
        let user = config
            .users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(&username) && !u.disabled)
            .ok_or_else(|| AuthFailure::Unauthorized("Account disabled or removed".into()))?;
        let current = user.permissions.for_roles(&user.roles);
        let (granted, voice_granted) =
            parse_watch_grant(&row.get::<String, _>("allowed_commands_json"));
        let (account_commands, _) = configured_user_access(&config, &username);
        let allowed = grant_watch_commands(&granted, |cmd| {
            crate::watch::command_watch_eligible(cmd) && account_commands.allows(cmd)
        });
        let send_commands = row.get::<i64, _>("can_send_commands") != 0
            && current.send_commands
            && !allowed.is_empty();
        // Voice chat: granted at issue and still allowed for the account now.
        let voice_transmit = voice_granted && current.allows(Permission::VoiceTransmit);
        let permissions = Permissions {
            view_data: row.get::<i64, _>("can_view_data") != 0 && current.view_data,
            send_commands,
            voice_transmit,
            ..Permissions::default()
        }
        .normalized();
        let principal = AuthPrincipal {
            roles: Vec::new(),
            username: Some(user.username.clone()),
            permissions,
            expires_at_ms: Some(expires_at_ms),
            anonymous: false,
            session_type: Some(WATCH_SESSION_TYPE.into()),
            command_access: CommandAccess {
                // Empty would mean "unrestricted"; a watch never has that.
                allowed_commands: if allowed.is_empty() {
                    vec![NO_WATCH_COMMANDS.into()]
                } else {
                    allowed
                },
            },
            calibration_access: CalibrationAccess::default(),
        };
        if !principal.permissions.allows(required) {
            return Err(AuthFailure::Forbidden(
                "watch token does not have the required permission".into(),
            ));
        }
        Ok(principal)
    }

    /// `cleanup_expired_sessions`, one at a time and at most once a minute.
    pub(super) fn cleanup_expired_sessions_in_background(&self, db: &SqlitePool) {
        const INTERVAL_MS: i64 = 60_000;
        let (now, last) = (now_ms(), self.last_cleanup_ms.load(Ordering::Acquire));
        // `i64::MAX`: one is running.
        if last == i64::MAX
            || (now - last).abs() < INTERVAL_MS
            || self
                .last_cleanup_ms
                .compare_exchange(last, i64::MAX, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        let (db, finished) = (db.clone(), self.last_cleanup_ms.clone());
        tokio::spawn(async move {
            if let Err(error) = delete_expired_sessions(&db).await {
                log::warn!("failed to clean up expired sessions: {error}");
            }
            finished.store(now_ms(), Ordering::Release);
        });
    }

    pub async fn cleanup_expired_sessions(&self, db: &SqlitePool) -> Result<(), AuthFailure> {
        delete_expired_sessions(db)
            .await
            .map_err(|e| AuthFailure::Internal(format!("failed to cleanup sessions: {e}")))
    }
}
pub(super) async fn delete_expired_sessions(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM auth_sessions WHERE expires_at_ms <= ?")
        .bind(now_ms())
        .execute(db)
        .await
        .map(drop)
}
/// Resolve a verified paired (portable) session against the CURRENT local
/// accounts. Non-admin grants are the intersection of the signed claims and
/// the local account. An administrator holds every permission here; command
/// admission through the primary's proxy is still enforced separately.
pub(super) fn paired_principal(
    config: &UsersFile,
    claims: &crate::station_pairing::Claims,
    own_station_id: &str,
    required: Permission,
    now: i64,
) -> Result<AuthPrincipal, AuthFailure> {
    let unauthorized = || AuthFailure::Unauthorized("invalid or revoked paired session".into());
    let user = config
        .users
        .iter()
        .find(|u| u.username.eq_ignore_ascii_case(&claims.username) && !u.disabled)
        .ok_or_else(unauthorized)?;
    let local = user.permissions.for_roles(&user.roles);
    let mut roles: Vec<_> = user
        .roles
        .iter()
        .copied()
        .filter(|r| claims.roles.contains(r))
        .collect();
    // A token this station issued is backed by a local session row, so it
    // follows the CURRENT local account exactly like an unpaired session:
    // granting administrator takes effect without signing in again. A
    // peer-issued token still needs both stations to agree on the role.
    if claims.issuer == own_station_id
        && user.roles.contains(&StreamRole::Admin)
        && !roles.contains(&StreamRole::Admin)
    {
        roles.push(StreamRole::Admin);
    }
    let permissions = claims.permissions.intersect(local);
    let (local_commands, local_calibration) = configured_user_access(config, &user.username);
    let mut allowed_commands = intersect_commands(
        &claims.command_access.allowed_commands,
        &local_commands.allowed_commands,
    );
    // An empty list means unrestricted, so an empty intersection must use a
    // non-command sentinel rather than accidentally expanding permissions.
    if !claims.command_access.allowed_commands.is_empty()
        && !local_commands.allowed_commands.is_empty()
        && allowed_commands.is_empty()
    {
        allowed_commands.push("__no_paired_commands__".into());
    }
    let local_expiry = claims.issued_at_ms.saturating_add(
        (config.session_ttl_seconds.min(i64::MAX as u64 / 1000) as i64).saturating_mul(1000),
    );
    let expires = claims.expires_at_ms.min(local_expiry);
    if expires <= now {
        return Err(unauthorized());
    }
    let principal = AuthPrincipal {
        roles,
        username: Some(user.username.clone()),
        permissions,
        expires_at_ms: Some(expires),
        anonymous: false,
        session_type: Some(
            if claims.remembered {
                "remembered"
            } else {
                "session"
            }
            .into(),
        ),
        command_access: CommandAccess { allowed_commands },
        calibration_access: CalibrationAccess {
            view: claims.calibration_access.view && local_calibration.view,
            edit: claims.calibration_access.edit && local_calibration.edit,
        },
    }
    .with_role_authority();
    if !principal.permissions.allows(required) {
        return Err(AuthFailure::Forbidden(
            "paired account lacks permission".into(),
        ));
    }
    Ok(principal)
}
pub(super) async fn create_session_for_user(
    db: &SqlitePool,
    config: &UsersFile,
    user: &UserRecord,
    remember_me: bool,
) -> Result<LoginResponse, AuthFailure> {
    let now_ms = now_ms();
    let expires_at_ms =
        now_ms + (config.session_ttl_seconds.min(i64::MAX as u64 / 1000) as i64 * 1000);
    let permissions = user.permissions.for_roles(&user.roles);
    let (command_access, calibration_access) = configured_user_access(config, &user.username);
    let session_type = if remember_me { "remembered" } else { "session" };
    // A broken pairing falls back to an ordinary local session; login must not fail.
    let token = match crate::station_pairing::Pairing::load_or_unpaired("login") {
        Some(pairing) => pairing
            .token(&crate::station_pairing::Claims {
                installation_id: pairing.public.installation_id.clone(),
                issuer: pairing.public.station_id.clone(),
                username: user.username.clone(),
                issued_at_ms: now_ms,
                expires_at_ms,
                nonce: generate_token(),
                roles: user.roles.clone(),
                permissions,
                command_access: command_access.clone(),
                calibration_access,
                remembered: remember_me,
            })
            .map_err(|_| AuthFailure::Internal("could not create paired session".into()))?,
        None => generate_token(),
    };
    let allowed_commands_json = serde_json::to_string(&command_access.allowed_commands)
        .map_err(|e| AuthFailure::Internal(format!("failed to serialize command access: {e}")))?;

    sqlx::query(
        r#"
        INSERT INTO auth_sessions (
            token, username, session_type, can_view_data, can_send_commands, allowed_commands_json, created_at_ms, expires_at_ms
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    // Only the digest is stored; the token itself goes back in the response.
    .bind(session_row_key(&token))
    .bind(&user.username)
    .bind(session_type)
    .bind(permissions.view_data as i64)
    .bind(permissions.send_commands as i64)
    .bind(allowed_commands_json)
    .bind(now_ms)
    .bind(expires_at_ms)
    .execute(db)
    .await
    .map_err(|e| AuthFailure::Internal(format!("failed to create session: {e}")))?;

    Ok(LoginResponse {
        token,
        session: AuthPrincipal {
            roles: user.roles.clone(),
            username: Some(user.username.clone()),
            permissions,
            expires_at_ms: Some(expires_at_ms),
            anonymous: false,
            session_type: Some(session_type.to_string()),
            command_access,
            calibration_access,
        }
        .with_role_authority()
        .session_status(),
    })
}
