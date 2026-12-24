//! Planned link outage hold (`docs/backend/link-hold.md`).
//!
//! Before the station takes the fill link down on purpose (today: a Pico-Fi
//! Install, which restarts the bridge for an estimated 20 to 60 s), it asks
//! every Valve and Actuator Board in its topology (the boards with a link-loss
//! abort) to confirm that it is at rest and hold that abort. The request is
//! one byte in the board's existing command message: `VALVE_COMMAND` /
//! `ACTUATOR_COMMAND` 18 holds, 19 cancels. The board alone decides: it
//! accepts only at rest by its own state (Startup or Idle, no Abort, no Launch
//! or sequence, nothing queued, outputs in their rest positions) and answers
//! with `UMBILICAL_STATUS` `[18, code]`.
//!
//! What it really is: at rest the boards do not trip on a link loss anyway, so
//! the hold changes no board rule or output. It is each board's own "I am at
//! rest" confirmation, which Install requires, plus a defined end and its
//! reports. It is never stored; it ends when the station link returns, after
//! 20 minutes, on any reset, when the board leaves rest, or on cancel.
//!
//! The station sends the request once per board (SEDSnet delivers it), waits
//! for every answer and lets the restart go only when every board holds;
//! otherwise it cancels the holds it got and refuses with the board's reason.
use crate::state::AppState;
use crate::types::Board;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// `VALVE_COMMAND` / `ACTUATOR_COMMAND` byte: hold the link-loss abort.
pub(crate) const HOLD: u8 = 18;
/// `VALVE_COMMAND` / `ACTUATOR_COMMAND` byte: end the hold now.
pub(crate) const CANCEL: u8 = 19;
/// `UMBILICAL_STATUS` id of the boards' hold report (`[18, code]`).
pub(crate) const REPORT_ID: u8 = 18;
/// The boards' fixed limit (`LINK_HOLD_LIMIT_MS` in their firmware).
pub(crate) const LIMIT_MS: u64 = 20 * 60 * 1000;
/// Boards with a link-loss abort (ValveBoard26, ActuatorBoard26). Other boards
/// only flag the loss (FC) or stop a test output (DAQ DAC lease).
pub(crate) const BOARDS: [Board; 2] = [Board::ValveBoard, Board::ActuatorBoard];

pub(crate) const NONE: u8 = 0;
pub(crate) const HELD: u8 = 1;

#[cfg(not(test))]
const ANSWER: Duration = Duration::from_secs(5);
#[cfg(test)]
const ANSWER: Duration = Duration::from_millis(500);
/// Right before INSTALL the holds are read twice, this far apart, so an end
/// already on its way (the board left rest, a link gap) gets in first.
const CONFIRM: Duration = Duration::from_millis(200);

/// Operator text for a board's hold report code.
pub(crate) fn describe(code: u8) -> &'static str {
    match code {
        0 => "no hold",
        1 => "held",
        2 => "ended: the station link returned",
        3 => "ended: the 20 minute limit passed",
        4 => "ended: the board left rest",
        16 => "refused: the board is not in Startup or Idle",
        17 => "refused: Abort is latched on the board",
        18 => "refused: a valve or output is not in its rest position",
        19 => "refused: a Launch, sequence, test, overpressure window or recovery is under way",
        _ => "unknown hold report",
    }
}

fn state_name(code: u8) -> &'static str {
    match code {
        NONE => "none",
        HELD => "held",
        2..=4 => "ended",
        16..=19 => "refused",
        _ => "unknown",
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    code: u8,
    at: Instant,
    at_ms: u64,
    /// When this hold was first reported, while it is held.
    held_since_ms: Option<u64>,
}

static REPORTS: LazyLock<Mutex<HashMap<(usize, Board), Entry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn key(state: &AppState) -> usize {
    std::ptr::from_ref(state) as usize
}

fn now_ms() -> u64 {
    crate::telemetry_task::get_current_timestamp_ms()
}

/// A board's hold report arrived (`UMBILICAL_STATUS` `[18, code]`).
pub(crate) fn observe(key: usize, board: Board, code: u8) {
    let now = now_ms();
    let mut reports = REPORTS.lock().unwrap_or_else(|e| e.into_inner());
    let held_since_ms = match reports.get(&(key, board)) {
        Some(Entry {
            code: HELD,
            held_since_ms,
            ..
        }) if code == HELD => *held_since_ms,
        _ => (code == HELD).then_some(now),
    };
    reports.insert(
        (key, board),
        Entry {
            code,
            at: Instant::now(),
            at_ms: now,
            held_since_ms,
        },
    );
    drop(reports);
    log::info!(
        "link hold: {} reports {} ({code})",
        board.sender_id(),
        describe(code)
    );
}

/// The `[REPORT_ID, code]` payload when `pkt` is a link-hold report.
fn report_data(pkt: &sedsnet::packet::Packet) -> Option<Vec<u8>> {
    let data = pkt.data_as_u8().ok()?;
    (data.len() == 2 && data[0] == REPORT_ID).then(|| data.to_vec())
}

/// True when `pkt` is a link-hold report. For the later telemetry path, which
/// sees a packet ingress already observed (`observe_packet`): it only keeps
/// the report out of the parse errors, without observing or logging it again.
pub(crate) fn is_report(pkt: &sedsnet::packet::Packet) -> bool {
    report_data(pkt).is_some()
}

/// Takes a hold report out of the `UMBILICAL_STATUS` stream; false for every
/// other packet, which goes on as before.
pub(crate) fn observe_packet(state: &AppState, pkt: &sedsnet::packet::Packet) -> bool {
    let Some(data) = report_data(pkt) else {
        return false;
    };
    match state.board_from_network_sender(pkt.sender()) {
        Some(board) if BOARDS.contains(&board) => observe(key(state), board, data[1]),
        _ => log::warn!("link hold report from {} ignored", pkt.sender()),
    }
    true
}

/// One board's hold, for `GET /api/firmware/targets` and the job notes.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct BoardHold {
    pub board: &'static str,
    /// `held`, `ended`, `refused` or `none`.
    pub state: &'static str,
    pub code: u8,
    pub reason: &'static str,
    pub reported_at_ms: u64,
    /// Latest time the board's own 20 minute limit ends it (first `held`
    /// report + 20 min; the board started counting at or before that).
    pub expires_at_ms: Option<u64>,
    /// Held and before `expires_at_ms`.
    pub active: bool,
}

fn board_hold(board: Board, entry: &Entry, now: u64) -> BoardHold {
    let expires_at_ms = entry.held_since_ms.map(|since| since + LIMIT_MS);
    BoardHold {
        board: board.sender_id(),
        state: state_name(entry.code),
        code: entry.code,
        reason: describe(entry.code),
        reported_at_ms: entry.at_ms,
        expires_at_ms,
        active: expires_at_ms.is_some_and(|end| now < end),
    }
}

/// The last hold report of each board that sent one.
pub(crate) fn snapshot_key(key: usize) -> Vec<BoardHold> {
    let now = now_ms();
    let reports = REPORTS.lock().unwrap_or_else(|e| e.into_inner());
    BOARDS
        .iter()
        .filter_map(|board| {
            reports
                .get(&(key, *board))
                .map(|entry| board_hold(*board, entry, now))
        })
        .collect()
}

pub(crate) fn snapshot(state: &AppState) -> Vec<BoardHold> {
    snapshot_key(key(state))
}

type Boards = Arc<dyn Fn() -> Result<Vec<Board>, String> + Send + Sync>;
/// The boards to ask: every Valve and Actuator Board in the station's
/// topology or heard this session (`age_ms` is some). A topology route
/// expires 30 s after the board's last announcement and a restarted station
/// starts with none, so the topology alone can miss a board. Each such board
/// must have been heard recently and be reachable through the topology;
/// otherwise the hold is refused with the reason.
///
/// A board heard this session never expires from this list: one that went
/// silent may still hear the station (only its uplink lost), so it refuses
/// Install until it is heard again or the station restarts. The refusal says
/// so (`UNTIL`).
const UNTIL: &str = " (a board heard this session counts until it is heard again or the station restarts: an unplugged board blocks Install until then)";

fn known_boards(
    known: impl Fn(Board) -> bool,
    recent: impl Fn(Board) -> bool,
    age_ms: impl Fn(Board) -> Option<u64>,
) -> Result<Vec<Board>, String> {
    let mut boards = Vec::new();
    for board in BOARDS {
        let routed = known(board);
        let age = age_ms(board);
        if !routed && age.is_none() {
            continue;
        }
        let why = if routed {
            "is in the station's topology"
        } else {
            "was heard this session"
        };
        // A board known only from this session: say how it stops counting.
        let until = if routed { "" } else { UNTIL };
        if !recent(board) {
            return Err(match age {
                Some(age) => format!(
                    "the {} {why} but not heard for {} s; every Valve and Actuator Board must answer the link hold{until}",
                    board.as_str(),
                    age / 1000
                ),
                None => format!(
                    "the {} {why} but has not been heard; every Valve and Actuator Board must answer the link hold{until}",
                    board.as_str()
                ),
            });
        }
        if !routed {
            return Err(format!(
                "the {} {why} but the station's topology has no route to it, so the link hold cannot reach it{until}",
                board.as_str()
            ));
        }
        boards.push(board);
    }
    Ok(boards)
}

/// The boards to ask on this station: see `known_boards`. Without the
/// topology router the hold cannot reach any board, so it is refused.
fn station_boards(
    router: Option<&dyn Fn(Board) -> bool>,
    recent: impl Fn(Board) -> bool,
    age_ms: impl Fn(Board) -> Option<u64>,
) -> Result<Vec<Board>, String> {
    let Some(router) = router else {
        return Err(
            "the station has no hardware command router, so the link hold cannot reach the Valve and Actuator Boards".into(),
        );
    };
    known_boards(router, recent, age_ms)
}

type Sender = Arc<dyn Fn(Board, u8) -> Result<(), String> + Send + Sync>;

/// Who to hold and how to reach them.
#[derive(Clone)]
pub(crate) struct Holder {
    key: usize,
    boards: Boards,
    send: Sender,
}

impl Holder {
    /// No board to hold (tests of other parts).
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self::new(0, Arc::new(|| Ok(Vec::new())), Arc::new(|_, _| Ok(())))
    }

    pub(crate) fn new(key: usize, boards: Boards, send: Sender) -> Self {
        Self { key, boards, send }
    }

    /// Every Valve and Actuator Board in this station's topology or heard
    /// this session; each must have been heard within
    /// `BOARD_SEEN_TIMEOUT_MS` and be routable. The RRLS holds nothing; a
    /// station without the hardware router refuses.
    pub(crate) fn for_state(state: Arc<AppState>) -> Self {
        let key = key(&state);
        let seen = state.clone();
        let boards: Boards = Arc::new(move || {
            if crate::rrls::is_rrls() {
                return Ok(Vec::new());
            }
            let router = seen.topology_router.get();
            let routed = |board: Board| {
                router.is_some_and(|r| r.resolve_hostname(board.sender_id()).is_some())
            };
            station_boards(
                router
                    .is_some()
                    .then_some(&routed as &dyn Fn(Board) -> bool),
                |board| seen.operational_board_recent(board, crate::state::BOARD_SEEN_TIMEOUT_MS),
                |board| {
                    seen.board_status_snapshot(now_ms())
                        .boards
                        .iter()
                        .find(|status| status.board == board)
                        .and_then(|status| status.age_ms)
                },
            )
        });
        let send: Sender = Arc::new(move |board, code| {
            let router = state
                .topology_router
                .get()
                .ok_or("no hardware command router")?;
            let data_type = crate::telemetry_schema::data_type(if board == Board::ValveBoard {
                "VALVE_COMMAND"
            } else {
                "ACTUATOR_COMMAND"
            });
            crate::telemetry_task::queue_controller_command(router, data_type, &[code])
                .map_err(|e| format!("{e:?}"))
        });
        Self::new(key, boards, send)
    }

    fn latest(&self, board: Board) -> Option<Entry> {
        REPORTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(self.key, board))
            .copied()
    }

    /// Asks every connected board to hold, once, and waits for every answer.
    /// Ok with the boards that hold (possibly none); Err with the reason,
    /// after cancelling the holds already asked for.
    pub(crate) async fn hold(&self) -> Result<Vec<Board>, String> {
        let boards = (self.boards)()?;
        let asked_at = Instant::now();
        let mut asked = Vec::new();
        for board in &boards {
            if let Err(e) = (self.send)(*board, HOLD) {
                self.cancel(&asked);
                return Err(format!(
                    "the link hold could not be sent to the {}: {e}",
                    board.as_str()
                ));
            }
            asked.push(*board);
        }
        let deadline = asked_at + ANSWER;
        loop {
            let mut waiting = None;
            for board in &boards {
                match self.latest(*board).filter(|e| e.at >= asked_at) {
                    Some(entry) if entry.code == HELD => {}
                    Some(entry) => {
                        self.cancel_open(&boards, asked_at);
                        return Err(format!(
                            "the {} did not confirm rest for the link hold ({})",
                            board.as_str(),
                            describe(entry.code)
                        ));
                    }
                    None => waiting = Some(*board),
                }
            }
            let Some(board) = waiting else {
                return Ok(boards);
            };
            if Instant::now() >= deadline {
                self.cancel_open(&boards, asked_at);
                return Err(format!(
                    "the {} did not answer the link hold within {} s",
                    board.as_str(),
                    ANSWER.as_secs_f32()
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Every board in `boards` still reports its hold.
    pub(crate) fn still_held(&self, boards: &[Board]) -> Result<(), String> {
        for board in boards {
            let code = self.latest(*board).map_or(NONE, |e| e.code);
            if code != HELD {
                return Err(format!(
                    "the {} no longer confirms rest for the link hold ({})",
                    board.as_str(),
                    describe(code)
                ));
            }
        }
        Ok(())
    }

    /// Right before INSTALL: every hold is still reported, and again
    /// `CONFIRM` later.
    pub(crate) async fn confirm(&self, boards: &[Board]) -> Result<(), String> {
        self.still_held(boards)?;
        if boards.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(CONFIRM).await;
        self.still_held(boards)
    }

    /// After a refusal or silence: cancels the boards that hold or did not
    /// answer, never the one that refused (its reason stays shown, and it
    /// gets no second packet).
    fn cancel_open(&self, boards: &[Board], asked_at: Instant) {
        let open: Vec<Board> = boards
            .iter()
            .copied()
            .filter(|board| {
                self.latest(*board)
                    .filter(|entry| entry.at >= asked_at)
                    .is_none_or(|entry| entry.code == HELD)
            })
            .collect();
        self.cancel(&open);
    }

    /// Ends the holds now (best effort: a board also ends it by itself).
    pub(crate) fn cancel(&self, boards: &[Board]) {
        for board in boards {
            if let Err(e) = (self.send)(*board, CANCEL) {
                log::warn!("link hold cancel to {} not sent: {e}", board.sender_id());
            }
        }
    }

    /// One line per held board for the job notes.
    pub(crate) fn notes(&self, boards: &[Board]) -> Vec<String> {
        let now = now_ms();
        snapshot_key(self.key)
            .into_iter()
            .filter(|hold| boards.iter().any(|b| b.sender_id() == hold.board))
            .map(|hold| match hold.expires_at_ms {
                Some(end) => format!(
                    "link hold: {} confirms rest for at most {} s more (until {end} ms)",
                    hold.board,
                    end.saturating_sub(now) / 1000
                ),
                None => format!("link hold: {} {}", hold.board, hold.reason),
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "link_hold_tests.rs"]
pub(crate) mod tests;
