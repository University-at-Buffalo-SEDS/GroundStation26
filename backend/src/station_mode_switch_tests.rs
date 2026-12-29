//! Route and admission tests. Each test fixes the mode on its own thread
//! (`thread_mode`; tokio tests run their spawned tasks on that thread), so an
//! in-process switch never disturbs other tests.
use super::*;
use crate::recording_export::tests::{TestDirectory, export_state};
use crate::runtime_mode::test_support::thread_mode;
use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

fn other_mode() -> Mode {
    if local_mode() == Mode::Hitl {
        Mode::TestFire
    } else {
        Mode::Hitl
    }
}
fn config(root: &Path, rrls: bool, supervised: bool) -> Config {
    Config {
        rrls,
        supervised,
        flight_sim: false,
        dir: root.join("station-mode"),
        simulation: false,
        flight_model: false,
        firmware: false,
        firmware_unavailable: None,
        restart_delay: Duration::ZERO,
        switch_delay: Duration::ZERO,
        station_resets: false,
        stand_in_links: || 0,
        hardware_connected: |_| None,
    }
}
async fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    done()
}
struct Fixture {
    _root: TestDirectory,
    dir: PathBuf,
    state: Arc<AppState>,
    switch: Arc<Switch>,
    signal: Arc<RestartSignal>,
}
async fn fixture_with(rrls: bool, supervised: bool) -> Fixture {
    let root = TestDirectory::new();
    let state = export_state(&root.0, false).await;
    std::fs::write(
        root.0.join("auth.json"),
        json!({"users":[
            {"username":"administrator","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
            {"username":"operator","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true},"command_access":{"allowed_commands":["Abort","StationMode"]}},
            {"username":"commander","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true},"command_access":{"allowed_commands":["Abort"]}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for name in ["administrator", "operator", "commander", "viewer"] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,1,0,9999999999999)")
            .bind(crate::auth::session_row_key(&format!("{name}-token")))
            .bind(name)
            .execute(&state.auth_db)
            .await
            .unwrap();
    }
    let signal = Arc::new(RestartSignal::default());
    let dir = root.0.join("station-mode");
    let switch = Arc::new(Switch::new(
        config(&root.0, rrls, supervised),
        signal.clone(),
    ));
    Fixture {
        _root: root,
        dir,
        state,
        switch,
        signal,
    }
}
async fn fixture() -> Fixture {
    fixture_with(false, true).await
}
impl Fixture {
    async fn call(
        &self,
        method: &str,
        path: &str,
        user: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let app = routes_with(Some(self.switch.clone())).with_state(self.state.clone());
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("Authorization", format!("Bearer {user}-token"));
        if body.is_some() {
            request = request.header("Content-Type", "application/json");
        }
        let request = request
            .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn snapshot(&self, user: &str) -> Value {
        let (status, value) = self.call("GET", "/api/station-modes", user, None).await;
        assert_eq!(status, StatusCode::OK);
        value
    }
    fn binding(snapshot: &Value, target: &str) -> Value {
        json!({
            "backend_instance": snapshot["backend_instance"],
            "principal_context": snapshot["principal_context"],
            "authority_id": snapshot["authority_id"],
            "revision": snapshot["revision"],
            "policy_epoch": snapshot["policy_epoch"],
            "current_id": snapshot["current"]["id"],
            "target_id": target,
        })
    }
    async fn prepare(&self, user: &str, target: &str) -> (StatusCode, Value) {
        let snapshot = self.snapshot(user).await;
        self.call(
            "POST",
            "/api/station-modes/prepare",
            user,
            Some(Self::binding(&snapshot, target)),
        )
        .await
    }
    fn confirmation(challenge: &Value, phrase: &str) -> Value {
        let mut body = challenge.clone();
        let object = body.as_object_mut().unwrap();
        for key in [
            "current",
            "target",
            "summary",
            "required_confirmation",
            "expires_in_ms",
        ] {
            object.remove(key);
        }
        // The current UI types nothing and sends no phrase; older UIs echo one.
        if !phrase.is_empty() {
            object.insert("confirmation".into(), phrase.into());
        }
        body
    }
    fn selection(&self) -> Option<Selection> {
        read_selection(&self.dir)
    }
}

#[tokio::test]
async fn snapshot_follows_the_ui_v2_contract_with_server_fenced_transitions() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    let s = f.snapshot("administrator").await;
    assert_eq!(s["version"], 2);
    for key in ["current", "transition", "policy_epoch", "reason"] {
        assert!(s.as_object().unwrap().contains_key(key), "{key}");
    }
    assert_eq!(
        s["epoch_fencing_supported"], false,
        "the server fences every switch"
    );
    assert_eq!(
        s["admissions_open"], true,
        "never closes ordinary command admission"
    );
    assert_eq!(s["current"]["mode_id"], mode_id(local_mode()));
    assert_eq!(s["change_supported"], true);
    assert_eq!(s["permissions"]["can_change"], true);
    assert_eq!(s["principal_context"], "user:administrator");
    let ids: Vec<_> = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ids,
        [
            "normal",
            "hitl",
            "test_fire",
            "testing",
            "testing-simulation",
            "integrated_ground_test",
            "normal-firmware-sim",
            "hitl-firmware-sim",
            "test_fire-firmware-sim",
            "testing-firmware-sim",
            "integrated_ground_test-firmware-sim"
        ]
    );
    for option in s["options"].as_array().unwrap() {
        assert_eq!(option["transition_kind"], "restart");
        assert_eq!(option["available"], true);
        // Only a Simulation or firmware simulation change restarts the backend.
        assert_eq!(
            option["in_process"],
            option["simulation"] == false && option["firmware_sim"] == false,
            "{option}"
        );
        assert!(
            s["modes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == option["mode_id"])
        );
    }
    assert_eq!(s["modes"].as_array().unwrap().len(), 5);
    let igt = s["modes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "integrated_ground_test")
        .unwrap();
    assert_eq!(igt["label"], "Integrated ground test");
    assert!(
        s["policy_epoch"]
            .as_str()
            .unwrap()
            .ends_with(&format!(":epoch-{}", crate::runtime_mode::epoch()))
    );
    // Same installation across restarts; a new epoch per process.
    let again = Switch::new(f.switch.config.clone(), Arc::new(RestartSignal::default()));
    assert_eq!(again.backend_instance(), f.switch.backend_instance());
    assert_ne!(again.epoch, f.switch.epoch);
}

#[tokio::test]
async fn unsupervised_backends_switch_in_process_but_cannot_change_simulation() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture_with(false, false).await;
    let s = f.snapshot("administrator").await;
    assert_eq!(s["change_supported"], true);
    let sim = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "testing-simulation")
        .unwrap();
    assert_eq!(sim["available"], false);
    assert!(
        sim["reason"].as_str().unwrap().contains("supervisor"),
        "{sim}"
    );
    let (status, body) = f.prepare("administrator", "testing-simulation").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"].as_str().unwrap().contains("supervisor"),
        "{body}"
    );
    let (status, body) = f.prepare("administrator", "hitl").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["target"]["in_process"], true);

    // An isolated FlightSim session changes nothing.
    let root = TestDirectory::new();
    let mut isolated = config(&root.0, false, true);
    isolated.flight_sim = true;
    let switch = Switch::new(isolated, Arc::new(RestartSignal::default()));
    assert!(
        switch
            .config
            .change_supported()
            .unwrap_err()
            .contains("FlightSim")
    );

    // A process running testing mode's flight model restarts to leave testing.
    let mut model = config(&root.0, true, true);
    model.flight_model = true;
    let switch = Switch::new(model, Arc::new(RestartSignal::default()));
    assert!(!switch.config.in_process(Target {
        mode: Mode::TestFire,
        simulation: false,
        firmware: false
    }));
    assert!(switch.config.in_process(Target {
        mode: Mode::Testing,
        simulation: false,
        firmware: false
    }));
}

#[tokio::test]
async fn permission_requires_admin_or_operator_allowed_station_mode() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    for (user, allowed) in [
        ("administrator", true),
        ("operator", true),
        ("commander", false),
        ("viewer", false),
    ] {
        let s = f.snapshot(user).await;
        assert_eq!(s["permissions"]["can_change"], allowed, "{user}");
        let (status, body) = f.prepare(user, mode_id(other_mode())).await;
        if allowed {
            assert_eq!(status, StatusCode::OK, "{user} {body}");
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{user}");
            assert!(body["error"].as_str().unwrap().contains("StationMode"));
        }
    }
    let app = routes_with(Some(f.switch.clone())).with_state(f.state.clone());
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/station-modes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
}

#[tokio::test]
async fn confirmed_simulation_change_saves_the_selection_then_requests_a_clean_restart() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    let target = "testing-simulation";
    let (status, challenge) = f.prepare("operator", target).await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    assert_eq!(challenge["target"]["id"], target);
    assert_eq!(challenge["expires_in_ms"], 15_000);
    // The UI decodes the binding flattened into the challenge, version included;
    // without it every review failed as "Unsupported mode challenge".
    assert_eq!(challenge["version"], 2);
    for key in [
        "backend_instance",
        "principal_context",
        "authority_id",
        "revision",
        "policy_epoch",
        "current_id",
        "target_id",
        "ticket",
        "transition_id",
        "current",
        "summary",
    ] {
        assert!(
            challenge.get(key).is_some(),
            "challenge missing {key}: {challenge}"
        );
    }
    // Nothing to type: Confirm on the review is the confirmation.
    assert!(challenge["required_confirmation"].is_null(), "{challenge}");
    let phrase = String::new();
    // Another session naming the ticket consumes it and changes nothing.
    let (status, body) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, "")),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "operator",
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "single-use ticket");
    assert!(f.selection().is_none());
    assert!(!f.signal.requested());
    // Another user cannot use this operator's review.
    let (_, challenge) = f.prepare("operator", target).await;
    let (status, _) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, challenge) = f.prepare("operator", target).await;
    // A request naming some other ticket cannot retire the pending review.
    let mut forged = Fixture::confirmation(&challenge, &phrase);
    forged["ticket"] = "0".repeat(32).into();
    let (status, _) = f
        .call("POST", "/api/station-modes/confirm", "viewer", Some(forged))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // An older UI still echoing the old phrase is accepted the same way.
    let (status, receipt) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "operator",
            Some(Fixture::confirmation(
                &challenge,
                "RESTART TESTING-SIMULATION",
            )),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["accepted"], true);
    assert_eq!(receipt["transition"]["state"], "pending");
    assert_eq!(receipt["transition"]["id"], challenge["transition_id"]);
    let selection = f.selection().unwrap();
    assert_eq!(selection.mode, "testing");
    assert!(selection.simulation);
    assert_eq!(selection.role, "primary");
    assert_eq!(selection.requested_by, "user:operator");
    for _ in 0..100 {
        if f.signal.requested() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(f.signal.requested(), "clean shutdown requested");
    assert_eq!(
        crate::runtime_mode::current(),
        Mode::Normal,
        "a restart never switches in process"
    );
    // Further reviews are refused while the restart runs.
    let (status, body) = f.prepare("operator", target).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("in progress"));
    assert_eq!(
        f.snapshot("operator").await["transition"]["state"],
        "pending"
    );
}

#[tokio::test]
async fn busy_station_refuses_with_the_server_reason() {
    use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
    use crate::types::FlightState;
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    let target = mode_id(other_mode());
    *f.state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TMinus,
        anchor_timestamp_ms: Some(1),
        duration_ms: Some(10_000),
    };
    let s = f.snapshot("administrator").await;
    assert_eq!(s["options"][0]["available"], false);
    assert!(
        s["options"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("countdown")
    );
    assert!(s["reason"].as_str().unwrap().contains("countdown"));
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"].as_str().unwrap().contains("countdown"),
        "{body}"
    );
    *f.state.launch_clock.lock().unwrap() = LaunchClockMsg::idle();

    // After T-0 the launch is past: the switch reopens.
    *f.state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(1),
        duration_ms: None,
    };
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    *f.state.launch_clock.lock().unwrap() = LaunchClockMsg::idle();

    // Flight state alone never holds a mode change.
    *f.state.state.lock().unwrap() = FlightState::Armed;
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    *f.state.state.lock().unwrap() = FlightState::Idle;

    f.state
        .launch_sequence_command_pending
        .store(true, Ordering::SeqCst);
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("Launch"), "{body}");
    f.state
        .launch_sequence_command_pending
        .store(false, Ordering::SeqCst);

    // Idle again: admitted. Activity between review and confirm is refused
    // at confirm and nothing is saved.
    let (status, challenge) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK);
    *f.state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TMinus,
        anchor_timestamp_ms: Some(1),
        duration_ms: Some(10_000),
    };
    let phrase = String::new();
    let (status, body) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"].as_str().unwrap().contains("countdown"),
        "{body}"
    );
    assert!(f.selection().is_none());
    assert!(!f.signal.requested());
    assert_eq!(crate::runtime_mode::current(), Mode::Normal);
}

#[tokio::test]
async fn only_a_launch_countdown_or_moving_outputs_hold_the_station_mode() {
    use crate::types::FlightState;
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    let target = mode_id(other_mode());
    // The bench case: a board went offline, Normal auto-aborted at Idle and
    // the abort stayed latched with the sequence engine claimed but idle.
    *f.state.state.lock().unwrap() = FlightState::Aborted;
    f.state.gse.lock().unwrap().engine.claimed = true;
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The manual-control latch outlives the valve command that set it: a
    // latched flag with nothing moving never holds the switch.
    f.state.gse.lock().unwrap().manual_control = true;
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.state.gse.lock().unwrap().manual_control = false;

    // Board and flight state never hold it.
    *f.state.state.lock().unwrap() = FlightState::NitrousFill;
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A sequence in progress holds it, and finishing releases it at once.
    f.state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"].as_str().unwrap().contains("sequence"),
        "{body}"
    );
    f.state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Passed;
    let (status, body) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn activity_just_before_restart_cancels_it_and_restores_the_selection() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    let previous = Selection {
        version: 1,
        role: "primary".into(),
        mode: mode_id(local_mode()).into(),
        simulation: false,
        firmware_sim: false,
        target_id: mode_id(local_mode()).into(),
        transition_id: "older".into(),
        requested_by: "user:administrator".into(),
        requested_at_ms: 1,
    };
    write_durable(
        &f.dir.join(SELECTION_FILE),
        &serde_json::to_vec(&previous).unwrap(),
    )
    .unwrap();
    let mut slow = f.switch.config.clone();
    slow.restart_delay = Duration::from_millis(300);
    let switch = Arc::new(Switch::new(slow, f.signal.clone()));
    let f = Fixture { switch, ..f };
    let target = "testing-simulation";
    let (_, challenge) = f.prepare("administrator", target).await;
    let phrase = String::new();
    let (status, _) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(f.selection().unwrap().target_id, target);
    f.state
        .launch_sequence_command_pending
        .store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        !f.signal.requested(),
        "an active station is never restarted"
    );
    assert_eq!(
        f.selection().unwrap(),
        previous,
        "previous selection restored"
    );
    let s = f.snapshot("administrator").await;
    assert_eq!(s["transition"]["state"], "failed");
    assert!(
        s["transition"]["error"]
            .as_str()
            .unwrap()
            .contains("Launch")
    );
    f.state
        .launch_sequence_command_pending
        .store(false, Ordering::SeqCst);
    let (status, _) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK, "a cancelled restart can be retried");
}

/// Holds the GSE runtime lock on another thread for `hold`, as a GSE pass does.
fn hold_gse_lock(state: &Arc<AppState>, hold: Duration) -> std::thread::JoinHandle<()> {
    let (held, ready) = std::sync::mpsc::channel();
    let state = state.clone();
    let holder = std::thread::spawn(move || {
        let _gse = state.gse.lock().unwrap();
        held.send(()).unwrap();
        std::thread::sleep(hold);
    });
    ready.recv().unwrap();
    holder
}

#[tokio::test]
async fn a_merely_busy_gse_lock_is_never_reported_as_turbocharge() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    assert_eq!(station_busy(&f.state, false), None);
    // Held for a moment, as during a GSE pass: the check waits it out.
    let holder = hold_gse_lock(&f.state, Duration::from_millis(40));
    assert_eq!(station_busy(&f.state, false), None);
    holder.join().unwrap();
    // Held past the retry window: the reason says so, not "turbocharge".
    let holder = hold_gse_lock(&f.state, crate::core_busy::CORE_BUSY_RETRY_WINDOW * 2);
    let reason = station_busy(&f.state, false).expect("still busy after the retry window");
    assert!(!reason.contains("supercharge"), "{reason}");
    assert!(reason.contains("busy"), "{reason}");
    holder.join().unwrap();
    // Turbocharge itself is still named.
    f.state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Turbocharge;
    assert!(
        station_busy(&f.state, false)
            .unwrap()
            .contains("supercharge")
    );
}

#[tokio::test]
async fn launch_admission_and_a_committed_mode_change_exclude_each_other() {
    use crate::launch_mode_gate::MODE_CHANGE_IN_PROGRESS;
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    let mut slow = f.switch.config.clone();
    slow.switch_delay = Duration::from_millis(300);
    let switch = Arc::new(Switch::new(slow, f.signal.clone()));
    let f = Fixture { switch, ..f };
    let target = mode_id(other_mode());

    // A Launch admitted between review and confirmation refuses the switch,
    // and nothing is saved.
    let (status, challenge) = f.prepare("administrator", target).await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    let launch = f.state.launch_mode_gate.admit().unwrap();
    let phrase = String::new();
    let (status, body) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("Launch"), "{body}");
    assert!(f.selection().is_none());
    drop(launch);

    // A committed switch refuses every Launch press until it is done.
    let (_, challenge) = f.prepare("administrator", target).await;
    let phrase = String::new();
    let (status, body) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        f.state.launch_mode_gate.admit().unwrap_err(),
        MODE_CHANGE_IN_PROGRESS
    );
    assert!(wait_for(|| !f.state.launch_mode_gate.mode_change_committed()).await);
    assert_eq!(
        f.snapshot("administrator").await["transition"]["state"],
        "applied"
    );
    assert!(
        f.state.launch_mode_gate.admit().is_ok(),
        "Launch is admitted again after the switch"
    );
}

#[tokio::test]
async fn restarted_process_reports_the_saved_transition_as_applied_or_failed() {
    let _mode = thread_mode(Mode::Normal);
    let root = TestDirectory::new();
    let cfg = config(&root.0, false, true);
    let mut selection = Selection {
        version: 1,
        role: "primary".into(),
        mode: mode_id(local_mode()).into(),
        simulation: false,
        firmware_sim: false,
        target_id: mode_id(local_mode()).into(),
        transition_id: "switch-abc".into(),
        requested_by: "user:operator".into(),
        requested_at_ms: 1,
    };
    write_durable(
        &cfg.dir.join(SELECTION_FILE),
        &serde_json::to_vec(&selection).unwrap(),
    )
    .unwrap();
    let switch = Switch::new(cfg.clone(), Arc::new(RestartSignal::default()));
    let transition = switch.runtime.lock().unwrap().transition.clone().unwrap();
    assert_eq!(
        (transition.id.as_str(), transition.state),
        ("switch-abc", "applied")
    );
    selection.target_id = format!("{}-simulation", mode_id(other_mode()));
    write_durable(
        &cfg.dir.join(SELECTION_FILE),
        &serde_json::to_vec(&selection).unwrap(),
    )
    .unwrap();
    let switch = Switch::new(cfg.clone(), Arc::new(RestartSignal::default()));
    let transition = switch.runtime.lock().unwrap().transition.clone().unwrap();
    assert_eq!(transition.state, "failed");
    assert!(transition.error.unwrap().contains("supervisor"));
    // An RRLS selection never describes the primary.
    selection.role = "rrls".into();
    write_durable(
        &cfg.dir.join(SELECTION_FILE),
        &serde_json::to_vec(&selection).unwrap(),
    )
    .unwrap();
    assert!(
        Switch::new(cfg, Arc::new(RestartSignal::default()))
            .runtime
            .lock()
            .unwrap()
            .transition
            .is_none()
    );
}

#[tokio::test]
async fn rrls_offers_a_simulated_primary_for_every_mode_and_switches_only_itself() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture_with(true, true).await;
    let s = f.snapshot("administrator").await;
    let ids: Vec<_> = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_owned())
        .collect();
    for mode in ["normal", "hitl", "test_fire", "testing"] {
        assert!(ids.contains(&mode.to_owned()));
        assert!(ids.contains(&format!("{mode}-simulation")));
    }
    assert!(s["reason"].as_str().unwrap().contains("never changed"));
    let sim = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["simulation"] == true)
        .unwrap();
    assert!(sim["label"].as_str().unwrap().contains("SIMULATED"));
    assert!(
        sim["output_domain"]
            .as_str()
            .unwrap()
            .contains("no radio output")
    );
    let target = format!("{}-simulation", mode_id(local_mode()));
    let (status, challenge) = f.prepare("administrator", &target).await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    assert!(
        challenge["summary"]
            .as_str()
            .unwrap()
            .contains("only this RRLS")
    );
    assert!(
        challenge["summary"].as_str().unwrap().contains("restarts"),
        "a Simulation change restarts"
    );
    let phrase = String::new();
    let (status, _) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let selection = f.selection().unwrap();
    assert_eq!(
        (selection.role.as_str(), selection.simulation),
        ("rrls", true)
    );
}

#[test]
fn target_ids_roundtrip_and_simulation_is_mode_specific_on_the_primary() {
    for mode in ALL_MODES {
        for simulation in [false, true] {
            let target = Target {
                mode,
                simulation,
                firmware: false,
            };
            assert_eq!(Target::parse(&target.id()), Some(target));
        }
        assert_eq!(simulation_supported(mode, false), mode == Mode::Testing);
        assert!(simulation_supported(mode, true));
    }
    assert_eq!(Target::parse("flight"), None);
}

/// Confirms `target` and waits until the switch finished.
async fn switch_in_process(f: &Fixture, user: &str, target: &str) -> (Value, Value) {
    let before = f.snapshot(user).await;
    let (status, challenge) = f.prepare(user, target).await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    assert!(challenge["required_confirmation"].is_null(), "{challenge}");
    let phrase = String::new();
    let (status, receipt) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            user,
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["transition"]["state"], "pending");
    assert!(
        wait_for(|| f
            .switch
            .runtime
            .lock()
            .unwrap()
            .transition
            .as_ref()
            .is_some_and(|t| t.state != "pending"))
        .await
    );
    (before, challenge)
}

#[tokio::test]
async fn confirmed_switch_changes_mode_in_process_and_resets_mode_state() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    let layout_before = layout_revision();
    let epoch_before = crate::runtime_mode::epoch();
    f.state
        .hitl_launch_interlock_enabled
        .store(true, Ordering::SeqCst);
    f.state.hitl_safety_interlocks[0].store(true, Ordering::SeqCst);
    f.state
        .phase_control_selected
        .store(false, Ordering::SeqCst);
    let phase_revision = f.state.phase_control_revision.load(Ordering::SeqCst);

    let (before, challenge) = switch_in_process(&f, "operator", "hitl").await;
    assert_eq!(crate::runtime_mode::current(), Mode::Hitl);
    assert_eq!(crate::runtime_mode::epoch(), epoch_before + 1);
    assert!(!f.signal.requested(), "no restart");
    let s = f.snapshot("operator").await;
    assert_eq!(s["transition"]["state"], "applied", "{s}");
    assert_eq!(s["transition"]["id"], challenge["transition_id"]);
    assert_eq!(s["current"]["mode_id"], "hitl");
    assert_ne!(s["policy_epoch"], before["policy_epoch"]);
    assert!(layout_revision() > layout_before);
    assert_eq!(f.selection().unwrap().mode, "hitl");
    // Mode-dependent state starts over as after a fresh start.
    assert!(!f.state.hitl_launch_interlock_enabled.load(Ordering::SeqCst));
    assert!(!f.state.hitl_safety_interlocks[0].load(Ordering::SeqCst));
    assert!(f.state.phase_control_selected.load(Ordering::SeqCst));
    assert!(f.state.phase_control_revision.load(Ordering::SeqCst) > phase_revision);
    let change = last_change().unwrap();
    assert_eq!(change["mode"], "hitl");
    assert_eq!(change["policy_epoch"], s["policy_epoch"]);
    assert!(change["layout_revision"].as_u64().unwrap() > layout_before);

    // A review or confirmation taken under the old mode epoch is refused.
    let (status, body) = f
        .call(
            "POST",
            "/api/station-modes/prepare",
            "operator",
            Some(Fixture::binding(&before, "test_fire")),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"].as_str().unwrap().contains("changed since"),
        "{body}"
    );
    let (status, _) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "operator",
            Some(Fixture::confirmation(&challenge, "SWITCH TO HITL")),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(crate::runtime_mode::current(), Mode::Hitl);

    // And back again.
    switch_in_process(&f, "operator", "normal").await;
    assert_eq!(crate::runtime_mode::current(), Mode::Normal);
}

#[tokio::test]
async fn switch_is_refused_when_the_station_is_not_idle_at_the_moment_of_the_switch() {
    let _mode = thread_mode(Mode::TestFire);
    let f = fixture().await;
    let previous = Selection {
        version: 1,
        role: "primary".into(),
        mode: "test_fire".into(),
        simulation: false,
        firmware_sim: false,
        target_id: "test_fire".into(),
        transition_id: "older".into(),
        requested_by: "user:administrator".into(),
        requested_at_ms: 1,
    };
    write_durable(
        &f.dir.join(SELECTION_FILE),
        &serde_json::to_vec(&previous).unwrap(),
    )
    .unwrap();
    let mut slow = f.switch.config.clone();
    slow.switch_delay = Duration::from_millis(300);
    let switch = Arc::new(Switch::new(slow, f.signal.clone()));
    let f = Fixture { switch, ..f };
    let epoch = crate::runtime_mode::epoch();
    let (_, challenge) = f.prepare("administrator", "normal").await;
    let phrase = String::new();
    let (status, _) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, &phrase)),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(f.selection().unwrap().mode, "normal");
    // Further reviews wait for the pending switch.
    let (status, body) = f.prepare("administrator", "hitl").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"].as_str().unwrap().contains("in progress"),
        "{body}"
    );
    f.state
        .launch_sequence_command_pending
        .store(true, Ordering::SeqCst);
    assert!(
        wait_for(|| f
            .switch
            .runtime
            .lock()
            .unwrap()
            .transition
            .as_ref()
            .is_some_and(|t| t.state != "pending"))
        .await
    );
    assert_eq!(
        crate::runtime_mode::current(),
        Mode::TestFire,
        "an active station never switches"
    );
    assert_eq!(crate::runtime_mode::epoch(), epoch);
    assert_eq!(
        f.selection().unwrap(),
        previous,
        "previous selection restored"
    );
    let s = f.snapshot("administrator").await;
    assert_eq!(s["transition"]["state"], "failed");
    assert!(
        s["transition"]["error"]
            .as_str()
            .unwrap()
            .contains("Launch"),
        "{s}"
    );
    f.state
        .launch_sequence_command_pending
        .store(false, Ordering::SeqCst);
    switch_in_process(&f, "administrator", "normal").await;
    assert_eq!(
        crate::runtime_mode::current(),
        Mode::Normal,
        "a refused switch can be retried"
    );
}

#[tokio::test]
async fn normal_is_never_entered_while_a_link_is_a_stand_in() {
    let _mode = thread_mode(Mode::Hitl);
    let root = TestDirectory::new();
    let f = fixture().await;
    let mut cfg = config(&root.0, false, true);
    cfg.stand_in_links = || 1;
    let f = Fixture {
        switch: Arc::new(Switch::new(cfg, f.signal.clone())),
        ..f
    };
    let s = f.snapshot("administrator").await;
    let normal = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "normal")
        .unwrap();
    assert_eq!(normal["available"], false);
    assert!(
        normal["reason"].as_str().unwrap().contains("stand-in"),
        "{normal}"
    );
    let (status, body) = f.prepare("administrator", "normal").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"].as_str().unwrap().contains("stand-in"),
        "{body}"
    );
    // The integrated ground test drives the real AV bay and fill box too.
    let igt = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "integrated_ground_test")
        .unwrap();
    assert_eq!(igt["available"], false);
    assert!(
        igt["reason"]
            .as_str()
            .unwrap()
            .contains("Integrated ground test mode needs every configured link"),
        "{igt}"
    );
    // Other modes used stand-ins before too.
    switch_in_process(&f, "administrator", "test_fire").await;
    assert_eq!(crate::runtime_mode::current(), Mode::TestFire);
}

#[tokio::test]
async fn integrated_ground_test_is_an_in_process_switch_with_its_own_layout() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    switch_in_process(&f, "administrator", "integrated_ground_test").await;
    assert_eq!(crate::runtime_mode::current(), Mode::IntegratedGroundTest);
    let layout = crate::layout::load_layout().unwrap();
    assert!(layout.igt_mode && !layout.test_fire_mode);
    assert_eq!(layout.actions_tab.actions[0].cmd, "IgtEnter");
    assert_eq!(f.selection().unwrap().mode, "integrated_ground_test");
    switch_in_process(&f, "administrator", "test_fire").await;
    assert!(
        crate::layout::load_layout()
            .unwrap()
            .actions_tab
            .actions
            .iter()
            .all(|a| !a.cmd.starts_with("Igt"))
    );
}

#[tokio::test]
async fn layout_follows_the_mode_after_an_in_process_switch() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    let window = || {
        crate::layout::load_layout()
            .unwrap()
            .launch_capture_window_ms
    };
    assert!(!crate::layout::load_layout().unwrap().test_fire_mode);
    assert_eq!(window(), Some(600_000));
    switch_in_process(&f, "administrator", "test_fire").await;
    assert!(crate::layout::load_layout().unwrap().test_fire_mode);
    assert_eq!(window(), Some(30_000));
    switch_in_process(&f, "administrator", "hitl").await;
    assert!(!crate::layout::load_layout().unwrap().test_fire_mode);
    assert_eq!(window(), Some(600_000));
}

/// The switch notes the new layout for a seeded FC hold at once (a layout
/// without the FC stops it counting), not at the next carry tick.
#[tokio::test]
async fn a_switch_notes_the_new_layout_for_a_seeded_fc_hold_at_once() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture().await;
    f.state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&f.state));
    assert!(!f.state.fc_phase.layout_lacks_fc_for_test());
    switch_in_process(&f, "administrator", "test_fire").await;
    assert!(f.state.fc_phase.layout_lacks_fc_for_test());
    switch_in_process(&f, "administrator", "normal").await;
    assert!(!f.state.fc_phase.layout_lacks_fc_for_test());
}

/// A kept FC hold that counts again after a switch (test fire to normal)
/// raises the persistent seeded-hold notice; a switch between modes in which
/// it counts raises none.
#[tokio::test]
async fn a_switch_that_makes_a_kept_fc_hold_count_raises_its_notice() {
    let _mode = thread_mode(Mode::TestFire);
    let f = fixture().await;
    f.state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&f.state));
    let notices = |f: &Fixture| {
        f.state
            .notifications_snapshot()
            .iter()
            .filter(|n| n.persistent && n.message.contains("hold from the recording was kept"))
            .count()
    };
    assert_eq!(notices(&f), 0);
    switch_in_process(&f, "administrator", "normal").await;
    assert!(
        f.state
            .fc_phase
            .seeded_hold(crate::gse::automatic_generation(&f.state))
    );
    assert_eq!(notices(&f), 1, "counts again: the notice");
    switch_in_process(&f, "administrator", "hitl").await;
    assert_eq!(notices(&f), 1, "it counted already: none again");
}

async fn firmware_fixture(
    hardware: fn(&AppState) -> Option<String>,
    unavailable: Option<&str>,
) -> Fixture {
    let mut f = fixture_with(false, true).await;
    let mut cfg = config(&f._root.0, false, true);
    cfg.hardware_connected = hardware;
    cfg.firmware_unavailable = unavailable.map(str::to_owned);
    f.switch = Arc::new(Switch::new(cfg, f.signal.clone()));
    f
}

#[tokio::test]
async fn firmware_sim_is_refused_while_real_hardware_is_connected() {
    let _mode = thread_mode(Mode::Hitl);
    let f = firmware_fixture(|_| Some("Real hardware is connected: a board was heard on this station's links (Flight Computer 2 s ago).".into()), None).await;
    let (status, refusal) = f.prepare("administrator", "hitl-firmware-sim").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert!(
        refusal.to_string().contains("Real hardware is connected"),
        "{refusal}"
    );
    assert!(f.selection().is_none(), "nothing saved");
    assert!(!f.signal.requested(), "no restart");
    // the hardware check never blocks ordinary modes
    let (status, challenge) = f.prepare("administrator", "test_fire").await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
}

#[tokio::test]
async fn firmware_sim_without_a_build_is_listed_but_unavailable() {
    let _mode = thread_mode(Mode::Hitl);
    let f = firmware_fixture(
        |_| None,
        Some("No firmware simulation build on this machine."),
    )
    .await;
    let s = f.snapshot("administrator").await;
    let option = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "hitl-firmware-sim")
        .unwrap()
        .clone();
    assert_eq!(option["available"], false);
    assert!(
        option["reason"]
            .as_str()
            .unwrap()
            .contains("No firmware simulation build")
    );
    let (status, _) = f.prepare("administrator", "hitl-firmware-sim").await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn firmware_sim_switch_restarts_into_a_saved_firmware_selection() {
    let _mode = thread_mode(Mode::Hitl);
    let f = firmware_fixture(|_| None, None).await;
    let s = f.snapshot("administrator").await;
    let option = s["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "hitl-firmware-sim")
        .unwrap()
        .clone();
    assert_eq!(option["available"], true, "{option}");
    assert_eq!(option["in_process"], false);
    assert!(
        option["label"]
            .as_str()
            .unwrap()
            .contains("SIMULATED FIRMWARE")
    );
    assert!(
        option["output_domain"]
            .as_str()
            .unwrap()
            .contains("no physical links")
    );
    let (status, challenge) = f.prepare("administrator", "hitl-firmware-sim").await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    assert!(
        challenge["summary"]
            .as_str()
            .unwrap()
            .contains("SIMULATED FIRMWARE")
    );
    // operators without the StationMode command and viewers cannot enter it
    for user in ["commander", "viewer"] {
        let (status, _) = f.prepare(user, "hitl-firmware-sim").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{user}");
    }
    let (status, receipt) = f
        .call(
            "POST",
            "/api/station-modes/confirm",
            "administrator",
            Some(Fixture::confirmation(&challenge, "")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert!(
        wait_for(|| f.signal.requested()).await,
        "a restart, not an in-process switch"
    );
    let selection = f.selection().unwrap();
    assert_eq!(
        (
            selection.mode.as_str(),
            selection.simulation,
            selection.firmware_sim
        ),
        ("hitl", false, true)
    );
    assert_eq!(selection.target_id, "hitl-firmware-sim");
}

#[tokio::test]
async fn a_firmware_sim_station_switches_modes_in_process_and_leaves_by_restart() {
    let _mode = thread_mode(Mode::Hitl);
    let mut f = fixture_with(false, true).await;
    let mut cfg = config(&f._root.0, false, true);
    cfg.firmware = true;
    // the hardware check is not consulted inside the simulation
    cfg.hardware_connected = |_| Some("hardware".into());
    f.switch = Arc::new(Switch::new(cfg, f.signal.clone()));
    let s = f.snapshot("administrator").await;
    assert_eq!(s["current"]["id"], "hitl-firmware-sim");
    assert_eq!(s["current"]["banner"], "SIMULATED FIRMWARE");
    let in_process = |id: &str| {
        s["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == id)
            .unwrap()["in_process"]
            .clone()
    };
    assert_eq!(in_process("normal-firmware-sim"), true);
    assert_eq!(
        in_process("hitl"),
        false,
        "back to hardware restarts and stops the bay"
    );
    let (status, challenge) = f.prepare("administrator", "hitl").await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    assert!(
        challenge["summary"]
            .as_str()
            .unwrap()
            .contains("physical links")
    );
}

#[tokio::test]
async fn rrls_never_offers_firmware_sim() {
    let _mode = thread_mode(Mode::Normal);
    let f = fixture_with(true, true).await;
    let s = f.snapshot("administrator").await;
    assert!(
        s["options"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["firmware_sim"] == false)
    );
}

#[test]
fn firmware_target_ids_roundtrip() {
    for mode in FIRMWARE_SIM_MODES {
        let target = Target {
            mode,
            simulation: false,
            firmware: true,
        };
        assert_eq!(target.id(), format!("{}-firmware-sim", mode_id(mode)));
        assert_eq!(Target::parse(&target.id()), Some(target));
    }
}

/// The recording keeps running across an in-process switch; the new mode is
/// written into it (with its provenance) so a replay of that segment shows
/// each part in the mode it was recorded in.
#[tokio::test]
async fn in_process_switch_marks_the_new_mode_in_the_recording() {
    let _mode = thread_mode(Mode::Normal);
    let mut f = fixture().await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    Arc::get_mut(&mut f.state).unwrap().db_queue_tx = tx;
    switch_in_process(&f, "operator", "test_fire").await;
    assert_eq!(crate::runtime_mode::current(), Mode::TestFire);
    let mut marked = None;
    while let Ok(item) = rx.try_recv() {
        if let crate::telemetry_db::DbQueueItem::Write(crate::telemetry_db::DbWrite::Telemetry {
            data_type,
            payload_json,
            ..
        }) = item
            && data_type == "GS_STATION_MODE"
        {
            marked = Some(serde_json::from_str::<Value>(&payload_json).unwrap());
        }
    }
    let marked = marked.expect("GS_STATION_MODE row written at the switch");
    assert_eq!(marked["mode"], "test_fire");
    assert_eq!(marked["provenance"], "hardware");
    assert_eq!(marked["firmware_sim"], false);
}
