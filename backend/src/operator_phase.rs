//! Original, non-serializable operator phase intent. Local metadata is not Fire.
use crate::{
    state::AppState,
    types::{FlightState, TelemetryCommand},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const ORDER: [FlightState; 7] = [
    FlightState::Startup,
    FlightState::Idle,
    FlightState::PreFill,
    FlightState::FillTest,
    FlightState::NitrogenFill,
    FlightState::NitrousFill,
    FlightState::Armed,
];
#[derive(Debug, Clone)]
pub(crate) struct Intent {
    token: crate::operator_queue::Token,
    ticket: crate::gse::LaunchAdmission,
    expected: FlightState,
    target: Option<FlightState>,
    revision: u64,
    local: bool,
    forward: bool,
    captured: Instant,
}
impl Intent {
    pub(crate) fn name(&self) -> &'static str {
        if self.forward {
            "AdvanceFlightState"
        } else {
            "RewindFlightState"
        }
    }
    pub(crate) fn local(&self) -> bool {
        self.local
    }
    pub(crate) fn ticket(&self) -> crate::gse::LaunchAdmission {
        self.ticket
    }
    pub(crate) fn context(&self) -> (FlightState, Option<FlightState>, u64, bool) {
        (self.expected, self.target, self.revision, self.local)
    }
    /// Bind this immutable request to its own admitted manual receipt. Only
    /// the relief fence advances; deadline, requested phase and Stop stay sealed.
    pub(crate) fn bind_manual_claim(
        &mut self,
        state: &AppState,
        origin: &crate::operator_queue::manual_origin::Origin,
    ) -> bool {
        let Some(successor) = origin.phase_successor(state, self.token) else {
            return false;
        };
        self.token.relief_epoch = successor;
        true
    }
    pub(crate) fn validate(&self, state: &AppState) -> bool {
        self.admission(state) == Admission::Valid
    }
    /// `Busy` only when a momentarily held owner (the GSE runtime, or the SDK
    /// core read for a pending Stop) kept the check from finishing; every
    /// condition it did read still held.
    pub(crate) fn admission(&self, state: &AppState) -> Admission {
        if !(self.revision != u64::MAX
            && self.captured.elapsed() <= Duration::from_secs(5)
            && self.token.generation == crate::gse::automatic_generation(state)
            && self.token.manual_epoch == state.manual_abort_intent.epoch()
            && self.token.observed_manual_epoch == state.deferred_abort.manual_epoch()
            && self.token.relief_epoch == state.operator_queue.relief_epoch())
        {
            return Admission::Invalid;
        }
        match crate::gse::operator_phase_mode(state) {
            None => return Admission::Busy,
            Some((enabled, revision)) if enabled != self.local || revision != self.revision => {
                return Admission::Invalid;
            }
            Some(_) => {}
        }
        if state.local_flight_state_snapshot() != self.expected {
            return Admission::Invalid;
        }
        if !self.local {
            return Admission::Valid;
        }
        if self.target.is_none() {
            return Admission::Invalid;
        }
        local_admission(state)
    }
    pub(crate) fn original_command(&self) -> TelemetryCommand {
        if self.forward {
            TelemetryCommand::AdvanceFlightState
        } else {
            TelemetryCommand::RewindFlightState
        }
    }
}
pub(crate) fn local_mode(state: &AppState) -> bool {
    crate::runtime_mode::is_hitl()
        && !crate::rrls::is_rrls()
        && state
            .phase_control_selected
            .load(std::sync::atomic::Ordering::Acquire)
}

fn adjacent(current: FlightState, forward: bool) -> Option<FlightState> {
    let at = ORDER.iter().position(|s| *s == current)?;
    if forward {
        ORDER.get(at + 1).copied()
    } else {
        at.checked_sub(1).and_then(|at| ORDER.get(at).copied())
    }
}
/// A busy mode owner is uncertainty, never authority for a delayed FC phase.
pub(crate) fn fc_prelaunch_is_raw(state: &AppState) -> bool {
    local_mode(state)
}

/// Outcome of a phase admission check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Valid,
    Busy,
    Invalid,
}
pub(crate) fn local_allowed(state: &AppState) -> bool {
    local_admission(state) == Admission::Valid
}
fn local_admission(state: &AppState) -> Admission {
    if !local_mode(state)
        || state
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        || state.abort_indicator_latched()
        || crate::igt::phase_step_refusal(state).is_some()
    {
        return Admission::Invalid;
    }
    match crate::gse::manual_stop_state(state) {
        crate::gse::CurrentState::Current => {}
        crate::gse::CurrentState::PendingBusy => return Admission::Busy,
        crate::gse::CurrentState::Invalid => return Admission::Invalid,
    }
    if state.board_abort.masks().0 != 0 {
        return Admission::Invalid;
    }
    match crate::gse::operator_phase_runtime_context(state) {
        None => Admission::Busy,
        Some(true) => Admission::Valid,
        Some(false) => Admission::Invalid,
    }
}
/// Plain-language reason a phase step is refused, checked in admission order.
pub(crate) fn refusal_reason(state: &AppState, forward: bool) -> String {
    if !local_mode(state) {
        return "Phase steps need HITL local phase control selected on the primary station.".into();
    }
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return "The station is shutting down.".into();
    }
    if let Some(reason) = crate::igt::phase_step_refusal(state) {
        return reason;
    }
    if state.abort_indicator_latched() {
        return "An Abort indicator is latched. Use Reset all boards first.".into();
    }
    if crate::gse::manual_stop_state(state) != crate::gse::CurrentState::Current {
        return "A manual Stop is not yet confirmed by the boards.".into();
    }
    if state.board_abort.masks().0 != 0 {
        return "A board reports Abort. Recover it or use Reset all boards first.".into();
    }
    if !crate::gse::operator_phase_runtime_available(state) {
        return "Cold flow is running or the GSE runtime is busy; try again.".into();
    }
    if !button_allowed(state) {
        return "The HITL button interlock is not satisfied.".into();
    }
    if !controls_allowed(state) {
        return "GroundStation key or software controls are disabled (or the policy was updating); try again.".into();
    }
    if adjacent(state.local_flight_state_snapshot(), forward).is_none() {
        return if forward {
            "There is no later flight state to advance to.".into()
        } else {
            "There is no earlier flight state to rewind to.".into()
        };
    }
    "The request expired or the flight state changed before it was sent. Press it again.".into()
}
pub(crate) fn enabled_for_name(state: &AppState, name: &str) -> Option<bool> {
    if !local_mode(state) {
        return None;
    }
    let forward = match name {
        "AdvanceFlightState" => true,
        "RewindFlightState" => false,
        _ => return None,
    };
    Some(
        local_allowed(state)
            && button_allowed(state)
            && controls_allowed(state)
            && adjacent(state.local_flight_state_snapshot(), forward).is_some(),
    )
}
pub(crate) fn is_local(command: &TelemetryCommand) -> bool {
    matches!(command,TelemetryCommand::OperatorPhase{intent} if intent.local())
}
pub(crate) fn seal(state: &AppState, command: TelemetryCommand) -> TelemetryCommand {
    match try_seal(state, command) {
        Ok(command) => command,
        Err(command) => seal_with(state, command, None),
    }
}
/// How often, and how far apart, `seal_waiting` asks again while the phase
/// owners are held.
const SEAL_ATTEMPTS: u32 = 5;
const SEAL_RETRY: Duration = Duration::from_millis(20);
/// `seal` for a press: while another owner momentarily holds the flight
/// state or the GSE runtime, ask again (up to 100 ms) instead of sealing the
/// press against a placeholder. A placeholder (revision u64::MAX, or Aborted
/// for the phase) can never validate, so the press was refused as "expired
/// or the flight state changed" although nothing had changed (native
/// rrls_relay: 2 of 13 State +1 presses in relay, 1 s after the previous step).
pub(crate) async fn seal_waiting(
    state: &AppState,
    mut command: TelemetryCommand,
) -> TelemetryCommand {
    for _ in 1..SEAL_ATTEMPTS {
        match try_seal(state, command) {
            Ok(sealed) => return sealed,
            Err(unsealed) => command = unsealed,
        }
        tokio::time::sleep(SEAL_RETRY).await;
    }
    seal(state, command)
}
/// `seal`, or the command back unsealed when a phase owner is held now.
fn try_seal(
    state: &AppState,
    command: TelemetryCommand,
) -> Result<TelemetryCommand, TelemetryCommand> {
    if !(crate::runtime_mode::is_hitl()
        && matches!(
            command,
            TelemetryCommand::AdvanceFlightState | TelemetryCommand::RewindFlightState
        )
        && !crate::rrls::is_rrls())
    {
        return Ok(seal_with(state, command, None));
    }
    let Some(mode) = crate::gse::operator_phase_mode(state) else {
        return Err(command);
    };
    let Ok(expected) = state.state.try_lock().map(|value| *value) else {
        return Err(command);
    };
    Ok(seal_with(state, command, Some((mode, expected))))
}
/// `captured`: the phase mode and flight state read at the press, or None to
/// read them now (a held owner leaves a placeholder that never validates).
fn seal_with(
    state: &AppState,
    command: TelemetryCommand,
    captured: Option<((bool, u64), FlightState)>,
) -> TelemetryCommand {
    if crate::runtime_mode::is_hitl() {
        let forward = match command {
            TelemetryCommand::AdvanceFlightState => true,
            TelemetryCommand::RewindFlightState => false,
            _ => return command,
        };
        if crate::rrls::is_rrls() {
            return command;
        }
        let ((local, revision), expected) = captured.unwrap_or_else(|| {
            (
                crate::gse::operator_phase_mode(state).unwrap_or((true, u64::MAX)),
                state
                    .state
                    .try_lock()
                    .ok()
                    .map(|value| *value)
                    .unwrap_or(FlightState::Aborted),
            )
        });
        let token = crate::operator_queue::Token::capture(state, 0);
        TelemetryCommand::OperatorPhase {
            intent: Intent {
                ticket: crate::gse::operator_phase_ticket(state, token),
                token,
                expected,
                target: adjacent(expected, forward),
                revision,
                local,
                forward,
                captured: Instant::now(),
            },
        }
    } else {
        command
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PublicBinding {
    phase: FlightState,
    revision: u64,
    generation: u64,
    manual: u64,
    observed: u64,
    board_revision: u64,
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct PublicSnapshot {
    binding: PublicBinding,
    mask: u8,
}
pub(crate) fn project(state: &AppState, policy: &mut crate::sequences::ActionPolicyMsg) {
    policy.local_phase_controls = local_mode(state);
    policy.local_phase_controls_reason = None;
    if !policy.local_phase_controls {
        *state.phase_control_public.lock().unwrap() = None;
        return;
    }
    let phase = state.local_flight_state_snapshot();
    let binding = PublicBinding {
        phase,
        revision: state
            .phase_control_revision
            .load(std::sync::atomic::Ordering::Acquire),
        generation: crate::gse::automatic_generation(state),
        manual: state.manual_abort_intent.epoch(),
        observed: state.deferred_abort.manual_epoch(),
        board_revision: state.board_abort.abort_revision(),
    };
    let stop = crate::gse::manual_stop_state(state);
    let runtime = crate::gse::operator_phase_public_context(state);
    // Say why stepping is held, in the order an operator can fix it. An
    // aborted board blocks it only while present and part of this mode (as
    // for Launch): a powered-off AV bay must not lock HITL phase control.
    let reason: Option<String> = if let Some(reason) = crate::igt::phase_step_refusal(state) {
        Some(reason)
    } else if !policy.key_enabled {
        Some("GroundStation key control is disabled.".into())
    } else if !policy.software_buttons_enabled {
        Some("Software controls are disabled by GroundStation.".into())
    } else if !button_allowed(state) {
        Some("Enable the HITL button interlock to step the flight state.".into())
    } else if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        Some("The ground station is shutting down.".into())
    } else if state.abort_indicator_latched() {
        Some("The station Abort is latched; clear it before stepping the flight state.".into())
    } else if state.board_abort.launch_abort_mask(state) != 0 {
        Some(format!(
            "{} report Abort; recover them before stepping the flight state.",
            crate::board_abort::board_names(state.board_abort.launch_abort_mask(state))
        ))
    } else if binding.revision == u64::MAX
        || binding.manual == u64::MAX
        || binding.observed == u64::MAX
    {
        Some("Phase control state is exhausted; restart the ground station.".into())
    } else if matches!(stop, crate::gse::CurrentState::Invalid) {
        Some("A Stop or Abort is still being delivered to the boards.".into())
    } else if runtime.is_some_and(|(selected, _, _)| !selected) {
        Some("Select Ground station control to step the flight state.".into())
    } else if runtime.is_some_and(|(_, revision, idle)| revision != binding.revision || !idle) {
        Some("A GSE sequence is running; stop it before stepping the flight state.".into())
    } else {
        None
    };
    let deny = reason.is_some();
    policy.local_phase_controls_reason = reason;
    let cached = *state.phase_control_public.lock().unwrap();
    let mask = if deny {
        0
    } else if runtime == Some((true, binding.revision, true))
        && matches!(stop, crate::gse::CurrentState::Current)
    {
        u8::from(adjacent(phase, false).is_some())
            | (u8::from(adjacent(phase, true).is_some()) << 1)
    } else {
        cached
            .filter(|value| value.binding == binding)
            .map_or(0, |value| value.mask)
    };
    *state.phase_control_public.lock().unwrap() = Some(PublicSnapshot { binding, mask });
    for control in &mut policy.controls {
        let bit = match control.cmd.as_str() {
            "RewindFlightState" => 1,
            "AdvanceFlightState" => 2,
            _ => continue,
        };
        control.enabled = mask & bit != 0;
        control.blink = crate::sequences::BlinkMode::None;
        if !control.enabled && !deny {
            control.disabled_reason = ladder_reason(state, phase, bit == 2);
        }
    }
}
/// Why HITL "Reset flight state to Idle" must wait: the FC reports a phase
/// past Startup. Resetting only the station would split it from the FC;
/// Reset all boards resets both (CONTRACT.md "Reset protocol").
pub(crate) fn reset_flight_state_block_reason(state: &AppState) -> Option<String> {
    if let Some(fc) = state.fc_phase.snapshot().map(|seen| seen.phase)
        && fc != FlightState::Startup
    {
        return Some(format!(
            "FC is in {}; use Reset all boards, which resets the FC too.",
            crate::mission_phase::detailed_label(fc)
        ));
    }
    // Test fire has no FC: the AB/VB launch latch is what outlives a Launch.
    // Resetting the station alone would show Idle while they stay in Launch
    // and refuse every valve command.
    let latched = crate::board_recovery::latched_launch_boards(state);
    (!latched.is_empty()).then(|| format!(
        "{} still {} Launch and keep{} the launch latch until a verified board reset; use Reset all boards.",
        latched.join(" and "),
        if latched.len() == 1 { "reports" } else { "report" },
        if latched.len() == 1 { "s" } else { "" }))
}
pub(crate) fn project_reset_flight_state(
    state: &AppState,
    policy: &mut crate::sequences::ActionPolicyMsg,
) {
    if !crate::runtime_mode::is_hitl() {
        return;
    }
    let Some(reason) = reset_flight_state_block_reason(state) else {
        return;
    };
    for control in policy
        .controls
        .iter_mut()
        .filter(|c| c.cmd == "ResetFlightState")
    {
        control.enabled = false;
        control.blink = crate::sequences::BlinkMode::None;
        control.disabled_reason = Some(reason.clone());
    }
}
/// Why State +1/-1 cannot step from `phase`: outside the prelaunch ladder, or
/// at one of its ends. Other refusals carry the policy-wide reason.
fn ladder_reason(state: &AppState, phase: FlightState, forward: bool) -> Option<String> {
    if !ORDER.contains(&phase) {
        let shown = state
            .fc_phase
            .snapshot()
            .map(|seen| seen.phase)
            .filter(|fc| {
                phase.is_in_flight()
                    || matches!(phase, FlightState::Landed) && fc.network() == phase.network()
            })
            .unwrap_or(phase);
        return Some(format!(
            "State step only works in the prelaunch ladder (Startup to Armed); FC is in {}. Use Reset flight state to Idle, or Reset FC to Startup.",
            crate::mission_phase::detailed_label(shown)
        ));
    }
    match (phase, forward) {
        (FlightState::Armed, true) => {
            Some("Armed is the last prelaunch step; use Fire to launch.".into())
        }
        (FlightState::Startup, false) => Some("Startup is the first prelaunch step.".into()),
        _ => None,
    }
}

/// One attempt. A `Busy` refusal admitted nothing; see [`apply`].
pub(crate) fn apply_once(
    state: &Arc<AppState>,
    intent: &Intent,
) -> Result<(), crate::gse::PhaseRefusal> {
    use crate::gse::PhaseRefusal::{Busy, Refused};
    let expired = "Phase request changed or expired; choose a new phase action.";
    if !intent.local() || !button_allowed(state) || !controls_allowed(state) {
        return Err(Refused(expired.into()));
    }
    match intent.admission(state) {
        Admission::Valid => {}
        Admission::Busy => return Err(Busy(expired.into())),
        Admission::Invalid => return Err(Refused(expired.into())),
    }
    let target = intent.target.ok_or_else(|| {
        Refused("Use explicit Fire, Abort or verified reset at this phase boundary.".into())
    })?;
    let router = state
        .topology_router
        .get()
        .ok_or_else(|| Refused("Phase router unavailable".into()))?;
    let packet = crate::network_variables::operator_phase_packet(router, target as u8)
        .map_err(|e| Refused(e.to_string()))?;
    let mut prepared = router
        .prepare_network_variable_batch(
            vec![packet],
            crate::network_variables::automatic_idle_batch_limits(),
        )
        .map_err(|error| {
            Refused(format!(
                "Phase update could not be prepared: {:?}",
                error.error
            ))
        })?;
    crate::gse::commit_operator_phase(state, intent, &mut prepared)?;
    state.publish_operator_phase_observation();
    Ok(())
}
/// The operator's phase step. A refusal only because the SDK core (or the
/// phase owner) was momentarily held admitted nothing, so the same validated
/// intent is offered again within the shared window, every guard released
/// between attempts; any other refusal returns at once.
pub(crate) async fn apply(state: &Arc<AppState>, intent: &Intent) -> Result<(), String> {
    crate::core_busy::retry(
        || apply_once(state, intent),
        |error| matches!(error, crate::gse::PhaseRefusal::Busy(_)),
    )
    .await
    .map_err(String::from)
}

pub(crate) fn controls_allowed(state: &AppState) -> bool {
    state
        .action_policy
        .try_lock()
        .ok()
        .is_some_and(|policy| policy.key_enabled && policy.software_buttons_enabled)
}
pub(crate) fn button_allowed(state: &AppState) -> bool {
    if crate::runtime_mode::is_hitl() {
        state.hitl_button_interlock_satisfied()
    } else {
        false
    }
}

#[cfg(test)]
mod tests;
