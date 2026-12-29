//! The auth database holds only a SHA-256 digest of each session and upload
//! token (docs/backend/auth-sessions.md). Raw tokens live only in memory and
//! in the response that issues them.

use super::*;

const PASSWORD: &[u8] = b"correct horse battery staple";

struct Station {
    dir: PathBuf,
    db: SqlitePool,
    auth: AuthManager,
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn digest_hex(token: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, token.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn record(name: &str, roles: Vec<StreamRole>) -> UserRecord {
    let salt = b"token-hash-salt!";
    UserRecord {
        roles,
        username: name.into(),
        password: PasswordHashRecord {
            algorithm: default_password_algorithm(),
            iterations: 1,
            salt_b64: B64.encode(salt),
            hash_b64: B64.encode(derive_pbkdf2(PASSWORD, salt, 1).unwrap()),
        },
        permissions: Permissions {
            view_data: true,
            ..Permissions::default()
        },
        command_access: CommandAccess::default(),
        calibration_access: CalibrationAccess::default(),
        disabled: false,
    }
}

async fn station() -> Station {
    static NEXT: AtomicI64 = AtomicI64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "gs-token-hash-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    let users = UsersFile {
        users: vec![
            record("pilot", vec![]),
            record("administrator", vec![StreamRole::Admin]),
        ],
        ..UsersFile::default()
    };
    fs::write(
        dir.join("users.json"),
        serde_json::to_string(&users).unwrap(),
    )
    .unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.join("auth.db"))
        .create_if_missing(true);
    let db = SqlitePool::connect_with(options).await.unwrap();
    crate::ensure_auth_sessions_table(&db).await.unwrap();
    let auth = AuthManager::new(dir.join("users.json"));
    Station { dir, db, auth }
}

async fn sign_in(s: &Station, name: &str) -> String {
    let challenge = s
        .auth
        .create_login_challenge(LoginChallengeRequest {
            username: name.into(),
        })
        .await
        .unwrap();
    let client_nonce = URL_SAFE_NO_PAD.encode(b"client-nonce-123");
    let message = auth_proof_message(
        name,
        &challenge.challenge_id,
        &challenge.server_nonce_b64,
        &client_nonce,
        false,
    )
    .unwrap();
    let verifier = derive_pbkdf2(PASSWORD, b"token-hash-salt!", 1).unwrap();
    let proof = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &verifier), &message);
    let response = s
        .auth
        .login(
            &s.db,
            LoginRequest {
                username: name.into(),
                challenge_id: challenge.challenge_id,
                client_nonce_b64: client_nonce,
                proof_b64: URL_SAFE_NO_PAD.encode(proof.as_ref()),
                remember_me: false,
            },
        )
        .await
        .unwrap();
    response.token
}

async fn stored(db: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT token FROM auth_sessions ORDER BY token")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn authorize(
    s: &Station,
    token: &str,
    required: Permission,
) -> Result<AuthPrincipal, AuthFailure> {
    s.auth.authorize_token(&s.db, Some(token), required).await
}

#[tokio::test]
async fn sign_in_stores_only_the_digest_and_the_token_still_works() {
    let s = station().await;
    let token = sign_in(&s, "pilot").await;
    let rows = stored(&s.db).await;
    assert_eq!(rows, vec![format!("gsa1h:{}", digest_hex(&token))]);
    assert!(rows.iter().all(|row| !row.contains(&token)));
    let principal = authorize(&s, &token, Permission::ViewData).await.unwrap();
    assert_eq!(principal.username.as_deref(), Some("pilot"));
    // The digest itself is not a credential.
    assert!(authorize(&s, &rows[0], Permission::ViewData).await.is_err());
}

#[tokio::test]
async fn sign_out_removes_the_digest_row() {
    let s = station().await;
    let token = sign_in(&s, "pilot").await;
    let other = sign_in(&s, "pilot").await;
    s.auth.logout(&s.db, &format!(" {token} ")).await.unwrap();
    assert!(matches!(
        authorize(&s, &token, Permission::ViewData).await,
        Err(AuthFailure::Unauthorized(_))
    ));
    assert_eq!(
        stored(&s.db).await,
        vec![format!("gsa1h:{}", digest_hex(&other))]
    );
    assert!(authorize(&s, &other, Permission::ViewData).await.is_ok());
}

#[tokio::test]
async fn an_expired_session_is_refused_and_its_row_removed() {
    let s = station().await;
    let token = sign_in(&s, "pilot").await;
    sqlx::query("UPDATE auth_sessions SET expires_at_ms = 1")
        .execute(&s.db)
        .await
        .unwrap();
    match authorize(&s, &token, Permission::ViewData).await {
        Err(AuthFailure::Unauthorized(message)) => assert!(message.contains("expired")),
        other => panic!("expected expiry, got {other:?}"),
    }
    assert!(stored(&s.db).await.is_empty());
}

#[tokio::test]
async fn a_raw_row_from_an_older_station_is_hashed_at_startup_without_a_sign_out() {
    let s = station().await;
    let raw = "legacy-session-token_ABC123";
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
        .bind(raw)
        .bind("pilot")
        .execute(&s.db)
        .await
        .unwrap();
    let fresh = sign_in(&s, "pilot").await;
    let expected = {
        let mut rows = vec![
            format!("gsa1h:{}", digest_hex(raw)),
            format!("gsa1h:{}", digest_hex(&fresh)),
        ];
        rows.sort();
        rows
    };
    // Station restart.
    crate::ensure_auth_sessions_table(&s.db).await.unwrap();
    assert_eq!(stored(&s.db).await, expected);
    // The holder is still signed in, and a second restart changes nothing.
    let principal = authorize(&s, raw, Permission::ViewData).await.unwrap();
    assert_eq!(principal.username.as_deref(), Some("pilot"));
    crate::ensure_auth_sessions_table(&s.db).await.unwrap();
    assert_eq!(stored(&s.db).await, expected);
    s.auth.logout(&s.db, raw).await.unwrap();
    assert!(authorize(&s, raw, Permission::ViewData).await.is_err());
}

#[tokio::test]
async fn a_raw_row_beside_its_own_digest_row_collapses_to_one() {
    let s = station().await;
    let raw = "duplicate-token";
    for key in [raw.to_string(), format!("gsa1h:{}", digest_hex(raw))] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'pilot','session',1,0,0,9999999999999)")
            .bind(key)
            .execute(&s.db)
            .await
            .unwrap();
    }
    crate::ensure_auth_sessions_table(&s.db).await.unwrap();
    assert_eq!(
        stored(&s.db).await,
        vec![format!("gsa1h:{}", digest_hex(raw))]
    );
}

#[tokio::test]
async fn upload_tokens_store_only_the_digest_and_list_revoke_and_expire() {
    let s = station().await;
    let admin_token = sign_in(&s, "administrator").await;
    let admin = authorize(&s, &admin_token, Permission::ViewData)
        .await
        .unwrap();
    let grant = s
        .auth
        .issue_upload_token(&s.db, &admin, "test stand", Some(1))
        .await
        .unwrap();
    assert!(grant.token.starts_with("gsu1."));
    let rows = stored(&s.db).await;
    assert!(rows.contains(&format!("gsu1h:{}", digest_hex(&grant.token))));
    assert!(rows.iter().all(|row| !row.contains(&grant.token[5..])));
    assert!(rows.iter().all(|row| !row.contains(&admin_token)));
    assert!(
        authorize(&s, &grant.token, Permission::UploadBoardData)
            .await
            .is_ok()
    );
    let listed = serde_json::to_string(&s.auth.list_upload_tokens(&s.db).await.unwrap()).unwrap();
    assert!(listed.contains(&grant.id));
    assert!(!listed.contains(&grant.token[5..]));
    for row in &rows {
        assert!(!listed.contains(row.as_str()));
    }
    assert_eq!(
        s.auth.revoke_upload_token(&s.db, &grant.id).await.unwrap(),
        1
    );
    assert!(
        authorize(&s, &grant.token, Permission::UploadBoardData)
            .await
            .is_err()
    );

    let second = s
        .auth
        .issue_upload_token(&s.db, &admin, "second", Some(1))
        .await
        .unwrap();
    sqlx::query("UPDATE auth_sessions SET expires_at_ms = 1 WHERE token = ?")
        .bind(format!("gsu1h:{}", digest_hex(&second.token)))
        .execute(&s.db)
        .await
        .unwrap();
    assert!(
        authorize(&s, &second.token, Permission::UploadBoardData)
            .await
            .is_err()
    );
    // An upload token may sign itself out (docs/integration/external-board-sd-format.md).
    let third = s
        .auth
        .issue_upload_token(&s.db, &admin, "third", Some(1))
        .await
        .unwrap();
    assert!(
        authorize(&s, &third.token, Permission::UploadBoardData)
            .await
            .is_ok()
    );
    s.auth.logout(&s.db, &third.token).await.unwrap();
    assert!(
        authorize(&s, &third.token, Permission::UploadBoardData)
            .await
            .is_err()
    );
    // Startup leaves digest rows alone: the administrator stays signed in.
    crate::ensure_auth_sessions_table(&s.db).await.unwrap();
    assert!(
        authorize(&s, &admin_token, Permission::ViewData)
            .await
            .is_ok()
    );
}

async fn session_rows(db: &SqlitePool) -> Vec<(String, String, i64, i64, i64)> {
    sqlx::query_as(
        "SELECT token, session_type, can_view_data, can_send_commands, expires_at_ms FROM auth_sessions ORDER BY token",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_revoked_row_wins_when_raw_and_digest_rows_meet() {
    // Downgrade, sign-out on the older build, upgrade again: the tombstone
    // may sit in either row; the one row kept must stay revoked.
    let s = station().await;
    for (raw, raw_type, digest_type) in [
        ("paired1.raw-revoked.sig", "revoked", "session"),
        ("paired1.digest-revoked.sig", "session", "revoked"),
        ("paired1.both-live.sig", "session", "session"),
        ("paired1.both-revoked.sig", "revoked", "revoked"),
    ] {
        // The raw row may not send commands and lasts longer, so a kept
        // digest row that took either value from it would show.
        for (key, kind, commands, expires) in [
            (raw.to_string(), raw_type, 0_i64, 9_999_999_999_999_i64),
            (format!("gsa1h:{}", digest_hex(raw)), digest_type, 1, 5_000),
        ] {
            let live = (kind != "revoked") as i64;
            sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'pilot',?,?,?,0,?)")
                .bind(key)
                .bind(kind)
                .bind(live)
                .bind(live * commands)
                .bind(expires)
                .execute(&s.db)
                .await
                .unwrap();
        }
    }
    assert_eq!(hash_raw_session_rows(&s.db).await.unwrap(), 4);
    let rows = session_rows(&s.db).await;
    assert_eq!(rows.len(), 4);
    let row = |raw: &str| {
        let key = format!("gsa1h:{}", digest_hex(raw));
        rows.iter().find(|r| r.0 == key).cloned().unwrap()
    };
    let raw_revoked = row("paired1.raw-revoked.sig");
    assert_eq!(
        (raw_revoked.1.as_str(), raw_revoked.2, raw_revoked.3),
        ("revoked", 0, 0)
    );
    // The tombstone lasts as long as the longer of the two rows.
    assert_eq!(raw_revoked.4, 9_999_999_999_999);
    let digest_revoked = row("paired1.digest-revoked.sig");
    assert_eq!(
        (
            digest_revoked.1.as_str(),
            digest_revoked.2,
            digest_revoked.3
        ),
        ("revoked", 0, 0)
    );
    assert_eq!(digest_revoked.4, 5_000);
    // Both live: the digest row is kept exactly as it was.
    let live = row("paired1.both-live.sig");
    assert_eq!(
        (live.1.as_str(), live.2, live.3, live.4),
        ("session", 1, 1, 5_000)
    );
    let both_revoked = row("paired1.both-revoked.sig");
    assert_eq!(
        (
            both_revoked.1.as_str(),
            both_revoked.2,
            both_revoked.3,
            both_revoked.4
        ),
        ("revoked", 0, 0, 9_999_999_999_999)
    );
    // Idempotent: a second run, and a restart, rewrite nothing.
    assert_eq!(hash_raw_session_rows(&s.db).await.unwrap(), 0);
    assert_eq!(session_rows(&s.db).await, rows);
    crate::ensure_auth_sessions_table(&s.db).await.unwrap();
    assert_eq!(session_rows(&s.db).await, rows);
}
