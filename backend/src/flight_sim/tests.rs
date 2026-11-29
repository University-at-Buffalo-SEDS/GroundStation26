use crate::board_recovery::ReadyIgnitionFixture;
/// The modeled FC reports its Kalman filter from Launch on, so a
/// simulated flight shows it running instead of warning it never started.
#[test]
fn the_modeled_fc_reports_its_kalman_filter_from_launch() {
    use crate::types::FlightState as F;
    let estimator = |sim: &super::FlightSimState| {
        sim.queued
            .iter()
            .filter(|pkt| {
                pkt.data_type() == crate::telemetry_schema::data_type("BOARD_HEALTH")
                    && pkt.sender() == "FC"
            })
            .map(|pkt| {
                let words: Vec<u32> = pkt
                    .payload()
                    .chunks(4)
                    .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                    .collect();
                crate::fc_estimator::decode(&words).expect("estimator words")
            })
            .collect::<Vec<_>>()
    };
    let mut sim = super::FlightSimState::new();
    sim.flight_state = F::Armed;
    sim.queue_housekeeping(1_000);
    assert!(estimator(&sim).is_empty(), "nothing before Launch");
    sim.queued.clear();
    sim.set_flight_state(F::Launch, 5_000);
    let started = estimator(&sim);
    assert_eq!(started.len(), 1, "reported at once");
    assert_eq!(
        (started[0].phase, started[0].start_tick),
        (crate::fc_estimator::Phase::Running, Some(4_992))
    );
    sim.queued.clear();
    sim.set_flight_state(F::Ascent, 6_000);
    sim.queue_housekeeping(7_000);
    let later = estimator(&sim);
    assert_eq!(later.len(), 1, "one start per flight");
    assert_eq!(
        (later[0].phase, later[0].cycles, later[0].start_tick),
        (crate::fc_estimator::Phase::Converged, 101, Some(4_992))
    );
    sim.queued.clear();
    sim.set_flight_state(F::Aborted, 8_000);
    sim.queue_housekeeping(9_000);
    assert!(estimator(&sim).is_empty());
}
async fn ready_launch_fixture() -> ReadyIgnitionFixture {
    crate::board_recovery::ready_ignition_fixture_for_test().await
}
#[tokio::test]
async fn retained_stop_orders_actual_testing_model_launch_and_visual_idle_does_not_rearm() {
    crate::mode_suite!(Testing);
    if crate::operator_queue::isolated_simulated_case(
        module_path!(),
        "retained_stop_orders_actual_testing_model_launch_and_visual_idle_does_not_rearm",
    ) {
        return;
    }
    let stopped_ready = ready_launch_fixture().await;
    let state = stopped_ready.state.clone();
    let mut model = super::FlightSimState::new();
    model.flight_state = crate::types::FlightState::Armed;
    let ticket = crate::gse::inhibit_automatic_actions_for_launch(&state).unwrap();
    state.manual_abort_intent.request();
    assert!(
        crate::gse::admit_simulated_launch(&state, ticket, || model
            .apply_command(&crate::types::TelemetryCommand::Launch, 1000))
        .is_err()
    );
    assert_eq!(model.flight_state, crate::types::FlightState::Armed);
    let current_ready = ready_launch_fixture().await;
    let current = current_ready.state.clone();
    let ticket = crate::gse::inhibit_automatic_actions_for_launch(&current).unwrap();
    crate::gse::admit_simulated_launch(&current, ticket, || {
        model.apply_command(&crate::types::TelemetryCommand::Launch, 1000)
    })
    .unwrap();
    assert_eq!(model.flight_state, crate::types::FlightState::Launch);
    model.flight_state = crate::types::FlightState::Idle;
    current.set_local_flight_state(crate::types::FlightState::Idle);
    assert!(crate::gse::inhibit_automatic_actions_for_launch(&current).is_err());
    assert!(
        crate::telemetry_task::command_at_dispatch(
            &current,
            crate::types::TelemetryCommand::AutomaticAbort {
                generation: crate::gse::automatic_generation(&current)
            }
        )
        .is_none()
    );
}
#[tokio::test]
async fn private_fill_and_cold_flow_wrappers_require_the_real_dispatch_owner() {
    crate::mode_suite!(Testing);
    let state = crate::state::tests::test_app_state().await;
    let origin = crate::fill_recording::Captured::capture(&state).bind(
        crate::fill_recording::Authority::Physical {
            current: std::sync::Arc::new(|| true),
        },
        None,
    );
    let key = crate::sequence_progress::RunKey {
        backend_instance: "1".repeat(32),
        reset_epoch: "2".repeat(16),
        run_id: "3".repeat(32),
    };
    assert!(key.valid());
    let mut sim = super::FlightSimState::new();
    let valves = sim.valves.clone();
    let flight_state = sim.flight_state;
    let pressure = sim.ox_tank_pressure_psi;
    let mass = sim.loadcell_mass_kg;
    assert!(sim.queued.is_empty());
    for command in [
        crate::types::TelemetryCommand::FillWithRecording { origin },
        crate::types::TelemetryCommand::ColdFlowPanelRelease {
            key,
            generation: crate::gse::automatic_generation(&state),
            awaiting_at_edge: true,
        },
    ] {
        assert!(!sim.apply_command(&command, 1000));
        assert_eq!(sim.valves, valves);
        assert_eq!(sim.flight_state, flight_state);
        assert_eq!(sim.ox_tank_pressure_psi, pressure);
        assert_eq!(sim.loadcell_mass_kg, mass);
        assert!(sim.queued.is_empty());
        assert!(sim.launch_sequence_started_ms.is_none());
        assert!(sim.actuator_igniter_sequence_started_ms.is_none());
    }
}

#[test]
fn automatic_abort_intent_requires_the_normal_dispatch_guard() {
    crate::mode_suite!(Testing);
    let mut sim = super::FlightSimState::new();
    let valves = sim.valves.clone();
    let flight_state = sim.flight_state;
    assert!(!sim.apply_command(
        &crate::types::TelemetryCommand::AutomaticAbort { generation: 1 },
        1_000
    ));
    assert_eq!(sim.valves, valves);
    assert_eq!(sim.flight_state, flight_state);
}

#[test]
fn hitl_controls_are_forwarded_without_simulating_output_effects() {
    // Compiled only by feature combinations no build used: in no suite.
    if !crate::runtime_mode::test_support::suite(&[]) {
        return;
    }
    use crate::types::TelemetryCommand::*;
    let mut sim = super::FlightSimState::new();
    let valves = sim.valves.clone();
    for command in [
        ToggleGroundStationControl,
        ToggleAvBayUnderglow,
        ToggleFlightBuzzer,
        AdvanceFlightState,
        RewindFlightState,
        DeployParachute,
        ExpandParachute,
        ReinitSensors,
        ReinitBarometer,
        ReinitIMU,
        DisableIMU,
        Postinit,
    ] {
        assert!(
            !sim.apply_command(&command, 1_000),
            "absorbed HITL control {command:?}"
        );
        assert_eq!(sim.valves, valves);
    }
}

#[test]
fn fc_operator_commands_are_forwarded_not_simulated() {
    crate::mode_suite!(Testing);
    use crate::types::TelemetryCommand::*;
    // Sensor re-inits and Kalman stop/reset exist in testing mode: the
    // telemetry task sends them to the FC; the model never absorbs them.
    let mut sim = super::FlightSimState::new();
    let (valves, state) = (sim.valves.clone(), sim.flight_state);
    for command in [
        ReinitSensors,
        ReinitBarometer,
        ReinitIMU,
        DisableIMU,
        KalmanStop,
        KalmanReset,
    ] {
        assert!(!sim.apply_command(&command, 1_000), "absorbed {command:?}");
        assert_eq!(sim.valves, valves);
        assert_eq!(sim.flight_state, state);
    }
}

#[test]
fn backend_sequence_commands_are_not_consumed_by_the_flight_simulator() {
    crate::mode_suite!(Testing);
    use crate::types::TelemetryCommand::*;
    for command in [
        StartFill,
        PauseFill,
        CancelFill,
        ValveSelfTest,
        NitrogenTest,
    ] {
        assert!(!super::handle_command(&command));
    }
}
#[test]
fn queued_flight_state_is_prioritized_for_launch_clock_sync() {
    crate::mode_suite!(Testing);
    let mut sim = super::FlightSimState::new();
    // The ordering oracle needs TWO reportable frames. TestFire's
    // default volatile Idle intentionally cannot create an FC origin.
    // Startup is reportable in every selected Testing mode; keep the
    // provenance flag unchanged rather than bypassing that safety rule.
    sim.flight_state = crate::types::FlightState::Startup;
    sim.recovery.initialize(0, 0, 0);
    sim.queue_umbilical_status(super::ActuatorBoardCommands::IgniterOn as u8, true, 1_000);
    let status_original = sim.queued.front().unwrap().packet.clone();
    sim.queue_flight_state(1_000);
    assert_eq!(
        sim.queued.len(),
        2,
        "both real queue producers must execute before testing priority"
    );
    let flight_original = sim
        .queued
        .iter()
        .find(|p| p.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .expect("explicit reportable Startup must produce the priority candidate")
        .packet
        .clone();

    let pkt = sim
        .pop_next_queued()
        .expect("queued flight state packet should be returned");

    assert_eq!(
        pkt.data_type(),
        crate::telemetry_schema::data_type("FLIGHT_STATE")
    );
    assert_eq!(
        pkt.sender(),
        crate::types::Board::FlightComputer.sender_id()
    );
    assert_eq!(pkt.payload(), [crate::types::FlightState::Startup as u8]);
    assert_eq!(
        (pkt.packet_id(), pkt.timestamp()),
        (flight_original.packet_id(), flight_original.timestamp())
    );
    let next = sim
        .pop_next_queued()
        .expect("lower-priority status must remain owned");
    assert_eq!(
        next.data_type(),
        crate::telemetry_schema::data_type("UMBILICAL_STATUS")
    );
    assert_eq!(
        (next.packet_id(), next.timestamp(), next.payload()),
        (
            status_original.packet_id(),
            status_original.timestamp(),
            status_original.payload()
        )
    );
    assert!(sim.pop_next_queued().is_none());
}

#[test]
fn volatile_testfire_idle_does_not_mint_fc_origin_frame() {
    // Compiled only by feature combinations no build used: in no suite.
    if !crate::runtime_mode::test_support::suite(&[]) {
        return;
    }
    let mut sim = super::FlightSimState::new();
    assert_eq!(sim.flight_state, crate::types::FlightState::Idle);
    assert!(sim.automatic_idle_volatile);
    sim.queue_umbilical_status(super::ActuatorBoardCommands::IgniterOn as u8, true, 1_000);
    let original = sim.queued.front().unwrap().packet.clone();
    assert_eq!(sim.queued.len(), 1);
    sim.queue_flight_state(1_000);
    // Refusing to mint an FC report is the production provenance contract,
    // not a priority failure. Preserve the existing status original.
    assert_eq!(sim.queued.len(), 1);
    assert!(
        sim.queued
            .iter()
            .all(|p| p.data_type() != crate::telemetry_schema::data_type("FLIGHT_STATE"))
    );
    assert_eq!(sim.flight_state, crate::types::FlightState::Idle);
    assert!(sim.automatic_idle_volatile);
    let packet = sim.pop_next_queued().unwrap();
    assert_eq!(
        packet.data_type(),
        crate::telemetry_schema::data_type("UMBILICAL_STATUS")
    );
    assert_eq!(
        (
            packet.packet_id(),
            packet.timestamp(),
            packet.sender(),
            packet.payload()
        ),
        (
            original.packet_id(),
            original.timestamp(),
            original.sender(),
            original.payload()
        )
    );
    assert!(sim.pop_next_queued().is_none());
}

#[test]
fn housekeeping_queues_actuator_valve_states() {
    crate::mode_suite!(Testing);
    let mut sim = super::FlightSimState::new();
    sim.queue_housekeeping(1_000);

    let mut actuator_statuses = std::collections::HashSet::new();
    while let Some(pkt) = sim.queued.pop_front() {
        if pkt.data_type() != crate::telemetry_schema::data_type("UMBILICAL_STATUS") {
            continue;
        }
        if pkt.sender() != crate::types::Board::ActuatorBoard.sender_id() {
            continue;
        }
        let payload = pkt.payload();
        if let Some(cmd_id) = payload.first().copied() {
            actuator_statuses.insert(cmd_id);
        }
    }

    assert!(actuator_statuses.contains(&(super::ActuatorBoardCommands::NitrogenOpen as u8)));
    assert!(actuator_statuses.contains(&(super::ActuatorBoardCommands::NitrousOpen as u8)));
    assert!(actuator_statuses.contains(&(super::ActuatorBoardCommands::RetractPlumbing as u8)));
}

#[test]
fn kalman_filter_packets_are_scheduled_for_the_matching_flight_phase() {
    crate::mode_suite!(Testing);
    use crate::types::FlightState;

    for state in [
        FlightState::Startup,
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::NitrousFill,
        FlightState::Armed,
        FlightState::Aborted,
    ] {
        let sequence = super::sensor_sequence_for_state(state, super::SimLink::AvBay);
        assert!(
            !sequence
                .iter()
                .any(|spec| spec.dtype == crate::telemetry_schema::data_type("ASCENT_STATE"))
        );
        assert!(
            !sequence
                .iter()
                .any(|spec| spec.dtype == crate::telemetry_schema::data_type("DESCENT_STATE"))
        );
    }

    for state in [
        FlightState::Launch,
        FlightState::Ascent,
        FlightState::Coast,
        FlightState::Apogee,
    ] {
        let sequence = super::sensor_sequence_for_state(state, super::SimLink::AvBay);
        assert!(
            sequence
                .iter()
                .any(|spec| spec.dtype == crate::telemetry_schema::data_type("ASCENT_STATE"))
        );
        assert!(
            !sequence
                .iter()
                .any(|spec| spec.dtype == crate::telemetry_schema::data_type("DESCENT_STATE"))
        );
    }

    for state in [
        FlightState::Descent,
        FlightState::Reefing,
        FlightState::Landed,
        FlightState::Recovery,
    ] {
        let sequence = super::sensor_sequence_for_state(state, super::SimLink::AvBay);
        assert!(
            sequence
                .iter()
                .any(|spec| spec.dtype == crate::telemetry_schema::data_type("DESCENT_STATE"))
        );
        assert!(
            !sequence
                .iter()
                .any(|spec| spec.dtype == crate::telemetry_schema::data_type("ASCENT_STATE"))
        );
    }
}

#[test]
fn fill_system_schedule_is_separate_from_av_bay_schedule() {
    crate::mode_suite!(Testing);
    use crate::types::FlightState;

    let av_bay = super::sensor_sequence_for_state(FlightState::Idle, super::SimLink::AvBay);
    let fill = super::sensor_sequence_for_state(FlightState::Idle, super::SimLink::FillSystem);

    assert!(av_bay.iter().all(|spec| {
        matches!(
            spec.sender,
            crate::types::Board::FlightComputer
                | crate::types::Board::PowerBoard
                | crate::types::Board::RFBoard
        )
    }));
    assert!(fill.iter().all(|spec| {
        matches!(
            spec.sender,
            crate::types::Board::DaqBoard
                | crate::types::Board::GatewayBoard
                | crate::types::Board::ValveBoard
        )
    }));
    assert!(fill.iter().any(|spec| spec.dtype
        == crate::telemetry_schema::data_type("OX_TANK_PRESSURE")
        && spec.sender == crate::types::Board::ValveBoard));
    assert!(
        av_bay
            .iter()
            .any(|spec| spec.dtype == crate::telemetry_schema::data_type("IMU_DATA"))
    );
}

#[test]
fn operator_mode_state_controls_are_forwarded_without_model_effects() {
    // Compiled only by feature combinations no build used: in no suite.
    if !crate::runtime_mode::test_support::suite(&[]) {
        return;
    }
    let mut sim = super::FlightSimState::new();
    sim.flight_state = crate::types::FlightState::Armed;
    sim.launch_sequence_started_ms = Some(10);
    sim.actuator_igniter_sequence_started_ms = Some(20);
    sim.launch_time_ms = Some(30);
    let valves = sim.valves.clone();
    let timers = (
        sim.launch_sequence_started_ms,
        sim.actuator_igniter_sequence_started_ms,
        sim.launch_time_ms,
    );
    let queued = sim.queued.len();
    for command in [
        crate::types::TelemetryCommand::AdvanceFlightState,
        crate::types::TelemetryCommand::RewindFlightState,
    ] {
        assert!(
            !sim.apply_command(&command, 60_000),
            "model consumed {command:?}"
        );
        assert_eq!(sim.flight_state, crate::types::FlightState::Armed);
        assert_eq!(sim.valves, valves);
        assert_eq!(
            (
                sim.launch_sequence_started_ms,
                sim.actuator_igniter_sequence_started_ms,
                sim.launch_time_ms
            ),
            timers
        );
        assert_eq!(sim.queued.len(), queued);
    }
}

/// The modeled FC sends BAROMETER_DATA as its own `baro { alt, prs, tmp }`,
/// and every station consumer reads it back that way.
#[test]
fn modeled_barometer_round_trips_in_fc_order() {
    use crate::telemetry_schema::baro;
    let mut sim = super::FlightSimState::new();
    sim.altitude_ft = 1_000.5;
    let spec = super::SimSensorSpec {
        dtype: crate::telemetry_schema::types::BAROMETER_DATA,
        sender: super::Board::FlightComputer,
    };
    let pkt = sim
        .next_sensor_packet(spec, 1_000)
        .unwrap()
        .expect("barometer packet");
    let values = pkt.data_as_f32().unwrap();
    assert_eq!(values.len(), 3);
    let altitude_m = sim.altitude_ft * 0.3048;
    assert!(altitude_m > 300.0);
    assert!(
        (values[baro::ALTITUDE_M] - altitude_m).abs() < 1e-3,
        "{values:?}"
    );
    assert!(
        (95_000.0..100_000.0).contains(&values[baro::PRESSURE_PA]),
        "{values:?}"
    );
    assert!(
        (20.0..24.0).contains(&values[baro::TEMPERATURE_C]),
        "{values:?}"
    );
    let reference = crate::fc_estimator::reference_pressure(&values).expect("plausible sample");
    assert!((reference - 101_325.0).abs() < 100.0, "{reference}");
    let row = crate::types::TelemetryRow {
        timestamp_ms: 1_000,
        data_type: "BAROMETER_DATA".into(),
        sender_id: "FC".into(),
        values: values.iter().copied().map(Some).collect(),
        over_range: 0,
        over_range_low: 0,
    };
    let maxima = crate::flight_maxima::samples(&row);
    assert_eq!(maxima.len(), 1);
    assert!((maxima[0].1 - f64::from(altitude_m)).abs() < 1e-3);
    let mut warnings = std::collections::HashSet::new();
    crate::safety_task::check_baro_thresholds(&values, &mut warnings);
    assert!(warnings.is_empty(), "{warnings:?}");
}
