// BOARD_HEALTH word 6 bit 20 (service fault 0x10: the board's router refused
// its urgent safety-type declaration) through the actual ingress: one warning
// row per board that reports the bit (GB, DAQ, AB, VB, PB, RF, FC), resolved when that
// board reports it clear. Information only.
use crate::alert_conditions::{BoardKey, ConditionState, Key, Record, Severity};

const SET: u32 = 0x10 << 16;

/// One BOARD_HEALTH from `sender` with header `stamp` and `uptime_s` of uptime.
async fn health(
    state: &std::sync::Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    sender: &str,
    word6: u32,
    stamp: u64,
    uptime_s: u32,
) {
    let mut words = [0u32; 24];
    words[0] = 1;
    words[2] = uptime_s * 1000;
    words[4] = 1000;
    words[6] = word6;
    let bytes: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("BOARD_HEALTH"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        sender,
        stamp,
        bytes.into(),
    )
    .unwrap();
    assert!(
        handle_packet(state, db_tx, &test_db_overflow(), packet)
            .await
            .is_empty(),
        "no command or reply from a health report"
    );
}

fn row(state: &AppState, board: BoardKey) -> Option<Record> {
    state
        .alert_conditions
        .snapshot()
        .records
        .into_iter()
        .find(|r| r.key == Key::SafetyTypesNotUrgent(board).wire())
}

fn safety_rows(state: &AppState) -> Vec<Record> {
    state
        .alert_conditions
        .snapshot()
        .records
        .into_iter()
        .filter(|r| r.key.starts_with("safety_types_not_urgent:"))
        .collect()
}

#[tokio::test]
async fn safety_declaration_fault_raises_and_clears_one_warning_per_board() {
    let (db_tx, _db_rx) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let mut t = 1_000u64;
    let mut next = || {
        t += 1_000;
        t
    };

    health(&state, &db_tx, "VB", 0, next(), 1).await;
    health(&state, &db_tx, "AB", 5, next(), 1).await;
    assert!(safety_rows(&state).is_empty(), "a clear opens no row");

    health(&state, &db_tx, "VB", SET | 5, next(), 2).await;
    let vb = row(&state, BoardKey::Vb).expect("VB warning");
    assert_eq!(
        (vb.state, vb.severity, vb.source.as_str()),
        (ConditionState::Active, Severity::Warning, "VB")
    );
    assert_eq!(
        vb.message,
        "VB: Safety message types not registered as urgent (retrying)"
    );
    assert!(row(&state, BoardKey::Ab).is_none(), "per board");

    health(&state, &db_tx, "GW", SET, next(), 2).await;
    assert_eq!(row(&state, BoardKey::Gb).unwrap().state, ConditionState::Active);
    health(&state, &db_tx, "VB", SET, next(), 3).await;
    assert_eq!(row(&state, BoardKey::Vb).unwrap().occurrence_id, vb.occurrence_id);

    health(&state, &db_tx, "VB", 5, next(), 4).await;
    let vb = row(&state, BoardKey::Vb).unwrap();
    assert_eq!(vb.state, ConditionState::Resolved);
    assert_eq!(row(&state, BoardKey::Gb).unwrap().state, ConditionState::Active);
    let health_rows = state
        .network_health
        .lock()
        .unwrap()
        .snapshot(std::time::Instant::now(), false);
    let faults = |id: &str| {
        health_rows
            .iter()
            .find(|b| b.sender_id == id)
            .and_then(|b| b.diagnostics.as_ref())
            .map(|d| d.service_faults.clone())
            .unwrap()
    };
    assert!(faults("VB").is_empty());
    assert_eq!(
        faults("GB"),
        ["Safety message types not registered as urgent (retrying)"]
    );

    health(&state, &db_tx, "GW", 0, next(), 3).await;
    assert_eq!(row(&state, BoardKey::Gb).unwrap().state, ConditionState::Resolved);
    health(&state, &db_tx, "VB", SET, next(), 5).await;
    assert_ne!(
        row(&state, BoardKey::Vb).unwrap().occurrence_id,
        vb.occurrence_id,
        "a recurrence is a new occurrence"
    );
    assert!(
        safety_rows(&state)
            .iter()
            .all(|r| r.severity == Severity::Warning),
        "never an error"
    );
}

/// RF and FC report the bit like the other boards (TELEMETRY_SERVICE_SAFETY
/// 0x10; RF next to its own service bits 0..3, FC from its SEDSnet 11.1
/// build): one warning per board, cleared by that board's next clear report.
/// Normal mode: a test fire leaves both rows out (below).
#[tokio::test]
async fn rf_and_fc_safety_declaration_faults_raise_and_clear_their_warnings() {
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Normal);
    let (db_tx, _db_rx) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    for board in [BoardKey::Rf, BoardKey::Fc] {
        assert_eq!(
            Key::from_wire(&format!("safety_types_not_urgent:{}", board.sender())),
            Some(Key::SafetyTypesNotUrgent(board))
        );
    }
    assert_eq!(Key::from_wire("safety_types_not_urgent:GS"), None, "the station");
    health(&state, &db_tx, "RF", 0x01 << 16, 2_000, 1).await;
    health(&state, &db_tx, "FC", 0, 2_000, 1).await;
    assert!(safety_rows(&state).is_empty(), "bits 0..3 or a clear open no row");

    health(&state, &db_tx, "RF", SET | (0x01 << 16), 3_000, 2).await;
    let rf = row(&state, BoardKey::Rf).expect("RF warning");
    assert_eq!(
        (rf.state, rf.severity, rf.source.as_str()),
        (ConditionState::Active, Severity::Warning, "RF")
    );
    assert_eq!(
        rf.message,
        "RF: Safety message types not registered as urgent (retrying)"
    );
    assert!(row(&state, BoardKey::Fc).is_none(), "per board");

    health(&state, &db_tx, "FC", SET, 3_000, 2).await;
    let fc = row(&state, BoardKey::Fc).expect("FC warning");
    assert_eq!(
        (fc.state, fc.severity, fc.source.as_str()),
        (ConditionState::Active, Severity::Warning, "FC")
    );
    assert_eq!(safety_rows(&state).len(), 2);

    health(&state, &db_tx, "RF", 0, 4_000, 3).await;
    assert_eq!(row(&state, BoardKey::Rf).unwrap().state, ConditionState::Resolved);
    assert_eq!(row(&state, BoardKey::Fc).unwrap().state, ConditionState::Active);
    health(&state, &db_tx, "FC", 0, 4_000, 3).await;
    assert_eq!(row(&state, BoardKey::Fc).unwrap().state, ConditionState::Resolved);
}

/// A late "set" (header stamp older than the last report used) cannot reopen
/// a cleared row; a reboot (uptime back to near zero, boot clock) still counts.
#[tokio::test]
async fn a_late_set_report_does_not_reopen_the_row_but_a_reboot_counts() {
    let (db_tx, _db_rx) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    const UTC: u64 = 1_800_000_000_000;
    health(&state, &db_tx, "DAQ", SET, UTC + 5_000, 60).await;
    health(&state, &db_tx, "DAQ", 0, UTC + 10_000, 65).await;
    let cleared = row(&state, BoardKey::Daq).unwrap();
    assert_eq!(cleared.state, ConditionState::Resolved);

    // Delivered late: taken before the clear, arrives after it.
    health(&state, &db_tx, "DAQ", SET, UTC + 7_000, 62).await;
    let after = row(&state, BoardKey::Daq).unwrap();
    assert_eq!(after.state, ConditionState::Resolved, "late set ignored");
    assert_eq!(after.occurrence_id, cleared.occurrence_id);
    // Same stamp again is not older: used.
    health(&state, &db_tx, "DAQ", 0, UTC + 10_000, 65).await;

    // The board rebooted: boot clock (not UTC) and 2 s of uptime.
    health(&state, &db_tx, "DAQ", SET, 2_000, 2).await;
    let rebooted = row(&state, BoardKey::Daq).unwrap();
    assert_eq!(rebooted.state, ConditionState::Active, "a new boot counts");
    assert_ne!(rebooted.occurrence_id, cleared.occurrence_id);
    // Its next report in the same boot clears it as usual.
    health(&state, &db_tx, "DAQ", 0, 7_000, 7).await;
    assert_eq!(row(&state, BoardKey::Daq).unwrap().state, ConditionState::Resolved);
}

/// Test fire: the fill-side boards' rows are raised and cleared as in every
/// mode; PB, RF and FC (AV bay) are left out of the test-fire view.
#[tokio::test]
async fn test_fire_ingress_keeps_fill_side_rows_and_leaves_out_the_av_bay() {
    let _mode =
        crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::TestFire);
    let (db_tx, _db_rx) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    health(&state, &db_tx, "VB", SET, 2_000, 1).await;
    health(&state, &db_tx, "PB", SET, 2_000, 1).await;
    health(&state, &db_tx, "RF", SET, 2_000, 1).await;
    health(&state, &db_tx, "FC", SET, 2_000, 1).await;
    assert_eq!(row(&state, BoardKey::Vb).unwrap().state, ConditionState::Active);
    assert!(row(&state, BoardKey::Pb).is_none(), "AV bay left out in a test fire");
    assert!(row(&state, BoardKey::Rf).is_none(), "AV bay left out in a test fire");
    assert!(row(&state, BoardKey::Fc).is_none(), "AV bay left out in a test fire");
    health(&state, &db_tx, "VB", 0, 3_000, 2).await;
    assert_eq!(row(&state, BoardKey::Vb).unwrap().state, ConditionState::Resolved);
}
