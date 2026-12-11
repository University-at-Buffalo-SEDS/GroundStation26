//! Fill activity, automatic generations and operator command records.

use super::*;

/// Lock-free producer snapshot: sequence producers may hold their own mutex.
/// Only a verified explicit Startup reset may advance this value.
/// Nonwaiting mission-phase probe: whether fill work is running or propellant
/// is loaded. Covers the nitrogen test (including its passed pressure hold),
/// fill and pause, turbocharge and cold flow holds. `None` when the GSE owner
/// is busy; the caller keeps its last observation.
pub(crate) fn mission_fill_activity(state: &AppState) -> Option<bool> {
    let rt = state.gse.try_lock().ok()?;
    Some(runtime_fill_activity(&rt))
}
pub(super) fn runtime_fill_activity(rt: &Runtime) -> bool {
    let engine = matches!(
        rt.engine.status.phase,
        Phase::NitrogenSetup
            | Phase::Raising
            | Phase::Settling
            | Phase::Holding
            | Phase::Dumping
            | Phase::Passed
            | Phase::FillSetup
            | Phase::Filling
            | Phase::PauseSetup
            | Phase::Paused
            | Phase::Turbocharge
    );
    let loaded = !crate::runtime_mode::is_hitl()
        && matches!(
            rt.operational.saved.qualification.stage(),
            gse_sequence::qualification::MissionStage::Fill
                | gse_sequence::qualification::MissionStage::Armed
        );
    engine || loaded || rt.turbocharge.is_some() || cold_flow::runtime_active(rt)
}
pub(crate) fn automatic_generation(state: &AppState) -> u64 {
    state
        .automatic_generation
        .load(std::sync::atomic::Ordering::Acquire)
}
/// Calibration publication is bounded SDK admission, never calibration file IO.
pub(crate) fn sync_calibration_after_automatic_zero(
    state: &AppState,
    generation: u64,
    calibration: &crate::loadcell::LoadcellCalibrationFile,
) -> Result<(), String> {
    let _dispatch = dispatch_gate();
    let Some(_claim) = claim_operator_dispatch_under_gate(state, generation) else {
        return Err("Automatic zero cancelled by closed admission".into());
    };
    if matches!(generation, 0 | u64::MAX)
        || generation != automatic_generation(state)
        || manual_stop_pending(state)
    {
        return Err("Automatic zero cancelled by reset/manual Stop".into());
    }
    if let Some(router) = state.topology_router.get() {
        crate::network_variables::set_daq_calibration(router, calibration)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
/// The final check of an automatic abort that is already claimed, and its
/// transmission. Waits for no disk and no lock held across one.
pub(crate) fn queue_automatic_abort_for_generation(
    state: &Arc<AppState>,
    router: &Arc<sedsnet::router::Router>,
    generation: u64,
    reason: &str,
) -> sedsnet::TelemetryResult<bool> {
    let Some(_claim) = claim_abort_dispatch(state, generation) else {
        return Ok(false);
    };
    if !automatic_abort_allowed(state) {
        return Ok(false);
    }
    crate::telemetry_task::queue_automatic_abort_packet(
        router,
        reason,
        crate::abort_retirement::AbortCause::Unknown(reason.to_string()),
    )?;
    if let Err(error) = crate::telemetry_task::dispatch_abort_tx(router) {
        log::error!("failed to flush automatic abort: {error:?}");
    }
    Ok(true)
}
/// Admission bookkeeping shares the epoch gate with reset publication. A reset
/// coordinator must clear ordinary dedup state under this SAME gate before
/// reopening admission, so an older request cannot repopulate the new epoch.
/// Authenticate and check command permissions first; manual Stop uses its
/// independent retained-intent path before ordinary admission.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OperatorCommandAdmission {
    Stale,
    Duplicate,
    Fresh,
}
#[cfg(test)]
pub(crate) fn record_operator_command(
    state: &AppState,
    generation: u64,
    command: &TelemetryCommand,
    now_ms: u64,
    duplicate_window_ms: u64,
) -> OperatorCommandAdmission {
    record_operator_command_with_launch_origin(
        state,
        generation,
        command,
        now_ms,
        duplicate_window_ms,
        None,
    )
    .unwrap_or(OperatorCommandAdmission::Stale)
}
/// A new validated launch revision retires only launch dedup keys. Keep the
/// board gate through this RAM-only update so Abort cannot race bookkeeping.
#[cfg(test)]
pub(crate) fn record_operator_command_with_launch_origin(
    state: &AppState,
    generation: u64,
    command: &TelemetryCommand,
    now_ms: u64,
    duplicate_window_ms: u64,
    launch_revision: Option<u64>,
) -> Result<OperatorCommandAdmission, String> {
    record_operator_command_with_recovery_origin(
        state,
        generation,
        command,
        now_ms,
        duplicate_window_ms,
        launch_revision,
        &mut None,
    )
}
#[cfg(test)]
pub(crate) fn record_operator_command_with_recovery_origin(
    state: &AppState,
    generation: u64,
    command: &TelemetryCommand,
    now_ms: u64,
    duplicate_window_ms: u64,
    launch_revision: Option<u64>,
    recovery_origin: &mut Option<crate::operator_queue::manual_origin::Origin>,
) -> Result<OperatorCommandAdmission, String> {
    record_operator_command_with_recovery_origin_diagnostic(
        state,
        generation,
        command,
        now_ms,
        duplicate_window_ms,
        launch_revision,
        RecoveryAdmissionDiagnostic {
            origin: recovery_origin,
            rejection: &mut None,
        },
    )
}
/// Borrow the original recovery claim and its rejection output together;
/// neither field captures a replacement command origin.
pub(crate) struct RecoveryAdmissionDiagnostic<'a> {
    pub origin: &'a mut Option<crate::operator_queue::manual_origin::Origin>,
    pub rejection: &'a mut Option<crate::operator_queue::manual_origin::Rejection>,
}
pub(crate) fn record_operator_command_with_recovery_origin_diagnostic(
    state: &AppState,
    generation: u64,
    command: &TelemetryCommand,
    now_ms: u64,
    duplicate_window_ms: u64,
    launch_revision: Option<u64>,
    diagnostic: RecoveryAdmissionDiagnostic<'_>,
) -> Result<OperatorCommandAdmission, String> {
    let RecoveryAdmissionDiagnostic {
        origin: recovery_origin,
        rejection,
    } = diagnostic;
    let _dispatch = dispatch_gate();
    // A second copy must not spend a relief epoch then disappear as Duplicate:
    // that would invalidate the only queued real command. Check duplicates
    // under the same owner/generation/Stop/deadline context, without mutation.
    if generation == automatic_generation(state)
        && recovery_origin
            .as_ref()
            .is_some_and(|origin| origin.same_command_context(state, command))
        && state.software_command_is_duplicate(command, now_ms, duplicate_window_ms)
    {
        return Ok(OperatorCommandAdmission::Duplicate);
    }
    let recovery_current = recovery_origin
        .as_ref()
        .is_some_and(|origin| origin.admits(state, command));
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
        || generation != automatic_generation(state)
        || (state
            .operator_admission_barrier
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
            && !recovery_current)
    {
        use crate::operator_queue::manual_origin::Rejection;
        *rejection = Some(
            if state
                .shutdown_requested
                .load(std::sync::atomic::Ordering::Acquire)
            {
                Rejection::Shutdown
            } else if generation == 0 {
                Rejection::MissingOrigin
            } else if generation != automatic_generation(state) {
                Rejection::ResetChanged
            } else {
                recovery_origin
                    .as_ref()
                    .map_or(Rejection::MissingOrigin, |origin| origin.rejection(state))
            },
        );
        return Ok(OperatorCommandAdmission::Stale);
    }
    if let Some(origin) = recovery_origin.as_mut()
        && (!recovery_current || !origin.admit(state))
    {
        *rejection = Some(origin.rejection(state));
        return Ok(OperatorCommandAdmission::Stale);
    }
    let record = || {
        if state.record_software_command_if_fresh(command, now_ms, duplicate_window_ms) {
            OperatorCommandAdmission::Fresh
        } else {
            OperatorCommandAdmission::Duplicate
        }
    };
    if crate::operator_phase::is_local(command)
        || !crate::board_abort::launch_command(crate::sequences::command_name(command))
    {
        return Ok(record());
    }
    let revision = crate::board_abort::validate_launch_revision(state, launch_revision)?;
    state.board_abort.admit_launch(
        state,
        crate::board_abort::required_mask(state),
        revision,
        || {
            if state
                .launch_dedup_revision
                .load(std::sync::atomic::Ordering::Acquire)
                != revision
            {
                let mut history = state.last_command_ms.lock().unwrap();
                for name in [
                    "Launch",
                    "GroundStationLaunch",
                    "AdvanceFlightState",
                    "RewindFlightState",
                ] {
                    history.remove(&format!("dedup:{name}"));
                }
                state
                    .launch_dedup_revision
                    .store(revision, std::sync::atomic::Ordering::Release);
            }
            record()
        },
    )
}
