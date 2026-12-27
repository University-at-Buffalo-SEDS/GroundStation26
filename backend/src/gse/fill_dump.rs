//! Station side of the full fill and dump test (docs/backend/fill-dump-test.md).
//!
//! The confirmed `StartFillDumpTest` is the operator's one explicit action
//! that closes Dump and Vent and then begins the existing station-run fill
//! (the same recorded `StartFill` path, with that operator's own authority).
//! `OpenDumpForTest` runs the existing `CancelFill` path (supplies closed,
//! Dump and Vent open). Nothing else here sends a valve or actuator command:
//! the supervisor only observes, records and warns. While a test owns the
//! fill, the fill's completion never records the Armed milestone, so the
//! existing launch gate keeps refusing Launch. Launch and ABORT are unchanged.
use super::*;
use gse_sequence::fill_dump::{CLOSE_RELIEF, Controller, EmptyRule, EngineView, Notice, State};

mod records;
pub(crate) use records::routes;

pub(crate) const START: &str = "StartFillDumpTest";
pub(crate) const OPEN_DUMP: &str = "OpenDumpForTest";
pub(crate) const END: &str = "EndFillDumpTest";
pub(crate) const COMMANDS: [&str; 3] = [START, OPEN_DUMP, END];

/// The operator authority the confirmed Start carried, used once to begin
/// the existing fill after Dump and Vent report closed.
pub(crate) struct StartAuthority {
    pub token: Option<String>,
    pub principal: crate::auth::AuthPrincipal,
}

/// Which test control an admitted request is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestKind {
    Start,
    OpenDump,
}
/// An admitted Start or Open Dump and Vent request, bound to that request's
/// own operator ([`TelemetryCommand::FillDumpRequest`]). Each request carries
/// its own identity to the command worker: nothing is staged beforehand, so
/// a refused request leaves nothing behind and two operators never mix.
pub(crate) struct Request {
    pub kind: RequestKind,
    pub authority: StartAuthority,
}
impl std::fmt::Debug for Request {
    // Never prints the bearer token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("kind", &self.kind)
            .field("operator", &self.authority.principal.username)
            .finish_non_exhaustive()
    }
}
impl Request {
    pub(crate) fn command_name(&self) -> &'static str {
        match self.kind {
            RequestKind::Start => START,
            RequestKind::OpenDump => OPEN_DUMP,
        }
    }
    pub(crate) fn plain(&self) -> &'static TelemetryCommand {
        match self.kind {
            RequestKind::Start => &TelemetryCommand::StartFillDumpTest,
            RequestKind::OpenDump => &TelemetryCommand::OpenDumpForTest,
        }
    }
}
/// The permission each test control needs besides its own name: Start
/// begins the existing fill (StartFill), Open Dump and Vent runs Cancel fill
/// (CancelFill), each with the same allow-list as those controls.
pub(crate) fn required_permission(cmd: &TelemetryCommand) -> Option<&'static str> {
    match cmd {
        TelemetryCommand::StartFillDumpTest => Some("StartFill"),
        TelemetryCommand::OpenDumpForTest => Some("CancelFill"),
        _ => None,
    }
}
/// A Start needs the operator's own session token (its fill re-authorizes
/// it); None for every other command.
pub(crate) fn token_refusal(cmd: &TelemetryCommand, token: Option<&str>) -> Option<&'static str> {
    (matches!(cmd, TelemetryCommand::StartFillDumpTest) && token.is_none_or(str::is_empty))
        .then_some(TOKEN_REFUSAL)
}
pub(crate) const TOKEN_REFUSAL: &str =
    "the fill and dump test's Start needs the operator's own signed-in session";
/// Binds an admitted Start or Open Dump and Vent to its own request's
/// operator, just before it is queued. Every other command is unchanged.
pub(crate) fn bind_request(
    cmd: TelemetryCommand,
    token: Option<String>,
    principal: &crate::auth::AuthPrincipal,
) -> TelemetryCommand {
    let kind = match cmd {
        TelemetryCommand::StartFillDumpTest => RequestKind::Start,
        TelemetryCommand::OpenDumpForTest => RequestKind::OpenDump,
        other => return other,
    };
    TelemetryCommand::FillDumpRequest {
        request: Arc::new(Request {
            kind,
            authority: StartAuthority {
                token,
                principal: principal.clone(),
            },
        }),
    }
}

pub(crate) struct Run {
    pub(super) controller: Controller,
    pub(super) id: String,
    pub(super) started_utc_ms: i64,
    pub(super) operator: Option<String>,
    /// Who pressed Open Dump and Vent (that request's own operator).
    pub(super) dump_operator: Option<String>,
    pub(super) mode: String,
    pub(super) authority: Option<StartAuthority>,
    pub(super) fill_spawned: bool,
    /// The run reached its hold (where the optional disconnect is offered).
    pub(super) held_full: bool,
    /// Dump and Vent were opened once at Failed or Cancelled.
    pub(super) relief_opened: bool,
    pub(super) recorded_state: Option<State>,
    pub(super) warnings: Vec<String>,
}
impl Run {
    pub(super) fn utc(&self, at_ms: u64) -> i64 {
        self.started_utc_ms + (at_ms as i64 - self.controller.timeline.started_ms as i64)
    }
}

#[derive(Default)]
pub(crate) struct Session {
    pub(super) run: Option<Run>,
    /// After a run Failed with its fill already begun, Start fill stays
    /// refused until this time (station clock), so a fill accepted before the
    /// failure can never start late.
    pub(super) late_fill_guard_until: Option<u64>,
}
impl Session {
    /// A test owns the fill: its completion must not record Armed.
    pub(crate) fn owns_fill(&self) -> bool {
        self.run.as_ref().is_some_and(|run| {
            matches!(
                run.controller.state(),
                State::Closing | State::StartingFill | State::Filling | State::HoldFull
            )
        })
    }
    /// A test is running (any non-final state). While it is, no other GSE
    /// sequence may start and nothing may record the Armed milestone.
    pub(crate) fn active(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| !run.controller.state().terminal())
    }
    fn state(&self) -> Option<State> {
        self.run.as_ref().map(|run| run.controller.state())
    }
}

/// Start fill just after a run Failed with its fill already begun.
pub(crate) const LATE_FILL_REFUSAL: &str = "The fill and dump test failed while its fill was starting; Start fill is offered again shortly";
/// How long [`LATE_FILL_REFUSAL`] holds after the failure (longer than any
/// fill preparation and automatic zero).
pub(crate) const LATE_FILL_GUARD_MS: u64 = 120_000;
/// Dump (2) and Vent (1) opened once when a run ends Failed or Cancelled.
pub(crate) const OPEN_RELIEF: [(usize, bool); 2] = [(1, true), (2, true)];

/// The refusal reason of every GSE sequence the running test does not own.
pub(crate) const RUNNING_REFUSAL: &str =
    "Fill and dump test running: other GSE sequences are refused until the test ends";

/// Why the running test refuses `name` (a command or sequence name). The
/// test's own fill (its start, Pause and Resume), Cancel fill, End test, Open
/// Dump and Vent, ABORT and manual valve controls are never refused here;
/// every sequence that would move valves or record Armed is.
pub(crate) fn sequence_refusal(session: &Session, name: &str) -> Option<&'static str> {
    if name == "StartFill" && session.late_fill_guard_until.is_some() {
        return Some(LATE_FILL_REFUSAL);
    }
    let state = session.state().filter(|state| !state.terminal())?;
    let refused = match name {
        "ValveSelfTest"
        | "NitrogenTest"
        | "Turbocharge"
        | "AutoColdFlow"
        | "ContinueFillSequence" => true,
        // The test's own fill begins in Starting fill; Pause and Resume of it
        // (and a top-off from the hold) stay with the test. After Open Dump
        // or an ABORT, a fill is no longer the test's: it would complete
        // with all valves closed and record Armed.
        "StartFill" => !matches!(
            state,
            State::StartingFill | State::Filling | State::HoldFull
        ),
        _ => false,
    };
    refused.then_some(RUNNING_REFUSAL)
}
/// Like [`sequence_refusal`] for the controls shown to the operator: the
/// operator's own Start fill is also disabled while the test starts its fill.
fn control_refusal(session: &Session, name: &str) -> Option<&'static str> {
    sequence_refusal(session, name).or_else(|| {
        (name == "StartFill"
            && matches!(session.state(), Some(State::Closing | State::StartingFill)))
        .then_some(RUNNING_REFUSAL)
    })
}

/// Test fire, testing and HITL only (never the normal mode).
pub(crate) fn mode_allows(mode: crate::station_mode::Mode) -> bool {
    use crate::station_mode::Mode;
    matches!(mode, Mode::TestFire | Mode::Testing | Mode::Hitl)
}

/// The confirmation each control shows (served with the layout).
pub(crate) fn confirmation(cmd: &str) -> Option<crate::layout::ActionConfirm> {
    let (title, message, button) = match cmd {
        START => (
            "Start the fill and dump test?",
            "The station closes Dump and Vent now and waits until both report closed (at most 10 s; \
             if they do not, the test fails with the reason). It then begins the normal nitrous fill \
             to the current fill target, which holds when full. The test never arms: Launch stays \
             refused. Dump and Vent open when you press Open Dump and Vent, and the station opens \
             them once by itself if the test fails or is cancelled part way. Pause, Cancel and ABORT \
             work at every step.",
            "Close Dump and Vent, start fill",
        ),
        OPEN_DUMP => (
            "Open Dump and Vent?",
            "Closes the nitrogen and nitrous supplies and opens Dump and Vent (the same as Cancel \
             fill). The test then records until the tank is empty. Dump and Vent stay open at the end.",
            "Open Dump and Vent",
        ),
        END => (
            "End the fill and dump test?",
            "Ends the test now and saves its result. Before a dump it ends Cancelled and the station \
             opens Dump and Vent once; while dumping or after an ABORT nothing is sent.",
            "End test",
        ),
        _ => return None,
    };
    Some(crate::layout::ActionConfirm {
        title: title.into(),
        message: message.into(),
        button: button.into(),
    })
}

/// Capture key, label and DAQ cut-out name for a run started at `utc_ms`.
pub(crate) fn run_id(utc_ms: i64) -> String {
    format!("fill_dump_{utc_ms}")
}
pub(crate) fn capture_label(utc_ms: i64) -> String {
    format!("Fill and dump test {}", utc_text(utc_ms, " "))
}
pub(crate) fn daq_file_name(utc_ms: i64) -> String {
    format!("DAQ_FILLDUMP_{}.CSV", utc_text(utc_ms, "_"))
}
fn utc_text(utc_ms: i64, separator: &str) -> String {
    let date = time::OffsetDateTime::from_unix_timestamp(utc_ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}{:02}{:02}{separator}{:02}{:02}{:02}{}",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second(),
        if separator == " " { " UTC" } else { "Z" }
    )
}

/// The empty rule from the station parameters (defaults 0.10 kg, 5 psi, 10 s,
/// fault below -0.5 kg).
pub(crate) fn empty_rule() -> EmptyRule {
    let values = crate::station_parameters::current();
    EmptyRule {
        mass_kg: values.get(crate::station_parameters::FILL_DUMP_EMPTY_MASS_KG) as f32,
        pressure_psi: values.get(crate::station_parameters::FILL_DUMP_EMPTY_PRESSURE_PSI) as f32,
        hold_ms: (values.get(crate::station_parameters::FILL_DUMP_EMPTY_HOLD_S) * 1000.0) as u64,
        fault_mass_kg: values.get(crate::station_parameters::FILL_DUMP_FAULT_MASS_KG) as f32,
    }
}

pub(super) fn engine_view(rt: &Runtime) -> EngineView {
    if rt.fill_trim.is_some() {
        return EngineView::Filling;
    }
    match rt.engine.status.phase {
        Phase::FillSetup | Phase::Filling => EngineView::Filling,
        Phase::PauseSetup | Phase::Paused if rt.engine.nitrous_session() => EngineView::FillPaused,
        Phase::CancelSetup | Phase::Cancelled => EngineView::Relieving,
        Phase::Fault => EngineView::Fault,
        Phase::Idle | Phase::Passed => EngineView::Idle,
        _ => EngineView::Other,
    }
}
fn signed_mass(rt: &Runtime, now: u64, target: f32) -> Option<Sample> {
    rt.fresh_mass(now).map(|m| Sample {
        value: m.value * target.signum(),
        at_ms: m.at_ms,
    })
}

/// A launch state that refuses the Start (read without the GSE lock): a
/// launch countdown or flight, the launch journal, or a vehicle that is
/// armed or beyond.
pub(super) fn launch_block(state: &AppState) -> Option<String> {
    if matches!(
        state.launch_clock_snapshot().kind,
        crate::telemetry_db::LaunchClockKind::TMinus | crate::telemetry_db::LaunchClockKind::TPlus
    ) {
        return Some("A launch countdown or flight is active".into());
    }
    if let Some(reason) = launch_journal_block(&state.launch_history.lock().unwrap()) {
        return Some(reason.into());
    }
    use crate::types::FlightState;
    if matches!(
        state.local_flight_state_snapshot(),
        FlightState::Armed
            | FlightState::Launch
            | FlightState::Ascent
            | FlightState::Coast
            | FlightState::Apogee
            | FlightState::Descent
            | FlightState::Reefing
            | FlightState::InFlight
    ) {
        return Some("The vehicle is armed or in flight".into());
    }
    None
}

/// Why the confirmed Start is refused now. `start_fill` is whether the
/// station would admit `StartFill` itself (checked by the caller first);
/// `launch` is [`launch_block`].
pub(super) fn start_refusal(
    rt: &Runtime,
    start_fill: bool,
    abort: bool,
    launch: Option<String>,
) -> Option<String> {
    if !mode_allows(crate::runtime_mode::current()) {
        return Some(
            "The fill and dump test runs only in the Test Fire, Testing and HITL modes".into(),
        );
    }
    if rt.fill_dump.active() {
        return Some("A fill and dump test is already running".into());
    }
    if abort {
        return Some("Clear the ABORT before starting the fill and dump test".into());
    }
    if let Some(reason) = launch {
        return Some(format!("{reason}: the fill and dump test is refused"));
    }
    // An armed station (fill target reached, or launch qualified) keeps
    // Launch allowed; the test never starts from there.
    if !crate::runtime_mode::is_hitl()
        && (rt
            .operational
            .saved
            .qualification
            .completed(Milestone::FillTarget)
            || rt.operational.saved.qualification.launch_qualified())
    {
        return Some(
            "The station is armed (fill target reached): reset the operation checks before the fill and dump test"
                .into(),
        );
    }
    if rt.fill_dump.late_fill_guard_until.is_some() {
        return Some(LATE_FILL_REFUSAL.into());
    }
    if rt.cold_flow.is_some() || rt.turbocharge.is_some() {
        return Some("Another GSE sequence is running".into());
    }
    if rt.engine.active() {
        return Some(if rt.engine.nitrous_session() {
            "Finish or cancel the current fill first".into()
        } else {
            "A GSE sequence is running".into()
        });
    }
    if !start_fill {
        return Some(format!(
            "The fill cannot start now: {}",
            rt.engine
                .status
                .message
                .trim_end_matches('.')
                .to_lowercase()
        ));
    }
    None
}

/// `Some(allowed)` for the test's own commands, None for every other command.
pub(super) fn command_allowed(state: &AppState, cmd: &TelemetryCommand) -> Option<bool> {
    let cmd = match cmd {
        TelemetryCommand::FillDumpRequest { request } => request.plain(),
        other => other,
    };
    Some(match cmd {
        TelemetryCommand::StartFillDumpTest => {
            let start_fill = super::command_allowed(state, &TelemetryCommand::StartFill)
                .unwrap_or(true)
                && !fill_resume_awaits_retirement(state);
            let abort = state.abort_indicator_latched();
            let launch = launch_block(state);
            start_refusal(&state.gse.lock().unwrap(), start_fill, abort, launch).is_none()
        }
        TelemetryCommand::OpenDumpForTest => {
            let cancel =
                super::command_allowed(state, &TelemetryCommand::CancelFill) != Some(false);
            let rt = state.gse.lock().unwrap();
            cancel && rt.fill_dump.state() == Some(State::HoldFull)
        }
        TelemetryCommand::EndFillDumpTest => {
            let rt = state.gse.lock().unwrap();
            rt.fill_dump
                .run
                .as_ref()
                .is_some_and(|run| run.controller.end_refusal(engine_view(&rt)).is_none())
        }
        // The test's optional fill-line disconnect at its hold (its own
        // grant; the launch path's RetractPlumbing rules are unchanged).
        TelemetryCommand::RetractPlumbing => {
            let input = retract_input(state);
            let rt = state.gse.lock().unwrap();
            if rt.fill_dump.state() != Some(State::HoldFull) {
                return None;
            }
            let input = rt.input(input.0, input.1);
            // Offered: granted. Otherwise the usual rules decide.
            return retract_offered(state, &rt, input).then_some(true);
        }
        other => {
            let rt = state.gse.lock().unwrap();
            return sequence_refusal(&rt.fill_dump, crate::sequences::command_name(other))
                .map(|_| false);
        }
    })
}
fn retract_input(state: &AppState) -> (bool, bool) {
    let policy = state.action_policy_snapshot();
    (prelaunch(state), interlock(state, &policy))
}

/// The disabled reason of each test control (None when enabled).
/// `retract_input` is (prelaunch, interlock) of the policy being decorated.
fn control_reasons(
    state: &AppState,
    retract_input: (bool, bool),
) -> ([(&'static str, Option<String>); 3], bool) {
    let start_fill = super::command_allowed(state, &TelemetryCommand::StartFill).unwrap_or(true)
        && !fill_resume_awaits_retirement(state);
    let cancel = super::command_allowed(state, &TelemetryCommand::CancelFill) != Some(false);
    let abort = state.abort_indicator_latched();
    let launch = launch_block(state);
    let degraded = {
        let rt = state.gse.lock().unwrap();
        overpressure::degraded_refusal(&rt, &TelemetryCommand::StartFillDumpTest)
    }
    .or_else(|| overpressure::seeded_hold_refusal(state, &TelemetryCommand::StartFillDumpTest));
    let rt = state.gse.lock().unwrap();
    let start = degraded
        .or_else(|| {
            overpressure::command_allowed(&rt, &TelemetryCommand::StartFillDumpTest)
                .filter(|allowed| !allowed)
                .map(|_| "The tank overpressure latch owns the valves".to_string())
        })
        .or_else(|| start_refusal(&rt, start_fill, abort, launch));
    let retract = retract_offered(state, &rt, rt.input(retract_input.0, retract_input.1));
    let run = rt
        .fill_dump
        .run
        .as_ref()
        .filter(|r| !r.controller.state().terminal());
    let open = match run {
        None => Some("Start the fill and dump test first".to_string()),
        Some(run) => run
            .controller
            .open_dump_refusal()
            .map(str::to_owned)
            .or_else(|| (!cancel).then(|| "Cancel fill is refused right now".to_string())),
    };
    let end = match run {
        None => Some("No fill and dump test is running".to_string()),
        Some(run) => run
            .controller
            .end_refusal(engine_view(&rt))
            .map(str::to_owned),
    };
    ([(START, start), (OPEN_DUMP, open), (END, end)], retract)
}

/// Adds the three test controls (only in the modes that run the test).
pub(super) fn decorate_policy(state: &AppState, policy: &mut ActionPolicyMsg) {
    {
        let rt = state.gse.lock().unwrap();
        for control in &mut policy.controls {
            if let Some(reason) = control_refusal(&rt.fill_dump, &control.cmd) {
                control.enabled = false;
                control.disabled_reason = Some(reason.into());
                control.blink = BlinkMode::None;
            }
        }
    }
    policy
        .controls
        .retain(|c| !COMMANDS.contains(&c.cmd.as_str()));
    if !mode_allows(crate::runtime_mode::current()) || crate::rrls::is_rrls() {
        return;
    }
    let active = state.gse.lock().unwrap().fill_dump.state();
    let retract_input = (prelaunch(state), interlock(state, policy));
    let (reasons, retract) = control_reasons(state, retract_input);
    // The test's optional fill-line disconnect at its hold.
    if retract {
        for control in &mut policy.controls {
            if control.cmd == "RetractPlumbing" {
                control.enabled = true;
                control.disabled_reason = None;
            }
        }
    }
    for (cmd, reason) in reasons {
        let reason = reason.or_else(|| {
            crate::sequence_access::disabled_command(state, cmd)
                .then(|| crate::sequence_access::DISABLED_REASON.to_string())
        });
        policy.controls.push(ActionControl {
            attempt_message: None,
            confirm: None,
            enabled: reason.is_none(),
            disabled_reason: reason,
            requested: None,
            network_note: None,
            progress: None,
            cmd: cmd.into(),
            blink: if cmd == OPEN_DUMP && active == Some(State::HoldFull) {
                BlinkMode::Slow
            } else {
                BlinkMode::None
            },
            actuated: Some(match cmd {
                START => active.is_some_and(|s| !s.terminal()),
                OPEN_DUMP => matches!(active, Some(State::Dumping | State::Empty)),
                _ => false,
            }),
        });
    }
}

/// The optional fill-line disconnect at the hold: an explicit operator
/// RetractPlumbing press, offered with the usual mass window and interlocks.
pub(super) fn retract_offered(state: &AppState, rt: &Runtime, input: Inputs) -> bool {
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    rt.fill_dump.state() == Some(State::HoldFull)
        && input.prelaunch
        && input.interlock
        && rt.engine.status.phase == Phase::Paused
        && rt.engine.failure().is_none()
        && !rt.overpressure.latched()
        && rt
            .fresh_mass(input.now_ms)
            .is_some_and(|m| rt.engine.config.launch_mass_ready(m.value, target))
}

/// The command worker's hook (DISPATCH held): the hold's optional
/// fill-line disconnect, then the three test commands and the running test's
/// sequence refusals. True when `cmd` was consumed here.
pub(super) fn handle_command(
    state: &Arc<AppState>,
    cmd: &TelemetryCommand,
    origin: Option<crate::actuator_plumbing::MotionOrigin>,
) -> bool {
    if matches!(cmd, TelemetryCommand::RetractPlumbing)
        && !crate::runtime_mode::is_hitl()
        && !crate::runtime_mode::is_test_fire_or_igt()
        && state.gse.lock().unwrap().fill_dump.state() == Some(State::HoldFull)
    {
        disconnect_under_dispatch(state, origin);
        return true;
    }
    handle_under_dispatch(state, cmd)
}

/// The test's optional fill-line disconnect: one plumbing retract, sent only
/// while the hold still offers it. It never touches the launch QD state.
fn disconnect_under_dispatch(
    state: &Arc<AppState>,
    origin: Option<crate::actuator_plumbing::MotionOrigin>,
) {
    if let Err(message) = crate::actuator_plumbing::motion_ready(state) {
        state.add_notification(message);
        return;
    }
    let Some(router) = state.topology_router.get() else {
        state.add_temporary_notification("Fill-line disconnect refused: no hardware router");
        return;
    };
    let input = retract_input(state);
    let mut rt = state.gse.lock().unwrap();
    let input = rt.input(input.0, input.1);
    if !retract_offered(state, &rt, input) {
        drop(rt);
        state.add_temporary_notification(
            "Fill-line disconnect refused: the hold no longer offers it (mass window or interlocks)",
        );
        return;
    }
    match crate::gse::queue_plumbing_under_dispatch_with_stop_fence(state, router, origin, true) {
        Ok(()) => {
            rt.effects_queued = true;
            drop(rt);
            state.set_pending_umbilical_valve_state(
                crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8,
                true,
            );
            state.add_notification("Fill and dump test: fill-line disconnect sent");
        }
        Err(error) => {
            drop(rt);
            state.add_notification(format!("Fill-line disconnect was not sent: {error}"));
        }
    }
}

/// Handles the three test commands inside the command worker (DISPATCH held).
/// True when `cmd` was one of them.
pub(super) fn handle_under_dispatch(state: &Arc<AppState>, cmd: &TelemetryCommand) -> bool {
    match cmd {
        TelemetryCommand::FillDumpRequest { request } => {
            let authority = StartAuthority {
                token: request.authority.token.clone(),
                principal: request.authority.principal.clone(),
            };
            match request.kind {
                RequestKind::Start => start_under_dispatch(state, Some(authority)),
                RequestKind::OpenDump => {
                    open_dump_under_dispatch(state, authority.principal.username)
                }
            }
            true
        }
        // Not bound to an admitted request's operator: refused, nothing sent.
        TelemetryCommand::StartFillDumpTest => {
            start_under_dispatch(state, None);
            true
        }
        TelemetryCommand::OpenDumpForTest => {
            state.add_temporary_notification(
                "Open Dump and Vent refused: the operator's request was not current; press it again",
            );
            true
        }
        TelemetryCommand::EndFillDumpTest => {
            let message = {
                let mut rt = state.gse.lock().unwrap();
                let now = rt.now();
                let view = engine_view(&rt);
                match rt.fill_dump.run.as_mut() {
                    Some(run) => match run.controller.end(now, view) {
                        Ok(()) => format!(
                            "Fill and dump test ended: {}",
                            run.controller.state().label()
                        ),
                        Err(reason) => format!("End test refused: {reason}"),
                    },
                    None => "End test refused: no fill and dump test is running".into(),
                }
            };
            state.add_temporary_notification(message);
            after_change(state);
            true
        }
        other => {
            // Checked again under DISPATCH: a sequence admitted just before
            // the test started is refused here, before it can act.
            let name = crate::sequences::command_name(other);
            let refused = sequence_refusal(&state.gse.lock().unwrap().fill_dump, name);
            if let Some(reason) = refused {
                state.add_temporary_notification(format!("{name} refused: {reason}"));
                return true;
            }
            false
        }
    }
}

fn start_under_dispatch(state: &Arc<AppState>, authority: Option<StartAuthority>) {
    let start_fill = super::command_allowed(state, &TelemetryCommand::StartFill).unwrap_or(true)
        && !fill_resume_awaits_retirement(state);
    let abort = state.abort_indicator_latched();
    let launch = launch_block(state);
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    let utc = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let started = {
        let mut rt = state.gse.lock().unwrap();
        if let Some(reason) = start_refusal(&rt, start_fill, abort, launch) {
            Err(reason)
        } else if authority.is_none() {
            Err("the operator's Start was not current; press Start again".into())
        } else if authority
            .as_ref()
            .is_some_and(|a| a.token.as_deref().is_none_or(str::is_empty))
        {
            Err(TOKEN_REFUSAL.into())
        } else {
            let now = rt.now();
            match Controller::start(now, target, empty_rule()) {
                Ok(controller) => {
                    let operator = authority
                        .as_ref()
                        .and_then(|a| a.principal.username.clone());
                    rt.fill_dump.run = Some(Run {
                        controller,
                        id: run_id(utc),
                        started_utc_ms: utc,
                        operator: operator.clone(),
                        dump_operator: None,
                        mode: crate::station_mode_switch::mode_id(crate::runtime_mode::current())
                            .to_owned(),
                        authority,
                        fill_spawned: false,
                        held_full: false,
                        relief_opened: false,
                        recorded_state: None,
                        warnings: Vec::new(),
                    });
                    Ok(operator)
                }
                Err(reason) => Err(reason),
            }
        }
    };
    match started {
        Err(reason) => {
            state.add_temporary_notification(format!("Fill and dump test refused: {reason}"));
        }
        Ok(operator) => {
            crate::recording_store::begin(
                state,
                crate::recording_store::BeginRequest {
                    kind: crate::recording_store::EventKind::FillDumpTest,
                    key: &run_id(utc),
                    label: &capture_label(utc),
                    operator: operator.as_deref(),
                    details: serde_json::json!({
                        "fill_dump_test_id": run_id(utc),
                        "target_kg": target,
                    }),
                },
            );
            // The confirmed Start's own request: close Vent and Dump.
            apply(
                state,
                Effects {
                    valves: CLOSE_RELIEF.to_vec(),
                    notification: None,
                },
            );
            state.add_notification(
                "Fill and dump test started: closing Dump and Vent, then the fill begins",
            );
            after_change(state);
        }
    }
}

fn open_dump_under_dispatch(state: &Arc<AppState>, operator: Option<String>) {
    let refusal = state
        .gse
        .lock()
        .unwrap()
        .fill_dump
        .run
        .as_ref()
        .map_or(Some("no fill and dump test is running"), |run| {
            run.controller.open_dump_refusal()
        });
    if let Some(reason) = refusal {
        state.add_temporary_notification(format!("Open Dump and Vent refused: {reason}"));
        return;
    }
    // The existing Cancel fill path: supplies closed, Dump and Vent open, with
    // its own acknowledgement checks and fault relief.
    handle_command_inner(state, &TelemetryCommand::CancelFill, None, None);
    let mut rt = state.gse.lock().unwrap();
    let now = rt.now();
    let relieving = engine_view(&rt) == EngineView::Relieving;
    let message = rt.engine.status.message.clone();
    if let Some(run) = rt.fill_dump.run.as_mut()
        && relieving
    {
        if run.controller.open_dump(now).is_ok() {
            run.dump_operator = operator;
        }
        drop(rt);
        state.add_notification("Fill and dump test: Dump and Vent opening; recording to empty");
    } else {
        drop(rt);
        state.add_temporary_notification(format!("Open Dump and Vent was not accepted: {message}"));
    }
    after_change(state);
}

/// The fill's mass trim completed while a test owns the fill.
pub(super) fn fill_completed(rt: &mut Runtime, now: u64, target: f32) {
    let mass = signed_mass(rt, now, target).map(|m| m.value);
    let pressure = rt.pressure.map(|p| p.value);
    if let Some(run) = rt.fill_dump.run.as_mut() {
        run.controller.fill_completed(now, mass, pressure);
    }
}

/// Every station tick, before any sequence logic. Observes only.
pub(super) fn observe(state: &Arc<AppState>) {
    records::mark_interrupted_once(state);
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        if rt
            .fill_dump
            .late_fill_guard_until
            .is_some_and(|until| now >= until)
        {
            rt.fill_dump.late_fill_guard_until = None;
        }
    }
    let abort = state.abort_indicator_latched();
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    let notices = {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        let view = engine_view(&rt);
        let mass = signed_mass(&rt, now, target);
        let pressure = rt.pressure;
        let (vent, dump) = (rt.valves[1], rt.valves[2]);
        let Some(run) = rt.fill_dump.run.as_mut() else {
            return;
        };
        if run.controller.state().terminal() && run.recorded_state == Some(run.controller.state()) {
            return;
        }
        let notices = run.controller.tick(gse_sequence::fill_dump::Observation {
            now_ms: now,
            engine: view,
            abort,
            mass,
            pressure,
            vent,
            dump,
        });
        for notice in &notices {
            if let Notice::Warning(text) = notice {
                run.warnings.push(text.clone());
            }
        }
        notices
    };
    for notice in notices {
        match notice {
            Notice::Warning(text) | Notice::Info(text) => {
                state.add_notification(text);
            }
        }
    }
    after_change(state);
}

/// Saves the record on every state change, begins the fill once Dump and
/// Vent report closed, resets the QD state once the test leaves its hold,
/// opens Dump and Vent once on Failed or Cancelled, and ends the capture at a
/// terminal state.
fn after_change(state: &Arc<AppState>) {
    let abort = state.abort_indicator_latched();
    let (snapshot, number, begin_fill, end_capture, open_relief) = {
        let mut guard = state.gse.lock().unwrap();
        let rt = &mut *guard;
        let now = rt.now();
        let Some(run) = rt.fill_dump.run.as_mut() else {
            return;
        };
        let current = run.controller.state();
        let begin_fill = (current == State::StartingFill && !run.fill_spawned)
            .then(|| {
                run.fill_spawned = true;
                run.authority.take()
            })
            .flatten();
        if run.recorded_state == Some(current) && begin_fill.is_none() {
            return;
        }
        let entered = run.recorded_state != Some(current);
        run.recorded_state = Some(current);
        // The hold's optional disconnect may have left the QD Ready: once the
        // test leaves the hold (or ends) nothing of it stays for a later
        // Launch, which then needs its own retract and settle as before.
        if current != State::HoldFull && (run.held_full || current.terminal()) {
            run.held_full = false;
            rt.operational.qd = QdWait::default();
            rt.operational.qd_launch_admission = None;
            rt.operational.qd_dispatch_stamp = None;
        }
        if current == State::HoldFull {
            run.held_full = true;
        }
        // A failure after the fill was begun: a fill accepted before it
        // must never start late.
        if entered && current == State::Failed && run.fill_spawned {
            rt.fill_dump.late_fill_guard_until = Some(now.saturating_add(LATE_FILL_GUARD_MS));
        }
        let Some(run) = rt.fill_dump.run.as_mut() else {
            return;
        };
        // Failed or Cancelled part way: Dump and Vent open once (ABORT wins:
        // its own valve handling stays untouched).
        let open_relief = (entered
            && matches!(current, State::Failed | State::Cancelled)
            && !run.relief_opened
            && !abort)
            .then(|| {
                run.relief_opened = true;
                run.controller
                    .reason()
                    .unwrap_or(current.label())
                    .to_owned()
            });
        let end_capture = current
            .terminal()
            .then(|| (run.id.clone(), run.controller.state().label().to_owned()));
        (
            records::snapshot(run),
            records::next_save(),
            begin_fill,
            end_capture,
            open_relief.map(|reason| (current, reason)),
        )
    };
    if let Some((end, reason)) = open_relief {
        log::warn!(
            "Fill and dump test {}: opening Dump and Vent once ({reason})",
            end.label()
        );
        apply(
            state,
            Effects {
                valves: OPEN_RELIEF.to_vec(),
                notification: None,
            },
        );
        state.add_notification(format!(
            "Fill and dump test {}: opening Dump and Vent ({reason})",
            end.label().to_lowercase()
        ));
    }
    // Built outside the GSE lock: ABORT never waits behind the series.
    records::save_async(state, (number, snapshot.into_record()));
    if let Some((key, result)) = end_capture {
        crate::recording_store::end(
            state,
            crate::recording_store::EventKind::FillDumpTest,
            &key,
            &result,
        );
    }
    if let Some(authority) = begin_fill {
        spawn_fill(state, authority);
    }
    crate::sequences::refresh_action_policy_projection(state);
}

/// Begins the existing recorded fill with the Start's own operator authority.
fn spawn_fill(state: &Arc<AppState>, authority: StartAuthority) {
    let Some(lease) = state.control_ingress.handler() else {
        refuse_fill(state, "control ingress is closed");
        return;
    };
    let runtime = state.db_write_runtime.clone();
    let state = state.clone();
    runtime.spawn(lease.run(async move {
        // Still this test's StartingFill (no ABORT, End or failure since)?
        if state.gse.lock().unwrap().fill_dump.state() != Some(State::StartingFill) {
            return;
        }
        let weak = Arc::downgrade(&state);
        let origin = crate::fill_recording::Captured::capture(&state).bind(
            crate::fill_recording::Authority::Session {
                token: authority.token.clone(),
                actor: authority.principal.username.clone(),
                // Current only while this test still waits for its fill.
                admission_current: Arc::new(move || {
                    weak.upgrade().map_or(CurrentState::Invalid, |state| {
                        if state.gse.lock().unwrap().fill_dump.state() != Some(State::StartingFill)
                        {
                            return CurrentState::Invalid;
                        }
                        crate::web::fill_admission_state(&state)
                    })
                }),
            },
            Some(&authority.principal),
        );
        if let Err(error) = crate::fill_recording::start(state.clone(), origin).await {
            crate::fill_recording::notify_failure(&state, &error);
            refuse_fill(&state, &error.to_string());
        }
    }));
}
fn refuse_fill(state: &Arc<AppState>, reason: &str) {
    let notices = {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.fill_dump
            .run
            .as_mut()
            .map(|run| run.controller.fill_refused(now, reason))
            .unwrap_or_default()
    };
    for notice in notices {
        let (Notice::Warning(text) | Notice::Info(text)) = notice;
        state.add_notification(text);
    }
    after_change(state);
}

/// The live test for `/api/gse/status` (`fill_dump_test`).
pub(super) fn status(state: &AppState) -> serde_json::Value {
    let rt = state.gse.lock().unwrap();
    let now = rt.now();
    let available = mode_allows(crate::runtime_mode::current());
    let Some(run) = rt.fill_dump.run.as_ref() else {
        return serde_json::json!({"version": 1, "available": available, "active": false});
    };
    let mut value = records::live(run, now);
    value["available"] = serde_json::json!(available);
    value["dump_open"] = serde_json::json!(rt.valves[2].map(|v| v.open));
    value["vent_open"] = serde_json::json!(rt.valves[1].map(|v| v.open));
    value["engine_message"] = serde_json::json!(rt.engine.status.message);
    value
}

#[cfg(test)]
#[path = "fill_dump/tests.rs"]
mod tests;
