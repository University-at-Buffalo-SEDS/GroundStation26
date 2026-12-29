// Manual-UTC selection across missing, busy and RRLS histories.

#[tokio::test]
async fn manual_utc_missing_busy_rrls_and_first_max_histories_select_only_legacy() {
    if isolated("manual_utc_missing_busy_rrls_and_first_max_histories_select_only_legacy") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap().clone();
    crate::manual_abort_utc::refresh(&state, &router).await;
    let legacy = || {
        state.manual_abort_intent.request();
        let mut claim = state.manual_abort_intent.try_claim().unwrap();
        assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut claim).unwrap());
        assert_eq!(
            claim.wire(),
            Some(crate::manual_abort_intent::WirePolicy::UNTIMED)
        );
        claim.accepted();
    };
    let history = state.launch_history.lock().unwrap();
    legacy();
    drop(history);
    // Isolated process: secondary lacks its own durable cohort and UTC proof.
    unsafe {
        std::env::set_var("GS_RRLS_ROLE", "rrls");
    }
    legacy();
    unsafe {
        std::env::set_var("GS_RRLS_ROLE", "primary");
    }
    *state.launch_history.lock().unwrap() = crate::launch_history::Store::ephemeral();
    legacy();
    drop(fixture);
    let virgin = Fixture::new().await;
    {
        let mut ab = virgin
            .models
            .iter()
            .find(|(b, _)| *b == Board::ActuatorBoard)
            .unwrap()
            .1
            .lock()
            .unwrap();
        ab.boot = u64::MAX;
        ab.result = 7;
    }
    for board in BOARDS {
        virgin.query(board).await;
    }
    let ticket = virgin.prepare("reset_startup", None).await;
    assert_eq!(virgin.confirm(&ticket).await.status(), StatusCode::OK);
    assert_eq!(virgin.terminal().await["success"], false);
    let state = virgin.state();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .manual_utc_key()
            .is_none()
    );
    state.manual_abort_intent.request();
    let mut claim = state.manual_abort_intent.try_claim().unwrap();
    assert!(
        crate::manual_abort_utc::publish_claim(
            &state,
            state.topology_router.get().unwrap(),
            &mut claim
        )
        .unwrap()
    );
    assert_eq!(
        claim.wire(),
        Some(crate::manual_abort_intent::WirePolicy::UNTIMED)
    );
    claim.accepted();
}
#[tokio::test]
async fn manual_utc_actual_clock_record_revision_invalidates_cached_selection() {
    if isolated("manual_utc_actual_clock_record_revision_invalidates_cached_selection") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap().clone();
    crate::manual_abort_utc::refresh(&state, &router).await;
    let before = state
        .launch_history
        .lock()
        .unwrap()
        .manual_utc_key()
        .unwrap();
    let clock = state.launch_history.lock().unwrap().snapshot();
    // After an operator reset the clock waits for a new launch cycle, so an
    // explicit T-clock reset is what moves the journal revision there.
    state.try_reset_launch_clock().unwrap();
    let after = state
        .launch_history
        .lock()
        .unwrap()
        .manual_utc_key()
        .unwrap();
    assert!(state.launch_history.lock().unwrap().snapshot().revision > clock.revision);
    assert_ne!(before.ticket, after.ticket);
    assert!(
        crate::board_recovery::manual_utc_proof(&state, after).is_some(),
        "fresh capability remains; journal revision alone revokes old cache identity"
    );
    state.manual_abort_intent.request();
    let mut claim = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut claim).unwrap());
    assert_eq!(
        claim.wire(),
        Some(crate::manual_abort_intent::WirePolicy::UNTIMED)
    );
    claim.accepted();
}
#[tokio::test]
async fn manual_utc_authorized_proxy_remains_untimed_with_eligible_primary_cache_and_denied_actor_cannot_retain()
 {
    if isolated(
        "manual_utc_authorized_proxy_remains_untimed_with_eligible_primary_cache_and_denied_actor_cannot_retain",
    ) {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap().clone();
    crate::manual_abort_utc::refresh(&state, &router).await;
    state.manual_abort_intent.request();
    let mut local = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut local).unwrap());
    assert!(matches!(
        local.wire(),
        Some(crate::manual_abort_intent::WirePolicy::KnownUtc(_))
    ));
    local.accepted();
    let highwater = state.manual_abort_intent.try_known_highwater().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer viewer".parse().unwrap());
    let viewer = crate::web::authorize_headers(&state, &headers, Permission::ViewData)
        .await
        .unwrap();
    let denied = crate::web::dispatch_proxied_command(
        state.clone(),
        viewer,
        crate::types::TelemetryCommand::Abort,
        None,
    )
    .await;
    assert_eq!(denied.0, StatusCode::FORBIDDEN);
    assert_eq!(state.manual_abort_intent.epoch(), 1);
    assert_eq!(state.manual_abort_intent.pending_epoch(), None);
    headers.insert("authorization", "Bearer operator".parse().unwrap());
    let operator = crate::web::authorize_headers(&state, &headers, Permission::SendCommands)
        .await
        .unwrap();
    let accepted = crate::web::dispatch_proxied_command(
        state.clone(),
        operator,
        crate::types::TelemetryCommand::Abort,
        None,
    )
    .await;
    assert_eq!(accepted.0, StatusCode::ACCEPTED);
    assert_eq!(state.manual_abort_intent.pending_epoch(), Some(2));
    let mut proxy = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut proxy).unwrap());
    assert_eq!(
        proxy.wire(),
        Some(crate::manual_abort_intent::WirePolicy::UNTIMED)
    );
    proxy.accepted();
    assert_eq!(
        state.manual_abort_intent.try_known_highwater(),
        Some(highwater)
    );
}
#[tokio::test]
async fn board_abort_actual_sdk_any_of_seven_retains_error_and_fresh_query_alone_clears() {
    if isolated("board_abort_actual_sdk_any_of_seven_retains_error_and_fresh_query_alone_clears") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap();
    let manual = state.manual_abort_intent.epoch();
    let deferred = state.deferred_abort.manual_epoch();
    for (board, model) in &fixture.models {
        model.lock().unwrap().state = 15;
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            board.sender_id(),
            router.network_time_ms().unwrap(),
            Arc::from([crate::types::FlightState::Aborted as u8]),
        )
        .unwrap();
        fixture.inject_state(packet).await;
        let in_mode = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode())
            & (1 << index(*board).unwrap())
            != 0;
        if !in_mode {
            // A test fire has no AV bay: its Abort shows no error and
            // cannot hold the stand's Launch.
            assert!(
                state.board_abort.snapshot(0).active_errors.is_empty(),
                "{}",
                board.sender_id()
            );
            assert!(crate::board_abort::blocked_message(&state).is_none());
            model.lock().unwrap().state = crate::types::FlightState::Recovery as u8;
            fixture.query(*board).await;
            continue;
        }
        assert_eq!(
            state.board_abort.snapshot(0).active_errors.len(),
            1,
            "{}",
            board.sender_id()
        );
        let launches = || {
            fixture
                .controller_receipts
                .lock()
                .unwrap()
                .iter()
                .filter(|packet| {
                    packet.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND")
                        && packet.payload() == [1]
                })
                .count()
        };
        let before = launches();
        assert!(
            !crate::gse::queue_controller_with_stop_fence(
                &state,
                router,
                crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                &[1]
            )
            .unwrap()
        );
        router.process_all_queues_with_timeout(0).unwrap();
        assert_eq!(
            launches(),
            before,
            "no actual SDK Launch delivery after observed Abort"
        );
        assert!(
            !router
                .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_COMMAND")),
            "no retained SDK Launch owner after observed Abort"
        );
        assert_eq!(state.manual_abort_intent.epoch(), manual);
        assert_eq!(state.deferred_abort.manual_epoch(), deferred);
        // Raw non-Abort is only a request for confirmation, never exit authority.
        model.lock().unwrap().state = crate::types::FlightState::Recovery as u8;
        let raw = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            board.sender_id(),
            router.network_time_ms().unwrap(),
            Arc::from([crate::types::FlightState::Recovery as u8]),
        )
        .unwrap();
        fixture.inject_state(raw).await;
        assert_eq!(state.board_abort.snapshot(0).active_errors.len(), 1);
        fixture.query(*board).await;
        assert!(state.board_abort.snapshot(0).active_errors.is_empty());
    }
}
#[tokio::test]
async fn board_abort_two_actual_boards_clear_independently_and_report_all_names() {
    if isolated("board_abort_two_actual_boards_clear_independently_and_report_all_names") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    for board in [Board::ActuatorBoard, Board::DaqBoard] {
        fixture
            .models
            .iter()
            .find(|(b, _)| *b == board)
            .unwrap()
            .1
            .lock()
            .unwrap()
            .state = 15;
        fixture.query(board).await;
    }
    let message = crate::board_abort::blocked_message(&state).unwrap();
    assert!(message.contains(Board::ActuatorBoard.as_str()), "{message}");
    assert!(message.contains(Board::DaqBoard.as_str()), "{message}");
    assert_eq!(state.board_abort.snapshot(0).active_errors.len(), 2);
    state.acknowledge_alerts_through(i64::MAX, i64::MAX);
    assert!(
        crate::board_abort::blocked_message(&state).is_some(),
        "acknowledgment cannot clear actual condition"
    );
    assert!(!state.is_command_allowed(&crate::types::TelemetryCommand::Launch));
    fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::ActuatorBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .state = 14;
    fixture.query(Board::ActuatorBoard).await;
    let message = crate::board_abort::blocked_message(&state).unwrap();
    assert!(
        !message.contains(Board::ActuatorBoard.as_str()),
        "{message}"
    );
    assert!(message.contains(Board::DaqBoard.as_str()), "{message}");
    assert_eq!(state.board_abort.snapshot(0).active_errors.len(), 1);
    fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::DaqBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .state = 14;
    fixture.query(Board::DaqBoard).await;
    assert!(crate::board_abort::blocked_message(&state).is_none());
    // Exiting a board Abort is not authority to bypass the remaining policy.
    *state.state.lock().unwrap() = crate::types::FlightState::Startup;
    if crate::runtime_mode::is_hitl() {
        state
            .hitl_launch_interlock_enabled
            .store(true, Ordering::Release);
    }
    assert!(!state.is_command_allowed(&crate::types::TelemetryCommand::Launch));
}
#[tokio::test]
async fn board_abort_after_pure_launch_preparation_admits_zero_and_cannot_create_restart_launch() {
    if isolated(
        "board_abort_after_pure_launch_preparation_admits_zero_and_cannot_create_restart_launch",
    ) {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap();
    let ticket = crate::gse::LaunchAdmission::capture(&state);
    let desired = crate::network_variables::flight_state();
    let clock = state.launch_clock_snapshot();
    let host = state.local_flight_state_snapshot();
    let prepared = crate::network_variables::prepare_launch_state(router).unwrap();
    assert_eq!(
        crate::network_variables::flight_state(),
        desired,
        "pure preparation must not persist Launch7"
    );
    fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::ValveBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .state = 15;
    fixture.query(Board::ValveBoard).await;
    let before = router.queue_counters()[2];
    let error = crate::gse::queue_prepared_launch_packets(
        &state,
        router,
        ticket,
        Vec::new(),
        Some(prepared),
    )
    .unwrap_err();
    assert!(error.contains(Board::ValveBoard.as_str()), "{error}");
    assert_eq!(
        router.queue_counters()[2],
        before,
        "Abort won final gate: no Launch7 or physical Launch owner"
    );
    assert_eq!(state.local_flight_state_snapshot(), host);
    assert_eq!(state.launch_clock_snapshot(), clock);
    assert_eq!(crate::network_variables::flight_state(), desired);
    // The actual restart/bootstrap path must not invent a Launch from prep.
    let restart = Router::new(RouterConfig::new([]));
    crate::network_variables::initialize_for_state(&state, &restart).unwrap();
    assert_ne!(
        restart
            .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap()
            .map(|p| p.payload().to_vec()),
        Some(vec![7])
    );
}
#[tokio::test]
async fn board_abort_managed_cache_keeps_original_board_provenance_without_overwriting_host_seed() {
    if isolated(
        "board_abort_managed_cache_keeps_original_board_provenance_without_overwriting_host_seed",
    ) {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap();
    crate::network_variables::initialize_for_state(&state, router).unwrap();
    let original = crate::network_variables::flight_state();
    for board in [
        Board::ActuatorBoard,
        Board::ValveBoard,
        Board::DaqBoard,
        Board::FlightComputer,
    ] {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            ],
            board.sender_id(),
            router.network_time_ms().unwrap(),
            Arc::from([15u8]),
        )
        .unwrap();
        let id = packet.packet_id();
        let stamp = packet.timestamp();
        fixture.inject_state(packet).await;
        assert_eq!(crate::network_variables::flight_state(), original);
        let cached = router
            .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap()
            .unwrap();
        assert_eq!(cached.sender(), board.sender_id());
        assert_eq!(cached.packet_id(), id);
        assert_eq!(cached.timestamp(), stamp);
    }
    let legitimate = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
        ],
        Board::FlightComputer.sender_id(),
        router.network_time_ms().unwrap(),
        Arc::from([16u8]),
    )
    .unwrap();
    fixture.inject_state(legitimate).await;
    // The callback's receipt is recorded before the state is normalized and
    // stored: under parallel load the store can trail it (row 861).
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while crate::network_variables::flight_state() != 16 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(
        crate::network_variables::flight_state(),
        16,
        "legitimate normalized FC authority remains durable"
    );
    for reboot in [0u8, 1, 6] {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            ],
            "FC",
            router.network_time_ms().unwrap(),
            Arc::from([reboot]),
        )
        .unwrap();
        fixture.inject_state(packet).await;
        assert_eq!(
            crate::network_variables::flight_state(),
            16,
            "FC reboot cannot change durable global flight phase"
        );
    }
    // A test fire has no AV bay, so the FC Abort shows no error there.
    assert_eq!(
        state.board_abort.snapshot(0).active_errors.len(),
        if crate::runtime_mode::is_test_fire() {
            3
        } else {
            4
        }
    );
}
/// A20: an untimed ABORT's header stamp must be newer than the Reset the
/// boards hold as their floor (`source < floor` retires it). On a station
/// that comes back on a clock behind its journal's last Reset boundary, the
/// header stays 0 (acts in full on every board); a stamp past it is used.
#[tokio::test]
async fn untimed_header_is_never_at_or_below_the_journal_reset_boundary() {
    if isolated("untimed_header_is_never_at_or_below_the_journal_reset_boundary") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let boundary = state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending_ref()
        .unwrap()
        .origin();
    assert!(boundary.ms > crate::network_stamp::UTC_2020_MS);
    let at = |ms: i64| {
        let router = sedsnet::router::Router::new_with_clock(
            sedsnet::router::RouterConfig::new([])
                .with_sender("GS")
                .with_timesync(sedsnet::timesync::TimeSyncConfig {
                    role: sedsnet::timesync::TimeSyncRole::Source,
                    priority: 50,
                    ..Default::default()
                }),
            Box::new(|| 10_000),
        );
        router.raise_network_time_epoch(boundary.epoch);
        router
            .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
                ms as u64,
            ))
            .unwrap();
        assert_eq!(router.network_time_epoch(), boundary.epoch);
        crate::manual_abort_utc::untimed_header_sample(&state, &router)
    };
    assert_eq!(at(boundary.ms - 60_000), None);
    assert_eq!(at(boundary.ms), None, "equal is not newer");
    assert_eq!(
        at(boundary.ms + 1),
        Some(crate::network_stamp::Stamp::new(
            boundary.epoch,
            boundary.ms + 1
        ))
    );
}
