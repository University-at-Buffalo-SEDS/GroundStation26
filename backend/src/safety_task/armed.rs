//! Which boards one run of the lost-board watch may lose. The same rule holds
//! in Normal, Testing, the integrated ground test and Test Fire:
//!
//! - A run arms only the boards heard less than 12 s before it starts. That
//!   covers the station start, a mode switch and the restart after an
//!   automatic abort. The board table outlives runs (a mode switch keeps it),
//!   so a board gone for longer only warns until it is heard again.
//! - While no automatic abort can be claimed (another abort latched, a reset
//!   open, Launch admitted or locked, Fire committed, the launch and flight
//!   states), a board that is not heard is disarmed. When aborts open again,
//!   for example at the launch-lock release, it must be heard first.
//!
//! Only board entries are read: clients never reach the board table.
use super::*;

pub(super) struct Armed(HashSet<Board>);

impl Armed {
    /// The boards heard within 12 s of the start of this run.
    pub(super) fn at_start(state: &AppState) -> Self {
        let mut armed = Self(HashSet::new());
        armed.update_with(state, false);
        armed
    }

    /// Once per check, before the boards are judged. Holds no lock while it
    /// reads the abort state, and the board table only for the update.
    pub(super) fn update(&mut self, state: &AppState) {
        let closed = crate::gse::automatic_abort_closed(state) == Some(true);
        self.update_with(state, closed);
    }

    fn update_with(&mut self, state: &AppState, closed: bool) {
        let now_ms = get_current_timestamp_ms();
        let model_now_ms = crate::simulation_clock_ms();
        let boards = state.board_status.lock().unwrap();
        for (board, status) in boards.iter() {
            let heard = safety_liveness_age_ms(
                now_ms,
                status.last_seen_ms,
                model_now_ms,
                status.last_seen_model_ms,
            )
            .is_some_and(|age| age < BOARD_TIMEOUT_MS);
            if heard {
                self.0.insert(*board);
            } else if closed {
                self.0.remove(board);
            }
        }
    }

    pub(super) fn contains(&self, board: &Board) -> bool {
        self.0.contains(board)
    }
}
