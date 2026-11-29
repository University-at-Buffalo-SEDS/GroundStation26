//! Fill resume after retirement, automatic supply close, failure pauses and the periodic tick.

use super::*;

/// The operator's Dump choice at a nitrogen-test hold. Caller holds DISPATCH
/// and has validated the run key and ownership epoch. The same test run
/// continues until the tank reaches its zero band (Cancel ends it at once).
pub(crate) fn dump_test_hold_under_dispatch(state: &Arc<AppState>) -> Result<(), String> {
    let is_prelaunch = prelaunch(state);
    let policy = state.action_policy_snapshot();
    let interlock = interlock(state, &policy);
    let effects = {
        let mut rt = state.gse.lock().unwrap();
        let input = rt.input(is_prelaunch, interlock);
        let effects = rt.engine.dump_test_hold(input)?;
        rt.manual_control = false;
        if !crate::runtime_mode::is_hitl() {
            rt.operational.running = true;
        }
        rt.progress_observe(input, crate::sequence_progress_projection::Cause::Tick);
        effects
    };
    apply(state, effects);
    crate::sequences::refresh_action_policy_under_dispatch(state);
    Ok(())
}
/// Refusal shown wherever a resume waits for earlier valve commands to retire.
pub(crate) const RETIREMENT_PENDING: &str =
    "Earlier valve commands are still being delivered; resume after they retire";
/// A StartFill that would actually resume a paused fill session (not a 0.2 kg
/// no-op) must wait for the same SDK command retirement as the modal Resume.
pub(super) fn fill_resume_awaits_retirement(state: &AppState) -> bool {
    // A held SDK core is never retired.
    fill_resume_retirement(state) != Ok(false)
}
/// Whether `command_allowed` refused only because a StartFill resume probe
/// found the SDK core held (nothing decided).
pub(crate) fn command_gate_core_busy(state: &AppState, cmd: &TelemetryCommand) -> bool {
    matches!(
        cmd,
        TelemetryCommand::StartFill | TelemetryCommand::FillWithRecording { .. }
    ) && fill_resume_retirement(state).is_err()
}
/// Probes the SDK only when a StartFill would actually resume a paused fill.
/// Err while the SDK core was held (nothing decided).
pub(super) fn fill_resume_retirement(
    state: &AppState,
) -> Result<bool, sedsnet::router::TryPendingTypeError> {
    let target_kg = state.fill_targets_snapshot().nitrous.target_mass_kg;
    let input = {
        let policy = state.action_policy_snapshot();
        (prelaunch(state), interlock(state, &policy))
    };
    let candidate = {
        let rt = state.gse.lock().unwrap();
        let input = rt.input(input.0, input.1);
        fill_resume_candidate(&rt, input, target_kg)
    };
    if !candidate {
        return Ok(false);
    }
    try_commands_retired(state).map(|retired| !retired)
}
pub(super) fn fill_resume_candidate(rt: &Runtime, input: Inputs, target_kg: f32) -> bool {
    rt.engine.status.phase == Phase::Paused
        && rt.engine.nitrous_session()
        && rt.fill_trim.is_none()
        && rt.turbocharge.is_none()
        && rt
            .engine
            .fill_resume_required(input, rt.fresh_mass(input.now_ms), target_kg)
            .is_ok_and(|required| required)
}
/// Retirement barrier: no valve or actuator command (from any producer) is
/// still owned by the command SDK, so none can be transmitted or retried
/// later and overtake a pause closure. A busy SDK core is never retired.
pub(crate) fn commands_retired(state: &AppState) -> bool {
    matches!(try_commands_retired(state), Ok(true))
}
/// Err only while another thread holds the SDK core: nothing was decided, so
/// an operator Resume may check again instead of reporting delivery pending.
pub(crate) fn try_commands_retired(
    state: &AppState,
) -> Result<bool, sedsnet::router::TryPendingTypeError> {
    // Same as `manual_stop_pending`, but a held core is reported, not waited on.
    if manual_stop_ram_pending(state) {
        return Ok(false);
    }
    let Some(router) = state.topology_router.get() else {
        return Ok(false);
    };
    if crate::abort_retirement::try_has_pending_reliable_tx_type(
        router,
        crate::telemetry_schema::data_type("ABORT"),
    )? {
        return Ok(false);
    }
    for name in ["VALVE_COMMAND", "ACTUATOR_COMMAND"] {
        if router.try_has_pending_reliable_tx_type(crate::telemetry_schema::data_type(name))? {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Resume the paused valve self-test or nitrogen test. Caller holds DISPATCH
/// and has validated the run key and ownership epoch.
pub(crate) fn resume_test_under_dispatch(state: &Arc<AppState>) -> Result<(), String> {
    let is_prelaunch = prelaunch(state);
    let policy = state.action_policy_snapshot();
    match try_commands_retired(state) {
        Ok(true) => {}
        Ok(false) => return Err(RETIREMENT_PENDING.into()),
        Err(_) => return Err(ROUTER_CORE_BUSY.into()),
    }
    let effects = {
        let mut rt = state.gse.lock().unwrap();
        let paused = rt.engine.paused_test().ok_or("No paused test")?;
        if !crate::runtime_mode::is_hitl() {
            let action = match paused {
                gse_sequence::PausedTest::ValveSelfTest => Action::SelfTest,
                gse_sequence::PausedTest::NitrogenTest => Action::NitrogenTest,
            };
            if !operational_action_allowed(&rt, action) {
                return Err(
                    "Complete prerequisites in order and wait for stable fill-system routes".into(),
                );
            }
            // Completion is bound to the run's original qualification generation.
            if rt.operational.run_generation != rt.operational.saved.qualification.generation() {
                return Err(
                    "Qualification was reset during the pause; cancel and start a new test".into(),
                );
            }
        }
        let input = rt.input(is_prelaunch, interlock(state, &policy));
        let effects = rt.engine.resume_test(input)?;
        rt.manual_control = false;
        rt.progress_observe(
            input,
            crate::sequence_progress_projection::Cause::ResumeAccepted,
        );
        if !crate::runtime_mode::is_hitl() {
            rt.operational.running = true;
            rt.operational.target_reached = None;
        }
        effects
    };
    apply(state, effects);
    crate::sequences::refresh_action_policy_under_dispatch(state);
    Ok(())
}
pub(super) fn fill_mass_in_band(config: &Config, mass: f32, target: f32) -> bool {
    mass.is_finite()
        && target.is_finite()
        && target != 0.0
        && (mass - target).abs() <= config.fill_tolerance_kg
}
pub(super) fn fill_stop_reached(config: &Config, mass: f32, target: f32) -> bool {
    mass.is_finite()
        && target.is_finite()
        && target != 0.0
        && mass * target.signum() >= target.abs() + config.fill_overfill_kg
}
pub(super) fn remember_automatic_cutoff_target(runtime: &mut Runtime, mass: f32, target: f32) {
    // The stop and qualification candidate must agree on the existing target
    // tolerance. A pressure plateau alone must never qualify a short fill.
    if fill_mass_in_band(&runtime.engine.config, mass, target) {
        runtime.operational.target_reached = Some(target);
    }
}
/// Admit a late asynchronous fill completion through the same launch gate.
pub(crate) fn start_fill_after_automatic_zero(state: &Arc<AppState>, generation: u64) {
    let _claim = {
        let _dispatch = dispatch_gate();
        let Some(claim) = claim_operator_dispatch_under_gate(state, generation) else {
            return;
        };
        let Some(prepared) = state.fill_recording.continuation.lock().unwrap().clone() else {
            return;
        };
        if prepared.origin.generation() != generation
            || prepared.origin.live().is_err()
            || !state.fill_recording.current(&prepared.receipt)
            || manual_stop_pending(state)
            || !automatic_abort_allowed(state)
            || with_stop_admission(state, prepared.origin.ticket(), || ()).is_err()
        {
            return;
        }
        {
            let zero = state.auto_zero.lock().unwrap();
            let token = prepared
                .zero_generation
                .load(std::sync::atomic::Ordering::Acquire);
            if token == 0 || !zero.completed_fill_capture(token) {
                return;
            }
        }
        // Consume this exact accepted continuation once, before any effects.
        let mut continuation = state.fill_recording.continuation.lock().unwrap();
        if !continuation
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, &prepared))
        {
            return;
        }
        continuation.take();
        drop(continuation);
        state.gse.lock().unwrap().observe_mass(Some(0.0));
        *state.latest_fill_mass_kg.lock().unwrap() = Some(0.0);
        handle_command_inner(state, &TelemetryCommand::StartFill, None, None);
        claim
    };
    flush_effects(state);
    progress::flush(state);
}
/// Times an automatic supply close waited for an undecided boundary (tests).
#[cfg(test)]
pub(crate) static SUPPLY_CLOSE_WAITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
pub(crate) fn queue_automatic_supply_close(
    state: &Arc<AppState>,
    router: &sedsnet::router::Router,
    command: u8,
    generation: u64,
) -> sedsnet::TelemetryResult<bool> {
    // A Launch holds the gate while it is saved, so it is decided by then; a
    // mode change does not, and is waited out without the gate.
    loop {
        let _dispatch = dispatch_gate();
        let Some(_claim) = claim_operator_dispatch_under_gate(state, generation) else {
            return Ok(false);
        };
        if generation != automatic_generation(state) || automatic_abort_superseded(state) {
            return Ok(false);
        }
        match automatic_abort::abort_boundary(state) {
            Some(false) => return Ok(false),
            Some(true) => {
                crate::telemetry_task::queue_automatic_controller_command(
                    router,
                    crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                    command,
                )?;
                return Ok(true);
            }
            None => {}
        }
        drop(_claim);
        drop(_dispatch);
        #[cfg(test)]
        SUPPLY_CLOSE_WAITS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        crate::unpin::blocking(|| std::thread::sleep(std::time::Duration::from_millis(5)));
    }
}
/// A sequence failure that is not a physical hazard. Retire any trim or
/// Turbocharge controller, close both supplies, then every valve, and hold
/// Paused with fresh board confirmation for the operator (Resume, Cancel or
/// manual valves). Never opens vent or dump and never latches a
/// qualification fault; Launch stays refused until the operator acknowledges.
pub(crate) fn pause_for_failure(rt: &mut Runtime, input: Inputs, reason: &str) -> Effects {
    if let Some(mut controller) = rt.fill_trim.take() {
        controller.cancel();
    }
    if rt.turbocharge.take().is_some() {
        rt.turbo_evidence = None;
    }
    let effects = rt.engine.pause_for_failure(input.now_ms, reason);
    if rt.engine.status.phase == Phase::PauseSetup {
        if !crate::runtime_mode::is_hitl() {
            rt.operational.running = true;
            rt.operational.target_reached = None;
        }
        rt.progress_observe(
            input,
            crate::sequence_progress_projection::Cause::PauseAccepted,
        );
    }
    effects
}
/// Recoverable/unclassified faults pause an active sequence closed instead of
/// latching the entire vehicle aborted or dumping the tank. Serialize with
/// launch so no delayed pause can close a supply after Fire admission.
pub(crate) fn pause_fill_for_recoverable_fault(state: &Arc<AppState>, reason: &str) {
    let generation = capture_operator_origin(state).unwrap_or(0);
    pause_fill_for_recoverable_fault_for_generation(state, reason, generation);
}
pub(crate) fn pause_fill_for_recoverable_fault_for_generation(
    state: &Arc<AppState>,
    reason: &str,
    generation: u64,
) {
    let _claim = {
        let _dispatch = dispatch_gate();
        let Some(claim) = claim_operator_dispatch_under_gate(state, generation) else {
            return;
        };
        if !automatic_abort_allowed(state) {
            return;
        }
        if prelaunch(state) {
            let policy = state.action_policy_snapshot();
            let interlock = interlock(state, &policy);
            let effects = {
                let mut rt = state.gse.lock().unwrap();
                let active =
                    rt.engine.active() || rt.fill_trim.is_some() || rt.turbocharge.is_some();
                active.then(|| {
                    let input = rt.input(true, interlock);
                    pause_for_failure(&mut rt, input, reason)
                })
            };
            if let Some(effects) = effects {
                apply(state, effects);
            }
        }
        claim
    };
    flush_effects(state);
    progress::flush(state);
}
pub fn tick(state: &Arc<AppState>, interlock: bool) {
    let configured = state.fill_targets_snapshot().nitrous.target_pressure_psi;
    state.gse.lock().unwrap().adopt_nitrous_target(configured);
    // Overpressure precedes cold flow, sequences, pause and hold logic.
    overpressure::evaluate(state);
    if state.gse.lock().unwrap().overpressure.owns_valves() {
        flush_effects(state);
        return;
    }
    let automatic_observation = crate::automatic_flight_state::Observation::begin(state);
    if cold_flow::active(state) {
        let Some(_claim) = claim_operator_dispatch(state, automatic_generation(state)) else {
            return;
        };
        cold_flow::tick(state, interlock);
        progress::flush(state);
        return;
    }
    let _claim = {
        let _dispatch = dispatch_gate();
        let Some(claim) = claim_operator_dispatch_under_gate(state, automatic_generation(state))
        else {
            return;
        };
        tick_inner(state, interlock);
        claim
    };
    if !crate::runtime_mode::is_hitl()
        && let Some(observation) = automatic_observation.as_ref()
    {
        publish_qualified_flight_armed_with_observation(state, observation);
    }
    flush_effects(state);
    progress::flush(state);
}
pub(super) fn tick_inner(state: &Arc<AppState>, interlock: bool) {
    if state
        .launch_history
        .lock()
        .unwrap()
        .automatic_actions_inhibited()
    {
        return;
    }
    if turbocharge::tick(state, interlock) {
        return;
    }
    if turbocharge::guard_closed_pressure(state) {
        return;
    }
    let hitl = crate::runtime_mode::is_hitl();
    if !hitl && operational_tick(state, interlock) {
        return;
    }
    let is_prelaunch = prelaunch(state);
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    let effects = {
        let mut rt = state.gse.lock().unwrap();
        let input = rt.input(is_prelaunch, interlock);
        if rt
            .progress
            .current()
            .is_some_and(|s| s.kind == crate::sequence_progress::Kind::Fill)
        {
            rt.progress_fill_target_kg = Some(target);
        }
        let previous_phase = rt.engine.status.phase;
        // Overfill relief belongs to automatic fill only.
        rt.engine.manual_fill_control = !rt.ground_station_control || rt.manual_control;
        if let Some(mut controller) = rt.fill_trim.take() {
            let mass = rt.fresh_mass(input.now_ms);
            let update = controller.tick(input, mass);
            let reporting_trim = controller.progress_observation();
            let reporting_view = rt.engine.progress_observation(input);
            rt.progress.observe_trim(
                reporting_trim,
                reporting_view,
                mass,
                input.now_ms,
                update.fault.as_deref(),
                crate::sequence_progress_service::now_ms(),
            );
            if let Some(message) = update.fault.clone().filter(|_| update.hazard) {
                if !hitl {
                    rt.operational
                        .saved
                        .qualification
                        .latch(Fault::ValveMismatch);
                    rt.operational.running = false;
                    let _ = rt.operational.persist();
                }
                // Backend owns the established emergency relief policy for a
                // hazard: close both supplies and open vent/dump without ACK gating.
                rt.engine.fault(input.now_ms, &message)
            } else if let Some(message) = update.fault {
                // Every other trim failure pauses closed for the operator.
                pause_for_failure(&mut rt, input, &message)
            } else if update.completed {
                let inventory_retired = turbocharge::liquid_inventory_requalified(&mut rt);
                if let Err(error) = inventory_retired {
                    rt.engine.status.message = format!(
                        "Fill closed; old Turbocharge inventory record could not be retired: {error}"
                    );
                    rt.progress_failed_current();
                }
                // The trim, not the engine, closed the valves: hold Paused with
                // that closed configuration as the engine's command, or a
                // paused tick checks the fill's earlier vent/nitrous opening.
                rt.engine.hold_settled_fill(
                    input,
                    "Fill mass settled within tolerance; all valves confirmed closed",
                );
                rt.engine.status.valves = completion_valve_snapshot(input);
                if !hitl {
                    if let Some(mass) = mass {
                        remember_automatic_cutoff_target(&mut rt, mass.value, target);
                    }
                    complete_operational_milestones(&mut rt, Phase::PauseSetup, input);
                } else {
                    rt.progress.complete(
                        crate::sequence_progress_projection::TerminalProof::VerifiedFillTrim {
                            trim: reporting_trim,
                            input,
                        },
                        crate::sequence_progress_service::now_ms(),
                    );
                }
                let mut effects = update.effects;
                effects.notification = Some("Fill complete: settled mass is within tolerance and all valves are confirmed closed".into());
                effects
            } else {
                rt.engine.status.message =
                    format!("Final fill mass verification: {:?}", controller.phase());
                rt.fill_trim = Some(controller);
                update.effects
            }
        } else {
            let progress_before = hitl.then(|| rt.engine.progress_observation(input));
            let phase_before = rt.engine.status.phase;
            let effects = turbocharge::pressure_cutoff(&mut rt, input)
                .unwrap_or_else(|| rt.engine.tick(input));
            // A failed nitrogen test that the operator dumped ends Failed.
            if phase_before == Phase::Dumping && rt.engine.status.phase == Phase::Cancelled {
                rt.progress_failed_current();
            }
            if let Some(progress_before) = progress_before {
                let after = rt.engine.progress_observation(input);
                rt.progress_observe(input, crate::sequence_progress_projection::Cause::Tick);
                let kind = match (progress_before.phase, after.phase) {
                    (Phase::SelfFinish, Phase::Idle) => {
                        Some(crate::sequence_progress::Kind::ValveSelfTest)
                    }
                    (Phase::Dumping, Phase::Passed) => {
                        Some(crate::sequence_progress::Kind::NitrogenTest)
                    }
                    _ => None,
                };
                if let Some(kind) = kind {
                    rt.progress.complete(
                        crate::sequence_progress_projection::TerminalProof::EngineCompleted {
                            kind,
                            before: progress_before,
                            after,
                        },
                        crate::sequence_progress_service::now_ms(),
                    );
                }
            }
            if !hitl {
                // A long step (a dump to zero, a hold) changes no phase; keep
                // its live watch on the current tank and valve reports, as
                // HITL does above.
                if rt.engine.status.phase == previous_phase && rt.engine.active() {
                    rt.progress_observe(input, crate::sequence_progress_projection::Cause::Tick);
                }
                complete_operational_milestones(&mut rt, previous_phase, input);
            }
            if rt.engine.status.phase != Phase::Filling || !rt.ground_station_control {
                rt.fill_cutoff.reset();
                effects
            } else if let Some(mass) = rt.fresh_mass(input.now_ms) {
                if fill_stop_reached(&rt.engine.config, mass.value, target) {
                    match rt
                        .engine
                        .config
                        .pressure_limit(rt.engine.nitrous_target_psi, 50.0)
                        .and_then(|limit| {
                            gse_sequence::fill_trim::Controller::start(
                                input.now_ms,
                                target,
                                limit,
                                &rt.engine.config,
                            )
                        }) {
                        Ok((controller, mut effects)) => {
                            rt.engine.manual_override();
                            rt.engine.status.phase = Phase::PauseSetup;
                            rt.engine.claimed = true;
                            rt.engine.status.message =
                                "Closing supplies and vent before settled mass verification".into();
                            let reporting_trim = controller.progress_observation();
                            let reporting_view = rt.engine.progress_observation(input);
                            rt.progress.observe_trim(
                                reporting_trim,
                                reporting_view,
                                Some(mass),
                                input.now_ms,
                                None,
                                crate::sequence_progress_service::now_ms(),
                            );
                            rt.fill_trim = Some(controller);
                            effects.notification = Some("Automatic fill cutoff: closing valves, then settling and verifying final mass".into());
                            effects
                        }
                        Err(error) => pause_for_failure(&mut rt, input, &error),
                    }
                } else {
                    effects
                }
            } else {
                pause_for_failure(
                    &mut rt,
                    input,
                    "Automatic fill stopped: fresh calibrated fill weight is required",
                )
            }
        }
    };
    apply(state, effects);
}
