//! The reverse interlock of an OTA update: while the station updates a board,
//! it refuses the operator's valve and actuator commands to that board and
//! every GSE/fill sequence start that would command it.
//!
//! The state is set under the GSE dispatch gate before the last gate check
//! ahead of BEGIN, and it stays set until the job ends (done, failed,
//! cancelled, refused or given up). A guard clears it, so a panic or a dropped
//! task never leaves it latched. Sequence starts check it under the same
//! dispatch gate, and the controller fence (`gse::queue_controller_with_
//! launch_revision`) holds its read lock from the check to the queued packet,
//! so a command either went out before the update began or is refused.
//!
//! Never blocked: the abort-safe directions (`gse::abort_safe_control`: open
//! Vent or Dump, close Pilot, Nitrogen or Nitrous, Igniter off, the AB abort),
//! ABORT, Launch and every flight-computer command. They never take this lock.
//! A safe direction to the board being updated, or an ABORT, cancels the
//! update before its next chunk and before FINISH.
use crate::state::AppState;
use crate::types::{Board, TelemetryCommand};
use sedsnet::config::DataType;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard, Weak};
use std::time::Duration;

/// How long engaging waits for the GSE dispatch gate before refusing.
#[cfg(not(test))]
const DISPATCH_WAIT: Duration = Duration::from_secs(2);
/// Tests share the process-wide dispatch gate with every parallel GSE test.
#[cfg(test)]
const DISPATCH_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Active {
    id: u64,
    board: Board,
}

/// One per station: which board, if any, an OTA update is running on.
#[derive(Default)]
pub(crate) struct OtaInterlock {
    active: RwLock<Option<Active>>,
    /// Boards a safe direction went to since their update began. Lock-free:
    /// the safe path never waits for anything.
    safing: AtomicU16,
}

fn bit(board: Board) -> u16 {
    1 << Board::ALL
        .iter()
        .position(|candidate| *candidate == board)
        .unwrap_or(0)
}

/// The board a controller packet of `kind` is addressed to, for the kinds the
/// interlock covers (valve and actuator commands).
pub(crate) fn controller_board(kind: DataType) -> Option<Board> {
    if kind == crate::telemetry_schema::data_type("VALVE_COMMAND") {
        Some(Board::ValveBoard)
    } else if kind == crate::telemetry_schema::data_type("ACTUATOR_COMMAND") {
        Some(Board::ActuatorBoard)
    } else {
        None
    }
}

fn message(active: Option<&Active>, board: Board) -> Option<String> {
    let active = active.filter(|active| active.board == board)?;
    Some(format!(
        "firmware update {} to the {} is running; its valve, actuator and sequence commands are refused until the update ends (cancel it to take control). ABORT and the safe directions still go through and cancel it.",
        active.id,
        board.as_str()
    ))
}

/// Held by a controller command from the interlock check until its packet is
/// queued: an update cannot begin in between.
pub(crate) type Admission<'a> = RwLockReadGuard<'a, Option<Active>>;

impl OtaInterlock {
    fn read(&self) -> RwLockReadGuard<'_, Option<Active>> {
        self.active.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The running update's id and board.
    #[cfg(test)]
    pub(crate) fn active(&self) -> Option<(u64, Board)> {
        self.read().map(|active| (active.id, active.board))
    }

    /// Why a command to `board` is refused now, if an update runs on it.
    pub(crate) fn refusal(&self, board: Board) -> Option<String> {
        message(self.read().as_ref(), board)
    }

    /// Why a GSE/fill sequence start is refused now: the sequences command the
    /// Valve Board and the Actuator Board.
    pub(crate) fn sequence_refusal(&self) -> Option<String> {
        let active = self.read();
        [Board::ValveBoard, Board::ActuatorBoard]
            .into_iter()
            .find_map(|board| message(active.as_ref(), board))
    }

    /// Admits a controller packet that is not an abort-safe direction. `Ok`
    /// carries the read lock (none for kinds the interlock does not cover);
    /// keep it until the packet is queued.
    pub(crate) fn admit_controller(&self, kind: DataType) -> Result<Option<Admission<'_>>, String> {
        let Some(board) = controller_board(kind) else {
            return Ok(None);
        };
        let active = self.read();
        match message(active.as_ref(), board) {
            Some(reason) => Err(reason),
            None => Ok(Some(active)),
        }
    }

    /// An abort-safe direction of `kind` was queued. Never waits.
    pub(crate) fn note_safing(&self, kind: DataType) {
        if let Some(board) = controller_board(kind) {
            self.safing.fetch_or(bit(board), Ordering::SeqCst);
        }
    }

    pub(crate) fn safing_sent(&self, board: Board) -> bool {
        self.safing.load(Ordering::SeqCst) & bit(board) != 0
    }

    /// Marks `board` as being updated by job `id` until the guard drops.
    /// Test support: holds the write lock, as an update being engaged does.
    #[cfg(test)]
    pub(crate) fn hold_write_for_test(&self) -> std::sync::RwLockWriteGuard<'_, Option<Active>> {
        self.active.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn engage(self: &Arc<Self>, id: u64, board: Board) -> Engaged {
        let mut active = self.active.write().unwrap_or_else(PoisonError::into_inner);
        self.safing.fetch_and(!bit(board), Ordering::SeqCst);
        *active = Some(Active { id, board });
        Engaged {
            interlock: self.clone(),
            id,
        }
    }
}

/// Clears the update state when dropped: on every end of a job, a panic and a
/// dropped task included.
pub(crate) struct Engaged {
    interlock: Arc<OtaInterlock>,
    id: u64,
}

impl Drop for Engaged {
    fn drop(&mut self) {
        let mut active = self
            .interlock
            .active
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if active.is_some_and(|active| active.id == self.id) {
            *active = None;
        }
    }
}

/// What one job needs from the station: the interlock, and the station state
/// it reads to engage and to notice an ABORT (none in transfer tests).
#[derive(Clone)]
pub(crate) struct JobInterlock {
    pub(crate) interlock: Arc<OtaInterlock>,
    state: Option<Weak<AppState>>,
    /// The manual ABORT epoch when the job was admitted.
    manual_abort_epoch: u64,
    /// Why the job cancelled itself, once it did.
    stopped: Arc<OnceLock<String>>,
}

impl JobInterlock {
    pub(crate) fn for_state(state: &Arc<AppState>) -> Self {
        Self {
            interlock: state.ota_interlock.clone(),
            state: Some(Arc::downgrade(state)),
            manual_abort_epoch: state.manual_abort_intent.epoch(),
            stopped: Arc::default(),
        }
    }

    /// No station: engaging needs no dispatch gate and only safe directions
    /// noted on `interlock` stop the job.
    #[cfg(test)]
    pub(crate) fn detached(interlock: Arc<OtaInterlock>) -> Self {
        Self {
            interlock,
            state: None,
            manual_abort_epoch: 0,
            stopped: Arc::default(),
        }
    }

    /// Sets the update state under the GSE dispatch gate, so no sequence start
    /// is half admitted. Blocking: run it off the async workers.
    pub(crate) fn engage(&self, id: u64, board: Board) -> Result<Engaged, String> {
        let Some(state) = self.state.as_ref() else {
            return Ok(self.interlock.engage(id, board));
        };
        let state = state
            .upgrade()
            .ok_or("the ground station is shutting down")?;
        crate::gse::with_dispatch_gate_within(DISPATCH_WAIT, || {
            // A plumbing motion admitted before the update keeps driving the AB.
            if board == Board::ActuatorBoard
                && crate::actuator_plumbing::retract_motion_active(&state)
            {
                return Err("the plumbing retraction is still moving".to_string());
            }
            Ok(self.interlock.engage(id, board))
        })
        .unwrap_or_else(|| Err("the GSE is busy with other work; try again in a moment".into()))
    }

    /// Why the job must cancel itself: a safe direction went to its board, or
    /// an ABORT was requested or latched since it was admitted.
    pub(crate) fn stop_reason(&self, board: Board) -> Option<String> {
        if let Some(reason) = self.stopped.get() {
            return Some(reason.clone());
        }
        let reason = if self.interlock.safing_sent(board) {
            Some(format!(
                "a safe-direction command was sent to the {}",
                board.as_str()
            ))
        } else {
            self.state
                .as_ref()
                .and_then(Weak::upgrade)
                .and_then(|state| abort_reason(&state, self.manual_abort_epoch))
        }?;
        Some(self.stopped.get_or_init(|| reason).clone())
    }

    /// The reason the job cancelled itself, if it did.
    pub(crate) fn stopped(&self) -> Option<String> {
        self.stopped.get().cloned()
    }
}

fn abort_reason(state: &AppState, epoch: u64) -> Option<String> {
    if state.abort_indicator_latched() {
        return Some("the station Abort is latched".into());
    }
    // An ABORT requested but not yet published or latched counts too, also
    // one that was already pending when the job was admitted.
    if state.manual_abort_intent.pending_epoch().is_some() {
        return Some("an ABORT is pending".into());
    }
    (state.manual_abort_intent.epoch() != epoch).then(|| "an ABORT was requested".into())
}

/// Why an operator command is refused while an update runs, for the command
/// endpoints. None for ABORT, Launch, flight-computer commands, the safe
/// directions and everything else the interlock does not cover.
/// The interlock's lock is read only for a covered command: ABORT, Launch and
/// everything else return before touching it.
pub(crate) fn command_refusal(state: &AppState, cmd: &TelemetryCommand) -> Option<String> {
    enum Covered {
        Sequence,
        Board(Board),
    }
    let covered = match cmd {
        TelemetryCommand::Abort
        | TelemetryCommand::Launch
        | TelemetryCommand::GroundStationLaunch => return None,
        TelemetryCommand::StartFill
        | TelemetryCommand::FillWithRecording { .. }
        | TelemetryCommand::ContinueFillSequence
        | TelemetryCommand::ValveSelfTest
        | TelemetryCommand::NitrogenTest
        | TelemetryCommand::Turbocharge => Covered::Sequence,
        TelemetryCommand::RetractPlumbing | TelemetryCommand::IgniterSequence => {
            Covered::Board(Board::ActuatorBoard)
        }
        _ => {
            // The explicit closes share their toggle's name (as in the abort fence).
            let output = match cmd {
                TelemetryCommand::NitrogenClose => "NitrogenClose",
                TelemetryCommand::NitrousClose => "NitrousClose",
                other => crate::sequences::command_name(other),
            };
            let (kind, byte) = crate::telemetry_task::fill_output_packet(state, output)?;
            if crate::gse::abort_safe_control(kind, &[byte]) {
                return None;
            }
            Covered::Board(controller_board(kind)?)
        }
    };
    let reason = match covered {
        Covered::Sequence => state.ota_interlock.sequence_refusal(),
        Covered::Board(board) => state.ota_interlock.refusal(board),
    }?;
    Some(format!(
        "{} refused: {reason}",
        crate::sequences::command_name(cmd)
    ))
}

/// Why a GSE sequence start is refused, for the engine's own entry points.
pub(crate) fn sequence_start_refusal(state: &AppState, cmd: &TelemetryCommand) -> Option<String> {
    matches!(
        cmd,
        TelemetryCommand::StartFill
            | TelemetryCommand::ContinueFillSequence
            | TelemetryCommand::ValveSelfTest
            | TelemetryCommand::NitrogenTest
            | TelemetryCommand::Turbocharge
    )
    .then(|| state.ota_interlock.sequence_refusal())
    .flatten()
}
