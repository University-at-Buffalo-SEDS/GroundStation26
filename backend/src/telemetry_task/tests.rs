use super::*;

use crate::auth::AuthManager;
use crate::fill_targets;
use crate::loadcell;
use crate::ring_buffer::RingBuffer;
use crate::sequences::default_action_policy;
use crate::telemetry_db::{LaunchClockMsg, RecordingModeWire};
use crate::types::Board;
use sqlx::SqlitePool;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Mutex, OnceLock};
use tokio::sync::{Notify, broadcast, mpsc};

mod board_lag_ingress;
mod dequeue_and_clock;
mod flight_commands;
mod flight_state_commands;
mod launch_core;
mod launch_gate;
mod pressure_power_ingress;
mod radio_worker;
mod rfboard_scheduler;
mod sensor_ingress;
mod shutdown_and_time;
mod status_ingress;
use launch_core::*;
use rfboard_scheduler::*;
use shutdown_and_time::*;

include!("igniter_sense_ingress_tests.rs");

async fn test_app_state(db_tx: mpsc::Sender<DbQueueItem>) -> Arc<AppState> {
    test_app_state_with_cmd_rx(db_tx).await.0
}

async fn test_app_state_with_cmd_rx(
    db_tx: mpsc::Sender<DbQueueItem>,
) -> (Arc<AppState>, mpsc::Receiver<TelemetryCommand>) {
    reset_parse_error_reports();
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("failed to open in-memory telemetry db");
    let auth_db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("failed to open in-memory auth db");
    let (cmd_tx, cmd_rx) = mpsc::channel(4);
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
            crate::state::BoardStatus {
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
    let state = Arc::new(AppState {
        resource_push: Default::default(),
        device_pairing: Default::default(),
        fill_recording: Default::default(),
        control_ingress: Arc::new(Default::default()),
        ring_buffer: Arc::new(crate::unpin::Mutex::new(RingBuffer::new(128))),
        safety_tap: Default::default(),
        cmd_tx,
        ws_tx,
        warnings_tx: broadcast::channel(4).0,
        errors_tx: broadcast::channel(4).0,
        alert_ack_state: Arc::new(crate::unpin::Mutex::new(
            crate::web::AlertAckStateMsg::default(),
        )),
        alert_conditions: condition_runtime.clone(),
        alert_ack_tx: broadcast::channel(4).0,
        disconnection_notes_tx: broadcast::channel(4).0,
        alert_reviews_tx: broadcast::channel(4).0,
        dashboard_reset_tx: broadcast::channel(4).0,
        db: Arc::new(crate::unpin::Mutex::new(db)),
        db_path: Arc::new(crate::unpin::Mutex::new("sqlite::memory:".to_string())),
        placeholder_db_path: condition_runtime.test_placeholder_path(),
        recording_store: Default::default(),
        db_queue_tx: db_tx,
        db_write_runtime: tokio::runtime::Handle::current(),
        auth_db,
        state: Arc::new(crate::unpin::Mutex::new(FlightState::Startup)),
        state_tx,
        gpio: crate::gpio::test_state_gpio(),
        board_status: Arc::new(crate::unpin::Mutex::new(board_status)),
        board_status_tx,
        last_board_status_broadcast_ms: Arc::new(AtomicU64::new(0)),
        last_packet_rx_ms: Arc::new(AtomicU64::new(0)),
        umbilical_valve_states: Arc::new(crate::unpin::Mutex::new(HashMap::new())),
        pending_umbilical_valve_states: Arc::new(crate::unpin::Mutex::new(HashMap::new())),
        latest_ox_tank_pressure: Arc::new(crate::unpin::Mutex::new(None)),
        gse: Arc::new(crate::gse::Owner::default()),
        phase_control_selected: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        phase_control_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        phase_control_public: Arc::new(crate::unpin::Mutex::new(None)),
        sequence_progress: Arc::new(crate::sequence_progress_service::Shared::new(
            rand::random::<u128>(),
        )),
        automatic_generation: Arc::new(AtomicU64::new(1)),
        operator_admission_barrier: Arc::new(AtomicU64::new(0)),
        operator_queue: Arc::new(crate::operator_queue::Control::default()),
        operator_dispatch_inflight: Arc::new(AtomicUsize::new(0)),
        manual_abort_intent: Arc::new(crate::manual_abort_intent::ManualAbortIntent::default()),
        abort_resend: Arc::new(crate::manual_abort_resend::AbortResend::default()),
        recovery_events: Arc::default(),
        deferred_abort: Arc::new(crate::deferred_abort::Inbox::default()),
        igniter_sense: Arc::new(crate::unpin::Mutex::new(
            crate::igniter_sense::Tracker::default(),
        )),
        board_recovery: Arc::new(crate::board_recovery::Runtime::default()),
        board_abort: Arc::new(crate::board_abort::Runtime::default()),
        ota_interlock: Arc::default(),
        launch_dedup_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        board_abort_tx: broadcast::channel(16).0,
        latest_fill_mass_kg: Arc::new(crate::unpin::Mutex::new(None)),
        loadcell_processing: Arc::new(crate::loadcell_zero::Service::default()),
        network_traffic: Arc::new(crate::unpin::Mutex::new(
            crate::network_traffic::Sampler::default(),
        )),
        network_health: Arc::new(crate::unpin::Mutex::new(
            crate::network_health::Tracker::default(),
        )),
        loadcell_calibration: Arc::new(crate::unpin::Mutex::new(loadcell::load_or_default())),
        auto_zero: Default::default(),
        daq_log_session: Default::default(),
        shutdown_tx,
        shutdown_requested: Arc::new(AtomicBool::new(false)),
        pending_db_writes: Arc::new(AtomicUsize::new(0)),
        ignition_observer: Arc::new(Default::default()),
        transport_tx_activity: Arc::new(Default::default()),
        radio_tx_activity: Arc::new(Default::default()),
        db_write_notify: Arc::new(Notify::new()),
        notifications: Arc::new(crate::unpin::Mutex::new(Vec::new())),
        notifications_tx,
        next_notification_id: Arc::new(AtomicU64::new(0)),
        messages: Arc::new(crate::unpin::Mutex::new(Vec::new())),
        messages_tx,
        next_message_id: Arc::new(AtomicU64::new(0)),
        action_policy: Arc::new(crate::unpin::Mutex::new(default_action_policy())),
        sequence_policy_state: Arc::new(crate::unpin::Mutex::new(
            crate::sequences::SequencePolicyState::default(),
        )),
        action_policy_tx,
        fill_targets: Arc::new(crate::unpin::Mutex::new(fill_targets::load_or_default())),
        fill_targets_tx,
        plumbing_drive: Arc::new(crate::actuator_plumbing::Runtime::default()),
        launch_history: Arc::new(crate::unpin::Mutex::new(
            crate::launch_history::Store::ephemeral(),
        )),
        launch_clock: Arc::new(crate::unpin::Mutex::new(LaunchClockMsg::idle())),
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
        hitl_safety_interlocks: crate::state::default_hitl_safety_interlocks(),
        hitl_physical_launch_uses_ground_station: Arc::new(AtomicBool::new(false)),
        recording_status: Arc::new(crate::unpin::Mutex::new(RecordingStatusMsg::new(
            RecordingModeWire::Idle,
            None,
        ))),
        recording_status_tx,
        last_command_ms: Arc::new(crate::unpin::Mutex::new(HashMap::new())),
        fill_sequence_continue_requests: Arc::new(AtomicU64::new(0)),
        sequence_access: Default::default(),
        panel_control: Default::default(),
        recent_telemetry_cache: Arc::new(crate::unpin::Mutex::new(VecDeque::new())),
        latest_gps_fix_by_sender: Arc::new(crate::unpin::Mutex::new(HashMap::new())),
        latest_gps_satellites_by_sender: Arc::new(crate::unpin::Mutex::new(HashMap::new())),
        recent_alerts_cache: Arc::new(crate::unpin::Mutex::new(VecDeque::new())),
        av_bay_comms_connected: Arc::new(AtomicBool::new(false)),
        fill_comms_connected: Arc::new(AtomicBool::new(false)),
        topology_router: Arc::new(OnceLock::new()),
        kg50_input_sync: Default::default(),
        kg1000_input_sync: Default::default(),
        board_config_sync: Default::default(),
        daq_dac: Default::default(),
        auth: Arc::new(AuthManager::new(PathBuf::from(
            "/tmp/groundstation-test-users.json",
        ))),
    });

    (state, cmd_rx)
}

fn f32_payload(values: &[f32]) -> Arc<[u8]> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect::<Vec<_>>()
        .into()
}

mod long_capture_owner_tests {
    include!("loadcell_owner_capture_tests.rs");
}

#[cfg(feature = "firmware_sim")]
mod zero_ingress {
    include!("loadcell_zero_ingress_tests.rs");
}

mod fc_command_launch_ingress {
    use super::*;
    include!("fc_command_launch_diagnostic.rs");
}
mod launch_preflight {
    use super::*;
    include!("launch_preflight_tests.rs");
}
mod launch_admission_latency {
    use super::*;
    include!("launch_admission_latency_tests.rs");
}
mod launch_retry_controls {
    use super::*;
    include!("launch_retry_controls.rs");
}
mod recording_diagnostic_capture {
    use super::*;
    include!("recording_diagnostic_tests.rs");
}
mod safety_declaration_alerts {
    use super::*;
    include!("safety_declaration_tests.rs");
}

mod igt_ingress_tests {
    use super::*;
    use crate::station_mode::Mode;

    #[tokio::test]
    async fn sim_samples_are_recorded_raw_and_never_feed_the_real_series() {
        let _mode = crate::runtime_mode::test_support::thread_mode(Mode::IntegratedGroundTest);
        let (db_tx, mut db_rx) = mpsc::channel(8);
        let state = test_app_state(db_tx.clone()).await;
        let db_overflow = test_db_overflow();
        let sample = [1.0_f32, 12.5, 0.1, 0.2, 9.8, 1.0, 2.0, 3.0];
        let pkt = Packet::new(
            crate::telemetry_schema::data_type("SIM_SAMPLE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            Board::FlightComputer.sender_id(),
            234_567,
            f32_payload(&sample),
        )
        .expect("failed to build SIM_SAMPLE packet");
        let rows = handle_packet(&state, &db_tx, &db_overflow, pkt).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data_type, "SIM_IMU_DATA");
        assert_eq!(
            rows[0].values,
            [0.1, 0.2, 9.8, 1.0, 2.0, 3.0].map(Some).to_vec()
        );
        assert!(rows.iter().all(|row| !matches!(
            row.data_type.as_str(),
            "IMU_DATA"
                | "ACCEL_DATA"
                | "GYRO_DATA"
                | "BAROMETER_DATA"
                | "GPS_DATA"
                | "ASCENT_STATE"
                | "DESCENT_STATE"
        )));
        match db_rx
            .recv()
            .await
            .expect("SIM_SAMPLE should queue a DB write")
        {
            DbQueueItem::Write(DbWrite::Telemetry {
                data_type,
                values_json,
                ..
            }) => {
                assert_eq!(data_type, "SIM_SAMPLE");
                let values: Vec<f32> =
                    serde_json::from_str(values_json.as_deref().unwrap()).unwrap();
                assert_eq!(values, sample.to_vec());
            }
            other => panic!("unexpected DB item for SIM_SAMPLE: {other:?}"),
        }
        assert!(
            db_rx.try_recv().is_err(),
            "no real-series rows are recorded"
        );
    }

    #[tokio::test]
    async fn an_fc_ground_test_change_is_recorded_as_a_gs_igt_row() {
        let _mode = crate::runtime_mode::test_support::thread_mode(Mode::IntegratedGroundTest);
        let (db_tx, mut db_rx) = mpsc::channel(8);
        let state = test_app_state(db_tx).await;
        let mut words = [0u32; 24];
        words[0] = 1;
        words[4] = 1000;
        words[14] = (crate::igt::TAG << 16) | ((2 | 1 << 3) << 4);
        crate::igt::observe_health(&state, &words);
        let row = loop {
            match db_rx.recv().await.expect("a GS_IGT row") {
                DbQueueItem::Write(DbWrite::Telemetry {
                    data_type,
                    payload_json,
                    ..
                }) if data_type == "GS_IGT" => {
                    break payload_json;
                }
                _ => {}
            }
        };
        let status: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert_eq!(status["fc_mode"], "ready");
        assert_eq!(status["supported"], true);
        // The same report again changes nothing and records nothing.
        crate::igt::observe_health(&state, &words);
        assert!(!std::iter::from_fn(|| db_rx.try_recv().ok()).any(|item| matches!(
            item,
            DbQueueItem::Write(DbWrite::Telemetry { ref data_type, .. }) if data_type == "GS_IGT"
        )));
    }
}
