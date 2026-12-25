//! Which boards the lost-board watch may lose, and the notice naming those it
//! may not because they went down after a launch. Rylan (2026-12-24): "after
//! launch and during recovery a board going down should only warn not abort,
//! abort should only happen pre-launch". The same rule holds in Normal,
//! Testing, the integrated ground test and Test Fire:
//!
//! - Before a launch every board heard since the station started can be lost,
//!   whenever it was last heard: across mode switches, resets and other
//!   automatic aborts. A board never heard is not watched.
//! - From the Launch press on ([`crate::gse::launch_happened`]: Fire committed,
//!   Launch locked by the attempt, launch, flight, landed or recovery states)
//!   a board that goes down only warns. It stays unwatched, also once Launch is
//!   unlocked again (the station's release, which Reset all boards reaches
//!   too), until it is heard again. The set lives in the supervisor, so it
//!   outlasts every run.
//! - After this watch's own automatic abort, the run that follows does not
//!   watch the boards already offline (silent for 12 s or more) at its start
//!   until they are heard in it (to-do 167, as f4bdaf95), so clearing the
//!   abort does not repeat it at once. A board still heard at that start, even
//!   one that dies at that moment, is watched. A mode switch, the end of a reset or of
//!   another automatic abort, and the station start watch every board heard.
//!
//! Only board entries are read: clients never reach the board table.
use super::*;
use std::sync::Mutex;

/// The boards that went down after a launch and have not been heard since.
#[derive(Clone, Default)]
pub(super) struct LostAfterLaunch(Arc<Mutex<HashSet<Board>>>);

pub(super) struct Armed {
    lost_after_launch: LostAfterLaunch,
    /// After this watch's own abort: the boards offline at the start and not
    /// heard in this run since.
    since_own_abort: HashSet<Board>,
    started: std::time::Instant,
}

impl Armed {
    pub(super) fn at_start(
        state: &AppState,
        lost_after_launch: &LostAfterLaunch,
        after_own_abort: bool,
    ) -> Self {
        let since_own_abort = if after_own_abort {
            read(state)
                .into_iter()
                .filter(|(_, age)| *age >= BOARD_TIMEOUT_MS)
                .map(|(board, _)| board)
                .collect()
        } else {
            HashSet::new()
        };
        Self {
            lost_after_launch: lost_after_launch.clone(),
            since_own_abort,
            started: std::time::Instant::now(),
        }
    }

    /// Once per check, before the boards are judged. The launch state is read
    /// only when a watched board is not heard, and without waiting: undecided
    /// (the launch journal busy) changes nothing this check.
    pub(super) fn update(&mut self, state: &AppState) {
        let ages = read(state);
        let run_ms = self.started.elapsed().as_millis() as u64;
        self.since_own_abort
            .retain(|board| ages.get(board).is_none_or(|age| *age > run_ms));
        let heard = |board: &Board| ages.get(board).is_some_and(|age| *age < BOARD_TIMEOUT_MS);
        let mut lost = self.lost_after_launch.0.lock().unwrap();
        lost.retain(|board| !heard(board));
        let silent: Vec<Board> = ages
            .keys()
            .filter(|board| !heard(board) && !lost.contains(board))
            .copied()
            .collect();
        if !silent.is_empty() && crate::gse::launch_happened(state) == Some(true) {
            lost.extend(silent);
        }
    }

    /// Heard since the station started, and not left out by the rules above.
    /// (Every abort check also needs the board's last-seen time.)
    pub(super) fn contains(&self, board: &Board) -> bool {
        !self.since_own_abort.contains(board) && !self.lost_after_launch(board)
    }

    pub(super) fn lost_after_launch(&self, board: &Board) -> bool {
        self.lost_after_launch.0.lock().unwrap().contains(board)
    }
}

/// Every board heard since the station started, with the ms since it was
/// last heard.
fn read(state: &AppState) -> HashMap<Board, u64> {
    let now_ms = get_current_timestamp_ms();
    let model_now_ms = crate::simulation_clock_ms();
    let boards = state.board_status.lock().unwrap();
    let mut ages = HashMap::new();
    for (board, status) in boards.iter() {
        let Some(age) = safety_liveness_age_ms(
            now_ms,
            status.last_seen_ms,
            model_now_ms,
            status.last_seen_model_ms,
        ) else {
            continue;
        };
        ages.insert(*board, age);
    }
    ages
}

/// A persistent notice naming boards; display only, dismissed when the run
/// ends.
pub(super) struct Notice {
    state: Arc<AppState>,
    text: fn(&str) -> String,
    shown: Option<(Vec<Board>, u64)>,
}

impl Notice {
    /// Boards that went down after a launch: no automatic abort for them.
    pub(super) fn after_launch(state: &Arc<AppState>) -> Self {
        Self::new(state, after_launch_text)
    }

    /// Test Fire: control boards not heard since the station started.
    pub(super) fn never_heard(state: &Arc<AppState>) -> Self {
        Self::new(state, |names| {
            format!("Disconnects are not watched until heard: {names}.")
        })
    }

    fn new(state: &Arc<AppState>, text: fn(&str) -> String) -> Self {
        Self {
            state: state.clone(),
            text,
            shown: None,
        }
    }

    /// Names the boards, sorted by name (the same order in every mode).
    pub(super) fn show(&mut self, boards: &[Board]) {
        let mut sorted = boards.to_vec();
        sorted.sort_by_key(|board| board.as_str());
        let boards = sorted.as_slice();
        if self.shown.as_ref().map_or(&[][..], |(b, _)| b.as_slice()) == boards {
            return;
        }
        if let Some((_, id)) = self.shown.take() {
            self.state.dismiss_notification(id);
        }
        if !boards.is_empty() {
            let names = boards
                .iter()
                .map(|board| board.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let id = self
                .state
                .add_notification_with_persistence((self.text)(&names), true);
            self.shown = Some((boards.to_vec(), id));
        }
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        if let Some((_, id)) = self.shown.take() {
            self.state.dismiss_notification(id);
        }
    }
}

fn after_launch_text(names: &str) -> String {
    format!("Board offline since the launch: automatic abort off until heard: {names}.")
}
