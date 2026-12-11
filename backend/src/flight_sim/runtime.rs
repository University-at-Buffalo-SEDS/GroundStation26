//! Simulator runtime: model reports and the simulator task.

use super::*;

pub(crate) fn model_report_is_old(
    origin: crate::testing_board_lifecycle::ReportOrigin,
    source: crate::network_stamp::Stamp,
) -> bool {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return false;
    }
    sim()
        .try_lock()
        .is_ok_and(|model| model.recovery.report_is_old_at(origin, source))
}
pub(crate) fn observe_model_clock(utc: Option<u64>) {
    if crate::runtime_mode::is_testing() && crate::testing_board_lifecycle::eligible() {
        sim().lock().unwrap().recovery.observe_clock(utc);
    }
}
pub(crate) fn initialize_model_owners(
    state: &crate::state::AppState,
    actual_abort: u8,
    unknown: u8,
) {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::eligible() {
        return;
    }
    let (closed, boundary) = {
        let store = state.launch_history.lock().unwrap();
        (
            store.automatic_actions_inhibited()
                || store.recovery_pending().is_some_and(|p| !p.published),
            store.completed_abort_boundary().unwrap_or_default(),
        )
    };
    let (live_aborted, _) = state.board_abort.masks();
    let aborted = actual_abort | live_aborted;
    let manual = state.manual_abort_intent.pending_epoch().is_some();
    let mut model = sim().lock().unwrap();
    model.recovery.initialize_boot(
        if closed || manual { 0x7f } else { aborted },
        aborted,
        unknown,
        boundary,
    );
    for board in crate::testing_board_lifecycle::BOARDS {
        if model.recovery.blocked(board) {
            model.stop_modeled_outputs(board, 0);
        }
    }
}
pub(crate) fn receive_model_packet(
    board: Board,
    packet: &Packet,
    sample: crate::testing_board_lifecycle::ClockSample,
) -> TelemetryResult<Option<Packet>> {
    use crate::testing_board_lifecycle::Action;
    if !crate::runtime_mode::is_testing() {
        return Ok(None);
    }
    let observed_utc = sample.current();
    if !crate::testing_board_lifecycle::enabled() {
        // A constructed but unselected Dummy is not application proof.
        let p = packet.payload();
        if packet.data_type() != crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST")
            || p.len() != 32
            || p[0] != 1
            || p[1] != 0
            || packet.sender() != "GS"
        {
            return Ok(None);
        }
        let mut wire = [0; 40];
        wire[0] = 1;
        wire[1] = 7;
        wire[2] = 255;
        wire[4..12].copy_from_slice(&p[4..12]);
        wire[32..40].copy_from_slice(&p[24..32]);
        return crate::testing_board_lifecycle::status_packet(board, wire, observed_utc).map(Some);
    }
    let mut model = sim().lock().unwrap();
    let observed_utc = sample.current();
    let decision = model.recovery.receive(board, packet, observed_utc);
    match decision.action {
        Action::None => {}
        Action::Stop => {
            model.stop_modeled_outputs_at(board, observed_utc, get_current_timestamp_ms())
        }
        Action::Ordinary(ty, value) => model.apply_modeled_packet_at(
            board,
            ty,
            value,
            packet.timestamp(),
            observed_utc,
            get_current_timestamp_ms(),
        ),
    }
    let wire = decision.reply.map(|reply| {
        model
            .recovery
            .status(board, reply, model.modeled_outputs(board), observed_utc)
    });
    drop(model);
    wire.map(|wire| crate::testing_board_lifecycle::status_packet(board, wire, observed_utc))
        .transpose()
}
pub(crate) fn service_model_recovery(
    sample: crate::testing_board_lifecycle::ClockSample,
    boards: &[Board],
) -> TelemetryResult<Vec<(Board, Packet)>> {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return Ok(Vec::new());
    }
    // No wait can turn an old clock observation into fresh authorization.
    let Ok(mut model) = sim().try_lock() else {
        return Ok(Vec::new());
    };
    let jobs = model.recovery.ready_jobs();
    let mut replies = Vec::new();
    for (board, intent) in jobs {
        if !boards.contains(&board) {
            continue;
        }
        let observed_utc = sample.current();
        if model.recovery.ticket_current(board, &intent, observed_utc) {
            model.stop_modeled_outputs_at(board, observed_utc, get_current_timestamp_ms());
        }
        let reply = model.recovery.finish(board, &intent, sample.current());
        if reply.result == 0 {
            model.retire_completed_reports(board, intent.source);
        }
        replies.push((
            board,
            model
                .recovery
                .status(board, reply, model.modeled_outputs(board), observed_utc),
        ));
    }
    drop(model);
    replies
        .into_iter()
        .map(|(board, wire)| {
            crate::testing_board_lifecycle::status_packet(board, wire, sample.current())
                .map(|packet| (board, packet))
        })
        .collect()
}
pub(crate) fn handle_command_stamped(
    cmd: &TelemetryCommand,
    source: u64,
    observed_utc: u64,
) -> bool {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return false;
    }
    let mut model = sim().lock().unwrap();
    let boards: &[Board] = if matches!(cmd, TelemetryCommand::RetractPlumbing) {
        &[Board::ActuatorBoard]
    } else {
        &[
            Board::ActuatorBoard,
            Board::ValveBoard,
            Board::FlightComputer,
        ]
    };
    if boards
        .iter()
        .any(|b| !model.recovery.source_allowed(*b, source, observed_utc))
    {
        return false;
    }
    let accepted = model.apply_command(cmd, source);
    if accepted && matches!(cmd, TelemetryCommand::Launch) {
        for &board in boards {
            model.recovery.note_launch(board);
        }
    }
    accepted
}
/// Prepared outside App/Stop/SDK gates; no packet or state authority is minted.
pub(crate) struct PreparedAutomaticReadiness {
    pub(super) model: Option<&'static Mutex<FlightSimState>>,
}
pub(crate) struct AutomaticReadinessGuard<'a> {
    pub(super) model: Option<std::sync::MutexGuard<'a, FlightSimState>>,
}
pub(crate) fn prepare_automatic_readiness() -> PreparedAutomaticReadiness {
    PreparedAutomaticReadiness {
        model: (crate::runtime_mode::is_testing() && sim_mode_enabled()).then(sim),
    }
}
impl PreparedAutomaticReadiness {
    pub(crate) fn try_guard(&self) -> Option<AutomaticReadinessGuard<'_>> {
        {
            let model = match self.model {
                None => None,
                Some(model) => {
                    let model = model.try_lock().ok()?;
                    if !matches!(model.flight_state, FlightState::Startup | FlightState::Idle)
                        || model.launch_sequence_started_ms.is_some()
                        || model.actuator_igniter_sequence_started_ms.is_some()
                        || model.launch_time_ms.is_some()
                    {
                        return None;
                    }
                    Some(model)
                }
            };
            Some(AutomaticReadinessGuard { model })
        }
    }
}
impl AutomaticReadinessGuard<'_> {
    /// Scalar assignments only. No queue/schema/clock/provider or packet build.
    pub(crate) fn admitted(&mut self) {
        if let Some(model) = self.model.as_mut() {
            if model.flight_state == FlightState::Startup {
                model.flight_state = FlightState::Idle;
                model.saw_dump_open_after_n2 = false;
                model.saw_dump_closed_after_n2 = false;
                model.nitrous_fill_started_ms = None;
            }
            model.automatic_idle_volatile = true;
        }
    }
}
/// Purely visual/model projection of a GS automatic prelaunch phase. It cannot
/// note per-board state, construct an FC Packet or change any motion/Launch owner.
pub(crate) struct PreparedAutomaticPhase {
    pub(super) model: Option<&'static Mutex<FlightSimState>>,
    pub(super) expected: FlightState,
    pub(super) target: FlightState,
}
pub(crate) struct AutomaticPhaseGuard<'a> {
    pub(super) model: Option<std::sync::MutexGuard<'a, FlightSimState>>,
    pub(super) target: FlightState,
}
pub(crate) fn prepare_automatic_phase(
    expected: crate::types::FlightState,
    target: crate::types::FlightState,
) -> PreparedAutomaticPhase {
    PreparedAutomaticPhase {
        model: if crate::runtime_mode::is_testing() {
            let allowed = crate::testing_board_lifecycle::enabled();
            (allowed && sim_mode_enabled()).then(sim)
        } else {
            None
        },
        expected,
        target,
    }
}
impl PreparedAutomaticPhase {
    pub(crate) fn try_guard(&self) -> Option<AutomaticPhaseGuard<'_>> {
        {
            let model = match self.model {
                None => None,
                Some(model) => {
                    let model = model.try_lock().ok()?;
                    let matches = model.flight_state == self.expected
                        || (self.expected == FlightState::Startup
                            && model.flight_state == FlightState::Idle);
                    if !matches
                        || model.launch_time_ms.is_some()
                        || model.launch_sequence_started_ms.is_some()
                        || model.actuator_igniter_sequence_started_ms.is_some()
                    {
                        return None;
                    }
                    Some(model)
                }
            };
            Some(AutomaticPhaseGuard {
                model,
                target: self.target,
            })
        }
    }
}
impl AutomaticPhaseGuard<'_> {
    pub(crate) fn admitted(&mut self) {
        if let Some(model) = self.model.as_mut() {
            model.flight_state = self.target;
            if self.target != FlightState::FillTest {
                model.saw_dump_open_after_n2 = false;
                model.saw_dump_closed_after_n2 = false;
            }
            if !matches!(self.target, FlightState::NitrousFill | FlightState::Armed) {
                model.nitrous_fill_started_ms = None;
            }
            model.automatic_idle_volatile = true;
        }
    }
}
