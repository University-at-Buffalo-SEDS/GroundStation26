//! Operator command handling and fill recording classification.

use super::*;

pub fn handle_command(state: &Arc<AppState>, cmd: &TelemetryCommand) -> bool {
    handle_command_with_motion_origin(state, cmd, None)
}
pub(crate) fn handle_command_with_motion_origin(
    state: &Arc<AppState>,
    cmd: &TelemetryCommand,
    plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
) -> bool {
    handle_command_with_origins(state, cmd, plumbing_origin, None)
}
pub(crate) fn handle_command_with_origins(
    state: &Arc<AppState>,
    cmd: &TelemetryCommand,
    plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
    launch_revision: Option<u64>,
) -> bool {
    let automatic_observation = crate::automatic_flight_state::Observation::begin(state);
    if cold_flow::active(state)
        && matches!(
            cmd,
            TelemetryCommand::CancelFill | TelemetryCommand::PauseFill
        )
    {
        cold_flow::cancel_or_park_current(state, matches!(cmd, TelemetryCommand::PauseFill));
        return true;
    }
    let handled = {
        let _dispatch = dispatch_gate();
        handle_command_inner(state, cmd, plumbing_origin, launch_revision)
    };
    if let Some(observation) = automatic_observation.as_ref() {
        crate::sequences::refresh_action_policy_with_observation(state, observation);
    } else {
        crate::sequences::refresh_action_policy_projection(state);
    }
    flush_effects(state);
    progress::flush(state);
    handled
}
pub(super) fn flush_effects(state: &Arc<AppState>) {
    if !std::mem::take(&mut state.gse.lock().unwrap().effects_queued) {
        return;
    }
    if let Some(router) = state.topology_router.get() {
        crate::telemetry_task::flush_command_tx(router, "GSE sequence");
    }
}
/// Pure classification before recording I/O. No run, tare, progress or valve
/// state is changed. The same classification is checked again after the await.
pub(crate) fn classify_fill_for_recording(
    state: &AppState,
    origin: &crate::fill_recording::Origin,
) -> Result<crate::fill_recording::Disposition, crate::fill_recording::Error> {
    let _dispatch = dispatch_gate();
    classify_fill_for_recording_under_gate(state, origin, true)
}
pub(super) fn classify_fill_for_recording_under_gate(
    state: &AppState,
    origin: &crate::fill_recording::Origin,
    preparation: bool,
) -> Result<crate::fill_recording::Disposition, crate::fill_recording::Error> {
    use crate::fill_recording::{Disposition, Error};
    origin.live()?;
    if preparation {
        origin.remaining()?;
    }
    if state
        .operator_admission_barrier
        .load(std::sync::atomic::Ordering::Acquire)
        != 0
        || with_stop_admission(state, origin.ticket(), || ()).is_err()
    {
        return Err(Error::Stale);
    }
    match manual_stop_state(state) {
        CurrentState::Current => {}
        CurrentState::PendingBusy => return Err(Error::PendingBusy),
        CurrentState::Invalid => return Err(Error::Stale),
    }
    if cold_flow::active(state) {
        return Err(Error::Busy);
    }
    let is_prelaunch = prelaunch(state);
    let policy = state.action_policy_snapshot();
    let targets = state.fill_targets_snapshot().nitrous;
    let zero_pending = {
        let zero = state.auto_zero.lock().unwrap();
        zero.fill_capture_pending()
    };
    let rt = state.gse.lock().unwrap();
    let input = rt.input(is_prelaunch, interlock(state, &policy));
    if !input.prelaunch || !input.interlock {
        return Err(Error::Stale);
    }
    if matches!(rt.engine.status.phase, Phase::FillSetup | Phase::Filling) || zero_pending {
        return Ok(Disposition::AlreadyFilling);
    }
    if !crate::runtime_mode::is_hitl() && !operational_action_allowed(&rt, Action::StartFill) {
        return Err(Error::Stale);
    }
    if rt.ground_station_control
        && rt.valve_pressure.is_some_and(|p| {
            p.value >= targets.target_pressure_psi
                && p.at_ms <= input.now_ms
                && input.now_ms - p.at_ms <= 2000
        })
    {
        return Err(Error::Stale);
    }
    match rt
        .engine
        .fill_resume_required(input, rt.fresh_mass(input.now_ms), targets.target_mass_kg)
    {
        Ok(false) => Ok(Disposition::FullNoop),
        Ok(true) => Ok(Disposition::MayStart),
        Err(reason) => Err(Error::Validation(reason)),
    }
}
/// This helper admits only the first bounded step, then the existing zero
/// controller owns its unchanged capture deadline. No hot lock spans begin().
pub(crate) fn apply_recorded_fill(
    state: &Arc<AppState>,
    prepared: std::sync::Arc<crate::fill_recording::Prepared>,
) -> Result<(), crate::fill_recording::Error> {
    use crate::fill_recording::{Disposition, Error};
    {
        let _dispatch = dispatch_gate();
        let now = classify_fill_for_recording_under_gate(state, &prepared.origin, true)?;
        if !state.fill_recording.current(&prepared.receipt) {
            return Err(Error::Unavailable);
        }
        if prepared.initial == Disposition::FullNoop && now != Disposition::FullNoop {
            return Err(Error::Stale);
        }
        if prepared.initial == Disposition::AlreadyFilling || now == Disposition::AlreadyFilling {
            return Ok(());
        }
        if now == Disposition::FullNoop {
            state.gse.lock().unwrap().engine.status.message =
                "Fill unchanged: weight is within 0.2 kg of the configured target or above it"
                    .into();
            return Ok(());
        }
        *state.fill_recording.continuation.lock().unwrap() = Some(prepared.clone());
    }
    if !state.fill_recording.current(&prepared.receipt) {
        return Err(Error::Stale);
    }
    match prepared.origin.ram_current(state) {
        CurrentState::Current => {}
        CurrentState::PendingBusy => return Err(Error::PendingBusy),
        CurrentState::Invalid => return Err(Error::Stale),
    }
    let cmd = TelemetryCommand::StartFill;
    state.record_command_accepted(&cmd, crate::telemetry_task::get_current_timestamp_ms());
    state.auto_zero.lock().unwrap().cancel_for_command(&cmd);
    if crate::auto_zero::before_fill(state, &cmd) {
        return Ok(());
    }
    {
        let _dispatch = dispatch_gate();
        let now = classify_fill_for_recording_under_gate(state, &prepared.origin, true)?;
        if !state.fill_recording.current(&prepared.receipt) {
            return Err(Error::Unavailable);
        }
        if now == Disposition::FullNoop {
            state.fill_recording.continuation.lock().unwrap().take();
            return Ok(());
        }
        if now != Disposition::MayStart {
            return Err(Error::Stale);
        }
        // A held SDK core decided nothing about earlier commands' retirement;
        // the recorded Fill owner retries instead of the engine refusing it.
        if fill_resume_retirement(state).is_err() {
            return Err(Error::PendingBusy);
        }
        // A Launch may have been pressed while the fill was prepared: during
        // the launch no fill starts (launch_lock).
        #[cfg(test)]
        crate::fill_recording::tests::before_fill_lock_check(state);
        if crate::launch_lock::refusal(state, "StartFill").is_some() {
            state.fill_recording.continuation.lock().unwrap().take();
            return Err(Error::Locked);
        }
        handle_command_inner(state, &cmd, None, None);
        state.fill_recording.continuation.lock().unwrap().take();
    }
    flush_effects(state);
    progress::flush(state);
    Ok(())
}
/// Consume only an already-safe, explicit no-op before unrelated capture cancellation.
/// The existing dispatch claim remains owned by the caller; no effects or progress start.
pub(crate) fn consume_fill_noop(state: &Arc<AppState>, cmd: &TelemetryCommand) -> bool {
    if !matches!(cmd, TelemetryCommand::StartFill) {
        return false;
    }
    let _dispatch = dispatch_gate();
    if cold_flow::active(state) {
        return false;
    }
    let is_prelaunch = prelaunch(state);
    let policy = state.action_policy_snapshot();
    let targets = state.fill_targets_snapshot().nitrous;
    let mut rt = state.gse.lock().unwrap();
    if !crate::runtime_mode::is_hitl() && !operational_action_allowed(&rt, Action::StartFill) {
        return false;
    }
    let input = rt.input(is_prelaunch, interlock(state, &policy));
    if rt.ground_station_control
        && rt.valve_pressure.is_some_and(|p| {
            p.value >= targets.target_pressure_psi
                && p.at_ms <= input.now_ms
                && input.now_ms - p.at_ms <= 2000
        })
    {
        return false;
    }
    if !matches!(
        rt.engine
            .fill_resume_required(input, rt.fresh_mass(input.now_ms), targets.target_mass_kg),
        Ok(false)
    ) {
        return false;
    }
    rt.engine.status.message =
        "Fill unchanged: weight is within 0.2 kg of the configured target or above it".into();
    true
}
