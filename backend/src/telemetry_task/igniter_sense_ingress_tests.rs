// Included in the existing actual telemetry-task test fixture; no hardware sends.
#[tokio::test]
async fn igniter_sense_actual_wire_ingress_records_original_signal_and_exact_metadata() {
    let (db_tx, mut db_rx) = mpsc::channel(64);
    let (state, mut commands) = test_app_state_with_cmd_rx(db_tx.clone()).await;
    let overflow = test_db_overflow();
    let now = recording_network_utc_ms()
        .and_then(|n| n.try_into().ok())
        .unwrap_or_else(get_current_timestamp_ms);
    let words = [
        1_u32,
        11,
        u32::MAX - 1,
        0xfedcba98,
        u32::MAX - 2,
        500,
        0,
        2048,
        3300,
        20,
        100,
        1,
    ];
    let payload: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    let make = |sender: &str| {
        Packet::new(
            crate::telemetry_schema::data_type("AB_IGNITER_SENSE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender,
            now,
            payload.clone().into(),
        )
        .unwrap()
    };
    let original = make("AB");
    let packed = sedsnet::wire_format::pack_packet(&original);
    let decoded = sedsnet::wire_format::unpack_packet(&packed).unwrap();
    assert_eq!(decoded.data_as_u32().unwrap(), words);
    let rows = handle_packet(&state, &db_tx, &overflow, decoded).await;
    let status = rows
        .iter()
        .find(|row| row.data_type == "IGNITER_SENSE_STATUS")
        .unwrap();
    assert_eq!(status.values.len(), 14);
    assert_eq!(status.values[3], Some(1.0));
    let observed_utc =
        status.values[10..14]
            .iter()
            .enumerate()
            .fold(0_u64, |clock, (at, value)| {
                let word = value.unwrap();
                assert!(word.is_finite() && word.fract() == 0.0 && (0.0..=65535.0).contains(&word));
                clock | ((word as u64) << (at * 16))
            });
    assert!(
        observed_utc.abs_diff(now) < 1000,
        "derived status must retain exact backend observation UTC"
    );
    let signal = rows
        .iter()
        .find(|row| row.data_type == "IGNITER_SENSE_SIGNAL")
        .unwrap();
    assert_eq!(signal.timestamp_ms, now as i64 - 20);
    assert_eq!(signal.values[0], Some(2048.0));
    assert!((signal.values[1].unwrap() - 1.6504).abs() < 0.001);
    assert!(
        (signal.values[2].unwrap() + 17.89).abs() < 0.05,
        "mid-rail (1.65 V) is ~18 A below the fitted sensor's 2.4447 V idle zero"
    );
    assert_eq!(
        &signal.values[3..],
        &[
            Some(65534.0),
            Some(65535.0),
            Some(47768.0),
            Some(65244.0),
            Some(65533.0),
            Some(65535.0)
        ]
    );
    let mut raw = false;
    let mut stored_signal = false;
    while let Ok(item) = db_rx.try_recv() {
        if let DbQueueItem::Write(DbWrite::Telemetry {
            data_type,
            values_json,
            payload_json,
            source_timestamp_ms,
            ..
        }) = item
        {
            if data_type == "AB_IGNITER_SENSE" {
                assert!(values_json.is_none());
                assert_eq!(
                    serde_json::from_str::<Vec<u8>>(&payload_json).unwrap(),
                    payload
                );
                raw = true;
            } else if data_type == "IGNITER_SENSE_SIGNAL" {
                let values: Vec<Option<f32>> = serde_json::from_str(&values_json.unwrap()).unwrap();
                assert!(values[2].is_some());
                assert_eq!(source_timestamp_ms, Some(now as i64 - 20));
                stored_signal = true;
            }
        }
    }
    assert!(
        raw && stored_signal,
        "recording must retain exact wire and measured rows"
    );
    let duplicate = make("AB");
    assert_ne!(duplicate.packet_id(), original.packet_id());
    let rows = handle_packet(&state, &db_tx, &overflow, duplicate).await;
    assert!(
        rows.iter()
            .all(|row| row.data_type != "IGNITER_SENSE_SIGNAL"),
        "new packet nonce is not a new ADC sample"
    );
    assert!(
        handle_packet(&state, &db_tx, &overflow, make("RF"))
            .await
            .is_empty()
    );
    *state.state.lock().unwrap() = FlightState::Launch;
    let mut fault = words;
    fault[1] |= 16;
    fault[4] = 1;
    fault[5] += 50;
    let packet = Packet::new(
        crate::telemetry_schema::data_type("AB_IGNITER_SENSE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "AB",
        now,
        fault
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>()
            .into(),
    )
    .unwrap();
    let rows = handle_packet(&state, &db_tx, &overflow, packet).await;
    assert_eq!(
        rows.iter()
            .find(|row| row.data_type == "IGNITER_SENSE_STATUS")
            .unwrap()
            .values[0],
        Some(3.0)
    );
    assert_eq!(*state.state.lock().unwrap(), FlightState::Launch);
    assert!(
        commands.try_recv().is_err(),
        "read-only sense/ADC errors emit no commands"
    );
}

/// Feeds AB_IGNITER_SENSE samples with the given raw counts through the
/// actual ingress, each a new scan sequence.
async fn feed_igniter_counts(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    sequence: &mut u32,
    counts: &[u32],
) {
    feed_igniter_counts_at_vdda(state, db_tx, sequence, counts, 3300).await;
}

/// As `feed_igniter_counts`, with the packet's VDDA (mV).
async fn feed_igniter_counts_at_vdda(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    sequence: &mut u32,
    counts: &[u32],
    vdda_mv: u32,
) {
    let overflow = test_db_overflow();
    let now = recording_network_utc_ms()
        .and_then(|n| n.try_into().ok())
        .unwrap_or_else(get_current_timestamp_ms);
    for &raw in counts {
        *sequence += 1;
        let words = [1_u32, 11, 7, 0, *sequence, 1_000 + *sequence * 200, 0, raw, vdda_mv, 20, 100, 1];
        let packet = Packet::new(
            crate::telemetry_schema::data_type("AB_IGNITER_SENSE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "AB",
            now,
            words
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
                .into(),
        )
        .unwrap();
        let rows = handle_packet(state, db_tx, &overflow, packet).await;
        assert!(rows.iter().any(|row| row.data_type == "IGNITER_SENSE_SIGNAL"));
    }
}

fn igniter_fired_notices(state: &AppState) -> Vec<String> {
    state
        .notifications_snapshot()
        .into_iter()
        .map(|n| n.message)
        .filter(|m| m.starts_with("Igniter fired"))
        .collect()
}

#[tokio::test]
async fn igniter_fire_with_current_rise_raises_one_info_notification() {
    let (db_tx, _db_rx) = mpsc::channel(256);
    let (state, mut commands) = test_app_state_with_cmd_rx(db_tx.clone()).await;
    let mut sequence = 0;
    // Idle at mid-rail with a few counts of noise, then the fire, then the
    // firing current: 215 counts at VDDA 3.3 V is 173 mV, 3.9 A at 44.4 mV/A.
    feed_igniter_counts(&state, &db_tx, &mut sequence, &[2048, 2050, 2046, 2049, 2047]).await;
    crate::igniter_fire_confirm::note_fire(&state, crate::igniter_fire_confirm::Evidence::IgniterCommand);
    feed_igniter_counts(&state, &db_tx, &mut sequence, &[2049, 2263, 2263, 2263, 2263]).await;
    let notices = igniter_fired_notices(&state);
    assert_eq!(notices, ["Igniter fired: current rose to 3.9 A (estimated)"]);
    let notice = state
        .notifications_snapshot()
        .into_iter()
        .find(|n| n.message.starts_with("Igniter fired"))
        .unwrap();
    assert!(!notice.persistent, "an information popup that auto-dismisses");
    assert_eq!((notice.action_label, notice.action_cmd), (None, None));
    assert!(commands.try_recv().is_err(), "display only: no command");
}

#[tokio::test]
async fn igniter_fire_without_rise_rise_without_fire_and_noise_raise_nothing() {
    let (db_tx, _db_rx) = mpsc::channel(256);
    // Fired, but the current never rises (open igniter circuit).
    let (state, _commands) = test_app_state_with_cmd_rx(db_tx.clone()).await;
    let mut sequence = 0;
    feed_igniter_counts(&state, &db_tx, &mut sequence, &[2048; 5]).await;
    crate::igniter_fire_confirm::note_fire(&state, crate::igniter_fire_confirm::Evidence::IgniterCommand);
    feed_igniter_counts(&state, &db_tx, &mut sequence, &[2049, 2047, 2050, 2048, 2046, 2049]).await;
    assert!(igniter_fired_notices(&state).is_empty());
    // A current rise nobody commanded.
    let (state, _commands) = test_app_state_with_cmd_rx(db_tx.clone()).await;
    let mut sequence = 0;
    feed_igniter_counts(&state, &db_tx, &mut sequence, &[2048, 2048, 2048, 2263, 2263, 2263]).await;
    assert!(igniter_fired_notices(&state).is_empty());
    // Fired, with only noise and one-sample spikes on the sense line.
    let (state, _commands) = test_app_state_with_cmd_rx(db_tx.clone()).await;
    let mut sequence = 0;
    feed_igniter_counts(&state, &db_tx, &mut sequence, &[2048, 2058, 2038, 2048]).await;
    crate::igniter_fire_confirm::note_fire(&state, crate::igniter_fire_confirm::Evidence::IgniterCommand);
    feed_igniter_counts(
        &state,
        &db_tx,
        &mut sequence,
        &[2080, 2016, 2200, 2048, 2200, 2079, 2017, 4095, 2048],
    )
    .await;
    assert!(igniter_fired_notices(&state).is_empty());
}

/// The station's recorded messages (the recording's `messages` table).
fn recorded_messages(db_rx: &mut mpsc::Receiver<DbQueueItem>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(item) = db_rx.try_recv() {
        if let DbQueueItem::Write(DbWrite::Message { message, .. }) = item {
            out.push(message);
        }
    }
    out
}

fn igniter_notices(state: &AppState) -> Vec<String> {
    state
        .notifications_snapshot()
        .into_iter()
        .map(|n| n.message)
        .filter(|m| m.starts_with("Igniter fire"))
        .collect()
}

/// The firmware simulator's AB sense model (FirmwareSimulator
/// src/bay/native_plant.rs: ADC1 rank 3 reads 20 counts with the igniter
/// off and 3000 with its drive enable on; the shim's VREFINT reads its
/// calibration value, so VDDA is 3.000 V). Its idle level is nowhere near the
/// board's 2911 counts, but the confirmation works on the rise from idle.
/// The attempt and its outcome are recorded as messages as well as shown.
#[tokio::test]
async fn firmware_sim_igniter_sense_confirms_the_fire_and_records_the_attempt() {
    let (db_tx, mut db_rx) = mpsc::channel(1024);
    let (state, mut commands) = test_app_state_with_cmd_rx(db_tx.clone()).await;
    let mut sequence = 0;
    feed_igniter_counts_at_vdda(&state, &db_tx, &mut sequence, &[20; 5], 3000).await;
    crate::igniter_fire_confirm::note_fire(&state, crate::igniter_fire_confirm::Evidence::Launch);
    // The AB reports its igniter on with the current: the same attempt.
    feed_igniter_counts_at_vdda(&state, &db_tx, &mut sequence, &[20, 3000], 3000).await;
    crate::igniter_fire_confirm::note_fire(&state, crate::igniter_fire_confirm::Evidence::BoardReport);
    feed_igniter_counts_at_vdda(&state, &db_tx, &mut sequence, &[3000, 3000, 20, 20], 3000).await;
    let rise = crate::igniter_sense::estimated_amps(3000.0, Some(3.0))
        - crate::igniter_sense::estimated_amps(20.0, Some(3.0));
    let fired = format!("Igniter fired: current rose to {rise:.1} A (estimated)");
    let expected = [
        "Igniter fire attempt: Launch command sent; watching the igniter current for 16 s".to_string(),
        fired,
    ];
    assert_eq!(igniter_notices(&state), expected);
    assert!(rise > 40.0, "{rise} A");
    let recorded: Vec<String> = recorded_messages(&mut db_rx)
        .into_iter()
        .filter(|m| m.starts_with("Igniter fire"))
        .collect();
    assert_eq!(recorded, expected);
    assert!(commands.try_recv().is_err(), "display only: no command");
}
