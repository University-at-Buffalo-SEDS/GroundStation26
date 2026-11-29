//! Launch journal, turbocharge and command gates, and operator phase commits.

use super::*;

pub(crate) const LAUNCH_LOCKED_MESSAGE: &str = "Launch is locked after the last attempt. It unlocks when every board on the network reads back healthy in Startup or Idle, or use Reset all boards.";
pub(crate) const LAUNCH_RECOVERY_UNFINISHED_MESSAGE: &str = "Launch is unavailable until the unfinished board recovery completes. Recover the listed boards or use Reset all boards.";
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
pub(crate) const TURBOCHARGE_UNFINISHED_MESSAGE: &str =
    "Turbocharge must finish or be cancelled before firing.";
/// Turbocharge is a pre-fire operation. Busy reads as unfinished so contention
/// cannot admit a fire; presentation callers use `turbocharge_active_nowait`.
pub(super) fn turbocharge_active(rt: &Runtime) -> bool {
    rt.turbocharge.is_some() || rt.engine.status.phase == Phase::Turbocharge
}
/// Waits for the GSE owner: for refusing an operator press, not presentation.
/// Run `f` with the GSE command gate held: no sequence starts meanwhile.
pub(crate) fn with_command_gate<R>(f: impl FnOnce() -> R) -> R {
    let _dispatch = dispatch_gate();
    f()
}
/// A running or paused sequence that "launch sequence only" disables, by
/// operator name. `all_engine` covers the self-test, nitrogen test and fill
/// (disabled only in HITL); Turbocharge and Auto Cold Flow always count.
pub(crate) fn running_disabled_sequence(
    state: &AppState,
    all_engine: bool,
) -> Option<&'static str> {
    let zero_then_fill = state.fill_recording.continuation.lock().unwrap().is_some();
    let rt = state.gse.lock().unwrap();
    if cold_flow::runtime_active(&rt) {
        return Some("Auto Cold Flow");
    }
    if rt.turbocharge.is_some() {
        return Some("Turbocharge");
    }
    if !all_engine {
        return None;
    }
    if rt.fill_trim.is_some() {
        return Some("The fill (final mass trim)");
    }
    if zero_then_fill {
        return Some("The fill (waiting for its automatic zero)");
    }
    if rt.engine.active() {
        return Some(match rt.progress.current().map(|s| s.kind) {
            Some(crate::sequence_progress::Kind::ValveSelfTest) => "The valve self-test",
            Some(crate::sequence_progress::Kind::NitrogenTest) => "The nitrogen test",
            Some(crate::sequence_progress::Kind::Fill) => "The fill",
            _ => "A GSE sequence",
        });
    }
    None
}
pub(crate) fn turbocharge_active_now(state: &AppState) -> bool {
    turbocharge_active(&state.gse.lock().unwrap())
}
pub(crate) fn turbocharge_active_nowait(state: &AppState) -> bool {
    state
        .gse
        .try_lock()
        .map_or(true, |rt| turbocharge_active(&rt))
}
/// Whether turbocharge is active, waiting out a GSE lock that is only busy
/// for the shared core-busy retry window. `Err` means the lock stayed busy,
/// which says nothing about turbocharge.
pub(crate) fn turbocharge_active_retrying(state: &AppState) -> Result<bool, GseBusy> {
    crate::core_busy::retry_blocking(
        || match state.gse.try_lock() {
            Ok(rt) => Ok(turbocharge_active(&rt)),
            Err(std::sync::TryLockError::Poisoned(rt)) => Ok(turbocharge_active(&rt.into_inner())),
            Err(std::sync::TryLockError::WouldBlock) => Err(GseBusy),
        },
        |_| true,
    )
}
/// The GSE runtime stayed locked by other work for the whole retry window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GseBusy;
/// Return the real effect gate ONLY after a nonwaiting clear observation.
/// Every Busy drops DISPATCH/Stop guards before bounded same-ticket retry.
/// No durable Launch inhibition is written on this preparation-only retry path.
pub(super) fn launch_preparation_gate(
    state: &AppState,
    ticket: LaunchAdmission,
    kinds: &[sedsnet::config::DataType; 4],
) -> Result<std::sync::MutexGuard<'static, ()>, String> {
    let started = Instant::now();
    let window = std::time::Duration::from_millis(100);
    let mut retried = false;
    loop {
        if retried && started.elapsed() >= window {
            return Err(
                "Launch preparation timed out waiting for SDK Core; no launch intent was saved"
                    .into(),
            );
        }
        let dispatch = dispatch_gate();
        if retried && started.elapsed() >= window {
            return Err(
                "Launch preparation timed out waiting for SDK Core; no launch intent was saved"
                    .into(),
            );
        }
        with_stop_admission(state, ticket, || ()).map_err(str::to_string)?;
        match launch_controller_delivery_state(state, kinds) {
            CurrentState::Current => return Ok(dispatch),
            CurrentState::Invalid => return Err(
                "Controller command delivery or Manual Stop is pending; launch was not dispatched"
                    .into(),
            ),
            CurrentState::PendingBusy => {
                drop(dispatch);
                retried = true;
            }
        }
        #[cfg(test)]
        nonwaiting_admission_tests::core_busy_refused(state);
        if started.elapsed() >= window {
            return Err(
                "Launch preparation timed out waiting for SDK Core; no launch intent was saved"
                    .into(),
            );
        }
        std::thread::sleep(
            std::time::Duration::from_millis(5).min(window.saturating_sub(started.elapsed())),
        );
    }
}
pub(crate) fn operator_phase_mode(state: &AppState) -> Option<(bool, u64)> {
    state
        .gse
        .try_lock()
        .ok()
        .map(|rt| (rt.ground_station_control, rt.phase_control_revision))
}
pub(crate) fn operator_phase_public_context(state: &AppState) -> Option<(bool, u64, bool)> {
    state.gse.try_lock().ok().map(|runtime| {
        (
            runtime.ground_station_control,
            runtime.phase_control_revision,
            runtime.cold_flow.is_none(),
        )
    })
}
pub(crate) fn operator_phase_runtime_available(state: &AppState) -> bool {
    operator_phase_runtime_context(state) == Some(true)
}
/// None while another owner holds the runtime.
pub(crate) fn operator_phase_runtime_context(state: &AppState) -> Option<bool> {
    state
        .gse
        .try_lock()
        .ok()
        .map(|runtime| runtime.cold_flow.is_none())
}
pub(crate) fn operator_phase_ticket(
    state: &AppState,
    token: crate::operator_queue::Token,
) -> LaunchAdmission {
    LaunchAdmission {
        board_abort_revision: state.board_abort.abort_revision(),
        generation: token.generation,
        manual_epoch: token.manual_epoch,
        observed_manual_epoch: token.observed_manual_epoch,
    }
}
/// Why an operator phase step was not admitted. `Busy` admitted nothing (a
/// held SDK core or a momentarily held phase owner), so the same step may be
/// offered again; `Refused` is final for this request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PhaseRefusal {
    Busy(String),
    Refused(String),
}
impl std::fmt::Display for PhaseRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(text) | Self::Refused(text) => f.write_str(text),
        }
    }
}
impl From<PhaseRefusal> for String {
    fn from(value: PhaseRefusal) -> Self {
        value.to_string()
    }
}
pub(crate) fn commit_operator_phase(
    state: &AppState,
    intent: &crate::operator_phase::Intent,
    prepared: &mut sedsnet::router::PreparedManagedBatch<'_>,
) -> Result<(), PhaseRefusal> {
    let refused = |text: &str| PhaseRefusal::Refused(text.into());
    let dispatch = dispatch_gate();
    if !crate::operator_phase::button_allowed(state)
        || !crate::operator_phase::controls_allowed(state)
    {
        return Err(refused(
            "Phase authority changed; request a new phase step.",
        ));
    }
    match intent.admission(state) {
        crate::operator_phase::Admission::Valid => {}
        crate::operator_phase::Admission::Busy => {
            return Err(PhaseRefusal::Busy("Phase authority check busy".into()));
        }
        crate::operator_phase::Admission::Invalid => {
            return Err(refused(
                "Phase authority changed; request a new phase step.",
            ));
        }
    }
    let (expected, target, revision, local) = intent.context();
    let target = target
        .ok_or_else(|| refused("Use the explicit Fire/Abort/reset action at this boundary."))?;
    let runtime = state
        .gse
        .try_lock()
        .map_err(|_| PhaseRefusal::Busy("Phase controller busy".into()))?;
    if !local || runtime.phase_control_revision != revision || !runtime.ground_station_control {
        return Err(refused("Phase authority changed"));
    }
    let mut current = state
        .state
        .try_lock()
        .map_err(|_| PhaseRefusal::Busy("Phase state busy".into()))?;
    if *current != expected {
        return Err(refused("Global phase changed; request a new phase step"));
    }
    let router = state
        .topology_router
        .get()
        .ok_or_else(|| refused("Phase router unavailable"))?;
    // Same Stop -> board-Abort -> SDK Core.try/Schema.try order as automatic
    // phase publication. Preparation, allocation and retirement stay outside.
    let admitted = with_stop_admission(state, intent.ticket(), || {
        state.board_abort.try_admit_automatic_prelaunch(
            intent.ticket().board_abort_revision,
            || {
                router.try_commit_network_variable_batch_unless_pending_type(
                    prepared,
                    crate::telemetry_schema::types::ABORT,
                )?;
                *current = target;
                Ok::<(), sedsnet::router::TryManagedBatchError>(())
            },
        )
    });
    drop(current);
    drop(runtime);
    drop(dispatch);
    match admitted
        .map_err(refused)?
        .map_err(|_| refused("Stop or board context changed"))?
    {
        Ok(()) => Ok(()),
        Err(
            error @ (sedsnet::router::TryManagedBatchError::CoreBusy
            | sedsnet::router::TryManagedBatchError::SchemaBusy),
        ) => Err(PhaseRefusal::Busy(format!(
            "Phase update was not admitted: {error:?}"
        ))),
        Err(error) => Err(refused(&format!(
            "Phase update was not admitted: {error:?}"
        ))),
    }
}
