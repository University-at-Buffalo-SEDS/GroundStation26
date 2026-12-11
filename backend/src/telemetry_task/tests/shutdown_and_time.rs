//! Shutdown receipts, network time refresh, time-sync defaults and command logging.

use super::*;

/// The router worker read the host clock, then waited 1.5 s (a lock, a
/// busy radio write, a stalled host) before applying it: the reading is
/// applied for the instant it was taken. Applied as "now" it was 1.5 s
/// behind the network clock and, steps being allowed before Armed,
/// stepped it back (a new epoch) and forward again on the next refresh.
#[test]
fn a_refresh_that_waited_never_steps_the_station_network_clock() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let clock = Arc::new(AtomicU64::new(1_000_000));
    let input = clock.clone();
    let router = Router::new_with_clock(
        sedsnet::router::RouterConfig::new([])
            .with_sender("STATION")
            .with_timesync(sedsnet::timesync::TimeSyncConfig {
                role: sedsnet::timesync::TimeSyncRole::Source,
                priority: 50,
                ..Default::default()
            }),
        Box::new(move || input.load(Ordering::SeqCst)),
    );
    let host_ns = 1_800_000_000_000i64 * 1_000_000;
    refresh_station_network_time_sampled(&router, host_ns, router.clock_now_ns());
    let steps = router.timesync_status().unwrap().steps;
    let epoch = router.network_time_epoch();
    for wait_ms in [1_500u64, 7_600, 250] {
        clock.fetch_add(1_000, Ordering::SeqCst);
        let sampled = router.clock_now_ns();
        let host = host_ns + (clock.load(Ordering::SeqCst) as i64 - 1_000_000) * 1_000_000;
        clock.fetch_add(wait_ms, Ordering::SeqCst);
        refresh_station_network_time_sampled(&router, host, sampled);
        let now = router.network_time_ms().unwrap() as i64;
        let expected = (host + wait_ms as i64 * 1_000_000) / 1_000_000;
        assert!(
            (now - expected).abs() <= 2,
            "{wait_ms} ms wait: {now} vs {expected}"
        );
    }
    assert_eq!(router.timesync_status().unwrap().steps, steps, "no step");
    assert_eq!(router.network_time_epoch(), epoch);
}
#[tokio::test]
async fn shutdown_receipt_normal_drain_is_clean_with_retained_db_senders() {
    let (db_tx, db_rx) = mpsc::channel(8);
    let retained_sender = db_tx.clone();
    let (state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let worker = tokio::spawn(telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        cmd_rx,
        db_rx,
        state.shutdown_subscribe(),
    ));
    tokio::task::yield_now().await;
    state.request_shutdown();
    let result = tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("healthy shutdown was blocked by retained sender")
        .expect("outer telemetry task failed");
    assert!(
        result.ingress_quiesced,
        "actual inner worker drain was not clean"
    );
    drop(retained_sender);
}
#[tokio::test]
async fn shutdown_receipt_propagates_actual_router_worker_panic() {
    let (db_tx, db_rx) = mpsc::channel(8);
    let (state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let entered = Arc::new(AtomicBool::new(false));
    let observed = entered.clone();
    router.add_side_packed("shutdown_panic_fixture", move |_bytes| {
        observed.store(true, Ordering::Release);
        panic!("injected actual router worker panic");
    });
    router.poll_discovery().unwrap();
    let worker = tokio::spawn(telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        cmd_rx,
        db_rx,
        state.shutdown_subscribe(),
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while !entered.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("actual router worker did not enter injected side");
    state.request_shutdown();
    let result = tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("panicked router worker did not join")
        .expect("outer telemetry worker must preserve inner failure outcome");
    assert!(
        !result.ingress_quiesced,
        "outer task Ok hid actual inner panic"
    );
}
#[tokio::test]
async fn shutdown_receipt_timeout_keeps_late_abort_observation_live() {
    struct Release(Arc<(Mutex<bool>, std::sync::Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }
    let (db_tx, db_rx) = mpsc::channel(8);
    let (state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let entered = Arc::new(AtomicBool::new(false));
    let observed = entered.clone();
    let release = Release(Arc::new((Mutex::new(false), std::sync::Condvar::new())));
    let parked = release.0.clone();
    let source = state.clone();
    router.add_side_packed("shutdown_timeout_fixture", move |_bytes| {
        observed.store(true, Ordering::Release);
        let (lock, wake) = &*parked;
        let mut ready = lock.lock().unwrap();
        while !*ready {
            ready = wake.wait(ready).unwrap();
        }
        drop(ready);
        source
            .board_abort
            .observe_abort(Board::DaqBoard, std::time::Instant::now(), 123456);
        Ok(())
    });
    router.poll_discovery().unwrap();
    let worker = tokio::spawn(telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        cmd_rx,
        db_rx,
        state.shutdown_subscribe(),
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while !entered.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("actual router worker did not enter blocked side");
    state.request_shutdown();
    let result = tokio::time::timeout(Duration::from_secs(12), worker)
        .await
        .expect("actual worker timeout did not propagate")
        .expect("outer telemetry worker must return its inner timeout outcome");
    assert!(
        !result.ingress_quiesced,
        "actual inner timeout became a clean receipt"
    );
    drop(release);
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.board_abort.masks().0 & (1 << 6) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("late Abort was discarded after ambiguous producer shutdown");
}
#[tokio::test]
async fn shutdown_receipt_real_receiver_and_owned_writer_clean_restart() {
    let path =
        std::env::temp_dir().join(format!("gs-actual-clean-{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&path).unwrap();
    let directory = path.join("history");
    // Start from an explicitly checked Clean fixture, not an unprovable
    // missing directory. Production first-install absence remains Unknown7.
    let mut checked =
        crate::board_abort_history::Store::provision(&directory, [43; 16], 0x7f).unwrap();
    checked.begin_session(0x7f).unwrap();
    checked
        .seal_clean(
            crate::board_abort_history::QuiescenceReceipt::checked(0, true, true, true).unwrap(),
        )
        .unwrap();
    drop(checked);
    let changed = Arc::new(Notify::new());
    let (restored, publisher, owner) =
        crate::board_abort_history_writer::Owner::open(&directory, [43; 16], changed.clone())
            .unwrap();
    let (db_tx, db_rx) = mpsc::channel(8);
    let (mut state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;
    Arc::get_mut(&mut state)
        .expect("fixture unexpectedly shared before producers")
        .board_abort = Arc::new(crate::board_abort::Runtime::restored(
        restored, publisher, changed,
    ));
    state.board_abort.publish_initial_history();
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let worker = tokio::spawn(telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        cmd_rx,
        db_rx,
        state.shutdown_subscribe(),
    ));
    tokio::task::yield_now().await;
    state.request_shutdown();
    assert!(crate::board_recovery::seal_shutdown_and_take_owner(&state).is_none());
    assert!(crate::board_recovery::shutdown_clean_eligible(&state));
    let outcome = tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.ingress_quiesced);
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
    let snapshot = state.board_abort.freeze_history_after_quiescence();
    tokio::task::spawn_blocking(move || owner.finish(snapshot, true))
        .await
        .unwrap()
        .unwrap();
    let changed = Arc::new(Notify::new());
    let (restored, _, owner) =
        crate::board_abort_history_writer::Owner::open(&directory, [43; 16], changed).unwrap();
    assert!(!restored.previous_session_unclean);
    assert_eq!(
        restored.snapshot.unknown, 0,
        "clean normal restart made optional boards mandatory"
    );
    owner.finish(restored.snapshot, false).unwrap();
    std::fs::remove_dir_all(path).unwrap();
}
pub(super) fn timesync_env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}
#[test]
fn timesync_defaults_on_without_testing_feature() {
    crate::mode_suite!(Normal, Hitl, TestFire);
    let _guard = timesync_env_lock().lock().unwrap();
    unsafe {
        std::env::remove_var("GROUNDSTATION_TIMESYNC");
    }
    assert!(timesync_enabled());
}
#[test]
fn timesync_env_can_still_enable_it() {
    let _guard = timesync_env_lock().lock().unwrap();
    unsafe {
        std::env::set_var("GROUNDSTATION_TIMESYNC", "1");
    }
    assert!(timesync_enabled());
    unsafe {
        std::env::remove_var("GROUNDSTATION_TIMESYNC");
    }
}
pub(super) fn test_db_overflow() -> DbOverflow {
    DbOverflow
}
#[test]
fn parse_error_filter_skips_protocol_packets() {
    assert!(!should_report_parse_error("DISCOVERY_ANNOUNCE"));
    assert!(!should_report_parse_error("DISCOVERY_TIMESYNC_SOURCES"));
    assert!(!should_report_parse_error("TIME_SYNC_ANNOUNCE"));
    assert!(!should_report_parse_error("TIME_SYNC_REQUEST"));
    assert!(!should_report_parse_error("TIME_SYNC_RESPONSE"));
    assert!(!should_report_parse_error("VALVE_COMMAND"));
    assert!(!should_report_parse_error("FLIGHT_COMMAND"));
    assert!(!should_report_parse_error("ACTUATOR_COMMAND"));
    assert!(!should_report_parse_error("ABORT"));
    assert!(should_report_parse_error("KG1000"));
}
#[test]
fn radio_command_log_line_detects_command_packets() {
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("VALVE_COMMAND"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([1_u8]),
    )
    .expect("failed to build valve command packet");
    let wire = serialize::pack_packet(&pkt);
    let msg = radio_command_log_line("radio TX sent", "rocket_comms", &wire)
        .expect("command packet should emit message");
    assert!(msg.contains("rocket_comms: radio TX sent VALVE_COMMAND"));

    let telemetry_pkt = Packet::new(
        crate::telemetry_schema::data_type("KG1000"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        123,
        f32_payload(&[1.0]),
    )
    .expect("failed to build kg1000 packet");
    let telemetry_wire = serialize::pack_packet(&telemetry_pkt);
    assert!(radio_command_log_line("radio TX sent", "rocket_comms", &telemetry_wire).is_none());
}
#[test]
fn flight_command_discriminants_match_current_layout() {
    assert_eq!(FlightComputerCommands::Postinit as u8, 0);
    assert_eq!(FlightComputerCommands::Launch as u8, 1);
    // 2..11, 14..16 and 23..28 are retired and never reused.
    assert_eq!(FlightComputerCommands::DeployParachute as u8, 12);
    assert_eq!(FlightComputerCommands::ExpandParachute as u8, 13);
    assert_eq!(FlightComputerCommands::ReinitSensors as u8, 17);
    assert_eq!(FlightComputerCommands::ReinitBarometer as u8, 18);
    assert_eq!(FlightComputerCommands::ReinitIMU as u8, 19);
    assert_eq!(FlightComputerCommands::DisableIMU as u8, 20);
    assert_eq!(FlightComputerCommands::AdvanceFlightState as u8, 21);
    assert_eq!(FlightComputerCommands::RewindFlightState as u8, 22);
    assert_eq!(FlightComputerCommands::IgtEnter as u8, 29);
    assert_eq!(FlightComputerCommands::FcSdRetry as u8, 33);
    assert_eq!(FlightComputerCommands::KalmanStop as u8, 34);
    assert_eq!(FlightComputerCommands::KalmanReset as u8, 35);
    assert_eq!(FlightComputerCommands::KalmanStart as u8, 36);
}
#[tokio::test]
async fn postinit_command_routes_flight_command_zero() {
    crate::mode_suite!(Normal, Hitl, TestFire);
    let (db_tx, db_rx) = mpsc::channel(8);
    let (state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;

    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let (radio_tx, mut radio_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    router.add_side_packed("rocket_comms", move |bytes| {
        radio_tx
            .send(bytes.to_vec())
            .map_err(|_| sedsnet::TelemetryError::HandlerError("radio tx closed"))
    });

    let shutdown_rx = state.shutdown_subscribe();
    let telemetry = tokio::spawn(telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        cmd_rx,
        db_rx,
        shutdown_rx,
    ));

    state
        .cmd_tx
        .send(TelemetryCommand::Postinit)
        .await
        .expect("failed to send postinit command");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let Some(wire) = radio_rx.recv().await else {
                panic!("flight command tx channel closed");
            };
            let pkt = serialize::unpack_packet(&wire)
                .expect("failed to deserialize flight command packet");
            if pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
                assert_eq!(pkt.payload(), &[FlightComputerCommands::Postinit as u8]);
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for postinit flight-command packet");

    state.request_shutdown();
    telemetry.await.expect("telemetry task join failed");
}
