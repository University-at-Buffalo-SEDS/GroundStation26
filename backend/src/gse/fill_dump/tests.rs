//! Station side of the fill and dump test: mode gating, the confirmed Start's
//! only valve requests, never arming, ABORT, records and capture naming.
use super::*;
use crate::station_mode::Mode;

const ALL_MODES: [Mode; 5] = [
    Mode::Normal,
    Mode::Testing,
    Mode::TestFire,
    Mode::Hitl,
    Mode::IntegratedGroundTest,
];

fn authority(token: Option<&str>, principal: crate::auth::AuthPrincipal) -> StartAuthority {
    StartAuthority {
        token: token.map(str::to_owned),
        principal,
    }
}
pub(super) fn principal() -> crate::auth::AuthPrincipal {
    crate::auth::AuthPrincipal {
        roles: Vec::new(),
        username: Some("operator".into()),
        permissions: crate::auth::Permissions {
            view_data: true,
            send_commands: true,
            ..Default::default()
        },
        expires_at_ms: None,
        anonymous: false,
        session_type: Some("session".into()),
        command_access: Default::default(),
        calibration_access: Default::default(),
    }
}
/// Moves the held sequence clock and refreshes every reading.
pub(super) fn advance(state: &AppState, ms: u64, vent_dump_open: bool, mass: f32, psi: f32) {
    let mut rt = state.gse.lock().unwrap();
    let next = rt.now() + ms;
    rt.test_now_ms = Some(next);
    rt.observe_valve(1, vent_dump_open);
    rt.observe_valve(2, vent_dump_open);
    rt.observe_mass(Some(mass));
    rt.observe_pressure(Some(psi));
    // Not about the fill mass limit: its 50 kg cell counts as watched.
    rt.mass_lock.assume_watched_for_test();
}
pub(super) fn test_state(state: &AppState) -> Option<State> {
    state.gse.lock().unwrap().fill_dump.state()
}
/// Puts a run straight into `Closing` with no fill authority, as the Start
/// leaves it (the fill itself is the existing, separately tested path).
pub(super) fn begin(state: &AppState) {
    let mut rt = state.gse.lock().unwrap();
    let now = rt.now();
    rt.fill_dump.run = Some(Run {
        controller: Controller::start(now, 5.0, EmptyRule::default()).unwrap(),
        id: run_id(1_765_800_000_000),
        started_utc_ms: 1_765_800_000_000,
        operator: Some("operator".into()),
        dump_operator: None,
        mode: "testing".into(),
        authority: None,
        fill_spawned: false,
        held_full: false,
        relief_opened: false,
        recorded_state: None,
        warnings: Vec::new(),
    });
}
pub(super) fn pending(state: &AppState, key: u8) -> Option<bool> {
    state.get_pending_umbilical_valve_state(key)
}

#[test]
fn only_test_fire_testing_and_hitl_run_the_test() {
    for mode in ALL_MODES {
        let allowed = matches!(mode, Mode::TestFire | Mode::Testing | Mode::Hitl);
        assert_eq!(mode_allows(mode), allowed, "{mode:?}");
        for cmd in [
            TelemetryCommand::StartFillDumpTest,
            TelemetryCommand::OpenDumpForTest,
            TelemetryCommand::EndFillDumpTest,
        ] {
            assert_eq!(cmd.available_in(mode), allowed, "{mode:?} {cmd:?}");
            assert_eq!(
                crate::types::client_command_names(mode)
                    .contains(&crate::sequences::command_name(&cmd)),
                allowed
            );
        }
    }
}

#[test]
fn capture_and_file_names() {
    let utc = 1_765_800_000_123; // 2025-12-15 12:00:00.123 UTC
    assert_eq!(run_id(utc), "fill_dump_1765800000123");
    assert_eq!(capture_label(utc), "Fill and dump test 20251215 120000 UTC");
    assert_eq!(daq_file_name(utc), "DAQ_FILLDUMP_20251215_120000Z.CSV");
    assert!(crate::recording_store::board_sd::safe_name(&daq_file_name(
        utc
    )));
    assert_eq!(
        crate::recording_store::board_sd::classify_name(&daq_file_name(utc)),
        Some(("DAQ", false))
    );
    assert_eq!(
        crate::recording_store::EventKind::FillDumpTest.id(),
        "fill_dump_test"
    );
    let policy = crate::recording_store::Settings::default()
        .policy(crate::recording_store::EventKind::FillDumpTest);
    assert_eq!(
        (policy.pre_roll_s, policy.post_roll_s, policy.max_duration_s),
        (120, 120, 6 * 3600)
    );
}

#[test]
fn every_control_has_a_confirmation_and_the_empty_rule_defaults() {
    for cmd in COMMANDS {
        let confirm = confirmation(cmd).unwrap();
        assert!(!confirm.title.is_empty() && !confirm.button.is_empty());
    }
    assert!(
        confirmation(START)
            .unwrap()
            .message
            .contains("close Dump and Vent")
            || confirmation(START)
                .unwrap()
                .message
                .contains("closes Dump and Vent")
    );
    assert!(
        confirmation(END)
            .unwrap()
            .message
            .contains("opens Dump and Vent once")
    );
    crate::station_parameters::reset_for_test();
    assert_eq!(empty_rule(), EmptyRule::default());
}

#[tokio::test]
async fn start_is_refused_outside_its_modes_and_while_busy() {
    for mode in ALL_MODES {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let state = crate::state::tests::test_app_state().await;
        let rt = state.gse.lock().unwrap();
        let refusal = start_refusal(&rt, true, false, None);
        assert_eq!(refusal.is_none(), mode_allows(mode), "{mode:?} {refusal:?}");
    }
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    {
        let rt = state.gse.lock().unwrap();
        assert!(
            start_refusal(&rt, true, true, None)
                .unwrap()
                .contains("ABORT")
        );
        assert!(
            start_refusal(&rt, false, false, None)
                .unwrap()
                .contains("fill cannot start")
        );
    }
    state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
    assert!(start_refusal(&state.gse.lock().unwrap(), true, false, None).is_some());
    state.gse.lock().unwrap().engine.status.phase = Phase::Idle;
    begin(&state);
    assert!(
        start_refusal(&state.gse.lock().unwrap(), true, false, None)
            .unwrap()
            .contains("already running")
    );
}

#[tokio::test]
async fn start_without_the_operators_authority_sends_nothing() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    start_under_dispatch(&state, None);
    assert_eq!(test_state(&state), None);
    assert_eq!(pending(&state, 1), None);
    assert_eq!(pending(&state, 2), None);
}

#[tokio::test]
async fn confirmed_start_requests_only_the_vent_and_dump_close() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    let state = super::super::operational_policy::tests::fixture().await;
    if !crate::runtime_mode::is_hitl() {
        let mut rt = state.gse.lock().unwrap();
        for m in [Milestone::SelfTest, Milestone::NitrogenTest] {
            rt.operational.saved.qualification.complete(m, 0).unwrap();
        }
        // The nitrogen test passed: the engine admits the existing fill.
        rt.engine.status.phase = Phase::Passed;
        rt.engine.status.nitrogen_passed = true;
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.,
            min_psi: 0.,
            max_psi: 0.,
            noise_psi: 0.1,
            samples: 50,
        });
    }
    advance(&state, 10, true, 0.0, 0.0);
    start_under_dispatch(&state, Some(authority(Some("token-op"), principal())));
    assert_eq!(
        test_state(&state),
        Some(State::Closing),
        "{:?} {:?}",
        state.gse.lock().unwrap().engine.status.message,
        state.notifications_snapshot()
    );
    // Vent (1) and Dump (2) closes requested; no supply or pilot request.
    assert_eq!(pending(&state, 1), Some(false));
    assert_eq!(pending(&state, 2), Some(false));
    for key in [0, 9, 10] {
        assert_ne!(pending(&state, key), Some(true), "key {key}");
    }
    // The fill is not begun by this test fixture.
    state
        .gse
        .lock()
        .unwrap()
        .fill_dump
        .run
        .as_mut()
        .unwrap()
        .authority = None;
    advance(&state, 200, false, 0.0, 0.0);
    observe(&state);
    assert_eq!(test_state(&state), Some(State::StartingFill));
    let record = crate::recording_export::directory(&state).join(records::DIR);
    assert_eq!(records::list(&record).len(), 1);
}

#[tokio::test]
async fn closed_reports_missing_for_ten_seconds_fail_and_send_nothing_more() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    state.gse.lock().unwrap().test_now_ms = Some(1_000);
    begin(&state);
    for _ in 0..60 {
        advance(&state, 200, true, 0.0, 0.0);
        observe(&state);
    }
    assert_eq!(test_state(&state), Some(State::Failed));
    assert_eq!(pending(&state, 1), None);
    assert_eq!(pending(&state, 2), None);
    let list = records::list(&records::dir(&crate::recording_export::directory(&state)));
    assert_eq!(list[0]["state"], "failed");
    assert!(
        list[0]["reason"]
            .as_str()
            .unwrap()
            .contains("did not both report closed")
    );
}

/// Drives a run to HoldFull through the station hooks.
pub(super) fn to_hold(state: &Arc<AppState>) {
    state.gse.lock().unwrap().test_now_ms = Some(1_000);
    begin(state);
    advance(state, 200, false, 0.0, 0.0);
    observe(state);
    state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
    advance(state, 200, false, 0.0, 0.0);
    observe(state);
    assert_eq!(test_state(state), Some(State::Filling));
    advance(state, 30_000, false, 5.0, 700.0);
    let mut rt = state.gse.lock().unwrap();
    rt.engine.status.phase = Phase::Paused;
    let now = rt.now();
    fill_completed(&mut rt, now, 5.0);
    drop(rt);
    assert_eq!(test_state(state), Some(State::HoldFull));
}
pub(super) async fn hitl_state() -> Arc<AppState> {
    crate::state::tests::test_app_state().await
}

#[tokio::test]
async fn the_test_never_arms_its_fill() {
    crate::mode_suite!(Testing, TestFire);
    let state = super::super::operational_policy::tests::fixture().await;
    begin(&state);
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    let mut rt = state.gse.lock().unwrap();
    for m in [Milestone::SelfTest, Milestone::NitrogenTest] {
        rt.operational.saved.qualification.complete(m, 0).unwrap();
    }
    rt.operational.saved.qualification.begin_fill(0).unwrap();
    rt.operational.running = true;
    // Even with a reached target recorded, a test-owned fill never arms.
    rt.operational.target_reached = Some(target);
    rt.engine.status.phase = Phase::Paused;
    rt.observe_mass(Some(target));
    assert!(rt.fill_dump.owns_fill());
    let input = rt.input(true, true);
    complete_operational_milestones(&mut rt, Phase::PauseSetup, input);
    assert_ne!(
        rt.operational.saved.qualification.stage(),
        gse_sequence::qualification::MissionStage::Armed
    );
    assert!(!rt.operational.saved.qualification.launch_qualified());
    drop(rt);
    assert_eq!(command_allowed_launch(&state), Some(false));
}
fn command_allowed_launch(state: &AppState) -> Option<bool> {
    super::super::command_allowed(state, &TelemetryCommand::Launch)
}

#[tokio::test]
async fn hold_offers_open_dump_and_abort_records_without_sending() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = hitl_state().await;
    to_hold(&state);
    let mut policy = state.action_policy_snapshot();
    decorate_policy(&state, &mut policy);
    let control = |cmd: &str| {
        policy
            .controls
            .iter()
            .find(|c| c.cmd == cmd)
            .cloned()
            .unwrap()
    };
    assert!(!control(START).enabled);
    assert_eq!(control(OPEN_DUMP).blink, BlinkMode::Slow);
    assert!(control(END).enabled);
    // Hours at the hold: nothing is sent and the state does not move.
    for _ in 0..20 {
        advance(&state, 600_000, false, 5.0, 700.0);
        observe(&state);
    }
    assert_eq!(test_state(&state), Some(State::HoldFull));
    assert_eq!(pending(&state, 1), None);
    assert_eq!(pending(&state, 2), None);
    state.set_abort_indicator_latched(true);
    observe(&state);
    assert_eq!(test_state(&state), Some(State::AbortedRecording));
    for key in [0, 1, 2, 9, 10] {
        assert_eq!(pending(&state, key), None, "key {key}");
    }
    state.set_abort_indicator_latched(false);
}

#[tokio::test]
async fn manual_dump_at_the_hold_then_empty_leaves_dump_and_vent_alone() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = hitl_state().await;
    to_hold(&state);
    advance(&state, 200, true, 5.0, 700.0);
    observe(&state);
    assert_eq!(test_state(&state), Some(State::Dumping));
    let mut i = 0;
    while test_state(&state) == Some(State::Dumping) && i < 400 {
        let mass = if i % 2 == 0 { 0.02 } else { 0.03 };
        let psi = if i % 2 == 0 { 1.0 } else { 1.1 };
        advance(&state, 100, true, mass, psi);
        observe(&state);
        i += 1;
    }
    assert_eq!(test_state(&state), Some(State::Empty));
    // Nothing closes Dump or Vent at the end.
    assert_ne!(pending(&state, 1), Some(false));
    assert_ne!(pending(&state, 2), Some(false));
    let dir = records::dir(&crate::recording_export::directory(&state));
    let saved = records::list(&dir);
    assert_eq!(saved[0]["state"], "empty");
    assert_eq!(saved[0]["dump_by"], "manual_dump");
    assert!(saved[0]["durations_s"]["fill"].as_f64().unwrap() > 0.0);
    assert!(saved[0]["fill_rate_kg_s"].as_f64().unwrap() > 0.0);
    let id = saved[0]["id"].as_str().unwrap();
    let full: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join(format!("{id}.json"))).unwrap()).unwrap();
    assert!(full["series"].as_array().unwrap().len() > 10);
}

#[tokio::test]
async fn retract_is_offered_only_at_the_hold_with_mass_in_the_window() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = hitl_state().await;
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    {
        let rt = state.gse.lock().unwrap();
        assert!(!retract_offered(&state, &rt, rt.input(true, true)));
    }
    to_hold(&state);
    advance(&state, 10, false, target, 700.0);
    let rt = state.gse.lock().unwrap();
    assert!(retract_offered(&state, &rt, rt.input(true, true)));
    assert!(!retract_offered(&state, &rt, rt.input(true, false)));
    drop(rt);
    advance(&state, 10, false, 0.5, 700.0);
    let rt = state.gse.lock().unwrap();
    assert!(!retract_offered(&state, &rt, rt.input(true, true)));
}

#[tokio::test]
async fn overpressure_degraded_refuses_the_start_but_not_the_dump() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    let rt = state.gse.lock().unwrap();
    assert!(overpressure::degraded_refusal(&rt, &TelemetryCommand::OpenDumpForTest).is_none());
    assert!(overpressure::degraded_refusal(&rt, &TelemetryCommand::EndFillDumpTest).is_none());
}

#[test]
fn records_list_newest_first_and_restart_marks_interrupted() {
    let dir = std::env::temp_dir().join(format!("fill-dump-records-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    for (id, started, terminal) in [
        ("fill_dump_1", 1, true),
        ("fill_dump_3", 3, false),
        ("fill_dump_2", 2, true),
    ] {
        let value = serde_json::json!({"version":1,"id":id,"started_utc_ms":started,"terminal":terminal,"state":"filling","series":[1,2]});
        std::fs::write(dir.join(format!("{id}.json")), value.to_string()).unwrap();
    }
    std::fs::write(dir.join("notes.txt"), "x").unwrap();
    records::mark_interrupted(&dir, None);
    let list = records::list(&dir);
    let ids: Vec<&str> = list.iter().map(|v| v["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["fill_dump_3", "fill_dump_2", "fill_dump_1"]);
    assert_eq!(list[0]["state"], "interrupted");
    assert!(list.iter().all(|v| v.get("series").is_none()));
    assert!(list.iter().all(|v| v["preview"] == serde_json::json!([])));
    let links = records::links(&dir, "fill_dump_3", "DAQ_FILLDUMP_X.CSV");
    assert!(links["recording_id"].is_null());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn daq_window_cut_out_is_attached_to_the_capture() {
    use crate::recording_store::{MANIFEST_FILE, board_sd};
    let folder = std::env::temp_dir().join(format!("fill-dump-cut-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&folder).unwrap();
    let manifest = serde_json::json!({
        "format":"x","version":1,"id":"event.fill_dump_test.a.db","event_type":"fill_dump_test",
        "title":"t","label":"l","event_start_ms":0,"event_end_ms":0,"window_start_ms":0,
        "window_end_ms":0,"pre_roll_s":0,"post_roll_s":0,"station_mode":"testing",
        "versions":{},"operator":null,"result":null,"rows":{},"data_from_ms":null,
        "data_to_ms":null,"pre_roll_truncated":false,"source_segments":[],"saved_at_ms":0,
        "details":{"fill_dump_test_id":"fill_dump_9"}
    });
    std::fs::write(folder.join(MANIFEST_FILE), manifest.to_string()).unwrap();
    let source = folder.join("DAQ_SESSION.CSV");
    let base = 1_765_800_000_000i64;
    let mut text = String::from("timestamp_ms,monotonic_ms,a,b,c,d,e,time_source\n");
    for i in 0..10 {
        text.push_str(&format!(
            "{},{},1,2,3,4,5,network\n",
            base + i * 1000,
            i * 1000
        ));
    }
    std::fs::write(&source, text).unwrap();
    let rows = board_sd::cut_window(
        &folder,
        "DAQ",
        "DAQ_FILLDUMP_20251215_120000Z.CSV",
        &source,
        base + 2000,
        base + 6000,
    )
    .unwrap();
    assert_eq!(rows, 4);
    let saved = crate::recording_store::read_manifest(&folder).unwrap();
    let entry = &saved.board_sd[0];
    assert_eq!(
        (entry.data_from_ms, entry.data_to_ms),
        (base + 2000, base + 5000)
    );
    // Offered again: kept once.
    assert_eq!(
        board_sd::cut_window(
            &folder,
            "DAQ",
            "DAQ_FILLDUMP_20251215_120000Z.CSV",
            &source,
            0,
            1
        )
        .unwrap(),
        4
    );
    assert!(board_sd::cut_window(&folder, "DAQ", "../x.CSV", &source, 0, 1).is_err());
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn list_preview_keeps_at_most_sixty_mass_points_with_the_last() {
    let series: Vec<serde_json::Value> = (0..3_601)
        .map(|t| serde_json::json!({"t_s": t, "mass_kg": t as f64 / 100.0, "pressure_psi": null}))
        .collect();
    let preview = records::preview(Some(&serde_json::json!(series)));
    let points = preview.as_array().unwrap();
    assert!(points.len() <= 60 && points.len() > 50, "{}", points.len());
    assert_eq!(points[0], serde_json::json!([0.0, 0.0]));
    assert_eq!(points.last().unwrap(), &serde_json::json!([3600.0, 36.0]));
    // Points without a mass are skipped; a short series is kept whole.
    let short = serde_json::json!([{"t_s": 0, "mass_kg": 1.0}, {"t_s": 1, "mass_kg": null}, {"t_s": 2, "mass_kg": 0.5}]);
    assert_eq!(
        records::preview(Some(&short)),
        serde_json::json!([[0.0, 1.0], [2.0, 0.5]])
    );
    assert_eq!(records::preview(None), serde_json::json!([]));
}

#[tokio::test]
async fn a_running_test_blocks_the_mode_switch_and_end_while_the_fill_starts() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    state.gse.lock().unwrap().test_now_ms = Some(1_000);
    assert_eq!(crate::gse::mode_switch_block_reason(&state), None);
    begin(&state);
    assert!(crate::gse::mode_switch_block_reason(&state).is_some());
    advance(&state, 200, false, 0.0, 0.0);
    observe(&state);
    assert_eq!(test_state(&state), Some(State::StartingFill));
    // A fill preparation may already be accepted: End waits for the fill.
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::EndFillDumpTest),
        Some(false)
    );
    handle_under_dispatch(&state, &TelemetryCommand::EndFillDumpTest);
    assert_eq!(test_state(&state), Some(State::StartingFill));
}

#[tokio::test]
async fn a_running_test_counts_as_gse_work_for_settings_saves() {
    // Closing leaves the engine idle; the quiet-ground gate (fill targets,
    // GSE configuration) must still ask for the Actions unlock.
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    state.gse.lock().unwrap().test_now_ms = Some(1_000);
    {
        let rt = state.gse.lock().unwrap();
        assert!(!crate::gse::settings_gate_activity(&rt));
    }
    begin(&state);
    let rt = state.gse.lock().unwrap();
    assert!(!rt.engine.active());
    assert!(crate::gse::settings_gate_activity(&rt));
    assert_eq!(
        crate::gse::quiet_ground_refusal(crate::types::FlightState::Idle, &rt),
        Some(crate::gse::SEQUENCE_RUNNING_REFUSAL)
    );
}

#[path = "end_state_tests.rs"]
mod end_state_tests;
#[path = "guard_tests.rs"]
mod guard_tests;
