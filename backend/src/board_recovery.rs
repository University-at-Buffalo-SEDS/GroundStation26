//! Verified application-state recovery with explicit authenticated intent.
//! SDK ACKs certify delivery ownership, never board state or physical outputs.
pub(crate) mod abort_confirm;
pub(crate) mod coordinator;
mod exchange;

pub(crate) mod scope;
use crate::{auth::Permission, state::AppState, types::Board};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use sedsnet::packet::Packet;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    array,
    sync::{Arc, Mutex},
    time::{Duration, Instant as WallInstant},
};

mod board_query;
mod observe;
mod readonly_queries;
mod resync;
mod routes_status;
pub(crate) use board_query::*;
pub(crate) use observe::*;
pub(crate) use readonly_queries::*;
pub(crate) use resync::*;
pub(crate) use routes_status::*;

/// Query/state validity follows explicit model monotonic time only when a
/// simulation clock is configured. Human confirmation tickets use WallInstant
/// separately; network UTC and router-time divisors never enter this clock.
/// Background query pacing outside this module (`ActuatorReadbackRefresh`)
/// uses it too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    wall: WallInstant,
    model_ms: Option<u64>,
}
impl Stamp {
    pub(crate) fn now() -> Self {
        Self {
            wall: WallInstant::now(),
            model_ms: crate::simulation_clock_ms(),
        }
    }
    pub(crate) fn wall(self) -> WallInstant {
        self.wall
    }
    pub(crate) fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
        match (self.model_ms, earlier.model_ms) {
            (Some(now), Some(start)) => now.checked_sub(start).map(Duration::from_millis),
            (None, None) => self.wall.checked_duration_since(earlier.wall),
            _ => None,
        }
    }
    fn duration_since(self, earlier: Self) -> Duration {
        self.checked_duration_since(earlier)
            .unwrap_or(Duration::MAX)
    }
}
#[cfg(test)]
impl std::ops::Sub<Duration> for Stamp {
    type Output = Self;
    fn sub(self, duration: Duration) -> Self {
        Self {
            wall: self.wall - duration,
            model_ms: self
                .model_ms
                .map(|time| time.checked_sub(duration.as_millis() as u64).unwrap()),
        }
    }
}
#[cfg(test)]
impl std::ops::Add<Duration> for Stamp {
    type Output = Self;
    fn add(self, duration: Duration) -> Self {
        Self {
            wall: self.wall + duration,
            model_ms: self
                .model_ms
                .map(|time| time.checked_add(duration.as_millis() as u64).unwrap()),
        }
    }
}

const BOARDS: [Board; 7] = [
    Board::RFBoard,
    Board::FlightComputer,
    Board::PowerBoard,
    Board::ActuatorBoard,
    Board::ValveBoard,
    Board::GatewayBoard,
    Board::DaqBoard,
];
const READBACK_TTL: Duration = Duration::from_secs(15);
/// Test override (ms) for READBACK_TTL where a board's readback is judged
/// fresh, so proof-ageing paths run in seconds.
#[cfg(test)]
static READBACK_TTL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn readback_ttl() -> Duration {
    #[cfg(test)]
    {
        let ms = READBACK_TTL_MS.load(std::sync::atomic::Ordering::Relaxed);
        if ms != 0 {
            return Duration::from_millis(ms);
        }
    }
    READBACK_TTL
}
const QUERY_TTL: Duration = Duration::from_secs(15);
/// An unanswered read-only query may be re-issued after this long (the
/// superseded one stays acceptable as `previous`), so one lost reply costs a
/// few seconds of board-state freshness instead of a whole QUERY_TTL.
const QUERY_RETRY: Duration = Duration::from_secs(3);
fn query_retry() -> Duration {
    crate::sim_freshness::wall(QUERY_RETRY)
}
/// Actuator motion/configuration gates keep their own 5 s proof age. The
/// longer recovery windows above exist for slow links, not for these gates.
const CONTROL_PROOF_TTL: Duration = Duration::from_secs(5);
const QUERY_TYPE: &str = "BOARD_RECOVERY_REQUEST";
const STATUS_TYPE: &str = "BOARD_STATE_STATUS";
const STATE_VALID: u8 = 8;
const OUTPUTS_VALID: u8 = 16;
/// Readback flag: the board accepts RESYNC (operation 2) to a station phase.
/// AB/VB only; on the FC the same bit is FC_RESET_ANY_STATE.
const RESYNC_IMPLEMENTATION: u8 = 0x80;
/// FC readback flag (bit 7 on the FC row only): the FC implements
/// RESET_STARTUP_ANY (operation 3), the reset that refuses while a pyro pulse
/// runs (CONTRACT.md "Reset protocol").
pub(crate) const FC_RESET_ANY_STATE: u8 = 0x80;
/// Wire operations. RESYNC carries the station phase in the desired byte.
const OP_RECOVER: u8 = 1;
const OP_RESYNC: u8 = 2;
/// RESET_STARTUP_ANY: the FC to Startup from any state, no Abort first
/// (CONTRACT.md "Reset protocol"). FC only, advertised by FC_RESET_ANY_STATE.
const OP_RESET_ANY: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Readback {
    result: u8,
    state: Option<u8>,
    flags: u8,
    nonce: u64,
    boot: u64,
    epoch: u32,
    uptime: u32,
    outputs: u32,
    issuer: u64,
}
impl Readback {
    fn decode(bytes: &[u8]) -> Option<Self> {
        Self::decode_wire(bytes).filter(|readback| readback.nonce != 0 && readback.issuer != 0)
    }
    /// The wire shape only. Nonce 0 is an Abort push (`observe_abort_push`);
    /// every query reply carries a nonzero nonce and issuer.
    fn decode_wire(bytes: &[u8]) -> Option<Self> {
        // Every flag bit is defined; bit 7 advertises Resync (AB/VB only).
        if bytes.len() != 40 || bytes[0] != 1 || bytes[1] > 7 {
            return None;
        }
        let flags = bytes[3];
        if flags & 2 != 0 && flags & OUTPUTS_VALID == 0 {
            return None;
        }
        let state = if flags & STATE_VALID != 0 {
            crate::types::u8_to_flight_state(bytes[2])?;
            Some(bytes[2])
        } else {
            if bytes[2] != 255 {
                return None;
            }
            None
        };
        let u64_at = |at| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let u32_at = |at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let readback = Self {
            result: bytes[1],
            state,
            flags,
            nonce: u64_at(4),
            boot: u64_at(12),
            epoch: u32_at(20),
            uptime: u32_at(24),
            outputs: u32_at(28),
            issuer: u64_at(32),
        };
        Some(readback)
    }
}
#[derive(Clone)]
struct Observation {
    value: Readback,
    received: Stamp,
    // A nonce-correlated reply was sampled after this request began. Counting
    // from receipt alone could disguise several seconds of queue residence.
    observed_after: Stamp,
}
impl Observation {
    fn age(&self, now: Stamp) -> Duration {
        now.checked_duration_since(self.observed_after)
            .unwrap_or(Duration::MAX)
    }
    fn fresh(&self, now: Stamp) -> bool {
        self.age(now) <= readback_ttl()
    }
}
#[derive(Clone)]
struct Query {
    abort_revision: u64,
    nonce: u64,
    sent: Stamp,
    received: bool,
}
struct Inner {
    values: [Option<Observation>; 7],
    queries: [Option<Query>; 7],
    /// The query a background or operator re-query superseded while it was
    /// still unanswered. Its reply, if it arrives within QUERY_TTL and before
    /// the current query is answered, still counts (with its own, older send
    /// time), so a slow link never turns every reply into a rejection.
    previous: [Option<Query>; 7],
    rejected_statuses: u64,
    last_rejection: Option<&'static str>,
    /// Latest Abort push accepted from each board: (boot generation, abort
    /// epoch, uptime ms). Within one boot a push is new only if it is later by
    /// (epoch, uptime); anything else is a replay.
    pushed: [Option<(u64, u32, u32)>; 7],
    /// The SDK packet of each board's current recovery query, by its nonce, so
    /// a query the SDK dropped can be told from one still awaiting a reply.
    query_packets: [Option<(u64, u64)>; 7],
}
pub(crate) struct Runtime {
    identity: Option<[u8; 16]>,
    coordinator: coordinator::Runtime,
    inner: Mutex<Inner>,
    pub(crate) manual_utc: crate::manual_abort_utc::Runtime,
    /// When the station last asked each board (by `index`) to apply a recover
    /// or resync, in station wall ms. A board may briefly stop sampling while
    /// it drives its outputs safe; its warnings from that window are not faults.
    apply_requested_ms: [std::sync::atomic::AtomicU64; 7],
    /// Why background AV-bay status queries are paused, while they are
    /// (`ReadonlyQueryRefresh`); shown on the AV-bay rows and in the status.
    av_bay_paused: Mutex<Option<&'static str>>,
}
impl Runtime {
    pub(crate) fn av_bay_pause_reason(&self) -> Option<&'static str> {
        *self.av_bay_paused.lock().unwrap()
    }
    pub(crate) fn note_apply_requested(&self, board: Board) {
        if let Some(i) = index(board) {
            self.apply_requested_ms[i].store(
                crate::telemetry_task::get_current_timestamp_ms(),
                std::sync::atomic::Ordering::Release,
            );
        }
    }
    pub(crate) fn apply_requested_within(&self, board: Board, window: Duration) -> bool {
        index(board).is_some_and(|i| {
            let at = self.apply_requested_ms[i].load(std::sync::atomic::Ordering::Acquire);
            at != 0
                && crate::telemetry_task::get_current_timestamp_ms().saturating_sub(at)
                    <= window.as_millis() as u64
        })
    }
}
impl Default for Runtime {
    fn default() -> Self {
        let mut bytes = [0; 16];
        let identity = SystemRandom::new()
            .fill(&mut bytes)
            .ok()
            .filter(|_| bytes[..8] != [0; 8] && bytes[8..] != [0; 8])
            .map(|_| bytes);
        Self {
            identity,
            manual_utc: Default::default(),
            coordinator: Default::default(),
            inner: Mutex::new(Inner {
                values: array::from_fn(|_| None),
                queries: array::from_fn(|_| None),
                previous: array::from_fn(|_| None),
                rejected_statuses: 0,
                last_rejection: None,
                pushed: [None; 7],
                query_packets: [None; 7],
            }),
            apply_requested_ms: Default::default(),
            av_bay_paused: Mutex::new(None),
        }
    }
}
fn index(board: Board) -> Option<usize> {
    BOARDS.iter().position(|&value| value == board)
}
fn endpoint(board: Board) -> &'static str {
    match board {
        Board::ActuatorBoard => "BOARD_RECOVERY_AB",
        Board::ValveBoard => "BOARD_RECOVERY_VB",
        Board::RFBoard => "BOARD_RECOVERY_RF",
        Board::FlightComputer => "BOARD_RECOVERY_FC",
        Board::PowerBoard => "BOARD_RECOVERY_PB",
        Board::GatewayBoard => "BOARD_RECOVERY_GB",
        Board::DaqBoard => "BOARD_RECOVERY_DAQ",
        Board::GroundStation => unreachable!(),
    }
}

#[cfg(test)]
#[path = "board_recovery/brr_unordered_tests.rs"]
mod brr_unordered_tests;
#[cfg(test)]
#[path = "board_recovery/testing_model_tests.rs"]
mod testing_model_tests;
#[cfg(test)]
pub(crate) use testing_model_tests::{ReadyIgnitionFixture, ready_ignition_fixture_for_test};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod final_clock_freshness_tests {
    use super::*;
    fn observation(at: Stamp) -> Observation {
        Observation {
            received: at,
            observed_after: at,
            value: Readback {
                result: 0,
                state: Some(0),
                flags: 0x2c,
                nonce: 1,
                boot: 2,
                epoch: 3,
                uptime: 4,
                outputs: 0,
                issuer: 5,
            },
        }
    }
    #[test]
    fn readback_freshness_preserves_paused_model_and_rejects_domain_loss() {
        let wall = WallInstant::now();
        let at = Stamp {
            wall: wall - Duration::from_secs(60),
            model_ms: Some(1000),
        };
        let row = observation(at);
        assert!(row.fresh(Stamp {
            wall,
            model_ms: Some(1000)
        }));
        assert!(row.fresh(Stamp {
            wall,
            model_ms: Some(16000)
        }));
        assert!(!row.fresh(Stamp {
            wall,
            model_ms: Some(16001)
        }));
        assert!(!row.fresh(Stamp {
            wall,
            model_ms: Some(999)
        }));
        assert!(!row.fresh(Stamp {
            wall,
            model_ms: None
        }));
        let wall_row = observation(Stamp {
            wall: wall - Duration::from_secs(16),
            model_ms: None,
        });
        assert!(!wall_row.fresh(Stamp {
            wall,
            model_ms: None
        }));
    }
}

#[cfg(test)]
#[path = "board_recovery/status_policy_tests.rs"]
mod status_policy_tests;

#[cfg(test)]
mod recovery_requirement_tests {
    use super::*;
    #[tokio::test]
    async fn recovery_needed_http_uses_actual_board_authority_not_other_cached_rows() {
        let fixture = super::tests::http_fixture().await;
        let state = fixture.state.clone();
        state
            .board_abort
            .observe_abort(Board::ValveBoard, WallInstant::now(), 100);
        *state.state.lock().unwrap() = crate::types::FlightState::Launch;
        let now = Stamp::now();
        state.board_recovery.inner.lock().unwrap().values[index(Board::ActuatorBoard).unwrap()] =
            Some(Observation {
                received: now,
                observed_after: now,
                value: Readback {
                    result: 0,
                    state: Some(15),
                    flags: 0x3d,
                    nonce: 1,
                    boot: 1,
                    epoch: 1,
                    uptime: 1,
                    outputs: 0,
                    issuer: 1,
                },
            });
        let response = super::tests::http(
            state.clone(),
            "GET",
            "/api/board-recovery/status",
            Some("viewer"),
            Value::Null,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        for board in body["boards"].as_array().unwrap() {
            if board["id"] == "VB" {
                assert_eq!(board["recovery_required"], true);
                assert_eq!(board["recovery_reason"], "abort_latched");
            } else {
                assert_eq!(
                    board["recovery_required"], false,
                    "unrelated cached Abort/state/health cannot mark another board"
                );
                assert!(board["recovery_reason"].is_null());
            }
        }
        assert!(
            state.topology_router.get().is_none(),
            "read-only badge metadata never installs a transport or sends commands"
        );
    }
}
#[cfg(test)]
mod per_link_poll_tests {
    use super::*;
    /// Fill-board queries never wait for the radio's turn: one pass picks a
    /// due board on each link, each link keeps its own round-robin.
    #[test]
    fn each_link_gets_its_own_turn_every_pass() {
        let mut cursor = [0, 0];
        // RF and AB due: both are asked in the same pass.
        assert_eq!(
            pick_per_link(&mut cursor, |at| at == 0 || at == 3),
            vec![0, 3]
        );
        // Only fill boards due (the radio side is busy or cooling): the fill
        // side still advances through VB, GB, DAQ in turn.
        assert_eq!(pick_per_link(&mut cursor, |at| at >= 3), vec![4]);
        assert_eq!(pick_per_link(&mut cursor, |at| at >= 3), vec![5]);
        assert_eq!(pick_per_link(&mut cursor, |at| at >= 3), vec![6]);
        assert_eq!(pick_per_link(&mut cursor, |at| at >= 3), vec![3]);
        assert!(pick_per_link(&mut cursor, |_| false).is_empty());
    }
    /// Under the firmware simulator the background query budget runs on the
    /// bay's model clock: a bay many times slower than real time must not be
    /// queried at the wall rate. Without a model clock it is wall time.
    #[test]
    fn background_query_budget_follows_the_model_clock_when_configured() {
        let wall = WallInstant::now();
        let model = |wall_s: u64, model_ms: u64| Stamp {
            wall: wall + Duration::from_secs(wall_s),
            model_ms: Some(model_ms),
        };
        let start = model(0, 10_000);
        // 30 s of wall time but only 1.999 s of bay time: not yet due.
        assert!(!readonly_query_due(Some(start), model(30, 11_999)));
        assert!(!readonly_query_due_for(
            Some(start),
            model(30, 11_999),
            true
        ));
        assert!(!readonly_query_due_for(
            Some(start),
            model(60, 19_999),
            false
        ));
        // Two seconds of bay time, however little wall time passed.
        assert!(readonly_query_due(Some(start), model(0, 12_000)));
        assert!(readonly_query_due_for(Some(start), model(0, 20_000), false));
        let wall_only = |s: u64| Stamp {
            wall: wall + Duration::from_secs(s),
            model_ms: None,
        };
        assert!(!readonly_query_due(Some(wall_only(0)), wall_only(1)));
        assert!(readonly_query_due(Some(wall_only(0)), wall_only(2)));
    }
    /// A board network health marks unhealthy is re-asked every 10 s instead of
    /// never, so a board that comes back becomes fresh without an operator Query.
    #[test]
    fn an_unhealthy_board_is_re_queried_at_a_slower_cadence() {
        let start = Stamp::now();
        assert!(readonly_query_due_for(None, start, false));
        assert!(!readonly_query_due_for(
            Some(start),
            start + Duration::from_secs(9),
            false
        ));
        assert!(readonly_query_due_for(
            Some(start),
            start + UNHEALTHY_REQUERY,
            false
        ));
        assert!(readonly_query_due_for(
            Some(start),
            start + Duration::from_secs(2),
            true
        ));
    }
}
#[cfg(test)]
mod abort_push_tests;
#[cfg(test)]
mod launch_lock_release_tests;
#[cfg(test)]
mod slow_link_freshness_tests;

// The safety catalog (safety_catalog_rules.rs `enforced_in`) cites the
// functions below by this file's path, so they stay here.
/// Release the post-attempt launch lock once every present required board has
/// a fresh verified readback, taken after the attempt, that is not aborted, in
/// Startup or Idle with safe outputs, while no board Abort, missed reset or
/// unfinished recovery remains and the station itself is in Startup or Idle.
/// Missing boards do not block (the Abort presence mask). Resetting the T-clock
/// alone changes none of these inputs and so never unlocks Launch. Returns true
/// when it released the lock.
// Safety catalog (About safety): launch-lock-reset. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn try_release_launch_lock(state: &Arc<AppState>) -> bool {
    use std::sync::atomic::Ordering;
    if crate::rrls::is_rrls() {
        return false;
    }
    let locked_at = {
        let Ok(history) = state.launch_history.try_lock() else {
            return false;
        };
        if !history.launch_locked() && !history.automatic_actions_inhibited() {
            return false;
        }
        if history
            .recovery_pending()
            .is_some_and(|pending| !pending.published)
        {
            return false;
        }
        history.launch_locked_at()
    };
    let station_ready = matches!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Startup | crate::types::FlightState::Idle
    ) && !state
        .launch_sequence_command_pending
        .load(Ordering::Acquire)
        && state.operator_admission_barrier.load(Ordering::Acquire) == 0
        && coordinator::readonly_query_idle(state)
        && crate::board_abort::blocked_message(state).is_none();
    if !station_ready {
        return false;
    }
    let Some(router) = state.topology_router.get() else {
        return false;
    };
    let topology = router.export_topology();
    let required = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode())
        & crate::board_abort::present_mask(state);
    let now = Stamp::now();
    // HITL locks Launch only while a board reports Abort (station_ready above).
    // Absent, unreachable or not-yet-read-back boards do not hold it.
    let hitl = crate::station_mode::local_mode() == crate::station_mode::Mode::Hitl;
    let healthy = if hitl {
        required
    } else {
        let inner = state.board_recovery.inner.lock().unwrap();
        BOARDS.iter().enumerate().fold(0u8, |mask, (at, board)| {
            let ok = inner.values[at].as_ref().is_some_and(|row| {
                row.observed_after
                    .wall
                    .checked_duration_since(locked_at)
                    .is_some_and(|after| after >= LAUNCH_LOCK_SETTLE)
                    && readback_healthy_idle(*board, row, now)
            }) && endpoint_verified(state, *board, &topology);
            if ok { mask | (1 << at) } else { mask }
        })
    };
    if !(hitl || launch_lock_release_ready(station_ready, required, healthy)) {
        return false;
    }
    let released = {
        let Ok(mut history) = state.launch_history.try_lock() else {
            return false;
        };
        // Recheck under the owner: a new attempt moves the lock start forward.
        if history.launch_locked_at() != locked_at {
            return false;
        }
        history.release_launch_lock().unwrap_or(false)
    };
    if released {
        // An FC still reporting a launch or flight phase (a hang-fire it was
        // not reset from, or a misreport) no longer holds automatic aborts.
        let held = state
            .fc_phase
            .post_launch_hold(crate::gse::automatic_generation(state));
        state.fc_phase.release_hold();
        // A restart does not seed the released hold again (`fc_phase::seed`).
        crate::fc_phase::seed::note_hold_ended(state, held);
        state.set_launch_indicator_latched(false);
        state.add_notification(
            "Launch unlocked: every board on the network reads back healthy in Startup or Idle."
                .to_string(),
        );
        crate::sequences::refresh_action_policy_now(state);
        state.broadcast_action_policy_snapshot();
    }
    released
}

/// Commanded-register safe domains from the actual board owners. VB's safe
/// state opens both servos (bits1/2) and switches its pilot solenoid off.
/// These are commanded registers, never mechanical position verification.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
fn safe_output_mask(board: Board) -> Option<u32> {
    match board {
        Board::ActuatorBoard | Board::FlightComputer => Some(0),
        Board::ValveBoard => Some(6),
        _ => None,
    }
}

/// A durable pending recovery target that a later fresh verified readback has
/// satisfied: a healthy Startup/Idle state with safe outputs and either the
/// same boot identity with the same or a newer recovery epoch, or a new boot
/// (a power cycle restarts the board in Startup with safe outputs, which is
/// what the recovery was for; its epoch counter restarts with it).
/// Commissioning (FIRST) uncertainty is never satisfied this way; it needs
/// its explicit reconciliation.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
fn pending_target_satisfied(
    board: Board,
    target: &crate::launch_history::RecoveryTarget,
    observation: Option<&Observation>,
    endpoint_verified: bool,
    now: Stamp,
) -> bool {
    let Some(observation) = observation else {
        return false;
    };
    endpoint_verified
        && target.board == board.sender_id()
        && target.kind == crate::launch_history::RecoveryIntentKind::Normal
        && target.uncertain_first.is_none()
        && target.original_first.is_none()
        && (observation.value.boot != target.boot || observation.value.epoch >= target.epoch)
        && readback_healthy_idle(board, observation, now)
}

/// Station phases a board may be resynced to: Startup, Idle, the fill phases
/// and Armed. Resync to Startup or Idle brings a board back from any state,
/// including Launch, without an Abort first: the board stops its own launch
/// owner and drives its outputs safe (AB/VB firmware that accepts RESYNC to
/// Startup/Idle). Test fire keeps Startup/Idle on Recover/Reset. From Launch
/// until Landed the station never resyncs: the Flight Computer owns flight.
/// After landing it does again: a board is matched to Landed, which moves no
/// output (they must already read safe), like the fill phases and Armed.
// Safety catalog (About safety): board-resync. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn resync_target(state: crate::types::FlightState) -> Option<u8> {
    use crate::types::FlightState as F;
    // The network value: every fill sub-phase resyncs a board to Fill.
    (matches!(
        state,
        F::PreFill | F::FillTest | F::NitrogenFill | F::NitrousFill | F::Armed | F::Landed
    ) || matches!(state, F::Startup | F::Idle) && !crate::runtime_mode::is_test_fire())
    .then_some(state.network() as u8)
}

/// The same window from RAM owners only. A confirmed resync rechecks this while
/// its own recovery packets keep the router busy.
pub(crate) fn resync_work_block_reason(state: &AppState) -> Option<String> {
    use crate::types::FlightState as F;
    let phase = state.local_flight_state_snapshot();
    match phase {
        F::Startup if crate::runtime_mode::is_test_fire() => return Some("The station is in Startup and moves to Idle on its own. In test fire, Resync matches a board to a fill phase or Armed; use Review recovery or Reset all boards to return a board to Startup or Idle.".into()),
        F::Idle if crate::runtime_mode::is_test_fire() => return Some("The station is Idle. In test fire, use Review recovery (Recover to Idle) to return a board to Idle; Resync is for the fill phases and Armed.".into()),
        F::Aborted => return Some("The station is Aborted, so Resync cannot clear a board's Abort. Use Review recovery or Reset all boards.".into()),
        _ if resync_target(phase).is_none() => return Some("Resync is not available in flight (Launch until Landed): nothing aborts or acts automatically then, and the Flight Computer owns the flight states. It is available again once the station is Landed.".into()),
        _ => {}
    }
    if crate::gse::overpressure_holds_abort(state) {
        return Some("A tank overpressure is latched, so a board Abort may still be protecting the tank. Acknowledge the overpressure once pressure is below relief, then use Review recovery or Reset all boards.".into());
    }
    crate::gse::operator_work_block_reason(state)
}
