use crate::rocket_commands::{ActuatorBoardCommands, ValveBoardCommands};
pub(crate) mod auto_vent;
pub(crate) mod cold_flow;
pub(crate) mod fill_dump;
pub(crate) mod fill_source;
pub(crate) mod fill_zero;
pub(crate) mod kg50_guard;
pub(crate) mod mass_lock;
pub(crate) mod mode_switch;
pub(crate) mod overpressure;
#[cfg(test)]
mod overpressure_tests;
pub(crate) mod progress;
pub(crate) mod turbocharge;
use crate::network_stamp::Stamp;
#[cfg(all(test, feature = "firmware_sim"))]
pub(crate) use turbocharge::mass_ingress_snapshot;
pub(crate) use turbocharge::{mass_calibration_signature, observe_valve_pressure_ingress};
mod automatic_abort;
mod owner;
pub use owner::Owner;
#[cfg(test)]
mod rrls_http_tests;
// Verified recovery coordinator uses the same bounded owner primitives.
pub(crate) mod reset_generation;
pub(crate) use automatic_abort::{
    AutomaticAbortClaim, Decision as AbortDecision, ModeSwitchHold, automatic_abort_ended,
    decide_automatic_abort, decide_liveness_abort, hold_for_mode_switch, launch_happened,
    send_claimed as send_automatic_abort,
};
#[cfg(test)]
pub(crate) use automatic_abort::{
    claim_automatic_abort, claim_automatic_abort_for_generation, tests::lock_free_for_callback,
};
mod operational_policy;
use operational_policy::*;
mod launch_undo;
mod operational;
use crate::{
    auth::Permission,
    sequences::{ActionControl, ActionPolicyMsg, BlinkMode},
    state::AppState,
    types::{FlightState, TelemetryCommand},
};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use gse_sequence::{Action, Config, Effects, Engine, Inputs, Phase, Sample, ValveState};
use gse_sequence::{
    qd_wait::{QdStatus, QdWait},
    qualification::{Fault, Milestone},
};
pub(crate) use launch_undo::{
    LaunchAttempt, UNDONE_MESSAGE as LAUNCH_UNDONE_MESSAGE, undo_unsent_launch,
};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

mod abort_clear;
mod automatic_commit;
mod commands;
mod dispatch_claims;
mod fire_intent;
mod gates;
mod launch_queue;
mod operator_record;
mod operator_reset;
mod overrides;
mod policy;
mod quiet_ground;
mod routes;
mod runtime;
mod stop_admission;
mod tick;
pub(crate) use abort_clear::*;
/// Clear GSE abort as the operator's route does it (tests only).
#[cfg(test)]
pub(crate) fn clear_ground_abort_for_test(state: &Arc<AppState>) -> Result<(), String> {
    clear_ground_abort(state).map_err(|(_, reason)| reason)
}
pub(crate) use automatic_commit::*;
pub use commands::*;
pub(crate) use dispatch_claims::*;
pub(crate) use fire_intent::*;
pub(crate) use gates::*;
pub(crate) use launch_queue::*;
pub(crate) use operator_record::*;
pub use operator_reset::*;
use overrides::*;
pub use policy::*;
pub(crate) use quiet_ground::*;
pub use routes::*;
pub use runtime::*;
pub(crate) use stop_admission::*;
pub use tick::*;

// Serialize effect preparation/admission with manual handoff. Transport
// processing happens after this gate is released (callbacks may reenter GSE).
static DISPATCH_GATE: crate::unpin::Mutex<()> = crate::unpin::Mutex::new(());
/// Take the dispatch gate. It guards no data, so a panic while another path
/// held it leaves nothing inconsistent; poisoning must never stop a later
/// Stop, Abort or ordinary dispatch.
fn dispatch_gate() -> std::sync::MutexGuard<'static, ()> {
    DISPATCH_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// Nonwaiting form: None only while another owner holds the gate. A poisoned
/// gate counts as acquired, never as Busy.
fn try_dispatch_gate() -> Option<std::sync::MutexGuard<'static, ()>> {
    match DISPATCH_GATE.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}
/// Runs `f` under the dispatch gate, waiting at most `limit` for it (None if
/// it stayed held). The OTA interlock is set this way, so a sequence start
/// that holds the gate is either fully admitted first or sees the update.
pub(crate) fn with_dispatch_gate_within<T>(
    limit: std::time::Duration,
    f: impl FnOnce() -> T,
) -> Option<T> {
    let started = Instant::now();
    loop {
        if let Some(_gate) = try_dispatch_gate() {
            return Some(f());
        }
        if started.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

const KEYS: [u8; 5] = [0, 1, 2, 9, 10];
const OPEN: [u8; 5] = [0, 1, 2, 9, 10];
const CLOSE: [u8; 5] = [3, 4, 5, 12, 13];
const ACTIONS: [(&str, Action); 5] = [
    ("StartFill", Action::StartFill),
    ("PauseFill", Action::PauseFill),
    ("CancelFill", Action::CancelFill),
    ("ValveSelfTest", Action::SelfTest),
    ("NitrogenTest", Action::NitrogenTest),
];

/// Presentation only: retain current observed open/closed values without
/// inventing confirmation from commanded targets or expired observations.
fn completion_valve_snapshot(input: Inputs) -> [Option<bool>; 5] {
    input.valves.map(|value| {
        value
            .filter(|value| {
                value.at_ms <= input.now_ms
                    && input.now_ms - value.at_ms <= gse_sequence::VALVE_REPORT_FRESH_MS
            })
            .map(|value| value.open)
    })
}

#[cfg(test)]
#[path = "gse/status_envelope_tests.rs"]
mod status_envelope_tests;
#[cfg(test)]
#[path = "gse/stop_status_settle_tests.rs"]
mod stop_status_settle_tests;

#[cfg(test)]
#[path = "gse/status_presentation_tests.rs"]
mod status_presentation_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mission_calibration_guard_tests {
    use super::*;
    #[test]
    fn imported_calibration_waits_for_idle_and_explicit_qualification_reset() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let mut runtime = Runtime::default();
        assert!(runtime.calibration_import_allowed());
        runtime.engine.status.phase = Phase::BaselineSetup;
        assert!(!runtime.calibration_import_allowed());
        runtime.engine.status.phase = Phase::Idle;
        let generation = runtime.operational.saved.qualification.generation();
        runtime
            .operational
            .saved
            .qualification
            .complete(Milestone::SelfTest, generation)
            .unwrap();
        assert!(!runtime.calibration_import_allowed());
        runtime.operational.saved.qualification.reset().unwrap();
        assert!(runtime.calibration_import_allowed());
    }
    #[test]
    fn hitl_does_not_import_paired_calibration() {
        crate::mode_suite!(Hitl);
        assert!(!Runtime::default().calibration_import_allowed());
    }
}

#[cfg(test)]
mod valve_capture_tests;

#[cfg(test)]
mod operator_admission_tests;

#[cfg(test)]
mod recovery_generation_tests;

#[cfg(test)]
mod final_launch_admission_tests;

#[cfg(test)]
mod retained_stop_fence_tests;

#[cfg(test)]
mod explicit_fc_stop_tests;

#[cfg(test)]
mod pre_target_tests;

#[cfg(test)]
#[path = "gse/packed_owner_diagnostic.rs"]
mod packed_owner_diagnostic;

#[cfg(test)]
mod recovery_quiescence_tests;

#[cfg(test)]
mod recovery_http_quiescence_tests;

#[cfg(test)]
pub(crate) mod nonwaiting_admission_tests;

#[cfg(test)]
#[path = "gse/fill_resume_tests.rs"]
mod fill_resume_tests;
#[cfg(test)]
#[path = "gse/launch_mass_window_tests.rs"]
mod launch_mass_window_tests;

#[cfg(test)]
#[path = "gse/fill_safety_tests.rs"]
mod fill_safety_tests;
#[cfg(test)]
#[path = "gse/launch_lock_fill_tests.rs"]
mod launch_lock_fill_tests;
#[cfg(test)]
#[path = "gse/pause_resume_tests.rs"]
mod pause_resume_tests;

#[cfg(test)]
mod local_stop_priority_tests {
    include!("gse/local_stop_priority_tests.rs");
}
#[cfg(test)]
#[path = "gse/manual_stop_safing_tests.rs"]
mod manual_stop_safing_tests;

#[cfg(test)]
mod sequence_access_tests {
    include!("gse/sequence_access_tests.rs");
}

#[cfg(test)]
mod launch_preparation_contention_tests;

#[cfg(test)]
mod undeliverable_command_tests;

// The safety catalog (safety_catalog_rules.rs `enforced_in`) cites the
// functions below by this file's path, so they stay here.
fn tick_inner(state: &Arc<AppState>, interlock: bool) {
    if state
        .launch_history
        .lock()
        .unwrap()
        .automatic_actions_inhibited()
    {
        return;
    }
    if pause_while_protection_degraded(state, interlock) {
        return;
    }
    {
        let is_prelaunch = prelaunch(state);
        let input = state.gse.lock().unwrap().input(is_prelaunch, interlock);
        if mass_lock::tick(state, input) {
            return;
        }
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
    let mut fill_ended = false;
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
                        "Fill closed; old Supercharge inventory record could not be retired: {error}"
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
                // A fill and dump test never arms: while one runs, a fill
                // records no fill target, so the Armed milestone is not reached.
                let test_owns_fill = rt.fill_dump.active();
                if rt.fill_dump.owns_fill() {
                    fill_dump::fill_completed(&mut rt, input.now_ms, target);
                }
                if !hitl {
                    if let Some(mass) = mass
                        && !test_owns_fill
                    {
                        remember_automatic_cutoff_target(&mut rt, mass.value, target);
                    }
                    complete_operational_milestones(&mut rt, Phase::PauseSetup, input);
                }
                if hitl || test_owns_fill {
                    rt.progress.complete(
                        crate::sequence_progress_projection::TerminalProof::VerifiedFillTrim {
                            trim: reporting_trim,
                            input,
                        },
                        crate::sequence_progress_service::now_ms(),
                    );
                }
                fill_ended = true;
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
    if fill_ended {
        mass_lock::end_ignore(state, "the fill ended");
    }
}

/// Tank overpressure protection degraded: a running nitrous fill, N2
/// pressurisation or Turbocharge pauses with the supplies (then every valve)
/// closed, once; the operator resumes once the tank pressure is trusted.
// Safety catalog (About safety): overpressure-degraded. Keep backend/src/safety_catalog_rules.rs in step.
fn pause_while_protection_degraded(state: &Arc<AppState>, interlock: bool) -> bool {
    let is_prelaunch = prelaunch(state);
    let effects = {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        if rt.overpressure.lock().degraded(now).is_none() {
            return false;
        }
        let raising = rt.fill_trim.is_some()
            || rt.turbocharge.is_some()
            || matches!(
                rt.engine.status.phase,
                Phase::NitrogenSetup
                    | Phase::Raising
                    | Phase::Settling
                    | Phase::Holding
                    | Phase::FillSetup
                    | Phase::Filling
                    | Phase::Turbocharge
            );
        if !raising {
            return false;
        }
        let input = rt.input(is_prelaunch, interlock);
        log::warn!("pausing the sequence: tank overpressure protection degraded");
        pause_for_failure(
            &mut rt,
            input,
            "tank overpressure protection degraded (tank pressure not trusted)",
        )
    };
    apply(state, effects);
    true
}

/// A sequence failure that is not a physical hazard. Retire any trim or
/// Turbocharge controller, close both supplies, then every valve, and hold
/// Paused with fresh board confirmation for the operator (Resume, Cancel or
/// manual valves). Never opens vent or dump and never latches a
/// qualification fault; Launch stays refused until the operator acknowledges.
pub(super) fn pause_for_failure(rt: &mut Runtime, input: Inputs, reason: &str) -> Effects {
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

// Safety catalog (About safety): launch-turbocharge, supply-interlock. Keep backend/src/safety_catalog_rules.rs in step.
pub fn command_allowed(state: &AppState, cmd: &TelemetryCommand) -> Option<bool> {
    let allowed = command_allowed_before_fill_limit(state, cmd);
    // A fill does not start while the fill mass limit cannot be watched
    // (after every other refusal, which keeps its own reason).
    if allowed != Some(false) && mass_lock::start_unwatched_now(state, cmd).is_some() {
        return Some(false);
    }
    allowed
}
/// The command policy without the fill mass limit's start-while-unwatched
/// refusal.
pub(crate) fn command_allowed_before_fill_limit(
    state: &AppState,
    cmd: &TelemetryCommand,
) -> Option<bool> {
    // The fixed fill mass limit locks every Nitrous open, from every path;
    // a fill never starts with the 1000 kg cell as its source.
    if mass_lock::lock_refusal_now(state, cmd).is_some()
        || fill_source::start_refusal_now(state, cmd).is_some()
    {
        return Some(false);
    }
    if let Some(allowed) = overpressure::command_allowed(&state.gse.lock().unwrap(), cmd) {
        return Some(allowed);
    }
    if overpressure::degraded_refusal(&state.gse.lock().unwrap(), cmd).is_some() {
        return Some(false);
    }
    if overpressure::seeded_hold_refusal(state, cmd).is_some() {
        return Some(false);
    }
    if let Some(allowed) = fill_dump::command_allowed(state, cmd) {
        return Some(allowed);
    }
    if matches!(
        crate::sequences::command_name(cmd),
        "Launch" | "GroundStationLaunch" | "IgniterSequence"
    ) && turbocharge_active_nowait(state)
    {
        return Some(false);
    }
    let cold_flow_active = cold_flow::active(state);
    if cold_flow_active && !cold_flow::manual_handoff(cmd) {
        // An owned cold-flow run excludes competing automation, not unrelated
        // operator controls. Physical manual controls retire that run below.
        if action(cmd).is_some()
            || matches!(
                cmd,
                TelemetryCommand::Launch | TelemetryCommand::Turbocharge
            )
            || crate::sequences::command_name(cmd) == "GroundStationLaunch"
            || crate::sequences::command_name(cmd) == "IgniterSequence"
        {
            return Some(matches!(
                cmd,
                TelemetryCommand::CancelFill
                    | TelemetryCommand::PauseFill
                    | TelemetryCommand::Abort
            ));
        }
    }
    if matches!(cmd, TelemetryCommand::PauseFill) && state.gse.lock().unwrap().turbocharge.is_some()
    {
        return Some(prelaunch(state) && interlock(state, &state.action_policy_snapshot()));
    }

    if matches!(cmd, TelemetryCommand::StartFill) && fill_resume_awaits_retirement(state) {
        return Some(false);
    }
    if matches!(cmd, TelemetryCommand::Turbocharge) {
        let rt = state.gse.lock().unwrap();
        let input = rt.input(
            prelaunch(state),
            interlock(state, &state.action_policy_snapshot()),
        );
        return Some(turbocharge::allowed(state, &rt, input));
    }

    let is_prelaunch = prelaunch(state);
    let policy = state.action_policy_snapshot();
    let rt = state.gse.lock().unwrap();
    if let Some(action) = action(cmd) {
        if crate::runtime_mode::is_hitl() {
            // Admit the request, not the actuation: handle_command still
            // enforces every engine prerequisite before emitting effects. A
            // refusal the button already shows (the self-test isolation
            // confirmation) is refused here too, with its reason, instead of
            // answering "ok" and doing nothing.
            let input = rt.input(is_prelaunch, interlock(state, &policy));
            return Some(sequence_button_enabled(&rt.engine, action, input));
        }
        return Some(
            operational_action_allowed(&rt, action)
                && rt
                    .engine
                    .allows(action, rt.input(is_prelaunch, interlock(state, &policy))),
        );
    }
    if !crate::runtime_mode::is_hitl()
        && rt.operational.saved.qualification.fault().is_some()
        && valve_command(cmd)
    {
        return Some(matches!(
            cmd,
            TelemetryCommand::NitrogenClose | TelemetryCommand::NitrousClose
        ));
    }
    // A manual handoff never grants an opening that the retained physical
    // supply interlock forbids. Explicit/toggle closes remain available.
    if supply_refusal(state, &rt, cmd).is_some() {
        return Some(false);
    }
    if !crate::runtime_mode::is_hitl()
        && matches!(
            crate::sequences::command_name(cmd),
            "Launch" | "GroundStationLaunch" | "RetractPlumbing"
        )
    {
        return Some(
            is_prelaunch
                && interlock(state, &policy)
                && operational_launch_allowed(state, &rt)
                && (crate::sequences::command_name(cmd) == "RetractPlumbing"
                    || crate::runtime_mode::is_test_fire_or_igt()
                    || !matches!(
                        rt.operational.qd.status(rt.now()),
                        QdStatus::NotStarted | QdStatus::AckTimedOut
                    )),
        );
    }
    if rt.engine.active()
        && !(cold_flow_active && cold_flow::manual_handoff(cmd))
        && (["GroundStationLaunch", "IgniterSequence"]
            .contains(&crate::sequences::command_name(cmd))
            || matches!(
                cmd,
                TelemetryCommand::Launch
                    | TelemetryCommand::Igniter
                    | TelemetryCommand::Postinit
                    | TelemetryCommand::RetractPlumbing
            ))
    {
        return Some(false);
    }
    None
}

/// Why the launch journal refuses Launch: a real earlier attempt, or an
/// unfinished recovery that still inhibits automation. None when clear.
// Safety catalog (About safety): launch-lock-reset. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn launch_journal_block(history: &crate::launch_history::Store) -> Option<&'static str> {
    if history.launch_locked() {
        Some(LAUNCH_LOCKED_MESSAGE)
    } else if history.automatic_actions_inhibited() {
        Some(LAUNCH_RECOVERY_UNFINISHED_MESSAGE)
    } else {
        None
    }
}

/// All GroundStation automatic abort producers share this stage boundary.
/// Manual Abort remains a separate operator command. Waits for no disk and no
/// lock held across one; while a Launch is being saved the answer is no.
pub fn automatic_abort_allowed(state: &AppState) -> bool {
    !automatic_abort_superseded(state) && automatic_abort::abort_boundary(state) == Some(true)
}

pub(crate) fn queue_prepared_launch_packets(
    state: &AppState,
    router: &sedsnet::router::Router,
    ticket: LaunchAdmission,
    packets: Vec<sedsnet::packet::Packet>,
    prepared: Option<crate::network_variables::PreparedLaunchState>,
) -> Result<usize, String> {
    queue_prepared_launch_packets_counted(state, router, ticket, packets, prepared)
        .map_err(|error| error.message)
}

pub(crate) fn abort_safe_control(kind: sedsnet::config::DataType, payload: &[u8]) -> bool {
    if payload.len() != 1 {
        return false;
    }
    if kind == crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
        // No flight-computer command passes a latched Abort. (The operator
        // Evaluation Abort that did is retired: Reset all boards cancels the
        // FC's evaluation as part of its reset to Startup.)
        return false;
    }
    let command = payload[0] & 0x7f;
    if kind == crate::telemetry_schema::data_type("VALVE_COMMAND") {
        command == ValveBoardCommands::PilotClose as u8
            || command == ValveBoardCommands::NormallyOpenOpen as u8
            || command == ValveBoardCommands::DumpOpen as u8
    } else if kind == crate::telemetry_schema::data_type("ACTUATOR_COMMAND") {
        command == ActuatorBoardCommands::IgniterOff as u8
            || command == ActuatorBoardCommands::NitrogenClose as u8
            || command == ActuatorBoardCommands::NitrousClose as u8
            // Tank overpressure: the AB enters its Abort safe state (all
            // outputs off). Automatic origin only; never a manual control.
            || payload[0] == overpressure::AB_ABORT_PAYLOAD
    } else {
        false
    }
}

fn handle_command_inner(
    state: &Arc<AppState>,
    cmd: &TelemetryCommand,
    plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
    launch_revision: Option<u64>,
) -> bool {
    // Admin "launch sequence only": every path into the engine (operator,
    // recorded fill, automatic zero then fill, resume) is refused here too.
    if let Some(reason) = crate::sequence_access::refusal(state, cmd) {
        state.add_temporary_notification(format!(
            "{} blocked: {reason}",
            crate::sequences::command_name(cmd)
        ));
        return true;
    }
    // An OTA update of the VB or AB: checked under the dispatch gate, which
    // also sets the update state, so a start is admitted or refused whole.
    // The fill mass limit and the fill source, also for a start that did not
    // come through the command policy (a fill after an automatic zero).
    if let Some(reason) =
        mass_lock::refusal_now(state, cmd).or_else(|| fill_source::start_refusal_now(state, cmd))
    {
        state.add_temporary_notification(format!(
            "{} refused: {reason}",
            crate::sequences::command_name(cmd)
        ));
        return true;
    }
    // Cancel fill and ABORT end the fill mass limit's ignore switch. This only
    // changes that switch: nothing is sent here.
    match cmd {
        TelemetryCommand::Abort => mass_lock::end_ignore(state, "ABORT"),
        TelemetryCommand::CancelFill => mass_lock::end_ignore(state, "Cancel fill"),
        _ => {}
    }
    if let Some(reason) = crate::firmware_update::sequence_start_refusal(state, cmd) {
        state.add_temporary_notification(format!(
            "{} refused: {reason}",
            crate::sequences::command_name(cmd)
        ));
        return true;
    }
    if overpressure::command_allowed(&state.gse.lock().unwrap(), cmd) == Some(false) {
        state.add_temporary_notification(
            "Blocked: a tank overpressure error holds dump and vent open; acknowledge it after pressure drops",
        );
        return true;
    }
    // Both refusals run inside this statement's GSE lock guard: GSE, then the
    // FC hold and local flight state (the order used elsewhere; harmless).
    let degraded = overpressure::degraded_refusal(&state.gse.lock().unwrap(), cmd)
        .or_else(|| overpressure::seeded_hold_refusal(state, cmd));
    if let Some(reason) = degraded {
        state.add_temporary_notification(format!(
            "{} blocked: {reason}",
            crate::sequences::command_name(cmd)
        ));
        return true;
    }
    if fill_dump::handle_command(state, cmd, plumbing_origin) {
        return true;
    }
    if matches!(cmd, TelemetryCommand::Abort) {
        // Engine may already be Fault/inactive while its operational owner is
        // still retained. Retire it even on that path and before ColdFlow's
        // early return; this emits no outputs or additional Abort packets.
        state.gse.lock().unwrap().retire_automation_owner_for_stop();
    }
    if cold_flow::handle_under_dispatch(state, cmd) {
        return true;
    }
    if matches!(cmd, TelemetryCommand::Turbocharge) {
        turbocharge::request(state);
        return true;
    }
    if matches!(
        cmd,
        TelemetryCommand::PauseFill | TelemetryCommand::CancelFill | TelemetryCommand::Abort
    ) {
        let mut rt = state.gse.lock().unwrap();
        let turbo_active = rt.turbocharge.take().is_some();
        if turbo_active {
            rt.turbo_evidence = None;
            if matches!(
                cmd,
                TelemetryCommand::PauseFill | TelemetryCommand::CancelFill
            ) {
                rt.engine.status.phase = Phase::Filling;
            }
        } else if !matches!(cmd, TelemetryCommand::PauseFill) {
            rt.turbo_evidence = None;
        }
    }
    // Admission and handoff share the effect gate: a supply report may have
    // changed since the outer command worker checked the policy.
    if valve_command(cmd) && !state.is_command_allowed(cmd) {
        state.add_temporary_notification(
            "Manual valve command blocked: current interlock or supply safety state changed",
        );
        return true;
    }
    if !crate::runtime_mode::is_hitl()
        && handle_operational_command(state, cmd, plumbing_origin, launch_revision)
    {
        return true;
    }
    if crate::runtime_mode::is_hitl() && matches!(cmd, TelemetryCommand::ToggleGroundStationControl)
    {
        let enabled = {
            let mut rt = state.gse.lock().unwrap();
            rt.ground_station_control = !rt.ground_station_control;
            state.phase_control_selected.store(
                rt.ground_station_control,
                std::sync::atomic::Ordering::Release,
            );
            rt.phase_control_revision = rt.phase_control_revision.saturating_add(1);
            state.phase_control_revision.store(
                rt.phase_control_revision,
                std::sync::atomic::Ordering::Release,
            );
            if !rt.ground_station_control && rt.fill_trim.is_some() {
                rt.cancel_automation_for_manual();
                rt.engine.status.message =
                    "Automatic mass trim disabled; operator controls the current valve states"
                        .into();
            }
            rt.fill_cutoff.reset();
            rt.ground_station_control
        };
        state.add_temporary_notification(if enabled {
            "Ground station automatic fill cutoff enabled"
        } else {
            "Ground station automatic fill cutoff disabled; operator must stop filling"
        });
        crate::sequences::refresh_action_policy_under_dispatch(state);
        return true;
    }
    if let Some(action) = action(cmd) {
        // Capture ownership outside GSE. Run-key reservation below is atomic only,
        // and happens after actual non-noop engine admission.
        let progress_admission = LaunchAdmission::capture(state);
        let is_prelaunch = prelaunch(state);
        let policy = state.action_policy_snapshot();
        let nitrous_target = state.fill_targets_snapshot().nitrous.target_pressure_psi;
        let progress_mass_target = state.fill_targets_snapshot().nitrous.target_mass_kg;
        let fill_retirement = if action == Action::StartFill {
            fill_resume_retirement(state)
        } else {
            Ok(false)
        };
        let fill_waits = fill_retirement != Ok(false);
        let fill_waits_busy = fill_retirement.is_err();
        let result = {
            let mut rt = state.gse.lock().unwrap();
            if !crate::runtime_mode::is_hitl() && !operational_action_allowed(&rt, action) {
                rt.engine.status.message =
                    "Complete prerequisites in order and wait for stable fill-system routes".into();
                return true;
            }
            if action == Action::StartFill && !rt.engine.active() {
                rt.engine.nitrous_target_psi = nitrous_target;
            }
            let input = rt.input(is_prelaunch, interlock(state, &policy));
            if matches!(action, Action::PauseFill | Action::CancelFill) && rt.fill_trim.is_some() {
                if let Some(mut controller) = rt.fill_trim.take() {
                    controller.cancel();
                }
                rt.engine.status.phase = Phase::Filling;
            }
            if action == Action::StartFill
                && rt.ground_station_control
                && rt.valve_pressure.is_some_and(|p| {
                    p.value >= nitrous_target
                        && p.at_ms <= input.now_ms
                        && input.now_ms - p.at_ms <= 2000
                })
            {
                Err(
                    "Nitrous pressure is already at its target; automatic fill remains paused"
                        .into(),
                )
            } else if action == Action::StartFill
                && rt.ground_station_control
                && rt.fresh_mass(input.now_ms).is_none()
            {
                Err("Automatic fill requires fresh calibrated fill weight before starting".into())
            } else if action == Action::StartFill
                && fill_waits
                && fill_resume_candidate(&rt, input, progress_mass_target)
            {
                // A held SDK core decided nothing; the operator's Resume retries.
                Err(if fill_waits_busy {
                    ROUTER_CORE_BUSY
                } else {
                    RETIREMENT_PENDING
                }
                .into())
            } else {
                let previous_phase = rt.engine.status.phase;
                let resuming_fill = previous_phase == Phase::Paused
                    && rt.progress.current().is_some_and(|s| {
                        s.kind == crate::sequence_progress::Kind::Fill && !s.outcome.terminal()
                    });
                let mass = rt.fresh_mass(input.now_ms);
                let result = if action == Action::StartFill {
                    match rt.engine.request_fill(input, mass, progress_mass_target) {
                        Ok(gse_sequence::fill_resume::FillStart::Noop) => {
                            rt.engine.status.message = "Fill unchanged: weight is within 0.2 kg of the configured target or above it".into();
                            return true;
                        }
                        Ok(gse_sequence::fill_resume::FillStart::Started(effects)) => Ok(effects),
                        Err(error) => Err(error),
                    }
                } else {
                    rt.engine.request(action, input)
                };
                if result.is_ok() {
                    let reserved = state
                        .sequence_progress
                        .reserve(progress_admission.generation)
                        .ok()
                        .map(|key| (key, progress_admission));
                    if action == Action::StartFill {
                        rt.progress_fill_target_kg = Some(progress_mass_target);
                    }
                    rt.manual_control = false;
                    use crate::{sequence_progress::Kind, sequence_progress_projection::Cause};
                    let kind = match action {
                        Action::SelfTest => Some(Kind::ValveSelfTest),
                        Action::NitrogenTest => Some(Kind::NitrogenTest),
                        Action::StartFill if !resuming_fill => Some(Kind::Fill),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        rt.progress_start(reserved, kind, input);
                    } else {
                        rt.progress_observe(
                            input,
                            match action {
                                Action::PauseFill => Cause::PauseAccepted,
                                Action::CancelFill => Cause::CancelAccepted,
                                _ => Cause::ResumeAccepted,
                            },
                        );
                    }
                }
                if !crate::runtime_mode::is_hitl() && result.is_ok() {
                    rt.operational.running = true;
                    rt.operational.run_generation = rt.operational.saved.qualification.generation();
                    rt.operational.target_reached = None;
                    if action == Action::StartFill
                        && let Err(error) = rt.operational.begin_fill()
                    {
                        rt.operational.running = false;
                        return {
                            let effects = pause_for_failure(
                                &mut rt,
                                input,
                                &format!("Fill stage could not be saved: {error}"),
                            );
                            drop(rt);
                            apply(state, effects);
                            true
                        };
                    }
                }
                result
            }
        };
        match result {
            Ok(effects) => apply(state, effects),
            Err(err) => {
                state.gse.lock().unwrap().engine.status.message = err.clone();
                state.add_notification(err);
            }
        }
        crate::sequences::refresh_action_policy_under_dispatch(state);
        return true;
    }
    if matches!(cmd, TelemetryCommand::Abort) && active(state) {
        let effects = {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            rt.fill_trim = None;
            rt.engine.fault(now, "Operator abort")
        };
        apply(state, effects);
    } else if valve_command(cmd) {
        let mut rt = state.gse.lock().unwrap();
        rt.cancel_automation_for_manual();
    }
    false
}

async fn clear_abort(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admission_generation = capture_operator_origin(&state).unwrap_or(0);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(error) => return error,
        };
    if crate::rrls::is_rrls() {
        // RRLS has no authority of its own: ask the primary over the signed proxy.
        return crate::command_proxy::submit(
            &state,
            &principal,
            crate::web::bearer_token_from_headers(&headers),
            crate::command_proxy::Operation::Command("ClearGseAbort".into()),
        )
        .await;
    }
    if !principal.allows_command_name("ValveSelfTest") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(_claim) = claim_operator_dispatch(&state, admission_generation) else {
        return (
            StatusCode::CONFLICT,
            crate::board_recovery::coordinator::admission_closed_message(&state, "Clear GSE abort"),
        )
            .into_response();
    };
    // A held SDK core decided nothing: check and clear again, briefly.
    match clear_ground_abort_waiting_out_core(&state).await {
        Ok(()) => Json(serde_json::json!({"cleared": true})).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Recover station's RAM commit: clear the station's own Abort latch and, when
/// the station is Aborted, move it to `next` (Startup, or Idle in HITL). Only
/// bounded RAM changes under the dispatch gate and the Stop owners, the same
/// order as a local Stop's commit, so a Stop or a board Abort either lands
/// before this (and it refuses) or after it (and latches again). Nothing is
/// sent to any board here. Returns the state it left (None: only the latch
/// was cleared, the station was already in Startup or Idle).
// Safety catalog (About safety): recover-station. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn commit_station_recovery(
    state: &AppState,
    basis: StationRecoveryBasis,
    next: FlightState,
) -> Result<Option<FlightState>, &'static str> {
    let _dispatch = dispatch_gate();
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err("The ground station is shutting down.");
    }
    if state
        .operator_admission_barrier
        .load(std::sync::atomic::Ordering::Acquire)
        != 0
        || basis.generation != automatic_generation(state)
    {
        return Err("A board recovery or reset started; check the station and try again.");
    }
    if state.board_abort.abort_revision() != basis.abort_revision {
        return Err("A board reported Abort while this was being checked; recover it first.");
    }
    state
        .manual_abort_intent
        .admit_if_unchanged(basis.manual_epoch, || {
            state.deferred_abort.admit_if_no_manual_since(basis.observed_manual_epoch, || {
                let mut current = state.state.lock().unwrap();
                let previous = *current;
                let moved = match previous {
                    FlightState::Aborted => {
                        *current = next;
                        Some(previous)
                    }
                    FlightState::Startup | FlightState::Idle => None,
                    _ => return Err("The station left Aborted, Startup or Idle; check it and try again."),
                };
                state.set_abort_indicator_latched(false);
                Ok(moved)
            })
        })
        .flatten()
        .ok_or("A Stop or Abort arrived while this was being checked; the station stays aborted.")?
}

pub(crate) fn overpressure_holds_abort(state: &AppState) -> bool {
    let rt = state.gse.lock().unwrap();
    let now = rt.now();
    rt.overpressure.latched() || rt.overpressure.board_owns(now)
}

// Safety catalog (About safety): key-interlock. Keep backend/src/safety_catalog_rules.rs in step.
fn interlock(state: &AppState, policy: &ActionPolicyMsg) -> bool {
    if crate::runtime_mode::is_hitl() {
        state.hitl_button_interlock_satisfied()
    } else {
        policy.key_enabled && policy.software_buttons_enabled
    }
}

/// Up-front refusals for a Launch press: what `queue_admitted_launch_packets`
/// would refuse once the intent is saved and Launch locked. Checked before
/// anything is saved or prepared; every one is checked again at SDK admission.
pub(crate) fn launch_preflight(
    state: &AppState,
    router: &sedsnet::router::Router,
) -> Result<(), String> {
    simulated_launch_preflight(state)?;
    if !crate::ignition_pair::same_router(state, router) {
        return Err(OTHER_ROUTER_REFUSAL.into());
    }
    launch_network_time(router)
}

/// The board-state half of `with_launch_admission`, checked under the dispatch
/// gate immediately before a Launch intent is saved, for proofs that outlast
/// the save. A refusal here saves nothing and leaves Launch unlocked.
fn admit_launch_intent(state: &AppState, ticket: LaunchAdmission) -> Result<(), String> {
    let pair = crate::ignition_pair::proof_enforced(state);
    let ahead = crate::ignition_pair::LAUNCH_COMMIT_ALLOWANCE;
    state.board_abort.admit_launch_ahead(
        state,
        launch_proof_boards(state, pair),
        ticket.board_abort_revision,
        ahead,
        || (),
    )?;
    if pair {
        launch_pair_proof(state, ahead)
    } else {
        Ok(())
    }
}

pub(crate) fn queue_controller_with_launch_revision(
    state: &AppState,
    router: &sedsnet::router::Router,
    kind: sedsnet::config::DataType,
    payload: &[u8],
    launch_revision: Option<u64>,
) -> sedsnet::TelemetryResult<bool> {
    let ticket = if crate::board_abort::controller_can_launch(kind, payload) {
        let Ok(ticket) = LaunchAdmission::capture_for_launch(state, launch_revision) else {
            return Ok(false);
        };
        ticket
    } else {
        LaunchAdmission::capture(state)
    };
    let pair_command = crate::ignition_pair::packet_requires_pair(kind, payload);
    let pair_required = pair_command && crate::ignition_pair::proof_enforced(state);
    if pair_command && !crate::ignition_pair::same_router(state, router) {
        return Ok(false);
    }
    let packet = crate::telemetry_task::controller_packet(router, kind, payload)?;
    // Only the explicit hardware abort-safe directions bypass the fence.
    if abort_safe_control(kind, payload) {
        router.tx_queue(packet)?;
        // Lock-free: an OTA update of this board cancels itself.
        state.ota_interlock.note_safing(kind);
        return Ok(true);
    }
    if manual_stop_pending(state) {
        return Ok(false);
    }
    #[cfg(test)]
    nonwaiting_admission_tests::after_prepared_packet(state, &packet);
    let started = Instant::now();
    loop {
        if state.abort_indicator_latched() {
            return Ok(false);
        }
        let route_token = if pair_required {
            if !state.board_abort.ignition_pair_current() {
                state.board_abort.request_queries(
                    crate::board_abort::required_mask(state) | crate::ignition_pair::REQUIRED_MASK,
                );
                return Ok(false);
            }
            Some(
                crate::ignition_pair::capture_route_token(state)
                    .map_err(sedsnet::TelemetryError::Io)?,
            )
        } else {
            None
        };
        // An OTA update of the addressed board refuses this command; the read
        // lock is held until the packet is queued, so an update cannot begin
        // in between. Launch-capable FC commands are not valve or actuator
        // commands and never take it.
        let ota = match state.ota_interlock.admit_controller(kind) {
            Ok(admission) => admission,
            Err(reason) => {
                log::warn!("controller command refused: {reason}");
                return Ok(false);
            }
        };
        let attempt_packet = packet.clone();
        let offer = || {
            if let Some(token) = route_token {
                crate::ignition_pair::validate_route_token(state, token)
                    .map_err(sedsnet::TelemetryError::Io)?;
            }
            router.try_tx_queue(attempt_packet)
        };
        let result = if crate::board_abort::controller_can_launch(kind, payload) {
            state
                .board_abort
                .admit_launch(
                    state,
                    crate::board_abort::required_mask(state)
                        | if pair_required {
                            crate::ignition_pair::REQUIRED_MASK
                        } else {
                            0
                        },
                    ticket.board_abort_revision,
                    || with_stop_admission(state, ticket, offer),
                )
                .and_then(|v| v.map_err(|error| error.to_string()))
        } else if pair_command {
            with_stop_admission(state, ticket, || {
                state
                    .board_abort
                    .admit_ignition(ticket.board_abort_revision, pair_required, offer)
            })
            .and_then(|result| result)
            .map_err(str::to_string)
        } else {
            with_stop_admission(state, ticket, offer).map_err(|error| error.to_string())
        };
        match result {
            Ok(Err(sedsnet::TelemetryError::Io("router core busy")))
                if admission_window_elapsed(state, started)
                    < std::time::Duration::from_millis(100) =>
            {
                #[cfg(test)]
                nonwaiting_admission_tests::core_busy_refused(state);
                #[cfg(test)]
                nonwaiting_admission_tests::launch_retry_boundary(state);
                // No SDK owner exists. Sleep outside board/Stop locks and
                // retry this exact original packet/ticket, never a new intent.
                drop(ota);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(result) => {
                return result.map(|()| {
                    if kind == crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
                        crate::operator_command_resend::note_queued(router, packet.packet_id());
                    }
                    true
                });
            }
            Err(_) => return Ok(false),
        }
    }
}
