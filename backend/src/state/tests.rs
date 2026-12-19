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

mod flight_state_and_valves;
mod launch_clock_and_gse;
mod policy_and_flight_updates;
mod topology;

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
        resource_push: Default::default(),
        device_pairing: Default::default(),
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
        disconnection_notes_tx: broadcast::channel(4).0,
        alert_reviews_tx: broadcast::channel(4).0,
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
        ota_interlock: Arc::default(),
        launch_dedup_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        board_abort_tx: broadcast::channel(16).0,
        plumbing_drive: Arc::new(crate::actuator_plumbing::Runtime::default()),
        latest_fill_mass_kg: Arc::new(Mutex::new(None)),
        loadcell_processing: Arc::new(crate::loadcell_zero::Service::default()),
        kg50_input_sync: Default::default(),
        kg1000_input_sync: Default::default(),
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
        hitl_launch_watch: Default::default(),
        abort_indicator_latched: Arc::new(AtomicBool::new(false)),
        fc_phase: Default::default(),
        fc_estimator: Default::default(),
        igt: Default::default(),
        proximity: Default::default(),
        recovery_search: Default::default(),
        station_parameters: Default::default(),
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
