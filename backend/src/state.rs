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

    /// Latest calibrated fill-mass estimate from 1000kg loadcell.
    pub latest_fill_mass_kg: Arc<Mutex<Option<f32>>>,

    /// Loadcell calibration data loaded from JSON and editable at runtime.
    pub loadcell_processing: Arc<crate::loadcell_zero::Service>,
    pub kg50_input_sync: Arc<crate::kg50_input_sync::Tracker>,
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
        local_phase_controls: false,
        local_phase_controls_reason: Some(
            "Phase steps require the primary GroundStation connection.".into(),
        ),
        launch_zero: None,
        station_recovery: None,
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

impl AppState {
    // HITL has no Abort-delivery gate that needs both ledgers at once.
    #[cfg(test)]
    pub(crate) fn has_pending_recovery_control_tx(&self) -> bool {
        self.has_pending_umbilical_control_tx() || self.has_pending_radio_control_tx()
    }
    /// A controller frame still owned by the umbilical writer (fill boards).
    pub(crate) fn has_pending_umbilical_control_tx(&self) -> bool {
        self.transport_tx_activity.has_pending_control()
    }
    /// A controller frame still owned by the AV-bay radio writer or the RRLS relay.
    pub(crate) fn has_pending_radio_control_tx(&self) -> bool {
        self.radio_tx_activity.has_pending_control() || crate::rrls::has_pending_recovery_control()
    }
    #[cfg(test)]
    pub(crate) fn has_pending_transport_tx(&self) -> bool {
        self.transport_tx_activity.has_pending()
            || self.radio_tx_activity.has_pending()
            || crate::rrls::status().queued_frames != 0
    }

    /// Reset derived samples after a physical KG50 input change. The caller
    /// invalidates GSE mass under its own sequence lock.
    pub fn clear_kg50_samples(&self) {
        self.loadcell_processing.reset_kg50_input();
        self.auto_zero.lock().unwrap().reset_kg50_input();
        self.recent_telemetry_cache.lock().unwrap().retain(|r| {
            !matches!(
                r.data_type.as_str(),
                "KG50" | "LOADCELL_50_WEIGHT_KG" | "LOADCELL_FILL_PERCENT"
            )
        });
        *self.latest_fill_mass_kg.lock().unwrap() = None;
        for data_type in ["KG50", "LOADCELL_50_WEIGHT_KG", "LOADCELL_FILL_PERCENT"] {
            let row = crate::types::TelemetryRow {
                timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
                data_type: data_type.into(),
                sender_id: "DAQ".into(),
                values: vec![None],
                over_range: 0,
                over_range_low: 0,
            };
            self.cache_recent_telemetry(row.clone());
            let _ = self.ws_tx.send(row);
        }
    }
    pub(crate) fn board_from_network_sender(&self, sender: &str) -> Option<Board> {
        if let Some(board) = Board::from_sender_id(canonical_sender_id(sender)) {
            return Some(board);
        }

        let address = sender
            .strip_prefix("@addr:")
            .and_then(|value| value.parse::<u32>().ok())?;
        if let Some(hostname) = self
            .topology_router
            .get()
            .and_then(|router| router.resolve_address(address))
            .map(|resolved| resolved.hostname)
        {
            return Board::from_sender_id(canonical_sender_id(hostname.as_ref()));
        }
        // Not yet resolved (an RRLS that has only listened, or before the
        // address advertisement): the compact source is the deterministic wire
        // identity of the board's sender name.
        Board::ALL
            .iter()
            .copied()
            .find(|board| sedsnet::packet::sender_address_u32(board.sender_id()) == address)
    }

    /// Converts compact on-wire address senders back to the stable board ID
    /// used by telemetry layout filters, persistence, and UI grouping.
    pub(crate) fn canonical_network_sender_id(&self, sender: &str) -> String {
        self.board_from_network_sender(sender)
            .map(|board| board.sender_id().to_string())
            .unwrap_or_else(|| canonical_sender_id(sender).to_string())
    }

    fn queue_router_flight_state_update(&self, next_state: FlightState) {
        // RRLS projects the primary's state locally; observing it is not a
        // request to publish that state back through its read-only router.
        if crate::rrls::is_rrls() {
            return;
        }
        self.publish_router_flight_state(next_state);
    }

    fn publish_router_flight_state(&self, next_state: FlightState) {
        let Some(router) = self.topology_router.get() else {
            log::warn!(
                "flight-state change not dispatched because topology router is not initialized state={next_state:?}"
            );
            return;
        };
        if let Err(err) = crate::network_variables::set_flight_state(router, next_state as u8) {
            log::warn!("failed to persist or publish flight-state network variable: {err}");
        }
    }

    pub fn sequence_policy_state_snapshot(&self) -> SequencePolicyState {
        *self.sequence_policy_state.lock().unwrap()
    }

    #[cfg(test)]
    pub fn set_sequence_policy_state(&self, snapshot: SequencePolicyState) {
        *self.sequence_policy_state.lock().unwrap() = snapshot;
    }

    pub fn telemetry_db_pool(&self) -> SqlitePool {
        self.db.lock().unwrap().clone()
    }

    pub fn telemetry_db_path(&self) -> String {
        self.db_path.lock().unwrap().clone()
    }

    pub fn replace_telemetry_db(&self, db: SqlitePool, path: String) {
        *self.db.lock().unwrap() = db;
        *self.db_path.lock().unwrap() = path.clone();
        let mut recording = self.recording_status.lock().unwrap();
        recording.db_path = Some(path);
    }

    /// The DB actor owns mode/path; capture fields are kept from the current
    /// status (owned by `update_recording_captures`).
    pub fn set_recording_status(&self, mut status: RecordingStatusMsg) {
        {
            let mut current = self.recording_status.lock().unwrap();
            status.captures = current.captures.clone();
            status.always_on = self.recording_store.rolling_enabled();
            *current = status.clone();
        }
        let _ = self.recording_status_tx.send(status);
        let current_policy = self.action_policy_snapshot();
        self.set_action_policy(current_policy);
    }

    /// Publishes the in-progress event captures to every client.
    pub fn update_recording_captures(&self, captures: Vec<crate::recording_store::CaptureBrief>) {
        let status = {
            let mut current = self.recording_status.lock().unwrap();
            if current.captures == captures {
                return;
            }
            current.captures = captures;
            current.always_on = self.recording_store.rolling_enabled();
            current.clone()
        };
        let _ = self.recording_status_tx.send(status);
    }

    pub fn recording_status_snapshot(&self) -> RecordingStatusMsg {
        self.recording_status.lock().unwrap().clone()
    }

    pub fn broadcast_dashboard_reset(&self) {
        let _ = self.dashboard_reset_tx.send(());
    }

    /// Returns the shared backend-driven alert-ack snapshot.
    pub fn alert_ack_state_snapshot(&self) -> AlertAckStateMsg {
        self.alert_ack_state.lock().unwrap().clone()
    }

    /// Updates warning and error ack timestamps together and broadcasts once if either changed.
    pub fn acknowledge_alerts_through(
        &self,
        warning_timestamp_ms: i64,
        error_timestamp_ms: i64,
    ) -> AlertAckStateMsg {
        let mut slot = self.alert_ack_state.lock().unwrap();
        let next_warning_ts = warning_timestamp_ms.max(slot.warning_ack_timestamp_ms);
        let next_error_ts = error_timestamp_ms.max(slot.error_ack_timestamp_ms);
        let changed = next_warning_ts != slot.warning_ack_timestamp_ms
            || next_error_ts != slot.error_ack_timestamp_ms;

        slot.warning_ack_timestamp_ms = next_warning_ts;
        slot.error_ack_timestamp_ms = next_error_ts;
        let snapshot = slot.clone();
        drop(slot);

        if changed {
            let _ = self.alert_ack_tx.send(snapshot.clone());
        }

        snapshot
    }

    /// Hide events at or before `cutoff_ms` from history and the alarm cache,
    /// and tell every viewer. Acknowledgments and active conditions are unchanged.
    pub fn clear_alert_history_through(&self, cutoff_ms: i64) -> AlertAckStateMsg {
        let mut slot = self.alert_ack_state.lock().unwrap();
        let changed = cutoff_ms > slot.history_cleared_through_ms;
        slot.history_cleared_through_ms = slot.history_cleared_through_ms.max(cutoff_ms);
        let snapshot = slot.clone();
        drop(slot);
        self.recent_alerts_cache
            .lock()
            .unwrap()
            .retain(|alert| alert.timestamp_ms > snapshot.history_cleared_through_ms);
        if changed {
            let _ = self.alert_ack_tx.send(snapshot.clone());
        }
        snapshot
    }

    pub fn launch_clock_snapshot(&self) -> LaunchClockMsg {
        self.launch_clock.lock().unwrap().clone()
    }

    /// UI projection only; never changes canonical anchors or publishes DAQ traffic.
    pub fn launch_clock_presentation_snapshot(&self) -> LaunchClockMsg {
        telemetry_task::procedure_clock::now().presentation(&self.launch_clock_snapshot())
    }

    pub fn set_launch_clock(&self, launch_clock: LaunchClockMsg) {
        let generation = crate::gse::automatic_generation(self);
        if crate::rrls::is_rrls() {
            return;
        }
        // Reading an unchanged clock has no journal, session, or SDK effects.
        // Some serialized state-policy callers already hold DISPATCH; do not
        // reacquire it for a transition which cannot change the clock.
        {
            let current = self.launch_clock.lock().unwrap();
            if monotonic_launch_clock_update(&current, launch_clock.clone()) == *current {
                return;
            }
        }
        let Some(claim) = crate::gse::claim_operator_dispatch(self, generation) else {
            return;
        };
        self.set_launch_clock_admitted(launch_clock, &claim);
    }

    fn set_launch_clock_admitted(
        &self,
        launch_clock: LaunchClockMsg,
        claim: &crate::gse::OperatorDispatchClaim,
    ) {
        if crate::rrls::is_rrls() {
            return;
        }
        let clock_now = telemetry_task::procedure_clock::now();
        let mut current = self.launch_clock.lock().unwrap();
        let next = monotonic_launch_clock_update(&current, launch_clock);
        if *current == next {
            return;
        }

        let committed = {
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            history.update_primary(next.clone(), clock_now.timestamp_ms(), mono)
        };
        let next = match committed {
            Ok(record) => record.clock,
            Err(error) => {
                drop(current);
                self.add_notification(format!("Launch clock was not saved: {error}"));
                return;
            }
        };
        if *current == next {
            return;
        }
        *current = next.clone();
        drop(current);
        if next.kind != LaunchClockKind::Idle {
            // The countdown holds mode changes from here; the sent Launch,
            // checked before the clock, no longer needs to.
            self.launch_mode_gate.clear_sent();
        }
        self.publish_daq_launch_clock(&next, claim);
        let _ = self.launch_clock_tx.send(next);
    }

    pub fn reset_launch_clock(&self) {
        if let Err(error) = self.try_reset_launch_clock() {
            self.add_notification(format!("T clock reset failed: {error}"));
        }
    }
    pub fn try_reset_launch_clock(&self) -> anyhow::Result<()> {
        self.reset_clock_if_expected(None)
    }
    pub fn try_reset_expected_launch_clock(
        &self,
        expected: &crate::launch_history::ClockRecord,
    ) -> anyhow::Result<()> {
        self.reset_clock_if_expected(Some(expected))
    }
    fn reset_clock_if_expected(
        &self,
        expected: Option<&crate::launch_history::ClockRecord>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !crate::rrls::is_rrls(),
            "Only the primary GroundStation can reset T clock"
        );
        let generation = crate::gse::automatic_generation(self);
        let claim = crate::gse::claim_operator_dispatch(self, generation).ok_or_else(|| {
            anyhow::anyhow!("Recovery admission is closed; T clock was not reset")
        })?;
        let clock_now = telemetry_task::procedure_clock::now();
        let mut current = self.launch_clock.lock().unwrap();
        let next = {
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            match expected {
                Some(expected) => {
                    history.reset_expected_primary(expected, clock_now.timestamp_ms(), mono)?
                }
                None => history.reset_primary(clock_now.timestamp_ms(), mono)?,
            }
            .clock
        };
        self.clear_launch_sequence_command_pending();
        self.launch_mode_gate.clear_sent();
        *current = next.clone();
        drop(current);
        // A T-clock reset (also part of Reset all boards) starts a new flight.
        crate::flight_maxima::reset();
        self.publish_daq_launch_clock(&next, &claim);
        let _ = self.launch_clock_tx.send(next);
        Ok(())
    }

    pub fn apply_primary_launch_clock(
        &self,
        record: crate::launch_history::ClockRecord,
    ) -> anyhow::Result<bool> {
        let clock_now = telemetry_task::procedure_clock::now();
        let mut current = self.launch_clock.lock().unwrap();
        let changed = {
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            history.apply_primary(record.clone(), true, clock_now.timestamp_ms(), mono)?
        };
        // A newer clock from the primary's station-state broadcast stays on
        // screen; this slower signed reply only updates the journal.
        if changed && !crate::station_state::clock_newer_than(&record) {
            *current = record.clock.clone();
            drop(current);
            let _ = self.launch_clock_tx.send(record.clock);
        }
        Ok(changed)
    }

    pub fn confirm_new_launch_cycle(&self) {
        let generation = crate::gse::automatic_generation(self);
        if crate::rrls::is_rrls() {
            return;
        }
        let Some(claim) = crate::gse::claim_operator_dispatch(self, generation) else {
            return;
        };
        self.confirm_new_launch_cycle_admitted(&claim);
    }

    fn confirm_new_launch_cycle_admitted(&self, _claim: &crate::gse::OperatorDispatchClaim) {
        if crate::rrls::is_rrls() {
            return;
        }
        let clock_now = telemetry_task::procedure_clock::now();
        let result = {
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            history.confirm_new_launch_cycle(clock_now.timestamp_ms(), mono)
        };
        if let Err(error) = result {
            self.add_notification(format!("New launch clock session was not saved: {error}"));
        }
    }
    pub fn begin_daq_launch_log(&self) {
        let generation = crate::gse::automatic_generation(self);
        if crate::rrls::is_rrls() {
            return;
        }
        let Some(claim) = crate::gse::claim_operator_dispatch(self, generation) else {
            return;
        };
        self.confirm_new_launch_cycle_admitted(&claim);
        // Rotate at command acceptance, without starting the UI clock before
        // Valve confirms the sequence. Its ACK/pilot report corrects T0 later.
        self.publish_daq_launch_clock(
            &launch_countdown_clock(telemetry_task::procedure_clock::timestamp_ms()),
            &claim,
        );
    }

    /// Run `publish` with this thread's DAQ launch-clock publication held
    /// back: it writes the network-variable file, which a caller under the
    /// dispatch gate must not wait for. Returns `publish`'s value and whether
    /// a publication was held back; the caller then makes it with
    /// `publish_current_daq_launch_clock` once the gate is released.
    pub(crate) fn deferring_daq_launch_clock<T>(publish: impl FnOnce() -> T) -> (T, bool) {
        let outer = DEFERRED_DAQ_CLOCK.with(|deferred| deferred.replace(Some(false)));
        let value = publish();
        let held = DEFERRED_DAQ_CLOCK.with(|deferred| deferred.replace(outer)) == Some(true);
        (value, held)
    }
    /// The held-back DAQ launch-clock publication: the clock in force now,
    /// so a newer one published meanwhile is never replaced by an older one.
    pub(crate) fn publish_current_daq_launch_clock(
        &self,
        claim: &crate::gse::OperatorDispatchClaim,
    ) {
        let clock = self.launch_clock_snapshot();
        self.publish_daq_launch_clock(&clock, claim);
    }

    fn publish_daq_launch_clock(
        &self,
        clock: &LaunchClockMsg,
        _claim: &crate::gse::OperatorDispatchClaim,
    ) {
        // RRLS displays the primary's launch clock without creating a DAQ
        // recording session or asking its read-only router to publish one.
        if crate::rrls::is_rrls() {
            return;
        }
        if DEFERRED_DAQ_CLOCK.with(|deferred| deferred.get().is_some()) {
            DEFERRED_DAQ_CLOCK.with(|deferred| deferred.set(Some(true)));
            return;
        }
        let mut session = self.daq_log_session.lock().unwrap();
        if clock.kind == LaunchClockKind::Idle {
            *session = 0;
        } else if *session == 0 {
            *session = crate::network_variables::next_daq_log_session(
                clock.anchor_timestamp_ms.unwrap_or(1),
            );
        }
        if let Some(router) = self.topology_router.get()
            && let Err(error) = crate::network_variables::set_daq_log_clock(router, *session, clock)
        {
            self.add_notification(format!(
                "DAQ launch log clock could not be published: {error}"
            ));
        }
        if let Some((snapshot, stamp)) =
            crate::network_variables::persisted_daq_log_clock_with_revision()
        {
            let clock_now = telemetry_task::procedure_clock::now();
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            if let Err(error) = history.retain_daq(snapshot, stamp, clock_now.timestamp_ms(), mono)
            {
                drop(history);
                self.add_notification(format!("DAQ launch clock snapshot was not saved: {error}"));
            }
        }
    }

    pub fn try_begin_launch_sequence_command(&self) -> bool {
        self.launch_sequence_command_pending
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn clear_launch_sequence_command_pending(&self) {
        self.launch_sequence_command_pending
            .store(false, Ordering::SeqCst);
    }

    pub fn launch_indicator_latched(&self) -> bool {
        self.launch_indicator_latched.load(Ordering::SeqCst)
    }

    pub fn set_launch_indicator_latched(&self, latched: bool) {
        self.launch_indicator_latched
            .store(latched, Ordering::SeqCst);
    }

    pub fn abort_indicator_latched(&self) -> bool {
        self.abort_indicator_latched.load(Ordering::SeqCst)
    }

    pub fn set_abort_indicator_latched(&self, latched: bool) {
        if latched {
            crate::operator_command_resend::note_abort(self);
            crate::daq_dac::note_abort(self);
        }
        self.abort_indicator_latched
            .store(latched, Ordering::SeqCst);
    }

    pub fn hitl_button_interlock_enabled(&self) -> bool {
        self.hitl_button_interlock_enabled.load(Ordering::SeqCst)
    }

    pub fn toggle_hitl_button_interlock(&self) -> bool {
        let mut next = false;
        self.board_abort.change_launch_context_if(|| {
            next = !self
                .hitl_button_interlock_enabled
                .fetch_xor(true, Ordering::AcqRel);
            true
        });
        next
    }

    pub fn hitl_launch_interlock_enabled(&self) -> bool {
        self.hitl_launch_interlock_enabled.load(Ordering::SeqCst)
    }

    pub fn toggle_hitl_launch_interlock(&self) -> bool {
        let mut next = false;
        self.board_abort.change_launch_context_if(|| {
            next = !self
                .hitl_launch_interlock_enabled
                .fetch_xor(true, Ordering::AcqRel);
            true
        });
        next
    }

    pub(crate) fn hitl_safety_interlock_enabled(&self, index: usize) -> bool {
        self.hitl_safety_interlocks[index].load(Ordering::Acquire)
    }
    pub(crate) fn toggle_hitl_safety_interlock(&self, index: usize) -> bool {
        let mut enabled = false;
        self.board_abort.change_launch_context_if(|| {
            enabled = !self.hitl_safety_interlocks[index].fetch_xor(true, Ordering::AcqRel);
            true
        });
        enabled
    }
    pub(crate) fn board_state_proof_enforced(&self) -> bool {
        if crate::runtime_mode::is_hitl() {
            self.hitl_safety_interlock_enabled(3)
        } else {
            true
        }
    }
    pub(crate) fn checklist_enforcement_enabled(&self) -> bool {
        if crate::runtime_mode::is_hitl() {
            self.hitl_safety_interlock_enabled(1)
        } else {
            true
        }
    }
    pub(crate) fn supply_enforcement_enabled(&self) -> bool {
        if crate::runtime_mode::is_hitl() {
            self.hitl_safety_interlock_enabled(2)
        } else {
            true
        }
    }
    pub fn hitl_physical_launch_uses_ground_station(&self) -> bool {
        self.hitl_physical_launch_uses_ground_station
            .load(Ordering::SeqCst)
    }

    pub fn toggle_hitl_physical_launch_mode(&self) -> bool {
        let mut next = false;
        self.board_abort.change_launch_context_if(|| {
            next = !self
                .hitl_physical_launch_uses_ground_station
                .fetch_xor(true, Ordering::AcqRel);
            true
        });
        next
    }

    pub fn hitl_button_interlock_satisfied(&self) -> bool {
        if !self.hitl_button_interlock_enabled() {
            return true;
        }
        self.gpio
            .read_input_pin(crate::gpio_panel::ALL_BUTTONS_ENABLE_PIN)
            .unwrap_or(false)
    }

    pub fn hitl_launch_interlock_satisfied(&self) -> bool {
        if !self.hitl_launch_interlock_enabled() {
            return true;
        }
        self.gpio
            .read_input_pin(crate::gpio_panel::LAUNCH_ARM_PIN)
            .unwrap_or(false)
    }

    pub fn update_launch_clock_for_state(&self, next_state: FlightState, timestamp_ms: i64) {
        let generation = crate::gse::automatic_generation(self);
        if crate::rrls::is_rrls() {
            return;
        }
        let current = self.launch_clock_snapshot();
        let Some(next) = launch_clock_for_transition(&current, next_state, timestamp_ms) else {
            return;
        };
        if next == current {
            return;
        }
        let Some(claim) = crate::gse::claim_operator_dispatch(self, generation) else {
            return;
        };
        self.set_launch_clock_admitted(next, &claim);
    }

    fn update_launch_clock_for_state_admitted(
        &self,
        next_state: FlightState,
        timestamp_ms: i64,
        claim: &crate::gse::OperatorDispatchClaim,
    ) {
        let current = self.launch_clock_snapshot();
        let Some(next) = launch_clock_for_transition(&current, next_state, timestamp_ms) else {
            return;
        };
        self.set_launch_clock_admitted(next, claim);
    }

    pub(crate) fn layout_expected_boards(&self) -> std::collections::HashSet<Board> {
        let configured = crate::layout::load_layout()
            .ok()
            .map(|layout| {
                layout
                    .network_tab
                    .expected_boards
                    .into_iter()
                    .filter_map(|sender_id| Board::from_sender_id(sender_id.trim()))
                    .collect::<std::collections::HashSet<_>>()
            })
            .unwrap_or_default();
        if configured.is_empty() {
            Board::ALL
                .iter()
                .copied()
                .filter(|board| *board != Board::GroundStation)
                .collect()
        } else {
            configured
        }
    }

    /// Procedure-only liveness: explicit firmware models use actual virtual
    /// packet receipt. UI board health and ordinary deployments keep wall age.
    pub(crate) fn operational_board_recent(&self, board: Board, maximum_age_ms: u64) -> bool {
        if let Some(now) = crate::simulation_clock_ms() {
            return self
                .board_status
                .lock()
                .unwrap()
                .get(&board)
                .and_then(|status| status.last_seen_model_ms)
                .is_some_and(|seen| now >= seen && now - seen <= maximum_age_ms);
        }
        self.board_status_snapshot(crate::telemetry_task::get_current_timestamp_ms())
            .boards
            .iter()
            .any(|status| {
                status.board == board && status.age_ms.is_some_and(|age| age <= maximum_age_ms)
            })
    }

    /// Updates heartbeat tracking for a board after a packet arrives from that sender.
    pub fn mark_board_seen(&self, sender: &str, timestamp_ms: u64) {
        self.mark_board_seen_at(
            sender,
            timestamp_ms,
            std::time::Instant::now(),
            crate::simulation_clock_ms(),
        );
    }

    /// The network health name of a packet sender: the board's sender id, or
    /// the hostname of a compact `@addr:` sender.
    pub(crate) fn health_sender_id(&self, sender: &str) -> String {
        if let Some(board) = self.board_from_network_sender(sender) {
            return board.sender_id().to_string();
        }
        sender
            .strip_prefix("@addr:")
            .and_then(|address| address.parse::<u32>().ok())
            .and_then(|address| self.topology_router.get()?.resolve_address(address))
            .map_or_else(
                || sender.to_string(),
                |address| address.hostname.to_string(),
            )
    }

    /// Ingress captures retain their arrival clocks across probe/lock delays.
    pub(crate) fn mark_board_seen_at(
        &self,
        sender: &str,
        timestamp_ms: u64,
        received_at: std::time::Instant,
        simulation_ms: Option<u64>,
    ) {
        let board = self.board_from_network_sender(sender);
        let Some(board) = board else {
            self.network_health.lock().unwrap().observe(
                &self.health_sender_id(sender),
                received_at,
                timestamp_ms,
            );
            return;
        };
        let mut map = self.board_status.lock().unwrap();
        let mut force_broadcast = false;
        if let Some(status) = map.get_mut(&board) {
            let advances = status.accepts_packet_at(received_at, simulation_ms);
            if advances || status.packet_count != 0 {
                status.packet_count = status.packet_count.saturating_add(1);
            }
            if !advances {
                // Count an older valid packet without replacing newer contact,
                // EMA or warning evidence. Never freshen it to processing time.
                return;
            }
            status.last_seen_model_ms = simulation_ms;
            if let Some(last_seen) = status.last_seen_ms {
                let observed_ms = timestamp_ms.max(last_seen);
                let gap_ms = observed_ms.saturating_sub(last_seen);
                let ema = status
                    .ema_gap_ms
                    .map(|prev| ((prev * 7) + gap_ms) / 8)
                    .unwrap_or(gap_ms);
                status.ema_gap_ms = Some(ema.clamp(10, 60_000));
                status.last_seen_ms = Some(observed_ms);
            } else {
                status.last_seen_ms = Some(timestamp_ms);
                force_broadcast = true;
            }
            status.last_seen_instant = Some(received_at);
            status.warned = false;
        }
        drop(map);
        self.network_health
            .lock()
            .unwrap()
            .observe(board.sender_id(), received_at, timestamp_ms);
        self.broadcast_board_status_snapshot(timestamp_ms, force_broadcast);
    }

    /// Discovery proves liveness only for the actual announcer, at its observed
    /// age. Nested topology nodes/connections are cached reachability, not new
    /// traffic from those boards. Never refresh a leaf from its gateway's ping.
    pub fn mark_discovered_relays_seen(&self) {
        if crate::runtime_mode::is_test_fire() {
            return;
        }
        let now_ms = telemetry_task::get_current_timestamp_ms();
        let now = std::time::Instant::now();
        let Some(router) = self.topology_router.get() else {
            return;
        };
        let snapshot = router.export_topology();
        let mut force_broadcast = false;
        let mut map = self.board_status.lock().unwrap();
        for route in &snapshot.routes {
            for announcer in &route.announcers {
                let Some(board) = Board::from_sender_id(canonical_sender_id(&announcer.sender_id))
                else {
                    continue;
                };
                if board == Board::GroundStation {
                    continue;
                }
                let Some(status) = map.get_mut(&board) else {
                    continue;
                };
                force_broadcast |= status.last_seen_ms.is_none();
                let observed_ms = now_ms.saturating_sub(announcer.age_ms);
                status.last_seen_ms = Some(
                    status
                        .last_seen_ms
                        .filter(|existing| *existing <= now_ms)
                        .map_or(observed_ms, |existing| existing.max(observed_ms)),
                );
                status.observe_route_age(now, announcer.age_ms);
                if announcer.age_ms <= BOARD_SEEN_TIMEOUT_MS {
                    status.warned = false;
                }
            }
        }
        drop(map);
        // Exporting cached topology is not a packet reception.
        self.broadcast_board_status_snapshot(now_ms, force_broadcast);
    }

    fn broadcast_board_status_snapshot(&self, now_ms: u64, force: bool) {
        let last_sent_ms = self.last_board_status_broadcast_ms.load(Ordering::Relaxed);
        if !force
            && last_sent_ms != 0
            && now_ms.saturating_sub(last_sent_ms) < BOARD_STATUS_BROADCAST_MIN_INTERVAL_MS
        {
            return;
        }
        self.last_board_status_broadcast_ms
            .store(now_ms, Ordering::Relaxed);
        let _ = self
            .board_status_tx
            .send(self.board_status_snapshot(now_ms));
    }

    /// Returns whether every known board has been observed at least once.
    #[allow(dead_code)]
    pub fn all_boards_seen(&self) -> bool {
        let map = self.board_status.lock().unwrap();
        map.values().all(|status| status.last_seen_ms.is_some())
    }

    /// Returns whether a board should be required for startup/state gating in the current mode.
    /// In HITL only boards present on the network are required.
    pub fn board_required_for_progression(&self, board: Board) -> bool {
        if !crate::runtime_mode::is_hitl_or_test_fire() {
            return self.layout_expected_boards().contains(&board);
        }
        if crate::runtime_mode::is_test_fire() {
            return matches!(
                board,
                Board::ValveBoard | Board::GatewayBoard | Board::ActuatorBoard
            ) || (board == Board::DaqBoard
                && (!crate::runtime_mode::is_hitl() || self.board_state_proof_enforced()));
        }

        if !self.layout_expected_boards().contains(&board) {
            return false;
        }
        let av_link_up = self.av_bay_comms_connected.load(Ordering::Relaxed);
        let fill_link_up = self.fill_comms_connected.load(Ordering::Relaxed);
        if !av_link_up
            && matches!(
                board,
                Board::FlightComputer | Board::RFBoard | Board::PowerBoard | Board::DaqBoard
            )
        {
            return false;
        }
        if !fill_link_up
            && matches!(
                board,
                Board::ValveBoard | Board::ActuatorBoard | Board::GatewayBoard
            )
        {
            return false;
        }
        // HITL runs with whichever boards are on the bench: a board that is
        // not on the network (not heard within the presence window) never
        // holds a step. Only a board that actually reports Abort stops it.
        crate::board_abort::BOARDS
            .iter()
            .position(|b| *b == board)
            .is_some_and(|i| crate::board_abort::present_mask(self) & (1 << i) != 0)
    }

    /// Returns whether every board required for the current operating mode has been observed.
    pub fn all_required_boards_seen(&self) -> bool {
        // Decide the required set first: it may read board presence itself.
        let required = Board::ALL
            .iter()
            .copied()
            .filter(|board| self.board_required_for_progression(*board))
            .collect::<Vec<_>>();
        let map = self.board_status.lock().unwrap();
        required.iter().all(|board| {
            map.get(board)
                .and_then(|status| status.last_seen_ms)
                .is_some()
        })
    }

    /// Builds the board-health payload sent to the dashboard.
    pub fn board_status_snapshot(&self, now_ms: u64) -> BoardStatusMsg {
        self.board_status_snapshot_filtered(now_ms, true)
    }

    fn board_status_snapshot_filtered(&self, now_ms: u64, filter_for_mode: bool) -> BoardStatusMsg {
        let map = self.board_status.lock().unwrap();
        let visible_boards: Vec<Board> = if filter_for_mode && crate::runtime_mode::is_test_fire() {
            vec![
                Board::ValveBoard,
                Board::GatewayBoard,
                Board::ActuatorBoard,
                Board::DaqBoard,
            ]
        } else {
            Board::ALL.to_vec()
        };
        let mut boards = Vec::with_capacity(visible_boards.len());

        for board in visible_boards {
            let status = map.get(&board);
            let last_seen_ms = status.and_then(|s| s.last_seen_ms);
            let packet_count = status.map(|s| s.packet_count).unwrap_or(0);
            let age_ms = status
                .and_then(|s| s.last_seen_instant.as_ref())
                .map(|instant| instant.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
                .or_else(|| last_seen_ms.map(|ts| now_ms.saturating_sub(ts)));
            let seen = age_ms.is_some_and(|age| age <= BOARD_SEEN_TIMEOUT_MS);

            boards.push(BoardStatusEntry {
                board,
                board_label: board.as_str().to_string(),
                sender_id: board.sender_id().to_string(),
                seen,
                packet_count,
                last_seen_ms,
                age_ms,
            });
        }

        let mut out = BoardStatusMsg { boards };
        crate::primary_mirror::project_board_status(self, &mut out, now_ms);
        out
    }

    /// Projects the topology and traffic counters reported by SEDSnet into the dashboard graph.
    pub fn network_topology_snapshot(&self, now_ms: u64) -> NetworkTopologyMsg {
        let simulated = crate::flight_sim::sim_mode_enabled();
        let Some(router) = self.topology_router.get() else {
            let mut out = NetworkTopologyMsg {
                station_time: crate::telemetry_task::station_time_status(),
                generated_ms: now_ms,
                simulated,
                nodes: Vec::new(),
                links: Vec::new(),
                traffic: None,
                health: {
                    let mut rows = self.network_health.lock().unwrap().snapshot(
                        std::time::Instant::now(),
                        crate::runtime_mode::is_test_fire(),
                    );
                    crate::host_temperature::append_local(&mut rows, now_ms, simulated);
                    crate::fc_estimator::project_network_health(self, &mut rows);
                    rows
                },
            };
            crate::primary_mirror::project_topology(self, &mut out);
            return out;
        };
        let exported = router.export_topology();
        let health = {
            let mut tracker = self.network_health.lock().unwrap();
            let now = std::time::Instant::now();
            for route in &exported.routes {
                for announcer in &route.announcers {
                    tracker.announcement(
                        &announcer.sender_id,
                        &route.side_name,
                        announcer.last_seen_ms,
                        announcer.age_ms,
                        now,
                        now_ms,
                    );
                    for node in &announcer.routers {
                        tracker.membership(&node.sender_id, &route.side_name);
                    }
                }
            }
            let mut rows = tracker.snapshot(now, crate::runtime_mode::is_test_fire());
            drop(tracker);
            crate::host_temperature::append_local(&mut rows, now_ms, simulated);
            crate::fc_estimator::project_network_health(self, &mut rows);
            rows
        };
        let mut traffic_sampler = self.network_traffic.lock().unwrap();
        let runtime = router.export_runtime_stats();
        let traffic = traffic_sampler.sample(std::time::Instant::now(), &runtime.sides);
        drop(traffic_sampler);
        let local_sender = router.sender().to_string();
        // Hiding av-bay cards in Test Fire must not hide their live ages from
        // topology, or cached discovery can incorrectly keep them online.
        let board_status = self.board_status_snapshot_filtered(now_ms, false);
        let node_timing = |sender_id: &str| {
            if sender_id == local_sender {
                return (Some(now_ms), Some(0));
            }
            Board::from_sender_id(canonical_sender_id(sender_id))
                .and_then(|board| {
                    board_status
                        .boards
                        .iter()
                        .find(|entry| entry.board == board)
                })
                .map(|entry| (entry.last_seen_ms, entry.age_ms))
                .unwrap_or((None, None))
        };
        let node_status = |sender_id: &str| {
            if sender_id == local_sender {
                return if simulated {
                    NetworkTopologyStatus::Simulated
                } else {
                    NetworkTopologyStatus::Online
                };
            }
            match Board::from_sender_id(canonical_sender_id(sender_id)).and_then(|board| {
                board_status
                    .boards
                    .iter()
                    .find(|entry| entry.board == board)
            }) {
                Some(entry) if !entry.seen => NetworkTopologyStatus::Offline,
                _ if simulated => NetworkTopologyStatus::Simulated,
                _ => NetworkTopologyStatus::Online,
            }
        };
        let local_stats = NetworkTopologyStats {
            packets_sent: runtime.sides.iter().map(|side| side.tx_packets).sum(),
            packets_received: runtime.sides.iter().map(|side| side.rx_packets).sum(),
            bytes_sent: runtime.sides.iter().map(|side| side.tx_bytes).sum(),
            bytes_received: runtime.sides.iter().map(|side| side.rx_bytes).sum(),
        };
        let node_id = |sender_id: &str| {
            format!(
                "board_{}",
                sender_id
                    .chars()
                    .map(|ch| if ch.is_ascii_alphanumeric() {
                        ch.to_ascii_lowercase()
                    } else {
                        '_'
                    })
                    .collect::<String>()
            )
        };
        let mut nodes = exported
            .routers
            .iter()
            .map(|board| {
                let is_local = board.sender_id == local_sender;
                let stats = if is_local {
                    Some(local_stats)
                } else {
                    /* A nested board does not own the GroundStation-facing
                     * relay side, so SEDSNet side counters would attribute the
                     * gateway/RF aggregate to every board on that side. Report
                     * the canonical per-board observations instead. */
                    board_status
                        .boards
                        .iter()
                        .find(|entry| entry.sender_id == board.sender_id)
                        .map(|entry| NetworkTopologyStats {
                            packets_sent: 0,
                            packets_received: entry.packet_count,
                            bytes_sent: 0,
                            bytes_received: 0,
                        })
                };
                let label = Board::from_sender_id(&board.sender_id)
                    .map(|known| known.as_str().to_string())
                    .unwrap_or_else(|| board.sender_id.clone());
                let mut endpoints = board
                    .reachable_endpoints
                    .iter()
                    .map(|endpoint| endpoint.as_str().to_string())
                    .collect::<Vec<_>>();
                endpoints.sort();
                endpoints.dedup();
                NetworkTopologyNode {
                    id: node_id(&board.sender_id),
                    label: if is_local && board.sender_id == "RRLS" {
                        "RRLS".to_string()
                    } else if is_local {
                        "Ground Station Router".to_string()
                    } else {
                        label
                    },
                    kind: if is_local {
                        NetworkTopologyNodeKind::Router
                    } else {
                        NetworkTopologyNodeKind::Board
                    },
                    status: node_status(&board.sender_id),
                    group: if is_local { "local" } else { "board" }.to_string(),
                    sender_id: Some(board.sender_id.clone()),
                    last_seen_ms: node_timing(&board.sender_id).0,
                    age_ms: node_timing(&board.sender_id).1,
                    endpoints,
                    show_in_details: true,
                    detail: stats.map(|stats| {
                        format!(
                            "Network traffic: {} tx / {} rx packets | {} tx / {} rx bytes",
                            stats.packets_sent,
                            stats.packets_received,
                            stats.bytes_sent,
                            stats.bytes_received,
                        )
                    }),
                    stats,
                }
            })
            .collect::<Vec<_>>();
        nodes.sort_by(|a, b| a.id.cmp(&b.id));

        let mut links = exported
            .links
            .iter()
            .map(|link| {
                let source_status = node_status(&link.source);
                let target_status = node_status(&link.target);
                NetworkTopologyLink {
                    source: node_id(&link.source),
                    target: node_id(&link.target),
                    label: Some("network".to_string()),
                    status: if source_status == NetworkTopologyStatus::Offline
                        || target_status == NetworkTopologyStatus::Offline
                    {
                        NetworkTopologyStatus::Offline
                    } else if simulated {
                        NetworkTopologyStatus::Simulated
                    } else {
                        NetworkTopologyStatus::Online
                    },
                }
            })
            .collect::<Vec<_>>();
        links.sort_by(|a, b| (&a.source, &a.target).cmp(&(&b.source, &b.target)));
        links.dedup_by(|a, b| a.source == b.source && a.target == b.target);

        // Keep the graph structurally complete when a memory-constrained
        // bridge exports only a connection name for a downstream router.
        // SEDSNet uses that stable name to resolve compact application/ACK
        // senders, and the UI should represent the same discovered node.
        let referenced_sender_ids = exported
            .links
            .iter()
            .flat_map(|link| [&link.source, &link.target])
            .cloned()
            .collect::<Vec<_>>();
        for sender_id in referenced_sender_ids {
            let id = node_id(&sender_id);
            if nodes.iter().any(|node| node.id == id) {
                continue;
            }
            let label = Board::from_sender_id(canonical_sender_id(&sender_id))
                .map(|known| known.as_str().to_string())
                .unwrap_or_else(|| sender_id.clone());
            nodes.push(NetworkTopologyNode {
                id,
                label,
                kind: NetworkTopologyNodeKind::Board,
                status: node_status(&sender_id),
                group: "board".to_string(),
                last_seen_ms: node_timing(&sender_id).0,
                age_ms: node_timing(&sender_id).1,
                sender_id: Some(sender_id),
                endpoints: Vec::new(),
                show_in_details: true,
                detail: None,
                stats: None,
            });
        }
        if let Some(observation) = crate::rrls::topology_observation() {
            crate::rrls_topology::project(&mut nodes, &mut links, now_ms, observation);
        }
        nodes.sort_by(|a, b| a.id.cmp(&b.id));

        let mut out = NetworkTopologyMsg {
            station_time: crate::telemetry_task::station_time_status(),
            generated_ms: now_ms,
            simulated,
            nodes,
            links,
            traffic: Some(traffic),
            health,
        };
        crate::primary_mirror::project_topology(self, &mut out);
        out
    }

    /// Stores a board-confirmed umbilical valve state, never a requested target.
    #[cfg(test)]
    pub fn set_umbilical_valve_state(&self, cmd_id: u8, on: bool) {
        self.gse.lock().unwrap().observe_valve(cmd_id, on);
        let mut map = self.umbilical_valve_states.lock().unwrap();
        map.insert(
            cmd_id,
            ConfirmedUmbilicalValveState {
                on,
                received_at: std::time::Instant::now(),
                simulation_ms: crate::simulation_clock_ms(),
            },
        );
    }

    /// Physical source freshness controls ACK admission; display storage and
    /// requested targets never upgrade an old capture into a new confirmation.
    #[cfg(test)]
    pub(crate) fn set_umbilical_valve_state_source(
        &self,
        cmd_id: u8,
        on: bool,
        source_ms: i64,
        receipt_ms: i64,
        packet_id: u64,
    ) -> bool {
        self.set_umbilical_valve_state_captured(
            cmd_id,
            on,
            source_ms,
            packet_id,
            crate::gse::ValveReceipt {
                source_epoch: 0,
                network_ms: receipt_ms,
                monotonic_at: std::time::Instant::now(),
                simulation_ms: crate::simulation_clock_ms(),
            },
        )
    }

    /// Apply one source capture using its original ingress clocks, not the time
    /// spent waiting for probes, discovery or a contended state lock.
    pub(crate) fn set_umbilical_valve_state_captured(
        &self,
        cmd_id: u8,
        on: bool,
        source_ms: i64,
        packet_id: u64,
        receipt: crate::gse::ValveReceipt,
    ) -> bool {
        let receipt_at = receipt.monotonic_at;
        let receipt_simulation_ms = receipt.simulation_ms;
        // GSE → pending → confirmed matches controller command insertion.
        // Keep preparation and commit under this short ordered scope.
        let mut runtime = self.gse.lock().unwrap();
        let Some(prepared) =
            runtime.prepare_valve_source(cmd_id, on, source_ms, packet_id, receipt)
        else {
            return false;
        };
        let Some(capture) = ConfirmedUmbilicalValveState::source_capture(
            on,
            receipt_at,
            receipt_simulation_ms,
            prepared.age_ms,
        ) else {
            return false;
        };
        // Serialize target insertion with source confirmation using the same
        // short pending→confirmed order as timeout/reconciliation paths.
        let pending = self.pending_umbilical_valve_states.lock().unwrap();
        let now = std::time::Instant::now();
        let simulation_ms = crate::simulation_clock_ms();
        if !capture.fresh_at(now, simulation_ms) {
            return false;
        }
        if pending
            .get(&cmd_id)
            .is_some_and(|target| !capture.after_pending(target, now, simulation_ms))
        {
            runtime.commit_valve_source(prepared, false);
            return false;
        }
        runtime.commit_valve_source(prepared, true);
        self.umbilical_valve_states
            .lock()
            .unwrap()
            .insert(cmd_id, capture);
        true
    }
    /// Records when any telemetry packet last reached the backend router.
    pub fn mark_packet_received(&self, timestamp_ms: u64) {
        self.last_packet_rx_ms
            .fetch_max(timestamp_ms, Ordering::Relaxed);
    }

    /// Returns the timestamp of the most recent telemetry packet seen by the backend.
    #[allow(dead_code)]
    pub fn last_packet_received_ms(&self) -> u64 {
        self.last_packet_rx_ms.load(Ordering::Relaxed)
    }

    /// Conservative capture-time estimate for remote presentation barriers.
    /// A report received after a barrier may still represent an older capture;
    /// this comparison never establishes causal command execution.
    pub(crate) fn umbilical_report_after(&self, cmd_id: u8, barrier: std::time::Instant) -> bool {
        self.umbilical_valve_states
            .lock()
            .unwrap()
            .get(&cmd_id)
            .is_some_and(|sample| sample.received_at > barrier)
    }

    /// One bounded same-frame copy of fresh board output evidence. Never a
    /// requested target, SDK ACK, valve-position or fluid-flow measurement.
    pub(crate) fn umbilical_stream_outputs(
        &self,
    ) -> [Option<crate::sequence_stream::CapturedOutput>; 6] {
        let now = std::time::Instant::now();
        let simulation = crate::simulation_clock_ms();
        let map = self.umbilical_valve_states.lock().unwrap();
        [
            0,
            1,
            2,
            9,
            10,
            crate::rocket_commands::ActuatorBoardCommands::IgniterOn as u8,
        ]
        .map(|key| {
            let observed = map.get(&key)?;
            if !observed.fresh_at(now, simulation) {
                return None;
            }
            let age = match (observed.simulation_ms, simulation) {
                (Some(at), Some(now)) => now.checked_sub(at)?,
                (None, None) => now
                    .checked_duration_since(observed.received_at)?
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
                _ => return None,
            };
            Some(crate::sequence_stream::CapturedOutput {
                value: observed.on,
                age_ms: age,
            })
        })
    }

    /// Pending targets are inserted only after the existing station/model
    /// queue accepts the command. They are never board ACK or motion evidence.
    pub(crate) fn umbilical_stream_commands(
        &self,
    ) -> [Option<crate::sequence_stream::CapturedOutput>; 6] {
        let now = std::time::Instant::now();
        let simulation = crate::simulation_clock_ms();
        let pending = self.pending_umbilical_valve_states.lock().unwrap();
        [
            0,
            1,
            2,
            9,
            10,
            crate::rocket_commands::ActuatorBoardCommands::IgniterOn as u8,
        ]
        .map(|key| {
            let target = pending.get(&key)?;
            let age = match (target.simulation_ms, simulation) {
                (Some(at), Some(now)) => now.checked_sub(at)?,
                (None, None) => now
                    .checked_duration_since(target.set_at)?
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
                _ => return None,
            };
            if age > 2000 {
                return None;
            }
            Some(crate::sequence_stream::CapturedOutput {
                value: target.target,
                age_ms: age,
            })
        })
    }

    /// Looks up the cached state for a specific umbilical valve command id.
    pub fn get_umbilical_valve_state(&self, cmd_id: u8) -> Option<bool> {
        let map = self.umbilical_valve_states.lock().unwrap();
        let observed = map.get(&cmd_id)?;
        let fresh = match (crate::simulation_clock_ms(), observed.simulation_ms) {
            (Some(now), Some(then)) => now
                .checked_sub(then)
                .is_some_and(|age| age <= UMBILICAL_PENDING_VALVE_TIMEOUT.as_millis() as u64),
            _ => observed.received_at.elapsed() <= UMBILICAL_PENDING_VALVE_TIMEOUT,
        };
        fresh.then_some(observed.on)
    }

    /// Subscribes a task to the app-wide shutdown broadcast channel.
    pub fn shutdown_subscribe(&self) -> broadcast::Receiver<()> {
        // Subscribe before checking the latch so a request racing with worker
        // startup is either received normally or replayed below. Shutdown is
        // idempotent; late workers must not wait forever for another request.
        let receiver = self.shutdown_tx.subscribe();
        if self.shutdown_requested.load(Ordering::SeqCst) {
            let _ = self.shutdown_tx.send(());
        }
        receiver
    }

    /// Broadcasts a shutdown request to all long-running tasks.
    pub fn request_shutdown(&self) -> bool {
        let first = self
            .shutdown_requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if first {
            self.ignition_observer.invalidate();
            self.control_ingress.seal();
            let _ = self.shutdown_tx.send(());
        }
        first
    }

    /// Updates local flight state, notifies subscribers, and persists the transition asynchronously.
    pub fn set_local_flight_state(&self, next_state: FlightState) {
        if next_state == FlightState::Launch {
            self.request_local_launch_state(None);
            return;
        }
        self.set_local_flight_state_inner(next_state, None, true);
    }
    pub(crate) fn request_local_launch_state(&self, launch_revision: Option<u64>) {
        if self.local_flight_state_snapshot() == FlightState::Launch {
            return;
        }
        let result = self
            .topology_router
            .get()
            .ok_or_else(|| "Router unavailable; Launch was not admitted".to_string())
            .and_then(|router| crate::gse::queue_state_launch(self, router, launch_revision));
        if let Err(error) = result {
            crate::web::emit_notification_warning(self, error);
        }
    }

    /// Unit-fixture phase setup, not a production Launch authority shortcut.
    #[cfg(test)]
    pub(crate) fn set_preexisting_flight_state_for_test(&self, next: FlightState) {
        self.set_local_flight_state_inner(next, None, false);
    }

    /// Moves the RAM state only; `observe_local_flight_state_change` is owed
    /// for the returned previous state. None: it was there already.
    pub(crate) fn move_local_flight_state(&self, next_state: FlightState) -> Option<FlightState> {
        let mut slot = self.state.lock().unwrap();
        (*slot != next_state).then(|| std::mem::replace(&mut *slot, next_state))
    }

    fn set_local_flight_state_inner(
        &self,
        next_state: FlightState,
        clock_claim: Option<&crate::gse::OperatorDispatchClaim>,
        publish_managed: bool,
    ) {
        if let Some(previous_state) = self.move_local_flight_state(next_state) {
            self.observe_local_flight_state_change(
                previous_state,
                next_state,
                clock_claim,
                publish_managed,
            );
        }
    }

    /// Everything a local flight-state change publishes after the RAM state
    /// moved: the simulator, the managed FLIGHT_STATE, the dashboard, the
    /// T-clock and the recording. `set_local_flight_state` and Recover station
    /// (which moves the RAM state under its own guards) share it.
    pub(crate) fn observe_local_flight_state_change(
        &self,
        previous_state: FlightState,
        next_state: FlightState,
        clock_claim: Option<&crate::gse::OperatorDispatchClaim>,
        publish_managed: bool,
    ) {
        if next_state == FlightState::Launch
            && matches!(
                previous_state,
                FlightState::Startup
                    | FlightState::Idle
                    | FlightState::PreFill
                    | FlightState::FillTest
                    | FlightState::NitrogenFill
                    | FlightState::NitrousFill
                    | FlightState::Armed
            )
        {
            if let Some(claim) = clock_claim {
                self.confirm_new_launch_cycle_admitted(claim);
            } else {
                self.confirm_new_launch_cycle();
            }
        }
        // Keep the simulator in lock-step with the real backend state machine.
        crate::flight_sim::sync_local_flight_state(next_state);
        if publish_managed {
            self.queue_router_flight_state_update(next_state);
        }

        let _ = self.state_tx.send(FlightStateMsg { state: next_state });
        self.broadcast_fill_targets_snapshot();
        let ts_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
        let clock_timestamp =
            telemetry_task::procedure_clock::for_wall(ts_ms as u64).timestamp_ms();
        if let Some(claim) = clock_claim {
            self.update_launch_clock_for_state_admitted(next_state, clock_timestamp, claim);
        } else {
            self.update_launch_clock_for_state(next_state, clock_timestamp);
        }
        let tx = self.db_queue_tx.clone();
        self.db_write_runtime.spawn(async move {
            let _ = tx
                .send(DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::FlightState {
                        timestamp_ms: ts_ms,
                        state_code: next_state as i64,
                    },
                ))
                .await;
        });
    }

    /// The Aborted FLIGHT_STATE of an admitted LOCAL explicit Stop, handed to
    /// the SDK before anything is saved. None: this station writes none.
    pub(crate) fn publish_local_manual_stop(
        &self,
        router: &Router,
    ) -> anyhow::Result<Option<sedsnet::packet::Packet>> {
        // An RRLS in takeover is the AV bay's station: its own Abort writes the
        // Aborted FLIGHT_STATE like the primary's (only RF and PB's way to take
        // it). Its projections of the primary's state still never publish.
        if crate::rrls::is_rrls() && !crate::rrls::takeover_active() {
            return Ok(None);
        }
        crate::network_variables::publish_aborted(router).map(Some)
    }
    /// Tell the dashboards at once; `record_local_manual_stop` tells them
    /// again once every earlier record is written.
    pub(crate) fn show_local_manual_stop(&self) {
        let _ = self.state_tx.send(FlightStateMsg {
            state: FlightState::Aborted,
        });
    }
    /// Observations of an admitted LOCAL explicit Stop; never a state finalizer.
    /// The live Recording still prevents reset completion during this work.
    pub(crate) fn record_local_manual_stop(
        &self,
        flight_state: anyhow::Result<Option<sedsnet::packet::Packet>>,
    ) {
        let saved = flight_state.and_then(|packet| match (self.topology_router.get(), packet) {
            (Some(router), Some(packet)) => {
                crate::network_variables::record_aborted(router, &packet)
            }
            _ => Ok(()),
        });
        if let Err(err) = saved {
            log::warn!("failed to persist or publish the Aborted flight state: {err}");
        }
        // A Launch the SDK took before the press finishes its own records
        // under the dispatch gate; show the Abort after it, never before.
        crate::gse::with_command_gate(|| {
            let actual = self.local_flight_state_snapshot();
            crate::flight_sim::sync_local_flight_state(actual);
            let _ = self.state_tx.send(FlightStateMsg { state: actual });
        });
        self.broadcast_fill_targets_snapshot();
        let tx = self.db_queue_tx.clone();
        let timestamp_ms = telemetry_task::get_current_timestamp_ms() as i64;
        self.db_write_runtime.spawn(async move {
            let _ = tx
                .send(DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::FlightState {
                        timestamp_ms,
                        state_code: FlightState::Aborted as i64,
                    },
                ))
                .await;
        });
    }

    /// Post-admission observations only. Re-read current phase so a later Stop
    /// or reset is never overwritten by a stale Idle notification. Startup->Idle
    /// does not change any valid Idle/T-/T+ clock (launch_clock_for_transition).
    pub(crate) fn observe_automatic_idle_admission(
        self: &Arc<Self>,
        claim: crate::gse::OperatorDispatchClaim,
    ) {
        let actual = self.local_flight_state_snapshot();
        let _ = self.state_tx.send(FlightStateMsg { state: actual });
        self.broadcast_fill_targets_snapshot();
        crate::sequences::refresh_action_policy_now(self);
        self.broadcast_action_policy_snapshot();
        // Historical admitted event, never a desired-state/control finalizer.
        // Preserve the existing cancellation-independent recording enqueue;
        // the counted owner survives until the DB queue accepts or closes.
        // Actual actor fsync remains the existing recording contract.
        let timestamp_ms = telemetry_task::get_current_timestamp_ms() as i64;
        let tx = self.db_queue_tx.clone();
        self.db_write_runtime.spawn(async move {
            let _claim = claim;
            let _ = tx
                .send(DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::FlightState {
                        timestamp_ms,
                        state_code: FlightState::Idle as i64,
                    },
                ))
                .await;
        });
    }

    /// Historical observation of an ALREADY admitted automatic original. This
    /// cannot run another state producer, change model/clock, or write desired JSON.
    pub(crate) fn observe_automatic_phase_admission(
        self: &Arc<Self>,
        claim: crate::gse::OperatorDispatchClaim,
        admitted: FlightState,
        original_utc: u64,
    ) {
        let actual = self.local_flight_state_snapshot();
        let _ = self.state_tx.send(FlightStateMsg { state: actual });
        self.broadcast_fill_targets_snapshot();
        crate::sequences::refresh_action_policy_projection(self);
        self.broadcast_action_policy_snapshot();
        let tx = self.db_queue_tx.clone();
        let timestamp_ms = original_utc.min(i64::MAX as u64) as i64;
        self.db_write_runtime.spawn(async move {
            let _claim = claim;
            let _ = tx
                .send(DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::FlightState {
                        timestamp_ms,
                        state_code: admitted as i64,
                    },
                ))
                .await;
        });
    }

    /// Pure RAM/broadcast publication under the verified original Stop gate.
    /// The coordinator already persisted/queued the original managed packet;
    /// do not call the generic setter or mutate T0/session here.
    pub(crate) fn publish_verified_startup_under_gate(&self, current: &mut FlightState) {
        *current = FlightState::Startup;
        self.abort_indicator_latched.store(false, Ordering::SeqCst);
        self.launch_indicator_latched.store(false, Ordering::SeqCst);
    }
    pub(crate) fn publish_verified_startup_observation(self: &Arc<Self>) {
        // Notify the actual current state only after final owner/Stop guards.
        let _ = self.state_tx.send(FlightStateMsg {
            state: self.local_flight_state_snapshot(),
        });
        crate::gse::progress::publish_verified_reset_after_guards(self);
        crate::flight_sim::sync_local_flight_state(self.local_flight_state_snapshot());
        self.broadcast_fill_targets_snapshot();
        crate::sequences::refresh_action_policy_projection(self);
        self.broadcast_action_policy_snapshot();
    }
    pub(crate) fn publish_operator_phase_observation(self: &Arc<Self>) {
        let current = self.local_flight_state_snapshot();
        let _ = self.state_tx.send(FlightStateMsg { state: current });
        crate::flight_sim::sync_local_flight_state(current);
        self.broadcast_fill_targets_snapshot();
        crate::sequences::refresh_action_policy_projection(self);
        self.broadcast_action_policy_snapshot();
    }
    /// Returns the current locally tracked flight state.
    pub fn local_flight_state_snapshot(&self) -> FlightState {
        *self.state.lock().unwrap()
    }

    /// Returns the number of async database writes still in progress.
    pub fn pending_db_write_count(&self) -> usize {
        self.pending_db_writes.load(Ordering::SeqCst)
    }

    /// Waits until all tracked async database writes have completed or the timeout expires.
    pub async fn wait_for_db_writes(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.pending_db_write_count() == 0 {
                return true;
            }

            let now = Instant::now();
            if now >= deadline {
                return false;
            }

            let remaining = deadline.saturating_duration_since(now);
            if tokio::time::timeout(remaining, self.db_write_notify.notified())
                .await
                .is_err()
            {
                return self.pending_db_write_count() == 0;
            }
        }
    }

    /// Clones the current notification list for HTTP or WebSocket consumers.
    pub fn notifications_snapshot(&self) -> Vec<PersistentNotification> {
        self.notifications.lock().unwrap().clone()
    }

    /// Clones the current backend message list for HTTP or WebSocket consumers.
    pub fn messages_snapshot(&self) -> Vec<PersistentNotification> {
        self.messages.lock().unwrap().clone()
    }

    /// Replaces the current backend message list and updates the next id source.
    pub fn set_messages_snapshot(&self, snapshot: Vec<PersistentNotification>) {
        let next_id = snapshot.iter().map(|msg| msg.id).max().unwrap_or(0);
        *self.messages.lock().unwrap() = snapshot.clone();
        self.next_message_id.store(next_id, Ordering::Relaxed);
        let _ = self.messages_tx.send(snapshot);
    }

    /// Adds an operator event to notification history and live subscribers.
    pub fn add_notification<S: Into<String>>(&self, message: S) -> u64 {
        self.add_notification_with_persistence(message, false)
    }

    /// Adds a transient operator notification and returns its assigned id.
    pub fn add_temporary_notification<S: Into<String>>(&self, message: S) -> u64 {
        self.add_notification_with_persistence(message, false)
    }

    /// Adds a notification while explicitly controlling whether it persists across reloads.
    pub fn add_notification_with_persistence<S: Into<String>>(
        &self,
        message: S,
        persistent: bool,
    ) -> u64 {
        self.add_notification_action(message, persistent, None, None)
    }

    /// Inserts a notification if an identical message is not already active.
    pub fn add_notification_action<S: Into<String>>(
        &self,
        message: S,
        persistent: bool,
        action_label: Option<String>,
        action_cmd: Option<String>,
    ) -> u64 {
        let message = message.into();
        let mut notifications = self.notifications.lock().unwrap();
        if let Some(existing) = notifications
            .iter()
            .find(|n| persistent && n.message == message)
        {
            return existing.id;
        }
        let id = self.next_notification_id.fetch_add(1, Ordering::Relaxed) + 1;
        let notification = PersistentNotification {
            id,
            timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
            message,
            persistent,
            action_label,
            action_cmd,
        };
        // Keep recent events for Notification Center, including events a client
        // missed while offline. Only the live WS event may create a popup.
        notifications.push(notification);
        if notifications.len() > 200 {
            let excess = notifications.len() - 200;
            notifications.drain(..excess);
        }
        let snapshot = notifications.clone();
        drop(notifications);
        let _ = self.notifications_tx.send(snapshot);
        id
    }

    /// Removes a notification by id and broadcasts the updated list.
    pub fn dismiss_notification(&self, id: u64) -> bool {
        let mut notifications = self.notifications.lock().unwrap();
        let before = notifications.len();
        notifications.retain(|n| n.id != id);
        if notifications.len() == before {
            return false;
        }
        let snapshot = notifications.clone();
        drop(notifications);
        let _ = self.notifications_tx.send(snapshot);
        true
    }

    /// Adds a telemetry/backend message and returns its assigned id.
    pub fn add_backend_message<S: Into<String>>(&self, message: S) -> (u64, bool) {
        let message = message.into();
        let mut messages = self.messages.lock().unwrap();
        if let Some(existing) = messages.iter().find(|n| n.message == message) {
            return (existing.id, false);
        }
        let id = self.next_message_id.fetch_add(1, Ordering::Relaxed) + 1;
        messages.push(PersistentNotification {
            id,
            timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
            message,
            persistent: false,
            action_label: None,
            action_cmd: None,
        });
        messages.sort_by_key(|n| -n.timestamp_ms);
        if messages.len() > 200 {
            messages.truncate(200);
        }
        let snapshot = messages.clone();
        drop(messages);
        let _ = self.messages_tx.send(snapshot);
        (id, true)
    }

    /// Returns the latest action-policy snapshot used by the dashboard and command gate.
    pub fn action_policy_snapshot(&self) -> ActionPolicyMsg {
        let mut local = self.action_policy.lock().unwrap().clone();
        if !crate::rrls::is_rrls() {
            crate::board_abort::block_policy(self, &mut local);
            crate::fc_command_gate::block_policy(self, &mut local);
            crate::fc_kalman::block_policy(self, &mut local);
            crate::ignition_pair::project_fresh_proof(self, &mut local);
            crate::operator_phase::project(self, &mut local);
            crate::operator_phase::project_reset_flight_state(self, &mut local);
            local.launch_zero = crate::auto_zero::before_launch::status(self);
            local.station_recovery =
                crate::board_recovery::coordinator::station_recover::policy_view(self);
            if self.operator_queue.fill_launch_active() {
                for control in &mut local.controls {
                    if crate::sequences::is_fill_system_control(&control.cmd) {
                        control.enabled = false;
                        control.disabled_reason = Some("Fill-system manual control is unavailable while the launch sequence is active.".into());
                        control.blink = crate::sequences::BlinkMode::None;
                    }
                }
            }
            crate::sequence_access::project_policy(self, &mut local);
            crate::sequences::explain_disabled_policy(&mut local);
            // After the reasons above: the lock adds its own (proximity_lock).
            crate::proximity_lock::project_policy(self, &mut local);
            if let Some(control) = local
                .controls
                .iter_mut()
                .find(|c| c.cmd == "RetractPlumbing")
            {
                control.progress = crate::actuator_plumbing::retract_progress(self);
            }
            return local;
        }
        if crate::rrls::takeover_active() {
            return rrls_takeover_policy(local);
        }
        let mut mirrored =
            crate::primary_mirror::action_policy(self).unwrap_or_else(|| ActionPolicyMsg {
                local_phase_controls: false,
                local_phase_controls_reason: None,
                launch_zero: None,
                station_recovery: None,
                key_enabled: false,
                software_buttons_enabled: false,
                controls: Vec::new(),
            });
        if mirrored.local_phase_controls
            || crate::station_mode::snapshot().effective_mode
                == Some(crate::station_mode::Mode::Hitl)
        {
            mirrored.local_phase_controls = false;
            mirrored.local_phase_controls_reason =
                Some("Phase steps require the primary GroundStation connection.".into());
            for control in &mut mirrored.controls {
                if matches!(
                    control.cmd.as_str(),
                    "AdvanceFlightState" | "RewindFlightState"
                ) {
                    control.enabled = false;
                    control.blink = crate::sequences::BlinkMode::None;
                }
            }
        }
        // The durable clock reset retains its separate local path.
        mirrored.controls.extend(
            local
                .controls
                .into_iter()
                .filter(|control| matches!(control.cmd.as_str(), "ResetTClock")),
        );
        crate::board_abort::block_policy(self, &mut mirrored);
        crate::sequences::explain_disabled_policy(&mut mirrored);
        // The primary projects its own devices; this RRLS adds those that
        // report here, and refuses forwarding their blocked commands.
        crate::proximity_lock::project_policy(self, &mut mirrored);
        mirrored
    }

    /// Returns the latest fill-target snapshot used by the dashboard.
    pub fn fill_targets_snapshot(&self) -> FillTargetsConfig {
        let targets = self.fill_targets.lock().unwrap().clone();
        let flight_state = *self.state.lock().unwrap();
        crate::flight_sim::effective_fill_targets(targets, flight_state)
    }

    /// Broadcasts the current fill-target snapshot if runtime-derived values changed.
    pub fn broadcast_fill_targets_snapshot(&self) {
        let _ = self.fill_targets_tx.send(self.fill_targets_snapshot());
    }

    /// Records an operator request to continue the fill sequence.
    pub fn request_fill_sequence_continue(&self) {
        self.fill_sequence_continue_requests
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Consumes any queued fill-sequence continue requests and reports whether one existed.
    pub fn consume_fill_sequence_continue_requests(&self) -> bool {
        let prev = self
            .fill_sequence_continue_requests
            .swap(0, Ordering::Relaxed);
        prev > 0
    }

    /// Replaces the current action policy and broadcasts it if it changed.
    pub fn set_action_policy(&self, policy: ActionPolicyMsg) {
        let mut policy = policy;
        if crate::runtime_mode::is_hitl() {
            let button_interlock_ok = self.hitl_button_interlock_satisfied();
            let launch_interlock_ok = self.hitl_launch_interlock_satisfied();
            policy.key_enabled = true;
            policy.software_buttons_enabled = true;
            for control in &mut policy.controls {
                control.enabled = true;
                control.blink = crate::sequences::BlinkMode::None;
                let cmd = control.cmd.as_str();
                let button_interlock_exempt = matches!(
                    cmd,
                    "Abort"
                        | "Postinit"
                        | "ToggleButtonInterlock"
                        | "ToggleLaunchInterlock"
                        | "TogglePlumbingDelayInterlock"
                        | "ToggleChecklistInterlock"
                        | "ToggleSupplyInterlock"
                        | "ToggleBoardStateProofInterlock"
                        | "TogglePhysicalLaunchMode"
                        | "ResetLaunchLatch"
                );
                if !button_interlock_ok && !button_interlock_exempt {
                    control.enabled = false;
                }
                if !launch_interlock_ok && matches!(cmd, "Launch" | "GroundStationLaunch") {
                    control.enabled = false;
                }
            }
        }
        for control in &mut policy.controls {
            if let Some(view) = crate::sequences::network_output_view(&control.cmd)
                && (!crate::rrls::is_rrls() || crate::rrls::takeover_active())
            {
                control.requested = Some(view.requested);
                control.actuated = view.confirmed;
                control.network_note = crate::sequences::network_output_note(view);
            }
            if control.cmd == "Abort" && self.abort_indicator_latched() {
                control.actuated = Some(true);
            }
            if crate::runtime_mode::is_hitl() {
                match control.cmd.as_str() {
                    "ToggleButtonInterlock" => {
                        control.actuated = Some(self.hitl_button_interlock_enabled())
                    }
                    "ToggleLaunchInterlock" => {
                        control.actuated = Some(self.hitl_launch_interlock_enabled())
                    }
                    "TogglePlumbingDelayInterlock" => {
                        control.actuated = Some(self.hitl_safety_interlock_enabled(0));
                    }
                    "ToggleChecklistInterlock" => {
                        control.actuated = Some(self.hitl_safety_interlock_enabled(1));
                    }
                    "ToggleBoardStateProofInterlock" => {
                        control.actuated = Some(self.hitl_safety_interlock_enabled(3));
                    }
                    "ToggleSupplyInterlock" => {
                        control.actuated = Some(self.hitl_safety_interlock_enabled(2));
                    }
                    "TogglePhysicalLaunchMode" => {
                        control.actuated = Some(self.hitl_physical_launch_uses_ground_station())
                    }
                    "ResetLaunchLatch" => control.actuated = Some(self.launch_indicator_latched()),
                    "Launch" | "GroundStationLaunch" if self.launch_indicator_latched() => {
                        control.actuated = Some(true);
                    }
                    _ => {}
                }
            }
        }
        crate::gse::decorate_policy(self, &mut policy);
        crate::igt::decorate_policy(self, &mut policy);
        // Expose idempotent supply closes using their backend command gate
        // before unknown feedback disables ambiguous toggles.
        for (toggle, close) in [("Nitrogen", "NitrogenClose"), ("Nitrous", "NitrousClose")] {
            if !policy.controls.iter().any(|control| control.cmd == close)
                && let Some(mut control) = policy
                    .controls
                    .iter()
                    .find(|control| control.cmd == toggle)
                    .cloned()
            {
                control.cmd = close.into();
                control.enabled = self.is_command_allowed(match close {
                    "NitrogenClose" => &TelemetryCommand::NitrogenClose,
                    _ => &TelemetryCommand::NitrousClose,
                });
                control.actuated = None;
                policy.controls.push(control);
            }
        }
        for control in &mut policy.controls {
            let close_key = match control.cmd.as_str() {
                "NitrogenClose" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8)
                }
                "NitrousClose" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::NitrousOpen as u8)
                }
                _ => None,
            };
            if let Some(key) = close_key {
                // Explicit closes describe the independently observed CLOSED position.
                // Pending intent and absent/expired feedback never confirm that position.
                control.actuated = if self.get_pending_umbilical_valve_state(key).is_none() {
                    self.get_umbilical_valve_state(key).map(|open| !open)
                } else {
                    None
                };
            }
        }
        for control in &mut policy.controls {
            let key = match control.cmd.as_str() {
                "Pilot" => Some(crate::rocket_commands::ValveBoardCommands::PilotOpen as u8),
                "NormallyOpen" => {
                    Some(crate::rocket_commands::ValveBoardCommands::NormallyOpenOpen as u8)
                }
                "Igniter" => Some(crate::rocket_commands::ActuatorBoardCommands::IgniterOn as u8),
                "RetractPlumbing" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8)
                }
                "Nitrogen" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8)
                }
                "Nitrous" => Some(crate::rocket_commands::ActuatorBoardCommands::NitrousOpen as u8),
                _ => None,
            };
            if let Some(key) = key
                && self.get_pending_umbilical_valve_state(key).is_none()
                && self.get_umbilical_valve_state(key).is_none()
            {
                control.enabled = false;
                control.actuated = None;
                control.blink = crate::sequences::BlinkMode::None;
            }
        }
        // Commanded vs confirmed: while a valve command awaits its owner
        // board's report, `requested` carries the commanded position (open =
        // true); `actuated` stays the last confirmed one. No pending command
        // leaves `requested` as it was (None for valves).
        for control in &mut policy.controls {
            let key = match control.cmd.as_str() {
                "Pilot" => Some(crate::rocket_commands::ValveBoardCommands::PilotOpen as u8),
                "NormallyOpen" => {
                    Some(crate::rocket_commands::ValveBoardCommands::NormallyOpenOpen as u8)
                }
                "Dump" => Some(crate::rocket_commands::ValveBoardCommands::DumpOpen as u8),
                "Igniter" => Some(crate::rocket_commands::ActuatorBoardCommands::IgniterOn as u8),
                "RetractPlumbing" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8)
                }
                "Nitrogen" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8)
                }
                "Nitrous" => Some(crate::rocket_commands::ActuatorBoardCommands::NitrousOpen as u8),
                _ => None,
            };
            if let Some(pending) = key.and_then(|key| self.get_pending_umbilical_valve_state(key)) {
                control.requested = Some(pending);
            }
        }
        for control in &mut policy.controls {
            if crate::sequences::is_station_utility_command(&control.cmd) {
                control.enabled = true;
                control.blink = crate::sequences::BlinkMode::None;
            }
        }
        if let Some(reason) =
            crate::checklists::launch_block().filter(|_| self.checklist_enforcement_enabled())
        {
            for control in &mut policy.controls {
                if matches!(control.cmd.as_str(), "Launch" | "GroundStationLaunch") {
                    control.enabled = false;
                    control.disabled_reason = Some(reason.clone());
                    control.blink = crate::sequences::BlinkMode::None;
                }
            }
        }
        crate::ignition_pair::project_policy(self, &mut policy);
        let mut slot = self.action_policy.lock().unwrap();
        if *slot == policy {
            return;
        }
        *slot = policy.clone();
        drop(slot);
        // RRLS-local sequence policy is not the paired primary's policy. Keep
        // WebSocket and HTTP presentation on the same authoritative projection.
        let published = self.action_policy_snapshot();
        let _ = self.action_policy_tx.send(published);
    }

    /// Rebroadcasts the current action-policy snapshot without requiring a state change.
    pub fn broadcast_action_policy_snapshot(&self) {
        let _ = self.action_policy_tx.send(self.action_policy_snapshot());
    }

    #[cfg(test)] // Test publication helper; production saves use the atomic API transaction.
    pub fn set_fill_targets(&self, targets: FillTargetsConfig) {
        let mut slot = self.fill_targets.lock().unwrap();
        if *slot == targets {
            return;
        }
        let source_changed = slot.fill_source != targets.fill_source;
        *slot = targets;
        drop(slot);
        if source_changed {
            *self.latest_fill_mass_kg.lock().unwrap() = None;
            self.gse.lock().unwrap().observe_mass(None);
        }
        self.broadcast_fill_targets_snapshot();
    }

    /// Applies the current software-action policy to decide whether a command can run.
    pub fn is_command_allowed(&self, cmd: &TelemetryCommand) -> bool {
        if crate::sequence_access::refusal(self, cmd).is_some() {
            return false;
        }
        // Kalman stop/reset after a station Launch, Kalman start outside HITL.
        if crate::fc_kalman::refusal(self, cmd).is_some() {
            return false;
        }
        // Ground test controls (integrated ground test, or HITL with the
        // replay) and FcSdRetry: own gates.
        if let Some(gate) = crate::igt::command_gate(self, cmd) {
            return gate.is_ok();
        }
        // The ground-test image Launch latch, the IGT Launch gate, and the HITL
        // replay's GroundStationLaunch and phase-step refusals.
        if crate::igt::launch_command_refusal(self, cmd).is_some() {
            return false;
        }
        if matches!(
            cmd,
            TelemetryCommand::AdvanceFlightState
                | TelemetryCommand::RewindFlightState
                | TelemetryCommand::OperatorPhase { .. }
        ) && crate::igt::phase_step_refusal(self).is_some()
        {
            return false;
        }
        if self.operator_queue.fill_launch_active()
            && crate::sequences::is_fill_system_control(command_name(cmd))
        {
            return false;
        }
        if let TelemetryCommand::OperatorPhase { intent } = cmd {
            if !intent.validate(self) {
                return false;
            }
            if intent.local() {
                return crate::operator_phase::local_allowed(self)
                    && crate::operator_phase::button_allowed(self)
                    && crate::operator_phase::controls_allowed(self);
            }
        }

        if let Some(enabled) = crate::operator_phase::enabled_for_name(self, command_name(cmd)) {
            return enabled;
        }
        let cmd = match cmd {
            TelemetryCommand::FillWithRecording { .. } => &TelemetryCommand::StartFill,
            other => other,
        };
        if !crate::rrls::is_rrls()
            && crate::ignition_pair::command_requires_pair(cmd)
            && crate::ignition_pair::command_readiness(self, cmd).is_err()
        {
            return false;
        }
        if crate::board_abort::launch_command(command_name(cmd))
            && (self.board_abort.launch_abort_mask(self) != 0
                || !crate::actuator_plumbing::retraction_gate(self).allowed)
        {
            return false;
        }
        if crate::rrls::is_rrls() {
            if crate::rrls::takeover_active()
                && crate::command_proxy::takeover_operation(command_name(cmd))
            {
                return true;
            }
            return matches!(cmd, TelemetryCommand::ResetTClock);
        }
        if crate::sequences::is_station_utility_command(command_name(cmd)) {
            // These utilities have no flight-state or physical-interlock
            // restriction; retain the explicit software-control disable.
            return self.action_policy.lock().unwrap().software_buttons_enabled;
        }
        if let Some(allowed) = crate::gse::command_allowed(self, cmd) {
            return allowed;
        }
        if crate::runtime_mode::is_hitl() {
            let exempt = matches!(
                cmd,
                TelemetryCommand::Abort
                    | TelemetryCommand::Postinit
                    | TelemetryCommand::ToggleButtonInterlock
                    | TelemetryCommand::ToggleGroundStationControl
                    | TelemetryCommand::ToggleLaunchInterlock
                    | TelemetryCommand::TogglePlumbingDelayInterlock
                    | TelemetryCommand::ToggleChecklistInterlock
                    | TelemetryCommand::ToggleSupplyInterlock
                    | TelemetryCommand::ToggleBoardStateProofInterlock
                    | TelemetryCommand::TogglePhysicalLaunchMode
                    | TelemetryCommand::ToggleAvBayUnderglow
                    | TelemetryCommand::ToggleFlightBuzzer
                    | TelemetryCommand::ResetLaunchLatch
            );
            if !exempt && !self.hitl_button_interlock_satisfied() {
                return false;
            }
            if matches!(
                cmd,
                TelemetryCommand::Launch | TelemetryCommand::GroundStationLaunch
            ) && !self.hitl_launch_interlock_satisfied()
            {
                return false;
            }
            true
        } else {
            if crate::flight_sim::sim_mode_enabled() {
                return true;
            }
            if matches!(
                cmd,
                TelemetryCommand::Abort
                    | TelemetryCommand::Postinit
                    | TelemetryCommand::NitrogenClose
                    | TelemetryCommand::NitrousClose
                    | TelemetryCommand::ContinueFillSequence
            ) {
                return true;
            }
            let name = command_name(cmd);
            let policy = self.action_policy.lock().unwrap();
            if !policy.software_buttons_enabled {
                return false;
            }
            policy
                .controls
                .iter()
                .find(|c| c.cmd == name)
                .map(|c| c.enabled)
                .unwrap_or(false)
        }
    }

    /// Records when a command was last accepted by the backend.
    pub fn record_command_accepted(&self, cmd: &TelemetryCommand, ts_ms: u64) {
        let mut map = self.last_command_ms.lock().unwrap();
        map.insert(command_name(cmd).to_string(), ts_ms);
    }

    /// Read-only duplicate classification: cannot refresh the dedup clock or
    /// invalidate an already admitted operator request.
    pub(crate) fn software_command_is_duplicate(
        &self,
        cmd: &TelemetryCommand,
        ts_ms: u64,
        window_ms: u64,
    ) -> bool {
        !matches!(cmd, TelemetryCommand::Abort)
            && self
                .last_command_ms
                .lock()
                .unwrap()
                .get(&command_dedup_key(cmd))
                .is_some_and(|last| ts_ms.saturating_sub(*last) < window_ms)
    }

    /// Records a software command only if it is not an immediate duplicate.
    pub fn record_software_command_if_fresh(
        &self,
        cmd: &TelemetryCommand,
        ts_ms: u64,
        duplicate_window_ms: u64,
    ) -> bool {
        if matches!(cmd, TelemetryCommand::Abort) {
            return true;
        }
        let mut map = self.last_command_ms.lock().unwrap();
        let key = command_dedup_key(cmd);
        if map
            .get(&key)
            .is_some_and(|last_ms| ts_ms.saturating_sub(*last_ms) < duplicate_window_ms)
        {
            return false;
        }
        map.insert(key, ts_ms);
        true
    }

    pub fn set_pending_umbilical_valve_state(&self, cmd_id: u8, value: bool) {
        // An old report cannot become confirmation again when a command times
        // out. Preserve the requested target separately for operator reversal.
        let mut pending = self.pending_umbilical_valve_states.lock().unwrap();
        self.umbilical_valve_states.lock().unwrap().remove(&cmd_id);
        pending.insert(
            cmd_id,
            PendingUmbilicalValveState {
                target: value,
                set_at: std::time::Instant::now(),
                simulation_ms: crate::simulation_clock_ms(),
            },
        );
    }

    pub fn get_pending_umbilical_valve_state(&self, cmd_id: u8) -> Option<bool> {
        self.pending_umbilical_valve_states
            .lock()
            .unwrap()
            .get(&cmd_id)
            .map(|pending| pending.target)
    }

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

    pub fn reconcile_pending_umbilical_valve_state(
        &self,
        cmd_id: u8,
        actual: bool,
        mismatch_timeout: std::time::Duration,
    ) -> bool {
        let retract_running =
            cmd_id == RETRACT_PLUMBING_KEY && crate::actuator_plumbing::retract_motion_active(self);
        let mut pending = self.pending_umbilical_valve_states.lock().unwrap();
        let Some(entry) = pending.get(&cmd_id).copied() else {
            return false;
        };
        let mut confirmed = self.umbilical_valve_states.lock().unwrap();
        let now = std::time::Instant::now();
        let simulation_ms = crate::simulation_clock_ms();
        let post_target = confirmed.get(&cmd_id).is_some_and(|capture| {
            capture.on == actual && capture.after_pending(&entry, now, simulation_ms)
        });
        if entry.target == actual && post_target {
            pending.remove(&cmd_id);
            return true;
        }
        if entry.expired(mismatch_timeout) && !(retract_running && entry.target) {
            pending.remove(&cmd_id);
            confirmed.remove(&cmd_id);
            return true;
        }
        false
    }

    /// Appends a telemetry row to the in-memory reseed cache and prunes old entries.
    pub fn cache_recent_telemetry(&self, row: TelemetryRow) {
        // Live GPS is observed at packet decoding with its source timestamp.
        // Receipt-only cache/history rows cannot establish a receiver lock.
        if row.data_type != "GPS_DATA" {
            crate::antenna::observe(&row);
        }
        crate::flight_maxima::observe_row(self, &row);
        crate::los_predict::observe_row(&row);
        const CACHE_WINDOW_MS: i64 = 20 * 60 * 1000;
        const CACHE_MAX_ROWS: usize = 250_000;

        // The cache is a bridge for startup/reconnect reseeds, not a second source of truth.
        let mut q = self.recent_telemetry_cache.lock().unwrap();
        q.push_back(row);

        let newest_ts = q.back().map(|r| r.timestamp_ms).unwrap_or(0);
        let cutoff = newest_ts.saturating_sub(CACHE_WINDOW_MS);
        while let Some(front) = q.front() {
            if front.timestamp_ms < cutoff {
                q.pop_front();
            } else {
                break;
            }
        }

        while q.len() > CACHE_MAX_ROWS {
            q.pop_front();
        }
    }

    /// Returns a point-in-time clone of the recent telemetry cache.
    pub fn recent_telemetry_snapshot(&self) -> Vec<TelemetryRow> {
        self.recent_telemetry_cache
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect()
    }

    /// Appends an alert to the in-memory reseed cache and prunes old entries.
    pub fn cache_recent_alert(&self, alert: AlertDto) {
        const CACHE_WINDOW_MS: i64 = 20 * 60 * 1000;
        const CACHE_MAX_ROWS: usize = 4_096;

        let mut q = self.recent_alerts_cache.lock().unwrap();
        q.push_back(alert);

        let newest_ts = q.back().map(|r| r.timestamp_ms).unwrap_or(0);
        let cutoff = newest_ts.saturating_sub(CACHE_WINDOW_MS);
        while let Some(front) = q.front() {
            if front.timestamp_ms < cutoff {
                q.pop_front();
            } else {
                break;
            }
        }

        while q.len() > CACHE_MAX_ROWS {
            q.pop_front();
        }
    }

    /// Returns a point-in-time clone of the recent alert cache.
    pub fn recent_alerts_snapshot(&self) -> Vec<AlertDto> {
        self.recent_alerts_cache
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear_runtime_data_for_sim_reset(&self) {
        self.igniter_sense
            .lock()
            .unwrap()
            .reset_reception(std::time::Instant::now());
        self.network_health.lock().unwrap().clear();
        self.ring_buffer.lock().unwrap().clear();
        self.recent_telemetry_cache.lock().unwrap().clear();
        self.recent_alerts_cache.lock().unwrap().clear();
        self.latest_gps_fix_by_sender.lock().unwrap().clear();
        self.latest_gps_satellites_by_sender.lock().unwrap().clear();
        self.umbilical_valve_states.lock().unwrap().clear();
        for status in self.board_status.lock().unwrap().values_mut() {
            status.last_seen_ms = None;
            status.last_seen_instant = None;
            status.ema_gap_ms = None;
            status.warned = false;
        }
        *self.latest_ox_tank_pressure.lock().unwrap() = None;
        crate::gse::progress::replace_runtime_for_sim_reset(self);
        *self.latest_fill_mass_kg.lock().unwrap() = None;
        self.last_command_ms.lock().unwrap().clear();
        self.fill_sequence_continue_requests
            .store(0, Ordering::Relaxed);
    }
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
pub(crate) mod tests {
    /// A freshly started RRLS hears compact senders before any address
    /// advertisement: they still name their boards (bench 2026-11-11: the RRLS
    /// showed the GS and RF as @addr:3561204631 / @addr:3997908571).
    #[tokio::test]
    async fn an_unresolved_compact_sender_names_its_board() {
        let state = test_app_state().await;
        assert_eq!(
            state.board_from_network_sender("@addr:3561204631"),
            Some(Board::GroundStation)
        );
        assert_eq!(
            state.board_from_network_sender("@addr:3997908571"),
            Some(Board::RFBoard)
        );
        assert_eq!(state.board_from_network_sender("@addr:1"), None);
        for board in Board::ALL {
            let alias = format!(
                "@addr:{}",
                sedsnet::packet::sender_address_u32(board.sender_id())
            );
            assert_eq!(
                state.board_from_network_sender(&alias),
                Some(*board),
                "{board:?}"
            );
        }
    }
    #[tokio::test]
    async fn rrls_received_states_retain_authoritative_clock_without_daq_origination() {
        const CHILD: &str = "GS_RRLS_CLOCK_OBSERVER_TEST_CHILD";
        const NAME: &str =
            "state::tests::rrls_received_states_retain_authoritative_clock_without_daq_origination";
        if std::env::var_os(CHILD).is_none() {
            let root = std::env::temp_dir().join(format!(
                "rrls-clock-observer-{}-{}",
                std::process::id(),
                rand::random::<u128>()
            ));
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_RRLS_ROLE", "rrls")
                .env("GS_SIM_MODE", "0")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env("GS_NETWORK_VARIABLE_CACHE", root.join("variables.json"))
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(root);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            println!("{}", String::from_utf8_lossy(&output.stdout));
            return;
        }
        assert!(crate::rrls::is_rrls());
        let mut state = test_app_state().await;
        let (db_tx, mut db_rx) = mpsc::channel(4);
        Arc::get_mut(&mut state).unwrap().db_queue_tx = db_tx;
        let mut ui = state.state_tx.subscribe();
        let mut clocks = state.launch_clock_tx.subscribe();
        let history_path =
            std::path::PathBuf::from(std::env::var_os("GS_NETWORK_VARIABLE_CACHE").unwrap())
                .with_file_name("clock.json");
        Arc::get_mut(&mut state).unwrap().launch_history = Arc::new(Mutex::new(
            crate::launch_history::Store::open(history_path, true, None, 10000, 0).unwrap(),
        ));
        let mut primary = crate::launch_history::Store::ephemeral();
        let retained = primary
            .update_primary(
                LaunchClockMsg {
                    kind: LaunchClockKind::TPlus,
                    anchor_timestamp_ms: Some(9000),
                    duration_ms: None,
                },
                10000,
                0,
            )
            .unwrap();
        state.apply_primary_launch_clock(retained.clone()).unwrap();
        assert_eq!(clocks.try_recv().unwrap(), retained.clock);
        let preserved = state.add_notification("existing observer notification");
        let router = Arc::new(Router::new(RouterConfig::new([]).with_sender("RRLS")));
        let frames = Arc::new(AtomicUsize::new(0));
        let output = frames.clone();
        let side = router.add_side_packed("rocket_comms", move |_| {
            output.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        router.set_side_egress_enabled(side, false).unwrap();
        crate::network_variables::initialize(&router).unwrap();
        state.topology_router.set(router.clone()).unwrap();
        let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
        let weak = Arc::downgrade(&state);
        router
            .on_network_variable_update(ty, move |packet| {
                assert_eq!(packet.sender(), "GS");
                // This is an observer callback for a received authoritative
                // primary value, not a request to originate a new Launch.
                weak.upgrade().unwrap().set_local_flight_state_inner(
                    crate::types::u8_to_flight_state(packet.payload()[0]).unwrap(),
                    None,
                    false,
                );
                Ok(())
            })
            .unwrap();
        let path = std::path::PathBuf::from(std::env::var_os("GS_NETWORK_VARIABLE_CACHE").unwrap());
        // The primary sends only set (a).
        for (index, code) in [1u8, 0, 1, 2, 6, 7, 13, 15, 16].into_iter().enumerate() {
            let packet = Packet::new(
                ty,
                &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                "GS",
                1000 + index as u64,
                Arc::<[u8]>::from([code]),
            )
            .unwrap();
            let receiver = router.clone();
            std::thread::spawn(move || receiver.rx_from_side(&packet, side).unwrap())
                .join()
                .unwrap();
            assert_eq!(state.local_flight_state_snapshot() as u8, code);
            assert_eq!(ui.try_recv().unwrap().state as u8, code);
            let write = tokio::time::timeout(Duration::from_secs(2), db_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(write,DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState{state_code,..})if state_code==code as i64)
            );
            let disk: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(disk["flight_state"], code);
            assert_eq!(
                state.launch_clock_snapshot(),
                retained.clock,
                "FC state observations must not author or clear the primary clock"
            );
        }
        assert!(clocks.try_recv().is_err());
        state.reset_launch_clock();
        assert_eq!(
            state.launch_clock_snapshot(),
            retained.clock,
            "RRLS local reset cannot override the primary"
        );
        let reset = primary.reset_primary(12000, 2000).unwrap();
        state.apply_primary_launch_clock(reset).unwrap();
        assert_eq!(clocks.try_recv().unwrap(), LaunchClockMsg::idle());
        assert_eq!(state.launch_clock_snapshot(), LaunchClockMsg::idle());
        let notes = state.notifications_snapshot();
        assert!(
            notes
                .iter()
                .any(|n| n.id == preserved && n.message == "existing observer notification")
        );
        let false_notices = notes
            .iter()
            .filter(|n| {
                n.message
                    .contains("DAQ launch log clock could not be published")
            })
            .collect::<Vec<_>>();
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        println!(
            "RRLS_CLOCK_PROOF {}",
            serde_json::json!({"states_projected":17,"false_notices":false_notices.len(),"local_daq_session":*state.daq_log_session.lock().unwrap(),"cached_daq_log_clock":disk["daq_log_clock"]})
        );
        assert!(
            false_notices.is_empty(),
            "received primary state must not request a read-only DAQ publication: {false_notices:?}"
        );
        assert_eq!(*state.daq_log_session.lock().unwrap(), 0);
        assert_eq!(disk["daq_log_clock"], serde_json::json!([0, 0]));
        assert_eq!(disk["daq_log_last_session"], 0);
        assert_eq!(frames.load(Ordering::SeqCst), 0);
        let stats = router.export_runtime_stats();
        assert_eq!(stats.queues.tx_len, 0);
        assert_eq!(stats.queues.replay_len, 0);
        let denied = Packet::new(
            crate::telemetry_schema::data_type("DAQ_LOG_CLOCK"),
            &[crate::telemetry_schema::endpoint("SD_CARD")],
            "RRLS",
            9999,
            Arc::<[u8]>::from([0u8; 16]),
        )
        .unwrap();
        assert!(matches!(
            router.set_network_variable(denied),
            Err(sedsnet::TelemetryError::PermissionDenied)
        ));
    }

    #[tokio::test]
    async fn rrls_received_primary_state_updates_local_views_without_republishing() {
        const CHILD: &str = "GS_RRLS_STATE_OBSERVER_TEST_CHILD";
        const NAME: &str =
            "state::tests::rrls_received_primary_state_updates_local_views_without_republishing";
        if std::env::var_os(CHILD).is_none() {
            let root = std::env::temp_dir().join(format!(
                "rrls-state-observer-{}-{}",
                std::process::id(),
                rand::random::<u128>()
            ));
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_RRLS_ROLE", "rrls")
                .env("GS_NETWORK_VARIABLE_CACHE", root.join("variables.json"))
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(root);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        struct Capture(Mutex<Vec<String>>);
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, record: &log::Record<'_>) {
                let text = record.args().to_string();
                if text.contains("failed to persist or publish flight-state network variable") {
                    self.0.lock().unwrap().push(text);
                }
            }
            fn flush(&self) {}
        }
        static LOG: Capture = Capture(Mutex::new(Vec::new()));
        log::set_logger(&LOG).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
        assert!(crate::rrls::is_rrls());
        let mut state = test_app_state().await;
        let (db_tx, mut db_rx) = mpsc::channel(8);
        Arc::get_mut(&mut state).unwrap().db_queue_tx = db_tx;
        let mut ui = state.state_tx.subscribe();
        let router = Arc::new(Router::new(RouterConfig::new([]).with_sender("RRLS")));
        let frames = Arc::new(AtomicUsize::new(0));
        let output = frames.clone();
        let side = router.add_side_packed("rocket_comms", move |_| {
            output.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        router.set_side_egress_enabled(side, false).unwrap();
        crate::network_variables::initialize(&router).unwrap();
        state.topology_router.set(router.clone()).unwrap();
        let observed = Arc::downgrade(&state);
        let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
        router
            .on_network_variable_update(ty, move |packet| {
                observed.upgrade().unwrap().set_local_flight_state(
                    crate::types::u8_to_flight_state(packet.payload()[0]).unwrap(),
                );
                Ok(())
            })
            .unwrap();
        let path = std::path::PathBuf::from(std::env::var_os("GS_NETWORK_VARIABLE_CACHE").unwrap());
        for (index, code) in [1u8, 2, 1].into_iter().enumerate() {
            let packet = Packet::new(
                ty,
                &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                "GS",
                1000 + index as u64,
                Arc::<[u8]>::from([code]),
            )
            .unwrap();
            let expected_id = packet.packet_id();
            let receiver = router.clone();
            std::thread::spawn(move || receiver.rx_from_side(&packet, side).unwrap())
                .join()
                .unwrap();
            assert_eq!(state.local_flight_state_snapshot() as u8, code);
            assert_eq!(ui.try_recv().unwrap().state as u8, code);
            let write = tokio::time::timeout(Duration::from_secs(2), db_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(write, DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState { state_code, .. }) if state_code == code as i64)
            );
            let disk: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(disk["flight_state"], code);
            let cached = router.cached_managed_variable(ty).unwrap();
            assert_eq!(cached.packet_id(), expected_id);
            assert_eq!(cached.sender(), "GS");
        }
        assert_eq!(frames.load(Ordering::SeqCst), 0);
        let stats = router.export_runtime_stats();
        assert_eq!(stats.queues.tx_len, 0);
        assert_eq!(stats.queues.replay_len, 0);
        let denied = Packet::new(
            ty,
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "RRLS",
            9999,
            Arc::<[u8]>::from([3]),
        )
        .unwrap();
        assert!(matches!(
            router.set_network_variable(denied),
            Err(sedsnet::TelemetryError::PermissionDenied)
        ));
        let warnings = LOG.0.lock().unwrap().clone();
        assert!(
            warnings.is_empty(),
            "observer must not attempt local publication: {warnings:?}"
        );
    }

    #[tokio::test]
    async fn sdk_thread_flight_state_callback_retains_full_database_queue_write() {
        let mut state = test_app_state().await;
        let (db_tx, mut db_rx) = mpsc::channel(1);
        db_tx
            .send(DbQueueItem::Write(
                crate::telemetry_db::DbWrite::FlightState {
                    timestamp_ms: 11,
                    state_code: FlightState::Startup as i64,
                },
            ))
            .await
            .unwrap();
        Arc::get_mut(&mut state).unwrap().db_queue_tx = db_tx;
        let mut notifications = state.state_tx.subscribe();
        let callback_state = state.clone();
        let router =
            sedsnet::router::Router::new(RouterConfig::new([EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("FLIGHT_STATE"),
                move |packet: &Packet| {
                    let next = match packet.payload() {
                        [1] => FlightState::Idle,
                        [2] => FlightState::PreFill,
                        _ => panic!("unexpected test state"),
                    };
                    callback_state.set_local_flight_state(next);
                    Ok(())
                },
            )]));
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "FC",
            1,
            Arc::<[u8]>::from([FlightState::Idle as u8]),
        )
        .unwrap();
        let router = std::thread::spawn(move || {
            assert!(tokio::runtime::Handle::try_current().is_err());
            router.rx(&packet).unwrap();
            router
        })
        .join()
        .expect("SDK callback must not require its thread to enter Tokio");
        assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
        assert_eq!(notifications.try_recv().unwrap().state, FlightState::Idle);
        tokio::task::yield_now().await;
        assert!(matches!(
            db_rx.try_recv().unwrap(),
            DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState {
                timestamp_ms: 11,
                ..
            })
        ));
        let write = tokio::time::timeout(Duration::from_secs(2), db_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(write, DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState { state_code, .. }) if state_code == FlightState::Idle as i64)
        );
        state.set_local_flight_state(FlightState::Idle);
        tokio::task::yield_now().await;
        assert!(
            db_rx.try_recv().is_err(),
            "unchanged states do not duplicate DB history"
        );
        assert!(
            notifications.try_recv().is_err(),
            "unchanged states do not duplicate notifications"
        );
        let next = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "FC",
            2,
            Arc::<[u8]>::from([FlightState::PreFill as u8]),
        )
        .unwrap();
        std::thread::spawn(move || router.rx(&next).unwrap())
            .join()
            .unwrap();
        assert_eq!(state.local_flight_state_snapshot(), FlightState::PreFill);
        assert_eq!(
            notifications.try_recv().unwrap().state,
            FlightState::PreFill
        );
        let followup = tokio::time::timeout(Duration::from_secs(2), db_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(followup, DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState { state_code, .. }) if state_code == FlightState::PreFill as i64)
        );
    }

    #[tokio::test]
    async fn notifications_retain_bounded_center_history_including_offline_events() {
        let state = test_app_state().await;
        let mut live = state.notifications_tx.subscribe();
        let first = state.add_notification("T clock reset");
        let second = state.add_temporary_notification("toggle enabled");
        let third = state.add_notification("T clock reset");
        assert_ne!(first, third, "a later reset is a new event");
        assert_eq!(live.try_recv().unwrap().len(), 1);
        assert_eq!(live.try_recv().unwrap().len(), 2);
        let snapshot = live.try_recv().unwrap();
        assert_eq!(snapshot.len(), 3);
        assert!(snapshot.iter().all(|n| !n.persistent));
        assert_eq!(
            state
                .notifications_snapshot()
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            vec![first, second, third]
        );
        for index in 0..205 {
            state.add_temporary_notification(format!("offline {index}"));
        }
        let history = state.notifications_snapshot();
        assert_eq!(history.len(), 200);
        assert_eq!(history.first().unwrap().message, "offline 5");
        assert_eq!(history.last().unwrap().message, "offline 204");
    }

    use super::*;
    use crate::auth::AuthManager;
    use crate::fill_targets;
    use crate::loadcell;
    use crate::ring_buffer::RingBuffer;
    use crate::telemetry_db::{DbQueueItem, RecordingModeWire, RecordingStatusMsg};
    use sedsnet::discovery::{TopologyBoardNode, build_discovery_topology};
    use sedsnet::router::{EndpointHandler, RouterConfig, RouterSideId, RouterSideOptions};
    use sqlx::SqlitePool;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::{Notify, broadcast, mpsc};

    #[tokio::test]
    async fn command_debounce_does_not_extend_on_rejected_clicks_or_block_close_and_abort() {
        let state = test_app_state().await;
        assert!(state.record_software_command_if_fresh(&TelemetryCommand::Nitrogen, 1000, 250));
        for now in 1001..1250 {
            assert!(!state.record_software_command_if_fresh(&TelemetryCommand::Nitrogen, now, 250));
        }
        assert!(state.record_software_command_if_fresh(
            &TelemetryCommand::NitrogenClose,
            1100,
            250
        ));
        assert!(state.record_software_command_if_fresh(&TelemetryCommand::Nitrogen, 1250, 250));
        for _ in 0..3 {
            assert!(state.record_software_command_if_fresh(&TelemetryCommand::Abort, 1250, 250));
        }
    }

    #[tokio::test]
    async fn shutdown_is_delivered_to_workers_subscribing_after_the_request() {
        let state = test_app_state().await;
        let mut early = state.shutdown_subscribe();
        assert!(state.request_shutdown());
        early.try_recv().expect("existing worker missed shutdown");
        let mut late = state.shutdown_subscribe();
        assert!(!state.request_shutdown(), "shutdown must remain idempotent");
        tokio::time::timeout(std::time::Duration::from_millis(100), late.recv())
            .await
            .expect("late worker missed the latched shutdown request")
            .expect("shutdown channel closed unexpectedly");
    }

    #[tokio::test]
    async fn pending_umbilical_valve_state_clears_after_mismatch_timeout() {
        let state = test_app_state().await;
        state.set_pending_umbilical_valve_state(42, true);

        assert_eq!(state.get_pending_umbilical_valve_state(42), Some(true));
        assert!(!state.reconcile_pending_umbilical_valve_state(
            42,
            false,
            std::time::Duration::from_secs(2),
        ));
        assert_eq!(state.get_pending_umbilical_valve_state(42), Some(true));

        assert!(state.reconcile_pending_umbilical_valve_state(
            42,
            false,
            std::time::Duration::ZERO,
        ));
        assert_eq!(state.get_pending_umbilical_valve_state(42), None);
    }

    #[tokio::test]
    async fn pending_valve_expiry_uses_model_time() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_VALVE_EXPIRY_CLOCK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let path =
                std::env::temp_dir().join(format!("gs-valve-expiry-{}.clock", std::process::id()));
            std::fs::write(&path, "100000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::tests::pending_valve_expiry_uses_model_time",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &path)
                .output()
                .unwrap();
            std::fs::remove_file(path).unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let state = test_app_state().await;
        state.set_pending_umbilical_valve_state(9, true);
        state
            .pending_umbilical_valve_states
            .lock()
            .unwrap()
            .get_mut(&9)
            .unwrap()
            .set_at -= std::time::Duration::from_secs(10);
        let timeout = std::time::Duration::from_secs(2);
        assert!(
            !state.expire_pending_umbilical_valve_states(timeout),
            "wall time cannot expire a paused simulator command"
        );
        let path = std::env::var_os("GS_SIM_CLOCK_FILE").unwrap();
        std::fs::write(&path, "101999").unwrap();
        assert!(!state.expire_pending_umbilical_valve_states(timeout));
        std::fs::write(path, "102000").unwrap();
        assert!(state.expire_pending_umbilical_valve_states(timeout));
        assert_eq!(state.get_pending_umbilical_valve_state(9), None);
        assert_eq!(state.get_umbilical_valve_state(9), None);
    }

    #[tokio::test]
    async fn valve_command_timeout_does_not_restore_stale_confirmation() {
        let state = test_app_state().await;
        state.set_umbilical_valve_state(9, false);
        assert_eq!(state.get_umbilical_valve_state(9), Some(false));
        state.set_pending_umbilical_valve_state(9, true);
        assert_eq!(state.get_umbilical_valve_state(9), None);
        // A mismatching report arriving while the command is pending cannot
        // become confirmation merely because the command times out.
        state.set_umbilical_valve_state(9, false);
        state.expire_pending_umbilical_valve_states(std::time::Duration::ZERO);
        assert_eq!(state.get_umbilical_valve_state(9), None);
        state.set_umbilical_valve_state(9, true);
        assert_eq!(state.get_umbilical_valve_state(9), Some(true));
        let mut states = state.umbilical_valve_states.lock().unwrap();
        let observed = states.get_mut(&9).unwrap();
        observed.received_at -= std::time::Duration::from_secs(6);
        observed.simulation_ms = None;
        drop(states);
        assert_eq!(state.get_umbilical_valve_state(9), None);
    }

    #[tokio::test]
    async fn pending_umbilical_valve_state_expires_without_board_telemetry() {
        let state = test_app_state().await;
        state.set_pending_umbilical_valve_state(42, true);

        assert!(state.expire_pending_umbilical_valve_states(std::time::Duration::ZERO,));
        assert_eq!(state.get_pending_umbilical_valve_state(42), None);
    }

    #[tokio::test]
    async fn local_topology_label_matches_the_actual_router_identity() {
        for (sender, label) in [
            ("RRLS", "RRLS"),
            (Board::GroundStation.sender_id(), "Ground Station Router"),
        ] {
            let state = test_app_state().await;
            state
                .topology_router
                .set(Arc::new(Router::new(
                    RouterConfig::new([]).with_sender(sender),
                )))
                .expect("set local router");
            let topology = state.network_topology_snapshot(1000);
            let local = topology
                .nodes
                .iter()
                .find(|node| node.sender_id.as_deref() == Some(sender))
                .expect("local node");
            assert_eq!(local.label, label);
            assert_eq!(local.kind, NetworkTopologyNodeKind::Router);
        }
    }
    #[tokio::test]
    async fn network_topology_snapshot_uses_sedsnet_discovery_and_runtime_stats() {
        let state = test_app_state().await;
        let ground_router = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
        ));
        let valve_router = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::ValveBoard.sender_id()),
        ));
        let ground_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
        let valve_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));

        let ground_side = {
            let ground_peer = ground_peer.clone();
            ground_router.add_side_packed("fill_link", move |bytes| {
                let (peer, ingress) = ground_peer
                    .lock()
                    .expect("failed to lock ground peer")
                    .clone()
                    .expect("ground peer not initialized");
                peer.rx_packed_from_side(bytes, ingress)
            })
        };
        let valve_side = {
            let valve_peer = valve_peer.clone();
            valve_router.add_side_packed("ground_link", move |bytes| {
                let (peer, ingress) = valve_peer
                    .lock()
                    .expect("failed to lock valve peer")
                    .clone()
                    .expect("valve peer not initialized");
                peer.rx_packed_from_side(bytes, ingress)
            })
        };
        *ground_peer.lock().expect("failed to lock ground peer") =
            Some((valve_router.clone(), valve_side));
        *valve_peer.lock().expect("failed to lock valve peer") =
            Some((ground_router.clone(), ground_side));
        state
            .topology_router
            .set(ground_router.clone())
            .expect("failed to set topology router");

        valve_router
            .announce_discovery()
            .expect("failed to announce valve router");
        valve_router
            .process_all_queues_with_timeout(0)
            .expect("failed to deliver valve discovery");

        let snapshot = state.network_topology_snapshot(1_000);
        let ground = snapshot
            .nodes
            .iter()
            .find(|node| node.sender_id.as_deref() == Some(Board::GroundStation.sender_id()))
            .expect("ground router missing from discovered topology");
        let valve = snapshot
            .nodes
            .iter()
            .find(|node| node.sender_id.as_deref() == Some(Board::ValveBoard.sender_id()))
            .expect("valve router missing from discovered topology");

        let traffic = snapshot
            .traffic
            .as_ref()
            .expect("router traffic is exported");
        let side = traffic
            .sides
            .iter()
            .find(|side| side.side_id == ground_side)
            .unwrap();
        assert_eq!(side.name, "fill_link");
        assert_eq!(Some(side.totals), ground.stats);
        assert!(side.totals.packets_received > 0);
        assert!(side.totals.bytes_received > 0);
        assert!(side.delta.is_none(), "first sample has no rate yet");
        let encoded = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(encoded["traffic"]["sides"][0]["name"], "fill_link");

        assert_eq!(ground.kind, NetworkTopologyNodeKind::Router);
        assert_eq!(valve.kind, NetworkTopologyNodeKind::Board);
        assert_eq!(
            valve.stats.map(|stats| stats.packets_received),
            Some(0),
            "discovery-side traffic must not be misreported as Valve payloads"
        );
        assert!(snapshot.links.iter().any(|link| {
            (link.source == ground.id && link.target == valve.id)
                || (link.source == valve.id && link.target == ground.id)
        }));

        state.mark_discovered_relays_seen();
        state.mark_board_seen(Board::ValveBoard.sender_id(), 1_000);
        let traffic_snapshot = state.network_topology_snapshot(1_000);
        let valve_traffic = traffic_snapshot
            .nodes
            .iter()
            .find(|node| node.sender_id.as_deref() == Some(Board::ValveBoard.sender_id()))
            .expect("valve router missing after payload observation");
        assert_eq!(
            valve_traffic.stats.map(|stats| stats.packets_received),
            Some(1)
        );
        let statuses = state.board_status_snapshot(1_000);
        let valve_status = statuses
            .boards
            .iter()
            .find(|entry| entry.board == Board::ValveBoard)
            .expect("Valve board status missing");
        assert!(valve_status.seen);

        {
            let mut statuses = state.board_status.lock().unwrap();
            statuses
                .get_mut(&Board::ValveBoard)
                .expect("Valve status missing")
                .last_seen_instant = Some(
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_millis(BOARD_SEEN_TIMEOUT_MS + 1))
                    .unwrap(),
            );
        }
        let stale_snapshot = state.network_topology_snapshot(20_000);
        let stale_valve = stale_snapshot
            .nodes
            .iter()
            .find(|node| node.sender_id.as_deref() == Some(Board::ValveBoard.sender_id()))
            .expect("stale Valve node disappeared from topology history");
        assert_eq!(stale_valve.status, NetworkTopologyStatus::Offline);
        assert!(stale_snapshot.links.iter().any(|link| {
            (link.source == stale_valve.id || link.target == stale_valve.id)
                && link.status == NetworkTopologyStatus::Offline
        }));
    }

    #[tokio::test]
    async fn connection_only_gateway_topology_keeps_actuator_and_daq_visible() {
        let state = test_app_state().await;
        let ground = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
        ));
        let ingress = ground.add_side_packet("umbilical_comms", |_pkt| Ok(()));
        state
            .topology_router
            .set(ground.clone())
            .expect("failed to set topology router");

        let topology = build_discovery_topology(
            Board::GatewayBoard.sender_id(),
            1,
            &[TopologyBoardNode {
                sender_id: Board::GatewayBoard.sender_id().to_string(),
                reachable_endpoints: Vec::new(),
                reachable_timesync_sources: Vec::new(),
                connections: vec![
                    Board::ActuatorBoard.sender_id().to_string(),
                    Board::DaqBoard.sender_id().to_string(),
                    Board::ValveBoard.sender_id().to_string(),
                ],
            }],
        )
        .unwrap();
        ground.rx_from_side(&topology, ingress).unwrap();
        ground.process_all_queues().unwrap();

        state.mark_discovered_relays_seen();
        let snapshot = state.network_topology_snapshot(2_000);
        for board in [Board::ActuatorBoard, Board::DaqBoard, Board::ValveBoard] {
            assert!(
                snapshot
                    .nodes
                    .iter()
                    .any(|node| { node.sender_id.as_deref() == Some(board.sender_id()) })
            );
            assert!(
                state
                    .board_status_snapshot(2_000)
                    .boards
                    .iter()
                    .any(|status| { status.board == board && !status.seen })
            );
            // Cached connections identify the node, but only its own traffic
            // establishes liveness. This applies in every operating mode.
            state.mark_board_seen(board.sender_id(), 2_001);
            assert!(
                state
                    .board_status_snapshot(2_001)
                    .boards
                    .iter()
                    .any(|status| status.board == board && status.seen)
            );
        }

        // Reproduce a powered-off Valve while Gateway retains its topology.
        let stale = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(
                BOARD_SEEN_TIMEOUT_MS + 1_000,
            ))
            .unwrap();
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::ValveBoard)
            .unwrap()
            .last_seen_instant = Some(stale);
        let last_rx = state.last_packet_received_ms();
        for _ in 0..10 {
            state.mark_discovered_relays_seen();
        }
        assert_eq!(
            state.last_packet_received_ms(),
            last_rx,
            "polling retained topology is not a newly received packet"
        );
        let statuses = state.board_status_snapshot(20_000);
        let valve = statuses
            .boards
            .iter()
            .find(|entry| entry.board == Board::ValveBoard)
            .unwrap();
        assert!(!valve.seen);
        assert_eq!(valve.last_seen_ms, Some(2_001));
        assert_eq!(valve.packet_count, 1);
        assert_eq!(
            state
                .board_status
                .lock()
                .unwrap()
                .get(&Board::ValveBoard)
                .unwrap()
                .last_seen_instant,
            Some(stale)
        );
        let graph = state.network_topology_snapshot(20_000);
        let valve_node = graph
            .nodes
            .iter()
            .find(|node| node.sender_id.as_deref() == Some(Board::ValveBoard.sender_id()))
            .unwrap();
        assert_eq!(valve_node.status, NetworkTopologyStatus::Offline);
        assert!(graph.links.iter().any(|link| (link.source == valve_node.id
            || link.target == valve_node.id)
            && link.status == NetworkTopologyStatus::Offline));
        // An actual packet restores health without deleting learned topology.
        state.mark_board_seen(Board::ValveBoard.sender_id(), 20_001);
        assert!(
            state
                .board_status_snapshot(20_001)
                .boards
                .iter()
                .any(|entry| entry.board == Board::ValveBoard && entry.seen)
        );
    }

    #[tokio::test]
    async fn every_board_expires_independently_of_cached_topology_and_exports_its_age() {
        for board in Board::ALL
            .iter()
            .copied()
            .filter(|board| *board != Board::GroundStation)
        {
            let state = test_app_state().await;
            let ground = Arc::new(Router::new(
                RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
            ));
            let ingress = ground.add_side_packet("test_link", |_pkt| Ok(()));
            state.topology_router.set(ground.clone()).unwrap();
            let bridge = if board == Board::GatewayBoard {
                Board::RFBoard
            } else {
                Board::GatewayBoard
            };
            let topology = build_discovery_topology(
                bridge.sender_id(),
                1,
                &[TopologyBoardNode {
                    sender_id: bridge.sender_id().to_string(),
                    reachable_endpoints: Vec::new(),
                    reachable_timesync_sources: Vec::new(),
                    connections: vec![board.sender_id().to_string()],
                }],
            )
            .unwrap();
            ground.rx_from_side(&topology, ingress).unwrap();
            ground.process_all_queues().unwrap();
            state.mark_board_seen(board.sender_id(), 1234);
            state
                .board_status
                .lock()
                .unwrap()
                .get_mut(&board)
                .unwrap()
                .last_seen_instant =
                std::time::Instant::now().checked_sub(std::time::Duration::from_millis(20_000));
            for _ in 0..5 {
                state.mark_discovered_relays_seen();
            }
            let graph = state.network_topology_snapshot(25_000);
            let node = graph
                .nodes
                .iter()
                .find(|node| node.sender_id.as_deref() == Some(board.sender_id()))
                .unwrap();
            assert_eq!(node.status, NetworkTopologyStatus::Offline, "{board:?}");
            assert_eq!(node.last_seen_ms, Some(1234), "{board:?}");
            assert!(node.age_ms.unwrap() >= 20_000, "{board:?}");
            state.mark_board_seen(board.sender_id(), 25_001);
            let graph = state.network_topology_snapshot(25_001);
            let node = graph
                .nodes
                .iter()
                .find(|node| node.sender_id.as_deref() == Some(board.sender_id()))
                .unwrap();
            let expected_status = if crate::flight_sim::sim_mode_enabled() {
                NetworkTopologyStatus::Simulated
            } else {
                NetworkTopologyStatus::Online
            };
            assert_eq!(node.status, expected_status, "{board:?}");
            assert_eq!(node.last_seen_ms, Some(25_001));
            assert!(node.age_ms.unwrap() < BOARD_SEEN_TIMEOUT_MS);
        }
    }

    #[tokio::test]
    async fn network_topology_includes_flight_computer_discovered_behind_rf() {
        let state = test_app_state().await;
        let ground = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
        ));
        let rf = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::RFBoard.sender_id()),
        ));
        let flight = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::FlightComputer.sender_id()),
        ));

        let gs_to_rf = Arc::new(Mutex::new(None::<RouterSideId>));
        let rf_radio_side_slot = gs_to_rf.clone();
        let rf_for_ground = rf.clone();
        let ground_side = ground.add_side_packed("rocket_comms", move |bytes| {
            rf_for_ground.rx_packed_from_side(bytes, rf_radio_side_slot.lock().unwrap().unwrap())
        });
        let ground_for_rf = ground.clone();
        let rf_radio_side = rf.add_side_packed("radio", move |bytes| {
            ground_for_rf.rx_packed_from_side(bytes, ground_side)
        });
        *gs_to_rf.lock().unwrap() = Some(rf_radio_side);

        let rf_to_flight = Arc::new(Mutex::new(None::<RouterSideId>));
        let flight_side_slot = rf_to_flight.clone();
        let flight_for_rf = flight.clone();
        let rf_can_side = rf.add_side_packed("can", move |bytes| {
            flight_for_rf.rx_packed_from_side(bytes, flight_side_slot.lock().unwrap().unwrap())
        });
        let rf_for_flight = rf.clone();
        let flight_side = flight.add_side_packed("can", move |bytes| {
            rf_for_flight.rx_packed_from_side(bytes, rf_can_side)
        });
        *rf_to_flight.lock().unwrap() = Some(flight_side);

        state
            .topology_router
            .set(ground.clone())
            .expect("failed to set topology router");

        ground.announce_discovery().unwrap();
        rf.announce_discovery().unwrap();
        flight.announce_discovery().unwrap();
        for _ in 0..12 {
            ground.process_all_queues_with_timeout(0).unwrap();
            rf.process_all_queues_with_timeout(0).unwrap();
            flight.process_all_queues_with_timeout(0).unwrap();
        }

        let snapshot = state.network_topology_snapshot(2_000);
        assert!(
            snapshot
                .nodes
                .iter()
                .any(|node| { node.sender_id.as_deref() == Some(Board::RFBoard.sender_id()) })
        );
        assert!(
            snapshot.nodes.iter().any(|node| {
                node.sender_id.as_deref() == Some(Board::FlightComputer.sender_id())
            })
        );
        let rf_id = "board_rf";
        let flight_id = "board_fc";
        assert!(snapshot.links.iter().any(|link| {
            (link.source == rf_id && link.target == flight_id)
                || (link.source == flight_id && link.target == rf_id)
        }));
    }

    #[tokio::test]
    async fn compact_wire_sender_marks_discovered_board_seen() {
        let state = test_app_state().await;
        let ground_router = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
        ));
        let flight_router = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::FlightComputer.sender_id()),
        ));
        let ground_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
        let flight_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));

        let ground_side = {
            let ground_peer = ground_peer.clone();
            ground_router.add_side_packed("flight_link", move |bytes| {
                let (peer, ingress) = ground_peer
                    .lock()
                    .expect("failed to lock ground peer")
                    .clone()
                    .expect("ground peer not initialized");
                peer.rx_packed_from_side(bytes, ingress)
            })
        };
        let flight_side = {
            let flight_peer = flight_peer.clone();
            flight_router.add_side_packed("ground_link", move |bytes| {
                let (peer, ingress) = flight_peer
                    .lock()
                    .expect("failed to lock flight peer")
                    .clone()
                    .expect("flight peer not initialized");
                peer.rx_packed_from_side(bytes, ingress)
            })
        };
        *ground_peer.lock().expect("failed to lock ground peer") =
            Some((flight_router.clone(), flight_side));
        *flight_peer.lock().expect("failed to lock flight peer") =
            Some((ground_router.clone(), ground_side));
        state
            .topology_router
            .set(ground_router.clone())
            .expect("failed to set topology router");

        flight_router
            .announce_discovery()
            .expect("failed to announce Flight Computer");
        flight_router
            .process_all_queues_with_timeout(0)
            .expect("failed to deliver Flight Computer discovery");
        let address = ground_router
            .resolve_hostname(Board::FlightComputer.sender_id())
            .expect("Flight Computer address was not learned")
            .address;

        state.mark_board_seen(&format!("@addr:{address}"), 1_234);

        let tracked = state.board_status.lock().unwrap();
        let flight = tracked.get(&Board::FlightComputer).unwrap();
        assert_eq!(flight.packet_count, 1);
        assert_eq!(flight.last_seen_ms, Some(1_234));
        drop(tracked);
        let status = state.board_status_snapshot(1_234);
        if crate::runtime_mode::is_test_fire() {
            assert!(
                !status
                    .boards
                    .iter()
                    .any(|entry| entry.board == Board::FlightComputer)
            );
            return;
        }
        let flight = status
            .boards
            .iter()
            .find(|entry| entry.board == Board::FlightComputer)
            .expect("Flight Computer status missing");
        assert!(flight.seen);
        assert_eq!(flight.packet_count, 1);
    }

    #[tokio::test]
    async fn stale_board_is_reported_disconnected_without_losing_history() {
        let state = test_app_state().await;
        // Gateway is displayed in every mode; Test Fire intentionally hides RF.
        state.mark_board_seen(Board::GatewayBoard.sender_id(), 1_000);

        {
            let mut statuses = state.board_status.lock().unwrap();
            statuses
                .get_mut(&Board::GatewayBoard)
                .expect("Gateway status missing")
                .last_seen_instant = Some(
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_millis(BOARD_SEEN_TIMEOUT_MS + 1))
                    .unwrap(),
            );
        }

        let status = state.board_status_snapshot(20_000);
        let gateway = status
            .boards
            .iter()
            .find(|entry| entry.board == Board::GatewayBoard)
            .expect("Gateway status missing");
        assert!(!gateway.seen);
        assert_eq!(gateway.packet_count, 1);
        assert_eq!(gateway.last_seen_ms, Some(1_000));
    }

    #[tokio::test]
    async fn old_routes_do_not_age_active_gateway_or_revive_expired_gateway() {
        let state = test_app_state().await;
        state.mark_board_seen(Board::GatewayBoard.sender_id(), 1_000);
        {
            let mut statuses = state.board_status.lock().unwrap();
            let gateway = statuses.get_mut(&Board::GatewayBoard).unwrap();
            let received = gateway.last_seen_instant;
            gateway.observe_route_age(std::time::Instant::now(), BOARD_SEEN_TIMEOUT_MS + 10_000);
            assert_eq!(gateway.last_seen_instant, received);
        }
        let gateway = |snapshot: BoardStatusMsg| {
            snapshot
                .boards
                .into_iter()
                .find(|entry| entry.board == Board::GatewayBoard)
                .unwrap()
        };
        assert!(gateway(state.board_status_snapshot(1_000)).seen);
        {
            let mut statuses = state.board_status.lock().unwrap();
            let status = statuses.get_mut(&Board::GatewayBoard).unwrap();
            status.last_seen_instant = std::time::Instant::now().checked_sub(
                std::time::Duration::from_millis(BOARD_SEEN_TIMEOUT_MS + 1_000),
            );
            status.observe_route_age(std::time::Instant::now(), BOARD_SEEN_TIMEOUT_MS + 10_000);
        }
        let expired = gateway(state.board_status_snapshot(60_000));
        assert!(!expired.seen);
        assert_eq!(expired.packet_count, 1);
    }

    #[test]
    fn ascent_uses_prior_t0_when_following_launch_countdown() {
        let current = LaunchClockMsg {
            kind: LaunchClockKind::TMinus,
            anchor_timestamp_ms: Some(10_000),
            duration_ms: Some(LAUNCH_COUNTDOWN_DURATION_MS),
        };

        let next = launch_clock_for_transition(&current, FlightState::Ascent, 20_800)
            .expect("ascent transition should produce a launch clock");

        assert_eq!(next.kind, LaunchClockKind::TPlus);
        assert_eq!(next.anchor_timestamp_ms, Some(20_000));
        assert_eq!(next.duration_ms, None);
    }

    #[test]
    fn ascent_falls_back_to_transition_time_without_prior_countdown() {
        let current = LaunchClockMsg::idle();

        let next = launch_clock_for_transition(&current, FlightState::Ascent, 15_800)
            .expect("ascent transition should produce a launch clock");

        assert_eq!(next.kind, LaunchClockKind::TPlus);
        assert_eq!(next.anchor_timestamp_ms, Some(15_800));
        assert_eq!(next.duration_ms, None);
    }

    #[test]
    fn ascent_keeps_existing_t_plus_anchor_on_repeated_packets() {
        let current = LaunchClockMsg {
            kind: LaunchClockKind::TPlus,
            anchor_timestamp_ms: Some(20_000),
            duration_ms: None,
        };

        let next = launch_clock_for_transition(&current, FlightState::Ascent, 20_850)
            .expect("repeated ascent packet should preserve launch clock");

        assert_eq!(next.kind, LaunchClockKind::TPlus);
        assert_eq!(next.anchor_timestamp_ms, Some(20_000));
        assert_eq!(next.duration_ms, None);
    }

    #[test]
    fn launch_keeps_running_countdown_when_flight_state_packet_arrives_late() {
        let current = launch_countdown_clock(10_000);

        let next = launch_clock_for_transition(&current, FlightState::Launch, 15_000)
            .expect("launch transition should produce a launch clock");

        assert_eq!(next.kind, LaunchClockKind::TMinus);
        assert_eq!(next.anchor_timestamp_ms, Some(10_000));
        assert_eq!(next.duration_ms, Some(LAUNCH_COUNTDOWN_DURATION_MS));
    }

    #[test]
    fn active_countdown_ignores_late_prelaunch_state_packets() {
        let current = launch_countdown_clock(10_000);

        for state in [
            FlightState::Startup,
            FlightState::Idle,
            FlightState::PreFill,
            FlightState::FillTest,
            FlightState::NitrogenFill,
            FlightState::NitrousFill,
            FlightState::Armed,
        ] {
            let next = launch_clock_for_transition(&current, state, 20_500)
                .expect("prelaunch state should preserve active countdown");

            assert_eq!(next.kind, LaunchClockKind::TMinus);
            assert_eq!(next.anchor_timestamp_ms, Some(10_000));
            assert_eq!(next.duration_ms, Some(LAUNCH_COUNTDOWN_DURATION_MS));
        }
    }

    #[test]
    fn t_plus_ignores_late_launch_and_prelaunch_state_packets() {
        let current = LaunchClockMsg {
            kind: LaunchClockKind::TPlus,
            anchor_timestamp_ms: Some(20_000),
            duration_ms: None,
        };

        for state in [
            FlightState::Startup,
            FlightState::Idle,
            FlightState::PreFill,
            FlightState::FillTest,
            FlightState::NitrogenFill,
            FlightState::NitrousFill,
            FlightState::Armed,
            FlightState::Launch,
            FlightState::Ascent,
        ] {
            let next = launch_clock_for_transition(&current, state, 30_000)
                .expect("late state packet should preserve t-plus clock");

            assert_eq!(next, current);
        }
    }

    #[tokio::test]
    async fn gse_actions_cannot_bypass_software_or_key_interlocks() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = test_app_state().await;
        crate::gse::set_operational_prerequisites_for_test(&state);
        *state.state.lock().unwrap() = FlightState::Idle;
        {
            let mut rt = state.gse.lock().unwrap();
            rt.engine.config.nitrogen_target_psi = 120.0; // Preserve this low-pressure test fixture.
            rt.engine.config.pressure_ceiling_psi = Some(200.0);
            rt.engine.config.maximum_zero_offset_psi = Some(3.0);
            rt.observe_pressure(Some(0.0));
        }
        for (key, software) in [(false, true), (true, false), (true, true)] {
            let mut policy = state.action_policy.lock().unwrap();
            policy.key_enabled = key;
            policy.software_buttons_enabled = software;
            drop(policy);
            assert_eq!(
                state.is_command_allowed(&TelemetryCommand::NitrogenTest),
                key && software
            );
            assert!(state.is_command_allowed(&TelemetryCommand::CancelFill));
        }
    }

    #[tokio::test]
    async fn station_utilities_remain_available_in_every_flight_state() {
        let state = test_app_state().await;
        for value in 0..=15 {
            *state.state.lock().unwrap() = crate::types::u8_to_flight_state(value).unwrap();
            let mut policy = crate::sequences::default_action_policy();
            policy.key_enabled = false;
            for control in &mut policy.controls {
                control.enabled = false;
            }
            state.set_action_policy(policy);
            let policy = state.action_policy_snapshot();
            for command in [
                TelemetryCommand::ToggleAvBayUnderglow,
                TelemetryCommand::ToggleFlightBuzzer,
                TelemetryCommand::ResetTClock,
            ] {
                let name = crate::sequences::command_name(&command);
                assert!(state.is_command_allowed(&command), "{name}, state {value}");
                assert!(
                    policy.controls.iter().any(|c| c.cmd == name && c.enabled),
                    "{name} missing or disabled in state {value}"
                );
            }
        }
    }

    #[tokio::test]
    async fn hitl_published_gse_buttons_follow_manual_valve_availability() {
        crate::mode_suite!(Hitl);
        let state = test_app_state().await;
        for flight_state in [
            FlightState::Startup,
            FlightState::Idle,
            FlightState::PreFill,
            FlightState::FillTest,
            FlightState::NitrogenFill,
            FlightState::NitrousFill,
            FlightState::Armed,
        ] {
            *state.state.lock().unwrap() = flight_state;
            crate::sequences::refresh_action_policy_now(&state);
            let policy = state.action_policy_snapshot();
            let enabled = |name: &str| {
                policy
                    .controls
                    .iter()
                    .find(|control| control.cmd == name)
                    .is_some_and(|control| control.enabled)
            };
            assert!(policy.software_buttons_enabled);
            assert!(enabled("Dump"));
            for (name, cmd) in [
                ("StartFill", TelemetryCommand::StartFill),
                ("PauseFill", TelemetryCommand::PauseFill),
                ("CancelFill", TelemetryCommand::CancelFill),
                ("NitrogenTest", TelemetryCommand::NitrogenTest),
            ] {
                assert!(enabled(name), "{name} must be enabled in {flight_state:?}");
                assert!(state.is_command_allowed(&cmd));
            }
            assert!(enabled("ToggleGroundStationControl"));
            assert!(!enabled("ValveSelfTest"));
        }
        state
            .gse
            .lock()
            .unwrap()
            .engine
            .config
            .dry_self_test_confirmed = true;
        crate::sequences::refresh_action_policy_now(&state);
        assert!(
            state
                .action_policy_snapshot()
                .controls
                .iter()
                .any(|control| control.cmd == "ValveSelfTest" && control.enabled)
        );
    }

    async fn active_gse_with_enabled_manual_policy(confirmed_feedback: bool) -> Arc<AppState> {
        let state = test_app_state().await;
        *state.state.lock().unwrap() = FlightState::Idle;
        if confirmed_feedback {
            // Publish the policy only after real feedback exists: unknown
            // positions must continue disabling ambiguous manual toggles.
            for key in [0, 1, 2, 9, 10] {
                state.set_umbilical_valve_state(key, false);
            }
        }
        let mut policy = state.action_policy_snapshot();
        policy.key_enabled = true;
        policy.software_buttons_enabled = true;
        for control in &mut policy.controls {
            control.enabled = true;
        }
        state.set_action_policy(policy);
        state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
        state
    }

    #[tokio::test]
    async fn gse_active_sequence_blocks_ignition_and_retract_even_with_enabled_policy() {
        let state = active_gse_with_enabled_manual_policy(true).await;
        let mut cmds = vec![TelemetryCommand::Launch];
        if crate::runtime_mode::is_hitl_or_test_fire() {
            cmds.push(TelemetryCommand::GroundStationLaunch);
        }
        cmds.push(TelemetryCommand::Igniter);
        if crate::runtime_mode::is_hitl() {
            cmds.push(TelemetryCommand::IgniterSequence);
        }
        cmds.extend([
            TelemetryCommand::Postinit,
            TelemetryCommand::RetractPlumbing,
        ]);
        for cmd in cmds {
            assert!(
                !state.is_command_allowed(&cmd),
                "active GSE must block {cmd:?}"
            );
        }
        assert!(state.is_command_allowed(&TelemetryCommand::CancelFill));
    }

    #[tokio::test]
    async fn gse_active_sequence_hands_admitted_manual_valves_to_operator_without_changing_reports()
    {
        for cmd in [TelemetryCommand::Dump, TelemetryCommand::Pilot] {
            let state = active_gse_with_enabled_manual_policy(true).await;
            state.set_umbilical_valve_state(0, false);
            state.set_umbilical_valve_state(2, false);
            {
                let mut rt = state.gse.lock().unwrap();
                rt.engine.status.nitrogen_passed = true;
                rt.engine.status.self_test_locked = true;
            }
            assert!(
                state.is_command_allowed(&cmd),
                "explicit manual policy must admit {cmd:?}"
            );
            assert!(
                !crate::gse::handle_command(&state, &cmd),
                "handoff leaves the requested command to normal dispatch"
            );
            {
                let rt = state.gse.lock().unwrap();
                assert!(!rt.engine.active());
                assert_eq!(rt.engine.status.phase, gse_sequence::Phase::Idle);
                assert!(!rt.engine.claimed);
                assert!(rt.engine.status.nitrogen_passed);
                assert!(rt.engine.status.self_test_locked);
            }
            assert!(
                crate::gse::claimed(&state),
                "operator handoff remains explicit"
            );
            assert_eq!(state.get_umbilical_valve_state(0), Some(false));
            assert_eq!(state.get_umbilical_valve_state(2), Some(false));
            assert!(
                state
                    .pending_umbilical_valve_states
                    .lock()
                    .unwrap()
                    .is_empty(),
                "cancellation alone must not manufacture a valve command or report"
            );
        }
    }

    #[tokio::test]
    async fn gse_active_sequence_preserves_supply_feedback_interlocks_and_explicit_closes() {
        let state = active_gse_with_enabled_manual_policy(false).await;
        if crate::runtime_mode::is_hitl() {
            state.toggle_hitl_safety_interlock(2); // Explicitly qualify enabled supply-feedback enforcement.
        }
        for cmd in [TelemetryCommand::Nitrogen, TelemetryCommand::Nitrous] {
            assert!(
                !state.is_command_allowed(&cmd),
                "unknown counterpart feedback blocks {cmd:?}"
            );
        }
        state.set_umbilical_valve_state(10, true);
        assert!(
            !state.is_command_allowed(&TelemetryCommand::Nitrogen),
            "nitrous supply open blocks nitrogen opening"
        );
        state.set_umbilical_valve_state(10, false);
        state.set_umbilical_valve_state(9, true);
        assert!(
            !state.is_command_allowed(&TelemetryCommand::Nitrous),
            "nitrogen supply open blocks nitrous opening"
        );
        for cmd in [
            TelemetryCommand::NitrogenClose,
            TelemetryCommand::NitrousClose,
        ] {
            assert!(
                state.is_command_allowed(&cmd),
                "explicit supply closure remains available: {cmd:?}"
            );
        }
    }

    #[tokio::test]
    async fn gse_panel_group_mapping_can_be_restored_to_manual() {
        let state = test_app_state().await;
        for (manual, sequence) in [
            ("Dump", "CancelFill"),
            ("NormallyOpen", "PauseFill"),
            ("Pilot", "ValveSelfTest"),
            ("Nitrogen", "NitrogenTest"),
            ("Nitrous", "StartFill"),
        ] {
            assert_eq!(crate::gse::panel_name(&state, manual), sequence);
        }
        state.gse.lock().unwrap().engine.config.grouped_panel = false;
        assert_eq!(crate::gse::panel_name(&state, "Dump"), "Dump");
    }

    #[tokio::test]
    async fn network_health_observes_runtime_senders_and_respects_mode() {
        let state = test_app_state().await;
        state.mark_board_seen("RUNTIME_SENSOR", 10);
        state.mark_board_seen("FC", 10);
        state.mark_board_seen("VB", 10);
        let snapshot = state.network_topology_snapshot(11);
        assert!(
            snapshot
                .health
                .iter()
                .any(|r| r.sender_id == "RUNTIME_SENSOR" && r.healthy)
        );
        assert!(snapshot.health.iter().any(|r| r.sender_id == "VB"));
        assert_eq!(
            snapshot.health.iter().any(|r| r.sender_id == "FC"),
            !crate::runtime_mode::is_test_fire()
        );
        state.clear_runtime_data_for_sim_reset();
        assert!(state.network_topology_snapshot(12).health.is_empty());
    }

    #[tokio::test]
    async fn explicit_supply_close_uses_only_fresh_confirmed_inverse_without_changing_gates() {
        const CHILD: &str = "GS_CLOSE_PRESENTATION_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result=std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact","state::tests::explicit_supply_close_uses_only_fresh_confirmed_inverse_without_changing_gates","--nocapture","--test-threads=1"])
                    .env(CHILD,"1").env("GS_RRLS_ROLE","primary").env("GS_SIM_MODE","0").env_remove("GS_SIM_CLOCK_FILE").output().unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let state = test_app_state().await;
        // One controllable SDK clock supplies both the source captures and
        // ingress receipt UTC. Wall-millisecond rounding must not turn a new
        // capture into an older-than-runtime sample at backend startup.
        let capture_clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let router_clock = capture_clock.clone();
        let router = Arc::new(sedsnet::router::Router::new_with_clock(
            sedsnet::router::RouterConfig::new([]),
            Box::new(move || router_clock.load(std::sync::atomic::Ordering::Relaxed)),
        ));
        router.set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            1_798_000_000_000,
        ));
        crate::telemetry_task::set_network_time_router(router.clone());
        let report = |key: u8, on: bool| {
            capture_clock.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let captured_ms = router.network_time().unwrap().unix_time_ms.unwrap();
            assert_eq!(
                crate::telemetry_task::recording_network_utc_ms(),
                Some(captured_ms as i64)
            );
            let packet = sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "AB",
                captured_ms,
                Arc::<[u8]>::from(vec![key, u8::from(on)]),
            )
            .unwrap();
            crate::telemetry_task::apply_umbilical_status_at_ingress(&state, &packet).unwrap();
        };
        let close = |name: &str| {
            state
                .action_policy_snapshot()
                .controls
                .into_iter()
                .find(|c| c.cmd == name)
                .unwrap()
        };
        state.set_action_policy(crate::sequences::default_action_policy());
        for (key, name) in [(9, "NitrogenClose"), (10, "NitrousClose")] {
            let initial = close(name);
            assert_eq!(initial.actuated, None, "absence is not CLOSED");
            for on in [true, false] {
                report(key, on);
                let current = close(name);
                assert_eq!(
                    current.actuated,
                    Some(!on),
                    "{name} follows actual fresh position"
                );
                assert_eq!(
                    current.enabled, initial.enabled,
                    "presentation cannot change command gate"
                );
            }
            state.set_pending_umbilical_valve_state(key, false);
            state.set_action_policy(crate::sequences::default_action_policy());
            assert_eq!(
                close(name).actuated,
                None,
                "pending CLOSE cannot confirm its own target"
            );
            report(key, true);
            assert_eq!(state.get_pending_umbilical_valve_state(key), Some(false));
            assert_eq!(
                close(name).actuated,
                None,
                "contradictory report remains pending"
            );
            report(key, false);
            assert_eq!(state.get_pending_umbilical_valve_state(key), None);
            assert_eq!(close(name).actuated, Some(true));
            state
                .umbilical_valve_states
                .lock()
                .unwrap()
                .get_mut(&key)
                .unwrap()
                .received_at = std::time::Instant::now()
                - UMBILICAL_PENDING_VALVE_TIMEOUT
                - std::time::Duration::from_millis(1);
            state.set_action_policy(crate::sequences::default_action_policy());
            assert_eq!(close(name).actuated, None, "expired feedback is not CLOSED");
            assert_eq!(close(name).enabled, initial.enabled);
        }
    }

    pub(crate) async fn test_app_state() -> Arc<AppState> {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("failed to open in-memory telemetry db");
        let auth_db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("failed to open in-memory auth db");
        let (cmd_tx, _cmd_rx) = mpsc::channel(4);
        let (db_queue_tx, _db_queue_rx) = mpsc::channel::<DbQueueItem>(4);
        let (ws_tx, _ws_rx) = broadcast::channel(16);
        let (state_tx, _state_rx) = broadcast::channel(4);
        let (board_status_tx, _board_status_rx) = broadcast::channel(4);
        let (shutdown_tx, _shutdown_rx) = broadcast::channel(4);
        let (notifications_tx, _notifications_rx) = broadcast::channel(4);
        let (messages_tx, _messages_rx) = broadcast::channel(4);
        let (action_policy_tx, _action_policy_rx) = broadcast::channel(4);
        let (fill_targets_tx, _fill_targets_rx) = broadcast::channel(4);
        let (launch_clock_tx, _launch_clock_rx) = broadcast::channel(4);
        let (recording_status_tx, _recording_status_rx) = broadcast::channel(4);

        let mut board_status = HashMap::new();
        for board in Board::ALL {
            board_status.insert(
                *board,
                BoardStatus {
                    packet_count: 0,
                    last_seen_ms: None,
                    last_seen_model_ms: None,
                    last_seen_instant: None,
                    ema_gap_ms: None,
                    warned: false,
                },
            );
        }

        let condition_runtime = Arc::new(crate::alert_condition_runtime::Runtime::for_test());
        Arc::new(AppState {
            fill_recording: Default::default(),
            control_ingress: Arc::new(Default::default()),
            ring_buffer: Arc::new(Mutex::new(RingBuffer::new(128))),
            safety_tap: Default::default(),
            cmd_tx,
            ws_tx,
            warnings_tx: broadcast::channel(4).0,
            errors_tx: broadcast::channel(4).0,
            alert_ack_state: Arc::new(Mutex::new(AlertAckStateMsg::default())),
            alert_conditions: condition_runtime.clone(),
            alert_ack_tx: broadcast::channel(4).0,
            dashboard_reset_tx: broadcast::channel(4).0,
            db: Arc::new(Mutex::new(db)),
            db_path: Arc::new(Mutex::new("sqlite::memory:".to_string())),
            placeholder_db_path: condition_runtime.test_placeholder_path(),
            recording_store: Default::default(),
            db_queue_tx,
            db_write_runtime: tokio::runtime::Handle::current(),
            auth_db,
            state: Arc::new(Mutex::new(FlightState::Startup)),
            state_tx,
            gpio: crate::gpio::test_state_gpio(),
            board_status: Arc::new(Mutex::new(board_status)),
            board_status_tx,
            last_board_status_broadcast_ms: Arc::new(AtomicU64::new(0)),
            last_packet_rx_ms: Arc::new(AtomicU64::new(0)),
            umbilical_valve_states: Arc::new(Mutex::new(HashMap::new())),
            pending_umbilical_valve_states: Arc::new(Mutex::new(HashMap::new())),
            latest_ox_tank_pressure: Arc::new(Mutex::new(None)),
            gse: Arc::new(crate::gse::Owner::default()),
            phase_control_selected: Arc::new(AtomicBool::new(true)),
            phase_control_revision: Arc::new(AtomicU64::new(0)),
            phase_control_public: Arc::new(Mutex::new(None)),
            sequence_progress: Arc::new(crate::sequence_progress_service::Shared::new(
                rand::random::<u128>(),
            )),
            automatic_generation: Arc::new(AtomicU64::new(1)),
            operator_admission_barrier: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            operator_queue: Arc::new(crate::operator_queue::Control::default()),
            operator_dispatch_inflight: Arc::new(AtomicUsize::new(0)),
            manual_abort_intent: Arc::new(crate::manual_abort_intent::ManualAbortIntent::default()),
            abort_resend: Arc::new(crate::manual_abort_resend::AbortResend::default()),
            recovery_events: Arc::default(),
            deferred_abort: Arc::new(crate::deferred_abort::Inbox::default()),
            igniter_sense: Arc::new(Mutex::new(crate::igniter_sense::Tracker::default())),
            board_recovery: Arc::new(crate::board_recovery::Runtime::default()),
            board_abort: Arc::new(crate::board_abort::Runtime::default()),
            launch_dedup_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            board_abort_tx: broadcast::channel(16).0,
            plumbing_drive: Arc::new(crate::actuator_plumbing::Runtime::default()),
            latest_fill_mass_kg: Arc::new(Mutex::new(None)),
            loadcell_processing: Arc::new(crate::loadcell_zero::Service::default()),
            kg50_input_sync: Default::default(),
            board_config_sync: Default::default(),
            daq_dac: Default::default(),
            network_traffic: Arc::new(Mutex::new(crate::network_traffic::Sampler::default())),
            network_health: Arc::new(Mutex::new(crate::network_health::Tracker::default())),
            loadcell_calibration: Arc::new(Mutex::new(loadcell::load_or_default())),
            auto_zero: Default::default(),
            daq_log_session: Default::default(),
            shutdown_tx,
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            pending_db_writes: Arc::new(AtomicUsize::new(0)),
            ignition_observer: Arc::new(Default::default()),
            transport_tx_activity: Arc::new(Default::default()),
            radio_tx_activity: Arc::new(Default::default()),
            db_write_notify: Arc::new(Notify::new()),
            notifications: Arc::new(Mutex::new(Vec::new())),
            notifications_tx,
            next_notification_id: Arc::new(AtomicU64::new(0)),
            messages: Arc::new(Mutex::new(Vec::new())),
            messages_tx,
            next_message_id: Arc::new(AtomicU64::new(0)),
            action_policy: Arc::new(Mutex::new(crate::sequences::default_action_policy())),
            sequence_policy_state: Arc::new(Mutex::new(
                crate::sequences::SequencePolicyState::default(),
            )),
            action_policy_tx,
            fill_targets: Arc::new(Mutex::new(fill_targets::load_or_default())),
            fill_targets_tx,
            launch_history: Arc::new(Mutex::new(crate::launch_history::Store::ephemeral())),
            launch_clock: Arc::new(Mutex::new(LaunchClockMsg::idle())),
            launch_clock_tx,
            launch_sequence_command_pending: Arc::new(AtomicBool::new(false)),
            launch_mode_gate: Default::default(),
            launch_indicator_latched: Arc::new(AtomicBool::new(false)),
            abort_indicator_latched: Arc::new(AtomicBool::new(false)),
            fc_phase: Default::default(),
            fc_estimator: Default::default(),
            igt: Default::default(),
            proximity: Default::default(),
            recovery_search: Default::default(),
            hitl_button_interlock_enabled: Arc::new(AtomicBool::new(false)),
            hitl_launch_interlock_enabled: Arc::new(AtomicBool::new(false)),
            hitl_safety_interlocks: default_hitl_safety_interlocks(),
            hitl_physical_launch_uses_ground_station: Arc::new(AtomicBool::new(false)),
            recording_status: Arc::new(Mutex::new(RecordingStatusMsg::new(
                RecordingModeWire::Idle,
                None,
            ))),
            recording_status_tx,
            last_command_ms: Arc::new(Mutex::new(HashMap::new())),
            fill_sequence_continue_requests: Arc::new(AtomicU64::new(0)),
            sequence_access: Default::default(),
            panel_control: Default::default(),
            recent_telemetry_cache: Arc::new(Mutex::new(VecDeque::new())),
            latest_gps_fix_by_sender: Arc::new(Mutex::new(HashMap::new())),
            latest_gps_satellites_by_sender: Arc::new(Mutex::new(HashMap::new())),
            recent_alerts_cache: Arc::new(Mutex::new(VecDeque::new())),
            av_bay_comms_connected: Arc::new(AtomicBool::new(false)),
            fill_comms_connected: Arc::new(AtomicBool::new(false)),
            topology_router: Arc::new(OnceLock::new()),
            auth: Arc::new(AuthManager::new(PathBuf::from(
                "/tmp/groundstation-state-test-users.json",
            ))),
        })
    }

    fn control_state(policy: &ActionPolicyMsg, cmd: &str) -> Option<(bool, Option<bool>)> {
        policy
            .controls
            .iter()
            .find(|control| control.cmd == cmd)
            .map(|control| (control.enabled, control.actuated))
    }

    #[tokio::test]
    async fn simulator_mode_allows_manual_controls_but_keeps_launch_qualification() {
        crate::mode_suite!(Testing);
        let state = test_app_state().await;
        let mut policy = crate::sequences::default_action_policy();
        for control in &mut policy.controls {
            control.enabled = false;
        }
        state.set_action_policy(policy);

        assert!(crate::flight_sim::sim_mode_enabled());
        assert!(state.is_command_allowed(&TelemetryCommand::Dump));
        // Simulated manual controls must not bypass the shared launch gate.
        assert!(!state.is_command_allowed(&TelemetryCommand::Launch));
        assert!(state.is_command_allowed(&TelemetryCommand::ResetSim));
    }

    #[tokio::test]
    async fn unknown_supply_feedback_disables_toggles_and_preserves_close_policy() {
        let state = test_app_state().await;
        let mut original = crate::sequences::default_action_policy();
        for control in &mut original.controls {
            if matches!(control.cmd.as_str(), "Nitrogen" | "Nitrous") {
                control.enabled = true;
            }
        }
        state.set_action_policy(original);
        let policy = state.action_policy_snapshot();
        for (toggle, close) in [("Nitrogen", "NitrogenClose"), ("Nitrous", "NitrousClose")] {
            assert_eq!(control_state(&policy, toggle), Some((false, None)));
            assert!(control_state(&policy, close).is_some(), "missing {close}");
            assert_eq!(control_state(&policy, close).unwrap().1, None);
        }
    }

    #[tokio::test]
    async fn recording_is_not_an_action_policy_control() {
        let state = test_app_state().await;
        state.set_recording_status(RecordingStatusMsg::new(
            RecordingModeWire::Recording,
            Some("recording.db".to_string()),
        ));
        state.set_action_policy(crate::sequences::default_action_policy());
        let policy = state.action_policy_snapshot();
        for removed in [
            "StartWritingNow",
            "StartWritingLastTwoMinutes",
            "PauseWritingDb",
            "StopWritingDb",
        ] {
            assert_eq!(
                control_state(&policy, removed),
                None,
                "{removed} must not be offered"
            );
            assert!(
                serde_json::from_value::<TelemetryCommand>(serde_json::json!(removed)).is_err()
            );
        }
    }

    #[tokio::test]
    async fn acknowledge_alerts_updates_warning_and_error_ack_state() {
        let state = test_app_state().await;
        let mut ack_rx = state.alert_ack_tx.subscribe();

        let ack = state.acknowledge_alerts_through(1_000, 2_000);

        assert_eq!(ack.warning_ack_timestamp_ms, 1_000);
        assert_eq!(ack.error_ack_timestamp_ms, 2_000);
        assert_eq!(state.alert_ack_state_snapshot(), ack);

        let broadcast = ack_rx
            .recv()
            .await
            .expect("alert ack update should broadcast");
        assert_eq!(broadcast, ack);
    }

    #[tokio::test]
    async fn repeated_groundstation_flight_state_changes_emit_multiple_packets() {
        let state = test_app_state().await;
        let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let sent_clone = sent.clone();
        let router = Arc::new(Router::new(RouterConfig::new([])));
        crate::telemetry_task::refresh_host_network_time(
            &router,
            crate::telemetry_task::get_current_timestamp_ms(),
        );
        router.add_side_packed_with_options(
            "umbilical_comms",
            move |bytes| {
                sent_clone
                    .lock()
                    .expect("failed to lock sends")
                    .push(bytes.to_vec());
                Ok(())
            },
            RouterSideOptions {
                reliable_enabled: true,
                link_local_enabled: true,
                ..Default::default()
            },
        );
        state
            .topology_router
            .set(router)
            .expect("failed to set topology router");

        let sequence = [
            FlightState::Idle,
            FlightState::PreFill,
            FlightState::FillTest,
            FlightState::NitrogenFill,
            FlightState::FillTest,
            FlightState::PreFill,
            FlightState::Idle,
            FlightState::Startup,
            FlightState::Idle,
            FlightState::PreFill,
            FlightState::FillTest,
            FlightState::NitrogenFill,
            FlightState::FillTest,
            FlightState::PreFill,
            FlightState::Idle,
            FlightState::Startup,
        ];
        for state_code in sequence {
            state.queue_router_flight_state_update(state_code);
        }

        let sent = sent.lock().expect("failed to lock sends");
        let flight_state_packets = sent
            .iter()
            .filter_map(|wire| sedsnet::wire_format::unpack_packet(wire).ok())
            .filter(|pkt| pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .count();
        assert_eq!(flight_state_packets, sequence.len());
    }

    #[tokio::test]
    async fn repeated_groundstation_flight_state_changes_reach_remote_router_with_ack_path() {
        let state = test_app_state().await;
        let remote_states = Arc::new(Mutex::new(Vec::<u8>::new()));
        let remote_states_handler = remote_states.clone();
        let remote_deliveries = Arc::new(AtomicUsize::new(0));
        let remote_deliveries_handler = remote_deliveries.clone();

        let remote_router = Arc::new(sedsnet::router::Router::new(RouterConfig::new([
            EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("FLIGHT_STATE"),
                move |pkt: &Packet| {
                    let payload = pkt.payload();
                    if let Some(state_code) = payload.first().copied() {
                        remote_states_handler
                            .lock()
                            .expect("failed to lock remote states")
                            .push(state_code);
                        remote_deliveries_handler.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(())
                },
            ),
        ])));
        let gs_router = Arc::new(sedsnet::router::Router::new(RouterConfig::new([])));
        crate::telemetry_task::refresh_host_network_time(
            &gs_router,
            crate::telemetry_task::get_current_timestamp_ms(),
        );

        let gs_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
        let remote_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));

        let gs_side = {
            let gs_peer = gs_peer.clone();
            gs_router.add_side_packed_with_options(
                "umbilical_comms",
                move |bytes| {
                    let (peer, ingress) = gs_peer
                        .lock()
                        .expect("failed to lock gs peer")
                        .clone()
                        .expect("gs peer not initialized");
                    peer.rx_packed_from_side(bytes, ingress)
                },
                RouterSideOptions {
                    reliable_enabled: true,
                    link_local_enabled: true,
                    ..Default::default()
                },
            )
        };

        let remote_side = {
            let remote_peer = remote_peer.clone();
            remote_router.add_side_packed_with_options(
                "gs_link",
                move |bytes| {
                    let (peer, ingress) = remote_peer
                        .lock()
                        .expect("failed to lock remote peer")
                        .clone()
                        .expect("remote peer not initialized");
                    peer.rx_packed_from_side(bytes, ingress)
                },
                RouterSideOptions {
                    reliable_enabled: true,
                    link_local_enabled: true,
                    ..Default::default()
                },
            )
        };

        *gs_peer.lock().expect("failed to lock gs peer") =
            Some((remote_router.clone(), remote_side));
        *remote_peer.lock().expect("failed to lock remote peer") =
            Some((gs_router.clone(), gs_side));

        remote_router
            .announce_discovery()
            .expect("failed to queue remote discovery announce");
        remote_router
            .process_all_queues_with_timeout(0)
            .expect("failed to process remote discovery announce");

        state
            .topology_router
            .set(gs_router.clone())
            .expect("failed to set topology router");

        let sequence = [
            FlightState::Idle,
            FlightState::PreFill,
            FlightState::FillTest,
            FlightState::NitrogenFill,
            FlightState::FillTest,
            FlightState::PreFill,
            FlightState::Idle,
            FlightState::Startup,
            FlightState::Idle,
            FlightState::PreFill,
            FlightState::FillTest,
            FlightState::NitrogenFill,
            FlightState::FillTest,
            FlightState::PreFill,
            FlightState::Idle,
            FlightState::Startup,
        ];
        for state_code in sequence {
            state.queue_router_flight_state_update(state_code);
        }

        let states = remote_states.lock().expect("failed to lock remote states");
        // Fill sub-phases stay in the station: the network sees Fill (2).
        let expected = sequence
            .iter()
            .map(|state| state.network() as u8)
            .collect::<Vec<_>>();
        assert_eq!(states.as_slice(), expected.as_slice());
        assert_eq!(remote_deliveries.load(Ordering::Relaxed), sequence.len());
    }

    #[test]
    fn monotonic_update_preserves_tminus_until_tplus() {
        let current = launch_countdown_clock(10_000);

        assert_eq!(
            monotonic_launch_clock_update(&current, LaunchClockMsg::idle()),
            current
        );
        assert_eq!(
            monotonic_launch_clock_update(&current, launch_countdown_clock(15_000)),
            current
        );

        let t_plus = LaunchClockMsg {
            kind: LaunchClockKind::TPlus,
            anchor_timestamp_ms: Some(20_000),
            duration_ms: None,
        };

        assert_eq!(
            monotonic_launch_clock_update(&current, t_plus.clone()),
            t_plus
        );
    }

    #[test]
    fn monotonic_update_preserves_tplus_forever() {
        let current = LaunchClockMsg {
            kind: LaunchClockKind::TPlus,
            anchor_timestamp_ms: Some(20_000),
            duration_ms: None,
        };

        for requested in [
            LaunchClockMsg::idle(),
            launch_countdown_clock(30_000),
            LaunchClockMsg {
                kind: LaunchClockKind::TPlus,
                anchor_timestamp_ms: Some(30_000),
                duration_ms: None,
            },
        ] {
            assert_eq!(monotonic_launch_clock_update(&current, requested), current);
        }
    }
}

#[cfg(test)]
mod valve_source_clock_tests {
    use super::*;

    #[test]
    fn source_capture_backdates_model_and_monotonic_clocks_without_fallback() {
        let receipt = std::time::Instant::now();
        let sample =
            ConfirmedUmbilicalValveState::source_capture(false, receipt, Some(3000), 1500).unwrap();
        assert!(!sample.on);
        assert_eq!(sample.simulation_ms, Some(1500));
        assert_eq!(
            sample.received_at,
            receipt - std::time::Duration::from_millis(1500)
        );
        let unsynchronized =
            ConfirmedUmbilicalValveState::source_capture(true, receipt, None, 100).unwrap();
        assert_eq!(unsynchronized.simulation_ms, None);
        assert_eq!(
            unsynchronized.received_at,
            receipt - std::time::Duration::from_millis(100)
        );
        assert!(ConfirmedUmbilicalValveState::source_capture(true, receipt, Some(0), 1).is_none());
        assert!(
            ConfirmedUmbilicalValveState::source_capture(true, receipt, Some(6000), 5001).is_none()
        );
    }
}

#[cfg(test)]
mod capture_order_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn liveness_observations_keep_clock_domain_and_reject_backsteps() {
        let at = Instant::now();
        let mut status = BoardStatus {
            packet_count: 1,
            last_seen_ms: Some(100),
            last_seen_model_ms: Some(100),
            last_seen_instant: Some(at),
            ema_gap_ms: Some(20),
            warned: true,
        };
        assert!(!status.accepts_packet_at(at - Duration::from_millis(1), Some(200)));
        assert!(!status.accepts_packet_at(at + Duration::from_millis(1), Some(99)));
        assert!(!status.accepts_packet_at(at + Duration::from_millis(1), None));
        assert!(
            status.accepts_packet_at(at + Duration::from_millis(1), Some(100)),
            "a later real receipt in the same model tick remains valid liveness"
        );
        status.last_seen_model_ms = None;
        assert!(!status.accepts_packet_at(at + Duration::from_millis(1), Some(101)));
        assert!(status.accepts_packet_at(at + Duration::from_millis(1), None));
        status.packet_count = 0;
        assert!(
            status.accepts_packet_at(at + Duration::from_millis(1), Some(101)),
            "cached discovery is not an actual packet clock-domain anchor"
        );
    }

    #[test]
    fn pending_barrier_uses_source_capture_not_late_receipt() {
        let at = Instant::now();
        let pending = PendingUmbilicalValveState {
            target: true,
            set_at: at + Duration::from_millis(10),
            simulation_ms: None,
        };
        let old = ConfirmedUmbilicalValveState::source_capture(
            true,
            at + Duration::from_millis(20),
            None,
            15,
        )
        .unwrap();
        assert!(
            !old.after_pending(&pending, at + Duration::from_millis(20), None),
            "source captured atT5 cannot confirm targetT10 even when receiptT20 is later"
        );
        let fresh = ConfirmedUmbilicalValveState::source_capture(
            true,
            at + Duration::from_millis(30),
            None,
            5,
        )
        .unwrap();
        assert!(fresh.after_pending(&pending, at + Duration::from_millis(30), None));
        assert!(
            !fresh.after_pending(&pending, at + Duration::from_secs(6), None),
            "expired source capture is not a new confirmation"
        );
        assert!(!fresh.fresh_at(at, None), "future capture is fail-closed");
    }

    #[test]
    fn pending_barrier_rejects_model_domain_mismatch_equal_tick_and_backstep() {
        let at = Instant::now();
        let pending = PendingUmbilicalValveState {
            target: true,
            set_at: at,
            simulation_ms: Some(100),
        };
        let fresh = ConfirmedUmbilicalValveState::source_capture(
            true,
            at + Duration::from_millis(1),
            Some(101),
            0,
        )
        .unwrap();
        assert!(fresh.after_pending(&pending, at + Duration::from_millis(2), Some(102)));
        assert!(!fresh.after_pending(&pending, at + Duration::from_millis(2), Some(100)));
        assert!(!fresh.after_pending(&pending, at + Duration::from_millis(2), None));
        let equal = ConfirmedUmbilicalValveState {
            simulation_ms: Some(100),
            ..fresh
        };
        assert!(!equal.after_pending(&pending, at + Duration::from_millis(2), Some(102)));
        let wall = ConfirmedUmbilicalValveState {
            simulation_ms: None,
            ..fresh
        };
        assert!(!wall.after_pending(&pending, at + Duration::from_millis(2), None));
        let wall_pending = PendingUmbilicalValveState {
            simulation_ms: None,
            ..pending
        };
        assert!(!fresh.after_pending(&wall_pending, at + Duration::from_millis(2), Some(102)));
    }

    #[tokio::test]
    async fn replacement_target_cannot_be_reconciled_by_prior_confirmation() {
        let state = super::tests::test_app_state().await;
        state.set_pending_umbilical_valve_state(0, false);
        state.set_umbilical_valve_state(0, false);
        state.set_pending_umbilical_valve_state(0, false);
        assert!(!state.reconcile_pending_umbilical_valve_state(0, false, Duration::from_secs(2)));
        assert_eq!(state.get_pending_umbilical_valve_state(0), Some(false));
        assert_eq!(state.get_umbilical_valve_state(0), None);
        assert!(
            state.reconcile_pending_umbilical_valve_state(0, false, Duration::ZERO),
            "explicit original timeout semantics remain"
        );
        assert_eq!(state.get_pending_umbilical_valve_state(0), None);
        assert_eq!(state.get_umbilical_valve_state(0), None);
    }
}
