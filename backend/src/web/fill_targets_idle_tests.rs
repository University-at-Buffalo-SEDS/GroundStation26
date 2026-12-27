//! Saving fill targets while no sequence runs: the account's command
//! permission is enough (no Actions unlock), and a save sends nothing to a
//! board. Synthetic targets only.
use super::*;
use axum::http::Request;
use tower::ServiceExt;

async fn post(
    app: &axum::Router,
    headers: &HeaderMap,
    body: serde_json::Value,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/fill_targets")
        .body(Body::from(body.to_string()))
        .unwrap();
    *req.headers_mut() = headers.clone();
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn idle_targets_save_with_software_buttons_off_and_send_no_command() {
    let (dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let path = dir.0.join("fill_targets.json");
    crate::fill_targets::TEST_CONFIG_PATH.with(|p| *p.borrow_mut() = Some(path.clone()));
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    let mut policy = state.action_policy_snapshot();
    policy.software_buttons_enabled = false;
    state.set_action_policy(policy);
    assert!(
        !state.gse.lock().unwrap().engine.active(),
        "no sequence runs"
    );
    let app = super::router(state.clone(), String::new());
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();
    targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.5);

    // A viewer without the Actions permission is refused.
    let auth = dir.0.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&auth).unwrap()).unwrap();
    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":false});
    std::fs::write(&auth, serde_json::to_vec(&config).unwrap()).unwrap();
    let (status, _) = post(&app, &headers, targets.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_ne!(state.fill_targets_snapshot().nitrous.target_mass_kg, 6.5);

    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":true});
    std::fs::write(&auth, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut updates = state.fill_targets_tx.subscribe();
    let (status, body) = post(&app, &headers, targets).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(state.fill_targets_snapshot().nitrous.target_mass_kg, 6.5);
    assert!(updates.try_recv().is_ok(), "every viewer is told");
    assert!(path.exists(), "saved to the test file only");
    assert!(
        !state.gse.lock().unwrap().engine.active(),
        "a save starts nothing"
    );
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

async fn post_to(
    app: &axum::Router,
    headers: &HeaderMap,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method("POST")
        .uri(uri)
        .body(Body::from(body.to_string()))
        .unwrap();
    *req.headers_mut() = headers.clone();
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn with_unlock(mut body: serde_json::Value) -> serde_json::Value {
    body["actions_unlocked"] = serde_json::json!(true);
    body
}

#[tokio::test]
async fn a_target_change_during_fill_needs_the_actions_unlock() {
    let (dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let path = dir.0.join("fill_targets.json");
    crate::fill_targets::TEST_CONFIG_PATH.with(|p| *p.borrow_mut() = Some(path.clone()));
    let app = super::router(state.clone(), String::new());
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();

    for (flight, reason) in [
        (
            crate::types::FlightState::NitrousFill,
            crate::gse::SEQUENCE_RUNNING_REFUSAL,
        ),
        (
            crate::types::FlightState::Armed,
            crate::gse::SEQUENCE_RUNNING_REFUSAL,
        ),
        (
            crate::types::FlightState::Aborted,
            crate::gse::ABORTED_REFUSAL,
        ),
        (
            crate::types::FlightState::Launch,
            crate::gse::FLIGHT_REFUSAL,
        ),
    ] {
        *state.state.lock().unwrap() = flight;
        targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.25);
        let (status, body) = post(&app, &headers, targets.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{flight:?}: {body}");
        assert_eq!(body, reason, "{flight:?}");
        assert_ne!(state.fill_targets_snapshot().nitrous.target_mass_kg, 6.25);
        // `false` is the same as leaving it out.
        targets["actions_unlocked"] = serde_json::json!(false);
        let (status, _) = post(&app, &headers, targets.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{flight:?}");
        targets.as_object_mut().unwrap().remove("actions_unlocked");
    }

    *state.state.lock().unwrap() = crate::types::FlightState::NitrousFill;
    targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.75);
    let (status, body) = post(&app, &headers, with_unlock(targets.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(state.fill_targets_snapshot().nitrous.target_mass_kg, 6.75);

    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    targets["nitrous"]["target_mass_kg"] = serde_json::json!(7.0);
    let (status, body) = post(&app, &headers, targets).await;
    assert_eq!(status, StatusCode::OK, "Idle needs no unlock: {body}");
    assert_eq!(state.fill_targets_snapshot().nitrous.target_mass_kg, 7.0);
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn gse_work_with_an_idle_flight_state_still_counts_as_running() {
    let (dir, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::fill_targets::TEST_CONFIG_PATH
        .with(|p| *p.borrow_mut() = Some(dir.0.join("fill_targets.json")));
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
    let app = super::router(state.clone(), String::new());
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();
    targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.5);
    let (status, body) = post(&app, &headers, targets).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, crate::gse::SEQUENCE_RUNNING_REFUSAL);
}

#[test]
fn a_hitl_fill_counts_as_running_although_the_phase_shows_no_fill_activity() {
    use crate::types::FlightState;
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (dir, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
        crate::fill_targets::TEST_CONFIG_PATH
            .with(|p| *p.borrow_mut() = Some(dir.0.join("fill_targets.json")));
        *state.state.lock().unwrap() = FlightState::Idle;
        {
            let mut rt = state.gse.lock().unwrap();
            assert_eq!(
                crate::gse::quiet_ground_refusal(FlightState::Idle, &rt),
                None
            );
            rt.engine.status.phase = gse_sequence::Phase::Filling;
            assert_eq!(
                crate::gse::quiet_ground_refusal(FlightState::Idle, &rt),
                Some(crate::gse::SEQUENCE_RUNNING_REFUSAL)
            );
        }
        // The published phase keeps HITL's forced fill_activity = false.
        let phase = crate::mission_phase::MissionPhaseMsg::from_inputs(
            &crate::mission_phase::PhaseInputs {
                mode: crate::mission_phase::PhaseMode::Hitl,
                detailed: FlightState::Idle,
                required_boards_seen: true,
                fill_activity: false,
                previous: None,
                fc_contact_lost: false,
            },
            0,
        );
        assert_eq!(phase.phase, crate::mission_phase::MissionPhase::Idle);
        let app = super::router(state.clone(), String::new());
        let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();
        targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.5);
        let (status, body) = post(&app, &headers, targets.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = post(&app, &headers, with_unlock(targets)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    });
}

/// GSE configuration writes its file named by GS_GSE_CONFIG, so the test runs
/// in a child process with that path in its own directory.
#[test]
fn gse_configuration_needs_the_actions_unlock_outside_a_quiet_ground_phase() {
    const CHILD: &str = "GS_QUIET_GROUND_GSE_CHILD";
    const NAME: &str = "web::fill_targets_idle_tests::gse_configuration_needs_the_actions_unlock_outside_a_quiet_ground_phase";
    if std::env::var_os(CHILD).is_none() {
        let root = crate::recording_export::tests::TestDirectory::new();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_GSE_CONFIG", root.0.join("gse.json"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (_dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
        let app = super::router(state.clone(), String::new());
        let config = state.gse.lock().unwrap().engine.config.clone();
        let mut body = serde_json::to_value(&config).unwrap();
        let launch_max = config.launch_mass_max_kg;
        body["launch_mass_max_kg"] = serde_json::json!(launch_max - 0.5);

        *state.state.lock().unwrap() = crate::types::FlightState::Armed;
        let (status, text) = post_to(&app, &headers, "/api/gse/config", body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(text, crate::gse::SEQUENCE_RUNNING_REFUSAL);
        assert_eq!(
            state.gse.lock().unwrap().engine.config.launch_mass_max_kg,
            launch_max
        );
        let (status, text) =
            post_to(&app, &headers, "/api/gse/config", with_unlock(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{text}");

        *state.state.lock().unwrap() = crate::types::FlightState::Idle;
        body["launch_mass_max_kg"] = serde_json::json!(launch_max - 1.0);
        let (status, text) = post_to(&app, &headers, "/api/gse/config", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "Idle needs no unlock: {text}");
        assert_eq!(
            state.gse.lock().unwrap().engine.config.launch_mass_max_kg,
            launch_max - 1.0
        );

        state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Paused;
        let (status, text) = post_to(&app, &headers, "/api/gse/config", body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert!(matches!(
            commands.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    });
}

#[tokio::test]
async fn the_unlock_claim_still_needs_the_software_buttons_when_the_layout_asks() {
    // HITL keeps the software buttons on (`set_action_policy`): they cannot
    // be turned off there.
    crate::mode_suite!(Normal, Testing, TestFire, IntegratedGroundTest);
    let (dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::fill_targets::TEST_CONFIG_PATH
        .with(|p| *p.borrow_mut() = Some(dir.0.join("fill_targets.json")));
    assert!(
        crate::layout::load_layout()
            .unwrap()
            .actions_tab
            .fill_targets_require_actions_enabled,
        "the shipped layout asks for the software buttons"
    );
    let mut policy = state.action_policy_snapshot();
    policy.software_buttons_enabled = false;
    state.set_action_policy(policy);
    let app = super::router(state.clone(), String::new());
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();

    *state.state.lock().unwrap() = crate::types::FlightState::NitrousFill;
    targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.25);
    let (status, body) = post(&app, &headers, with_unlock(targets.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, crate::gse::SOFTWARE_BUTTONS_REFUSAL);
    assert_ne!(state.fill_targets_snapshot().nitrous.target_mass_kg, 6.25);

    // In a quiet phase the claim is not needed, so the buttons do not matter.
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    let (status, body) = post(&app, &headers, with_unlock(targets.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut policy = state.action_policy_snapshot();
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    *state.state.lock().unwrap() = crate::types::FlightState::NitrousFill;
    targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.75);
    let (status, body) = post(&app, &headers, with_unlock(targets)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn a_misfire_with_the_tank_loaded_keeps_the_gate_closed() {
    use crate::types::FlightState;
    let (dir, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::fill_targets::TEST_CONFIG_PATH
        .with(|p| *p.borrow_mut() = Some(dir.0.join("fill_targets.json")));
    *state.state.lock().unwrap() = FlightState::Idle;
    {
        let mut rt = state.gse.lock().unwrap();
        let q = crate::gse::qualification_for_test(&mut rt);
        let generation = q.generation();
        q.complete(gse_sequence::qualification::Milestone::SelfTest, generation)
            .unwrap();
        q.complete(
            gse_sequence::qualification::Milestone::NitrogenTest,
            generation,
        )
        .unwrap();
        q.complete(
            gse_sequence::qualification::Milestone::FillTarget,
            generation,
        )
        .unwrap();
        q.commit_fire().unwrap();
        assert_eq!(q.stage(), gse_sequence::qualification::MissionStage::Fire);
        assert_eq!(
            crate::gse::quiet_ground_refusal(FlightState::Idle, &rt),
            Some(crate::gse::SEQUENCE_RUNNING_REFUSAL)
        );
    }
    let app = super::router(state.clone(), String::new());
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();
    targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.5);
    let (status, body) = post(&app, &headers, targets).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}
