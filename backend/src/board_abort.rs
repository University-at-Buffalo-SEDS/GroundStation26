//! Retained actual-board Abort observations. This is a new-launch interlock,
//! never an emergency command producer or authority to clear the manual latch.
use crate::{
    state::AppState,
    types::{Board, FlightState},
};
use serde::{Deserialize, Serialize};
use std::sync::{
    Mutex,
    atomic::{AtomicU8, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
mod discovery_refresh;

mod runtime;
mod services;
pub(crate) use services::*;

pub(crate) const BOARDS: [Board; 7] = [
    Board::RFBoard,
    Board::FlightComputer,
    Board::PowerBoard,
    Board::ActuatorBoard,
    Board::ValveBoard,
    Board::GatewayBoard,
    Board::DaqBoard,
];
/// RF, FC and PB in BOARDS order.
const AV_BAY_MASK: u8 = 0b111;
pub(crate) const PROOF_TTL: Duration = Duration::from_secs(10);
/// Wall-clock proof window; stretched only by a simulator build (`sim_freshness`).
fn proof_ttl() -> Duration {
    crate::sim_freshness::wall(PROOF_TTL)
}
/// A retained Abort blocks Launch only while its board is on the network. The
/// row and its alert stay until a fresh non-Abort proof; an absent board just
/// cannot veto Launch, since it could never report the proof that clears it.
const ABORT_PRESENCE_TTL: Duration = Duration::from_millis(crate::state::BOARD_SEEN_TIMEOUT_MS);
pub(crate) fn board_names(mask: u8) -> String {
    BOARDS
        .into_iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, b)| b.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}
pub(crate) fn capture_launch_revision(
    state: &AppState,
    command: &crate::types::TelemetryCommand,
) -> Option<u64> {
    if crate::operator_phase::is_local(command) {
        return None;
    }
    capture_launch_revision_named(state, crate::sequences::command_name(command))
}
pub(crate) fn capture_launch_revision_named(state: &AppState, name: &str) -> Option<u64> {
    if state.shutdown_requested.load(Ordering::Acquire) || blocked_message(state).is_some() {
        return None;
    }
    if !launch_command(name) {
        return None;
    }
    synchronize_stop_revision(state);
    let seen = present_mask(state);
    let register = state.board_abort.register.lock().unwrap();
    let active = Runtime::launch_abort_mask_at(&register, seen, Instant::now());
    (active == 0 && register.abort_revision != u64::MAX).then_some(register.abort_revision)
}
pub(crate) fn validate_launch_revision(
    state: &AppState,
    revision: Option<u64>,
) -> Result<u64, String> {
    synchronize_stop_revision(state);
    if let Some(message) = blocked_message(state) {
        return Err(message);
    }
    let Some(revision) = revision.filter(|r| *r != u64::MAX) else {
        return Err("Launch origin is missing or was captured while a board reported Abort. Check readiness and make a new explicit request.".into());
    };
    if revision != state.board_abort.abort_revision() {
        return Err("A board Abort superseded this queued launch intent. Check readiness and make a new explicit request.".into());
    }
    Ok(revision)
}
/// Stop retention remains independent: synchronization happens only on
/// launch/readiness consumers. Sample intent locks before taking the board
/// gate, and release both before any board lock or SDK call.
pub(crate) fn synchronize_stop_revision(state: &AppState) {
    let epochs = (
        state.manual_abort_intent.epoch(),
        state.deferred_abort.manual_epoch(),
    );
    let mut register = state.board_abort.register.lock().unwrap();
    if register.history_frozen || register.stop_epochs == epochs {
        return;
    }
    register.stop_epochs = epochs;
    register.abort_revision = if epochs.0 == u64::MAX || epochs.1 == u64::MAX {
        u64::MAX
    } else {
        register.abort_revision.saturating_add(1)
    };
    state
        .board_abort
        .abort_counter
        .store(register.abort_revision, Ordering::Release);
    register.version = register.version.saturating_add(1);
    drop(register);
    state.board_abort.notify_changed();
}
pub(crate) fn controller_can_launch(kind: sedsnet::config::DataType, payload: &[u8]) -> bool {
    if kind != crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
        return false;
    }
    if payload == [crate::rocket_commands::FlightComputerCommands::Launch as u8] {
        return true;
    }
    if crate::runtime_mode::is_hitl()
        && (payload == [crate::rocket_commands::FlightComputerCommands::AdvanceFlightState as u8]
            || payload == [crate::rocket_commands::FlightComputerCommands::RewindFlightState as u8])
    {
        return true;
    }
    false
}
fn unreset_message(mask: u8) -> String {
    format!(
        "Launch locked: {} missed the last reset. Use Reset all boards.",
        board_names(mask)
    )
}
// Safety catalog (About safety): launch-board-abort, launch-lock-reset. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn blocked_message(state: &AppState) -> Option<String> {
    let seen = present_mask(state);
    let register = state.board_abort.register.lock().unwrap();
    if state.shutdown_requested.load(Ordering::Acquire) || register.history_frozen {
        return Some("Ground station is shutting down".into());
    }
    if !crate::runtime_mode::is_hitl()
        && let Some(error) = state.board_abort.history_failure()
    {
        return Some(format!("Abort history unavailable: {error}"));
    }
    let mask = Runtime::launch_abort_mask_at(&register, seen, Instant::now());
    if mask != 0 {
        return Some(format!(
            "Launch disabled: {} report Abort.",
            board_names(mask)
        ));
    }
    let unreset = register.unreset & seen;
    if unreset != 0 {
        return Some(unreset_message(unreset));
    }
    let unknown = required_unknown_mask(state, register.history_unknown);
    (unknown != 0).then(|| {
        format!(
            "Fresh actual state required because saved history is missing or was not clean for {}.",
            board_names(unknown)
        )
    })
}

pub(crate) fn index(board: Board) -> Option<usize> {
    BOARDS.iter().position(|b| *b == board)
}
#[derive(Clone, Copy, Default)]
struct Record {
    aborted: bool,
    abort_revision: u64,
    last_abort: Option<Instant>,
    last_local_abort: Option<Instant>,
    first_abort_ms: u64,
    alert_episode: Option<AlertEpisode>,
    accepted_non_abort: bool,
    proof_after: Option<Instant>,
    proof_boot: u64,
    proof_epoch: u32,
    proof_nonce: u64,
    /// Issue time of the latest query whose validated reply proved the board
    /// out of Abort. Cleared by any later Abort; only ever moves forward.
    non_abort_query_after: Option<Instant>,
}
/// Process-local diagnostic chronology only. These tokens never cross the wire
/// or restore current proof from disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AlertEpisode {
    pub(crate) ordinal: u64,
    pub(crate) first_abort_ms: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AlertEdgeKind {
    Raised,
    AcceptedExit,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AlertEdge {
    pub(crate) ordinal: u64,
    pub(crate) board: crate::alert_conditions::BoardKey,
    pub(crate) episode: Option<AlertEpisode>,
    pub(crate) kind: AlertEdgeKind,
    pub(crate) at_ms: u64,
}
const ALERT_EDGE_CAPACITY: usize = 64;
struct AlertEdges {
    next: u64,
    entries: [Option<AlertEdge>; ALERT_EDGE_CAPACITY],
    len: usize,
    incomplete: bool,
}
impl Default for AlertEdges {
    fn default() -> Self {
        Self {
            next: 0,
            entries: [None; ALERT_EDGE_CAPACITY],
            len: 0,
            incomplete: false,
        }
    }
}
impl AlertEdges {
    fn push(
        &mut self,
        board: Board,
        kind: AlertEdgeKind,
        episode: Option<AlertEpisode>,
        at_ms: u64,
        original_first_ms: Option<u64>,
    ) -> Option<AlertEpisode> {
        let Some(next) = self.next.checked_add(1).filter(|value| *value != u64::MAX) else {
            self.incomplete = true;
            return None;
        };
        self.next = next;
        let episode = if kind == AlertEdgeKind::Raised {
            Some(AlertEpisode {
                ordinal: next,
                first_abort_ms: original_first_ms.unwrap_or(at_ms),
            })
        } else {
            episode
        };
        if let Some(key) = crate::alert_conditions::BoardKey::from_sender(board.sender_id()) {
            if self.len < ALERT_EDGE_CAPACITY {
                self.entries[self.len] = Some(AlertEdge {
                    ordinal: next,
                    board: key,
                    episode,
                    kind,
                    at_ms,
                });
                self.len += 1;
            } else {
                self.incomplete = true;
            }
        } else {
            self.incomplete = true;
        }
        episode
    }
}
#[derive(Default)]
struct Register {
    /// Boards the last operator reset could not reach. RAM only.
    unreset: u8,
    version: u64,
    abort_revision: u64,
    stop_epochs: (u64, u64),
    reset_policy_revision: u64,
    rows: [Record; 7],
    history_unknown: u8,
    history_enrolled: u8,
    history_frozen: bool,
    alert_edges: AlertEdges,
}
/// Process-local scoped-reset selection context, never restored board proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResetContext {
    policy_revision: u64,
    episodes: [Option<AlertEpisode>; 7],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutomaticAdmissionError {
    Busy,
    Changed,
    ActiveAbort,
    Unavailable,
}

#[derive(Default)]
pub(crate) struct Runtime {
    register: Mutex<Register>,
    abort_counter: AtomicU64,
    demand: AtomicU8,
    /// The station just sent an operator Abort; see `board_recovery::abort_confirm`.
    abort_sent: std::sync::atomic::AtomicBool,
    pub(crate) changed: std::sync::Arc<Notify>,
    pub(crate) query_needed: Notify,
    history: Option<crate::board_abort_history_writer::Publisher>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ActiveError {
    pub source: String,
    pub board: String,
    pub board_label: String,
    pub timestamp_ms: u64,
    pub message: String,
    #[serde(default = "launch_gate_default")]
    pub launch_blocking: bool,
    /// The operator may dismiss it from the error list: any board's Abort in
    /// HITL, where boards are often off the bench. Display only.
    #[serde(default)]
    pub dismissible: bool,
}
fn launch_gate_default() -> bool {
    true
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub version: u64,
    pub active_errors: Vec<ActiveError>,
    pub required_boards: Vec<String>,
    pub missing_required_state: Vec<String>,
    #[serde(default)]
    pub retraction: Option<crate::actuator_plumbing::RetractionGate>,
    #[serde(default)]
    pub history_unknown_boards: Vec<String>,
    #[serde(default)]
    pub history_error: Option<String>,
    #[serde(default = "launch_gate_default")]
    pub history_blocks_launch: bool,
    /// Times the station has re-sent the operator Abort because an AV-bay
    /// board has not read it back yet (`manual_abort_resend`); absent when none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort_resends: Option<u32>,
    /// The latest operator Abort's per-board progress (sent, acknowledged,
    /// confirmed) while the station is Aborted; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort_progress: Option<crate::abort_progress::AbortProgress>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            version: 0,
            active_errors: Vec::new(),
            required_boards: Vec::new(),
            missing_required_state: Vec::new(),
            retraction: None,
            history_unknown_boards: Vec::new(),
            history_error: None,
            history_blocks_launch: true,
            abort_resends: None,
            abort_progress: None,
        }
    }
}
impl Runtime {
    /// Record which boards a completed reset covered. Others in this mode's scope
    /// keep Launch locked while present, until reset or seen rebooted to Startup.
    pub(crate) fn note_reset_completed(&self, reset: u8) {
        let scope = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode());
        let mut register = self.register.lock().unwrap();
        register.unreset = scope & !reset;
        register.version = register.version.saturating_add(1);
        drop(register);
        self.changed.notify_waiters();
    }
}

#[cfg(test)]
mod reset_scope_context_tests {
    use super::*;
    #[test]
    fn ignition_pair_lease_survives_healthy_two_second_refresh_but_expires_at_ten() {
        let runtime = Runtime::default();
        let start = Instant::now();
        for board in [Board::ActuatorBoard, Board::ValveBoard] {
            runtime.observe_status(
                board,
                7,
                1,
                22,
                Some(1),
                false,
                true,
                start,
                runtime.query_revision(board),
                start,
                100,
            );
        }
        {
            let register = runtime.register.lock().unwrap();
            assert_eq!(
                Runtime::masks_at(&register, start + Duration::from_secs(3)).1
                    & crate::ignition_pair::REQUIRED_MASK,
                crate::ignition_pair::REQUIRED_MASK
            );
            assert_eq!(
                Runtime::masks_at(&register, start + PROOF_TTL).1
                    & crate::ignition_pair::REQUIRED_MASK,
                crate::ignition_pair::REQUIRED_MASK
            );
            assert_eq!(
                PROOF_TTL,
                Duration::from_secs(10),
                "the launch and ignition-pair proof window"
            );
            assert_eq!(
                Runtime::masks_at(&register, start + Duration::from_millis(10_001)).1
                    & crate::ignition_pair::REQUIRED_MASK,
                0
            );
        }
        runtime.observe_abort(Board::ActuatorBoard, start + Duration::from_millis(1), 101);
        assert!(!runtime.ignition_pair_current());
    }

    #[test]
    fn same_abort_episode_and_accepted_exit_preserve_original_selection_but_new_episode_does_not() {
        let runtime = Runtime::default();
        let (before, _, _) = runtime.capture_reset_context(|| 0x78).unwrap();
        let at = Instant::now();
        runtime.observe_abort(Board::RFBoard, at, 100);
        assert!(runtime.with_reset_context(before, || Ok(())).is_err());
        let (episode, required, actual) = runtime.capture_reset_context(|| 0x78).unwrap();
        assert_eq!((required, actual), (0x78, 1));
        runtime.observe_abort(Board::RFBoard, at + Duration::from_millis(1), 100);
        assert!(runtime.with_reset_context(episode, || Ok(())).is_ok());
        let query_at = at + Duration::from_millis(2);
        runtime.observe_status(
            Board::RFBoard,
            12,
            2,
            34,
            Some(0),
            false,
            true,
            query_at,
            runtime.query_revision(Board::RFBoard),
            query_at,
            101,
        );
        assert!(runtime.with_reset_context(episode, || Ok(())).is_ok());
        // Same UTC is a distinct episode after actual accepted exit (ABA).
        runtime.observe_abort(Board::RFBoard, at + Duration::from_millis(3), 100);
        assert!(runtime.with_reset_context(episode, || Ok(())).is_err());
    }
    /// BOARD_STATE_STATUS is Unordered, so an Abort push can overtake the
    /// reply to a query asked before the Abort. That late reply shows the
    /// board out of Abort; it must not clear the Abort the push showed.
    #[test]
    fn a_reply_overtaken_by_the_abort_push_does_not_clear_the_abort() {
        let runtime = Runtime::default();
        let asked = Instant::now();
        let pushed = asked + Duration::from_millis(500);
        runtime.observe_abort(Board::FlightComputer, pushed, 100);
        runtime.observe_status(
            Board::FlightComputer,
            12,
            2,
            34,
            Some(4),
            false,
            true,
            asked,
            runtime.query_revision(Board::FlightComputer),
            pushed + Duration::from_millis(700),
            101,
        );
        let i = index(Board::FlightComputer).unwrap();
        assert!(
            runtime.register.lock().unwrap().rows[i].aborted,
            "the earlier reply left the Abort shown"
        );
        assert!(!runtime.non_abort_proven_after(Board::FlightComputer, asked));
    }
    #[test]
    fn policy_aba_exhaustion_and_unidentified_abort_cannot_authorize_scoped_reset() {
        let runtime = Runtime::default();
        let (context, _, _) = runtime.capture_reset_context(|| 0).unwrap();
        assert!(runtime.change_launch_context_if(|| true));
        assert!(runtime.change_launch_context_if(|| true));
        assert!(runtime.with_reset_context(context, || Ok(())).is_err());
        runtime.register.lock().unwrap().reset_policy_revision = u64::MAX;
        assert!(
            runtime
                .capture_reset_context(|| panic!("exhausted policy callback ran"))
                .is_err()
        );
        let runtime = Runtime::default();
        runtime.register.lock().unwrap().rows[0].aborted = true;
        assert!(runtime.capture_reset_context(|| 0).is_err());
    }
    #[test]
    fn unknown_history_is_preserved_and_never_becomes_actual_abort_selection() {
        let runtime = Runtime::default();
        runtime.register.lock().unwrap().history_unknown = 0x7f;
        let (_, required, actual) = runtime.capture_reset_context(|| 0x78).unwrap();
        assert_eq!((required, actual), (0x78, 0));
        assert_eq!(runtime.history_snapshot().unknown, 0x7f);
    }
}

#[cfg(test)]
mod launch_presence_tests {
    use super::*;
    /// An Abort from a board that left the network stays visible but cannot
    /// veto Launch; the same board coming back re-establishes the block.
    #[tokio::test]
    async fn absent_board_abort_stays_visible_but_does_not_block_until_it_returns() {
        let state = crate::state::tests::test_app_state().await;
        let long_ago = Instant::now() - ABORT_PRESENCE_TTL - Duration::from_secs(1);
        state
            .board_abort
            .observe_abort(Board::ValveBoard, long_ago, 100);
        let bit = 1 << index(Board::ValveBoard).unwrap();
        assert_eq!(state.board_abort.masks().0 & bit, bit);
        assert_eq!(state.board_abort.launch_abort_mask(&state), 0);
        assert!(blocked_message(&state).is_none());
        assert!(capture_launch_revision_named(&state, "Launch").is_some());
        let snapshot = snapshot_for_state(&state);
        assert_eq!(snapshot.active_errors.len(), 1);
        assert!(!snapshot.active_errors[0].launch_blocking);

        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::ValveBoard)
            .unwrap()
            .last_seen_instant = Some(Instant::now());
        assert_eq!(state.board_abort.launch_abort_mask(&state), bit);
        assert!(blocked_message(&state).unwrap().contains("Abort"));
        assert!(capture_launch_revision_named(&state, "Launch").is_none());
        assert!(snapshot_for_state(&state).active_errors[0].launch_blocking);
    }
    /// A test fire runs without the AV bay: an aborted, present RF neither
    /// blocks the stand's Launch nor shows an error; an aborted VB still does.
    #[tokio::test]
    async fn hitl_marks_every_board_abort_dismissible_and_other_modes_none() {
        for (mode, expected) in [
            (crate::station_mode::Mode::Hitl, true),
            (crate::station_mode::Mode::Normal, false),
        ] {
            let _mode = crate::runtime_mode::test_support::thread_mode(mode);
            let state = crate::state::tests::test_app_state().await;
            state
                .board_abort
                .observe_abort(Board::RFBoard, Instant::now(), 100);
            state
                .board_abort
                .observe_abort(Board::ValveBoard, Instant::now(), 101);
            let errors = snapshot_for_state(&state).active_errors;
            assert_eq!(errors.len(), 2);
            assert!(errors.iter().all(|e| e.dismissible == expected), "{mode:?}");
        }
    }
    #[tokio::test]
    async fn test_fire_launch_ignores_av_bay_aborts_but_not_fill_board_aborts() {
        let _mode =
            crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::TestFire);
        let state = crate::state::tests::test_app_state().await;
        let now = Instant::now();
        state.board_abort.observe_abort(Board::RFBoard, now, 100);
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::RFBoard)
            .unwrap()
            .last_seen_instant = Some(now);
        assert_eq!(state.board_abort.launch_abort_mask(&state), 0);
        assert!(blocked_message(&state).is_none());
        assert!(
            snapshot_for_state(&state).active_errors.is_empty(),
            "a test fire shows no AV-bay errors"
        );

        state.board_abort.observe_abort(Board::ValveBoard, now, 101);
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::ValveBoard)
            .unwrap()
            .last_seen_instant = Some(now);
        let bit = 1 << index(Board::ValveBoard).unwrap();
        assert_eq!(state.board_abort.launch_abort_mask(&state), bit);
        assert!(blocked_message(&state).unwrap().contains("Valve Board"));
    }
    /// A board the reset missed locks Launch once it returns, until it is reset
    /// or seen rebooted to Startup. While absent it blocks nothing.
    #[tokio::test]
    async fn board_missed_by_reset_locks_launch_only_once_present() {
        let state = crate::state::tests::test_app_state().await;
        let scope = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode());
        let bit = 1 << index(Board::ValveBoard).unwrap();
        state.board_abort.note_reset_completed(scope & !bit);
        assert!(blocked_message(&state).is_none());
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::ValveBoard)
            .unwrap()
            .last_seen_instant = Some(Instant::now());
        let message = blocked_message(&state).unwrap();
        assert!(message.contains("missed the last reset"), "{message}");
        assert!(capture_launch_revision_named(&state, "Launch").is_none());
        state.board_abort.clear_unreset(bit);
        assert!(blocked_message(&state).is_none());
        state.board_abort.note_reset_completed(scope);
        assert!(blocked_message(&state).is_none());
    }
    /// A fresh Abort report blocks even before any board-status bookkeeping.
    #[tokio::test]
    async fn fresh_abort_blocks_without_a_board_status_entry() {
        let state = crate::state::tests::test_app_state().await;
        state
            .board_abort
            .observe_abort(Board::ActuatorBoard, Instant::now(), 100);
        assert_ne!(state.board_abort.launch_abort_mask(&state), 0);
        assert!(capture_launch_revision_named(&state, "Launch").is_none());
    }
}
#[cfg(test)]
mod automatic_admission_tests;
#[cfg(test)]
mod aborted_output_board_tests {
    use super::*;
    fn control<'a>(
        policy: &'a crate::sequences::ActionPolicyMsg,
        cmd: &str,
    ) -> &'a crate::sequences::ActionControl {
        policy
            .controls
            .iter()
            .find(|c| c.cmd == cmd)
            .unwrap_or_else(|| panic!("{cmd} control missing"))
    }
    /// A board that reports Abort drains valve and actuator commands until Reset all boards. The station must
    /// refuse those presses with that reason, not accept them and leave them unconfirmed (fullnet S-Nbench:
    /// VB continuity Abort, then Pilot/Vent/Dump answered "ok" and never moved).
    #[tokio::test]
    async fn valve_commands_to_an_aborted_board_are_refused_with_the_reason() {
        let state = crate::state::tests::test_app_state().await;
        let now = Instant::now();
        state.board_abort.observe_abort(Board::ValveBoard, now, 100);
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::ValveBoard)
            .unwrap()
            .last_seen_instant = Some(now);
        let mut policy = state.action_policy.lock().unwrap().clone();
        block_policy(&state, &mut policy);
        for cmd in ["Pilot", "NormallyOpen", "Dump"] {
            let c = control(&policy, cmd);
            assert!(
                !c.enabled,
                "{cmd} must be refused while the Valve Board reports Abort"
            );
            let reason = c.disabled_reason.clone().unwrap_or_default();
            assert!(
                reason.contains("Valve Board")
                    && reason.contains("Abort")
                    && reason.contains("Reset all boards"),
                "{cmd}: {reason}"
            );
        }
        // The Actuator Board is not aborted: its outputs keep their own policy.
        for cmd in ["Igniter", "Nitrogen", "Nitrous"] {
            assert!(
                !control(&policy, cmd)
                    .disabled_reason
                    .clone()
                    .unwrap_or_default()
                    .contains("reports Abort"),
                "{cmd}"
            );
        }
        state
            .board_abort
            .observe_abort(Board::ActuatorBoard, now, 101);
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::ActuatorBoard)
            .unwrap()
            .last_seen_instant = Some(now);
        let mut policy = state.action_policy.lock().unwrap().clone();
        block_policy(&state, &mut policy);
        for cmd in [
            "Igniter",
            "Nitrogen",
            "Nitrous",
            "NitrogenClose",
            "NitrousClose",
            "RetractPlumbing",
        ] {
            let Some(c) = policy.controls.iter().find(|c| c.cmd == cmd) else {
                assert!(
                    !["Igniter", "Nitrogen", "Nitrous"].contains(&cmd),
                    "{cmd} control missing"
                );
                continue;
            };
            assert!(
                !c.enabled
                    && c.disabled_reason
                        .clone()
                        .unwrap_or_default()
                        .contains("Actuator Board reports Abort"),
                "{cmd}"
            );
        }
    }
}
