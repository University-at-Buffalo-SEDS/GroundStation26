use crate::auth::AuthManager;
use crate::fill_targets::FillTargetsConfig;
use crate::gpio::GpioPins;
use crate::loadcell::LoadcellCalibrationFile;
use crate::ring_buffer::RingBuffer;
use crate::sequences::{
    ActionPolicyMsg, PersistentNotification, SequencePolicyState, command_name,
};
use crate::telemetry_db::{DbQueueItem, LaunchClockKind, LaunchClockMsg, RecordingStatusMsg};
use crate::telemetry_task;
use crate::types::{
    Board, BoardStatusEntry, BoardStatusMsg, FlightState, NetworkTopologyLink, NetworkTopologyMsg,
    NetworkTopologyNode, NetworkTopologyNodeKind, NetworkTopologyStats, NetworkTopologyStatus,
    TelemetryCommand, TelemetryRow, canonical_sender_id,
};
use crate::unpin::Mutex;
use crate::web::{AlertAckStateMsg, AlertDto, ErrorMsg, FlightStateMsg, WarningMsg};
#[cfg(test)]
use sedsnet::packet::Packet;
use sedsnet::router::Router;
use sqlx::SqlitePool;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::time::{Duration, Instant};

mod boards;
mod launch_clock;
mod notifications_and_policy;
mod recording_and_caches;
mod umbilical_and_flight;

pub const LAUNCH_COUNTDOWN_DURATION_MS: i64 = 10_000;
pub(crate) fn default_hitl_safety_interlocks() -> Arc<[AtomicBool; 4]> {
    Arc::new(std::array::from_fn(|_| AtomicBool::new(false)))
}
pub const UMBILICAL_PENDING_VALVE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(gse_sequence::VALVE_REPORT_FRESH_MS);
const RETRACT_PLUMBING_KEY: u8 =
    crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8;
const BOARD_STATUS_BROADCAST_MIN_INTERVAL_MS: u64 = 200;
pub(crate) const BOARD_SEEN_TIMEOUT_MS: u64 = 12_000;

#[derive(Debug, Clone, Copy)]
pub struct ConfirmedUmbilicalValveState {
    on: bool,
    received_at: std::time::Instant,
    simulation_ms: Option<u64>,
}

impl ConfirmedUmbilicalValveState {
    fn fresh_at(&self, now: std::time::Instant, simulation_ms: Option<u64>) -> bool {
        match (self.simulation_ms, simulation_ms) {
            (Some(captured), Some(now)) => now
                .checked_sub(captured)
                .is_some_and(|age| u128::from(age) <= UMBILICAL_PENDING_VALVE_TIMEOUT.as_millis()),
            (None, None) => now
                .checked_duration_since(self.received_at)
                .is_some_and(|age| age <= UMBILICAL_PENDING_VALVE_TIMEOUT),
            _ => false,
        }
    }

    // This is source-capture ordering, never proof of physical command execution.
    fn after_pending(
        &self,
        pending: &PendingUmbilicalValveState,
        now: std::time::Instant,
        simulation_ms: Option<u64>,
    ) -> bool {
        self.fresh_at(now, simulation_ms)
            && self.received_at > pending.set_at
            && match (self.simulation_ms, pending.simulation_ms) {
                (Some(captured), Some(target)) => captured > target,
                (None, None) => true,
                _ => false,
            }
    }

    fn source_capture(
        on: bool,
        receipt_at: std::time::Instant,
        receipt_simulation_ms: Option<u64>,
        age_ms: u64,
    ) -> Option<Self> {
        if age_ms > UMBILICAL_PENDING_VALVE_TIMEOUT.as_millis() as u64 {
            return None;
        }
        let captured_at = receipt_at.checked_sub(std::time::Duration::from_millis(age_ms))?;
        let simulation_ms = match receipt_simulation_ms {
            Some(now) => Some(now.checked_sub(age_ms)?),
            None => None,
        };
        Some(Self {
            on,
            received_at: captured_at,
            simulation_ms,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PendingUmbilicalValveState {
    pub target: bool,
    pub set_at: std::time::Instant,
    simulation_ms: Option<u64>,
}
impl PendingUmbilicalValveState {
    fn expired(&self, timeout: std::time::Duration) -> bool {
        match (self.simulation_ms, crate::simulation_clock_ms()) {
            (Some(start), Some(now)) => now
                .checked_sub(start)
                .is_none_or(|elapsed| u128::from(elapsed) >= timeout.as_millis()),
            _ => self.set_at.elapsed() >= timeout,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BoardStatus {
    pub packet_count: u64,
    pub last_seen_ms: Option<u64>,
    /// Actual packet receipt in explicit model time, never a projected wall age.
    pub last_seen_model_ms: Option<u64>,
    pub last_seen_instant: Option<std::time::Instant>,
    pub ema_gap_ms: Option<u64>,
    pub warned: bool,
}

impl BoardStatus {
    fn accepts_packet_at(
        &self,
        received_at: std::time::Instant,
        simulation_ms: Option<u64>,
    ) -> bool {
        if self
            .last_seen_instant
            .is_some_and(|last| received_at <= last)
        {
            return false;
        }
        // Cached discovery has no actual packet clock-domain anchor yet.
        if self.packet_count == 0 {
            return true;
        }
        match (self.last_seen_model_ms, simulation_ms) {
            (Some(last), Some(now)) => now >= last,
            (None, None) => true,
            _ => false,
        }
    }

    /// Route age must never replace more recent packet evidence. In particular,
    /// iterating several routes on one relay must not make the oldest win.
    fn observe_route_age(&mut self, now: std::time::Instant, age_ms: u64) {
        if let Some(observed) = now.checked_sub(std::time::Duration::from_millis(age_ms)) {
            self.last_seen_instant = Some(
                self.last_seen_instant
                    .map_or(observed, |existing| existing.max(observed)),
            );
        }
    }
}

thread_local! {
    /// Set while `AppState::deferring_daq_launch_clock` holds this thread's
    /// DAQ launch-clock publication back; true once one was held back.
    static DEFERRED_DAQ_CLOCK: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[derive(Clone)]
pub struct AppState {
    /// Status routes pushed over `/ws` (`resource_push`).
    pub(crate) resource_push: Arc<crate::resource_push::Hub>,
    /// Pair extra hardware: live pairing codes and claim limits (`device_pairing`).
    pub(crate) device_pairing: Arc<crate::device_pairing::Registry>,
    pub(crate) fill_recording: std::sync::Arc<crate::fill_recording::Runtime>,
    pub(crate) control_ingress: Arc<crate::control_ingress::Registry>,
    /// Optional ring buffer for full telemetry packets (not JSON)
    pub ring_buffer: Arc<Mutex<RingBuffer<crate::ring_buffer::ReceivedPacket>>>,
    /// Packets the ingest took from the ring, for the safety task's checks.
    pub(crate) safety_tap: Arc<Mutex<crate::ring_buffer::SafetyTap>>,

    /// Commands from frontend → server (Arm, Disarm, Abort, etc.)
    pub cmd_tx: mpsc::Sender<TelemetryCommand>,

    /// Telemetry stream → frontend
    pub ws_tx: broadcast::Sender<TelemetryRow>,

    /// Warning messages → frontend
    pub warnings_tx: broadcast::Sender<WarningMsg>,

    /// Error messages → frontend
    pub errors_tx: broadcast::Sender<ErrorMsg>,

    /// Shared alert-ack state broadcast to connected frontends.
    pub alert_ack_state: Arc<Mutex<AlertAckStateMsg>>,

    pub alert_conditions: Arc<crate::alert_condition_runtime::Runtime>,

    /// Broadcast whenever shared alert-ack state changes.
    pub alert_ack_tx: broadcast::Sender<AlertAckStateMsg>,
    /// A recorded disconnection acknowledgement changed. Viewers reload their authorized list.
    pub disconnection_notes_tx: broadcast::Sender<()>,
    /// A shared alert occurrence review was recorded. Viewers reload `GET /api/alerts/reviews`.
    pub alert_reviews_tx: broadcast::Sender<()>,

    /// Dashboard reset events → frontend
    pub dashboard_reset_tx: broadcast::Sender<()>,

    /// Current telemetry/application SQLite database used by HTTP seeds.
    pub db: Arc<Mutex<SqlitePool>>,

    /// Current telemetry DB path on disk.
    pub db_path: Arc<Mutex<String>>,

    /// Placeholder telemetry DB path used while not recording to a timestamped session DB.
    pub placeholder_db_path: String,

    /// Rolling recording ring and protected event captures.
    pub recording_store: Arc<crate::recording_store::Store>,

    /// Shared DB writer/control queue.
    pub db_queue_tx: mpsc::Sender<DbQueueItem>,

    /// Runtime captured at initialization for asynchronous writes from SDK threads.
    pub db_write_runtime: tokio::runtime::Handle,

    /// Separate SQLite database for auth sessions.
    pub auth_db: SqlitePool,

    /// Current flight state
    pub state: Arc<Mutex<FlightState>>,

    /// Flight state updates → frontend
    pub state_tx: broadcast::Sender<FlightStateMsg>,

    /// GPIO interface
    pub gpio: Arc<GpioPins>,

    /// Board heartbeat status
    pub board_status: Arc<Mutex<HashMap<Board, BoardStatus>>>,

    /// Board status updates → frontend
    pub board_status_tx: broadcast::Sender<BoardStatusMsg>,

    /// Last time a packet-driven board-status snapshot was broadcast.
    pub last_board_status_broadcast_ms: Arc<AtomicU64>,

    /// Last time (ms) any telemetry packet was received by the router.
    pub last_packet_rx_ms: Arc<AtomicU64>,

    /// Umbilical valve states keyed by command id (u8)
    pub umbilical_valve_states: Arc<Mutex<HashMap<u8, ConfirmedUmbilicalValveState>>>,

    /// Pending umbilical valve targets keyed by canonical command id (u8).
    pub pending_umbilical_valve_states: Arc<Mutex<HashMap<u8, PendingUmbilicalValveState>>>,

    /// Latest fuel tank pressure (psi)
    pub latest_ox_tank_pressure: Arc<Mutex<Option<f32>>>,
    pub gse: Arc<crate::gse::Owner>,
    /// Committed operator selection for presentation; mutation still validates Runtime revision.
    pub phase_control_selected: Arc<AtomicBool>,
    pub phase_control_revision: Arc<AtomicU64>,
    pub phase_control_public: Arc<Mutex<Option<crate::operator_phase::PublicSnapshot>>>,
    pub sequence_progress: Arc<crate::sequence_progress_service::Shared>,
    /// Monotonic queued-automatic-intent epoch; never reset with GSE Runtime.
    pub(crate) automatic_generation: Arc<AtomicU64>,
    pub(crate) operator_queue: Arc<crate::operator_queue::Control>,
    pub(crate) operator_admission_barrier: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) operator_dispatch_inflight: Arc<AtomicUsize>,
    pub(crate) manual_abort_intent: Arc<crate::manual_abort_intent::ManualAbortIntent>,
    /// Re-sends a retained operator Abort over radio loss (`manual_abort_resend`).
    pub(crate) abort_resend: Arc<crate::manual_abort_resend::AbortResend>,
    /// Deployments this launch cycle already reported (`recovery_events`).
    pub(crate) recovery_events: Arc<crate::recovery_events::Ledger>,
    pub(crate) deferred_abort: Arc<crate::deferred_abort::Inbox>,
    pub(crate) board_recovery: Arc<crate::board_recovery::Runtime>,
    pub(crate) igniter_sense: Arc<Mutex<crate::igniter_sense::Tracker>>,
    pub(crate) board_abort: Arc<crate::board_abort::Runtime>,
    pub(crate) launch_dedup_revision: Arc<AtomicU64>,
    pub(crate) board_abort_tx: broadcast::Sender<crate::board_abort::Snapshot>,
    pub(crate) plumbing_drive: Arc<crate::actuator_plumbing::Runtime>,
    /// The board an OTA update runs on: its valve and sequence commands are
    /// refused meanwhile (`firmware_update::interlock`).
    pub(crate) ota_interlock: Arc<crate::firmware_update::OtaInterlock>,

    /// Latest calibrated fill-mass estimate from 1000kg loadcell.
    pub latest_fill_mass_kg: Arc<Mutex<Option<f32>>>,

    /// Loadcell calibration data loaded from JSON and editable at runtime.
    pub loadcell_processing: Arc<crate::loadcell_zero::Service>,
    pub kg50_input_sync: Arc<crate::kg50_input_sync::Tracker>,
    pub kg1000_input_sync: Arc<crate::kg1000_input_sync::Kg1000Tracker>,
    /// Board config identity readback and resync (board_config_sync).
    pub(crate) board_config_sync: Arc<crate::board_config_sync::Runtime>,
    /// DAQ DAC signal generator lease, validation and sweep state.
    pub(crate) daq_dac: Arc<crate::daq_dac::Runtime>,
    pub network_traffic: Arc<Mutex<crate::network_traffic::Sampler>>,
    pub network_health: Arc<Mutex<crate::network_health::Tracker>>,
    pub loadcell_calibration: Arc<Mutex<LoadcellCalibrationFile>>,
    pub auto_zero: Arc<Mutex<crate::auto_zero::Runtime>>,
    pub daq_log_session: Arc<Mutex<u64>>,

    /// Broadcast shutdown notifications to long-running background tasks.
    pub shutdown_tx: broadcast::Sender<()>,

    /// True once app-wide shutdown has been requested.
    pub shutdown_requested: Arc<AtomicBool>,

    /// Number of in-flight async DB writes (alerts/warnings/errors).
    pub pending_db_writes: Arc<AtomicUsize>,

    /// Software TX ownership from callback admission through physical write.
    pub transport_tx_activity: Arc<crate::telemetry_task::TransportTxActivity>,
    /// Physical writer ownership on the AV-bay radio side only. Kept apart
    /// from the umbilical ledger so a fill-board recovery can tell that
    /// nothing is still being written toward the boards it resets.
    pub radio_tx_activity: Arc<crate::telemetry_task::TransportTxActivity>,
    pub ignition_observer: Arc<crate::ignition_pair::observer::Observer>,

    /// Notifies waiters when pending DB writes changes.
    pub db_write_notify: Arc<Notify>,

    /// Bounded notification-center history; live popups are separate WS events.
    pub notifications: Arc<Mutex<Vec<PersistentNotification>>>,

    /// Broadcast whenever notifications list changes.
    pub notifications_tx: broadcast::Sender<Vec<PersistentNotification>>,

    /// Monotonic ID source for notifications.
    pub next_notification_id: Arc<AtomicU64>,

    /// Telemetry-network/backend messages shown in the dashboard Messages tab.
    pub messages: Arc<Mutex<Vec<PersistentNotification>>>,

    /// Broadcast whenever telemetry/backend messages change.
    pub messages_tx: broadcast::Sender<Vec<PersistentNotification>>,

    /// Monotonic ID source for backend messages.
    pub next_message_id: Arc<AtomicU64>,

    /// Current action policy (enabled/disabled/blink hints) for UI + command gating.
    pub action_policy: Arc<Mutex<ActionPolicyMsg>>,

    /// Latest live sequence step snapshot used to rebuild action policy outside the main loop.
    pub sequence_policy_state: Arc<Mutex<SequencePolicyState>>,

    /// Broadcast whenever action policy changes.
    pub action_policy_tx: broadcast::Sender<ActionPolicyMsg>,

    /// Current fill-target configuration used by state summaries and fill controls.
    pub fill_targets: Arc<Mutex<FillTargetsConfig>>,

    /// Broadcast whenever fill targets change.
    pub fill_targets_tx: broadcast::Sender<FillTargetsConfig>,

    /// Current launch clock snapshot used by reconnect seeds and live UI updates.
    pub launch_history: crate::launch_history::Shared,
    pub launch_clock: Arc<Mutex<LaunchClockMsg>>,

    /// Broadcast whenever the launch clock changes.
    pub launch_clock_tx: broadcast::Sender<LaunchClockMsg>,

    /// True after a launch command has been queued to the valve board but before
    /// the valve board confirms that its sequence started.
    pub launch_sequence_command_pending: Arc<AtomicBool>,

    /// Launch admission and station mode changes, under one lock: a Launch
    /// holds mode changes from admission until its countdown starts.
    pub launch_mode_gate: Arc<crate::launch_mode_gate::LaunchModeGate>,

    /// True after a successful launch initiation until explicitly reset or process restart.
    pub launch_indicator_latched: Arc<AtomicBool>,
    /// HITL: Launch seen and Reset all boards not completed since; the
    /// action policy's valve-press warning (presentation only).
    pub hitl_launch_watch: Arc<crate::hitl_launch_watch::Watch>,

    /// True after any abort path has triggered until process restart.
    pub abort_indicator_latched: Arc<AtomicBool>,
    /// The FC's detailed phase from its own state report (shown beside "In flight").
    pub fc_phase: Arc<crate::fc_phase::Tracker>,
    /// The FC's Kalman filter status from its BOARD_HEALTH (fc_estimator).
    pub fc_estimator: Arc<crate::fc_estimator::Tracker>,
    /// The FC's integrated ground test status from its BOARD_HEALTH (igt).
    pub igt: Arc<crate::igt::Tracker>,
    /// Personnel proximity lockout: device flags, settings, override
    /// (proximity_lock, docs/proximity-lock.md).
    pub proximity: Arc<crate::proximity_lock::Tracker>,
    /// Recovery search session and opted-in searchers' tracks
    /// (recovery_search, docs/backend/recovery-search.md).
    pub recovery_search: Arc<crate::recovery_search::Store>,
    /// Equipment values set ahead of time (regulator set pressures),
    /// served as a generic list (station_parameters,
    /// docs/backend/station-parameters.md).
    pub station_parameters: Arc<crate::station_parameters::Store>,

    pub hitl_button_interlock_enabled: Arc<AtomicBool>,

    pub hitl_launch_interlock_enabled: Arc<AtomicBool>,
    pub(crate) hitl_safety_interlocks: Arc<[AtomicBool; 4]>,

    pub hitl_physical_launch_uses_ground_station: Arc<AtomicBool>,

    /// Current recording state snapshot.
    pub recording_status: Arc<Mutex<RecordingStatusMsg>>,

    /// Broadcast whenever recording state changes.
    pub recording_status_tx: broadcast::Sender<RecordingStatusMsg>,

    /// Last accepted command timestamp by command name.
    pub last_command_ms: Arc<Mutex<HashMap<String, u64>>>,

    /// Monotonic counter for operator requests to continue a failed fill sequence.
    pub fill_sequence_continue_requests: Arc<AtomicU64>,

    /// Administrator "launch sequence only" setting.
    pub sequence_access: Arc<crate::sequence_access::SequenceAccess>,

    /// Administrator choice of valve or sequence control for the panel buttons.
    pub panel_control: Arc<crate::panel_control::PanelControl>,

    /// In-memory recent telemetry cache used to bridge DB write lag during reseed.
    pub recent_telemetry_cache: Arc<Mutex<VecDeque<TelemetryRow>>>,

    /// Latest raw GPS fix values keyed by sender ID.
    pub latest_gps_fix_by_sender: Arc<Mutex<HashMap<String, Vec<Option<f32>>>>>,

    /// Latest GPS satellite count keyed by sender ID.
    pub latest_gps_satellites_by_sender: Arc<Mutex<HashMap<String, u8>>>,

    /// In-memory recent alerts cache used to bridge DB write lag during reseed.
    pub recent_alerts_cache: Arc<Mutex<VecDeque<AlertDto>>>,

    /// Whether the av-bay (rocket) comms link is physically present.
    pub av_bay_comms_connected: Arc<AtomicBool>,

    /// Whether the fill-system (umbilical) comms link is physically present.
    pub fill_comms_connected: Arc<AtomicBool>,

    /// Shared router handle used for exporting discovery topology.
    pub topology_router: Arc<OnceLock<Arc<Router>>>,

    /// Authentication and authorization manager.
    pub auth: Arc<AuthManager>,
}

/// RRLS takeover policy: the primary is out of range, so the RRLS grants the
/// AV-bay commands it sends itself and says why everything else is unavailable.
fn rrls_takeover_policy(local: ActionPolicyMsg) -> ActionPolicyMsg {
    let mut policy = ActionPolicyMsg {
        command_flags: Default::default(),
        local_phase_controls: false,
        local_phase_controls_reason: Some(
            "Phase steps require the primary GroundStation connection.".into(),
        ),
        launch_zero: None,
        station_recovery: None,
        hitl_launch_reset: None,
        key_enabled: true,
        software_buttons_enabled: true,
        controls: local.controls,
    };
    for control in &mut policy.controls {
        let local_only = crate::command_proxy::local_operation(&control.cmd);
        if crate::command_proxy::takeover_operation(&control.cmd) || local_only {
            control.enabled = true;
            control.disabled_reason = None;
        } else if control.cmd != "Abort" {
            control.enabled = false;
            control.blink = crate::sequences::BlinkMode::None;
            control.disabled_reason = Some("RRLS takeover: the primary GroundStation is out of range, and this control needs it (fill system, launch or ignition).".into());
        }
    }
    for name in crate::sequences::all_command_names() {
        if crate::command_proxy::takeover_operation(name)
            && !policy.controls.iter().any(|c| c.cmd == name)
        {
            policy.controls.push(crate::sequences::ActionControl {
                attempt_message: None,
                confirm: None,
                disabled_reason: None,
                requested: None,
                network_note: None,
                progress: None,
                cmd: name.into(),
                enabled: true,
                blink: crate::sequences::BlinkMode::None,
                actuated: None,
            });
        }
    }
    policy
}

fn command_dedup_key(cmd: &TelemetryCommand) -> String {
    format!("dedup:{cmd:?}")
}

fn launch_clock_for_transition(
    current: &LaunchClockMsg,
    next_state: FlightState,
    timestamp_ms: i64,
) -> Option<LaunchClockMsg> {
    Some(match next_state {
        FlightState::Launch
            if matches!(
                current.kind,
                LaunchClockKind::TMinus | LaunchClockKind::TPlus
            ) =>
        {
            current.clone()
        }
        FlightState::Launch => launch_countdown_clock(timestamp_ms),
        FlightState::Ascent | FlightState::InFlight if current.kind == LaunchClockKind::TPlus => {
            current.clone()
        }
        FlightState::Ascent | FlightState::InFlight => LaunchClockMsg {
            kind: LaunchClockKind::TPlus,
            anchor_timestamp_ms: Some(t_plus_anchor_timestamp(current, timestamp_ms)),
            duration_ms: None,
        },
        FlightState::Startup
        | FlightState::Idle
        | FlightState::PreFill
        | FlightState::FillTest
        | FlightState::NitrogenFill
        | FlightState::NitrousFill
        | FlightState::Armed
            if matches!(
                current.kind,
                LaunchClockKind::TMinus | LaunchClockKind::TPlus
            ) =>
        {
            current.clone()
        }
        FlightState::Startup
        | FlightState::Idle
        | FlightState::PreFill
        | FlightState::FillTest
        | FlightState::NitrogenFill
        | FlightState::NitrousFill
        | FlightState::Armed => LaunchClockMsg::idle(),
        _ => return None,
    })
}

pub(crate) fn monotonic_launch_clock_update(
    current: &LaunchClockMsg,
    requested: LaunchClockMsg,
) -> LaunchClockMsg {
    match (current.kind, requested.kind) {
        // T+ is final for a launch. Preserve the first anchor and reject stale state packets,
        // repeated launch commands, or repeated ascent packets that would re-anchor elapsed time.
        (LaunchClockKind::TPlus, _) => current.clone(),
        // T- may advance to T+, but it may not be restarted or reset back to idle.
        (LaunchClockKind::TMinus, LaunchClockKind::Idle | LaunchClockKind::TMinus) => {
            current.clone()
        }
        (LaunchClockKind::TMinus, LaunchClockKind::TPlus) | (LaunchClockKind::Idle, _) => requested,
    }
}

pub fn launch_countdown_clock(timestamp_ms: i64) -> LaunchClockMsg {
    LaunchClockMsg {
        kind: LaunchClockKind::TMinus,
        anchor_timestamp_ms: Some(timestamp_ms),
        duration_ms: Some(LAUNCH_COUNTDOWN_DURATION_MS),
    }
}

fn t_plus_anchor_timestamp(current: &LaunchClockMsg, timestamp_ms: i64) -> i64 {
    match (
        current.kind,
        current.anchor_timestamp_ms,
        current.duration_ms,
    ) {
        (LaunchClockKind::TMinus, Some(anchor_timestamp_ms), Some(duration_ms)) => {
            (anchor_timestamp_ms + duration_ms).min(timestamp_ms)
        }
        _ => timestamp_ms,
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod valve_source_clock_tests;

#[cfg(test)]
mod capture_order_tests;

// The safety catalog (safety_catalog_rules.rs `enforced_in`) cites the
// functions below by this file's path, so they stay here.
impl AppState {
    pub fn expire_pending_umbilical_valve_states(&self, max_age: std::time::Duration) -> bool {
        let retract_running = crate::actuator_plumbing::retract_motion_active(self);
        let mut pending = self.pending_umbilical_valve_states.lock().unwrap();
        let before = pending.len();
        let mut confirmed = self.umbilical_valve_states.lock().unwrap();
        pending.retain(|key, state| {
            // A retraction the actuator reports running keeps its intent
            // until the timed move completes and reports retracted.
            let fresh = !state.expired(max_age)
                || (retract_running && *key == RETRACT_PLUMBING_KEY && state.target);
            if !fresh {
                confirmed.remove(key);
            }
            fresh
        });
        pending.len() != before
    }
}

impl AppState {
    pub fn hitl_button_interlock_satisfied(&self) -> bool {
        if !self.hitl_button_interlock_enabled() {
            return true;
        }
        self.gpio
            .read_input_pin(crate::gpio_panel::ALL_BUTTONS_ENABLE_PIN)
            .unwrap_or(false)
    }
}

impl AppState {
    pub fn hitl_launch_interlock_satisfied(&self) -> bool {
        if !self.hitl_launch_interlock_enabled() {
            return true;
        }
        self.gpio
            .read_input_pin(crate::gpio_panel::LAUNCH_ARM_PIN)
            .unwrap_or(false)
    }
}
