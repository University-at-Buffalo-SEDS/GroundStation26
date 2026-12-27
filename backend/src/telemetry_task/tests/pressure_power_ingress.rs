//! Chamber, ox tank pressure and battery voltage ingress.

use super::*;

#[tokio::test]
async fn chamber_testfire_csv_joins_actual_recorded_rows_without_duplicates_or_old_pressure() {
    crate::mode_suite!(TestFire);
    let (db_tx, mut db_rx) = mpsc::channel(128);
    let state = test_app_state(db_tx.clone()).await;
    // DAQ_LOADCELL_CHAMBER carries KG1000 only while AMP1 is selected.
    *state.loadcell_calibration.lock().unwrap() =
        crate::loadcell::LoadcellCalibrationFile::amp_inputs_for_test();
    let directory = std::env::temp_dir().join(format!(
        "gs-chamber-csv-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let db_path = directory.join("samples.db");
    let csv_path = directory.join("samples.csv");
    let (db, _) = crate::telemetry_db::open_telemetry_db(&db_path)
        .await
        .unwrap();
    for (kind, source, values) in [
        ("KG1000", 100_u64, vec![1.0_f32]),
        ("DAQ_LOADCELL_CHAMBER", 200, vec![4.25, 1000.0, 5.0]),
        ("KG1000", 300, vec![2.0]),
        ("DAQ_LOADCELL_CHAMBER", 400, vec![3.0, f32::NAN, 5.0]),
    ] {
        let packet = Packet::new(
            crate::telemetry_schema::data_type(kind),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "DAQ",
            source,
            f32_payload(&values),
        )
        .unwrap();
        handle_packet(&state, &db_tx, &test_db_overflow(), packet).await;
    }
    let mut writes = Vec::new();
    while let Ok(DbQueueItem::Write(write)) = db_rx.try_recv() {
        writes.push(write);
    }
    insert_db_batch_once(&db, &writes).await.unwrap();
    let combined: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM telemetry WHERE data_type='DAQ_LOADCELL_CHAMBER'")
            .fetch_one(&db)
            .await
            .unwrap();
    let projected: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM telemetry WHERE data_type='COMBUSTION_CHAMBER_PRESSURE'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (combined, projected),
        (2, 1),
        "actual ingestion stored both valid representations but no invalid PT projection"
    );
    let received: i64 = sqlx::query_scalar(
        "SELECT timestamp_ms FROM telemetry WHERE data_type='COMBUSTION_CHAMBER_PRESSURE'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let expected_rx: String =
        sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%f', ? / 1000.0, 'unixepoch')")
            .bind(received)
            .fetch_one(&db)
            .await
            .unwrap();
    // Duplicate projections are the same observation, not extra samples.
    sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json) SELECT timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json FROM telemetry WHERE data_type IN ('COMBUSTION_CHAMBER_PRESSURE','COMBUSTION_CHAMBER_VOLTAGE')")
        .execute(&db).await.unwrap();
    // Equal clocks alone cannot join an unrelated original payload.
    sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json) SELECT timestamp_ms,source_timestamp_ms,sender_id,data_type,'[1234.0]','[255]' FROM telemetry WHERE data_type='COMBUSTION_CHAMBER_PRESSURE' LIMIT 1")
        .execute(&db).await.unwrap();
    db.close().await;
    let mut calibration = crate::loadcell::LoadcellCalibrationFile::amp_inputs_for_test();
    calibration.extra_channels.insert(
        "kg50".into(),
        crate::loadcell::GenericCalibrationChannel {
            linear: crate::loadcell::ChannelLinear {
                m: Some(1.0),
                b: Some(0.0),
            },
            ..Default::default()
        },
    );
    crate::test_fire_csv::export_recording_csv(db_path.to_str().unwrap(), &csv_path, &calibration)
        .await
        .unwrap();
    let csv = std::fs::read_to_string(&csv_path).unwrap();
    let header: Vec<_> = csv.lines().next().unwrap().split(',').collect();
    assert_eq!(
        header[..15].join(","),
        "Rx_Timestamp,Header,Seq,Timestamp,1000kg ADC (V),Tank Pressure Raw,Battery Voltage,CRC,1000kg Calibrated,Weight,Thrust,Tank Pressure Calibrated,50kg ADC (V),50kg Calibrated,ADC Temperature C"
    );
    assert_eq!(
        &header[15..19],
        &[
            "Chamber Pressure (psig)",
            "Chamber Connector Voltage (V)",
            "DAQ Input Voltage (V)",
            "DAQ Input Current (A)"
        ]
    );
    let data: Vec<Vec<_>> = csv
        .lines()
        .skip(3)
        .map(|line| line.split(',').collect())
        .collect();
    assert_eq!(
        data.len(),
        4,
        "one original loadcell sample each; combined and projection are not extra samples"
    );
    assert!(data.iter().all(|row| row.len() == 29));
    assert_eq!(&data[0][15..17], &["", ""], "absent pressure is not zero");
    assert_eq!(&data[1][15..17], &["1000", "5"]);
    assert_eq!(
        data[1][0], expected_rx,
        "actual PT packet receive clock retained"
    );
    assert_eq!(data[1][3], "200", "actual PT packet source clock retained");
    assert_eq!(
        data[1][4], "4.25",
        "recorded load-cell volts remain unchanged"
    );
    assert_eq!(
        &data[2][15..17],
        &["", ""],
        "previous PT must not carry into a later independent sample"
    );
    assert_eq!(data[2][3], "300");
    assert_eq!(
        &data[3][15..17],
        &["", ""],
        "invalid PT does not become a pressure or voltage measurement"
    );
    assert_eq!(
        data[3][4], "3",
        "invalid PT retains the independent loadcell sample"
    );
    // Conflicting values for the exact original sample cannot be resolved
    // by row order. Both PT columns must remain unknown, not last-writer-wins.
    let db = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display()))
        .await
        .unwrap();
    sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json) SELECT timestamp_ms,source_timestamp_ms,sender_id,data_type,'[999.0]',payload_json FROM telemetry WHERE data_type='COMBUSTION_CHAMBER_PRESSURE' AND payload_json != '[255]' LIMIT 1")
        .execute(&db).await.unwrap();
    db.close().await;
    crate::test_fire_csv::export_recording_csv(db_path.to_str().unwrap(), &csv_path, &calibration)
        .await
        .unwrap();
    let conflict_csv = std::fs::read_to_string(&csv_path).unwrap();
    let conflict_rows: Vec<Vec<_>> = conflict_csv
        .lines()
        .skip(3)
        .map(|line| line.split(',').collect())
        .collect();
    assert_eq!(conflict_rows.len(), 4);
    assert_eq!(
        &conflict_rows[1][15..17],
        &["", ""],
        "ambiguous same-packet PT is unknown"
    );
    assert_eq!(
        &conflict_rows[1][..15],
        &data[1][..15],
        "existing loadcell/calibration/clocks unchanged by PT ambiguity"
    );
    std::fs::remove_dir_all(directory).unwrap();
}
#[tokio::test]
async fn chamber_packet_keeps_loadcell_calibration_and_persists_pressure_with_both_clocks() {
    let (db_tx, mut db_rx) = mpsc::channel(16);
    let state = test_app_state(db_tx.clone()).await;
    // DAQ_LOADCELL_CHAMBER carries KG1000 only while AMP1 is selected.
    *state.loadcell_calibration.lock().unwrap() =
        crate::loadcell::LoadcellCalibrationFile::amp_inputs_for_test();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("DAQ_LOADCELL_CHAMBER"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "DAQ",
        987654,
        f32_payload(&[4.25, 1000.0, 5.0]),
    )
    .unwrap();
    // Exercise the DAQ's actual packed f32 triplet before backend ingestion.
    let packed = sedsnet::wire_format::pack_packet(&pkt);
    let pkt = sedsnet::wire_format::unpack_packet(&packed).unwrap();
    let rows = handle_packet(&state, &db_tx, &test_db_overflow(), pkt).await;
    let mut ws = state.ws_tx.subscribe();
    publish_received_telemetry_rows(&state, rows.clone());
    let mut broadcast = Vec::new();
    while let Ok(row) = ws.try_recv() {
        broadcast.push(row);
    }
    for kind in [
        "KG1000",
        "COMBUSTION_CHAMBER_PRESSURE",
        "COMBUSTION_CHAMBER_VOLTAGE",
    ] {
        assert!(
            broadcast.iter().any(|row| row.data_type == kind),
            "missing live {kind}"
        );
        assert!(
            state
                .recent_telemetry_snapshot()
                .iter()
                .any(|row| row.data_type == kind),
            "missing reconnect {kind}"
        );
    }
    assert!(rows.iter().any(
        |r| r.data_type == "COMBUSTION_CHAMBER_PRESSURE" && r.values == vec![Some(1000.0)]
    ));
    assert!(
        rows.iter()
            .any(|r| r.data_type == "KG1000" && r.values == vec![Some(4.25)])
    );
    let db = crate::telemetry_db::open_in_memory_telemetry_db()
        .await
        .unwrap();
    let mut writes = Vec::new();
    while let Ok(DbQueueItem::Write(write)) = db_rx.try_recv() {
        writes.push(write);
    }
    assert!(
        writes.len() >= 5,
        "combined,raw loadcell,derived mass,pressure,voltage"
    );
    insert_db_batch_once(&db, &writes).await.unwrap();
    let saved:(i64,i64,String,String,String)=sqlx::query_as(
        "SELECT timestamp_ms,source_timestamp_ms,sender_id,values_json,payload_json FROM telemetry WHERE data_type='COMBUSTION_CHAMBER_PRESSURE'")
        .fetch_one(&db).await.unwrap();
    assert!(saved.0 > 0);
    assert_eq!(saved.1, 987654);
    assert_eq!(saved.2, "DAQ");
    assert_eq!(
        serde_json::from_str::<Vec<f32>>(&saved.3).unwrap(),
        vec![1000.0]
    );
    assert!(!saved.4.is_empty());
    db.close().await;
}
#[tokio::test]
async fn kg1000_packet_emits_state_tab_loadcell_rows() {
    let (db_tx, mut db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    // This volts==kg numeric oracle owns its calibration (volts in the DAQ
    // ADC range, so it is not treated as clipped); do not inherit a
    // physical installation's saved fit from the stage runtime directory.
    *state.loadcell_calibration.lock().unwrap() = loadcell::LoadcellCalibrationFile::default();
    let db_overflow = test_db_overflow();
    let mut ws_rx = state.ws_tx.subscribe();

    let pkt = Packet::new(
        crate::telemetry_schema::data_type("KG1000"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        456_789,
        f32_payload(&[0.25]),
    )
    .expect("failed to build KG1000 packet");

    let row = handle_packet(&state, &db_tx, &db_overflow, pkt)
        .await
        .into_iter()
        .next()
        .expect("KG1000 packet should produce raw telemetry row");

    assert_eq!(row.data_type, loadcell::RAW_LOADCELL_DATA_TYPE_1000KG);
    assert_eq!(row.sender_id, Board::DaqBoard.sender_id());
    assert_eq!(row.values, vec![Some(0.25)]);

    let mut broadcast_rows = Vec::new();
    for _ in 0..1 {
        broadcast_rows.push(
            ws_rx
                .recv()
                .await
                .expect("derived loadcell rows should be broadcast"),
        );
    }
    broadcast_rows.sort_by(|a, b| a.data_type.cmp(&b.data_type));

    assert_eq!(
        broadcast_rows
            .iter()
            .map(|row| row.data_type.as_str())
            .collect::<Vec<_>>(),
        vec![loadcell::DERIVED_WEIGHT_DATA_TYPE]
    );
    assert_eq!(broadcast_rows[0].sender_id, Board::DaqBoard.sender_id());
    assert_eq!(broadcast_rows[0].values, vec![Some(0.25)]);
    assert_eq!(broadcast_rows[0].timestamp_ms, row.timestamp_ms);
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), None);

    let cache = state.recent_telemetry_snapshot();
    assert!(
        cache
            .iter()
            .any(|row| row.data_type == loadcell::DERIVED_WEIGHT_DATA_TYPE)
    );
    assert!(
        !cache
            .iter()
            .any(|row| row.data_type == loadcell::DERIVED_FILL_PERCENT_DATA_TYPE)
    );

    let mut db_types = Vec::new();
    for _ in 0..2 {
        match db_rx
            .recv()
            .await
            .expect("telemetry DB write should be queued")
        {
            DbQueueItem::Write(DbWrite::Telemetry { data_type, .. }) => {
                db_types.push(data_type);
            }
            other => panic!("unexpected DB item for KG1000 path: {other:?}"),
        }
    }
    db_types.sort();
    assert_eq!(
        db_types,
        vec![
            loadcell::RAW_LOADCELL_DATA_TYPE_1000KG.to_string(),
            loadcell::DERIVED_WEIGHT_DATA_TYPE.to_string(),
        ]
    );
}
#[tokio::test]
async fn kg1000_nonidentity_conversion_preserves_raw_row_and_calibrates_fill_mass() {
    let (db_tx, _) = mpsc::channel(16);
    let state = test_app_state(db_tx.clone()).await;
    let calibration = loadcell::LoadcellCalibrationFile {
        ch1: loadcell::ChannelLinear {
            m: Some(128.0),
            b: Some(1.5),
        },
        ch1_fit: None,
        ..Default::default()
    };
    *state.loadcell_calibration.lock().unwrap() = calibration;
    let mut targets = state.fill_targets_snapshot();
    targets.fill_source = crate::fill_targets::FillSource::Kg1000Absolute;
    targets.nitrous.target_mass_kg = 10.0;
    state.set_fill_targets(targets);
    let mut ws = state.ws_tx.subscribe();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("KG1000"),
        &[crate::telemetry_schema::endpoints::GROUND_STATION],
        Board::DaqBoard.sender_id(),
        456_789,
        f32_payload(&[0.0625]),
    )
    .unwrap();
    let raw = handle_packet(&state, &db_tx, &test_db_overflow(), packet).await;
    assert_eq!(raw[0].values, vec![Some(0.0625)]);
    assert_eq!(ws.try_recv().unwrap().values, vec![Some(9.5)]);
    assert_eq!(ws.try_recv().unwrap().values, vec![Some(95.0)]);
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), Some(9.5));
}
#[tokio::test]
async fn stable_raw_stream_with_physical_polynomial_load_does_not_bypass_auto_zero_limit() {
    let (db_tx, _) = mpsc::channel(4);
    let state = test_app_state(db_tx).await;
    // Exact fit/zero from the physical seed in the retained failed run.
    // A stable raw voltage is not a near-zero calibrated load.
    let calibration: loadcell::LoadcellCalibrationFile = serde_json::from_str(
        r#"{
            "ch1":{"m":-1568.1659,"b":-3.873501},
            "ch1_fit":{"type":"poly2","a":4922774.0,"b":-1568.1659,"c":-3.873501},
            "ch1_zero_raw":0.00023022853
        }"#,
    )
    .unwrap();
    assert!(loadcell::calibrated_weight_kg(&calibration, "KG1000", 0.1).unwrap() > 49_000.0);
    let original = serde_json::to_value(&calibration).unwrap();
    *state.loadcell_calibration.lock().unwrap() = calibration;
    let mut targets = state.fill_targets_snapshot();
    targets.fill_source = crate::fill_targets::FillSource::Kg1000Absolute;
    state.set_fill_targets(targets);
    {
        let mut zero = state.auto_zero.lock().unwrap();
        *zero = crate::auto_zero::Runtime::testing(true);
        for _ in 0..200 {
            zero.observe("KG1000", 0.1);
        }
    }
    assert!(
        crate::auto_zero::before_fill(&state, &TelemetryCommand::StartFill),
        "a stable but loaded physical calibration must intercept StartFill"
    );
    assert!(
        !state.auto_zero.lock().unwrap().pending(),
        "without an admitted fill continuation no automatic tare may be started"
    );
    assert_eq!(
        serde_json::to_value(&*state.loadcell_calibration.lock().unwrap()).unwrap(),
        original
    );
}
pub(super) async fn ox_tank_pressure_updates_latest_with_calibrated_value(wire_name: &str) {
    let (db_tx, mut db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    let mut ws_rx = state.ws_tx.subscribe();

    {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        cfg.iadc.m = Some(2.0);
        cfg.iadc.b = Some(5.0);
        cfg.iadc_fit = None;
    }

    let pkt = Packet::new(
        crate::telemetry_schema::data_type(wire_name),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        567_890,
        f32_payload(&[370.0]),
    )
    .expect("failed to build ox tank pressure packet");

    let row = handle_packet(&state, &db_tx, &db_overflow, pkt)
        .await
        .into_iter()
        .next()
        .expect("ox tank pressure packet should produce raw telemetry row");

    // Either wire name is published and recorded under the canonical name.
    assert_eq!(row.data_type, crate::telemetry_schema::OX_TANK_PRESSURE);
    assert_eq!(row.values, vec![Some(370.0)]);
    assert!(
        row.timestamp_ms > 567_890,
        "raw pressure row should use ground-station ingest time, not stale board timestamp"
    );
    let mut recorded = Vec::new();
    while let Ok(item) = db_rx.try_recv() {
        recorded.push(format!("{item:?}"));
    }
    assert!(
        recorded
            .iter()
            .any(|item| item.contains("\"OX_TANK_PRESSURE\"")),
        "raw row must be recorded under the canonical name: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .all(|item| !item.contains("FUEL_TANK_PRESSURE")),
        "legacy name must not be recorded: {recorded:?}"
    );

    let derived = ws_rx
        .recv()
        .await
        .expect("derived calibrated pressure row should be broadcast");
    assert_eq!(
        derived.data_type,
        loadcell::DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE
    );
    assert_eq!(derived.values, vec![Some(745.0)]);
    assert_eq!(derived.timestamp_ms, row.timestamp_ms);
    assert_eq!(*state.latest_ox_tank_pressure.lock().unwrap(), Some(745.0));
}
#[tokio::test]
async fn ox_tank_pressure_packet_updates_latest_with_calibrated_value() {
    ox_tank_pressure_updates_latest_with_calibrated_value("OX_TANK_PRESSURE").await;
}
#[tokio::test]
async fn legacy_fuel_tank_pressure_packet_is_canonicalized_to_ox_tank_pressure() {
    ox_tank_pressure_updates_latest_with_calibrated_value("FUEL_TANK_PRESSURE").await;
}
#[tokio::test]
async fn gateway_battery_voltage_packet_matches_fill_box_layout_sender() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    let mut ws_rx = state.ws_tx.subscribe();

    let pkt = Packet::new(
        crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GB",
        678_901,
        f32_payload(&[14.4]),
    )
    .expect("failed to build gateway BATTERY_VOLTAGE packet");

    let row = handle_packet(&state, &db_tx, &db_overflow, pkt)
        .await
        .into_iter()
        .next()
        .expect("gateway battery packet should produce raw telemetry row");

    assert_eq!(
        row.data_type,
        crate::telemetry_schema::data_type("BATTERY_VOLTAGE")
            .as_str()
            .to_string()
    );
    assert_eq!(row.sender_id, Board::GatewayBoard.sender_id());
    assert_eq!(row.values, vec![Some(14.4)]);
    assert!(
        row.timestamp_ms > 678_901,
        "gateway battery row should use ground-station ingest time, not stale board timestamp"
    );

    let mut derived_rows = Vec::new();
    for _ in 0..3 {
        derived_rows.push(
            ws_rx
                .recv()
                .await
                .expect("derived battery rows should be broadcast"),
        );
    }
    derived_rows.sort_by(|a, b| a.data_type.cmp(&b.data_type));

    assert_eq!(
        derived_rows
            .iter()
            .map(|row| row.data_type.as_str())
            .collect::<Vec<_>>(),
        vec![
            "FILL_BOX_POWER_DROP_RATE_V_PER_MIN",
            "FILL_BOX_POWER_PERCENT",
            "FILL_BOX_POWER_REMAINING_MINUTES",
        ]
    );
    assert!(derived_rows.iter().all(|row| row.sender_id == "GB"));
    assert!(
        derived_rows
            .iter()
            .all(|derived| derived.timestamp_ms == row.timestamp_ms)
    );
}
#[tokio::test]
async fn compact_power_sender_is_resolved_before_battery_grouping() {
    let (db_tx, _db_rx) = mpsc::channel(16);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    let mut ws_rx = state.ws_tx.subscribe();
    // The presentation mode is the runtime station mode.
    let expected_mode = crate::runtime_mode::current();
    assert_eq!(crate::station_mode::local_mode(), expected_mode);
    let selected_layout = crate::layout::load_layout().unwrap();
    assert_eq!(
        selected_layout.test_fire_mode,
        expected_mode == crate::station_mode::Mode::TestFire
    );
    let power_sources: Vec<_> = selected_layout
        .battery
        .sources
        .iter()
        .filter(|source| source.sender_id == "PB" && source.input_data_type == "BATTERY_VOLTAGE")
        .collect();
    if expected_mode == crate::station_mode::Mode::TestFire {
        assert!(
            power_sources.is_empty(),
            "standalone TestFire omits the AV-bay battery source"
        );
    } else {
        assert_eq!(
            power_sources.len(),
            1,
            "full layouts configure one PB battery source"
        );
        assert_eq!(power_sources[0].percent_data_type, "AV_BAY_BATTERY_PERCENT");
    }

    let ground_router = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    let power_router = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("PB"),
    ));
    let ground_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
    let power_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
    let ground_side = {
        let ground_peer = ground_peer.clone();
        ground_router.add_side_packed("rocket_comms", move |bytes| {
            let (peer, side) = ground_peer.lock().unwrap().clone().unwrap();
            peer.rx_packed_from_side(bytes, side)
        })
    };
    let power_side = {
        let power_peer = power_peer.clone();
        power_router.add_side_packed("can", move |bytes| {
            let (peer, side) = power_peer.lock().unwrap().clone().unwrap();
            peer.rx_packed_from_side(bytes, side)
        })
    };
    *ground_peer.lock().unwrap() = Some((power_router.clone(), power_side));
    *power_peer.lock().unwrap() = Some((ground_router.clone(), ground_side));
    state
        .topology_router
        .set(ground_router.clone())
        .expect("failed to install test topology router");
    power_router.announce_discovery().unwrap();
    power_router.process_all_queues_with_timeout(0).unwrap();
    let address = ground_router
        .resolve_hostname("PB")
        .expect("Power Board address was not learned")
        .address;

    let pkt = Packet::new(
        crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        &format!("@addr:{address}"),
        678_903,
        f32_payload(&[8.0]),
    )
    .expect("failed to build compact Power Board battery packet");

    let row = handle_packet(&state, &db_tx, &db_overflow, pkt)
        .await
        .into_iter()
        .next()
        .expect("battery packet should produce a raw row");
    assert_eq!(row.sender_id, "PB");

    // handle_packet has finished emitting rows. The selected standalone
    // TestFire layout omits AV-bay rows; mixed Testing/HITL layouts retain them.
    let mut derived_rows = Vec::new();
    while let Ok(derived) = ws_rx.try_recv() {
        assert_eq!(derived.sender_id, "PB");
        derived_rows.push(derived);
    }
    if expected_mode == crate::station_mode::Mode::TestFire {
        assert!(derived_rows.is_empty());
    } else {
        assert_eq!(derived_rows.len(), 6);
        assert!(
            derived_rows
                .iter()
                .any(|row| row.data_type == "AV_BAY_BATTERY_PERCENT")
        );
    }
}
#[tokio::test]
async fn fill_box_battery_voltage_below_thirteen_emits_latched_warning() {
    reset_fill_system_low_voltage_latch_for_tests();
    let (db_tx, _db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    let mut warnings_rx = state.warnings_tx.subscribe();

    let pkt = Packet::new(
        crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GB",
        678_902,
        f32_payload(&[12.9]),
    )
    .expect("failed to build gateway low BATTERY_VOLTAGE packet");

    let rows = handle_packet(&state, &db_tx, &db_overflow, pkt).await;
    assert_eq!(
        rows[0].data_type,
        crate::telemetry_schema::data_type("BATTERY_VOLTAGE")
            .as_str()
            .to_string()
    );

    let warning = tokio::time::timeout(Duration::from_millis(100), warnings_rx.recv())
        .await
        .expect("low fill-box voltage should emit a warning")
        .expect("warnings channel should remain open");
    assert_eq!(warning.message, FILL_SYSTEM_LOW_VOLTAGE_WARNING);

    let pkt = Packet::new(
        crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GW",
        678_903,
        f32_payload(&[12.8]),
    )
    .expect("failed to build gateway repeated low BATTERY_VOLTAGE packet");

    let _ = handle_packet(&state, &db_tx, &db_overflow, pkt).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(20), warnings_rx.recv())
            .await
            .is_err(),
        "low fill-box voltage warning should stay latched until voltage recovers"
    );
}
/// Rylan's "State unknown · GB" row: a Gateway Board just powered up sends
/// BATTERY_VOLTAGE on its boot clock before time sync. Above the low threshold
/// that is not an alert; below it the alarm still raises. Every condition time
/// is the station's receive clock, never the board's boot clock.
#[tokio::test]
async fn gateway_voltage_on_a_boot_clock_alerts_only_when_low_and_on_station_time() {
    reset_fill_system_low_voltage_latch_for_tests();
    let (db_tx, _db_rx) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let db_overflow = test_db_overflow();
    let key = crate::alert_conditions::Key::GatewayLowVoltage;
    let gb = |source_ms: u64, volts: f32| {
        Packet::new(
            crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GB",
            source_ms,
            f32_payload(&[volts]),
        )
        .unwrap()
    };
    let one_hour_uptime = 3_600_000;
    let records = |state: &AppState| state.alert_conditions.snapshot().records;

    // Healthy (in the 13-15 V hysteresis band) on a boot clock: no alert.
    let _ = handle_packet(&state, &db_tx, &db_overflow, gb(one_hour_uptime, 13.98)).await;
    assert!(records(&state).is_empty(), "{:?}", records(&state));
    assert_eq!(state.alert_conditions.current_state(key), None);
    // The board syncs and stays in band: still nothing.
    let now = get_current_timestamp_ms();
    let _ = handle_packet(&state, &db_tx, &db_overflow, gb(now, 13.85)).await;
    assert!(records(&state).is_empty(), "{:?}", records(&state));

    // Low on a boot clock still alarms, raised on the station clock.
    let before = get_current_timestamp_ms() as i64;
    let _ = handle_packet(
        &state,
        &db_tx,
        &db_overflow,
        gb(one_hour_uptime + 1_000, 12.5),
    )
    .await;
    let after = get_current_timestamp_ms() as i64;
    let raised = records(&state);
    assert_eq!(raised.len(), 1);
    assert_eq!(
        raised[0].state,
        crate::alert_conditions::ConditionState::Active
    );
    assert!(
        (before..=after).contains(&raised[0].raised_at_ms),
        "raised at {} is not station time {before}..={after}",
        raised[0].raised_at_ms
    );
    // Recovery on a boot clock cannot be proven; the alert stays, on station time.
    let _ = handle_packet(
        &state,
        &db_tx,
        &db_overflow,
        gb(one_hour_uptime + 2_000, 16.0),
    )
    .await;
    let held = records(&state);
    assert_eq!(
        held[0].state,
        crate::alert_conditions::ConditionState::Unknown
    );
    assert!(held[0].updated_at_ms >= after);
    // The board syncs while still in the 13-15 V band: the real low holds
    // (hysteresis), as Active with a current message, not a stale-clock one.
    let now = get_current_timestamp_ms();
    let _ = handle_packet(&state, &db_tx, &db_overflow, gb(now, 14.0)).await;
    let synced = records(&state);
    assert_eq!(
        synced[0].state,
        crate::alert_conditions::ConditionState::Active
    );
    assert_eq!(synced[0].message, "Fill system battery voltage low");
    // Synced recovery resolves it, again on station time.
    let now = get_current_timestamp_ms();
    let _ = handle_packet(&state, &db_tx, &db_overflow, gb(now, 16.0)).await;
    let resolved = records(&state);
    assert_eq!(
        resolved[0].state,
        crate::alert_conditions::ConditionState::Resolved
    );
    assert!(
        resolved[0]
            .resolved_at_ms
            .is_some_and(|at| at >= now as i64 - 5)
    );
}
