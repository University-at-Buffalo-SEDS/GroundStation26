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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    wall: WallInstant,
    model_ms: Option<u64>,
}
impl Stamp {
    fn now() -> Self {
        Self {
            wall: WallInstant::now(),
            model_ms: crate::simulation_clock_ms(),
        }
    }
    fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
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
    /// A board network health marks unhealthy is re-asked every 10 s instead of
    /// never, so a board that comes back becomes fresh without an operator Query.
    #[test]
    fn an_unhealthy_board_is_re_queried_at_a_slower_cadence() {
        let start = WallInstant::now();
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
