use super::*;
use axum::body::{Body, to_bytes};
use tower::ServiceExt;

const T: i64 = 1_767_225_600_000;
const HTFP: &DeviceKind = &KINDS[0];

fn created(registry: &Registry, now: i64) -> CreatedCode {
    registry
        .create(HTFP, None, "administrator", 24, now)
        .unwrap()
}

#[test]
fn codes_are_eight_crockford_symbols_and_typing_is_forgiving() {
    for _ in 0..200 {
        let code = new_code();
        assert_eq!(code.len(), CODE_LEN);
        assert!(code.bytes().all(|b| ALPHABET.contains(&b)), "{code}");
        assert_eq!(normalize(&display(&code)).as_deref(), Some(code.as_str()));
    }
    assert_eq!(display("7Q4MK2XD"), "7Q4M-K2XD");
    assert_eq!(normalize("7q4m-k2xd").as_deref(), Some("7Q4MK2XD"));
    assert_eq!(normalize(" 7Q4M K2XD ").as_deref(), Some("7Q4MK2XD"));
    assert_eq!(normalize("7q4m--k2 xd").as_deref(), Some("7Q4MK2XD"));
    // O is 0; I and L are 1.
    assert_eq!(normalize("OOII-LLoi").as_deref(), Some("00111101"));
    // U is not Crockford; seven or nine symbols are not a code.
    assert_eq!(normalize("7Q4M-K2XU"), None);
    assert_eq!(normalize("7Q4M-K2X"), None);
    assert_eq!(normalize("7Q4M-K2XDD"), None);
    assert_eq!(normalize("7Q4M-K2X!"), None);
    assert_eq!(normalize("7Q4M-K2XÐ"), None);
    assert_eq!(normalize(&"-".repeat(100)), None);
    assert_eq!(normalize(""), None);
}

#[test]
fn a_code_is_single_use_and_expires_after_five_minutes() {
    let registry = Registry::default();
    let code = created(&registry, T);
    assert_eq!(code.expires_at_ms, T + CODE_TTL_MS);
    assert_eq!(code.instructions, HTFP.instructions);
    assert_eq!(registry.status(&code.id, T).unwrap().state, "waiting");
    // Typed in lower case without the dash.
    let typed = code.code.replace('-', "").to_lowercase();
    let Redeem::Matched {
        id,
        issuer,
        ttl_hours,
    } = registry.redeem(&typed, "HTFP", "10.0.0.2", T + 1_000)
    else {
        panic!("the shown code matches");
    };
    assert_eq!(
        (id.as_str(), issuer.as_str(), ttl_hours),
        (code.id.as_str(), "administrator", 24)
    );
    // Used: the same code again is invalid, before and after the token.
    assert!(matches!(
        registry.redeem(&code.code, "HTFP", "10.0.0.2", T + 2_000),
        Redeem::Invalid { .. }
    ));
    registry.finish(
        &id,
        Ok(("bench laptop", "0123456789abcdef")),
        "claimed".into(),
        T + 2_000,
    );
    let status = registry.status(&code.id, T + 3_000).unwrap();
    assert_eq!(status.state, "claimed");
    assert_eq!(status.device_name.as_deref(), Some("bench laptop"));
    assert_eq!(status.claimed_at_ms, Some(T + 2_000));
    assert!(matches!(
        registry.redeem(&code.code, "HTFP", "10.0.0.2", T + 4_000),
        Redeem::Invalid { .. }
    ));
    // Expired: refused one millisecond after five minutes.
    let late = created(&registry, T);
    assert!(matches!(
        registry.redeem(&late.code, "HTFP", "10.0.0.2", T + CODE_TTL_MS),
        Redeem::Invalid { .. }
    ));
    assert_eq!(
        registry.status(&late.id, T + CODE_TTL_MS).unwrap().state,
        "expired"
    );
    assert_eq!(
        registry
            .status(&late.id, T + CODE_TTL_MS)
            .unwrap()
            .expires_in_ms,
        0
    );
    // A finished code is reported for a while, then forgotten.
    assert!(
        registry
            .status(&late.id, T + CODE_TTL_MS + KEEP_FINISHED_MS)
            .is_none()
    );
}

#[test]
fn a_cancelled_code_or_one_for_another_kind_is_refused() {
    let registry = Registry::default();
    let code = created(&registry, T);
    assert!(matches!(
        registry.redeem(&code.code, "OTHER", "10.0.0.2", T),
        Redeem::Invalid { .. }
    ));
    let status = registry.cancel(&code.id, "administrator", T + 1).unwrap();
    assert_eq!(status.state, "cancelled");
    assert!(status.reason.is_some());
    assert!(matches!(
        registry.redeem(&code.code, "HTFP", "10.0.0.2", T + 2),
        Redeem::Invalid { .. }
    ));
    assert!(
        registry
            .cancel("ffffffffffffffff", "administrator", T)
            .is_none()
    );
}

#[test]
fn only_a_few_codes_wait_at_once() {
    let registry = Registry::default();
    let codes: Vec<_> = (0..MAX_LIVE_CODES).map(|_| created(&registry, T)).collect();
    let mut unique: Vec<_> = codes.iter().map(|c| c.code.clone()).collect();
    unique.dedup();
    assert_eq!(unique.len(), MAX_LIVE_CODES);
    assert_eq!(
        registry.create(HTFP, None, "administrator", 24, T),
        Err(CreateError::TooMany)
    );
    registry.cancel(&codes[0].id, "administrator", T);
    assert!(registry.create(HTFP, None, "administrator", 24, T).is_ok());
    // Expired codes no longer count.
    assert!(
        registry
            .create(HTFP, None, "administrator", 24, T + CODE_TTL_MS)
            .is_ok()
    );
}

#[test]
fn claims_are_limited_per_address_and_in_total() {
    let registry = Registry::default();
    for i in 0..CLAIMS_PER_ADDRESS as i64 {
        assert_eq!(registry.admit("10.0.0.2", T + i * 1_000), Ok(()));
    }
    // The sixth within a minute waits until the first leaves the window.
    assert_eq!(
        registry.admit("10.0.0.2", T + 10_000),
        Err(CLAIM_WINDOW_MS - 10_000)
    );
    assert_eq!(registry.admit("10.0.0.3", T + 10_000), Ok(()));
    assert_eq!(registry.admit("10.0.0.2", T + CLAIM_WINDOW_MS), Ok(()));
    // All clients together.
    let registry = Registry::default();
    for i in 0..CLAIMS_TOTAL {
        assert_eq!(registry.admit(&format!("10.0.1.{i}"), T), Ok(()));
    }
    assert_eq!(
        registry.admit("10.0.2.1", T + 5_000),
        Err(CLAIM_WINDOW_MS - 5_000)
    );
    assert_eq!(registry.admit("10.0.2.1", T + CLAIM_WINDOW_MS), Ok(()));
}

#[test]
fn five_wrong_codes_invalidate_every_live_code() {
    let registry = Registry::default();
    let first = created(&registry, T);
    let second = created(&registry, T);
    let wrong = |code: &str| {
        // Some valid code that is neither of the live ones.
        let mut guess = String::from("00000000");
        if normalize(code).as_deref() == Some(guess.as_str()) {
            guess = "11111111".into();
        }
        guess
    };
    let guess = wrong(&first.code);
    let guess = if normalize(&second.code).as_deref() == Some(guess.as_str()) {
        "22222222".to_owned()
    } else {
        guess
    };
    for n in 1..WRONG_CODES_BEFORE_INVALIDATION {
        assert_eq!(
            registry.redeem(&guess, "HTFP", "10.0.0.9", T + n as i64),
            Redeem::Invalid {
                wrong: n,
                invalidated: 0
            }
        );
    }
    assert_eq!(
        registry.redeem(&guess, "HTFP", "10.0.0.9", T + 10),
        Redeem::Invalid {
            wrong: WRONG_CODES_BEFORE_INVALIDATION,
            invalidated: 2
        }
    );
    for code in [&first, &second] {
        let status = registry.status(&code.id, T + 11).unwrap();
        assert_eq!(status.state, "cancelled");
        assert_eq!(status.reason.as_deref(), Some(BRUTE_FORCE_REASON));
        assert!(matches!(
            registry.redeem(&code.code, "HTFP", "10.0.0.2", T + 12),
            Redeem::Invalid { .. }
        ));
    }
    // A new code starts a new count; wrong codes with none live count nothing.
    let third = created(&registry, T + 20);
    assert_eq!(
        registry.redeem("garbage", "HTFP", "10.0.0.9", T + 21),
        Redeem::Invalid {
            wrong: 1,
            invalidated: 0
        }
    );
    assert!(matches!(
        registry.redeem(&third.code, "HTFP", "10.0.0.2", T + 22),
        Redeem::Matched { .. }
    ));
    assert_eq!(
        registry.redeem("garbage", "HTFP", "10.0.0.9", T + 23),
        Redeem::Invalid {
            wrong: 0,
            invalidated: 0
        }
    );
    let lines = registry.audit_lines().join("\n");
    assert!(lines.contains("invalidated after 5 wrong codes"), "{lines}");
}

// ---------------------------------------------------------------------------
// Over HTTP, with the station's upload-token scope.

struct Station {
    _dir: crate::recording_export::tests::TestDirectory,
    state: Arc<AppState>,
    app: Router,
}

async fn station() -> Station {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let dir = TestDirectory::new();
    let state = export_state(&dir.0, false).await;
    std::fs::write(
        dir.0.join("auth.json"),
        serde_json::json!({"version":1,"anonymous":{"view_data":false},"users":[
            {"username":"administrator","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}}]})
        .to_string(),
    )
    .unwrap();
    for (token, name) in [
        ("admin-session", "administrator"),
        ("viewer-session", "viewer"),
    ] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(name).execute(&state.auth_db).await.unwrap();
    }
    let app = Router::new()
        .route("/api/recordings/store", get(|| async { "reached" }))
        .merge(routes())
        .merge(crate::board_upload::routes())
        .layer(axum::middleware::from_fn(
            crate::board_upload::scope_upload_tokens,
        ))
        .with_state(state.clone());
    Station {
        _dir: dir,
        state,
        app,
    }
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
    from: &str,
) -> (StatusCode, serde_json::Value) {
    let mut request = axum::http::Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let mut request = request
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(from.parse().unwrap(), 40_000)));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into()));
    (status, value)
}

fn claim_body(code: &str, device_id: &str) -> serde_json::Value {
    serde_json::json!({"code": code, "kind": "HTFP", "device_name": "HTFP bench laptop", "device_id": device_id})
}

#[tokio::test]
async fn a_device_pairs_without_signing_in_and_receives_a_plain_upload_token() {
    let s = station().await;
    let app = &s.app;
    let admin = Some("admin-session");
    // Administrators only, except the claim.
    for (method, path, body) in [
        ("GET", KINDS_PATH, None),
        (
            "POST",
            CODES_PATH,
            Some(serde_json::json!({"kind": "HTFP"})),
        ),
    ] {
        let (status, _) = call(
            app,
            method,
            path,
            Some("viewer-session"),
            body.clone(),
            "10.0.0.1",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        let (status, _) = call(app, method, path, None, body, "10.0.0.1").await;
        assert_ne!(status, StatusCode::OK, "{path}");
    }
    let (status, kinds) = call(app, "GET", KINDS_PATH, admin, None, "10.0.0.1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kinds[0]["kind"], "HTFP");
    assert_eq!(
        kinds[0]["permissions"],
        serde_json::json!(["upload_board_data"])
    );
    let (status, _) = call(
        app,
        "POST",
        CODES_PATH,
        admin,
        Some(serde_json::json!({"kind": "NOPE"})),
        "10.0.0.1",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for ttl in [0, 8761] {
        let (status, _) = call(
            app,
            "POST",
            CODES_PATH,
            admin,
            Some(serde_json::json!({"kind": "HTFP", "ttl_hours": ttl})),
            "10.0.0.1",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ttl}");
    }
    let (status, code) = call(
        app,
        "POST",
        CODES_PATH,
        admin,
        Some(serde_json::json!({"kind": "HTFP", "label": "bench"})),
        "10.0.0.1",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{code}");
    assert_eq!(code["ttl_hours"], 8760, "a year by default");
    let shown = code["code"].as_str().unwrap().to_owned();
    let id = code["id"].as_str().unwrap().to_owned();
    let status_path = format!("{CODES_PATH}/{id}");
    let (_, waiting) = call(app, "GET", &status_path, admin, None, "10.0.0.1").await;
    assert_eq!(waiting["state"], "waiting");
    let (status, _) = call(
        app,
        "GET",
        &status_path,
        Some("viewer-session"),
        None,
        "10.0.0.1",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A wrong code: one answer, whatever the reason.
    let (status, wrong) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body("0000-0000", "bench-1")),
        "10.0.0.7",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(wrong["code"], "pairing_code_invalid");
    // The right one, typed loosely, with no Authorization header.
    let typed = shown.to_lowercase().replace('-', " ");
    let (status, claimed) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body(&typed, "bench-1")),
        "10.0.0.7",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    let token = claimed["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("gsu1."));
    assert_eq!(claimed["kind"], "HTFP");
    assert_eq!(claimed["station_id"], "primary");
    assert!(claimed["station_name"].is_string());
    assert!(claimed["http_port"].is_u64());
    assert!(
        claimed["tls_cert_sha256"].is_null(),
        "HTTPS is not running here"
    );
    // Single use.
    let (status, _) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body(&shown, "bench-2")),
        "10.0.0.8",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, done) = call(app, "GET", &status_path, admin, None, "10.0.0.1").await;
    assert_eq!(done["state"], "claimed");
    assert_eq!(done["device_name"], "HTFP bench laptop");
    assert_eq!(done["token_id"], claimed["token_id"]);

    // The token in the station's token list, labelled and marked paired.
    let (_, list) = call(
        app,
        "GET",
        "/api/admin/upload-tokens",
        admin,
        None,
        "10.0.0.1",
    )
    .await;
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["label"], "HTFP: HTFP bench laptop");
    assert_eq!(list[0]["issuer"], "administrator");
    assert_eq!(list[0]["paired"]["device_id"], "bench-1");
    assert_eq!(
        list[0]["permissions"],
        serde_json::json!(["upload_board_data"])
    );
    let year = list[0]["expires_at_ms"].as_i64().unwrap() - list[0]["created_ms"].as_i64().unwrap();
    assert_eq!(year, 8760 * 3_600_000);

    // Exactly the reach of a token issued by hand.
    let (_, manual) = call(
        app,
        "POST",
        "/api/admin/upload-tokens",
        admin,
        Some(serde_json::json!({"label": "by hand"})),
        "10.0.0.1",
    )
    .await;
    let manual = manual["token"].as_str().unwrap().to_owned();
    for (method, path) in [
        ("GET", "/api/board_sd/uploads"),
        ("GET", "/api/recordings/store"),
        ("GET", "/api/admin/upload-tokens"),
        ("GET", KINDS_PATH),
        ("POST", CODES_PATH),
        ("GET", status_path.as_str()),
    ] {
        let paired = call(app, method, path, Some(&token), None, "10.0.0.7")
            .await
            .0;
        let by_hand = call(app, method, path, Some(&manual), None, "10.0.0.7")
            .await
            .0;
        assert_eq!(paired, by_hand, "{method} {path}");
        let expected = if path == "/api/board_sd/uploads" {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(paired, expected, "{method} {path}");
    }

    // Pairing the same device again revokes its first token; another device keeps its own.
    let (_, again) = call(
        app,
        "POST",
        CODES_PATH,
        admin,
        Some(serde_json::json!({"kind": "HTFP"})),
        "10.0.0.1",
    )
    .await;
    let (status, second) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body(again["code"].as_str().unwrap(), "bench-1")),
        "10.0.0.7",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        app,
        "GET",
        "/api/board_sd/uploads",
        Some(&token),
        None,
        "10.0.0.7",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the first token is revoked"
    );
    let second = second["token"].as_str().unwrap().to_owned();
    let (status, _) = call(
        app,
        "GET",
        "/api/board_sd/uploads",
        Some(&second),
        None,
        "10.0.0.7",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = call(
        app,
        "GET",
        "/api/admin/upload-tokens",
        admin,
        None,
        "10.0.0.1",
    )
    .await;
    assert_eq!(
        list.as_array().unwrap().len(),
        2,
        "the re-paired token and the manual one"
    );
    // Revocable in the existing token list.
    let path = format!(
        "/api/admin/upload-tokens/{}/revoke",
        list.as_array()
            .unwrap()
            .iter()
            .find(|t| !t["paired"].is_null())
            .unwrap()["id"]
            .as_str()
            .unwrap()
    );
    let (status, _) = call(app, "POST", &path, admin, None, "10.0.0.1").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        app,
        "GET",
        "/api/board_sd/uploads",
        Some(&second),
        None,
        "10.0.0.7",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Cancel (DELETE, or POST …/cancel).
    let (_, third) = call(
        app,
        "POST",
        CODES_PATH,
        admin,
        Some(serde_json::json!({"kind": "HTFP"})),
        "10.0.0.1",
    )
    .await;
    let third_path = format!("{CODES_PATH}/{}", third["id"].as_str().unwrap());
    let (status, cancelled) = call(app, "DELETE", &third_path, admin, None, "10.0.0.1").await;
    assert_eq!(
        (status, cancelled["state"].as_str()),
        (StatusCode::OK, Some("cancelled"))
    );
    let (status, _) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body(third["code"].as_str().unwrap(), "bench-3")),
        "10.0.0.9",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, fourth) = call(
        app,
        "POST",
        CODES_PATH,
        admin,
        Some(serde_json::json!({"kind": "HTFP"})),
        "10.0.0.1",
    )
    .await;
    let (status, cancelled) = call(
        app,
        "POST",
        &format!("{CODES_PATH}/{}/cancel", fourth["id"].as_str().unwrap()),
        admin,
        None,
        "10.0.0.1",
    )
    .await;
    assert_eq!(
        (status, cancelled["state"].as_str()),
        (StatusCode::OK, Some("cancelled"))
    );

    // Never a code or a token in the audit lines.
    let lines = s.state.device_pairing.audit_lines();
    let text = lines.join("\n");
    assert!(text.contains("created by"), "{text}");
    assert!(text.contains("claimed by HTFP device"), "{text}");
    assert!(text.contains("cancelled by"), "{text}");
    assert!(text.contains("invalid code from 10.0.0.7"), "{text}");
    for secret in [
        shown.clone(),
        shown.replace('-', ""),
        again["code"].as_str().unwrap().to_owned(),
        third["code"].as_str().unwrap().replace('-', ""),
        token.clone(),
        second.clone(),
        token.trim_start_matches("gsu1.").to_owned(),
    ] {
        assert!(!text.contains(&secret), "a secret reached the log");
    }
}

#[tokio::test]
async fn claims_are_rate_limited_and_malformed_claims_refused() {
    let s = station().await;
    let app = &s.app;
    let (status, _) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(serde_json::json!({"code": "x"})),
        "10.0.0.5",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(app, "POST", CLAIM_PATH, None, Some(serde_json::json!({"code": "0000-0000", "kind": "HTFP", "device_name": "", "device_id": "a"})), "10.0.0.5").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(app, "POST", CLAIM_PATH, None, Some(serde_json::json!({"code": "0000-0000", "kind": "HTFP", "device_name": "x", "device_id": "has space"})), "10.0.0.5").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body("0000-0000", "a")),
        "10.0.0.5",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body("0000-0000", "a")),
        "10.0.0.5",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The sixth attempt from this address in a minute.
    let (status, limited) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body("0000-0000", "a")),
        "10.0.0.5",
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited["code"], "rate_limited");
    let retry = limited["retry_after_ms"].as_i64().unwrap();
    assert!(retry > 0 && retry <= CLAIM_WINDOW_MS, "{retry}");
    // Another address is not limited by this one.
    let (status, _) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body("0000-0000", "a")),
        "10.0.0.6",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Even the right code is refused while limited.
    let code = s
        .state
        .device_pairing
        .create(HTFP, None, "administrator", 1, now_ms())
        .unwrap();
    let (status, _) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body(&code.code, "a")),
        "10.0.0.5",
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // A code whose administrator is no longer one gives no token.
    std::fs::write(
        s._dir.0.join("auth.json"),
        serde_json::json!({"version":1,"anonymous":{"view_data":false},"users":[
            {"username":"administrator","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}}]})
        .to_string(),
    )
    .unwrap();
    let (status, refused) = call(
        app,
        "POST",
        CLAIM_PATH,
        None,
        Some(claim_body(&code.code, "a")),
        "10.0.0.6",
    )
    .await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("pairing_code_invalid"))
    );
    assert_eq!(
        s.state
            .device_pairing
            .status(&code.id, now_ms())
            .unwrap()
            .state,
        "cancelled"
    );
}
