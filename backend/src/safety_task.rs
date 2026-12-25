mod armed;
mod test_fire;

use crate::state::AppState;
use crate::telemetry_task::get_current_timestamp_ms;
use crate::types::{Board, FlightState, canonical_sender_id};
use crate::web::{emit_warning, emit_warning_db_only};
use sedsnet::router::Router;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;
use tokio::time::{Duration, sleep};

// In-flight control is the FC's alone: radio telemetry can drop out, so every
// vehicle check below warns only while the vehicle is on the pad
// (`vehicle_checks_on_pad`). No accelerometer check: X is vertical and reads
// 1 g at rest, so a +/-2 m/s^2 window warned on every upright rocket.

// Gyroscope thresholds (deg/s)
const GYRO_X_MAX_THRESHOLD: f32 = 5.0; // deg/s
const GYRO_Y_MAX_THRESHOLD: f32 = 5.0; // deg/s
const GYRO_Z_MAX_THRESHOLD: f32 = 360.0; // deg/s
const GYRO_X_MIN_THRESHOLD: f32 = -5.0;
const GYRO_Y_MIN_THRESHOLD: f32 = -5.0;
const GYRO_Z_MIN_THRESHOLD: f32 = -360.0;

// Barometer thresholds, applied to BAROMETER_DATA (alt m, pressure Pa, temp C).
const BARO_PRESSURE_MIN_THRESHOLD: f32 = 30000.0; // Pa
const BARO_PRESSURE_MAX_THRESHOLD: f32 = 110000.0; // Pa
// The BMP390's operating range; a winter pad sits below 0 °C.
const BARO_TEMPERATURE_MIN_THRESHOLD: f32 = -40.0; // °C
const BARO_TEMPERATURE_MAX_THRESHOLD: f32 = 85.0; // °C
// The FC's own MIN_ALT: below it the FC rejects the sample. Pad weather moves
// the relative altitude a few metres.
const BARO_ALTITUDE_MIN_THRESHOLD: f32 = -30.0; // m
const BARO_ALTITUDE_MAX_THRESHOLD: f32 = 11000.0; // m

// GPS pad bounds around the FC's compiled launch site (Texas). A configured
// launch site (crate::launch_site) moves the box by the same offsets: about
// -6.8/+4.7 deg latitude and -4.5/+8.5 deg longitude around the site.
const GPS_LATITUDE_MIN_THRESHOLD: f32 = 25.0; // degrees
const GPS_LATITUDE_MAX_THRESHOLD: f32 = 36.5; // degrees
const GPS_LONGITUDE_MIN_THRESHOLD: f32 = -106.5; // degrees
const GPS_LONGITUDE_MAX_THRESHOLD: f32 = -93.5; // degrees
const GPS_LATITUDE_WARNING: &str = "Critical: GPS latitude out of bounds (launch site check)!";
const GPS_LONGITUDE_WARNING: &str = "Critical: GPS longitude out of bounds (launch site check)!";

// Default battery voltage thresholds (V), used as fallback sender ranges.
const BATTERY_VOLTAGE_AV_BAY_MIN_THRESHOLD: f32 = 6.3; // V
const BATTERY_VOLTAGE_AV_BAY_MAX_THRESHOLD: f32 = 8.0; // V
const BATTERY_VOLTAGE_VALVE_BOARD_MIN_THRESHOLD: f32 = 12.3; // V
const BATTERY_VOLTAGE_VALVE_BOARD_MAX_THRESHOLD: f32 = 16.85; // V
const BATTERY_VOLTAGE_GROUND_STATION_MIN_THRESHOLD: f32 = 12.3; // V
const BATTERY_VOLTAGE_GROUND_STATION_MAX_THRESHOLD: f32 = 16.85; // V
const BATTERY_LOW_VOLTAGE_ALWAYS_WARN_THRESHOLD: f32 = 13.0; // V

// Battery current thresholds (A). BATTERY_CURRENT is one float32 (amps) from
// the LTC2990 boards. Recorded idle draw (Nov 2026, 7,463 samples): GB
// 0.41-1.54 A, PB 4.05-4.37 A, VB -0.14-0.55 A. The VB sense reads a few tens
// of mA either side of zero at rest, so the floor allows offset noise and only
// a real reverse current or a swapped sense trips it.
const BATTERY_CURRENT_MIN_THRESHOLD: f32 = -1.0; // A
const BATTERY_CURRENT_MAX_THRESHOLD: f32 = 50.0; // A

// Ox Tank Pressure thresholds (psi)
const OX_TANK_PRESSURE_MIN_THRESHOLD: f32 = 0.0; // psi
const OX_TANK_PRESSURE_MAX_THRESHOLD: f32 = 3000.0; // psi

// Kalman Filter thresholds
const KALMAN_STATE_MIN_THRESHOLD: f32 = -5000.0; // arbitrary units
const KALMAN_STATE_MAX_THRESHOLD: f32 = 5000.0; // arbitrary units

// The testing build used the same thresholds.
const BOARD_TIMEOUT_MS: u64 = 12000;
const BOARD_OFFLINE_ABORT_TRIGGER_MS: u64 = 6000;
const SAFETY_WARNING_COOLDOWN_MS_DEFAULT: u64 = 5_000;

// This applies only to board-liveness silence. Shared automatic-abort policy
// still includes Idle for independent faults such as failed ADC zero capture.
/// Disconnect (board-offline) aborts are armed from the Idle mission phase
/// onward. Post-Launch and Aborted detailed states stay suppressed by the
/// caller's existing detailed-state rules (no automatic abort after Launch).
fn liveness_abort_allowed_in_state(stage: FlightState) -> bool {
    crate::mission_phase::safety_phase(stage).disconnect_aborts_armed()
}

// An explicitly configured MCU simulation clock must compare like domains.
// Physical deployments (no model clock) keep the original wall-age policy.
// Unknown or future model observations remain unknown, never fresh-by-clamping.
fn safety_liveness_age_ms(
    wall_now_ms: u64,
    last_wall_ms: Option<u64>,
    model_now_ms: Option<u64>,
    last_model_ms: Option<u64>,
) -> Option<u64> {
    match model_now_ms {
        Some(now) => last_model_ms.and_then(|last| now.checked_sub(last)),
        None => last_wall_ms.map(|last| wall_now_ms.saturating_sub(last)),
    }
}

/// A board's age for the lost-board decisions. With a model clock, model time
/// (as above). Otherwise monotonic time since the board was last heard
/// (`last_seen_instant`, set with every `last_seen_ms`), so a wall-clock step
/// never makes a board look silent; only an entry without that instant (none
/// is written by the station itself) falls back to the wall age.
fn board_age_ms(
    status: &crate::state::BoardStatus,
    wall_now_ms: u64,
    now: std::time::Instant,
    model_now_ms: Option<u64>,
) -> Option<u64> {
    if model_now_ms.is_none()
        && status.last_seen_ms.is_some()
        && let Some(seen) = status.last_seen_instant
    {
        return Some(
            now.saturating_duration_since(seen)
                .as_millis()
                .min(u64::MAX as u128) as u64,
        );
    }
    safety_liveness_age_ms(
        wall_now_ms,
        status.last_seen_ms,
        model_now_ms,
        status.last_seen_model_ms,
    )
}

/// Which clock [`board_age_ms`] used, for the abort record.
fn board_age_basis(status: &crate::state::BoardStatus, model_now_ms: Option<u64>) -> &'static str {
    if model_now_ms.is_some() {
        "model"
    } else if status.last_seen_instant.is_some() {
        "monotonic"
    } else {
        "wall"
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum SafetyAbortReason {
    BoardOffline {
        board: &'static str,
        selected_state: FlightState,
        selected_wall_ms: u64,
        last_observation_wall_ms: u64,
        observation_wall_age_ms: u64,
        decision_clock_basis: &'static str,
        decision_age_ms: u64,
        selected_model_ms: Option<u64>,
        last_observation_model_ms: Option<u64>,
        observation_instant_age_ms: Option<u64>,
        offline_detection_threshold_ms: u64,
        abort_trigger_threshold_ms: u64,
    },
    GenericError {
        sender: String,
        packet_id: u64,
        selected_state: FlightState,
        selected_wall_ms: u64,
    },
}

fn record_first_abort_reason(first: &mut Option<SafetyAbortReason>, reason: SafetyAbortReason) {
    if first.is_some() {
        return;
    }
    // Record the actual first selected cause before claim or transport work.
    // last_observation_wall_ms is ANY board packet evidence, not a heartbeat clock.
    match serde_json::to_string(&reason) {
        Ok(value) => log::error!("automatic_abort_first_cause={value}"),
        Err(error) => {
            log::error!("automatic_abort_first_cause={reason:?} serialization_error={error}")
        }
    }
    *first = Some(reason);
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn battery_voltage_bounds_by_sender() -> &'static HashMap<String, (f32, f32)> {
    static BOUNDS: OnceLock<HashMap<String, (f32, f32)>> = OnceLock::new();
    BOUNDS.get_or_init(|| {
        let mut out = HashMap::from([
            (
                Board::PowerBoard.sender_id().to_string(),
                (
                    BATTERY_VOLTAGE_AV_BAY_MIN_THRESHOLD,
                    BATTERY_VOLTAGE_AV_BAY_MAX_THRESHOLD,
                ),
            ),
            (
                Board::GatewayBoard.sender_id().to_string(),
                (
                    BATTERY_VOLTAGE_GROUND_STATION_MIN_THRESHOLD,
                    BATTERY_VOLTAGE_GROUND_STATION_MAX_THRESHOLD,
                ),
            ),
            (
                Board::ValveBoard.sender_id().to_string(),
                (
                    BATTERY_VOLTAGE_VALVE_BOARD_MIN_THRESHOLD,
                    BATTERY_VOLTAGE_VALVE_BOARD_MAX_THRESHOLD,
                ),
            ),
        ]);

        if let Ok(layout) = crate::layout::load_layout() {
            for source in &layout.battery.sources {
                if !source.empty_voltage.is_finite() || !source.full_voltage.is_finite() {
                    continue;
                }
                let (lo, hi) = if source.empty_voltage <= source.full_voltage {
                    (source.empty_voltage, source.full_voltage)
                } else {
                    (source.full_voltage, source.empty_voltage)
                };
                out.insert(source.sender_id.clone(), (lo, hi));
            }
        } else {
            eprintln!(
                "WARNING: safety_task failed to load layout battery bounds; using sender defaults"
            );
        }

        out
    })
}

fn is_fill_system_battery_sender(sender_id: &str) -> bool {
    matches!(
        canonical_sender_id(sender_id),
        sender if sender == Board::GatewayBoard.sender_id()
    )
}

fn is_av_bay_board(board: Board) -> bool {
    matches!(
        board,
        Board::FlightComputer | Board::RFBoard | Board::PowerBoard
    )
}

fn battery_low_voltage_always_warns(sender_id: &str, voltage: f32) -> bool {
    is_fill_system_battery_sender(sender_id) && voltage <= BATTERY_LOW_VOLTAGE_ALWAYS_WARN_THRESHOLD
}

fn battery_voltage_out_of_range(sender_id: &str, voltage: f32) -> bool {
    if !voltage.is_finite() {
        return false;
    }

    let sender_id = canonical_sender_id(sender_id);
    let outside_configured_range = battery_voltage_bounds_by_sender()
        .get(sender_id)
        .copied()
        .is_some_and(|(min_v, max_v)| voltage < min_v || voltage > max_v);

    outside_configured_range || battery_low_voltage_always_warns(sender_id, voltage)
}

/// The out-of-range warning names the pack's board: one pack out of range
/// (a charged VB pack) must not stand for another (a drained PB pack).
fn battery_voltage_warning(sender_id: &str) -> &'static str {
    match canonical_sender_id(sender_id) {
        "PB" => "Critical: PB battery voltage out of range!",
        "VB" => "Critical: VB battery voltage out of range!",
        "GB" => "Critical: GB battery voltage out of range!",
        _ => "Critical: Battery voltage out of range!",
    }
}

const BATTERY_CURRENT_WARNING: &str = "Critical: Battery current out of range!";

/// BATTERY_CURRENT carries a single float32 (schema count 1): the current is
/// element 0. Undecodable payloads warn nothing rather than a fake 0 A.
fn check_battery_current(values: &[f32], warnings: &mut HashSet<&'static str>) {
    if let Some(current) = values.first()
        && current.is_finite()
        && !(BATTERY_CURRENT_MIN_THRESHOLD..=BATTERY_CURRENT_MAX_THRESHOLD).contains(current)
    {
        warnings.insert(BATTERY_CURRENT_WARNING);
    }
}

/// Ox tank PT range check; the packet may carry the current or legacy wire id.
fn check_ox_tank_pressure(pkt: &sedsnet::packet::Packet, warnings: &mut HashSet<&'static str>) {
    let values = pkt.data_as_f32().unwrap_or_else(|_| vec![0f32; 1]);
    if let Some(pressure) = values.first()
        && ((OX_TANK_PRESSURE_MIN_THRESHOLD > *pressure)
            || (*pressure > OX_TANK_PRESSURE_MAX_THRESHOLD))
    {
        warnings.insert("Critical: Ox tank pressure out of range!");
    }
}

/// Whether a Launch attempt is on record, without ever waiting: a Launch save
/// holds this lock across its disk write, and a slow disk must not hold up the
/// safety loop. While the lock is busy (or poisoned) the last answer stands.
fn launch_attempted_now(state: &AppState, last: bool) -> bool {
    state
        .launch_history
        .try_lock()
        .map_or(last, |history| history.launch_locked())
}

fn check_gyro_thresholds(values: &[f32], warnings: &mut HashSet<&'static str>) {
    if let Some(gyro_x) = values.first()
        && ((GYRO_X_MIN_THRESHOLD > *gyro_x) || (*gyro_x > GYRO_X_MAX_THRESHOLD))
    {
        warnings.insert("Critical: Gyro X threshold exceeded!");
    }

    if let Some(gyro_y) = values.get(1)
        && ((GYRO_Y_MIN_THRESHOLD > *gyro_y) || (*gyro_y > GYRO_Y_MAX_THRESHOLD))
    {
        warnings.insert("Critical: Gyro Y threshold exceeded!");
    }

    if let Some(gyro_z) = values.get(2)
        && ((GYRO_Z_MIN_THRESHOLD > *gyro_z) || (*gyro_z > GYRO_Z_MAX_THRESHOLD))
    {
        warnings.insert("Critical: Gyro Z threshold exceeded!");
    }
}

/// One BAROMETER_DATA sample in the FC's order: altitude m, pressure Pa, temperature C.
pub(crate) fn check_baro_thresholds(values: &[f32], warnings: &mut HashSet<&'static str>) {
    use crate::telemetry_schema::baro;
    if let Some(pressure) = values.get(baro::PRESSURE_PA)
        && ((BARO_PRESSURE_MIN_THRESHOLD > *pressure) || (*pressure > BARO_PRESSURE_MAX_THRESHOLD))
    {
        warnings.insert("Critical: Barometer pressure threshold exceeded!");
    }

    if let Some(temp) = values.get(baro::TEMPERATURE_C)
        && ((BARO_TEMPERATURE_MIN_THRESHOLD > *temp) || (*temp > BARO_TEMPERATURE_MAX_THRESHOLD))
    {
        warnings.insert("Critical: Barometer temperature threshold exceeded!");
    }

    if let Some(alt) = values.get(baro::ALTITUDE_M)
        && ((BARO_ALTITUDE_MIN_THRESHOLD > *alt) || (*alt > BARO_ALTITUDE_MAX_THRESHOLD))
    {
        warnings.insert("Critical: Barometer altitude threshold exceeded!");
    }
}

/// Vehicle health checks (PB/VB battery voltage, battery current, tank
/// pressure) warn only while the vehicle is on the pad: a pre-Launch state, or
/// Aborted, with no launch attempt on record. The launch lock is the station's
/// own persisted record of a Launch, so neither an Abort sent before the FC's
/// first in-flight report nor a restart in flight turns the checks back on.
fn vehicle_checks_on_pad(current: FlightState, launch_attempted: bool) -> bool {
    !launch_attempted
        && matches!(
            current,
            FlightState::Startup
                | FlightState::Idle
                | FlightState::PreFill
                | FlightState::FillTest
                | FlightState::NitrogenFill
                | FlightState::NitrousFill
                | FlightState::Armed
                | FlightState::Aborted
        )
}

/// Testing: publish the station's Startup FLIGHT_STATE once every board is
/// seen, when this station has written no FLIGHT_STATE yet.
pub(crate) fn testing_startup_due(
    testing: bool,
    current: FlightState,
    all_boards_seen: bool,
    own_published: bool,
) -> bool {
    testing && current == FlightState::Startup && all_boards_seen && !own_published
}

/// The station modes that run the full safety task (value checks, board
/// status, the lost-board watch).
fn mode_runs_safety_task(mode: crate::station_mode::Mode) -> bool {
    matches!(
        mode,
        crate::station_mode::Mode::Normal
            | crate::station_mode::Mode::Testing
            | crate::station_mode::Mode::IntegratedGroundTest
    )
}

/// The modes with a lost-board watch: the full task, and Test Fire's own
/// watch of the control boards (`test_fire`). HITL has none.
fn mode_watches_boards(mode: crate::station_mode::Mode) -> bool {
    mode_runs_safety_task(mode) || mode == crate::station_mode::Mode::TestFire
}

/// Why one run of the safety loop ended.
enum SafetyExit {
    Shutdown,
    /// This watch claimed and dispatched an automatic abort.
    Claimed,
    /// Test Fire: another automatic abort or a reset is open; the watch starts
    /// again once it has ended.
    Paused,
    /// The station mode changed; the run's local state belongs to the old mode.
    ModeChanged,
}

/// Runs the safety task for the station's lifetime, following the runtime
/// station mode. In normal, testing and integrated ground test it runs
/// [`safety_loop`]; Test Fire runs its own lost-board watch (`test_fire`);
/// HITL idles. Every mode switch ends the current run and starts a fresh one
/// (fresh local state), exactly as a restarted process would.
/// After a claimed abort the run ends and nothing is watched, so nothing aborts
/// twice. Once that abort has ended ([`crate::gse::automatic_abort_ended`]:
/// Clear GSE abort succeeded or Reset all boards finished) a fresh run starts
/// (to-do 167), which waits for the boards silent at its start to be heard.
/// Which boards a run may lose: [`armed`] (before a launch, every board heard
/// since the station started; from the Launch press on, none that goes down).
pub async fn safety_supervisor(
    state: Arc<AppState>,
    router: Arc<Router>,
    mut shutdown_rx: broadcast::Receiver<()>,
) {
    let mut modes = crate::runtime_mode::subscribe();
    // This task's own abort has not been followed by a run yet.
    let mut own_abort = false;
    let lost_after_launch = armed::LostAfterLaunch::default();
    loop {
        // The admission waits out a mode switch, which replaces the claim.
        let (token, open) = {
            let _admission = crate::runtime_mode::admission();
            let token = crate::runtime_mode::token();
            (token, !crate::gse::automatic_abort_ended(&state))
        };
        modes.borrow_and_update();
        let watched = mode_watches_boards(token.mode);
        if watched && !(open && token.mode == crate::station_mode::Mode::TestFire) {
            let start = Start {
                after_own_abort: std::mem::take(&mut own_abort),
                lost_after_launch: &lost_after_launch,
            };
            match run_watch(&state, &router, &mut shutdown_rx, token, start).await {
                SafetyExit::Shutdown => return,
                SafetyExit::ModeChanged => continue,
                SafetyExit::Claimed => own_abort = true,
                SafetyExit::Paused => {}
            }
        }
        // Test Fire has only the watch: it waits for an open abort or reset.
        if token != crate::runtime_mode::token() {
            // A mode switch watches every board heard (`armed`).
            own_abort = false;
            continue;
        }
        tokio::select! {
            _ = abort_ended(&state), if watched => {}
            changed = modes.changed() => {
                if changed.is_err() {
                    // The mode can no longer change; wait for shutdown only.
                    let _ = shutdown_rx.recv().await;
                    return;
                }
                // A mode switch watches every board heard (`armed`), also
                // one still silent after this task's own abort (msg441:
                // before a launch any board going down aborts).
                own_abort = false;
            }
            _ = shutdown_rx.recv() => return,
        }
    }
}

/// Returns once the automatic abort has ended. The stored claim and the reset's
/// own barrier say so; the interval is only how often they are read.
async fn abort_ended(state: &AppState) {
    while !crate::gse::automatic_abort_ended(state) {
        sleep(Duration::from_millis(250)).await;
    }
}

/// One run of the safety task under the mode in force now (used directly by
/// tests; the station runs [`safety_supervisor`]).
#[cfg(test)]
pub async fn safety_task(
    state: Arc<AppState>,
    router: Arc<Router>,
    mut shutdown_rx: broadcast::Receiver<()>,
) {
    let token = crate::runtime_mode::token();
    if !mode_watches_boards(token.mode) {
        return;
    }
    let start = Start {
        after_own_abort: false,
        lost_after_launch: &armed::LostAfterLaunch::default(),
    };
    let _ = run_watch(&state, &router, &mut shutdown_rx, token, start).await;
}

/// How a run starts. `after_own_abort`: this task's own automatic abort came
/// before it. `lost_after_launch`: the supervisor's set ([`armed`]).
struct Start<'a> {
    after_own_abort: bool,
    lost_after_launch: &'a armed::LostAfterLaunch,
}

async fn run_watch(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    shutdown: &mut broadcast::Receiver<()>,
    token: crate::runtime_mode::ModeToken,
    start: Start<'_>,
) -> SafetyExit {
    if token.mode == crate::station_mode::Mode::TestFire {
        test_fire::run(state, router, shutdown, token, start).await
    } else {
        safety_loop(state, router, shutdown, token, start).await
    }
}

/// The abort watch's findings, for the safety loop to report. Reporting may wait
/// for a disk; the watch never waits for the reporting.
enum Finding {
    /// One cycle's board status, before its packets are read.
    Boards {
        now_ms: u64,
        evidence: Vec<crate::alert_condition_producers::Evidence>,
        warnings: Vec<(String, crate::alert_conditions::Key)>,
        log_only: Vec<String>,
        /// Boards that went down after a launch and are not heard since.
        not_watched: Vec<Board>,
    },
    /// The same cycle's packets.
    Packets {
        now_ms: u64,
        packets: Vec<sedsnet::packet::Packet>,
        vehicle_on_pad: bool,
        generic_error: bool,
    },
    /// A board reported an error: pause the fill.
    PauseFill,
    LivenessCancelled(FlightState),
    /// An automatic abort was claimed and sent.
    Aborted(SafetyAbortReason, AbortSent),
    Ended(SafetyExit),
}
enum AbortSent {
    Accepted,
    Failed(sedsnet::TelemetryError),
}
/// Cycles the reporting may fall behind before the watch drops packets (their
/// value-range warnings); everything else it keeps.
const MAX_CYCLES_BEHIND: usize = 120;

/// The boards an abort can be raised for, read from the layout file by the
/// reporting loop. Empty until it was read once in this mode.
type RequiredBoards = Arc<std::sync::Mutex<Option<Vec<Board>>>>;

fn required_boards(state: &AppState) -> Vec<Board> {
    Board::ALL
        .iter()
        .copied()
        .filter(|board| state.board_required_for_progression(*board))
        .collect()
}

/// Ends the abort watch when the safety loop does.
struct WatchStop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
impl WatchStop {
    fn new() -> Self {
        Self(Arc::new((
            std::sync::Mutex::new(false),
            std::sync::Condvar::new(),
        )))
    }
}
impl Drop for WatchStop {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
    }
}

/// One run: the abort watch decides and sends on its own thread, this loop
/// reports, and publishes the automatic flight state.
async fn safety_loop(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    shutdown_rx: &mut broadcast::Receiver<()>,
    token: crate::runtime_mode::ModeToken,
    start: Start<'_>,
) -> SafetyExit {
    let mut last_no_packet_warning_ms: u64 = 0;
    let warning_cooldown_ms = env_u64(
        "GS_SAFETY_WARNING_COOLDOWN_MS",
        SAFETY_WARNING_COOLDOWN_MS_DEFAULT,
    );
    let mut last_warning_emit_ms: HashMap<&'static str, u64> = HashMap::new();
    let required: RequiredBoards = Arc::default();
    let (findings, mut found) = tokio::sync::mpsc::unbounded_channel();
    let behind = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop = WatchStop::new();
    // After an abort nothing from before this run counts: a board silent
    // since before it is warned about again.
    if start.after_own_abort {
        state.safety_tap.lock().unwrap().take();
        for status in state.board_status.lock().unwrap().values_mut() {
            status.warned = false;
        }
    }
    let armed = armed::Armed::at_start(state, start.lost_after_launch, start.after_own_abort);
    let mut notice = armed::Notice::after_launch(state);
    let watch = {
        let (state, router, required, stop, behind) = (
            state.clone(),
            router.clone(),
            required.clone(),
            stop.0.clone(),
            behind.clone(),
        );
        crate::runtime_mode::spawn_thread("safety_abort", move || {
            abort_watch(
                &state, &router, token, armed, &required, &stop, &behind, &findings,
            )
        })
    };
    if let Err(error) = watch {
        // The channel is closed: this run ends, and a new one is started.
        log::error!("The automatic abort watch could not be started: {error}");
        sleep(Duration::from_secs(1)).await;
        return SafetyExit::ModeChanged;
    }
    // Reads the layout file, which may wait for a disk.
    *required.lock().unwrap() = Some(required_boards(state));
    loop {
        let finding = tokio::select! {
            finding = found.recv() => finding,
            recv = shutdown_rx.recv() => {
                match recv {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) | Err(broadcast::error::RecvError::Closed) => {
                        return SafetyExit::Shutdown;
                    }
                }
            }
        };
        let Some(finding) = finding else {
            // The watch ended without saying why (a panic): start over.
            log::error!("The automatic abort watch ended unexpectedly; it is started again");
            sleep(Duration::from_secs(1)).await;
            return SafetyExit::ModeChanged;
        };
        // Local state (warning cooldowns) belongs to the mode it was built
        // under; a switch starts a fresh run.
        if !token.is_current()
            && !matches!(
                finding,
                Finding::Aborted(..) | Finding::Ended(SafetyExit::Claimed)
            )
        {
            return SafetyExit::ModeChanged;
        }
        match finding {
            Finding::Ended(exit) => return exit,
            Finding::Aborted(reason, sent) => report_abort(state, &reason, &sent),
            Finding::LivenessCancelled(stage) => {
                log::warn!("automatic_abort_intent_cancelled source=board_offline state={stage:?}");
            }
            Finding::PauseFill => {
                // Hold the mode admission across "still this mode" and the
                // pause so a switch cannot slip between them.
                let _admission = crate::runtime_mode::admission();
                if !token.is_current() {
                    return SafetyExit::ModeChanged;
                }
                crate::gse::pause_fill_for_recoverable_fault(
                    state,
                    "board reported an unclassified error",
                );
            }
            Finding::Packets {
                now_ms,
                packets,
                vehicle_on_pad,
                generic_error,
            } => {
                behind.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                let mut cycle_warnings: HashSet<&'static str> = HashSet::new();
                if generic_error {
                    cycle_warnings.insert("Generic Error received from vehicle!");
                    gs_debug_println!("Safety: Generic Error packet received");
                }
                for pkt in packets {
                    if pkt.data_type() != crate::telemetry_schema::data_type("GENERIC_ERROR") {
                        value_range_warnings(state, &pkt, vehicle_on_pad, &mut cycle_warnings);
                    }
                }
                let mut emitted = cycle_warnings.into_iter().collect::<Vec<_>>();
                emitted.sort_unstable();
                for msg in emitted {
                    let last_ms = last_warning_emit_ms.get(msg).copied().unwrap_or(0);
                    if now_ms.saturating_sub(last_ms) >= warning_cooldown_ms {
                        emit_warning(state, msg);
                        last_warning_emit_ms.insert(msg, now_ms);
                    }
                }
            }
            Finding::Boards {
                now_ms,
                evidence,
                warnings,
                log_only,
                not_watched,
            } => {
                notice.show(&not_watched);
                // This original finite owner precedes every status/layout/provider wait.
                // Losing eligibility affects only automatic publication, never health
                // observation or independent manual/automatic emergency supervision.
                let automatic_observation =
                    crate::automatic_flight_state::Observation::begin(state);
                #[cfg(all(test, not(feature = "firmware_sim")))]
                crate::normal_publication_probe::n6_record(
                    state,
                    match automatic_observation.as_ref() {
                        None => 0,
                        Some(o) if o.captured().is_none() => 1,
                        Some(_) => 2,
                    },
                );
                let current_state = { *state.state.lock().unwrap() };
                // Decide the required set before taking the status table: in HITL the
                // requirement itself reads board presence from that table.
                let boards = required_boards(state);
                *required.lock().unwrap() = Some(boards.clone());
                let all_boards_seen = {
                    let board_status = state.board_status.lock().unwrap();
                    boards.iter().all(|board| {
                        board_status
                            .get(board)
                            .and_then(|s| s.last_seen_ms)
                            .is_some()
                    })
                };

                for evidence in evidence {
                    crate::alert_condition_runtime::observe(
                        state,
                        evidence.key,
                        evidence.state,
                        evidence.message,
                        now_ms as i64,
                    );
                }
                for (warning, key) in warnings {
                    crate::web::emit_warning_linked(
                        state,
                        warning,
                        state.alert_conditions.current_link(key),
                    );
                }
                for warning in log_only {
                    emit_warning_db_only(state, warning);
                }

                let _ = state
                    .board_status_tx
                    .send(state.board_status_snapshot(now_ms));

                if current_state == FlightState::Startup
                    && all_boards_seen
                    && !crate::runtime_mode::is_hitl()
                    && !crate::runtime_mode::is_test_fire()
                    && *state.state.lock().unwrap() == FlightState::Startup
                {
                    #[cfg(all(test, not(feature = "firmware_sim")))]
                    crate::normal_publication_probe::point(
                        state,
                        crate::normal_publication_probe::Site::SafetyReady,
                        current_state as u8,
                    )
                    .await;
                    if let Some(original) =
                        automatic_observation.as_ref().and_then(|o| o.captured())
                        && original.expected == current_state
                        && let Some(proposal) = original.proposal(
                            FlightState::Idle,
                            crate::automatic_flight_state::Cause::Readiness,
                        )
                    {
                        let _admission = crate::runtime_mode::admission();
                        if !token.is_current() {
                            return SafetyExit::ModeChanged;
                        }
                        crate::automatic_flight_state::publish(state, proposal);
                    }
                }

                // Testing has no automatic flight-state authority (no Readiness Idle),
                // and a fresh station has no retained FLIGHT_STATE to publish, so the
                // boards never learned any state: the DAQ refuses DAC output with no
                // known state. Declare the station's actual Startup once.
                if let Some(router) = state.topology_router.get()
                    && testing_startup_due(
                        crate::runtime_mode::is_testing(),
                        current_state,
                        all_boards_seen,
                        router
                            .own_network_variable(crate::telemetry_schema::data_type(
                                "FLIGHT_STATE",
                            ))
                            .is_some(),
                    )
                {
                    match crate::network_variables::set_flight_state_control_stamped(
                        router,
                        FlightState::Startup as u8,
                    ) {
                        Ok(()) => log::info!(
                            "Testing: published the station's Startup FLIGHT_STATE for the boards"
                        ),
                        // retried every pass until the network clock is set (once at boot): log it once
                        Err(err) => {
                            static WARNED: std::sync::atomic::AtomicBool =
                                std::sync::atomic::AtomicBool::new(false);
                            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                                log::info!(
                                    "Testing: the Startup FLIGHT_STATE waits for network time: {err}"
                                );
                            }
                        }
                    }
                }

                let last_packet_ms = state.last_packet_received_ms();
                if current_state == FlightState::Startup {
                    last_no_packet_warning_ms = 0;
                } else if last_packet_ms == 0 || now_ms.saturating_sub(last_packet_ms) > 10_000 {
                    if last_no_packet_warning_ms == 0
                        || now_ms.saturating_sub(last_no_packet_warning_ms) >= 10_000
                    {
                        emit_warning(
                            state,
                            "Warning: No telemetry packets received for 10 seconds!",
                        );
                        gs_debug_println!(
                            "Safety: No telemetry packets received for >=10 seconds!"
                        );
                        last_no_packet_warning_ms = now_ms;
                    }
                } else {
                    last_no_packet_warning_ms = 0;
                }
            }
        }
    }
}

/// Decides and sends the automatic aborts of one run. Nothing here waits for a
/// disk, a log, or a lock that is held across either; every report is handed to
/// `findings`. `armed`: the boards this run may lose ([`armed`]).
#[allow(clippy::too_many_arguments)]
fn abort_watch(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    token: crate::runtime_mode::ModeToken,
    mut armed: armed::Armed,
    required: &RequiredBoards,
    stop: &(std::sync::Mutex<bool>, std::sync::Condvar),
    behind: &std::sync::atomic::AtomicUsize,
    findings: &tokio::sync::mpsc::UnboundedSender<Finding>,
) {
    let report = |finding| {
        let _ = findings.send(finding);
    };
    let mut pending_abort = None;
    let mut first_abort_reason = None;
    // Off the pad until the record has been read once (a restart in flight).
    let mut launch_attempted = true;
    loop {
        {
            let stopped = stop.0.lock().unwrap();
            let (stopped, _) = stop
                .1
                .wait_timeout_while(stopped, Duration::from_millis(500), |stopped| !*stopped)
                .unwrap();
            if *stopped {
                return;
            }
        }
        // Local state (the pending abort) belongs to the mode it was built
        // under; a switch starts a fresh run.
        if !token.is_current() {
            return report(Finding::Ended(SafetyExit::ModeChanged));
        }
        let current_state = state.local_flight_state_snapshot();
        let on_ground = matches!(
            current_state,
            FlightState::Startup
                | FlightState::Idle
                | FlightState::PreFill
                | FlightState::FillTest
                | FlightState::NitrogenFill
                | FlightState::NitrousFill
                | FlightState::Armed
        );
        let suppress_disconnect_warnings = matches!(
            current_state,
            FlightState::Launch
                | FlightState::Ascent
                | FlightState::Coast
                | FlightState::Apogee
                | FlightState::Descent
                | FlightState::Reefing
                | FlightState::InFlight
                | FlightState::Landed
                | FlightState::Recovery
                | FlightState::Aborted
        );
        let now_ms = get_current_timestamp_ms();
        let now = std::time::Instant::now();
        let model_now_ms = crate::simulation_clock_ms();
        let sim_mode = crate::flight_sim::sim_mode_enabled();
        let mut board_warnings = Vec::new();
        let mut condition_evidence = Vec::new();
        let mut board_log_only = Vec::new();
        let mut not_watched = Vec::new();
        armed.update(state);
        let required = required.lock().unwrap().clone();
        if let Some(required) = required {
            let mut board_status = state.board_status.lock().unwrap();
            for (board, status) in board_status.iter_mut() {
                if !required.contains(board) {
                    // Disabling a requirement never clears a condition. A real
                    // fresh observation from this same optional board can.
                    if !sim_mode
                        && status.last_seen_ms.is_some()
                        && board_age_ms(status, now_ms, now, model_now_ms)
                            .is_some_and(|age| age <= BOARD_TIMEOUT_MS)
                        && let Some(key) =
                            crate::alert_conditions::BoardKey::from_sender(board.sender_id())
                        && let Some(evidence) =
                            crate::alert_condition_producers::board_liveness(key, true, false)
                    {
                        condition_evidence.push(evidence);
                    }
                    status.warned = false;
                    continue;
                }
                if sim_mode {
                    status.last_seen_ms = Some(now_ms);
                    status.last_seen_instant = Some(now);
                    status.warned = false;
                    continue;
                }

                let liveness_age_ms = board_age_ms(status, now_ms, now, model_now_ms);
                let offline = liveness_age_ms.is_none_or(|age| age > BOARD_TIMEOUT_MS);
                if let Some(key) = crate::alert_conditions::BoardKey::from_sender(board.sender_id())
                {
                    let eligible = offline
                        && !is_av_bay_board(*board)
                        && !suppress_disconnect_warnings
                        && current_state != FlightState::Startup
                        && on_ground;
                    if let Some(evidence) = crate::alert_condition_producers::board_liveness(
                        key,
                        !offline && status.last_seen_ms.is_some(),
                        eligible,
                    ) {
                        condition_evidence.push(evidence);
                    }
                }
                let is_ground_board = matches!(
                    board,
                    Board::ValveBoard
                        | Board::ActuatorBoard
                        | Board::DaqBoard
                        | Board::GatewayBoard
                );
                let in_flight_ignored_board = !on_ground && is_ground_board;
                // HITL never aborts on its own: a board that leaves the
                // bench is simply absent. Only a board reporting Abort stops it.
                // The Valve Board counts in Normal (msg182 item 11);
                // Testing and the integrated ground test only warn.
                let abort_eligible = (*board != Board::ValveBoard
                    || token.mode == crate::station_mode::Mode::Normal)
                    && !crate::runtime_mode::is_hitl()
                    && !suppress_disconnect_warnings
                    && (on_ground || !is_ground_board);
                // Named in any stage: before a launch it is still off.
                if (*board != Board::ValveBoard || token.mode == crate::station_mode::Mode::Normal)
                    && !crate::runtime_mode::is_hitl()
                    && !is_av_bay_board(*board)
                    && armed.lost_after_launch(board)
                {
                    not_watched.push(*board);
                }

                if offline {
                    if is_av_bay_board(*board) {
                        status.warned = false;
                        continue;
                    }
                    if !status.warned && !suppress_disconnect_warnings {
                        let msg = format!(
                            "Warning: No messages from {} in >{}ms",
                            board.as_str(),
                            BOARD_TIMEOUT_MS
                        );
                        if current_state != FlightState::Startup {
                            if on_ground {
                                if let Some(key) = crate::alert_conditions::BoardKey::from_sender(
                                    board.sender_id(),
                                ) {
                                    board_warnings.push((
                                        msg,
                                        crate::alert_conditions::Key::BoardOffline(key),
                                    ));
                                }
                            } else {
                                board_log_only.push(msg);
                            }
                        }
                        status.warned = true;
                    }

                    if liveness_abort_allowed_in_state(current_state)
                        && abort_eligible
                        && !in_flight_ignored_board
                        && armed.contains(board)
                        && let Some(last_seen_ms) = status.last_seen_ms
                        && let Some(offline_ms) = liveness_age_ms
                        && offline_ms >= BOARD_OFFLINE_ABORT_TRIGGER_MS
                        && pending_abort.is_none()
                    {
                        let reason = SafetyAbortReason::BoardOffline {
                            board: board.sender_id(),
                            selected_state: current_state,
                            selected_wall_ms: now_ms,
                            last_observation_wall_ms: last_seen_ms,
                            observation_wall_age_ms: now_ms.saturating_sub(last_seen_ms),
                            decision_clock_basis: board_age_basis(status, model_now_ms),
                            decision_age_ms: offline_ms,
                            selected_model_ms: model_now_ms,
                            last_observation_model_ms: status.last_seen_model_ms,
                            observation_instant_age_ms: status.last_seen_instant.map(|seen| {
                                seen.elapsed().as_millis().min(u64::MAX as u128) as u64
                            }),
                            offline_detection_threshold_ms: BOARD_TIMEOUT_MS,
                            abort_trigger_threshold_ms: BOARD_OFFLINE_ABORT_TRIGGER_MS,
                        };
                        record_first_abort_reason(&mut first_abort_reason, reason.clone());
                        pending_abort = Some(reason);
                    }
                } else {
                    status.warned = false;
                }
            }
        }
        report(Finding::Boards {
            now_ms,
            evidence: condition_evidence,
            warnings: board_warnings,
            log_only: board_log_only,
            not_watched: {
                not_watched.sort_by_key(|board| board.as_str());
                not_watched
            },
        });

        // Value-range checks see every packet since the last cycle: those the
        // ingest already took from the ring (the safety tap) and those still
        // queued in it. A packet still queued now is seen again next cycle,
        // once taken; the checks only collect warnings, so that is harmless.
        let packets = cycle_packets(state);

        // An empty snapshot only means no packet was ingested this cycle. The
        // liveness abort selected above must still be dispatched below: a
        // board that drops off can take every other packet with it (the
        // Gateway Board carries the whole umbilical).
        launch_attempted = launch_attempted_now(state, launch_attempted);
        let vehicle_on_pad = vehicle_checks_on_pad(current_state, launch_attempted);
        let mut generic_error = false;
        for pkt in &packets {
            if pkt.data_type() != crate::telemetry_schema::data_type("GENERIC_ERROR") {
                continue;
            }
            generic_error = true;
            // The board's own error report is shown in every phase; only
            // on the pad may it pause the fill (never an action in flight),
            // and only when no lost-board abort is pending: that abort
            // always wins over an error report (msg235 question 24).
            if vehicle_on_pad && pending_abort.is_none() {
                let reason = SafetyAbortReason::GenericError {
                    sender: state.canonical_network_sender_id(pkt.sender()),
                    packet_id: pkt.packet_id(),
                    selected_state: current_state,
                    selected_wall_ms: now_ms,
                };
                record_first_abort_reason(&mut first_abort_reason, reason.clone());
                pending_abort = Some(reason);
            }
        }
        let reporting =
            behind.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < MAX_CYCLES_BEHIND;
        report(Finding::Packets {
            now_ms,
            packets: if reporting { packets } else { Vec::new() },
            vehicle_on_pad,
            generic_error,
        });

        if let Some(reason) = pending_abort.as_ref() {
            match dispatch_safety_abort_reason(state, router, reason, token) {
                SafetyDispatch::Claimed(sent) => {
                    report(Finding::Aborted(reason.clone(), sent));
                    return report(Finding::Ended(SafetyExit::Claimed));
                }
                SafetyDispatch::StartupLivenessCancelled(stage) => {
                    report(Finding::LivenessCancelled(stage));
                    pending_abort = None;
                    first_abort_reason = None;
                }
                SafetyDispatch::RecoverableFault => {
                    report(Finding::PauseFill);
                    pending_abort = None;
                    first_abort_reason = None;
                }
                // Selected again from the board's status next cycle: kept, it
                // would abort for a board that has come back by the time the
                // other abort is cleared or the reset is finished.
                SafetyDispatch::Refused => {
                    pending_abort = None;
                    first_abort_reason = None;
                }
                SafetyDispatch::Undecided => {}
            }
        }
        #[cfg(test)]
        state
            .gse
            .abort
            .cycles
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// The pad GPS box: the threshold constants for the compiled launch site (no
/// site configured), else the same box moved onto the configured site.
fn gps_pad_bounds(site: Option<crate::launch_site::Site>) -> [f64; 4] {
    let consts = [
        GPS_LATITUDE_MIN_THRESHOLD,
        GPS_LATITUDE_MAX_THRESHOLD,
        GPS_LONGITUDE_MIN_THRESHOLD,
        GPS_LONGITUDE_MAX_THRESHOLD,
    ]
    .map(f64::from);
    let default = crate::launch_site::COMPILED_DEFAULT;
    match site {
        Some(site) if !site.matches(&default) => {
            let (dlat, dlon) = (
                site.lat_deg - default.lat_deg,
                site.lon_deg - default.lon_deg,
            );
            [
                consts[0] + dlat,
                consts[1] + dlat,
                consts[2] + dlon,
                consts[3] + dlon,
            ]
        }
        _ => consts,
    }
}

/// Warns when a pad GPS fix is outside the launch-site box. No fix (0, 0 or
/// non-finite) is not out of bounds.
fn check_gps_pad_bounds(
    site: Option<crate::launch_site::Site>,
    lat: f32,
    lon: f32,
    warnings: &mut HashSet<&'static str>,
) {
    let Some((lat, lon)) = crate::geo_valid::checked_lat_lon_f32(Some(lat), Some(lon)) else {
        return;
    };
    let [lat_min, lat_max, lon_min, lon_max] = gps_pad_bounds(site);
    if !(lat_min..=lat_max).contains(&lat) {
        warnings.insert(GPS_LATITUDE_WARNING);
    }
    // A box that crosses the antimeridian holds the fix at lon ± 360.
    if ![lon, lon - 360.0, lon + 360.0]
        .iter()
        .any(|lon| (lon_min..=lon_max).contains(lon))
    {
        warnings.insert(GPS_LONGITUDE_WARNING);
    }
}

/// The value-range checks of one packet. Vehicle sensors and health are checked
/// on the pad only (in-flight control is the FC's: note at the top); the GB's
/// battery current in every phase. No accelerometer check.
fn value_range_warnings(
    state: &AppState,
    pkt: &sedsnet::packet::Packet,
    vehicle_on_pad: bool,
    warnings: &mut HashSet<&'static str>,
) {
    match pkt.data_type() {
        ty if vehicle_on_pad && ty == crate::telemetry_schema::data_type("GYRO_DATA") => {
            let values = pkt.data_as_f32().unwrap_or_else(|_| vec![0f32; 3]);
            check_gyro_thresholds(&values, warnings);
        }

        ty if vehicle_on_pad && ty == crate::telemetry_schema::data_type("IMU_DATA") => {
            let values = pkt.data_as_f32().unwrap_or_else(|_| vec![0f32; 6]);
            if values.len() >= 6 {
                check_gyro_thresholds(&values[3..6], warnings);
            }
        }

        ty if vehicle_on_pad && ty == crate::telemetry_schema::data_type("BAROMETER_DATA") => {
            let values = pkt.data_as_f32().unwrap_or_else(|_| vec![0f32; 3]);
            check_baro_thresholds(&values, warnings);
        }

        // GPS: [lat, lon] in "xy"
        ty if vehicle_on_pad
            && (ty == crate::telemetry_schema::data_type("GPS_DATA")
                || ty == crate::telemetry_schema::data_type("GPS_NAV")) =>
        {
            if !crate::runtime_mode::is_hitl() {
                let values = pkt.data_as_f32().unwrap_or_default();
                if let (Some(lat), Some(lon)) = (values.first(), values.get(1)) {
                    check_gps_pad_bounds(
                        crate::launch_site::configured(state),
                        *lat,
                        *lon,
                        warnings,
                    );
                }
            }
        }

        // Ascent/descent Kalman filter state packets.
        ty if vehicle_on_pad
            && (ty == crate::telemetry_schema::data_type("ASCENT_STATE")
                || ty == crate::telemetry_schema::data_type("DESCENT_STATE")) =>
        {
            let values = pkt.data_as_f32().unwrap_or_default();

            if values.iter().any(|value| {
                !value.is_finite()
                    || *value < KALMAN_STATE_MIN_THRESHOLD
                    || *value > KALMAN_STATE_MAX_THRESHOLD
            }) {
                warnings.insert("Critical: Kalman filter state out of range!");
            }
        }

        ty if ty == crate::telemetry_schema::data_type("BATTERY_CURRENT") => {
            let sender = state.canonical_network_sender_id(pkt.sender());
            if vehicle_on_pad || is_fill_system_battery_sender(&sender) {
                let values = pkt.data_as_f32().unwrap_or_default();
                check_battery_current(&values, warnings);
            }
        }

        ty if ty == crate::telemetry_schema::data_type("BATTERY_VOLTAGE") => {
            let values = pkt.data_as_f32().unwrap_or_else(|_| vec![0f32; 2]);
            // Voltage
            if let Some(voltage) = values.first() {
                // SEDSnet 7 boards send a compact @addr: source: resolve it to the board
                let sender = state.canonical_network_sender_id(pkt.sender());
                // GB: its own low-voltage alert (telemetry_task). PB/VB
                // ride the vehicle: checked on the pad only.
                if !is_fill_system_battery_sender(&sender)
                    && vehicle_on_pad
                    && battery_voltage_out_of_range(&sender, *voltage)
                {
                    warnings.insert(battery_voltage_warning(&sender));
                }
            }
        }

        // Ox tank pressure: [pressure_psi, ...] (current or legacy wire id).
        // A fill check: on the pad only (the tank flies with the vehicle).
        ty if crate::telemetry_schema::is_ox_tank_pressure(ty) => {
            if vehicle_on_pad {
                check_ox_tank_pressure(pkt, warnings);
            }
        }
        _ => {}
    }
}

/// The packets one safety cycle checks: everything the ingest took from the
/// ring since the last cycle (the safety tap), then whatever is still queued.
fn cycle_packets(state: &AppState) -> Vec<sedsnet::packet::Packet> {
    let mut packets = state.safety_tap.lock().unwrap().take();
    let rb = state.ring_buffer.lock().unwrap();
    let len = rb.len();
    packets.extend(
        rb.recent(len)
            .into_iter()
            .rev()
            .map(|received| match received {
                crate::ring_buffer::ReceivedPacket::Telemetry { packet, .. }
                | crate::ring_buffer::ReceivedPacket::AppliedStatus { packet, .. } => {
                    packet.clone()
                }
            }),
    );
    packets
}

/// Claims launch exclusion and sends, without the GSE lock.
#[cfg(test)]
pub(crate) fn dispatch_safety_abort(state: &Arc<AppState>, router: &Arc<Router>) -> bool {
    let Some(claim) = crate::gse::claim_automatic_abort(state) else {
        return false;
    };
    let cause =
        crate::abort_retirement::AbortCause::Unknown("Safety Task Abort Command Issued".into());
    let _ = send_safety_abort(state, router, &claim, cause);
    drop(claim);
    crate::sequences::refresh_action_policy_now(state);
    true
}

enum SafetyDispatch {
    Claimed(AbortSent),
    StartupLivenessCancelled(FlightState),
    RecoverableFault,
    /// Another abort is latched, a reset or recovery is open, a Launch was
    /// admitted, or no automatic abort is allowed in this phase.
    Refused,
    /// A Launch, another abort's record or a Clear is being saved: held, and
    /// decided again next cycle.
    Undecided,
}

fn dispatch_safety_abort_reason(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    reason: &SafetyAbortReason,
    token: crate::runtime_mode::ModeToken,
) -> SafetyDispatch {
    let SafetyAbortReason::BoardOffline { board, .. } = reason else {
        // GENERIC_ERROR has no severity contract. It is not evidence of a massive,
        // unrecoverable hazard; preserve diagnostics and cancel fill, never global Abort.
        return SafetyDispatch::RecoverableFault;
    };
    let claim = match crate::gse::decide_liveness_abort(state, token) {
        crate::gse::AbortDecision::Claimed(claim) => claim,
        crate::gse::AbortDecision::Startup(stage) => {
            return SafetyDispatch::StartupLivenessCancelled(stage);
        }
        crate::gse::AbortDecision::LaunchSaving | crate::gse::AbortDecision::Busy => {
            return SafetyDispatch::Undecided;
        }
        crate::gse::AbortDecision::Unavailable => return SafetyDispatch::Refused,
    };
    // Recorded so a stale abort is retired by age only once its cause cleared.
    let cause = crate::types::Board::from_sender_id(board).map_or_else(
        || crate::abort_retirement::AbortCause::Unknown(format!("{board} offline")),
        crate::abort_retirement::AbortCause::BoardOffline,
    );
    // The claim's record starts once the ABORT is on its way.
    SafetyDispatch::Claimed(send_safety_abort(state, router, &claim, cause))
}

/// Latch, queue, transmit: nothing else before the ABORT. A queue failure keeps
/// the claim latched.
fn send_safety_abort(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    claim: &crate::gse::AutomaticAbortClaim,
    cause: crate::abort_retirement::AbortCause,
) -> AbortSent {
    match crate::gse::send_automatic_abort(
        state,
        router,
        claim,
        "Safety Task Abort Command Issued",
        cause,
    ) {
        Ok(()) => AbortSent::Accepted,
        Err(error) => AbortSent::Failed(error),
    }
}

/// What the station logs and shows of a claimed abort.
fn report_abort(state: &Arc<AppState>, reason: &SafetyAbortReason, sent: &AbortSent) {
    // This is a claimed cause, distinct from an earlier selected/cancelled one.
    match serde_json::to_string(reason) {
        Ok(value) => log::error!("automatic_abort_claimed_cause={value}"),
        Err(error) => {
            log::error!("automatic_abort_claimed_cause={reason:?} serialization_error={error}")
        }
    }
    match sent {
        AbortSent::Accepted => {
            gs_debug_println!("Safety task: Abort command accepted for delivery")
        }
        AbortSent::Failed(error) => {
            log::error!("failed to queue automatic abort; GSE abort remains latched: {error:?}")
        }
    }
    crate::sequences::refresh_action_policy_now(state);
    state.broadcast_action_policy_snapshot();
}

#[cfg(test)]
mod lost_board_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod ox_tank_pressure_tests {
    use super::*;

    fn packet(name: &str, psi: f32) -> sedsnet::packet::Packet {
        sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "VB",
            1,
            Arc::from(psi.to_le_bytes().to_vec().into_boxed_slice()),
        )
        .unwrap()
    }

    #[test]
    fn ox_tank_pressure_rule_fires_on_current_and_legacy_wire_ids() {
        for name in ["OX_TANK_PRESSURE", "FUEL_TANK_PRESSURE"] {
            let high = packet(name, OX_TANK_PRESSURE_MAX_THRESHOLD + 1.0);
            assert!(
                crate::telemetry_schema::is_ox_tank_pressure(high.data_type()),
                "{name}"
            );
            let mut warnings = HashSet::new();
            check_ox_tank_pressure(&high, &mut warnings);
            assert!(
                warnings.contains("Critical: Ox tank pressure out of range!"),
                "{name}"
            );

            let mut warnings = HashSet::new();
            check_ox_tank_pressure(&packet(name, 500.0), &mut warnings);
            assert!(warnings.is_empty(), "{name}");
        }
        assert!(!crate::telemetry_schema::is_ox_tank_pressure(
            crate::telemetry_schema::data_type("BATTERY_VOLTAGE")
        ));
    }
}
