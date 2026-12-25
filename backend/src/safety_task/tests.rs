use super::*;

fn f32_packet(data_type: &str, sender: &str, values: &[f32]) -> sedsnet::packet::Packet {
    let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type(data_type),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        sender,
        get_current_timestamp_ms(),
        Arc::<[u8]>::from(bytes),
    )
    .unwrap()
}

/// In-flight control is the FC's: the vehicle's flight sensors are checked
/// on the pad only, and the accelerometer never. The FC's X axis is
/// vertical, so 1 g at rest used to trip "Acceleration X exceeded".
#[tokio::test]
async fn flight_sensors_warn_on_the_pad_only_and_the_accelerometer_never() {
    let state = crate::state::tests::test_app_state().await;
    let run = |pkt: sedsnet::packet::Packet, on_pad: bool| {
        let mut warnings = HashSet::new();
        value_range_warnings(&state, &pkt, on_pad, &mut warnings);
        warnings
    };
    for on_pad in [true, false] {
        assert!(run(f32_packet("ACCEL_DATA", "FC", &[9.81, 0.0, 0.0]), on_pad).is_empty());
        assert!(
            run(
                f32_packet("ACCEL_DATA", "FC", &[300.0, -50.0, 500.0]),
                on_pad
            )
            .is_empty()
        );
        assert!(
            run(
                f32_packet("IMU_DATA", "FC", &[9.81, 3.0, 3.0, 0.0, 0.0, 0.0]),
                on_pad
            )
            .is_empty()
        );
    }
    let faults: [(&str, &str, &[f32], &'static str); 6] = [
        (
            "GYRO_DATA",
            "FC",
            &[90.0, 0.0, 0.0],
            "Critical: Gyro X threshold exceeded!",
        ),
        (
            "IMU_DATA",
            "FC",
            &[9.81, 0.0, 0.0, 0.0, 0.0, 900.0],
            "Critical: Gyro Z threshold exceeded!",
        ),
        (
            "BAROMETER_DATA",
            "FC",
            &[0.0, 20_000.0, 20.0],
            "Critical: Barometer pressure threshold exceeded!",
        ),
        ("GPS_DATA", "RF", &[0.0, -102.0, 0.0], GPS_LATITUDE_WARNING),
        (
            "ASCENT_STATE",
            "FC",
            &[f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0],
            "Critical: Kalman filter state out of range!",
        ),
        (
            "DESCENT_STATE",
            "FC",
            &[9_000.0, 0.0, 0.0, 0.0],
            "Critical: Kalman filter state out of range!",
        ),
    ];
    for (data_type, sender, values, warning) in faults {
        // HITL bench positions are not checked against the launch site.
        if data_type != "GPS_DATA" || !crate::runtime_mode::is_hitl() {
            assert_eq!(
                run(f32_packet(data_type, sender, values), true),
                HashSet::from([warning])
            );
        }
        assert!(
            run(f32_packet(data_type, sender, values), false).is_empty(),
            "{data_type}"
        );
    }
}

/// The pad GPS box follows the configured launch site; with none it is the
/// compiled (Texas) site's box. No fix is not out of bounds.
#[tokio::test]
async fn gps_pad_bounds_follow_the_configured_launch_site() {
    if crate::runtime_mode::is_hitl() {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    let run = |lat: f32, lon: f32| {
        let mut warnings = HashSet::new();
        value_range_warnings(
            &state,
            &f32_packet("GPS_DATA", "RF", &[lat, lon, 200.0]),
            true,
            &mut warnings,
        );
        warnings
    };
    let both = HashSet::from([GPS_LATITUDE_WARNING, GPS_LONGITUDE_WARNING]);
    let (furnas_lat, furnas_lon) = (43.001_925_5_f32, -78.787_068_4_f32);
    let (texas_lat, texas_lon) = (31.758_f32, -102.046_f32);

    // No site configured: the compiled default's box (the constants).
    crate::launch_site::set_configured_for_test(&state, None);
    assert!(run(texas_lat, texas_lon).is_empty());
    assert_eq!(run(furnas_lat, furnas_lon), both);
    assert_eq!(
        gps_pad_bounds(None),
        [25.0, 36.5, -106.5, -93.5],
        "the Texas box is unchanged"
    );
    assert_eq!(
        gps_pad_bounds(Some(crate::launch_site::COMPILED_DEFAULT)),
        gps_pad_bounds(None)
    );
    // No fix: (0, 0), non-finite, or an undecodable payload.
    assert!(run(0.0, 0.0).is_empty());
    assert!(run(f32::NAN, texas_lon).is_empty());
    assert!(run(texas_lat, f32::INFINITY).is_empty());

    // Furnas Hall configured (the testing station).
    crate::launch_site::set_configured_for_test(
        &state,
        Some(crate::launch_site::Site {
            lat_deg: 43.0019255,
            lon_deg: -78.7870684,
            alt_msl_m: 180.0,
        }),
    );
    assert!(run(furnas_lat, furnas_lon).is_empty());
    assert_eq!(run(texas_lat, texas_lon), both);
    assert_eq!(
        run(furnas_lat, texas_lon),
        HashSet::from([GPS_LONGITUDE_WARNING])
    );
    assert!(run(0.0, 0.0).is_empty());
    // Off the pad nothing is checked.
    let mut warnings = HashSet::new();
    value_range_warnings(
        &state,
        &f32_packet("GPS_DATA", "RF", &[texas_lat, texas_lon, 0.0]),
        false,
        &mut warnings,
    );
    assert!(warnings.is_empty());

    // A site beside the antimeridian keeps a fix across it in bounds.
    let fiji = Some(crate::launch_site::Site {
        lat_deg: -17.0,
        lon_deg: 178.0,
        alt_msl_m: 0.0,
    });
    let mut warnings = HashSet::new();
    check_gps_pad_bounds(fiji, -17.0, -179.5, &mut warnings);
    assert!(warnings.is_empty());
}

/// PB/VB battery, battery current and tank pressure ride the vehicle:
/// checked on the pad, silent from Launch on. The GB's current stays.
#[tokio::test]
async fn vehicle_health_warns_on_the_pad_only() {
    let state = crate::state::tests::test_app_state().await;
    let run = |pkt: sedsnet::packet::Packet, on_pad: bool| {
        let mut warnings = HashSet::new();
        value_range_warnings(&state, &pkt, on_pad, &mut warnings);
        warnings
    };
    let pb_low = || f32_packet("BATTERY_VOLTAGE", "PB", &[5.6]);
    assert_eq!(
        run(pb_low(), true),
        HashSet::from(["Critical: PB battery voltage out of range!"])
    );
    assert!(run(pb_low(), false).is_empty());
    // A full 4S pack (16.8 V) is in range: the maximum is 16.85 V.
    assert!(run(f32_packet("BATTERY_VOLTAGE", "VB", &[16.8]), true).is_empty());
    assert!(!battery_voltage_out_of_range("VB", 16.85));
    assert!(battery_voltage_out_of_range("VB", 16.9));
    let vb_amps = || f32_packet("BATTERY_CURRENT", "VB", &[60.0]);
    assert_eq!(
        run(vb_amps(), true),
        HashSet::from([BATTERY_CURRENT_WARNING])
    );
    assert!(run(vb_amps(), false).is_empty());
    assert_eq!(
        run(f32_packet("BATTERY_CURRENT", "GB", &[60.0]), false),
        HashSet::from([BATTERY_CURRENT_WARNING])
    );
    let tank = || f32_packet("OX_TANK_PRESSURE", "VB", &[3_500.0]);
    assert_eq!(
        run(tank(), true),
        HashSet::from(["Critical: Ox tank pressure out of range!"])
    );
    assert!(run(tank(), false).is_empty());
}

#[test]
fn vehicle_checks_stop_at_launch() {
    use FlightState as S;
    let pad = [
        S::Startup,
        S::Idle,
        S::PreFill,
        S::FillTest,
        S::NitrogenFill,
        S::NitrousFill,
        S::Armed,
        S::Aborted,
    ];
    let flight = [
        S::Launch,
        S::Ascent,
        S::Coast,
        S::Apogee,
        S::Descent,
        S::Reefing,
        S::InFlight,
        S::Landed,
        S::Recovery,
    ];
    for s in pad {
        assert!(vehicle_checks_on_pad(s, false), "{s:?}");
        // An Abort while the station still shows Launch, or a restart in
        // flight, keeps the checks off until the launch lock is released.
        assert!(!vehicle_checks_on_pad(s, true), "{s:?}");
    }
    for s in flight {
        assert!(!vehicle_checks_on_pad(s, false), "{s:?}");
        assert!(!vehicle_checks_on_pad(s, true), "{s:?}");
    }
}

/// The gate's launch evidence is the recorded Launch attempt, which an
/// Abort does not clear.
#[tokio::test]
async fn a_recorded_launch_attempt_keeps_the_vehicle_checks_off_through_an_abort() {
    let state = crate::state::tests::test_app_state().await;
    let attempted = || state.launch_history.lock().unwrap().launch_locked();
    assert!(vehicle_checks_on_pad(FlightState::Aborted, attempted()));
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    assert!(!vehicle_checks_on_pad(FlightState::Aborted, attempted()));
}

/// A Launch save holds the record's lock across its disk write: the safety
/// loop keeps its last answer instead of waiting for it.
#[tokio::test]
async fn the_launch_attempt_check_never_waits_for_a_busy_record() {
    let state = crate::state::tests::test_app_state().await;
    assert!(!launch_attempted_now(&state, true));
    let held = state.launch_history.lock().unwrap();
    assert!(launch_attempted_now(&state, true));
    assert!(!launch_attempted_now(&state, false));
    drop(held);
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    assert!(launch_attempted_now(&state, false));
}

/// The ingest drains the ring continuously: a packet it already took (a PB
/// pack reading below range) must still reach the next safety cycle, once.
#[tokio::test]
async fn a_cycle_checks_the_packets_the_ingest_already_took() {
    let state = crate::state::tests::test_app_state().await;
    let now = get_current_timestamp_ms();
    let packet = |sender: &str, volts: f32| crate::ring_buffer::ReceivedPacket::Telemetry {
        packet: sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender,
            now,
            Arc::<[u8]>::from(volts.to_le_bytes().to_vec()),
        )
        .unwrap(),
        ingress_generation: 0,
    };
    state.ring_buffer.lock().unwrap().push(packet("PB", 5.6));
    state.ring_buffer.lock().unwrap().push(packet("GB", 12.4));
    // the ingest takes the first one before the safety cycle runs
    let taken = state.ring_buffer.lock().unwrap().pop_oldest().unwrap();
    state.safety_tap.lock().unwrap().record(&taken);
    let senders = |packets: Vec<sedsnet::packet::Packet>| {
        packets
            .iter()
            .map(|p| p.sender().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(senders(cycle_packets(&state)), ["PB", "GB"]);
    let volts = state.safety_tap.lock().unwrap().take();
    assert!(volts.is_empty(), "the tap is drained by the cycle");
    assert!(battery_voltage_out_of_range("PB", 5.6));
    assert_eq!(
        battery_voltage_warning("PB"),
        "Critical: PB battery voltage out of range!"
    );
    assert_eq!(
        battery_voltage_warning("VB"),
        "Critical: VB battery voltage out of range!"
    );
    // the still-queued packet is seen again once the ingest takes it; nothing else repeats
    let taken = state.ring_buffer.lock().unwrap().pop_oldest().unwrap();
    state.safety_tap.lock().unwrap().record(&taken);
    assert_eq!(senders(cycle_packets(&state)), ["GB"]);
    assert!(cycle_packets(&state).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_safety_task_cancels_unclassified_faults_and_startup_liveness() {
    crate::mode_suite!(Normal, Testing);
    const CHILD: &str = "GS_ACTUAL_LIVENESS_POLICY_CHILD";
    const NAME: &str =
        "safety_task::tests::actual_safety_task_cancels_unclassified_faults_and_startup_liveness";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_MODE", "0")
            .env("GS_RRLS_ROLE", "primary")
            .env_remove("GS_SIM_CLOCK_FILE")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    assert!(!crate::flight_sim::sim_mode_enabled());
    assert_eq!(crate::simulation_clock_ms(), None);
    // Disconnect aborts arm from the Idle mission phase; a state that
    // returns to Startup between selection and claim still cancels.
    for (stage, generic, transition_startup, expect_abort) in [
        (FlightState::Idle, false, false, true),
        (FlightState::PreFill, false, false, true),
        // The Actuator Board is already 13 s silent when another board's
        // GENERIC_ERROR arrives in the same cycle: the lost-board abort wins
        // (msg235 question 24, to-do 383).
        (FlightState::Idle, true, false, true),
        (FlightState::PreFill, false, true, false),
        (FlightState::PreFill, true, true, false),
    ] {
        actual_safety_scene(stage, generic, transition_startup, expect_abort, false).await;
    }
    // An offline board can take every other packet with it: the Gateway
    // Board carries the whole umbilical and the radio may be silent too.
    // With nothing received this cycle the liveness abort must still go out.
    actual_safety_scene(FlightState::Idle, false, false, true, true).await;
}

async fn actual_safety_scene(
    stage: FlightState,
    generic: bool,
    transition_startup: bool,
    expect_abort: bool,
    nothing_received: bool,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = crate::state::tests::test_app_state().await;
    let weak = Arc::downgrade(&state);
    let seen = Arc::new(AtomicUsize::new(0));
    let observed = seen.clone();
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([
        sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("ABORT"),
            move |packet| {
                assert!(
                    crate::gse::lock_free_for_callback(&weak.upgrade().unwrap()),
                    "I/O callback holds no GSE mutex"
                );
                if packet.data_type() == crate::telemetry_schema::data_type("ABORT") {
                    observed.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            },
        ),
    ])));
    let path = crate::gse::armed_fixture_for_test(&state, &router);
    state.set_local_flight_state(stage);
    let now = get_current_timestamp_ms();
    {
        let mut boards = state.board_status.lock().unwrap();
        for board in Board::ALL {
            let status = boards.get_mut(board).unwrap();
            status.last_seen_ms = Some(now);
            status.last_seen_model_ms = None;
            status.last_seen_instant = Some(std::time::Instant::now());
        }
    }
    assert!(state.board_required_for_progression(Board::ActuatorBoard));
    // A run arms only the boards heard at its start: the Actuator Board is
    // lost after the first check, and everything below meets the second.
    let (stop, receiver) = broadcast::channel(1);
    let task = tokio::spawn(safety_task(state.clone(), router, receiver));
    let first = state.gse.abort_watch_cycles_for_test();
    let started = std::time::Instant::now();
    while state.gse.abort_watch_cycles_for_test() == first {
        assert!(started.elapsed() < Duration::from_secs(5), "no check ran");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        let mut boards = state.board_status.lock().unwrap();
        let ab = boards.get_mut(&Board::ActuatorBoard).unwrap();
        ab.last_seen_ms = Some(now - 13_000);
        ab.last_seen_instant = Some(std::time::Instant::now() - Duration::from_secs(13));
    }
    let packet = |kind: &str| {
        sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type(kind),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "PB",
            now,
            Arc::<[u8]>::from(vec![0u8]),
        )
        .unwrap()
    };
    if !nothing_received {
        state
            .ring_buffer
            .lock()
            .unwrap()
            .push(crate::ring_buffer::ReceivedPacket::Telemetry {
                packet: packet("FLIGHT_STATE"),
                ingress_generation: crate::gse::automatic_generation(&state),
            });
    }
    if generic && !transition_startup {
        state
            .ring_buffer
            .lock()
            .unwrap()
            .push(crate::ring_buffer::ReceivedPacket::Telemetry {
                packet: packet("GENERIC_ERROR"),
                ingress_generation: crate::gse::automatic_generation(&state),
            });
    }
    let mut statuses = state.board_status_tx.subscribe();
    let blocker = if transition_startup {
        let blocked_state = state.clone();
        let generic_packet = packet("GENERIC_ERROR");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let ingress_generation = crate::gse::automatic_generation(&blocked_state);
            let mut ring = blocked_state.ring_buffer.lock().unwrap();
            let _ = ready_tx.send(());
            if release_rx
                .recv_timeout(Duration::from_secs(3))
                .unwrap_or(false)
            {
                ring.push(crate::ring_buffer::ReceivedPacket::Telemetry {
                    packet: generic_packet,
                    ingress_generation,
                });
            }
        });
        ready_rx.await.unwrap();
        Some((release_tx, worker))
    } else {
        None
    };
    tokio::time::timeout(Duration::from_secs(3), statuses.recv())
        .await
        .unwrap()
        .unwrap();
    if let Some((release, worker)) = blocker {
        // The real task has selected the stale-board intent and broadcast
        // status, but cannot read its ring/claim yet. No runtime hook/bypass.
        state.set_local_flight_state(FlightState::Startup);
        release.send(generic).unwrap();
        worker.await.unwrap();
    }
    if expect_abort {
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            seen.load(Ordering::SeqCst) > 0,
            "actual Router receives ABORT"
        );
        state.gse.abort.settle();
        assert!(state.abort_indicator_latched());
        assert!(
            crate::gse::claim_automatic_abort(&state).is_none(),
            "claim remains latched after dispatch guard drops"
        );
    } else {
        // A second real iteration proves the first dispatch decision ran.
        tokio::time::timeout(Duration::from_secs(3), statuses.recv())
            .await
            .unwrap()
            .unwrap();
        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 0);
        assert!(!state.abort_indicator_latched());
    }
    // The record follows the ABORT on its own thread.
    state.gse.abort.settle();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["automatic_abort_claimed"], expect_abort,
        "persisted latch matches actual dispatch outcome"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn testing_declares_startup_once_to_the_boards() {
    assert!(testing_startup_due(true, FlightState::Startup, true, false));
    assert!(
        !testing_startup_due(true, FlightState::Startup, true, true),
        "already published"
    );
    assert!(
        !testing_startup_due(true, FlightState::Startup, false, false),
        "boards not all seen"
    );
    assert!(
        !testing_startup_due(true, FlightState::Idle, true, false),
        "only Startup"
    );
    assert!(
        !testing_startup_due(false, FlightState::Startup, true, false),
        "Normal publishes Readiness Idle itself"
    );
}

#[test]
fn liveness_startup_exemption_is_only_a_caller_policy() {
    crate::mode_suite!(Normal, Testing);
    for wire in 0..16 {
        let stage = crate::types::u8_to_flight_state(wire).unwrap();
        // Startup only is exempt; Aborted and post-Launch states are
        // excluded by the caller's detailed-state suppression.
        assert_eq!(
            liveness_abort_allowed_in_state(stage),
            (1..=6).contains(&wire) || wire == 15
        );
    }
    // Preserve both existing thresholds; actual selection still requires
    // the outer age >12s gate before the >=6s abort-trigger check.
    assert_eq!(BOARD_TIMEOUT_MS, 12_000);
    assert_eq!(BOARD_OFFLINE_ABORT_TRIGGER_MS, 6_000);
}

#[test]
fn first_abort_reason_retains_its_actual_source_and_observation_age() {
    crate::mode_suite!(Normal, Testing);
    let first = SafetyAbortReason::BoardOffline {
        board: "AB",
        selected_state: FlightState::PreFill,
        selected_wall_ms: 13_001,
        last_observation_wall_ms: 1_000,
        observation_wall_age_ms: 12_001,
        decision_clock_basis: "wall",
        decision_age_ms: 12_001,
        selected_model_ms: Some(1_300),
        last_observation_model_ms: Some(1_000),
        observation_instant_age_ms: Some(12_001),
        offline_detection_threshold_ms: 12_000,
        abort_trigger_threshold_ms: 6_000,
    };
    let mut selected = None;
    record_first_abort_reason(&mut selected, first.clone());
    record_first_abort_reason(
        &mut selected,
        SafetyAbortReason::GenericError {
            sender: "PB".into(),
            packet_id: 7,
            selected_state: FlightState::Idle,
            selected_wall_ms: 13_002,
        },
    );
    assert_eq!(selected.as_ref(), Some(&first));
    let value = serde_json::to_value(selected.unwrap()).unwrap();
    assert_eq!(value["source"], "board_offline");
    assert_eq!(value["board"], "AB");
    assert_eq!(value["last_observation_wall_ms"], 1_000);
    assert_eq!(value["observation_wall_age_ms"], 12_001);
    assert!(value.get("last_heartbeat_ms").is_none());
}

#[test]
fn slowed_model_cadence_does_not_expire_on_host_wall_time() {
    crate::mode_suite!(Normal, Testing);
    let age = safety_liveness_age_ms(13_012, Some(1_000), Some(7_364), Some(6_000));
    assert_eq!(age, Some(1_364));
    assert!(!age.is_none_or(|age| age > BOARD_TIMEOUT_MS));
}

#[test]
fn model_timeout_is_stale_even_when_wall_time_is_fresh() {
    crate::mode_suite!(Normal, Testing);
    let age = safety_liveness_age_ms(1_001, Some(1_000), Some(18_001), Some(6_000));
    assert_eq!(age, Some(12_001));
    assert!(age.is_none_or(|age| age > BOARD_TIMEOUT_MS));
    assert!(age.unwrap() >= BOARD_OFFLINE_ABORT_TRIGGER_MS);
}

#[test]
fn unknown_or_future_model_observations_never_become_fake_fresh() {
    crate::mode_suite!(Normal, Testing);
    for last in [None, Some(1)] {
        let age = safety_liveness_age_ms(1_000, Some(1_000), Some(0), last);
        assert_eq!(age, None);
        assert!(age.is_none_or(|age| age > BOARD_TIMEOUT_MS));
    }
}

#[test]
fn model_zero_and_exact_timeout_boundary_are_valid() {
    crate::mode_suite!(Normal, Testing);
    assert_eq!(
        safety_liveness_age_ms(99_000, Some(0), Some(0), Some(0)),
        Some(0)
    );
    let age = safety_liveness_age_ms(99_000, Some(0), Some(12_000), Some(0));
    assert_eq!(age, Some(12_000));
    assert!(!age.is_none_or(|age| age > BOARD_TIMEOUT_MS));
}

#[test]
fn absent_model_clock_preserves_exact_wall_fallback() {
    crate::mode_suite!(Normal, Testing);
    for (now, last) in [
        (0u64, None),
        (0, Some(0)),
        (1, Some(2)),
        (13_001, Some(1_000)),
    ] {
        let expected = last.map(|last| now.saturating_sub(last));
        assert_eq!(
            safety_liveness_age_ms(now, last, None, Some(u64::MAX)),
            expected
        );
    }
}

fn battery_current_packet(sender: &str, amps: f32) -> sedsnet::packet::Packet {
    sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("BATTERY_CURRENT"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        sender,
        1,
        Arc::<[u8]>::from(amps.to_le_bytes().to_vec()),
    )
    .unwrap()
}

fn battery_current_warns(sender: &str, amps: f32) -> bool {
    let packet = battery_current_packet(sender, amps);
    let values = packet.data_as_f32().unwrap();
    // The wire schema has exactly one element; the old check read [1].
    assert_eq!(values.len(), 1);
    let mut warnings = HashSet::new();
    check_battery_current(&values, &mut warnings);
    warnings.contains(BATTERY_CURRENT_WARNING)
}

#[test]
fn battery_current_alarm_trips_on_the_single_schema_element() {
    crate::mode_suite!(Normal, Testing);
    assert!(battery_current_warns("PB", 60.0));
    assert!(battery_current_warns("GB", 50.5));
    assert!(battery_current_warns("VB", -5.0));
    assert!(battery_current_warns("VB", -1.01));
}

#[test]
fn battery_current_alarm_ignores_recorded_idle_draw() {
    crate::mode_suite!(Normal, Testing);
    // Extremes from the Nov 2026 Pi recordings, per sender.
    for (sender, amps) in [
        ("GB", 0.4115),
        ("GB", 1.5352),
        ("PB", 4.0518),
        ("PB", 4.3683),
        ("VB", -0.1359),
        ("VB", 0.5485),
        ("VB", 0.0),
    ] {
        assert!(!battery_current_warns(sender, amps), "{sender} {amps} A");
    }
    assert!(!battery_current_warns("PB", 50.0));
    assert!(!battery_current_warns("PB", -1.0));
    let mut warnings = HashSet::new();
    check_battery_current(&[], &mut warnings);
    check_battery_current(&[f32::NAN], &mut warnings);
    assert!(warnings.is_empty());
}

#[test]
fn low_voltage_floor_always_warns_for_fill_system_battery() {
    crate::mode_suite!(Normal, Testing);
    assert!(battery_low_voltage_always_warns("GB", 13.0));
    assert!(battery_low_voltage_always_warns("GW", 13.0));
    assert!(battery_low_voltage_always_warns("GB", 12.99));
}

#[test]
fn low_voltage_floor_does_not_apply_to_non_fill_system_batteries() {
    crate::mode_suite!(Normal, Testing);
    assert!(!battery_low_voltage_always_warns("PB", 7.4));
    assert!(!battery_low_voltage_always_warns("PB", 13.0));
    assert!(!battery_low_voltage_always_warns("VB", 13.0));
}

#[test]
fn battery_voltage_range_check_includes_non_configurable_fill_system_floor() {
    crate::mode_suite!(Normal, Testing);
    assert!(battery_voltage_out_of_range("GB", 13.0));
    assert!(battery_voltage_out_of_range("GW", 13.0));
}
