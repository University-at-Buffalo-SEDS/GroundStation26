use super::*;
fn frame(state: &AppState, nonce: u64, mode: u8, result: u8) -> [u8; 40] {
    let mut bytes = [0; 40];
    bytes[0] = 1;
    bytes[1] = result;
    bytes[2] = mode;
    bytes[3] = 5;
    bytes[4..12].copy_from_slice(&nonce.to_le_bytes());
    bytes[12..20].copy_from_slice(&7u64.to_le_bytes());
    bytes[20..24].copy_from_slice(&3u32.to_le_bytes());
    bytes[24..32].copy_from_slice(&state.plumbing_drive.issuer.to_le_bytes());
    bytes
}
fn context(state: &AppState, nonce: u64, mode: Option<Mode>) {
    state
        .plumbing_drive
        .inner
        .lock()
        .unwrap()
        .requests
        .push_back(Context {
            request: Request {
                mode,
                nonce,
                generation: 7,
                epoch: 3,
                issuer: state.plumbing_drive.issuer,
            },
            sent: Moment::now(),
            complete: false,
            recovery_generation: crate::gse::automatic_generation(state),
            desired_revision: 0,
        });
}
fn deliver(state: &AppState, sender: &str, bytes: &[u8]) {
    let packet = Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        sender,
        1,
        Arc::from(bytes),
    )
    .unwrap();
    receive_status(state, &packet);
}
#[tokio::test]
async fn wrong_sender_nonce_or_payload_never_confirms_a_selection() {
    let state = crate::state::tests::test_app_state().await;
    context(&state, 9, None);
    deliver(&state, "VB", &frame(&state, 9, 0, 0));
    deliver(&state, "AB", &frame(&state, 8, 0, 0));
    assert!(
        Packet::new(
            crate::telemetry_schema::data_type(STATUS_TYPE),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "AB",
            1,
            Arc::from(&frame(&state, 9, 0, 0)[..39])
        )
        .is_err()
    );
    assert!(
        state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .observed
            .is_none()
    );
    deliver(&state, "AB", &frame(&state, 9, 0, 0));
    let value = view(&state, true);
    assert_eq!(value["board"]["mode"], "stepper");
    assert_eq!(value["board"]["fresh"], true);
    assert_eq!(value["board"]["capabilities"]["h_bridge"], false);
}
#[tokio::test]
async fn duplicate_reply_cannot_slide_freshness_or_replace_actual_state() {
    let state = crate::state::tests::test_app_state().await;
    context(&state, 9, None);
    deliver(&state, "AB", &frame(&state, 9, 0, 0));
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        let observed = inner.observed.as_mut().unwrap();
        observed.after.wall -= std::time::Duration::from_millis(6_000);
        if let Some(model) = observed.after.model.as_mut() {
            *model = model.checked_sub(6_000).unwrap_or(u64::MAX);
        }
    }
    deliver(&state, "AB", &frame(&state, 9, 2, 0));
    let value = view(&state, true);
    assert_eq!(value["board"]["fresh"], false);
    assert_eq!(value["board"]["mode"], "stepper");
    assert!(motion_ready(&state).is_err());
}
#[tokio::test]
async fn pending_or_superseded_setting_cannot_enable_motion_and_fresh_query_can_reconcile() {
    let state = crate::state::tests::test_app_state().await;
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        inner.desired.mode = 2;
        inner.pending_setting = Some(9);
    }
    context(&state, 9, Some(Mode::Auxiliary));
    deliver(&state, "AB", &frame(&state, 9, 2, 1));
    assert_eq!(view(&state, true)["pending"], true);
    assert!(motion_ready(&state).is_err());
    let mut wrong_epoch = frame(&state, 9, 2, 0);
    wrong_epoch[20..24].copy_from_slice(&4u32.to_le_bytes());
    deliver(&state, "AB", &wrong_epoch);
    assert!(motion_ready(&state).is_err());
    context(&state, 10, None);
    deliver(&state, "AB", &frame(&state, 10, 2, 0));
    assert_eq!(view(&state, true)["pending"], false);
    assert!(motion_ready(&state).is_ok());
    assert_eq!(completion_timeout_ms(&state), 30_000);
}
#[tokio::test]
async fn io_metadata_allows_explicit_retry_context_but_never_motion_or_automatic_repair() {
    let state = crate::state::tests::test_app_state().await;
    context(&state, 9, None);
    deliver(&state, "AB", &frame(&state, 9, 255, 6));
    let value = view(&state, true);
    assert_eq!(value["board"]["fresh"], true);
    assert_eq!(value["board"]["ready"], false);
    assert!(motion_ready(&state).is_err());
    assert!(!state.plumbing_drive.path.exists());
}
#[tokio::test]
async fn stale_recovery_generation_refuses_before_any_settings_file_mutation() {
    let state = crate::state::tests::test_app_state().await;
    let generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let body = SettingsRequest {
        mode: "auxiliary".into(),
        expected_generation: "0000000000000007".into(),
        expected_epoch: 3,
        backend_instance: format!("{:016x}", state.plumbing_drive.issuer),
        expected_revision: 0,
        expected_reset_epoch: format!("{:016x}", generation + 1),
        release_stepper: true,
    };
    let error = apply_settings(
        &state,
        body,
        generation + 1,
        crate::network_stamp::Stamp::new(0, 1000),
        crate::gse::plumbing_admission_ticket(&state),
    )
    .unwrap_err();
    assert_eq!(error.0, StatusCode::CONFLICT);
    assert!(!state.plumbing_drive.path.exists());
    assert_eq!(
        state
            .operator_dispatch_inflight
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
}
/// After a 4 h network clock step back, a retraction requested after the
/// drive selection still follows it (no needs_check); one stamped before
/// the selection does not. Journals and selections written before
/// SEDSnet 6 read as epoch 0.
#[test]
fn retraction_after_a_backward_step_follows_the_selection() {
    let selected = 1_800_000_000_000u64;
    let desired = Desired {
        version: 1,
        mode: 2,
        revision: 4,
        source_ms: selected,
        source_epoch: 3,
    };
    let record = |epoch: u16, ms: u64| motion_journal::Record {
        version: 1,
        original_utc_ms: ms,
        original_epoch: epoch,
        mode: 2,
        mode_revision: 4,
        boot: 7,
        epoch: 2,
        generation: 1,
        manual_epoch: 0,
        observed_manual_epoch: 0,
    };
    let after_step = record(4, selected - 4 * 3_600_000 + 60_000);
    assert!(retraction_follows_selection(&after_step, &desired));
    assert!(!retraction_follows_selection(
        &record(3, selected - 1),
        &desired
    ));
    let legacy: motion_journal::Record = serde_json::from_value(serde_json::json!({
        "version": 1, "original_utc_ms": 5, "mode": 2, "mode_revision": 4, "boot": 7,
        "epoch": 2, "generation": 1, "manual_epoch": 0, "observed_manual_epoch": 0
    }))
    .unwrap();
    assert_eq!(legacy.original_epoch, 0);
    let legacy: Desired = serde_json::from_value(
        serde_json::json!({"version":1,"mode":2,"revision":4,"source_ms":5}),
    )
    .unwrap();
    assert_eq!(legacy.source_epoch, 0);
}
#[test]
fn desired_selection_round_trips_and_invalid_storage_never_becomes_a_default_write() {
    let path = std::env::temp_dir().join(format!(
        "gs-plumbing-file-test-{:016x}/settings.json",
        rand::random::<u64>()
    ));
    assert!(Desired::load(&path).unwrap().is_none());
    let value = Desired {
        version: 1,
        mode: 2,
        revision: 8,
        source_ms: 123456,
        source_epoch: 0,
    };
    value.save(&path, 3).unwrap();
    let loaded = Desired::load(&path).unwrap().unwrap();
    assert_eq!(
        (loaded.mode, loaded.revision, loaded.source_ms),
        (2, 8, 123456)
    );
    fs::write(&path, b"not a config").unwrap();
    assert!(Desired::load(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"not a config");
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
