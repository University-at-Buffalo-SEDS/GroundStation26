use super::routes::{update, update_manual};
use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use std::sync::Arc;
use tower::ServiceExt;

type Dir = crate::recording_export::tests::TestDirectory;

/// A station with a `sim` account (simulator_settings only), an `operator`
/// (send_commands) and a `viewer` (view_data only).
async fn station() -> (Dir, Arc<AppState>) {
    let root = Dir::new();
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    std::fs::write(
        root.0.join("auth.json"),
        json!({"version":1,"anonymous":{"view_data":true},"users":[
            {"username":"sim","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true,"simulator_settings":true}},
            {"username":"operator","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true,"send_commands":true}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for (token, name, cmd) in [
        ("sim-token", "sim", 0),
        ("operator-token", "operator", 1),
        ("viewer-token", "viewer", 0),
    ] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,?,0,9999999999999)")
            .bind(token).bind(name).bind(cmd).execute(&state.auth_db).await.unwrap();
    }
    load(&state, root.0.clone());
    (root, state)
}

async fn call(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Content-Type", "application/json");
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let app = crate::web::router(state.clone(), String::new());
    let response = app
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn revision(v: &Value) -> u64 {
    v["revision"].as_u64().unwrap()
}

fn manual_body(rev: u64) -> Value {
    json!({"expected_revision": rev, "manual": {
        "surface": {"wind_mps": 6.0, "wind_from_deg": 220.0, "gust_mps": 2.0, "temp_c": 12.0, "pressure_hpa": 1002.0},
        "levels": [{"h_agl_m": 1500.0, "speed_mps": 14.0, "from_deg": 250.0, "temp_c": 2.0},
                   {"h_agl_m": 500.0, "speed_mps": 9.0, "from_deg": 230.0}]}})
}

/// Command, action, fill and sequence endpoints, each with a body it accepts
/// (so a refusal is the permission's, not the body's).
async fn action_endpoints(state: &Arc<AppState>) -> Vec<(&'static str, &'static str, Value)> {
    let (_, fill) = call(
        state,
        "GET",
        "/api/fill_targets",
        Some("operator-token"),
        Value::Null,
    )
    .await;
    let (_, setup) = call(
        state,
        "GET",
        "/api/flight_setup",
        Some("operator-token"),
        Value::Null,
    )
    .await;
    let run = json!({"backend_instance": "0".repeat(32), "reset_epoch": "0".repeat(16), "run_id": "0".repeat(32)});
    vec![
        ("POST", "/api/command", json!("Abort")),
        ("POST", "/api/command", json!("StartFill")),
        ("POST", "/api/fill_targets", fill),
        ("POST", "/api/flight_setup", setup),
        ("POST", "/api/flight_setup/apply", json!({})),
        ("POST", "/api/auto_zero", json!({})),
        ("POST", "/api/gse/config", json!({})),
        ("POST", "/api/gse/sequences/cancel", run.clone()),
        ("POST", "/api/gse/sequences/pause", run.clone()),
        ("POST", "/api/gse/sequences/resume", run.clone()),
        ("POST", "/api/gse/sequences/dump", run),
        ("POST", "/api/gse/cold-flow/start", json!({})),
        ("POST", "/api/gse/abort/clear", json!({})),
        ("POST", "/api/apogee_planner/compute", json!({})),
        ("POST", "/api/apogee_planner/apply", json!({"plan_id": "x"})),
        ("POST", "/api/apogee_planner/weather/fetch", json!({})),
        ("PUT", "/api/apogee_planner/settings", json!({})),
        ("POST", "/api/flight_plans/run", json!({})),
        (
            "PUT",
            "/api/station/parameters",
            json!({"expected_revision": 0, "values": {"n2_bottle_psi": 2100.0}}),
        ),
    ]
}

/// Every action endpoint refuses `token` with the standard refusal.
async fn assert_refused(state: &Arc<AppState>, token: &str) {
    let mut wrong = Vec::new();
    for (method, uri, body) in action_endpoints(state).await {
        let (status, reply) = call(state, method, uri, Some(token), body).await;
        if !matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED) {
            wrong.push(format!("{method} {uri} -> {status} {reply}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{token} not refused by:\n{}",
        wrong.join("\n")
    );
}

#[tokio::test]
async fn a_simulator_settings_user_edits_the_simulator_and_nothing_else() {
    let (_root, state) = station().await;
    let (status, v) = call(&state, "GET", PATH, Some("sim-token"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["can_edit"], true);
    let (status, v) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        json!({"expected_revision": revision(&v), "values": {SOURCE_PROVIDER: false, SURFACE_REFRESH_MIN: 10}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let provider = v["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == SOURCE_PROVIDER)
        .unwrap();
    assert_eq!(provider["value"], false);
    assert_eq!(provider["updated_by"], "sim");
    let (status, v) = call(
        &state,
        "PUT",
        MANUAL_PATH,
        Some("sim-token"),
        manual_body(revision(&v)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["manual"]["entered_by"], "sim");
    assert!(v["manual"]["entered_ms"].as_i64().unwrap() > 0);
    // Stored sorted by height.
    assert_eq!(v["manual"]["levels"][0]["h_agl_m"], 500.0);
    // Every action and command endpoint refuses the account.
    assert_refused(&state, "sim-token").await;
    let (status, session) = call(
        &state,
        "GET",
        "/api/auth/session",
        Some("sim-token"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["can_edit_simulator_settings"], true);
    assert_eq!(session["permissions"]["send_commands"], false);
}

#[tokio::test]
async fn command_permission_implies_it_and_a_viewer_is_refused_both() {
    let (_root, state) = station().await;
    let (_, v) = call(&state, "GET", PATH, Some("operator-token"), Value::Null).await;
    assert_eq!(v["can_edit"], true);
    let (status, v) = call(
        &state,
        "PUT",
        MANUAL_PATH,
        Some("operator-token"),
        manual_body(revision(&v)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["manual"]["entered_by"], "operator");
    // The same request shapes reach the handlers for an account allowed to act.
    let (status, reply) = call(
        &state,
        "PUT",
        "/api/station/parameters",
        Some("operator-token"),
        json!({"expected_revision": 0, "values": {"n2_bottle_psi": 2100.0}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");

    let (_, v) = call(&state, "GET", PATH, Some("viewer-token"), Value::Null).await;
    assert_eq!(v["can_edit"], false);
    assert!(
        v["settings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["editable"] == false)
    );
    let rev = revision(&v);
    let (status, _) = call(
        &state,
        "PUT",
        PATH,
        Some("viewer-token"),
        json!({"expected_revision": rev, "values": {SOURCE_MANUAL: false}}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &state,
        "PUT",
        MANUAL_PATH,
        Some("viewer-token"),
        manual_body(rev),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Anonymous: refused.
    let (status, _) = call(&state, "PUT", MANUAL_PATH, None, manual_body(rev)).await;
    assert!(matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    assert_refused(&state, "viewer-token").await;
    // Nothing changed.
    let (_, after) = call(&state, "GET", PATH, Some("viewer-token"), Value::Null).await;
    assert_eq!(revision(&after), rev);
}

#[tokio::test]
async fn values_are_validated_and_one_bad_value_refuses_the_request() {
    let (_root, state) = station().await;
    let (_, v) = call(&state, "GET", PATH, Some("sim-token"), Value::Null).await;
    let rev = revision(&v);
    for bad in [
        json!({SOURCE_SYSTEM: "yes"}),
        json!({SURFACE_REFRESH_MIN: 1}),
        json!({SURFACE_REFRESH_MIN: 2.5}),
        json!({BARO_P_UNIT: "bar"}),
        json!({BARO_P_TYPE: "BAROMETER_DATA"}),
        json!({"no_such_setting": true}),
        json!({SOURCE_MANUAL: false, BARO_P_INDEX: 99}),
    ] {
        let (status, reply) = call(
            &state,
            "PUT",
            PATH,
            Some("sim-token"),
            json!({"expected_revision": rev, "values": bad}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {reply}");
    }
    let (status, reply) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        json!({"expected_revision": rev + 5, "values": {SOURCE_MANUAL: false}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(reply["current"]["settings"].is_array());
    let mut manual = manual_body(rev);
    manual["manual"]["surface"]["wind_mps"] = json!(99.0);
    let (status, _) = call(&state, "PUT", MANUAL_PATH, Some("sim-token"), manual).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, after) = call(&state, "GET", PATH, Some("sim-token"), Value::Null).await;
    assert_eq!(revision(&after), rev);
    // Choices of more than three options are selects; a disabled option says why.
    for s in after["settings"].as_array().unwrap() {
        let n = s["options"].as_array().map_or(0, |o| o.len());
        if n > 3 {
            assert_eq!(s["type"], "select", "{s}");
        }
        if s["type"] == "select" {
            assert!(n >= 2, "{s}");
        }
    }
    let types = after["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == BARO_P_TYPE)
        .unwrap();
    let baro = types["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["value"] == "BAROMETER_DATA")
        .unwrap();
    assert!(baro["disabled_reason"].as_str().unwrap().contains("rocket"));
}

#[tokio::test]
async fn the_mapped_ground_barometer_and_the_manual_entry_feed_the_weather() {
    let (root, state) = station().await;
    let _ = &root;
    let p = principal_named("sim");
    update(
        &state,
        &p,
        json!({"expected_revision": 0, "values": {BARO_P_TYPE: "OX_TANK_PRESSURE", BARO_P_INDEX: 0, BARO_P_UNIT: "hpa", SOURCE_PROVIDER: false}})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    // No fresh row yet: noted.
    let r = resolve(&state, &FlightExtras::default());
    let system = r.detail.sources.iter().find(|s| s.id == "system").unwrap();
    assert_eq!(
        system.note.as_deref(),
        Some("fill system barometer: no fresh value")
    );
    state.cache_recent_telemetry(crate::types::TelemetryRow {
        timestamp_ms: now_ms(),
        data_type: "OX_TANK_PRESSURE".into(),
        sender_id: "VB".into(),
        values: vec![Some(987.5)],
        over_range: 0,
        over_range_low: 0,
    });
    let r = resolve(&state, &FlightExtras::default());
    assert_eq!(r.snapshot.surface_pressure_pa, Some(98_750.0));
    assert_eq!(
        r.detail.surface["surface_pressure_pa"].label,
        "fill system barometer"
    );
    // The manual entry, newer than any fetch, sets the wind and its layers.
    update_manual(&state, &p, manual_body(1).to_string().as_bytes()).unwrap();
    let r = resolve(&state, &FlightExtras::default());
    assert_eq!(r.snapshot.wind_mps, 6.0);
    assert_eq!(
        r.detail.surface["surface_wind"].label,
        "manual entry by sim"
    );
    assert_eq!(r.detail.layers.len(), 2);
    // The provider is off: reported disabled, and the planner does not fetch.
    let provider = r
        .detail
        .sources
        .iter()
        .find(|s| s.id == "weather_provider")
        .unwrap();
    assert_eq!(provider.note.as_deref(), Some("disabled"));
    let refused = planner::fetch_weather_gap(&state, None, true, 0).await;
    assert_eq!(refused.unwrap_err().0, StatusCode::CONFLICT);
    assert!(provider::refresh(&state).await.is_empty());
    // Saved: a restart reads it back.
    let again = crate::recording_export::tests::export_state(&root.0, false).await;
    load(&again, root.0.clone());
    assert_eq!(
        effective(&again).baro.unwrap().pressure.unwrap().0,
        "OX_TANK_PRESSURE"
    );
    assert!(rt(&again).inner.lock().unwrap().file.manual.is_some());
}

fn principal_named(name: &str) -> AuthPrincipal {
    AuthPrincipal {
        roles: vec![],
        username: Some(name.into()),
        permissions: crate::auth::Permissions {
            view_data: true,
            simulator_settings: true,
            ..Default::default()
        },
        expires_at_ms: None,
        anonymous: false,
        session_type: Some("session".into()),
        command_access: Default::default(),
        calibration_access: Default::default(),
    }
}

/// A local stand-in for the provider: `/current`, `/meta` and the forecast.
async fn provider_server(fail: bool) -> String {
    use axum::routing::get;
    let current = json!({"current": {"time": "2026-12-05T13:00", "temperature_2m": 12.1, "surface_pressure": 992.0,
        "wind_speed_10m": 4.66, "wind_direction_10m": 246, "wind_gusts_10m": 11.6, "relative_humidity_2m": 92}});
    let meta = json!({"last_run_initialisation_time": 1796450400_i64, "last_run_availability_time": 1796469977_i64, "update_interval_seconds": 21600});
    let app = axum::Router::new()
        .route(
            "/current",
            get(move || async move {
                if fail {
                    (StatusCode::SERVICE_UNAVAILABLE, String::new())
                } else {
                    (StatusCode::OK, current.to_string())
                }
            }),
        )
        .route("/meta", get(move || async move { meta.to_string() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn the_provider_refreshes_the_surface_and_backs_off_after_a_failure() {
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _serial = SERIAL.lock().await;
    let (_root, state) = station().await;
    let p = principal_named("sim");
    update(
        &state,
        &p,
        json!({"expected_revision": 0, "values": {SOURCE_PROVIDER: true}})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let base = provider_server(false).await;
    *weather_root() = Some(base);
    let fetched = provider::refresh(&state).await;
    assert!(
        fetched.contains(&"surface") && fetched.contains(&"meta"),
        "{fetched:?}"
    );
    let obs = rt(&state)
        .inner
        .lock()
        .unwrap()
        .provider
        .observation
        .clone()
        .unwrap();
    assert!((obs.wind_mps - 4.66).abs() < 1e-9);
    assert!((obs.gust_mps - (11.6 - 4.66)).abs() < 1e-9);
    assert_eq!(obs.pressure_pa, Some(99_200.0));
    // Not due again yet: nothing fetched.
    let again = provider::refresh(&state).await;
    assert!(!again.contains(&"surface"), "{again:?}");
    // The observation is the surface source (the forecast fetch has no network here).
    let r = resolve(&state, &FlightExtras::default());
    assert_eq!(
        r.detail.surface["surface_wind"].label,
        "observation (Open-Meteo current conditions)"
    );
    // A failing service: backed off, the last good copy kept.
    *weather_root() = Some(provider_server(true).await);
    rt(&state).inner.lock().unwrap().provider.next_surface_ms = 0;
    let before = now_ms();
    provider::refresh(&state).await;
    let c = rt(&state).inner.lock().unwrap().provider.clone();
    assert!(c.observation.is_some());
    assert_eq!(c.surface_failures, 1);
    assert!(c.next_surface_ms >= before + provider::backoff_ms(5 * 60_000, 1) - 1_000);
    assert!(c.last_error.is_some());
    *weather_root() = None;
    assert_eq!(provider::backoff_ms(5 * 60_000, 10), 30 * 60_000);
}

fn weather_root() -> std::sync::MutexGuard<'static, Option<String>> {
    crate::apogee_planner::weather::TEST_ROOT_URL
        .lock()
        .unwrap()
}

#[tokio::test]
async fn the_run_kind_is_a_select_that_needs_simulator_settings_to_change() {
    let (_root, state) = station().await;
    let (status, view) = call(&state, "GET", PATH, Some("viewer-token"), Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let s = view["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == RUN_KIND)
        .unwrap()
        .clone();
    assert_eq!(s["type"], "select");
    assert_eq!(s["default"], "auto");
    assert_eq!(s["value"], "auto");
    assert_eq!(s["editable"], false);
    let options: Vec<&str> = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    assert_eq!(options, ["auto", "flight", "test_fire"]);
    let rev = revision(&view);
    let body = json!({"expected_revision": rev, "values": {RUN_KIND: "test_fire"}});
    // A viewer may not change it.
    let (status, _) = call(&state, "PUT", PATH, Some("viewer-token"), body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(run_kind_setting(&state), "auto");
    // An operator (actions permission implies simulator_settings) may.
    let (status, after) = call(&state, "PUT", PATH, Some("operator-token"), body).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(run_kind_setting(&state), "test_fire");
    // Not one of its options: refused.
    let bad = json!({"expected_revision": revision(&after), "values": {RUN_KIND: "hitl"}});
    let (status, _) = call(&state, "PUT", PATH, Some("sim-token"), bad).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(run_kind_setting(&state), "test_fire");
}
