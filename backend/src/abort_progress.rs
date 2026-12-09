//! Per-board progress of the latest operator Abort: sent, acknowledged,
//! confirmed (docs/abort-confirmation.md).
//!
//! * **sent**: the SDK took the operator Abort (the press).
//! * **acknowledged**: the board reported an Abort latch that is not tied to
//!   this press (its plain Abort push, nonce 0). It shows the board Aborted,
//!   but it could be an earlier latch.
//! * **confirmed**: the board's own report tied to this press: its Abort push
//!   echoing the stamp of one of this Abort's Aborted FLIGHT_STATE writes
//!   (`note_token`; FC, RF and PB all hold it), or its reply to a query sent
//!   after the press that reads the Abort. Nothing else confirms, so the
//!   station never shows a confirmation the board did not give.
//!
//! A push that echoes a stamp needs no query round trip: under 30-50 % radio
//! loss the round trip (query up, reply down, each waiting for its radio turn)
//! took 4-15 s, while the board's own push arrives within its first few
//! copies. The stamps are taken by the station when it builds the writes and
//! cleared at the next press, so an older Abort's push never confirms a newer
//! one.
use crate::state::AppState;
use crate::types::Board;
use std::sync::Mutex;

/// At most this many stamps per press (each Aborted FLIGHT_STATE write;
/// re-sends add more). The oldest goes first.
const MAX_TOKENS: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BoardProgress {
    acknowledged_ms: Option<u64>,
    confirmed_ms: Option<u64>,
    by_readback: bool,
}

#[derive(Clone, Debug, Default)]
struct Episode {
    epoch: u64,
    press_ms: u64,
    tokens: Vec<u64>,
    boards: [BoardProgress; 7],
}

#[cfg(not(test))]
static EPISODE: Mutex<Option<Episode>> = Mutex::new(None);
#[cfg(test)]
std::thread_local! {
    /// Per test thread: tests run in parallel and each owns its episode.
    static EPISODE: Mutex<Option<Episode>> = const { Mutex::new(None) };
}

/// The current episode, locked.
fn with_episode<R>(f: impl FnOnce(&mut Option<Episode>) -> R) -> R {
    #[cfg(not(test))]
    return f(&mut EPISODE.lock().unwrap());
    #[cfg(test)]
    return EPISODE.with(|episode| f(&mut episode.lock().unwrap()));
}

/// One board's progress in the board-abort snapshot (ms after the press).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct BoardAbortProgress {
    pub board: String,
    pub board_label: String,
    /// "sent", "acknowledged" or "confirmed".
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_ms: Option<u64>,
    /// How it was confirmed: "board_report" (its Abort push for this press)
    /// or "readback" (its reply to a query sent after the press).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_by: Option<String>,
}

/// The latest operator Abort's progress (`/api/board_abort` `abort_progress`).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct AbortProgress {
    pub epoch: u64,
    /// Station clock (unix ms) of the press.
    pub sent_ms: u64,
    pub boards: Vec<BoardAbortProgress>,
}

fn now_ms() -> u64 {
    crate::telemetry_task::get_current_timestamp_ms()
}

/// A new operator Abort `epoch` is being sent: a new episode (its stamps
/// follow). The same epoch again (a refused publish retried) keeps it.
pub(crate) fn begin(epoch: u64) {
    begin_at(epoch, now_ms());
}
fn begin_at(epoch: u64, press_ms: u64) {
    with_episode(|guard| {
        if guard.as_ref().is_some_and(|episode| episode.epoch == epoch) {
            return;
        }
        *guard = Some(Episode {
            epoch,
            press_ms,
            ..Episode::default()
        });
    })
}

/// The timestamp of one of this Abort's Aborted FLIGHT_STATE writes. A
/// board's push that echoes it confirms this press.
pub(crate) fn note_token(stamp: u64) {
    if stamp == 0 {
        return;
    }
    with_episode(|guard| {
        if let Some(episode) = guard.as_mut()
            && !episode.tokens.contains(&stamp)
        {
            if episode.tokens.len() >= MAX_TOKENS {
                episode.tokens.remove(0);
            }
            episode.tokens.push(stamp);
        }
    })
}

/// Whether `nonce` (a board status's nonce) is a stamp of this Abort.
pub(crate) fn is_token(nonce: u64) -> bool {
    nonce != 0
        && with_episode(|guard| {
            guard
                .as_ref()
                .is_some_and(|episode| episode.tokens.contains(&nonce))
        })
}

/// Boards (BOARDS mask) that confirmed the current Abort.
pub(crate) fn confirmed_mask() -> u8 {
    with_episode(|guard| {
        guard.as_ref().map_or(0, |episode| {
            episode
                .boards
                .iter()
                .enumerate()
                .filter(|(_, row)| row.confirmed_ms.is_some())
                .fold(0, |mask, (i, _)| mask | (1 << i))
        })
    })
}

/// The press of the current episode (station clock ms), if any.
pub(crate) fn press_ms() -> Option<u64> {
    with_episode(|guard| guard.as_ref().map(|episode| episode.press_ms))
}

fn update(board: Board, at_ms: u64, change: impl FnOnce(&mut BoardProgress, u64)) -> bool {
    let Some(i) = crate::board_abort::index(board) else {
        return false;
    };
    with_episode(|guard| {
        let Some(episode) = guard.as_mut() else {
            return false;
        };
        let before = episode.boards[i];
        change(
            &mut episode.boards[i],
            at_ms.saturating_sub(episode.press_ms),
        );
        episode.boards[i] != before
    })
}

/// The board's plain Abort push (not tied to this press) was taken.
pub(crate) fn note_acknowledged(state: &AppState, board: Board) {
    if update(board, now_ms(), |row, after| {
        row.acknowledged_ms.get_or_insert(after);
    }) {
        state.board_abort.changed.notify_one();
    }
}

/// The board's own report tied to this press reads the Abort: its push echoing
/// a stamp of this Abort (`readback` false) or its reply to a query sent after
/// the press (`readback` true). The first confirmation counts.
pub(crate) fn note_confirmed(state: &AppState, board: Board, readback: bool) {
    if update(board, now_ms(), |row, after| {
        row.acknowledged_ms.get_or_insert(after);
        if row.confirmed_ms.is_none() {
            row.confirmed_ms = Some(after);
            row.by_readback = readback;
        }
    }) {
        state.board_abort.changed.notify_one();
    }
}

/// The progress of the latest operator Abort, for the boards `scope` (BOARDS
/// mask) names. None before the first Abort.
pub(crate) fn snapshot(scope: u8) -> Option<AbortProgress> {
    with_episode(|guard| {
        let episode = guard.as_ref()?;
        Some(AbortProgress {
            epoch: episode.epoch,
            sent_ms: episode.press_ms,
            boards: crate::board_abort::BOARDS
                .iter()
                .enumerate()
                .filter(|(i, _)| scope & (1 << i) != 0)
                .map(|(i, board)| {
                    let row = episode.boards[i];
                    BoardAbortProgress {
                        board: board.sender_id().to_owned(),
                        board_label: board.as_str().to_owned(),
                        stage: if row.confirmed_ms.is_some() {
                            "confirmed"
                        } else if row.acknowledged_ms.is_some() {
                            "acknowledged"
                        } else {
                            "sent"
                        }
                        .to_owned(),
                        acknowledged_ms: row.acknowledged_ms,
                        confirmed_ms: row.confirmed_ms,
                        confirmed_by: row.confirmed_ms.map(|_| {
                            if row.by_readback {
                                "readback"
                            } else {
                                "board_report"
                            }
                            .to_owned()
                        }),
                    }
                })
                .collect(),
        })
    })
}

#[cfg(test)]
pub(crate) fn begin_at_for_test(epoch: u64, press_ms: u64) {
    with_episode(|guard| *guard = None);
    begin_at(epoch, press_ms);
}

#[cfg(test)]
#[path = "abort_progress_tests.rs"]
mod tests;
