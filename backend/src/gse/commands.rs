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
pub(super) fn handle_command_inner(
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
    if overpressure::command_allowed(&state.gse.lock().unwrap(), cmd) == Some(false) {
        state.add_temporary_notification(
            "Blocked: a tank overpressure error holds dump and vent open; acknowledge it after pressure drops",
        );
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
