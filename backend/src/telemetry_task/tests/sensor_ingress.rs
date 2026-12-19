//! GPS, IMU and load-cell packet ingress.

use super::*;

#[tokio::test]
async fn rf_gps_packets_become_graphable_telemetry_rows() {
    let (db_tx, mut db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    let gps_values = [31.7619_f32, -106.485_f32, 1412.5_f32];
    let gps_pkt = Packet::new(
        crate::telemetry_schema::data_type("GPS_DATA"),
        &[
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("SD_CARD"),
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
        ],
        Board::RFBoard.sender_id(),
        123_456,
        f32_payload(&gps_values),
    )
    .expect("failed to build RF GPS_DATA packet");

    let row = handle_packet(&state, &db_tx, &db_overflow, gps_pkt)
        .await
        .into_iter()
        .next()
        .expect("RF GPS_DATA packet should produce telemetry row");

    assert_eq!(
        row.data_type,
        crate::telemetry_schema::data_type("GPS_DATA")
            .as_str()
            .to_string()
    );
    assert_eq!(row.sender_id, Board::RFBoard.sender_id());
    assert_eq!(row.values.len(), 3);
    for (actual, expected) in row.values.iter().zip(gps_values) {
        assert_eq!(actual.unwrap(), expected);
    }
    assert_eq!(
        state
            .latest_gps_fix_by_sender
            .lock()
            .unwrap()
            .get(Board::RFBoard.sender_id())
            .cloned(),
        Some(row.values.clone())
    );

    let write = db_rx.recv().await.expect("GPS_DATA should queue DB write");
    match write {
        DbQueueItem::Write(DbWrite::Telemetry {
            data_type,
            sender_id,
            values_json,
            ..
        }) => {
            assert_eq!(
                data_type,
                crate::telemetry_schema::data_type("GPS_DATA")
                    .as_str()
                    .to_string()
            );
            assert_eq!(sender_id, Board::RFBoard.sender_id());
            assert_eq!(
                serde_json::from_str::<Vec<Option<f32>>>(&values_json.unwrap()).unwrap(),
                row.values
            );
        }
        other => panic!("unexpected DB item for GPS_DATA: {other:?}"),
    }

    let sat_pkt = Packet::new(
        crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::RFBoard.sender_id(),
        123_789,
        Arc::from([14_u8]),
    )
    .expect("failed to build RF GPS_SATELLITE_NUMBER packet");

    let sat_row = handle_packet(&state, &db_tx, &db_overflow, sat_pkt)
        .await
        .into_iter()
        .next()
        .expect("RF GPS_SATELLITE_NUMBER packet should produce telemetry row");

    assert_eq!(sat_row.data_type, GPS_SATELLITES_DATA_TYPE);
    assert_eq!(sat_row.sender_id, Board::RFBoard.sender_id());
    assert_eq!(sat_row.values, vec![Some(14.0)]);
    assert_eq!(
        state
            .latest_gps_satellites_by_sender
            .lock()
            .unwrap()
            .get(Board::RFBoard.sender_id())
            .copied(),
        Some(14)
    );
}
/// RF sends GPS_STATUS every period with or without a GPS module, so the
/// station can tell no module from no fix from no data path.
#[tokio::test]
async fn rf_gps_status_becomes_a_displayed_telemetry_row() {
    let (db_tx, mut db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    // No module response: state 0, no satellites, never heard, never fixed.
    let status = [0.0_f32, 0.0, -1.0, -1.0];
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("GPS_STATUS"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::RFBoard.sender_id(),
        123_456,
        f32_payload(&status),
    )
    .expect("failed to build RF GPS_STATUS packet");

    let row = handle_packet(&state, &db_tx, &db_overflow, pkt)
        .await
        .into_iter()
        .next()
        .expect("RF GPS_STATUS packet should produce a telemetry row");
    assert_eq!(row.data_type, "GPS_STATUS");
    assert_eq!(row.sender_id, Board::RFBoard.sender_id());
    assert_eq!(row.values, status.map(Some).to_vec());
    match db_rx
        .recv()
        .await
        .expect("GPS_STATUS should queue a DB write")
    {
        DbQueueItem::Write(DbWrite::Telemetry { data_type, .. }) => {
            assert_eq!(data_type, "GPS_STATUS")
        }
        other => panic!("unexpected DB item for GPS_STATUS: {other:?}"),
    }

    for layout in [
        include_str!("../../../layout/layout.json"),
        include_str!("../../../layout/layout_hitl.json"),
    ] {
        assert!(
            layout.contains("\"data_type\": \"GPS_STATUS\""),
            "Normal and HITL layouts must show GPS_STATUS"
        );
    }
}
#[tokio::test]
async fn imu_packets_are_split_into_accel_and_gyro_rows() {
    let (db_tx, mut db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    let imu_values = [0.2_f32, -0.1_f32, 9.91_f32, 1.5_f32, -2.5_f32, 3.5_f32];
    let imu_pkt = Packet::new(
        crate::telemetry_schema::data_type("IMU_DATA"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::FlightComputer.sender_id(),
        234_567,
        f32_payload(&imu_values),
    )
    .expect("failed to build IMU_DATA packet");

    let mut rows = handle_packet(&state, &db_tx, &db_overflow, imu_pkt).await;
    rows.sort_by(|a, b| a.data_type.cmp(&b.data_type));

    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].data_type,
        crate::telemetry_schema::data_type("ACCEL_DATA")
            .as_str()
            .to_string()
    );
    assert_eq!(rows[0].values, vec![Some(0.2), Some(-0.1), Some(9.91)]);
    assert_eq!(
        rows[1].data_type,
        crate::telemetry_schema::data_type("GYRO_DATA")
            .as_str()
            .to_string()
    );
    assert_eq!(rows[1].values, vec![Some(1.5), Some(-2.5), Some(3.5)]);

    let mut writes = Vec::new();
    for _ in 0..2 {
        match db_rx.recv().await.expect("IMU rows should queue DB writes") {
            DbQueueItem::Write(DbWrite::Telemetry {
                data_type,
                sender_id,
                values_json,
                ..
            }) => {
                writes.push((data_type, sender_id, values_json.unwrap()));
            }
            other => panic!("unexpected DB item for IMU split path: {other:?}"),
        }
    }
    writes.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(
        writes[0].0,
        crate::telemetry_schema::data_type("ACCEL_DATA")
            .as_str()
            .to_string()
    );
    assert_eq!(writes[0].1, Board::FlightComputer.sender_id());
    assert_eq!(
        serde_json::from_str::<Vec<Option<f32>>>(&writes[0].2).unwrap(),
        vec![Some(0.2), Some(-0.1), Some(9.91)]
    );
    assert_eq!(
        writes[1].0,
        crate::telemetry_schema::data_type("GYRO_DATA")
            .as_str()
            .to_string()
    );
    assert_eq!(writes[1].1, Board::FlightComputer.sender_id());
    assert_eq!(
        serde_json::from_str::<Vec<Option<f32>>>(&writes[1].2).unwrap(),
        vec![Some(1.5), Some(-2.5), Some(3.5)]
    );
}
#[tokio::test]
async fn selected_1000kg_fill_uses_absolute_mass_without_changing_recorded_weight() {
    let (db_tx, _) = mpsc::channel(16);
    let state = test_app_state(db_tx.clone()).await;
    // This numeric oracle owns its calibration; do not inherit a
    // physical installation's saved fit from the stage runtime directory.
    // Raw 0.0625 is inside the DAQ ADC range and converts to exactly -4.25 kg.
    *state.loadcell_calibration.lock().unwrap() = loadcell::LoadcellCalibrationFile {
        ch1: loadcell::ChannelLinear {
            m: Some(-68.0),
            b: Some(0.0),
        },
        ch1_fit: None,
        ..Default::default()
    };
    state.loadcell_calibration.lock().unwrap().full_mass_kg = None;
    let mut targets = state.fill_targets_snapshot();
    targets.nitrous.target_mass_kg = 10.; // Original percentage oracle uses a 10 kg target.
    targets.fill_source = crate::fill_targets::FillSource::Kg1000Absolute;
    state.set_fill_targets(targets);
    let overflow = test_db_overflow();
    let mut ws = state.ws_tx.subscribe();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("KG1000"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        123_400,
        f32_payload(&[0.0625]),
    )
    .unwrap();
    let raw = handle_packet(&state, &db_tx, &overflow, pkt).await;
    assert_eq!(raw[0].values, vec![Some(0.0625)]);
    assert_eq!(ws.try_recv().unwrap().values, vec![Some(-4.25)]);
    assert_eq!(ws.try_recv().unwrap().values, vec![Some(42.5)]);
    // Then the 1000 kg load with the KG50 unloading (thrust_load.rs).
    assert_eq!(
        ws.try_recv().unwrap().data_type,
        crate::thrust_load::DERIVED_DATA_TYPE
    );
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), Some(4.25));
    // A changed target changes only the derived percentage, never the
    // recorded signed sensor value or the selected absolute mass.
    let mut targets = state.fill_targets_snapshot();
    targets.nitrous.target_mass_kg = 8.;
    state.set_fill_targets(targets);
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), Some(4.25));
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("KG1000"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        123_450,
        f32_payload(&[0.0625]),
    )
    .unwrap();
    let raw = handle_packet(&state, &db_tx, &overflow, pkt).await;
    assert_eq!(raw[0].values, vec![Some(0.0625)]);
    assert_eq!(ws.try_recv().unwrap().values, vec![Some(-4.25)]);
    assert_eq!(ws.try_recv().unwrap().values, vec![Some(53.125)]);
    // Then the 1000 kg load with the KG50 unloading (thrust_load.rs).
    assert_eq!(
        ws.try_recv().unwrap().data_type,
        crate::thrust_load::DERIVED_DATA_TYPE
    );
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), Some(4.25));
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("KG50"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        123_500,
        f32_payload(&[20.]),
    )
    .unwrap();
    handle_packet(&state, &db_tx, &overflow, pkt).await;
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), Some(4.25));
    let mut targets = state.fill_targets_snapshot();
    targets.fill_source = crate::fill_targets::FillSource::Kg50;
    state.set_fill_targets(targets);
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), None);
}
#[tokio::test]
async fn stable_zero_and_disabled_auto_zero_do_not_delay_start_fill() {
    let (db_tx, _) = mpsc::channel(4);
    let state = test_app_state(db_tx).await;
    // This raw==kg numeric oracle owns its calibration; do not inherit a
    // physical installation's saved fit from the stage runtime directory.
    *state.loadcell_calibration.lock().unwrap() = loadcell::LoadcellCalibrationFile::default();
    let mut targets = state.fill_targets_snapshot();
    targets.fill_source = crate::fill_targets::FillSource::Kg1000Absolute;
    state.set_fill_targets(targets);
    {
        let mut rt = state.auto_zero.lock().unwrap();
        *rt = crate::auto_zero::Runtime::testing(true);
        for _ in 0..200 {
            rt.observe("KG1000", 0.1);
        }
    }
    assert!(!crate::auto_zero::before_fill(
        &state,
        &TelemetryCommand::StartFill
    ));
    assert!(!state.auto_zero.lock().unwrap().pending());
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(false);
    assert!(!crate::auto_zero::before_fill(
        &state,
        &TelemetryCommand::StartFill
    ));
    crate::auto_zero::launch(&state);
    assert!(!state.auto_zero.lock().unwrap().pending());
}
#[tokio::test]
async fn launch_zero_capture_is_nonblocking_and_retains_tare_without_automatic_abort() {
    let (db_tx, _) = mpsc::channel(4);
    let (state, mut commands) = test_app_state_with_cmd_rx(db_tx).await;
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(true);
    let start = std::time::Instant::now();
    crate::auto_zero::launch(&state);
    assert!(start.elapsed() < Duration::from_millis(100));
    assert!(state.auto_zero.lock().unwrap().pending());
    tokio::time::timeout(
        crate::auto_zero::acquisition_budget_for_test() + Duration::from_secs(1),
        async {
            while state.auto_zero.lock().unwrap().pending() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "missing tare samples must never enqueue an automatic Abort"
    );
}
#[tokio::test]
async fn kg50_packet_records_raw_and_calibrated_and_updates_fill_mass() {
    let (db_tx, mut db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    // AMP2/AMP1 volts: the amplified inputs.
    *state.loadcell_calibration.lock().unwrap() =
        loadcell::LoadcellCalibrationFile::amp_inputs_for_test();
    let db_overflow = test_db_overflow();
    *state.latest_fill_mass_kg.lock().unwrap() = Some(123.0);
    state
        .loadcell_calibration
        .lock()
        .unwrap()
        .extra_channels
        .insert(
            "kg50".into(),
            loadcell::GenericCalibrationChannel {
                linear: loadcell::ChannelLinear {
                    m: Some(128.0),
                    b: Some(1.5),
                },
                ..Default::default()
            },
        );
    let mut ws_rx = state.ws_tx.subscribe();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("KG50"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        456_789,
        f32_payload(&[0.0625]),
    )
    .unwrap();
    let rows = handle_packet(&state, &db_tx, &db_overflow, pkt).await;
    assert_eq!(rows[0].data_type, "KG50");
    assert_eq!(rows[0].values, vec![Some(0.0625)]);
    let calibrated = ws_rx.try_recv().unwrap();
    assert_eq!(calibrated.data_type, loadcell::DERIVED_WEIGHT_50_DATA_TYPE);
    assert_eq!(calibrated.values, vec![Some(9.5)]);
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), Some(9.5));
    for expected in [
        "KG50",
        loadcell::DERIVED_WEIGHT_50_DATA_TYPE,
        loadcell::DERIVED_FILL_PERCENT_DATA_TYPE,
    ] {
        match db_rx.try_recv().unwrap() {
            DbQueueItem::Write(DbWrite::Telemetry {
                data_type,
                source_timestamp_ms,
                ..
            }) => {
                assert_eq!(data_type, expected);
                assert_eq!(source_timestamp_ms, Some(456_789));
            }
            other => panic!("unexpected DB item: {other:?}"),
        }
    }
    match db_rx.try_recv().unwrap() {
        DbQueueItem::Write(write @ DbWrite::Calibration { .. }) => {
            let db = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            insert_db_batch_once(&db, &[write]).await.unwrap();
            let json: String = sqlx::query_scalar(
                "SELECT config_json FROM calibration_history WHERE sensor_id='KG50'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            let metadata: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(
                metadata["calibration"]["extra_channels"]["kg50"]["linear"]["m"],
                128.0
            );
            db.close().await;
        }
        other => panic!("missing recorded regression: {other:?}"),
    }
    assert!(
        state
            .recent_telemetry_snapshot()
            .iter()
            .any(|r| r.data_type == loadcell::DERIVED_WEIGHT_50_DATA_TYPE)
    );
}
/// An over-range KG1000 (+Inf from the DAQ) and an over-range chamber PT
/// (-Inf) travel as null plus over-range bits through the live rows, the
/// derived rows, the recording and replay; no number is ever computed
/// from the marker.
#[tokio::test]
async fn over_range_markers_reach_live_rows_derived_rows_recording_and_replay() {
    let (db_tx, mut db_rx) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    // AMP2/AMP1 volts: the amplified inputs.
    *state.loadcell_calibration.lock().unwrap() =
        loadcell::LoadcellCalibrationFile::amp_inputs_for_test();
    let db_overflow = test_db_overflow();
    {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        cfg.ch1 = loadcell::ChannelLinear {
            m: Some(400.0),
            b: Some(0.0),
        };
        cfg.chamber_pt_installed = true;
    }
    let mut ws_rx = state.ws_tx.subscribe();
    let packet = |name: &str, timestamp, values: &[f32]| {
        Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "DAQ",
            timestamp,
            f32_payload(values),
        )
        .unwrap()
    };
    let rows = handle_packet(
        &state,
        &db_tx,
        &db_overflow,
        packet("KG1000", 700_000, &[f32::INFINITY]),
    )
    .await;
    assert_eq!(
        (
            rows[0].values.clone(),
            rows[0].over_range,
            rows[0].over_range_low
        ),
        (vec![None], 1, 0)
    );
    let rows = handle_packet(
        &state,
        &db_tx,
        &db_overflow,
        packet(
            "DAQ_LOADCELL_CHAMBER",
            700_020,
            &[0.25, f32::NEG_INFINITY, f32::NEG_INFINITY],
        ),
    )
    .await;
    let chamber = rows
        .iter()
        .find(|r| r.data_type == "COMBUSTION_CHAMBER_PRESSURE")
        .expect("chamber row");
    assert_eq!(
        (
            chamber.values.clone(),
            chamber.over_range,
            chamber.over_range_low
        ),
        (vec![None], 1, 1)
    );
    let raw = rows
        .iter()
        .find(|r| r.data_type == "DAQ_LOADCELL_CHAMBER")
        .unwrap();
    assert_eq!(
        (raw.values.clone(), raw.over_range, raw.over_range_low),
        (vec![Some(0.25), None, None], 0b110, 0b110)
    );
    let mut derived = Vec::new();
    while let Ok(row) = ws_rx.try_recv() {
        if row.data_type == loadcell::DERIVED_WEIGHT_DATA_TYPE {
            derived.push((row.values, row.over_range));
        }
    }
    assert_eq!(
        derived[0],
        (vec![None], 1),
        "the derived weight is over range, not a number"
    );
    assert!(
        derived[1].0[0].is_some_and(f32::is_finite) && derived[1].1 == 0,
        "0.25 V is a weight again"
    );
    // The recording: drain the queued writes into a fresh database.
    let mut writes = Vec::new();
    while let Ok(item) = db_rx.try_recv() {
        if let DbQueueItem::Write(write) = item {
            writes.push(write);
        }
    }
    let db = crate::telemetry_db::open_in_memory_telemetry_db()
        .await
        .unwrap();
    insert_db_batch_once(&db, &writes).await.unwrap();
    let stored: Vec<(String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT data_type,values_json,over_range FROM telemetry WHERE data_type IN ('KG1000','LOADCELL_WEIGHT_KG','COMBUSTION_CHAMBER_PRESSURE') ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(
        stored
            .iter()
            .all(|(_, v, _)| !v.as_deref().unwrap_or("").contains("ovr")),
        "{stored:?}"
    );
    assert!(
        stored.contains(&(
            "KG1000".into(),
            Some("[null]".into()),
            crate::over_range::pack(1, 0)
        )),
        "{stored:?}"
    );
    assert!(
        stored.contains(&(
            "COMBUSTION_CHAMBER_PRESSURE".into(),
            Some("[null]".into()),
            crate::over_range::pack(1, 1)
        )),
        "{stored:?}"
    );
    assert!(
        stored.contains(&(
            "LOADCELL_WEIGHT_KG".into(),
            Some("[null]".into()),
            crate::over_range::pack(1, 0)
        )),
        "{stored:?}"
    );
    // Replay reproduces the masks.
    let (start, end, upper): (i64, i64, i64) =
        sqlx::query_as("SELECT MIN(timestamp_ms),MAX(timestamp_ms),MAX(id) FROM telemetry")
            .fetch_one(&db)
            .await
            .unwrap();
    let page = crate::recording_replay::test_page_from(
        &db,
        &crate::recording_replay::Window {
            upper_id: upper,
            after_id: 0,
            start_ms: start,
            end_ms: end,
            types: r#"["KG1000","COMBUSTION_CHAMBER_PRESSURE","DAQ_LOADCELL_CHAMBER"]"#.into(),
        },
    )
    .await
    .unwrap();
    let get = |ty: &str| page.rows.iter().find(|r| r.data_type == ty).unwrap();
    assert_eq!(
        (get("KG1000").over_range, get("KG1000").over_range_low),
        (1, 0)
    );
    assert_eq!(
        (
            get("COMBUSTION_CHAMBER_PRESSURE").over_range,
            get("COMBUSTION_CHAMBER_PRESSURE").over_range_low
        ),
        (1, 1)
    );
    assert_eq!(get("DAQ_LOADCELL_CHAMBER").over_range, 0b110);
    let json = serde_json::to_value(get("KG1000")).unwrap();
    assert_eq!(
        (json["values"].clone(), json["over_range"].clone()),
        (serde_json::json!([null]), serde_json::json!(1))
    );
    assert!(json.get("over_range_low").is_none());
    // The CSV export writes OVR/-OVR instead of a number.
    let csv = crate::recording_export::test_csv_page(&db, upper).await;
    assert!(
        csv.contains(r#""[""OVR""]""#) && csv.contains(r#""[0.25,""-OVR"",""-OVR""]""#),
        "{csv}"
    );
}
#[tokio::test]
async fn railed_kg1000_records_raw_but_publishes_invalid_weight_and_warns_once() {
    // DAQ volts, not the station simulator's kg (also under GS_TEST_STATION_MODE=testing).
    let _sim = crate::flight_sim::test_support::thread_sim(false);
    let (db_tx, mut db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        // The test-fire fit in kg/V (legacy 9481.619 kg/raw / k) and zero.
        let k = loadcell::LEGACY_RAW_TO_VOLTS;
        cfg.ch1 = loadcell::ChannelLinear {
            m: Some((9481.619 / k) as f32),
            b: Some(0.0),
        };
        cfg.ch1_zero_raw = Some(loadcell::legacy_raw_to_volts(0.0122373));
    }
    let mut ws_rx = state.ws_tx.subscribe();
    let mut warnings_rx = state.warnings_tx.subscribe();
    // A sender unique to this test keeps the global rail latch independent.
    let sender = "RAILTEST";
    let packet = |timestamp, raw: f32| {
        Packet::new(
            crate::telemetry_schema::data_type("KG1000"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender,
            timestamp,
            f32_payload(&[raw]),
        )
        .unwrap()
    };
    // DAQ code 0xB40000 at the ADC pin: 3.375 V, past the 2.4 V full scale.
    let rows = handle_packet(&state, &db_tx, &db_overflow, packet(500_000, 3.375)).await;
    assert_eq!(rows[0].data_type, "KG1000");
    assert_eq!(rows[0].values, vec![Some(3.375)]);
    let mut weights = Vec::new();
    while let Ok(row) = ws_rx.try_recv() {
        if row.data_type == loadcell::DERIVED_WEIGHT_DATA_TYPE {
            weights.push(row.values);
        }
    }
    assert_eq!(
        weights,
        vec![vec![None]],
        "a clipped input must not publish 1726 kg"
    );
    let mut recorded = Vec::new();
    while let Ok(item) = db_rx.try_recv() {
        if let DbQueueItem::Write(DbWrite::Telemetry {
            data_type,
            values_json,
            ..
        }) = item
        {
            recorded.push((data_type, values_json));
        }
    }
    assert!(
        recorded.iter().any(|(kind, values)| kind == "KG1000"
            && values.as_deref().is_some_and(|v| v.contains("3.375")))
    );
    assert!(
        recorded
            .iter()
            .any(|(kind, values)| kind == loadcell::DERIVED_WEIGHT_DATA_TYPE
                && values.as_deref() == Some("[null]"))
    );
    let warning = tokio::time::timeout(Duration::from_millis(100), warnings_rx.recv())
        .await
        .expect("a railed load cell should raise a warning")
        .unwrap();
    assert!(warning.message.contains("rail"), "{}", warning.message);
    handle_packet(&state, &db_tx, &db_overflow, packet(500_100, 3.375)).await;
    assert!(
        warnings_rx.try_recv().is_err(),
        "the same episode warns once"
    );
    // Back in range: a real weight is published again.
    handle_packet(
        &state,
        &db_tx,
        &db_overflow,
        packet(500_200, loadcell::legacy_raw_to_volts(0.0227373)),
    )
    .await;
    let mut last = None;
    while let Ok(row) = ws_rx.try_recv() {
        if row.data_type == loadcell::DERIVED_WEIGHT_DATA_TYPE {
            last = Some(row.values);
        }
    }
    let kg = last.unwrap()[0].unwrap();
    assert!((kg - 100.0).abs() < 0.5, "{kg}");
}
/// Publish one KG1000 sample from `sender`; the weights it published and
/// whether it raised a warning.
async fn kg1000_sample(
    state: &Arc<AppState>,
    sender: &str,
    timestamp: u64,
    value: f32,
) -> (Vec<Vec<Option<f32>>>, Option<String>) {
    let (db_tx, _db_rx) = mpsc::channel(64);
    let mut ws_rx = state.ws_tx.subscribe();
    let mut warnings_rx = state.warnings_tx.subscribe();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("KG1000"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        sender,
        timestamp,
        f32_payload(&[value]),
    )
    .unwrap();
    handle_packet(state, &db_tx, &test_db_overflow(), packet).await;
    let mut weights = Vec::new();
    while let Ok(row) = ws_rx.try_recv() {
        if row.data_type == loadcell::DERIVED_WEIGHT_DATA_TYPE {
            weights.push(row.values);
        }
    }
    let warning = warnings_rx.try_recv().ok().map(|w| w.message);
    (weights, warning)
}
#[tokio::test]
async fn daq_kg1000_rails_hold_at_the_2_2_v_reference() {
    // Hardware DAQ (or its firmware under FirmwareSimulator): ADC-pin volts.
    let _sim = crate::flight_sim::test_support::thread_sim(false);
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    // AMP2/AMP1 volts: the amplified inputs.
    *state.loadcell_calibration.lock().unwrap() =
        loadcell::LoadcellCalibrationFile::amp_inputs_for_test();
    {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        // The board's internal reference measures about 2.2 V until its repair.
        cfg.mcp_vref_v = 2.2;
        cfg.ch1 = loadcell::ChannelLinear {
            m: Some(545.8),
            b: Some(0.0),
        };
        cfg.ch1_zero_raw = Some(0.2126);
    }
    // In range: zero load (0.2126 V) and a 1 V thrust load.
    for (i, volts) in [0.2126_f32, 1.0, 2.19].into_iter().enumerate() {
        let (weights, warning) = kg1000_sample(&state, "RAIL22OK", 1_000 + i as u64, volts).await;
        assert_eq!(warning, None, "{volts} V is in range");
        assert!(
            weights.iter().all(|w| w[0].is_some()),
            "{volts} V: {weights:?}"
        );
    }
    // Low rail: the 0.0434 V amplifier floor; the sample the station saw.
    let (weights, warning) = kg1000_sample(&state, "RAIL22LOW", 2_000, 0.009_577_023).await;
    assert_eq!(weights, vec![vec![None]]);
    assert!(warning.is_some_and(|w| w.contains("ADC/amplifier rail")));
    // Top rail: the full-scale code at the configured 2.2 V reference.
    let (weights, warning) = kg1000_sample(&state, "RAIL22HIGH", 3_000, 2.2).await;
    assert_eq!(weights, vec![vec![None]]);
    assert!(warning.is_some_and(|w| w.contains("(2.2 V)")));
}
#[tokio::test]
async fn simulated_kg1000_in_kg_is_never_at_a_volt_rail() {
    // Testing mode's simulator publishes KG1000 in kg under an identity
    // calibration: an empty tank reads about 0 and a full one about 8.
    let _sim = crate::flight_sim::test_support::thread_sim(true);
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        cfg.ch1 = loadcell::ChannelLinear {
            m: Some(1.0),
            b: Some(0.0),
        };
        cfg.ch1_zero_raw = Some(0.0);
    }
    for (i, kg) in [0.0_f32, 0.009_577_023, 8.0].into_iter().enumerate() {
        let (weights, warning) = kg1000_sample(&state, "SIMRAIL", 1_000 + i as u64, kg).await;
        assert_eq!(warning, None, "{kg} kg from the simulator");
        assert!(
            weights.iter().all(|w| w[0].is_some()),
            "{kg} kg: {weights:?}"
        );
    }
}
#[tokio::test]
async fn daq_input_health_shows_the_block_records_and_warns_once_per_episode() {
    let (db_tx, mut db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    let mut warnings_rx = state.warnings_tx.subscribe();
    // Chamber no signal active (bit 7), one episode, CH6 at 0.012 V as in
    // the 2026-11-16 test fire; VMAIN healthy.
    // Version 3: the first ten words, then noise/drift (none yet), no
    // excitation monitor and zero frame-engine counters, then nothing
    // over range, VDDA 3.30 V and the station's 2.2 V reference.
    let words: [u32; 28] = [
        3 | 0x200,
        0x80 | (0x80 << 16),
        0,
        0,
        0,
        1 << 16,
        14_180 | (14_200 << 16),
        8 | (12 << 16),
        0xFFFF_FFFF,
        12_500 | (50 << 16),
        0x8000_FFFF,
        0x8000_FFFF,
        0x8000_FFFF,
        0x8000_FFFF,
        0xFFFF_FFFF,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        3_302 | (3_300 << 16),
        0,
        2_200 | (1 << 16),
    ];
    let packet = |timestamp| {
        Packet::new(
            crate::telemetry_schema::data_type("DAQ_INPUT_HEALTH"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "DAQ",
            timestamp,
            std::sync::Arc::from(
                words
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .collect::<Vec<u8>>(),
            ),
        )
        .unwrap()
    };
    handle_packet(&state, &db_tx, &db_overflow, packet(600_000)).await;
    let warning = tokio::time::timeout(Duration::from_millis(100), warnings_rx.recv())
        .await
        .expect("a dead chamber transducer raises a warning")
        .unwrap();
    assert!(
        warning.message.starts_with(
            "Chamber pressure transducer reads 0.01 V — no signal during the burn; check P4 wiring"
        ),
        "{}",
        warning.message
    );
    handle_packet(&state, &db_tx, &db_overflow, packet(601_000)).await;
    assert!(
        warnings_rx.try_recv().is_err(),
        "the same episode warns once"
    );
    let rows = state
        .network_health
        .lock()
        .unwrap()
        .snapshot(std::time::Instant::now(), false);
    let daq = rows.iter().find(|row| row.sender_id == "DAQ").unwrap();
    let input = daq
        .diagnostics
        .as_ref()
        .unwrap()
        .daq_input
        .as_ref()
        .unwrap();
    let chamber = input
        .faults
        .iter()
        .find(|f| f.key == "chamber_no_signal")
        .unwrap();
    assert!(chamber.active && chamber.episodes == 1);
    assert_eq!((input.chamber_mv, input.vmain_mv), (Some(12), Some(14_200)));
    assert_eq!(input.vdda_v, Some(crate::types::Volts(3.3)));
    assert!(input.adc_channels.is_empty());
    let mut recorded = false;
    while let Ok(item) = db_rx.try_recv() {
        if let DbQueueItem::Write(DbWrite::Telemetry { data_type, .. }) = item {
            recorded |= data_type == "DAQ_INPUT_HEALTH";
        }
    }
    assert!(recorded, "the raw report is kept in the recording");
}
#[tokio::test]
async fn re_zeroed_p6_kg50_fill_mass_reads_zero_at_the_new_zero() {
    // The 50 kg P6 calibration of December 2026 (docs/backend/calibration-rezero.md):
    // fit 14693.906 kg/V, -28.686523 kg; re-zeroed at 2.3790 mV, where the
    // fit reads 6.27 kg. Fill mass is m * (V - zero): 0 at the re-zero.
    let (db_tx, _) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    let mut cfg = loadcell::LoadcellCalibrationFile {
        kg50_input: loadcell::Kg50Input::P6Differential,
        ..Default::default()
    };
    cfg.extra_channels.insert(
        "kg50".into(),
        serde_json::from_value(serde_json::json!({
            "linear": {"m": 14693.906, "b": -28.686523}, "zero_raw": 0.0023790319,
            "points": [{"expected": 13.799809, "raw": 0.0029090384}],
            "fit": {"type": "linear"}, "fitted_mcp_vref_v": cfg.mcp_vref_v
        }))
        .unwrap(),
    );
    *state.loadcell_calibration.lock().unwrap() = cfg;
    let mut targets = state.fill_targets_snapshot();
    targets.fill_source = crate::fill_targets::FillSource::Kg50;
    state.set_fill_targets(targets);
    let overflow = test_db_overflow();
    for (ts, volts, kg) in [
        (200_000, 0.0023790319_f32, 0.0_f32),
        (200_050, 0.0023790319, 0.0),
        (200_100, 0.0032226066, 12.395),
    ] {
        let pkt = Packet::new(
            crate::telemetry_schema::data_type("DAQ_KG50_SELECTED"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            Board::DaqBoard.sender_id(),
            ts,
            f32_payload(&[1.0, volts]),
        )
        .unwrap();
        handle_packet(&state, &db_tx, &overflow, pkt).await;
        if kg == 0.0 {
            let mass = state
                .latest_fill_mass_kg
                .lock()
                .unwrap()
                .expect("fill mass");
            assert!(mass.abs() < 1e-3, "{mass}");
        } else {
            // Present and re-zeroed (the live filter may still be settling).
            let mass = state
                .latest_fill_mass_kg
                .lock()
                .unwrap()
                .expect("fill mass");
            assert!(mass > 0.0 && mass <= kg + 1e-3, "{mass}");
        }
    }
}
