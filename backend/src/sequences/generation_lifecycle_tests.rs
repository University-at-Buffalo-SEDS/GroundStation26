use super::*;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn gse_owned_policy_refresh_never_reenters_dispatch() {
    let _owned_entry: fn(&Arc<AppState>) = refresh_action_policy_under_dispatch;
    if std::env::var("GS_SEQUENCE_GATE_CHILD").as_deref() == Ok("1") {
        let state = crate::state::tests::test_app_state().await;
        assert!(state.topology_router.get().is_none());
        assert!(crate::gse::handle_command(
            &state,
            &TelemetryCommand::CancelFill
        ));
        assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
        return;
    }
    // A regression must fail without leaving the parent suite's global
    // mutex locked. This child runs the actual serialized GSE command.
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sequences::generation_lifecycle_tests::gse_owned_policy_refresh_never_reenters_dispatch", "--nocapture", "--test-threads=1"])
        .env("GS_SEQUENCE_GATE_CHILD", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "GSE refresh re-entered the dispatch gate: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fill_decision(
    state: &AppState,
    generation: u64,
    branch: usize,
) -> (
    SequenceRuntime,
    SequenceConfig,
    ValveSnapshot,
    Option<f32>,
    Option<f32>,
) {
    let mut cfg = SequenceConfig::from_env();
    cfg.nitrogen_autoclose_mode = NitrogenAutocloseMode::Pressure;
    cfg.nitrogen_pressure_target_psi = 100.0;
    cfg.nitrous_level_duration = Duration::ZERO;
    let mut runtime = SequenceRuntime::for_generation(generation);
    runtime.step = if branch == 0 {
        SequenceStep::NitrogenFill
    } else {
        SequenceStep::OpenNitrous
    };
    let valves = ValveSnapshot {
        normally_open: Some(branch != 0),
        dump_open: Some(false),
        nitrogen_open: Some(branch == 0),
        nitrous_open: Some(branch != 0),
        ..ValveSnapshot::default()
    };
    let mass = if branch == 1 {
        let (target, _) = nitrous_fill_status(state, 0.0);
        Some(target + if target >= 0.0 { 1.0 } else { -1.0 })
    } else {
        None
    };
    let pressure = if branch == 0 {
        101.0
    } else {
        cfg.nitrous_pressure_min_psi + 1.0
    };
    (runtime, cfg, valves, Some(pressure), mass)
}

async fn assert_old_decision_rejected(branch: usize) {
    crate::telemetry_schema::initialize().unwrap();
    let mut state = crate::state::tests::test_app_state().await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    state.set_local_flight_state(FlightState::NitrogenFill);
    let before = crate::gse::automatic_generation(&state);
    // These decisions originated before the reset; no outputs or transport
    // are present in this fixture. Advance the actual owner generation.
    state
        .automatic_generation
        .store(before + 1, Ordering::Release);
    let (mut runtime, cfg, valves, pressure, mass) = fill_decision(&state, before, branch);
    update_sequence_runtime(
        &state,
        &mut runtime,
        &cfg,
        valves,
        pressure,
        mass,
        Instant::now(),
    );
    let queued = rx.try_recv().expect("actual automatic close was queued");
    let origin = queued
        .automatic_generation()
        .expect("automatic origin retained");
    assert!(
        crate::telemetry_task::command_at_dispatch(&state, queued).is_none(),
        "pre-reset branch {branch} acquired the post-reset dispatch generation"
    );
    assert_eq!(
        origin, before,
        "no new origin may be minted from old observations"
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn old_nitrogen_pressure_decision_cannot_acquire_new_epoch() {
    assert_old_decision_rejected(0).await;
}
#[tokio::test]
async fn old_nitrous_weight_decision_cannot_acquire_new_epoch() {
    assert_old_decision_rejected(1).await;
}
#[tokio::test]
async fn old_nitrous_plateau_decision_cannot_acquire_new_epoch() {
    assert_old_decision_rejected(2).await;
}

/// RRLS role runs the same sequence task but has no fill telemetry, so the
/// fill-sequence calibration check must not raise its warning there.
#[tokio::test]
async fn rrls_role_never_raises_fill_sequence_calibration_warning() {
    const CHILD: &str = "GS_RRLS_CALIBRATION_WARNING_TEST_CHILD";
    const NAME: &str = "sequences::generation_lifecycle_tests::rrls_role_never_raises_fill_sequence_calibration_warning";
    if std::env::var_os(CHILD).is_none() {
        let root = std::env::temp_dir().join(format!(
            "rrls-calibration-warning-{}-{}",
            std::process::id(),
            rand::random::<u128>()
        ));
        for role in ["rrls", "primary"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, role)
                .env("GS_RRLS_ROLE", role)
                .env("GS_SIM_MODE", "0")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env("GS_NETWORK_VARIABLE_CACHE", root.join("variables.json"))
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{role}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(root);
        return;
    }
    let rrls = std::env::var(CHILD).unwrap() == "rrls";
    assert_eq!(crate::rrls::is_rrls(), rrls);
    crate::telemetry_schema::initialize().unwrap();
    let state = crate::state::tests::test_app_state().await;
    let cfg = SequenceConfig::from_env();
    let mut runtime = SequenceRuntime::default();
    assert!(matches!(runtime.step, SequenceStep::SetupValves));
    // RRLS has no fill telemetry: mass and pressure are always absent.
    for _ in 0..3 {
        update_sequence_runtime(
            &state,
            &mut runtime,
            &cfg,
            ValveSnapshot::default(),
            None,
            None,
            Instant::now(),
        );
    }
    let warned = state
        .notifications_snapshot()
        .iter()
        .any(|n| n.message.contains("Check sequence sensor calibration"));
    if rrls {
        assert!(!warned, "RRLS raised the fill calibration warning");
        assert!(runtime.calibration_block_message.is_none());
        assert!(
            !runtime.calibration_ready,
            "RRLS never claims fill readiness"
        );
        assert!(matches!(runtime.step, SequenceStep::SetupValves));
    } else {
        assert!(warned, "primary keeps the calibration warning");
        assert!(runtime.calibration_block_message.is_some());
    }
}

#[tokio::test]
async fn fresh_fill_decisions_remain_dispatchable_in_all_close_branches() {
    crate::telemetry_schema::initialize().unwrap();
    let mut state = crate::state::tests::test_app_state().await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    state.set_local_flight_state(FlightState::NitrogenFill);
    let generation = crate::gse::automatic_generation(&state);
    for branch in 0..3 {
        let (mut runtime, cfg, valves, pressure, mass) = fill_decision(&state, generation, branch);
        update_sequence_runtime(
            &state,
            &mut runtime,
            &cfg,
            valves,
            pressure,
            mass,
            Instant::now(),
        );
        let queued = rx.try_recv().expect("fresh automatic close was queued");
        assert_eq!(queued.automatic_generation(), Some(generation));
        let expected = if branch == 0 {
            TelemetryCommand::NitrogenClose
        } else {
            TelemetryCommand::NitrousClose
        };
        let actual = crate::telemetry_task::command_at_dispatch(&state, queued)
            .expect("fresh decision allowed");
        assert_eq!(
            std::mem::discriminant(&actual),
            std::mem::discriminant(&expected)
        );
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn closed_admission_blocks_actual_sequence_tick_without_state_publication() {
    let state = crate::state::tests::test_app_state().await;
    let generation = crate::gse::automatic_generation(&state);
    let mut runtime = SequenceRuntime::for_generation(generation);
    runtime.step = SequenceStep::NitrogenLeakCheck;
    let mut previous = Some(FlightState::NitrogenFill);
    let before = state.local_flight_state_snapshot();
    crate::gse::reset_generation::close_operator_admission(&state, generation, 83).unwrap();
    assert!(begin_sequence_tick(&state, &mut runtime, &mut previous).is_none());
    assert_eq!(runtime.generation, generation);
    assert!(matches!(runtime.step, SequenceStep::NitrogenLeakCheck));
    assert_eq!(previous, Some(FlightState::NitrogenFill));
    assert_eq!(state.local_flight_state_snapshot(), before);
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
    state.manual_abort_intent.request();
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    // Model only the completed journal/epoch/reopen boundary here. Actual
    // durable-prefix ownership is covered by the clock-worker regressions.
    state
        .automatic_generation
        .store(generation + 1, Ordering::Release);
    assert!(begin_sequence_tick(&state, &mut runtime, &mut previous).is_none());
    state.operator_admission_barrier.store(0, Ordering::Release);
    let claim = begin_sequence_tick(&state, &mut runtime, &mut previous).unwrap();
    assert_eq!(runtime.generation, generation + 1);
    assert!(matches!(runtime.step, SequenceStep::SetupValves));
    assert!(previous.is_none());
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    drop(claim);
}

#[tokio::test]
async fn sequence_tick_claim_quiesces_before_verified_epoch_change() {
    let state = crate::state::tests::test_app_state().await;
    let generation = crate::gse::automatic_generation(&state);
    let mut runtime = SequenceRuntime::for_generation(generation);
    runtime.step = SequenceStep::NitrogenLeakCheck;
    let mut previous = Some(FlightState::NitrogenFill);
    let claim = begin_sequence_tick(&state, &mut runtime, &mut previous).unwrap();
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 1);
    assert!(crate::gse::reset_generation::invalidate_capture_epoch(&state, generation).is_err());
    drop(claim);
    let next = crate::gse::reset_generation::invalidate_capture_epoch(&state, generation).unwrap();
    let claim = begin_sequence_tick(&state, &mut runtime, &mut previous).unwrap();
    assert_eq!(runtime.generation, next);
    assert!(matches!(runtime.step, SequenceStep::SetupValves));
    assert!(previous.is_none());
    drop(claim);
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn policy_refresh_cannot_republish_pre_reset_armed_stage() {
    crate::mode_suite!(Normal, Testing);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "policy_refresh_cannot_republish_pre_reset_armed_stage",
    ) {
        return;
    }
    // This positive publication uses the same initialized managed Store,
    // public SDK and network clock as the actual host, not an empty state.
    let (state, router) = crate::automatic_flight_state::tests::ready().await;
    let generation = crate::gse::automatic_generation(&state);
    let mut old = SequenceRuntime::for_generation(generation);
    old.step = SequenceStep::ArmedReady;
    state.set_sequence_policy_state(old.policy_state());
    state
        .automatic_generation
        .store(generation + 1, Ordering::Release);
    state.set_local_flight_state(FlightState::Idle);
    assert_eq!(
        crate::network_variables::flight_state(),
        FlightState::Idle as u8
    );
    let before_automatic = crate::network_variables::automatic_idle_test_snapshot();
    refresh_action_policy_now(&state);
    assert_eq!(
        state.local_flight_state_snapshot(),
        FlightState::Idle,
        "old policy must not republish Armed after recovery"
    );
    let snapshot = state.sequence_policy_state_snapshot();
    assert_eq!(snapshot.generation, generation + 1);
    assert!(matches!(snapshot.step, SequenceStep::SetupValves));
    // Current-generation readiness still drives the existing state path.
    let mut fresh = SequenceRuntime::for_generation(generation + 1);
    fresh.step = SequenceStep::ArmedReady;
    state.set_sequence_policy_state(fresh.policy_state());
    refresh_action_policy_now(&state);
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Armed);
    let packet = router
        .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .unwrap()
        .expect("fresh phase admitted by actual managed SDK");
    assert_eq!(packet.payload(), &[FlightState::Armed as u8]);
    assert_eq!(
        crate::network_variables::flight_state(),
        FlightState::Idle as u8
    );
    assert!(
        crate::network_variables::automatic_idle_test_snapshot()
            .durable_unchanged(&before_automatic)
    );
}

#[tokio::test]
async fn policy_refresh_without_initialized_transport_cannot_publish_armed_stage() {
    crate::mode_suite!(Normal, Testing);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "policy_refresh_without_initialized_transport_cannot_publish_armed_stage",
    ) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    state.set_local_flight_state(FlightState::Idle);
    let mut fresh = SequenceRuntime::for_generation(crate::gse::automatic_generation(&state));
    fresh.step = SequenceStep::ArmedReady;
    state.set_sequence_policy_state(fresh.policy_state());
    assert!(state.topology_router.get().is_none());
    refresh_action_policy_now(&state);
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
}

#[test]
fn new_generation_discards_previous_sequence_observations_and_timers() {
    let mut runtime = SequenceRuntime::for_generation(7);
    runtime.step = SequenceStep::NitrogenLeakCheck;
    runtime.step_started_at = Some(Instant::now());
    runtime.pressure_at_close_psi = Some(120.0);
    runtime.mass_at_close_kg = Some(10.0);
    runtime.nitrous_level_since = Some(Instant::now());
    runtime.calibration_ready = true;
    runtime.auto_close_nitrogen_sent = true;
    runtime.auto_close_nitrous_sent = true;
    assert!(!runtime.bind_generation(7));
    assert!(matches!(runtime.step, SequenceStep::NitrogenLeakCheck));
    assert!(runtime.bind_generation(8));
    assert_eq!(runtime.generation, 8);
    assert!(matches!(runtime.step, SequenceStep::SetupValves));
    assert!(runtime.step_started_at.is_none() && runtime.pressure_at_close_psi.is_none());
    assert!(runtime.mass_at_close_kg.is_none() && runtime.nitrous_level_since.is_none());
    assert!(
        !runtime.calibration_ready
            && !runtime.auto_close_nitrogen_sent
            && !runtime.auto_close_nitrous_sent
    );
}
