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
mod tests {
    use super::*;
    fn intent(state: &AppState, forward: bool) -> Intent {
        let cmd = seal(
            state,
            if forward {
                TelemetryCommand::AdvanceFlightState
            } else {
                TelemetryCommand::RewindFlightState
            },
        );
        match cmd {
            TelemetryCommand::OperatorPhase { intent } => intent,
            _ => panic!("sealed origin required"),
        }
    }
    /// Bench, 2026-11-11: after an operator deploy the FC reports Descent and
    /// State +1/-1 showed only the generic reason. Outside the prelaunch
    /// ladder each says why and what to use instead.
    #[tokio::test]
    async fn state_step_outside_the_prelaunch_ladder_says_why() {
        crate::mode_suite!(Hitl);
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        if fixture.state.hitl_button_interlock_enabled() {
            fixture.state.toggle_hitl_safety_interlock(0);
        }
        fixture
            .state
            .set_preexisting_flight_state_for_test(FlightState::InFlight);
        crate::fc_phase::observe(
            &fixture.state,
            FlightState::Descent as u8,
            crate::fc_phase::Source::FcStateReport,
            0,
        );
        let policy = fixture.state.action_policy_snapshot();
        assert!(policy.local_phase_controls, "{policy:?}");
        for cmd in ["AdvanceFlightState", "RewindFlightState"] {
            let control = policy.controls.iter().find(|c| c.cmd == cmd).unwrap();
            assert!(!control.enabled, "{cmd}");
            assert_eq!(
                control.disabled_reason.as_deref(),
                Some(
                    "State step only works in the prelaunch ladder (Startup to Armed); FC is in Descent. Use Reset flight state to Idle, or Reset FC to Startup."
                ),
                "{cmd}"
            );
        }
        // The ends of the ladder name the next action too.
        fixture
            .state
            .set_preexisting_flight_state_for_test(FlightState::Armed);
        let policy = fixture.state.action_policy_snapshot();
        let advance = policy
            .controls
            .iter()
            .find(|c| c.cmd == "AdvanceFlightState")
            .unwrap();
        assert!(!advance.enabled);
        assert_eq!(
            advance.disabled_reason.as_deref(),
            Some("Armed is the last prelaunch step; use Fire to launch.")
        );
        fixture
            .state
            .set_preexisting_flight_state_for_test(FlightState::Startup);
        let policy = fixture.state.action_policy_snapshot();
        let rewind = policy
            .controls
            .iter()
            .find(|c| c.cmd == "RewindFlightState")
            .unwrap();
        assert!(!rewind.enabled);
        assert_eq!(
            rewind.disabled_reason.as_deref(),
            Some("Startup is the first prelaunch step.")
        );
    }

    /// Bench: "Reset flight state to Idle" reset only the station while the FC
    /// stayed in Descent. While the FC reports past Startup it is disabled
    /// and points at Reset all boards, which resets the FC too; the command
    /// itself refuses the same way.
    #[tokio::test]
    async fn reset_flight_state_waits_for_an_fc_past_startup() {
        crate::mode_suite!(Hitl);
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        fixture
            .state
            .set_preexisting_flight_state_for_test(FlightState::InFlight);
        let reset = |state: &AppState| {
            state
                .action_policy_snapshot()
                .controls
                .into_iter()
                .find(|c| c.cmd == "ResetFlightState")
                .unwrap()
        };
        crate::fc_phase::observe(
            &fixture.state,
            FlightState::Descent as u8,
            crate::fc_phase::Source::FcStateReport,
            0,
        );
        let control = reset(&fixture.state);
        assert!(!control.enabled);
        assert_eq!(
            control.disabled_reason.as_deref(),
            Some("FC is in Descent; use Reset all boards, which resets the FC too.")
        );
        crate::telemetry_task::reset_operator_flight_state_for_test(&fixture.state);
        assert_eq!(
            fixture.state.local_flight_state_snapshot(),
            FlightState::InFlight,
            "the station alone is never reset"
        );
        crate::fc_phase::observe(
            &fixture.state,
            FlightState::Startup as u8,
            crate::fc_phase::Source::FcStateReport,
            0,
        );
        assert!(reset(&fixture.state).enabled);
        crate::telemetry_task::reset_operator_flight_state_for_test(&fixture.state);
        assert_eq!(
            fixture.state.local_flight_state_snapshot(),
            FlightState::Idle
        );
    }

    /// 2026-11-16 static fire (HITL, fill side only, no FC): after Launch the
    /// operator's "Reset flight state to Idle" put the station in Idle while
    /// AB and VB, holding their launch latch, refused the lower FLIGHT_STATE
    /// and stayed in Launch. With no FC to hold it, the reset is held while
    /// AB or VB reads back Launch (or later) and points at Reset all boards.
    #[tokio::test]
    async fn reset_flight_state_waits_for_ab_and_vb_to_leave_launch_without_an_fc() {
        crate::mode_suite!(Hitl);
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        fixture
            .state
            .set_preexisting_flight_state_for_test(FlightState::Launch);
        assert!(
            fixture.state.fc_phase.snapshot().is_none(),
            "test fire: no FC"
        );
        let reset = |state: &AppState| {
            state
                .action_policy_snapshot()
                .controls
                .into_iter()
                .find(|c| c.cmd == "ResetFlightState")
                .unwrap()
        };
        use crate::types::{Board, NetworkFlightState as N};
        crate::board_recovery::observe_board_state_for_test(
            &fixture.state,
            Board::ActuatorBoard,
            N::Launch as u8,
        );
        crate::board_recovery::observe_board_state_for_test(
            &fixture.state,
            Board::ValveBoard,
            N::Launch as u8,
        );
        crate::board_recovery::observe_board_state_for_test(
            &fixture.state,
            Board::GatewayBoard,
            N::Launch as u8,
        );
        crate::sequences::refresh_action_policy_now(&fixture.state);
        let control = reset(&fixture.state);
        assert!(!control.enabled);
        assert_eq!(
            control.disabled_reason.as_deref(),
            Some(
                "AB and VB still report Launch and keep the launch latch until a verified board reset; use Reset all boards."
            )
        );
        crate::telemetry_task::reset_operator_flight_state_for_test(&fixture.state);
        assert_eq!(
            fixture.state.local_flight_state_snapshot(),
            FlightState::Launch,
            "the station alone is never reset"
        );
        // After Reset all boards AB reads back Startup; VB still in Launch holds it.
        crate::board_recovery::observe_board_state_for_test(
            &fixture.state,
            Board::ActuatorBoard,
            N::Startup as u8,
        );
        crate::sequences::refresh_action_policy_now(&fixture.state);
        assert_eq!(
            reset(&fixture.state).disabled_reason.as_deref(),
            Some(
                "VB still reports Launch and keeps the launch latch until a verified board reset; use Reset all boards."
            )
        );
        crate::board_recovery::observe_board_state_for_test(
            &fixture.state,
            Board::ValveBoard,
            N::Idle as u8,
        );
        crate::sequences::refresh_action_policy_now(&fixture.state);
        assert!(
            reset(&fixture.state).enabled,
            "GB follows the station and never holds the reset"
        );
        crate::telemetry_task::reset_operator_flight_state_for_test(&fixture.state);
        assert_eq!(
            fixture.state.local_flight_state_snapshot(),
            FlightState::Idle
        );
    }

    #[tokio::test]
    async fn local_phase_http_permission_and_actual_managed_publication_need_no_fc_or_launch_proof()
    {
        crate::mode_suite!(Hitl);
        let mut fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        if fixture.state.hitl_button_interlock_enabled() {
            fixture.state.toggle_hitl_safety_interlock(0);
        }
        fixture
            .host
            .enable_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap();
        assert!(!fixture.state.board_abort.ignition_pair_current());
        let denied = fixture
            .http(
                "POST",
                "/api/command",
                Some("viewer"),
                serde_json::json!("AdvanceFlightState"),
            )
            .await;
        assert_eq!(denied.status(), axum::http::StatusCode::FORBIDDEN);
        let policy = fixture.state.action_policy_snapshot();
        assert!(policy.local_phase_controls);
        assert!(
            policy
                .controls
                .iter()
                .find(|c| c.cmd == "AdvanceFlightState")
                .unwrap()
                .enabled
        );
        let response = fixture
            .http(
                "POST",
                "/api/command",
                Some("operator"),
                serde_json::json!("AdvanceFlightState"),
            )
            .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let queued = fixture.cmd_rx.as_mut().unwrap().recv().await.unwrap();
        let TelemetryCommand::QueuedOperator { command, .. } = queued else {
            panic!("ordinary operator queue required")
        };
        let TelemetryCommand::OperatorPhase { intent } = *command else {
            panic!("immutable local phase required")
        };
        assert!(intent.local());
        let mut updates = fixture.state.state_tx.subscribe();
        apply(&fixture.state, &intent).await.unwrap();
        assert_eq!(
            fixture.state.local_flight_state_snapshot(),
            FlightState::PreFill
        );
        assert_eq!(updates.try_recv().unwrap().state, FlightState::PreFill);
        fixture.pump();
        assert!(
            !fixture
                .host
                .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
        );
        let cached = fixture
            .host
            .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap();
        assert_eq!(cached.sender(), "GS");
        assert_eq!(cached.payload(), [FlightState::PreFill as u8]);
        assert!(
            apply(&fixture.state, &intent).await.is_err(),
            "old relative intent cannot retarget new phase"
        );
    }
    #[tokio::test]
    async fn boundaries_stop_and_control_mode_aba_refuse_old_intents() {
        crate::mode_suite!(Hitl);
        for phase in [
            FlightState::Startup,
            FlightState::Armed,
            FlightState::Launch,
            FlightState::Aborted,
        ] {
            let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
            fixture.state.set_preexisting_flight_state_for_test(phase);
            let value = intent(&fixture.state, phase != FlightState::Startup);
            assert!(
                apply(&fixture.state, &value).await.is_err(),
                "Fire/Abort/reset boundary must be explicit"
            );
        }
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        let value = intent(&fixture.state, true);
        crate::gse::handle_command_with_origins(
            &fixture.state,
            &TelemetryCommand::ToggleGroundStationControl,
            None,
            None,
        );
        crate::gse::handle_command_with_origins(
            &fixture.state,
            &TelemetryCommand::ToggleGroundStationControl,
            None,
            None,
        );
        assert!(
            !value.validate(&fixture.state),
            "mode ABA cannot resurrect intent"
        );
        let value = intent(&fixture.state, true);
        fixture.state.manual_abort_intent.request();
        assert!(apply(&fixture.state, &value).await.is_err());
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        let value = intent(&fixture.state, true);
        fixture
            .state
            .launch_history
            .lock()
            .unwrap()
            .inhibit_automatic_actions()
            .unwrap();
        // Retained automatic-launch bookkeeping is not a manual phase veto.
        assert!(value.validate(&fixture.state));
        fixture
            .state
            .operator_admission_barrier
            .store(77, std::sync::atomic::Ordering::Release);
        assert!(value.validate(&fixture.state));
        let policy = fixture.state.action_policy_snapshot();
        for name in ["AdvanceFlightState", "RewindFlightState"] {
            assert!(
                policy
                    .controls
                    .iter()
                    .find(|row| row.cmd == name)
                    .unwrap()
                    .enabled,
                "recovery bookkeeping must not disable fresh manual phase controls"
            );
        }
    }
    #[test]
    fn external_json_cannot_forge_internal_phase_and_ladder_never_contains_fire() {
        crate::mode_suite!(Hitl);
        assert!(
            serde_json::from_value::<TelemetryCommand>(
                serde_json::json!({"OperatorPhase":{"intent":{}}})
            )
            .is_err()
        );
        assert_eq!(adjacent(FlightState::Startup, false), None);
        assert_eq!(adjacent(FlightState::Armed, true), None);
        assert_eq!(adjacent(FlightState::Aborted, false), None);
        assert_eq!(adjacent(FlightState::Launch, false), None);
    }
    #[tokio::test]
    async fn websocket_origin_and_old_fc_authority_are_not_retargeted() {
        crate::mode_suite!(Hitl);
        let mut fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        if fixture.state.hitl_button_interlock_enabled() {
            fixture.state.toggle_hitl_safety_interlock(0);
        }
        crate::web::handle_ws_control_text_with_source(
            fixture.state.clone(),
            Some("operator".into()),
            fixture.state.cmd_tx.clone(),
            serde_json::json!({"cmd":"AdvanceFlightState"}).to_string(),
            Arc::new(|| true),
        )
        .await;
        let queued = fixture.cmd_rx.as_mut().unwrap().recv().await.unwrap();
        let TelemetryCommand::QueuedOperator { command, .. } = queued else {
            panic!("normal queue required")
        };
        let TelemetryCommand::OperatorPhase { intent: local } = *command else {
            panic!("WS must seal before auth")
        };
        assert!(local.local());
        crate::gse::handle_command_with_origins(
            &fixture.state,
            &TelemetryCommand::ToggleGroundStationControl,
            None,
            None,
        );
        let fc = intent(&fixture.state, true);
        assert!(!fc.local());
        assert!(fc.validate(&fixture.state));
        crate::gse::handle_command_with_origins(
            &fixture.state,
            &TelemetryCommand::ToggleGroundStationControl,
            None,
            None,
        );
        assert!(
            !fc.validate(&fixture.state),
            "old FC relative command cannot become a new local relative command"
        );
        assert!(
            !local.validate(&fixture.state),
            "returning to original mode cannot resurrect old WS command"
        );
    }
    #[tokio::test]
    async fn expiry_phase_change_and_software_disable_fail_closed() {
        crate::mode_suite!(Hitl);
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        let mut old = intent(&fixture.state, true);
        old.captured -= Duration::from_secs(6);
        assert!(apply(&fixture.state, &old).await.is_err());
        let old = intent(&fixture.state, true);
        fixture
            .state
            .set_preexisting_flight_state_for_test(FlightState::Armed);
        assert!(apply(&fixture.state, &old).await.is_err());
        fixture
            .state
            .set_preexisting_flight_state_for_test(FlightState::Idle);
        let old = intent(&fixture.state, true);
        fixture
            .state
            .action_policy
            .lock()
            .unwrap()
            .software_buttons_enabled = false;
        assert!(apply(&fixture.state, &old).await.is_err());
        fixture
            .state
            .action_policy
            .lock()
            .unwrap()
            .software_buttons_enabled = true;
        fixture.state.action_policy.lock().unwrap().key_enabled = false;
        assert!(
            apply(&fixture.state, &old).await.is_err(),
            "key disable must survive local phase mode"
        );
    }
    #[tokio::test]
    async fn prepared_phase_refuses_new_stop_without_any_ram_ws_or_sdk_partial_update() {
        crate::mode_suite!(Hitl);
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        if fixture.state.hitl_button_interlock_enabled() {
            fixture.state.toggle_hitl_safety_interlock(0);
        }
        fixture
            .host
            .enable_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap();
        let value = intent(&fixture.state, true);
        let packet = crate::network_variables::operator_phase_packet(
            &fixture.host,
            FlightState::PreFill as u8,
        )
        .unwrap();
        let mut prepared = fixture
            .host
            .prepare_network_variable_batch(
                vec![packet],
                crate::network_variables::automatic_idle_batch_limits(),
            )
            .unwrap();
        let mut events = fixture.state.state_tx.subscribe();
        fixture.state.manual_abort_intent.request();
        assert!(crate::gse::commit_operator_phase(&fixture.state, &value, &mut prepared).is_err());
        assert_eq!(
            fixture.state.local_flight_state_snapshot(),
            FlightState::Idle
        );
        assert!(events.try_recv().is_err());
        assert!(
            fixture
                .host
                .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
                .is_none()
        );
    }
    #[tokio::test]
    async fn actual_sdk_core_busy_refuses_prepared_phase_without_partial_publication() {
        crate::mode_suite!(Hitl);
        if crate::operator_queue::isolated_native_case(
            module_path!(),
            "actual_sdk_core_busy_refuses_prepared_phase_without_partial_publication",
        ) {
            return;
        }
        let state = crate::state::tests::test_app_state().await;
        if state.hitl_button_interlock_enabled() {
            state.toggle_hitl_safety_interlock(0);
        }
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let owner = Arc::as_ptr(&state) as usize;
        let router = Arc::new(sedsnet::router::Router::new_with_clock(
            sedsnet::router::RouterConfig::new([]).with_sender("GS"),
            Box::new(move || {
                crate::gse::nonwaiting_admission_tests::clock_pause(owner);
                100
            }),
        ));
        router
            .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
                1_793_563_200_000,
            ))
            .unwrap();
        router
            .enable_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap();
        state.topology_router.set(router.clone()).unwrap();
        let value = intent(&state, true);
        let packet =
            crate::network_variables::operator_phase_packet(&router, FlightState::PreFill as u8)
                .unwrap();
        let stamp = packet.timestamp();
        let mut prepared = router
            .prepare_network_variable_batch(
                vec![packet],
                crate::network_variables::automatic_idle_batch_limits(),
            )
            .unwrap();
        let seed = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "GS",
            stamp.saturating_sub(1),
            Arc::from([1u8]),
        )
        .unwrap();
        let pause = crate::gse::nonwaiting_admission_tests::Pause::install(&state);
        let host = router.clone();
        let holder = std::thread::Builder::new()
            .name("production-sdk-core-holder".into())
            .spawn(move || host.seed_managed_variable(seed))
            .unwrap();
        pause
            .core_entered
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(
            matches!(
                router.try_has_pending_reliable_tx_type(crate::telemetry_schema::types::ABORT),
                Err(sedsnet::router::TryPendingTypeError::CoreBusy)
            ),
            "actual public SDK Core must be held"
        );
        let mut events = state.state_tx.subscribe();
        assert!(crate::gse::commit_operator_phase(&state, &value, &mut prepared).is_err());
        assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
        assert!(events.try_recv().is_err());
        pause.release_core();
        holder.join().unwrap().unwrap();
        assert_eq!(
            router
                .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
                .unwrap()
                .payload(),
            [1]
        );
        assert!(events.try_recv().is_err());
    }
    /// Native rrls_relay: a State +1 pressed while another owner held the GSE
    /// runtime (or the flight state) for a moment was sealed against a
    /// placeholder (revision u64::MAX) that can never validate, and refused
    /// as "expired or the flight state changed". The press now waits the hold
    /// out and seals what the operator saw.
    #[tokio::test]
    async fn a_press_while_the_phase_owner_is_held_seals_once_it_is_free() {
        crate::mode_suite!(Hitl);
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        let state = fixture.state.clone();
        let held = state.gse.lock().unwrap();
        let TelemetryCommand::OperatorPhase {
            intent: placeholder,
        } = seal(&state, TelemetryCommand::AdvanceFlightState)
        else {
            panic!("sealed origin required")
        };
        drop(held);
        assert!(
            !placeholder.validate(&state),
            "a press sealed against the held owner never validates"
        );
        let gse = state.gse.clone();
        let release = std::thread::spawn(move || {
            let held = gse.lock().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            drop(held);
        });
        while state.gse.try_lock().is_ok() {
            std::thread::yield_now();
        }
        let TelemetryCommand::OperatorPhase { intent } =
            seal_waiting(&state, TelemetryCommand::AdvanceFlightState).await
        else {
            panic!("sealed origin required")
        };
        release.join().unwrap();
        assert!(
            intent.validate(&state),
            "the press is sealed once the owner lets go"
        );
        assert_eq!(intent.context().0, FlightState::Idle);
        // Anything else is sealed at once, held owner or not.
        let held = state.gse.lock().unwrap();
        let started = std::time::Instant::now();
        assert!(matches!(
            seal_waiting(&state, TelemetryCommand::Abort).await,
            TelemetryCommand::Abort
        ));
        assert!(
            started.elapsed() < SEAL_RETRY,
            "an Abort never waits for a phase owner"
        );
        drop(held);
    }
    /// A held SDK core admits nothing, so the operator's phase step is offered
    /// again until the router pass ends instead of being refused outright.
    #[tokio::test]
    async fn operator_phase_step_waits_out_a_held_sdk_core() {
        crate::mode_suite!(Hitl);
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        if fixture.state.hitl_button_interlock_enabled() {
            fixture.state.toggle_hitl_safety_interlock(0);
        }
        fixture
            .host
            .enable_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap();
        let value = intent(&fixture.state, true);
        let core = crate::actuator_plumbing::http_tests::hold_host_core(&fixture);
        let first = apply_once(&fixture.state, &value);
        assert!(
            matches!(first, Err(crate::gse::PhaseRefusal::Busy(_))),
            "a held core is a busy refusal, never a final one: {first:?}"
        );
        assert_eq!(
            fixture.state.local_flight_state_snapshot(),
            FlightState::Idle
        );
        let release = core.release_after(Duration::from_millis(60));
        apply(&fixture.state, &value)
            .await
            .expect("the same step is admitted once the core is free");
        release.join().unwrap();
        assert_eq!(
            fixture.state.local_flight_state_snapshot(),
            FlightState::PreFill
        );
    }
    #[tokio::test]
    async fn public_local_master_selection_survives_unchanged_runtime_contention() {
        crate::mode_suite!(Hitl);
        let fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
        assert!(fixture.state.action_policy_snapshot().local_phase_controls);
        let value = intent(&fixture.state, true);
        let before = fixture.state.action_policy_snapshot();
        let _runtime = fixture.state.gse.lock().unwrap();
        let busy = fixture.state.action_policy_snapshot();
        assert!(
            busy.local_phase_controls,
            "unchanged local master selection must not become false while Runtime is busy"
        );
        for name in ["AdvanceFlightState", "RewindFlightState"] {
            assert_eq!(
                busy.controls
                    .iter()
                    .find(|row| row.cmd == name)
                    .unwrap()
                    .enabled,
                before
                    .controls
                    .iter()
                    .find(|row| row.cmd == name)
                    .unwrap()
                    .enabled,
                "public mask must retain unchanged committed eligibility"
            );
        }
        assert!(
            !value.validate(&fixture.state),
            "strict capture/admission still refuses busy Runtime"
        );
    }
}
