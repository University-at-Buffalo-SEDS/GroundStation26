//! Launch inhibition, fire intent records and armed test fixtures.

use super::*;

/// How a refused Launch's report ends when its records are kept.
pub(crate) const LAUNCH_STAYS_INHIBITED: &str =
    "; launch remains inhibited, explicit manual recovery required";
/// Testing mode only (the old testing build was the only one with it).
pub(crate) fn admit_simulated_retraction_stamped(
    state: &AppState,
    origin: Option<crate::actuator_plumbing::MotionOrigin>,
    effect: impl FnOnce(u64, u64) -> bool,
) -> Result<(), String> {
    if !crate::runtime_mode::is_testing() {
        return Err(crate::runtime_mode::unavailable("Modeled retraction"));
    }
    let ticket = LaunchAdmission::capture(state);
    let router = state
        .topology_router
        .get()
        .ok_or("Testing telemetry router unavailable")?;
    // Sampling/validation is outside the shared admission boundary.
    let source = crate::actuator_plumbing::validated_motion_stamp(state, router, origin)?;
    let observed_utc = crate::system_clock::required_control_network_utc_ms(router)
        .map_err(|_| "Testing canonical UTC unavailable")?;
    let _dispatch = dispatch_gate();
    let mut accepted = false;
    state.board_abort.change_launch_context_if(|| {
        with_stop_admission(state, ticket, || {
            accepted = effect(source, observed_utc);
            accepted && crate::actuator_plumbing::record_modeled_retraction(state, source, ticket)
        })
        .unwrap_or(false)
    });
    if accepted {
        Ok(())
    } else {
        Err("The model did not accept the original retraction intent".into())
    }
}
pub(crate) fn admit_simulated_launch(
    state: &AppState,
    ticket: LaunchAdmission,
    launch: impl FnOnce() -> bool,
) -> Result<(), String> {
    let accepted =
        with_launch_admission(state, ticket, true, launch).map_err(|error| error.to_string())?;
    if accepted {
        Ok(())
    } else {
        Err(
            "Testing model declined launch; inhibition retained, no physical fallback permitted"
                .into(),
        )
    }
}
pub(super) const OVERPRESSURE_LATCHED: &str =
    "Tank overpressure is latched; launch was not dispatched";
/// An observed automatic abort latches without the dispatch gate. Checked once
/// the Launch is admitted: from then on none is accepted until its outcome, and
/// nothing is saved yet. HITL does not hold a press on an earlier abort.
pub(super) fn launch_abort_latched(state: &AppState) -> Result<(), String> {
    if !crate::runtime_mode::is_hitl() && state.abort_indicator_latched() {
        return Err("An abort is latched; launch was not dispatched".into());
    }
    Ok(())
}
/// Serialize launch admission against automatic valve-effect preparation in every mode.
/// T-clock reset and delayed flight-state packets cannot re-enable automation.
pub(crate) fn inhibit_automatic_actions_for_launch_revision(
    state: &Arc<AppState>,
    launch_revision: Option<u64>,
) -> Result<LaunchAdmission, String> {
    inhibit_automatic_actions_for_pressed_launch(state, launch_revision, None)
}
/// `pressed` is the ticket captured when a held Launch was pressed.
pub(crate) fn inhibit_automatic_actions_for_pressed_launch(
    state: &Arc<AppState>,
    launch_revision: Option<u64>,
    pressed: Option<LaunchAdmission>,
) -> Result<LaunchAdmission, String> {
    record_inhibition_for_pressed_launch(state, launch_revision, pressed)
        .map(|attempt| attempt.ticket)
}
/// `inhibit_automatic_actions_for_pressed_launch`, returning what it
/// recorded so that a Launch none of whose packets is taken can be undone.
pub(crate) fn record_inhibition_for_pressed_launch(
    state: &Arc<AppState>,
    launch_revision: Option<u64>,
    pressed: Option<LaunchAdmission>,
) -> Result<LaunchAttempt, String> {
    // Freeze the original ticket once, before provider work or retry waits.
    let ticket = LaunchAdmission::capture_for_launch_from(state, launch_revision, pressed)?;
    if !ticket.trackable() {
        return Err("Stop epoch exhausted; launch was not admitted".into());
    }
    let controller_types = [
        "ABORT",
        "VALVE_COMMAND",
        "ACTUATOR_COMMAND",
        "FLIGHT_COMMAND",
    ]
    .map(crate::telemetry_schema::data_type);
    let _dispatch = launch_preparation_gate(state, ticket, &controller_types)?;
    admit_launch_intent(state, ticket)?;
    const ABORT_PENDING: &str = "Automatic abort is pending; launch was not dispatched";
    // Declared before the runtime guard: released after it.
    let _launch;
    let runtime = state.gse.lock().unwrap();
    if let Some(reason) = launch_journal_block(&state.launch_history.lock().unwrap()) {
        return Err(reason.into());
    }
    if state.gse.abort.launch_refused(false) {
        return Err(ABORT_PENDING.into());
    }
    if turbocharge_active(&runtime) {
        return Err(TURBOCHARGE_UNFINISHED_MESSAGE.into());
    }
    _launch = state.gse.abort.admit_launch(false).ok_or(ABORT_PENDING)?;
    launch_abort_latched(state)?;
    if state.gse.overpressure.owns_valves() {
        return Err(OVERPRESSURE_LATCHED.into());
    }
    let mut history = state.launch_history.lock().unwrap();
    history
        .inhibit_automatic_actions()
        .map(|()| LaunchAttempt::inhibited(ticket, history.launch_attempt_mark()))
        .map_err(|error| {
            format!("Launch was not dispatched: cannot save automatic-action inhibition: {error}")
        })
}
#[cfg(test)]
pub(crate) fn inhibit_automatic_actions_for_launch(
    state: &Arc<AppState>,
) -> Result<LaunchAdmission, String> {
    inhibit_automatic_actions_for_launch_revision(
        state,
        crate::board_abort::capture_launch_revision_named(state, "Launch"),
    )
}
/// Commit once before dispatch, so service restart never repeats an irreversible Fire intent.
#[cfg(test)]
pub(crate) fn commit_fire_intent_revision(
    state: &Arc<AppState>,
    launch_revision: Option<u64>,
) -> Result<LaunchAdmission, String> {
    commit_fire_intent_for_pressed_launch(state, launch_revision, None)
}
/// `pressed` is the ticket captured when a held Launch was pressed.
#[cfg(test)]
pub(crate) fn commit_fire_intent_for_pressed_launch(
    state: &Arc<AppState>,
    launch_revision: Option<u64>,
    pressed: Option<LaunchAdmission>,
) -> Result<LaunchAdmission, String> {
    record_fire_intent_for_pressed_launch(state, launch_revision, pressed)
        .map(|attempt| attempt.ticket)
}
/// `commit_fire_intent_for_pressed_launch`, returning what it recorded so
/// that a Launch none of whose packets is taken can be undone.
pub(crate) fn record_fire_intent_for_pressed_launch(
    state: &Arc<AppState>,
    launch_revision: Option<u64>,
    pressed: Option<LaunchAdmission>,
) -> Result<LaunchAttempt, String> {
    // Freeze the original ticket once, before provider work or retry waits.
    let ticket = LaunchAdmission::capture_for_launch_from(state, launch_revision, pressed)?;
    if !ticket.trackable() {
        return Err("Stop epoch exhausted; launch was not admitted".into());
    }
    let controller_types = [
        "ABORT",
        "VALVE_COMMAND",
        "ACTUATOR_COMMAND",
        "FLIGHT_COMMAND",
    ]
    .map(crate::telemetry_schema::data_type);
    let _dispatch = launch_preparation_gate(state, ticket, &controller_types)?;
    admit_launch_intent(state, ticket)?;
    let _clock_claim = claim_operator_dispatch_under_gate(state, ticket.generation)
        .ok_or_else(|| "Recovery admission is closed; Fire was not admitted".to_string())?;
    const ABORT_PENDING: &str = "Automatic abort is pending; clear GSE abort before Fire";
    // Declared before the runtime guard, which publishes the Fire stage as it
    // is released: no automatic abort is decided in between.
    let _launch;
    let mut rt = state.gse.lock().unwrap();
    if let Some(reason) = launch_journal_block(&state.launch_history.lock().unwrap()) {
        return Err(reason.into());
    }
    if state.gse.abort.launch_refused(true) {
        return Err(ABORT_PENDING.into());
    }
    if turbocharge_active(&rt) {
        return Err(TURBOCHARGE_UNFINISHED_MESSAGE.into());
    }
    if !prelaunch(state)
        || !operational_launch_allowed(state, &rt)
        || !interlock(state, &state.action_policy_snapshot())
    {
        return Err("Fire prerequisites changed; launch was not dispatched".into());
    }
    if !crate::runtime_mode::is_test_fire_or_igt()
        && !matches!(rt.operational.qd.status(rt.now()), QdStatus::Ready)
    {
        return Err("Quick disconnect is not acknowledged and settled".into());
    }
    #[cfg(test)]
    automatic_abort::between::here(automatic_abort::between::Point::FireAdmitted);
    // Admitted from here, before the first write: an automatic abort claimed
    // until now refuses it, one that comes later waits for its outcome.
    _launch = state.gse.abort.admit_launch(true).ok_or(ABORT_PENDING)?;
    launch_abort_latched(state)?;
    if state.gse.overpressure.latched() {
        return Err(OVERPRESSURE_LATCHED.into());
    }
    let prior_claimed = rt.engine.claimed;
    let fire = rt.operational.commit_fire()?;
    let journal_mark = {
        let mut history = state.launch_history.lock().unwrap();
        history.inhibit_automatic_actions()
            .map_err(|error| format!("Fire intent saved, but launch inhibition could not be saved; launch was not dispatched: {error}"))?;
        history.launch_attempt_mark()
    };
    rt.engine.claimed = true;
    // From this point even a checklist-storage failure must not re-arm the operation.
    let checklist_result = rt.operational.flush_checklists();
    drop(rt);
    // Actual Launch publication follows final SDK admission, never preparation.
    checklist_result
        .map(|()| LaunchAttempt::fired(ticket, journal_mark, fire, prior_claimed))
        .map_err(|error| {
            format!(
                "Fire intent saved, but checklist update failed; manual recovery required: {error}"
            )
        })
}
#[cfg(test)]
pub(crate) fn commit_fire_intent(state: &Arc<AppState>) -> Result<LaunchAdmission, String> {
    commit_fire_intent_revision(
        state,
        crate::board_abort::capture_launch_revision_named(state, "Launch"),
    )
}
/// Modeled prerequisite for older unit fixtures. Actual nonce-correlated SDK
/// readback and restart/missing-proof refusal are covered by coordinator tests.
#[cfg(test)]
pub(crate) fn qualified_launch_proofs_for_test(state: &AppState) {
    for board in crate::board_abort::BOARDS {
        let at = Instant::now();
        state
            .board_abort
            .observe_status(board, 42, 8, 1, Some(1), false, true, at, 0, at, 1);
    }
}
#[cfg(test)]
pub(crate) fn armed_fixture_for_test(
    state: &Arc<AppState>,
    router: &Arc<sedsnet::router::Router>,
) -> std::path::PathBuf {
    armed_fixture_network_for_test(state, router, true)
}
#[cfg(test)]
pub(crate) fn armed_fixture_with_real_pair_for_test(
    state: &Arc<AppState>,
    router: &Arc<sedsnet::router::Router>,
) -> std::path::PathBuf {
    armed_fixture_network_for_test(state, router, false)
}
#[cfg(test)]
pub(super) fn armed_fixture_network_for_test(
    state: &Arc<AppState>,
    router: &Arc<sedsnet::router::Router>,
    modeled_network: bool,
) -> std::path::PathBuf {
    use crate::types::Board;
    crate::telemetry_task::refresh_host_network_time(
        router,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    state.set_local_flight_state(FlightState::Armed);
    if modeled_network {
        let side = router.add_side_packed("test_fixture_other_boards", |_| Ok(()));
        let mut endpoints = vec![crate::telemetry_schema::endpoint("ACTUATOR_BOARD")];
        if !crate::runtime_mode::is_test_fire() {
            endpoints.push(crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"));
        }
        let announce = sedsnet::discovery::build_discovery_announce("GB", 123, &endpoints).unwrap();
        router
            .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), side)
            .unwrap();
        router.process_all_queues_with_timeout(0).unwrap();
    }
    if state.topology_router.get().is_none() {
        state.topology_router.set(router.clone()).unwrap();
    }
    for board in [
        Board::GatewayBoard,
        Board::ValveBoard,
        Board::ActuatorBoard,
        Board::DaqBoard,
    ] {
        if !modeled_network && matches!(board, Board::ActuatorBoard | Board::ValveBoard) {
            continue;
        }
        state.mark_board_seen(
            board.sender_id(),
            crate::telemetry_task::get_current_timestamp_ms(),
        );
    }
    if !crate::runtime_mode::is_test_fire() {
        state.mark_board_seen("FC", crate::telemetry_task::get_current_timestamp_ms());
        crate::antenna::observe(&crate::types::TelemetryRow {
            timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
            data_type: "GPS_DATA".into(),
            sender_id: "RF".into(),
            values: vec![Some(43.0), Some(-78.0), Some(150.0)],
            over_range: 0,
            over_range_low: 0,
        });
        // An integrated ground test launches on the FC's ground test Ready.
        crate::igt::ready_for_test(state);
    }
    let path =
        std::env::temp_dir().join(format!("gse-armed-fixture-{}.json", rand::random::<u128>()));
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    let mut rt = state.gse.lock().unwrap();
    rt.clock = Instant::now() - std::time::Duration::from_secs(10);
    // A caller that holds the sequence clock keeps it held, on the new base.
    if rt.test_now_ms.take().is_some() {
        rt.test_now_ms = Some(rt.now());
    }
    rt.operational.path = Some(path.clone());
    rt.operational.topology_stable = true;
    rt.operational.startup_configured = true;
    rt.operational.saved.baseline = Some(gse_sequence::Baseline {
        average_psi: 0.0,
        min_psi: 0.0,
        max_psi: 0.0,
        noise_psi: 0.1,
        samples: 50,
    });
    for milestone in [
        Milestone::SelfTest,
        Milestone::NitrogenTest,
        Milestone::FillTarget,
    ] {
        rt.operational
            .saved
            .qualification
            .complete(milestone, 0)
            .unwrap();
    }
    rt.operational.saved.fill_target_kg = Some(target);
    rt.operational.qd.dispatched(0);
    rt.operational.qd.confirm(1);
    rt.operational.persist().unwrap();
    rt.engine.status.phase = Phase::Paused;
    rt.observe_pressure(Some(0.0));
    rt.observe_mass(Some(target));
    for key in KEYS {
        rt.observe_valve(key, false);
    }
    drop(rt);
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    // Return a fresh MODELED prerequisite after unrelated setup completes.
    // This is the fixture's one original seed, never a post-intent refresh.
    if modeled_network {
        qualified_launch_proofs_for_test(state);
    } else {
        // Explicit MODELED GB/DAQ operational prerequisites only. AB/VB are
        // proved by genuine same-Router QUERY replies in the caller. There is
        // no FC/AV-bay presence, fake ACTUATOR announcement or AB/VB proof seed.
        for board in [Board::GatewayBoard, Board::DaqBoard] {
            let at = Instant::now();
            state
                .board_abort
                .observe_status(board, 42, 8, 1, Some(1), false, true, at, 0, at, 1);
        }
    }
    path
}
#[cfg(test)]
pub(crate) fn reset_plumbing_qd_for_test(state: &AppState) {
    state.gse.lock().unwrap().operational.qd = QdWait::default();
}
#[cfg(test)]
pub(crate) fn plumbing_qd_probe_for_test(state: &AppState, advance_ms: u64) -> (QdStatus, u64) {
    assert!(
        crate::simulation_clock_ms().is_none(),
        "test explicitly models monotonic elapsed time"
    );
    let mut rt = state.gse.lock().unwrap();
    rt.clock -= std::time::Duration::from_millis(advance_ms);
    (
        rt.operational.qd.status(rt.now()),
        rt.operational.qd_dispatch_stamp.unwrap().ms as u64,
    )
}
