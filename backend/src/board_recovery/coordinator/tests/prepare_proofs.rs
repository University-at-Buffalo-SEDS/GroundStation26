// Prepare with partial boards, review identity, fresh-query adoption and restart markers.

/// pair-reset2 cycles 1 and 3: at 50% radio loss two of the three AV-bay
/// queries each needed a re-ask. Asked one after another, the pass took
/// longer than the readbacks stay fresh, so RF (refreshed first) had
/// expired by the time prepare read it ("Explicit fresh dedicated QUERY
/// is required"). Asked together, and re-asked until none is past half
/// its freshness, prepare succeeds well within its budget.
#[tokio::test]
async fn prepare_succeeds_when_half_the_av_bay_query_replies_are_lost() {
    if isolated("prepare_succeeds_when_half_the_av_bay_query_replies_are_lost") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    // A lost reply costs the 1.5 s reply grace and a re-ask; readbacks
    // stay fresh for 2 s (half: 1 s); the radio round trip is 300 ms.
    super::super::READBACK_TTL_MS.store(2_000, Ordering::Relaxed);
    for board in [Board::RFBoard, Board::FlightComputer, Board::PowerBoard] {
        let model = model_of(&fixture, board);
        let mut model = model.lock().unwrap();
        model.query_delay = Duration::from_millis(300);
        model.lose_alternate_queries = board != Board::FlightComputer;
    }
    let (status, value, elapsed) = prepare_reset_all_timed(&fixture).await;
    eprintln!("AV_BAY_HALF_LOSS status={status} elapsed={elapsed:?} value={value}");
    assert_eq!(status, StatusCode::OK, "{value}");
    assert!(
        elapsed < network_wait(PREPARE_QUERY_BUDGET),
        "prepare took {elapsed:?}"
    );
    assert!(
        model_of(&fixture, Board::RFBoard)
            .lock()
            .unwrap()
            .queries_seen
            >= 2,
        "RF's first reply was lost and it was asked again"
    );
    assert!(
        model_of(&fixture, Board::PowerBoard)
            .lock()
            .unwrap()
            .queries_seen
            >= 2,
        "PB's first reply was lost and it was asked again"
    );
}
/// The three AV-bay queries go out together: with a 1 s radio round trip
/// each, prepare takes about one round trip, not three.
#[tokio::test]
async fn prepare_asks_the_av_bay_boards_together() {
    if isolated("prepare_asks_the_av_bay_boards_together") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    for board in [Board::RFBoard, Board::FlightComputer, Board::PowerBoard] {
        model_of(&fixture, board).lock().unwrap().query_delay = Duration::from_millis(1_000);
    }
    let (status, value, elapsed) = prepare_reset_all_timed(&fixture).await;
    eprintln!("AV_BAY_TOGETHER status={status} elapsed={elapsed:?}");
    assert_eq!(status, StatusCode::OK, "{value}");
    assert!(
        elapsed < Duration::from_millis(2_500),
        "prepare took {elapsed:?}: the AV-bay queries went one after another"
    );
}
/// A board that never answers still ends prepare with the radio timeout
/// refusal, within the prepare budget.
#[tokio::test]
async fn a_silent_av_bay_board_still_refuses_prepare_within_its_budget() {
    if isolated("a_silent_av_bay_board_still_refuses_prepare_within_its_budget") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    model_of(&fixture, Board::PowerBoard)
        .lock()
        .unwrap()
        .silent_queries = true;
    let (status, value, elapsed) = prepare_reset_all_timed(&fixture).await;
    eprintln!("AV_BAY_SILENT status={status} elapsed={elapsed:?} value={value}");
    assert_eq!(status, StatusCode::CONFLICT, "{value}");
    assert_eq!(value["error"], "fresh_query_required", "{value}");
    assert!(
        value["message"]
            .as_str()
            .unwrap()
            .starts_with("An AV-bay board's fresh query got no reply within 15 s"),
        "{value}"
    );
    assert!(
        elapsed <= network_wait(PREPARE_QUERY_BUDGET) + Duration::from_secs(2),
        "refused after {elapsed:?}"
    );
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, m)| m.lock().unwrap().applied == 0)
    );
}
async fn changed_review_identity_is_rejected_without_adopting_fresh_query(change_boot: bool) {
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    let model = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::ActuatorBoard)
        .unwrap()
        .1
        .clone();
    let (reviewed_boot, reviewed_epoch, original_state) = {
        let mut model = model.lock().unwrap();
        let original = (model.boot, model.epoch, model.state);
        if change_boot {
            model.boot += 1;
        } else {
            model.epoch += 1;
        }
        original
    };
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], false, "{operation}");
    let state = fixture.state();
    let retained_owner = state.operator_admission_barrier.load(Ordering::Acquire);
    assert_ne!(retained_owner, 0);
    {
        let model = model.lock().unwrap();
        let mutations = model
            .requests
            .iter()
            .filter(|packet| packet.payload()[1] == 1)
            .collect::<Vec<_>>();
        assert!(
            !mutations.is_empty(),
            "actual SDK must reach the rejecting peer"
        );
        for packet in mutations {
            let wire = packet.payload();
            assert_eq!(
                u64::from_le_bytes(wire[12..20].try_into().unwrap()),
                reviewed_boot
            );
            assert_eq!(
                u32::from_le_bytes(wire[20..24].try_into().unwrap()),
                reviewed_epoch
            );
            let nonce = u64::from_le_bytes(wire[4..12].try_into().unwrap());
            assert!(
                !model.seen.contains_key(&nonce),
                "rejected identity cannot seed a cached apply/replay"
            );
        }
        assert_eq!(model.boot, reviewed_boot + u64::from(change_boot));
        assert_eq!(model.epoch, reviewed_epoch + u32::from(!change_boot));
        assert_eq!(model.state, original_state);
    }
    // A separately accepted fresh READ-ONLY query may describe the new
    // identity; it cannot repair or rebind the already failed frozen intent.
    fixture.query(Board::ActuatorBoard).await;
    assert_eq!(
        state.board_recovery.coordinator.operation().unwrap()["success"],
        false
    );
    assert_eq!(
        state.operator_admission_barrier.load(Ordering::Acquire),
        retained_owner
    );
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, model)| model.lock().unwrap().applied == 0)
    );
}
#[tokio::test]
async fn fresh_query_cannot_adopt_a_boot_epoch_changed_after_confirmation_context() {
    if isolated("fresh_query_cannot_adopt_a_boot_epoch_changed_after_confirmation_context") {
        return;
    }
    changed_review_identity_is_rejected_without_adopting_fresh_query(true).await;
}
#[tokio::test]
async fn fresh_query_cannot_adopt_an_abort_epoch_changed_after_confirmation_context() {
    if isolated("fresh_query_cannot_adopt_an_abort_epoch_changed_after_confirmation_context") {
        return;
    }
    changed_review_identity_is_rejected_without_adopting_fresh_query(false).await;
}
#[tokio::test]
async fn pending_restart_marker_is_validated_and_corrupt_identity_never_opens_fallback() {
    if isolated("pending_restart_marker_is_validated_and_corrupt_identity_never_opens_fallback") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::ActuatorBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .fail_result = Some(5);
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    assert_eq!(fixture.terminal().await["success"], false);
    let path = fixture.http.directory.join("clock.json");
    let restored = crate::launch_history::Store::open(path.clone(), false, None, 10000, 0).unwrap();
    let (owner, generation) = restored.restored_recovery_barrier();
    assert_ne!(owner, 0);
    assert_eq!(generation, 2);
    let restored_state = crate::state::tests::test_app_state().await;
    restored_state
        .operator_admission_barrier
        .store(owner, Ordering::Release);
    restored_state
        .automatic_generation
        .store(generation, Ordering::Release);
    *restored_state.launch_history.lock().unwrap() = restored;
    assert!(
        crate::gse::capture_operator_origin(&restored_state).is_none(),
        "same startup-loaded barrier blocks producers"
    );
    let mut bytes: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    bytes["recovery_pending"]["generation"] = json!(0);
    let corrupt = serde_json::to_vec(&bytes).unwrap();
    std::fs::write(&path, &corrupt).unwrap();
    assert!(crate::launch_history::Store::open(path.clone(), false, None, 10000, 0).is_err());
    assert_eq!(
        std::fs::read(path).unwrap(),
        corrupt,
        "invalid critical journal must never be replaced with defaults"
    );
}
#[tokio::test]
async fn real_status_exposes_same_principal_immutable_ticket_without_stale_capabilities() {
    if isolated("real_status_exposes_same_principal_immutable_ticket_without_stale_capabilities") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    let get = |state, token| {
        super::super::tests::http(
            state,
            "GET",
            "/api/board-recovery/status",
            Some(token),
            Value::Null,
        )
    };
    let current = body(get(fixture.state(), "operator").await).await;
    assert_eq!(current["confirmation"]["ticket"], ticket["ticket"]);
    let ab = current["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "AB")
        .unwrap();
    assert_eq!(ab["capabilities"]["recover"], true);
    assert_eq!(ab["capabilities"]["resync"], false);
    let viewer = body(get(fixture.state(), "viewer").await).await;
    assert!(viewer["confirmation"].is_null());
    assert_eq!(viewer["permissions"]["recover"], false);
    tokio::time::sleep(READBACK_TTL + Duration::from_millis(20)).await;
    let stale = body(get(fixture.state(), "operator").await).await;
    assert!(
        stale["confirmation"].is_null(),
        "expired original preparation is not an actionable confirmation"
    );
    let ab = stale["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "AB")
        .unwrap();
    assert_eq!(
        ab["capabilities"]["recover"], false,
        "stale transient proof is not advertised fresh"
    );
}
#[tokio::test]
async fn actual_environment_refuses_corrupt_critical_journal_without_replacing_it() {
    if isolated("actual_environment_refuses_corrupt_critical_journal_without_replacing_it") {
        return;
    }
    let path = std::path::PathBuf::from(std::env::var_os("GS_LAUNCH_CLOCK_STATE").unwrap());
    let corrupt = b"{broken recovery journal";
    std::fs::write(&path, corrupt).unwrap();
    let store = crate::launch_history::Store::environment().unwrap();
    assert_eq!(store.restored_recovery_barrier(), (u64::MAX, 1));
    assert!(!store.recovery_available());
    assert!(store.automatic_actions_inhibited());
    assert_eq!(std::fs::read(&path).unwrap(), corrupt);
    let fixture = Fixture::new().await;
    let state = fixture.state();
    *state.launch_history.lock().unwrap() = store;
    state
        .operator_admission_barrier
        .store(u64::MAX, Ordering::Release);
    assert!(crate::gse::capture_operator_origin(&state).is_none());
    let router = state.topology_router.get().unwrap();
    crate::network_variables::initialize_for_state(&state, router).unwrap();
    assert!(!crate::network_variables::publish_bootstrap_for_state(&state, router).unwrap());
    for name in [
        "FLIGHT_STATE",
        "DAQ_LOG_CLOCK",
        "AV_BAY_UNDERGLOW",
        "FLIGHT_BUZZER",
    ] {
        assert!(
            router
                .get_cached_network_variable(crate::telemetry_schema::data_type(name))
                .unwrap()
                .is_none(),
            "closed startup cannot seed/serve synthesized defaults: {name}"
        );
    }
    let before = router
        .get_cached_network_variable(crate::telemetry_schema::data_type("DAQ_LOG_CLOCK"))
        .unwrap()
        .map(|packet| (packet.timestamp(), packet.payload().to_vec()));
    assert!(
        state.try_reset_launch_clock().is_err(),
        "actual mutating clock entrypoint must refuse closed startup"
    );
    state
        .cmd_tx
        .send(crate::types::TelemetryCommand::QueuedOperator {
            launch_hold: None,
            recovery_origin: None,
            launch_revision: None,
            generation: crate::gse::automatic_generation(&state),
            command: Box::new(crate::types::TelemetryCommand::ToggleFlightBuzzer),
            plumbing_origin: None,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !state
            .last_command_ms
            .lock()
            .unwrap()
            .contains_key("ToggleFlightBuzzer")
    );
    let after = router
        .get_cached_network_variable(crate::telemetry_schema::data_type("DAQ_LOG_CLOCK"))
        .unwrap()
        .map(|packet| (packet.timestamp(), packet.payload().to_vec()));
    assert_eq!(
        before, after,
        "synthesized fallback cannot publish managed clock data"
    );
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    let epoch = state.manual_abort_intent.request();
    assert_eq!(state.manual_abort_intent.pending_epoch(), Some(epoch));
    assert_eq!(
        std::fs::read(path).unwrap(),
        corrupt,
        "manual Stop never formats unreadable recovery journal"
    );
}
