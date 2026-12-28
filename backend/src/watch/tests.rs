use super::*;
use crate::recording_export::tests::{TestDirectory, export_state};
use axum::body::Body;
use axum::http::Request as HttpRequest;
use tower::ServiceExt;

#[test]
fn clock_text_extends_past_an_hour() {
    let text = |kind, ms| clock_text(&Clock { kind, ms });
    assert_eq!(text("tminus", 9_500), "T- 00:09");
    assert_eq!(text("tminus", -5), "T- 00:00");
    assert_eq!(text("tplus", 6_000_000), "T+ 1:40:00");
    assert_eq!(text("tplus", 93_784_000), "T+ 1:02:03:04");
    assert_eq!(text("tplus", i64::MAX), "T+ 106751991167:07:12:55");
    // Idle: the countdown length; dashes only without one.
    assert_eq!(text("idle", 10_000), "T- 00:10");
    assert_eq!(text("idle", 0), "T- --:--");
}

#[test]
fn unlisted_commands_get_operator_labels_never_raw_names() {
    let policy = crate::sequences::default_action_policy();
    let commands = ["ContinueFillSequence", "Dump", "NitrogenClose", "ReinitIMU"];
    let layout: Vec<LayoutAction> = vec![
        ("Dump".into(), "Dump".into(), None),
        // A layout entry whose label is the command name is not a label.
        ("ReinitIMU".into(), "ReinitIMU".into(), None),
    ];
    let catalog = action_catalog(
        &commands,
        |_| true,
        &policy,
        &layout,
        dashboard_items(false),
    );
    let label = |cmd: &str| {
        catalog
            .actions
            .iter()
            .find(|a| a.cmd == cmd)
            .map(|a| a.label.clone())
    };
    assert_eq!(
        label("ContinueFillSequence").as_deref(),
        Some("Continue fill")
    );
    assert_eq!(label("NitrogenClose").as_deref(), Some("Close nitrogen"));
    assert_eq!(label("Dump").as_deref(), Some("Dump"));
    assert_eq!(label("ReinitIMU").as_deref(), Some("Reinit IMU"));
    // Every watch-eligible command of every mode has a readable label.
    for catalog in crate::sequences::every_mode_catalog() {
        for cmd in catalog.iter().filter(|c| command_watch_eligible(c)) {
            let text = catalog_label(cmd);
            assert!(
                text.contains(' ') || !text.chars().skip(1).any(char::is_uppercase),
                "{cmd} -> {text}"
            );
        }
    }
    assert_eq!(readable_command("IgniterSequence"), "Igniter sequence");
    assert_eq!(readable_command("ResetTClock"), "Reset T clock");
    assert_eq!(readable_command("FcSdRetry"), "Fc sd retry");
}

fn none(_: &str, _: Option<&str>, _: usize) -> Option<(f64, i64)> {
    None
}

#[test]
fn a_watch_token_may_send_a_proximity_flag_and_nothing_else_new() {
    assert!(watch_token_allowed(&Method::POST, "/api/proximity/report"));
    for (method, path) in [
        (Method::GET, "/api/proximity"),
        (Method::PUT, "/api/proximity/settings"),
        (Method::POST, "/api/proximity/override"),
        (Method::POST, "/api/proximity/dismiss"),
        (Method::GET, "/api/proximity/report"),
    ] {
        assert!(!watch_token_allowed(&method, path), "{method} {path}");
    }
}

#[test]
fn a_watch_token_may_reach_crew_voice_and_nothing_else_of_voice_or_media() {
    assert!(watch_token_allowed(&Method::GET, VOICE_WS_PATH));
    assert!(watch_token_allowed(&Method::GET, VOICE_STATUS_PATH));
    for (method, path) in [
        (Method::POST, VOICE_STATUS_PATH),
        (Method::POST, VOICE_WS_PATH),
        (Method::GET, "/api/voice/ws/"),
        (Method::GET, "/api/program/commentary/ws"),
        (Method::GET, "/radio"),
        (Method::GET, "/studio-audio"),
        (Method::GET, "/api/media-assets/program/audio"),
        (Method::POST, "/api/live_streams/control"),
    ] {
        assert!(!watch_token_allowed(&method, path), "{method} {path}");
    }
}

fn base_input<'a>(
    telemetry: &'a dyn Fn(&str, Option<&str>, usize) -> Option<(f64, i64)>,
) -> Inputs<'a> {
    Inputs {
        now_ms: 100_000,
        rrls: false,
        flight_state: "In flight · Descent".into(),
        clock: Some(Clock {
            kind: "tplus",
            ms: 83_000,
        }),
        boards: Some((5, 6)),
        telemetry,
        fixes: [None, None, None],
        rocket_heading: None,
        metric: true,
        stale_after_s: 30,
        actions: BTreeMap::new(),
        bindings: &[],
    }
}

#[test]
fn launch_and_pyro_are_excluded_and_abort_is_eligible() {
    for cmd in [
        "Launch",
        "GroundStationLaunch",
        "Igniter",
        "IgniterSequence",
        "DeployParachute",
        "ExpandParachute",
        "ResetLaunchLatch",
        "ToggleLaunchInterlock",
        "TogglePhysicalLaunchMode",
        "RecoverStation",
        "RadioRejectTest",
        "IgtEnter",
        "IgtThrust",
        "ToggleButtonInterlock",
        "NotACommand",
    ] {
        assert!(
            !command_watch_eligible(cmd),
            "{cmd} must not be watch-eligible"
        );
        assert!(excluded_reason(cmd).is_some());
    }
    for cmd in [
        "Abort",
        "Dump",
        "Nitrogen",
        "ToggleFlightBuzzer",
        "ResetTClock",
    ] {
        assert!(
            command_watch_eligible(cmd),
            "{cmd} should be watch-eligible"
        );
    }
    // Nothing is marked watch-safe by default.
    assert!(WATCH_SAFE_OVERRIDES.is_empty());
}

#[test]
fn catalog_lists_only_permitted_eligible_commands_with_policy_state() {
    let mut policy = crate::sequences::default_action_policy();
    for control in &mut policy.controls {
        if control.cmd == "Dump" {
            control.enabled = false;
            control.disabled_reason = Some("Fill in progress.".into());
        }
    }
    let confirm = crate::layout::ActionConfirm {
        title: "Dump?".into(),
        message: "Opens the dump valve.".into(),
        button: "Dump".into(),
    };
    let layout: Vec<LayoutAction> =
        vec![("Dump".into(), "Dump valve".into(), Some(confirm.clone()))];
    let commands = ["Abort", "Dump", "Launch", "Nitrogen", "Igniter"];
    let catalog = action_catalog(
        &commands,
        |cmd| cmd != "Nitrogen",
        &policy,
        &layout,
        dashboard_items(false),
    );
    let cmds: Vec<_> = catalog.actions.iter().map(|a| a.cmd.as_str()).collect();
    // Layout order first (Dump), then the rest in catalog order.
    assert_eq!(cmds, vec!["Dump", "Abort"]);
    let dump = &catalog.actions[0];
    assert_eq!(dump.label, "Dump valve");
    assert_eq!(dump.confirm.as_ref(), Some(&confirm));
    assert!(!dump.enabled);
    assert_eq!(dump.reason.as_deref(), Some("Fill in progress."));
    assert!(
        catalog.actions[1].abort
            && catalog.actions[1].enabled
            && catalog.actions[1].confirm.is_none()
    );
    let excluded: Vec<_> = catalog.excluded.iter().map(|a| a.cmd.as_str()).collect();
    assert_eq!(excluded, vec!["Launch", "Igniter"]);
    assert_eq!(catalog.max_per_page, 2);
    assert_eq!(catalog.dashboard.actions, vec!["Abort"]);
    assert_eq!(catalog.dashboard.items, dashboard_items(false));
    // Abort not permitted: no default dashboard action.
    let none = action_catalog(
        &commands,
        |cmd| cmd != "Abort",
        &policy,
        &[],
        dashboard_items(true),
    );
    assert!(none.dashboard.actions.is_empty());
}

#[test]
fn dashboard_default_items_are_watch_items() {
    for test_fire in [false, true] {
        for id in dashboard_items(test_fire) {
            assert!(ITEMS.iter().any(|def| def.id == id), "{id}");
        }
    }
}

#[test]
fn abort_is_always_pressable_and_others_follow_the_policy() {
    let mut policy = crate::sequences::default_action_policy();
    policy.software_buttons_enabled = false;
    for control in &mut policy.controls {
        control.enabled = false;
    }
    assert_eq!(
        action_state("Abort", &policy),
        ActionState {
            enabled: true,
            ..ActionState::default()
        }
    );
    let dump = action_state("Dump", &policy);
    assert!(!dump.enabled && dump.reason.is_some() && !dump.active);
    // A confirmed open output lights the watch button, enabled or not.
    let control = policy
        .controls
        .iter_mut()
        .find(|c| c.cmd == "Dump")
        .unwrap();
    control.actuated = Some(true);
    assert!(action_state("Dump", &policy).active);
    let wire = serde_json::to_value(action_state("Dump", &policy)).unwrap();
    assert_eq!(wire["active"], true);
    assert!(
        serde_json::to_value(action_state("Abort", &policy))
            .unwrap()
            .get("active")
            .is_none()
    );
    assert_eq!(
        action_state("NoSuchControl", &policy).reason.as_deref(),
        Some("Not available in this station mode.")
    );
}

/// Same values as the phone's snapshot builder for the same inputs
/// (frontend snapshot.rs `direct_status_matches_gs_builder`).
#[test]
fn status_matches_phone_snapshot_content() {
    let telemetry = |dt: &str, _: Option<&str>, index: usize| match (dt, index) {
        ("DESCENT_STATE", 2) => Some((1234.4, 99_800)),
        ("DESCENT_STATE", 3) => Some((-6.15, 99_800)),
        ("OX_TANK_PRESSURE", 0) => Some((812.0, 50_000)),
        _ => None,
    };
    let mut input = base_input(&telemetry);
    input.fixes[0] = Some(Fix {
        lat: 32.99,
        lon: -106.97,
        alt_m: Some(1401.0),
        age_ms: 3_000,
        stale: false,
        manual: false,
        source: "Rocket GPS".into(),
    });
    input.fixes[1] = Some(Fix {
        lat: 32.98,
        lon: -106.98,
        alt_m: None,
        age_ms: 99_999,
        stale: false,
        manual: true,
        source: String::new(),
    });
    let status = build_status(&input);
    let value = serde_json::to_value(&status).unwrap();
    assert_eq!(value["mode"], "live");
    assert_eq!(value["source"], "direct");
    assert_eq!(value["station"]["link"], "connected");
    assert_eq!(value["station"]["telemetry_age_ms"], 200);
    assert_eq!(value["items"]["altitude"]["text"], "1234");
    assert_eq!(value["items"]["altitude"]["unit"], "m");
    assert_eq!(value["items"]["velocity"]["text"], "-6.2");
    // Past its stale limit: no data, never the old number.
    assert_eq!(value["items"]["tank_pressure"]["text"], "No data");
    assert!(value["items"]["tank_pressure"].get("value").is_none());
    assert_eq!(value["items"]["tank_pressure"]["age_ms"], 50_000);
    assert_eq!(value["items"]["tank_pressure"]["stale"], true);
    assert_eq!(value["items"]["tank_pressure"]["level"], "warn");
    assert_eq!(value["items"]["t_clock"]["text"], "T+ 01:23");
    assert_eq!(
        value["items"]["flight_state"]["text"],
        "In flight · Descent"
    );
    assert_eq!(value["items"]["boards"]["text"], "5/6");
    assert_eq!(value["items"]["boards"]["level"], "warn");
    assert_eq!(value["items"]["station_link"]["text"], "OK · 0s");
    assert_eq!(value["items"]["rocket_fix_age"]["text"], "3s");
    assert_eq!(value["items"]["gps_sats"]["text"], "--");
    assert_eq!(value["items"]["gps_sats"]["level"], "unknown");
    assert_eq!(value["targets"][0]["id"], "rocket");
    assert_eq!(value["targets"][1]["label"], "Ground station (saved)");
    assert_eq!(value["targets"][1]["age_ms"], 0);
    assert_eq!(value["targets"][1]["fallback"], true);
    assert_eq!(status.items.len(), ITEMS.len());
    // Imperial converts lengths and speeds only.
    let mut imperial = base_input(&telemetry);
    imperial.metric = false;
    let value = serde_json::to_value(build_status(&imperial)).unwrap();
    assert_eq!(value["items"]["altitude"]["text"], "4050");
    assert_eq!(value["items"]["altitude"]["unit"], "ft");
    assert_eq!(value["items"]["velocity"]["unit"], "ft/s");
    // Small: well under the phone's 32 KiB message limit.
    assert!(serde_json::to_vec(&status).unwrap().len() < 8 * 1024);
    let empty = build_status(&base_input(&none));
    assert_eq!(empty.station.telemetry_age_ms, None);
    assert_eq!(empty.items["station_link"].text, "OK");
}

/// The shipped layouts name exactly the built-in channels, so a SEDS
/// watch shows what it did before the bindings moved to the layout.
#[test]
fn shipped_layouts_bind_the_built_in_watch_channels() {
    let built_in = wanted_channels(&[]);
    for file in [
        "layout/layout.json",
        "layout/layout_hitl.json",
        "layout/layout_test_fire.json",
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        let layout: crate::layout::LayoutConfig =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(!layout.watch_items.is_empty(), "{file}");
        for item in ITEMS {
            assert_eq!(
                item_channels(item, &layout.watch_items),
                item_channels(item, &[]),
                "{file}: {}",
                item.id
            );
        }
        assert_eq!(wanted_channels(&layout.watch_items), built_in, "{file}");
        assert_eq!(
            item_channels(
                ITEMS.iter().find(|i| i.id == "av_battery").unwrap(),
                &layout.watch_items
            )
            .unwrap()[0],
            ("BATTERY_VOLTAGE".into(), Some("PB".into()), 0)
        );
    }
}

/// Another vehicle rebinds an item in its layout; the status reads it.
#[test]
fn a_layout_binding_replaces_an_items_channels() {
    let bindings = vec![crate::layout::WatchItemBinding {
        id: "tank_pressure".into(),
        channels: vec![crate::layout::WatchChannel {
            data_type: "LOX_TANK_PSI".into(),
            sender_id: Some("EB".into()),
            index: 1,
        }],
    }];
    let telemetry = |dt: &str, sender: Option<&str>, index: usize| match (dt, sender, index) {
        ("LOX_TANK_PSI", Some("EB"), 1) => Some((431.0, 99_900)),
        ("OX_TANK_PRESSURE", None, 0) => Some((812.0, 99_900)),
        _ => None,
    };
    let mut input = base_input(&telemetry);
    input.bindings = &bindings;
    assert_eq!(build_status(&input).items["tank_pressure"].text, "431");
    assert!(wanted_channels(&bindings).contains(&("LOX_TANK_PSI".into(), Some("EB".into()), 1)));
    assert!(!wanted_channels(&bindings).contains(&("OX_TANK_PRESSURE".into(), None, 0)));
    input.bindings = &[];
    assert_eq!(build_status(&input).items["tank_pressure"].text, "812");
}

#[test]
fn registry_mirror_matches_phone_ids() {
    // Keep in sync with the phone registry and watch/test-vectors.json
    // `direct_status.item_ids`.
    let ids: Vec<_> = ITEMS.iter().map(|i| i.id).collect();
    assert_eq!(
        ids,
        vec![
            "flight_state",
            "t_clock",
            "altitude",
            "velocity",
            "gps_altitude",
            "gps_sats",
            "rocket_fix_age",
            "tank_pressure",
            "chamber_pressure",
            "loadcell_mass",
            "fill_percent",
            "station_link",
            "boards",
            "av_battery"
        ]
    );
}

#[test]
fn launch_clock_matches_phone_semantics() {
    use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
    let msg = |kind, anchor, duration| LaunchClockMsg {
        kind,
        anchor_timestamp_ms: anchor,
        duration_ms: duration,
    };
    assert_eq!(
        launch_clock(&msg(LaunchClockKind::Idle, None, None), 0),
        Some(Clock {
            kind: "idle",
            ms: crate::state::LAUNCH_COUNTDOWN_DURATION_MS
        })
    );
    // An idle clock that already carries its length (the UI's presentation) keeps it.
    assert_eq!(
        launch_clock(&msg(LaunchClockKind::Idle, None, Some(7_000)), 0),
        Some(Clock {
            kind: "idle",
            ms: 7_000
        })
    );
    assert_eq!(
        launch_clock(
            &msg(LaunchClockKind::TMinus, Some(1_000), Some(10_000)),
            4_000
        ),
        Some(Clock {
            kind: "tminus",
            ms: 7_000
        })
    );
    assert_eq!(
        launch_clock(
            &msg(LaunchClockKind::TMinus, Some(1_000), Some(10_000)),
            40_000
        ),
        Some(Clock {
            kind: "tminus",
            ms: 0
        })
    );
    assert_eq!(
        launch_clock(&msg(LaunchClockKind::TMinus, None, None), 0),
        None
    );
    assert_eq!(
        launch_clock(&msg(LaunchClockKind::TPlus, Some(1_000), None), 5_000),
        Some(Clock {
            kind: "tplus",
            ms: 4_000
        })
    );
    assert_eq!(
        launch_clock(&msg(LaunchClockKind::TPlus, None, Some(2_500)), 5_000),
        Some(Clock {
            kind: "tplus",
            ms: 2_500
        })
    );
}

#[test]
fn latest_values_pick_newest_row_per_channel() {
    let row = |ts, dt: &str, sender: &str, values: Vec<Option<f32>>| crate::types::TelemetryRow {
        timestamp_ms: ts,
        data_type: dt.into(),
        sender_id: sender.into(),
        values,
        over_range: 0,
        over_range_low: 0,
    };
    let rows: std::collections::VecDeque<_> = vec![
        row(1, "OX_TANK_PRESSURE", "VB", vec![Some(10.0)]),
        row(2, "BATTERY_VOLTAGE", "XX", vec![Some(9.0)]),
        row(3, "OX_TANK_PRESSURE", "VB", vec![Some(20.0)]),
        row(4, "BATTERY_VOLTAGE", "PB", vec![Some(15.5)]),
        row(
            5,
            "DESCENT_STATE",
            "FC",
            vec![None, None, Some(100.0), None],
        ),
    ]
    .into();
    let found = latest_values(&rows, &[]);
    assert_eq!(found[&("OX_TANK_PRESSURE".into(), None, 0)], (20.0, 3));
    assert_eq!(
        found[&("BATTERY_VOLTAGE".into(), Some("PB".into()), 0)],
        (15.5, 4)
    );
    assert_eq!(found[&("DESCENT_STATE".into(), None, 2)], (100.0, 5));
    assert!(!found.contains_key(&("DESCENT_STATE".into(), None, 3)));
}

// --- HTTP: tokens, scope, revocation, admission ---

async fn fixture() -> (TestDirectory, Arc<AppState>, axum::Router) {
    let root = TestDirectory::new();
    let state = export_state(&root.0, false).await;
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"users":[
            {"username":"operator","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true,"send_commands":true},
             "command_access":{"allowed_commands":["Abort","Dump","Launch","Igniter"]}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}},
            {"username":"speaker","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true,"voice_transmit":true}},
            {"username":"administrator","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for (token, name) in [
        ("operator-phone", "operator"),
        ("operator-phone-2", "operator"),
        ("viewer-phone", "viewer"),
        ("speaker-phone", "speaker"),
        ("admin-phone", "administrator"),
    ] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,1,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(name).execute(&state.auth_db).await.unwrap();
    }
    let app = Router::new()
        .route("/api/command", post(|| async { "reached" }))
        .route("/api/auth/logout", post(crate::web::logout))
        .route("/api/recent", get(|| async { "reached" }))
        .route("/api/action_policy", get(|| async { "reached" }))
        .route("/ws", get(|| async { "reached" }))
        .route("/tiles/{z}/{x}/{y}", get(|| async { "tile" }))
        .route("/tiles/{z}/{x}/{y}/extra", get(|| async { "reached" }))
        .route(
            VOICE_STATUS_PATH,
            get(|| async { "reached" }).post(|| async { "reached" }),
        )
        .route(VOICE_WS_PATH, get(|| async { "reached" }))
        .route("/api/voice/ws/extra", get(|| async { "reached" }))
        .route("/radio", get(|| async { "reached" }))
        .route("/api/program/commentary/ws", get(|| async { "reached" }))
        .route("/api/live_streams/control", post(|| async { "reached" }))
        .route(
            "/api/media-assets/program/audio",
            get(|| async { "reached" }),
        )
        .merge(routes())
        .layer(axum::middleware::from_fn(scope_watch_tokens))
        .with_state(state.clone());
    (root, state, app)
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let mut request = HttpRequest::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let request = match body {
        Some(body) => request
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn issue(
    app: &axum::Router,
    parent: &str,
    device: &str,
    commands: &[&str],
) -> WatchTokenGrant {
    let (status, body) = call(
        app,
        "POST",
        "/api/auth/watch-token",
        Some(parent),
        Some(serde_json::json!({"device_id": device, "commands": commands})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    WatchTokenGrant {
        token: value["token"].as_str().unwrap().into(),
        device_id: value["device_id"].as_str().unwrap().into(),
        expires_at_ms: value["expires_at_ms"].as_i64().unwrap(),
        commands: serde_json::from_value(value["commands"].clone()).unwrap(),
        voice: value["voice"].as_bool().unwrap(),
    }
}

async fn issue_voice(app: &axum::Router, parent: &str, device: &str) -> WatchTokenGrant {
    let (status, body) = call(
        app,
        "POST",
        "/api/auth/watch-token",
        Some(parent),
        Some(serde_json::json!({"device_id": device, "commands": ["Abort"], "voice": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    WatchTokenGrant {
        token: value["token"].as_str().unwrap().into(),
        device_id: value["device_id"].as_str().unwrap().into(),
        expires_at_ms: value["expires_at_ms"].as_i64().unwrap(),
        commands: serde_json::from_value(value["commands"].clone()).unwrap(),
        voice: value["voice"].as_bool().unwrap(),
    }
}

#[tokio::test]
async fn voice_is_granted_only_with_the_voice_permission_and_rechecked_on_use() {
    let (root, state, app) = fixture().await;
    let voice = |token: String| {
        let state = state.clone();
        async move {
            state
                .auth
                .authorize_token(&state.auth_db, Some(&token), Permission::VoiceTransmit)
                .await
        }
    };
    // Without the account permission the request is narrowed to no voice.
    let operator = issue_voice(&app, "operator-phone", "phone-o").await;
    assert!(!operator.voice);
    assert!(matches!(
        voice(operator.token.clone()).await,
        Err(AuthFailure::Forbidden(_))
    ));
    // Not asked for: not granted, even for a speaker.
    let quiet = issue(&app, "speaker-phone", "phone-q", &[]).await;
    assert!(!quiet.voice);
    assert!(voice(quiet.token.clone()).await.is_err());
    // A speaker asking gets voice, and nothing beyond it.
    let speaker = issue_voice(&app, "speaker-phone", "phone-s").await;
    assert!(speaker.voice);
    let principal = voice(speaker.token.clone()).await.unwrap();
    assert!(principal.roles.is_empty());
    assert!(!principal.permissions.camera_publish && !principal.permissions.sign_checklists);
    assert!(!principal.permissions.set_system_time && !principal.calibration_access.view);
    assert!(!principal.can_manage_stream());
    assert!(matches!(
        state
            .auth
            .authorize_token(
                &state.auth_db,
                Some(&speaker.token),
                Permission::SendCommands
            )
            .await,
        Err(AuthFailure::Forbidden(_))
    ));
    // Administrators inherit voice.
    assert!(issue_voice(&app, "admin-phone", "phone-a").await.voice);
    // Revoking the account's permission stops the existing token at once.
    let users: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.0.join("auth.json")).unwrap()).unwrap();
    let mut revoked = users.clone();
    for user in revoked["users"].as_array_mut().unwrap() {
        if user["username"] == "speaker" {
            user["permissions"]["voice_transmit"] = false.into();
        }
    }
    std::fs::write(root.0.join("auth.json"), revoked.to_string()).unwrap();
    assert!(matches!(
        voice(speaker.token.clone()).await,
        Err(AuthFailure::Forbidden(_))
    ));
    std::fs::write(root.0.join("auth.json"), users.to_string()).unwrap();
    assert!(voice(speaker.token.clone()).await.is_ok());
    // The grant does not widen the router scope beyond the voice endpoints.
    let token = Some(speaker.token.as_str());
    assert_eq!(
        call(&app, "GET", "/api/voice/status", token, None).await.0,
        StatusCode::OK
    );
    for (method, uri) in [
        ("GET", "/radio"),
        ("GET", "/api/program/commentary/ws"),
        ("POST", "/api/live_streams/control"),
        ("GET", "/api/media-assets/program/audio"),
        ("POST", "/api/voice/status"),
        ("GET", "/api/voice/ws/extra"),
        ("GET", "/api/recent"),
    ] {
        assert_eq!(
            call(&app, method, uri, token, None).await.0,
            StatusCode::FORBIDDEN,
            "{method} {uri}"
        );
    }
}

#[tokio::test]
async fn token_scope_excludes_launch_pyro_and_unpermitted_commands() {
    let (_root, state, app) = fixture().await;
    let grant = issue(
        &app,
        "operator-phone",
        "phone-1",
        &["Abort", "Dump", "Launch", "Igniter", "Nitrogen", "Dump"],
    )
    .await;
    assert!(grant.token.starts_with("gsw1."));
    // Launch/Igniter are never watch-eligible; Nitrogen is not in the
    // account's command list; duplicates collapse.
    assert_eq!(grant.commands, vec!["Abort", "Dump"]);
    // The table stores only a digest of the token.
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_sessions WHERE token = ?")
        .bind(&grant.token)
        .fetch_one(&state.auth_db)
        .await
        .unwrap();
    assert_eq!(stored, 0);
    let principal = state
        .auth
        .authorize_token(&state.auth_db, Some(&grant.token), Permission::SendCommands)
        .await
        .unwrap();
    assert!(principal.allows_command_name("Abort"));
    assert!(principal.allows_command_name("Dump"));
    assert!(!principal.allows_command_name("Launch"));
    assert!(principal.roles.is_empty());
    assert!(!principal.calibration_access.edit && !principal.permissions.sign_checklists);
    assert_eq!(principal.session_type.as_deref(), Some("watch"));
}

#[tokio::test]
async fn admin_watch_token_has_no_admin_authority_or_launch() {
    let (_root, state, app) = fixture().await;
    let grant = issue(&app, "admin-phone", "phone-a", &["Launch", "Abort"]).await;
    assert_eq!(grant.commands, vec!["Abort"]);
    let principal = state
        .auth
        .authorize_token(&state.auth_db, Some(&grant.token), Permission::ViewData)
        .await
        .unwrap();
    assert!(!principal.is_admin());
    assert!(!principal.allows_command_name("Launch"));
    assert!(!principal.permissions.set_system_time);
}

#[tokio::test]
async fn viewer_token_is_read_only() {
    let (_root, state, app) = fixture().await;
    let grant = issue(&app, "viewer-phone", "phone-v", &["Abort"]).await;
    assert!(grant.commands.is_empty());
    assert!(matches!(
        state
            .auth
            .authorize_token(&state.auth_db, Some(&grant.token), Permission::SendCommands)
            .await,
        Err(AuthFailure::Forbidden(_))
    ));
    let (status, _) = call(&app, "GET", STATUS_PATH, Some(&grant.token), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn watch_tokens_reach_only_the_watch_endpoints() {
    let (_root, _state, app) = fixture().await;
    let grant = issue(&app, "operator-phone", "phone-1", &["Abort"]).await;
    let token = Some(grant.token.as_str());
    let (status, body) = call(
        &app,
        "GET",
        "/api/watch/status?units=imperial&actions=Abort,Launch,Dump",
        token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["v"], 1);
    assert_eq!(value["source"], "direct");
    // Only the token's own commands are reported.
    assert!(value["actions"]["Abort"]["enabled"].as_bool().unwrap());
    assert!(value["actions"].get("Launch").is_none());
    assert!(value["actions"].get("Dump").is_none());
    assert!(body.len() < 8 * 1024);
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/command",
            token,
            Some(serde_json::json!("Abort"))
        )
        .await
        .0,
        StatusCode::OK
    );
    for (method, uri) in [
        ("GET", "/api/recent"),
        ("GET", "/api/action_policy"),
        ("GET", ACTIONS_PATH),
        ("GET", "/api/command"),
    ] {
        assert_eq!(
            call(&app, method, uri, token, None).await.0,
            StatusCode::FORBIDDEN,
            "{method} {uri}"
        );
    }
    // A watch token can never mint or revoke tokens.
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/auth/watch-token",
            token,
            Some(serde_json::json!({"device_id":"x"}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // WebSocket tokens travel in the query string.
    let ws = format!("/ws?token={}", grant.token);
    assert_eq!(
        call(&app, "GET", &ws, None, None).await.0,
        StatusCode::FORBIDDEN
    );
    // Map tiles are read-only and allowed (the compass map background);
    // nothing else under /tiles and no other method.
    for uri in ["/tiles/15/9204/12054.jpg", "/tiles/3/1/2"] {
        assert_eq!(
            call(&app, "GET", uri, token, None).await,
            (StatusCode::OK, "tile".into()),
            "{uri}"
        );
    }
    for (method, uri) in [
        ("GET", "/tiles/15/9204/12054/extra"),
        ("GET", "/tiles/15/x/12054.jpg"),
        ("POST", "/tiles/15/9204/12054.jpg"),
        ("GET", "/tiles/15/9204/12054.jpg/../../api/recent"),
    ] {
        assert_eq!(
            call(&app, method, uri, token, None).await.0,
            StatusCode::FORBIDDEN,
            "{method} {uri}"
        );
    }
    let tile_ws = format!("/tiles/1/1/1?token={}", grant.token);
    assert_eq!(
        call(&app, "GET", &tile_ws, None, None).await.0,
        StatusCode::FORBIDDEN,
        "query tokens stay refused"
    );
    // A phone session is not affected.
    assert_eq!(
        call(&app, "GET", "/api/recent", Some("operator-phone"), None)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&app, "GET", ACTIONS_PATH, Some("operator-phone"), None)
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn revocation_reissue_and_parent_sign_out() {
    let (_root, state, app) = fixture().await;
    let authorized = |token: String| {
        let state = state.clone();
        async move {
            state
                .auth
                .authorize_token(&state.auth_db, Some(&token), Permission::ViewData)
                .await
                .is_ok()
        }
    };
    // Reissuing for the same device replaces the old token.
    let first = issue(&app, "operator-phone", "phone-1", &["Abort"]).await;
    let second = issue(&app, "operator-phone", "phone-1", &["Abort"]).await;
    assert!(!authorized(first.token.clone()).await);
    assert!(authorized(second.token.clone()).await);
    // Explicit revoke of one device.
    let other = issue(&app, "operator-phone-2", "phone-2", &[]).await;
    let (status, body) = call(
        &app,
        "POST",
        "/api/auth/watch-token/revoke",
        Some("operator-phone"),
        Some(serde_json::json!({"device_id":"phone-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("\"revoked\":1"));
    assert!(!authorized(second.token.clone()).await);
    assert!(authorized(other.token.clone()).await);
    // Signing out the phone session that issued it revokes it.
    let third = issue(&app, "operator-phone", "phone-1", &["Abort"]).await;
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/auth/logout",
            Some("operator-phone"),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert!(!authorized(third.token.clone()).await);
    assert!(authorized(other.token.clone()).await);
    // The watch can sign itself out.
    assert_eq!(
        call(&app, "POST", "/api/auth/logout", Some(&other.token), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert!(!authorized(other.token).await);
    // Disabling the account stops a live token at once.
    let fourth = issue(&app, "operator-phone-2", "phone-2", &["Abort"]).await;
    let mut config = state.auth.load_users_file().unwrap();
    config.users[0].disabled = true;
    std::fs::write(state.auth.path(), serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(!authorized(fourth.token).await);
}

#[tokio::test]
async fn anonymous_and_invalid_requests_cannot_get_tokens() {
    let (_root, _state, app) = fixture().await;
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/auth/watch-token",
            None,
            Some(serde_json::json!({"device_id":"x"}))
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/auth/watch-token",
            Some("operator-phone"),
            Some(serde_json::json!({"device_id":"bad id!"}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &app,
            "GET",
            STATUS_PATH,
            Some("gsw1.not-a-real-token"),
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

/// The real command handler admits a watch press exactly like a phone
/// press: Abort is accepted, a command outside the token is refused
/// before admission.
#[tokio::test]
async fn watch_commands_go_through_the_station_command_admission() {
    let (_root, state, app) = fixture().await;
    let grant = issue(&app, "operator-phone", "phone-1", &["Abort"]).await;
    let real = Router::new()
        .route("/api/command", post(crate::web::send_command_entry))
        .layer(axum::middleware::from_fn(scope_watch_tokens))
        .with_state(state.clone());
    let (status, body) = call(
        &real,
        "POST",
        "/api/command",
        Some(&grant.token),
        Some(serde_json::json!("Abort")),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = call(
        &real,
        "POST",
        "/api/command",
        Some(&grant.token),
        Some(serde_json::json!("Dump")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = call(
        &real,
        "POST",
        "/api/command",
        Some(&grant.token),
        Some(serde_json::json!("Launch")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Field report (test station, admin account): every Sequences button on the
/// watch said "Not permitted for your account". The catalog was built from
/// the umbilical command catalog only, which has no GSE sequence commands
/// (Start fill, Valve self-test, ...), although the served Actions tab lists
/// them and `POST /api/command` accepts them; the phone marks a layout button
/// the station does not list as not permitted. Every mode's admin catalog
/// now lists every watch-eligible Actions-tab button.
#[tokio::test]
async fn an_admin_catalog_lists_every_watch_eligible_actions_tab_button() {
    use crate::station_mode::Mode;
    for mode in [
        Mode::Normal,
        Mode::Testing,
        Mode::TestFire,
        Mode::Hitl,
        Mode::IntegratedGroundTest,
    ] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let (_root, _state, app) = fixture().await;
        let (status, body) = call(&app, "GET", ACTIONS_PATH, Some("admin-phone"), None).await;
        assert_eq!(status, StatusCode::OK, "{mode:?} {body}");
        let catalog: serde_json::Value = serde_json::from_str(&body).unwrap();
        let listed: Vec<&str> = catalog["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["cmd"].as_str().unwrap())
            .collect();
        let layout = crate::layout::load_layout().unwrap();
        let accepted = crate::types::client_command_names(mode);
        let mut checked = 0;
        for action in &layout.actions_tab.actions {
            let cmd = action.cmd.as_str();
            if !command_watch_eligible(cmd) || !accepted.contains(&cmd) {
                continue;
            }
            checked += 1;
            assert!(
                listed.contains(&cmd),
                "{mode:?}: {cmd} missing from {listed:?}"
            );
        }
        assert!(checked > 0, "{mode:?}");
        if mode != Mode::Hitl {
            for cmd in ["StartFill", "ValveSelfTest", "CancelFill"] {
                assert!(listed.contains(&cmd), "{mode:?}: {cmd}");
            }
        }
        // Commands the layout does not list keep their place after it.
        assert!(listed.contains(&"Abort"));
    }
}

#[test]
fn catalog_commands_take_the_actions_tab_then_the_station_catalog() {
    let layout: Vec<LayoutAction> = ["ValveSelfTest", "Dump", "RecoverStation", "Dump"]
        .iter()
        .map(|c| (c.to_string(), String::new(), None))
        .collect();
    assert_eq!(
        catalog_commands(
            &layout,
            &["Abort", "Dump"],
            &["ValveSelfTest", "Dump", "Abort"]
        ),
        vec!["ValveSelfTest", "Dump", "Abort"]
    );
}

/// No fix (0, 0, NaN or infinite) is no target and no GPS altitude; a real
/// fix on the equator or meridian still is one.
#[test]
fn zero_zero_and_non_finite_fixes_are_not_targets() {
    let telemetry = |dt: &str, _: Option<&str>, index: usize| match (dt, index) {
        ("GPS_DATA", 2) => Some((0.0, 99_800)),
        _ => None,
    };
    let fix = |lat: f64, lon: f64| Fix {
        lat,
        lon,
        alt_m: Some(0.0),
        age_ms: 1_000,
        stale: false,
        manual: false,
        source: "Rocket GPS".into(),
    };
    for (lat, lon) in [(0.0, 0.0), (f64::NAN, -78.0), (42.9999829, f64::INFINITY)] {
        let mut input = base_input(&telemetry);
        input.fixes = [
            Some(fix(lat, lon)),
            Some(fix(lat, lon)),
            Some(fix(lat, lon)),
        ];
        let status = build_status(&input);
        assert!(status.targets.is_empty(), "{lat}, {lon}");
        assert_eq!(status.items["rocket_fix_age"].text, "--");
        assert_eq!(status.items["gps_altitude"].text, "No fix");
        assert_eq!(status.items["gps_altitude"].value, None);
    }
    let mut input = base_input(&telemetry);
    input.fixes[0] = Some(fix(42.9999829, -78.7915133));
    let status = build_status(&input);
    assert_eq!(status.targets.len(), 1);
    assert_eq!(status.items["gps_altitude"].text, "0");
}

/// The rocket's arrow follows the FC attitude's heading (also at rest on
/// the pad); the stations and a saved position carry none.
#[test]
fn the_rocket_target_carries_its_heading() {
    let telemetry = |_: &str, _: Option<&str>, _: usize| None;
    let fix = |manual: bool| Fix {
        lat: 32.99,
        lon: -106.97,
        alt_m: None,
        age_ms: 1_000,
        stale: false,
        manual,
        source: String::new(),
    };
    let mut input = base_input(&telemetry);
    input.fixes = [Some(fix(false)), Some(fix(true)), None];
    input.rocket_heading = Some((40.0, "attitude"));
    let value = serde_json::to_value(build_status(&input)).unwrap();
    assert_eq!(value["targets"][0]["heading_deg"], 40.0);
    assert_eq!(value["targets"][0]["heading_source"], "attitude");
    assert!(value["targets"][1].get("heading_deg").is_none());
    // Without a heading the keys are absent (the watch draws a dot).
    input.rocket_heading = None;
    let value = serde_json::to_value(build_status(&input)).unwrap();
    assert!(value["targets"][0].get("heading_deg").is_none());
    assert!(value["targets"][0].get("heading_source").is_none());
    // A saved rocket position has no attitude.
    input.fixes[0] = Some(fix(true));
    input.rocket_heading = Some((40.0, "attitude"));
    let value = serde_json::to_value(build_status(&input)).unwrap();
    assert!(value["targets"][0].get("heading_deg").is_none());
}
