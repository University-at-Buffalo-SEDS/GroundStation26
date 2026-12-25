//! Which boards one run of the lost-board watch may lose, and the notice that
//! names the boards it may not. The same rule holds in Normal, Testing, the
//! integrated ground test and Test Fire:
//!
//! - A run arms only the boards heard less than 12 s before it starts
//!   ([`ARM_ONLY_HEARD_AT_START`]). That covers the station start, a mode
//!   switch and the restart after an automatic abort or a reset. The board
//!   table outlives runs (a mode switch keeps it), so a board gone for longer
//!   only warns until it is heard again.
//! - A run that follows a mode switch also arms the boards the run before it
//!   heard at its last check. The old run notices the switch only at its next
//!   check and stops without deciding, so without this a board silent for
//!   11.7 s at the switch would reach the new run past 12 s and never be
//!   armed. Carrying the old run's last answer closes that gap exactly; a
//!   fixed allowance would depend on how long the restart takes.
//! - While no automatic abort can be claimed (another abort latched, a reset
//!   open, Launch admitted or locked, Fire committed, the launch and flight
//!   states), a board that is not heard is disarmed
//!   ([`DISARM_WHILE_CLOSED`]). When aborts open again, for example at the
//!   launch-lock release, it must be heard first.
//!
//! Only board entries are read: clients never reach the board table.
use super::*;
use std::sync::Mutex;

/// False: a run arms every board ever heard, as before review round 2.
const ARM_ONLY_HEARD_AT_START: bool = true;
/// False: a board stays armed while aborts are closed.
const DISARM_WHILE_CLOSED: bool = true;

/// The boards heard at the latest check of the current run, for the run that
/// follows a mode switch.
#[derive(Clone, Default)]
pub(super) struct Handover(Arc<Mutex<HashSet<Board>>>);

pub(super) struct Armed {
    set: HashSet<Board>,
    handover: Handover,
}

impl Armed {
    /// The boards heard within 12 s of the start of this run, and after a
    /// mode switch those the run before heard at its last check.
    pub(super) fn at_start(state: &AppState, handover: &Handover, after_switch: bool) -> Self {
        let carried = if after_switch && ARM_ONLY_HEARD_AT_START {
            handover.0.lock().unwrap().clone()
        } else {
            HashSet::new()
        };
        let mut armed = Self {
            set: carried,
            handover: handover.clone(),
        };
        let (heard, ever) = armed.read(state);
        armed.set.extend(heard);
        if !ARM_ONLY_HEARD_AT_START {
            armed.set.extend(ever);
        }
        armed
    }

    /// Once per check, before the boards are judged. The abort state is read
    /// only when an armed board is not heard, and without waiting: undecided
    /// (the launch journal busy) leaves the boards armed for the claim to
    /// decide.
    pub(super) fn update(&mut self, state: &AppState) {
        let (heard, _) = self.read(state);
        self.set.extend(heard.iter().copied());
        let stale = self.set.iter().any(|board| !heard.contains(board));
        if DISARM_WHILE_CLOSED && stale && crate::gse::automatic_abort_closed(state) == Some(true) {
            self.set.retain(|board| heard.contains(board));
        }
        *self.handover.0.lock().unwrap() = heard;
    }

    /// (boards heard less than 12 s ago, boards ever heard)
    fn read(&self, state: &AppState) -> (HashSet<Board>, HashSet<Board>) {
        let now_ms = get_current_timestamp_ms();
        let model_now_ms = crate::simulation_clock_ms();
        let boards = state.board_status.lock().unwrap();
        let mut heard = HashSet::new();
        let mut ever = HashSet::new();
        for (board, status) in boards.iter() {
            let Some(age) = safety_liveness_age_ms(
                now_ms,
                status.last_seen_ms,
                model_now_ms,
                status.last_seen_model_ms,
            ) else {
                continue;
            };
            ever.insert(*board);
            if age < BOARD_TIMEOUT_MS {
                heard.insert(*board);
            }
        }
        (heard, ever)
    }

    pub(super) fn contains(&self, board: &Board) -> bool {
        self.set.contains(board)
    }
}

/// The persistent notice naming the boards whose loss would not abort now
/// (not armed). Display only; dismissed when the run ends.
pub(super) struct NotWatched {
    state: Arc<AppState>,
    shown: Option<(Vec<Board>, u64)>,
}

impl NotWatched {
    pub(super) fn new(state: &Arc<AppState>) -> Self {
        Self {
            state: state.clone(),
            shown: None,
        }
    }

    pub(super) fn show(&mut self, waiting: &[Board]) {
        if self.shown.as_ref().map_or(&[][..], |(b, _)| b.as_slice()) == waiting {
            return;
        }
        if let Some((_, id)) = self.shown.take() {
            self.state.dismiss_notification(id);
        }
        if !waiting.is_empty() {
            let id = self
                .state
                .add_notification_with_persistence(not_watched_text(waiting), true);
            self.shown = Some((waiting.to_vec(), id));
        }
    }
}

impl Drop for NotWatched {
    fn drop(&mut self) {
        if let Some((_, id)) = self.shown.take() {
            self.state.dismiss_notification(id);
        }
    }
}

pub(super) fn not_watched_text(waiting: &[Board]) -> String {
    let names = waiting
        .iter()
        .map(|board| board.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!("Automatic abort is off until heard: {names}. Losing these boards does not abort.")
}
