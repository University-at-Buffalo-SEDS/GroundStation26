// Manual-UTC cohorts, deferred Abort replays and prepare waits.

async fn completed_manual_cohort(fixture: &Fixture) {
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    assert_eq!(fixture.terminal().await["success"], true);
    for (_, model) in &fixture.models {
        model.lock().unwrap().manual_v1 = true;
    }
    for board in [
        Board::ActuatorBoard,
        Board::ValveBoard,
        Board::FlightComputer,
    ] {
        fixture.query(board).await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_abort_original_utc_actual_sdk_replay_after_completed_cohort() {
    if isolated("deferred_abort_original_utc_actual_sdk_replay_after_completed_cohort") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    crate::deferred_abort::tests::assert_completed_cohort_retires_original_aborts(fixture.state());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_utc_actual_sdk_clock_wait_preserves_independent_new_stop_epoch() {
    if isolated("manual_utc_actual_sdk_clock_wait_preserves_independent_new_stop_epoch") {
        return;
    }
    use std::sync::{
        Condvar,
        atomic::{AtomicBool, AtomicU64},
    };
    let ticks = Arc::new(AtomicU64::new(0));
    let armed = Arc::new(AtomicBool::new(false));
    let pause = Arc::new((Mutex::new(false), Condvar::new()));
    struct Release(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }
    let release = Release(pause.clone());
    let (entered, reached) = std::sync::mpsc::channel();
    let clock_ticks = ticks.clone();
    let clock_armed = armed.clone();
    let clock_pause = pause.clone();
    let fixture = Fixture::from_saved_with_clock(
        None,
        None,
        Some(Box::new(move || {
            if clock_armed.load(Ordering::Acquire)
                && std::thread::current().name() == Some("manual-utc-clock-test")
            {
                let _ = entered.send(());
                let mut released = clock_pause.0.lock().unwrap();
                while !*released {
                    released = clock_pause.1.wait(released).unwrap();
                }
            }
            clock_ticks.load(Ordering::Acquire)
        })),
    )
    .await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap().clone();
    crate::manual_abort_utc::refresh(&state, &router).await;
    state.manual_abort_intent.request();
    armed.store(true, Ordering::Release);
    let worker_state = state.clone();
    let worker_router = router.clone();
    let worker = std::thread::Builder::new()
        .name("manual-utc-clock-test".into())
        .spawn(move || {
            let mut claim = worker_state.manual_abort_intent.try_claim().unwrap();
            let result =
                crate::manual_abort_utc::publish_claim(&worker_state, &worker_router, &mut claim);
            (result, claim.wire())
        })
        .unwrap();
    reached
        .recv_timeout(Duration::from_secs(2))
        .expect("actual SDK clock call reached");
    // The SDK clock call stays parked until `release` drops below.
    assert_eq!(state.manual_abort_intent.request_while_contended(), 2);
    assert_eq!(state.manual_abort_intent.pending_epoch(), Some(2));
    ticks.store(1, Ordering::Release);
    drop(release);
    let (result, wire) = worker.join().unwrap();
    assert!(matches!(result, Ok(false)));
    assert_eq!(wire, None);
    let mut fresh = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut fresh).unwrap());
    assert!(matches!(
        fresh.wire(),
        Some(crate::manual_abort_intent::WirePolicy::KnownUtc(_))
    ));
    fresh.accepted();
}
#[tokio::test]
async fn manual_utc_journal_reservation_is_max_merged_verified_and_preserved_on_restart() {
    if isolated("manual_utc_journal_reservation_is_max_merged_verified_and_preserved_on_restart") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let (first, second, ceiling) = {
        let mut store = state.launch_history.lock().unwrap();
        let key = store.manual_utc_key().unwrap();
        let ceiling = key.boundary + 2000;
        let first = store.reserve_manual_utc_ceiling(key, ceiling).unwrap();
        let second = store
            .reserve_manual_utc_ceiling(first.key(), ceiling - 1)
            .unwrap();
        assert_eq!(second.key().ceiling, ceiling);
        (first, second, ceiling)
    };
    first.wait_and_verify().unwrap();
    second.wait_and_verify().unwrap();
    let path = fixture.http.directory.join("clock.json");
    let mut restored =
        crate::launch_history::Store::open(path.clone(), false, None, 10000, 0).unwrap();
    assert_eq!(restored.retained_manual_utc_ceiling().unwrap(), ceiling);
    restored.reset_primary(11000, 0).unwrap();
    if let Some((writer, ticket)) = restored.waiter() {
        writer.wait(ticket).unwrap();
    }
    drop(restored);
    let restored = crate::launch_history::Store::open(path.clone(), false, None, 12000, 0).unwrap();
    assert_eq!(restored.retained_manual_utc_ceiling().unwrap(), ceiling);
    let mut disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    disk["manual_abort_utc_ceiling"] = json!(u64::MAX);
    std::fs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
    assert!(crate::launch_history::Store::open(path, false, None, 12000, 0).is_err());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_utc_cancelled_prepare_cannot_restore_late_durable_reservation() {
    if isolated("manual_utc_cancelled_prepare_cannot_restore_late_durable_reservation") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap().clone();
    let writer = crate::web::clock_worker_tests::WriterGuard::install(
        fixture.http.directory.join("clock.json"),
    );
    let refresh_state = state.clone();
    let refresh_router = router.clone();
    let refresh = tokio::spawn(async move {
        crate::manual_abort_utc::refresh(&refresh_state, &refresh_router).await;
    });
    writer.entered().await;
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 1);
    let prepare_state = state.clone();
    let prepare = tokio::spawn(async move {
        super::super::tests::http(prepare_state.clone(),"POST","/api/board-recovery/prepare",Some("operator"),json!({"action":"reset_startup","boards":["RF","FC","PB","AB","VB","GB","DAQ"],"board":null,"mode":null,"backend_instance":hex(&prepare_state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&prepare_state))})).await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !state.board_recovery.manual_utc.is_revoked() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    prepare.abort();
    assert!(prepare.await.unwrap_err().is_cancelled());
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 1);
    writer.release();
    refresh.await.unwrap();
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .retained_manual_utc_ceiling()
            .unwrap()
            .ms
            > 0
    );
    state.manual_abort_intent.request();
    let mut claim = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut claim).unwrap());
    assert_eq!(
        claim.wire(),
        Some(crate::manual_abort_intent::WirePolicy::Untimed)
    );
    claim.accepted();
    assert!(
        state
            .board_recovery
            .coordinator
            .0
            .lock()
            .unwrap()
            .ticket
            .is_none()
    );
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, m)| m.lock().unwrap().applied == 1)
    );
}
#[tokio::test]
async fn manual_utc_pending_stop_refuses_actual_prepare_until_sdk_ownership_transfer() {
    if isolated("manual_utc_pending_stop_refuses_actual_prepare_until_sdk_ownership_transfer") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let state = fixture.state();
    state.manual_abort_intent.request();
    let response=super::super::tests::http(state.clone(),"POST","/api/board-recovery/prepare",Some("operator"),json!({"action":"recover_abort","board":"AB","mode":null,"backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, m)| m.lock().unwrap().applied == 0)
    );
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
        Some(crate::manual_abort_intent::WirePolicy::Untimed)
    );
    claim.accepted();
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    assert!(ticket["ticket"].is_string());
}
#[tokio::test]
async fn manual_utc_actual_status_capability_and_per_board_history_remain_conservative() {
    if isolated("manual_utc_actual_status_capability_and_per_board_history_remain_conservative") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let response = super::super::tests::http(
        state.clone(),
        "GET",
        "/api/board-recovery/status",
        Some("operator"),
        json!({}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let status = body(response).await;
    for row in status["boards"].as_array().unwrap() {
        assert_eq!(
            row["capabilities"]["known_utc_manual_stop"],
            json!(matches!(row["id"].as_str(), Some("AB" | "VB" | "FC")))
        );
    }
    let key = state
        .launch_history
        .lock()
        .unwrap()
        .manual_utc_key()
        .unwrap();
    let proof = crate::board_recovery::manual_utc_proof(&state, key).unwrap();
    assert!(proof.iter().all(|nonce| *nonce != 0));
    for flags in [0x24u8, 0x64, 0xe4, 0xa4] {
        let mut bytes = [0u8; 40];
        bytes[0] = 1;
        bytes[2] = 255;
        bytes[3] = flags;
        bytes[4..12].copy_from_slice(&1u64.to_le_bytes());
        bytes[12..20].copy_from_slice(&42u64.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[32..40].copy_from_slice(&1u64.to_le_bytes());
        // Bit 7 now advertises Resync; every flag bit is defined.
        assert!(Readback::decode(&bytes).is_some(), "{flags:#x}");
    }
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    assert_eq!(fixture.terminal().await["success"], true);
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .manual_utc_key()
            .is_none(),
        "a newer per-board marker cannot inherit full-cohort proof"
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
        Some(crate::manual_abort_intent::WirePolicy::Untimed)
    );
    claim.accepted();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_utc_cancelled_reservation_waiter_retains_actual_writer_claim() {
    if isolated("manual_utc_cancelled_reservation_waiter_retains_actual_writer_claim") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap().clone();
    let writer = crate::web::clock_worker_tests::WriterGuard::install(
        fixture.http.directory.join("clock.json"),
    );
    let refresh_state = state.clone();
    let refresh_router = router.clone();
    let refresh = tokio::spawn(async move {
        crate::manual_abort_utc::refresh(&refresh_state, &refresh_router).await;
    });
    writer.entered().await;
    refresh.abort();
    assert!(refresh.await.unwrap_err().is_cancelled());
    assert_eq!(
        state.operator_dispatch_inflight.load(Ordering::Acquire),
        1,
        "actual blocking durability worker still owns lease"
    );
    assert!(
        state.board_recovery.manual_utc.reservation_pending(),
        "cancelling the async waiter cannot settle actual durability/readback ownership"
    );
    assert!(
        !state
            .launch_history
            .lock()
            .unwrap()
            .manual_writer_settled()
            .unwrap()
    );
    state.board_recovery.manual_utc.revoke();
    writer.release();
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.operator_dispatch_inflight.load(Ordering::Acquire) != 0
            || state.board_recovery.manual_utc.reservation_pending()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .manual_writer_settled()
            .unwrap()
    );
    state.manual_abort_intent.request();
    let mut claim = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut claim).unwrap());
    assert_eq!(
        claim.wire(),
        Some(crate::manual_abort_intent::WirePolicy::Untimed)
    );
    claim.accepted();
}
#[tokio::test]
async fn frozen_sdk_clock_defers_same_accepted_original_until_next_tick() {
    if isolated("frozen_sdk_clock_defers_same_accepted_original_until_next_tick") {
        return;
    }
    use std::sync::atomic::AtomicU64;
    let _http = super::super::tests::http_fixture().await;
    let ticks = Arc::new(AtomicU64::new(2001));
    let clock = ticks.clone();
    let attempts = Arc::new(Mutex::new(Vec::<Packet>::new()));
    let observed = attempts.clone();
    let endpoint = crate::telemetry_schema::endpoint("BOARD_RECOVERY_FC");
    let router = Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        Box::new(move || clock.load(Ordering::Acquire)),
    );
    let side = router.add_side_packet("wire", move |packet| {
        if packet.data_type() != crate::telemetry_schema::data_type(QUERY_TYPE) {
            return Ok(());
        }
        let mut attempts = observed.lock().unwrap();
        attempts.push(packet.clone());
        if attempts.len() == 1 {
            Err(sedsnet::TelemetryError::Io("side tx busy"))
        } else {
            Ok(())
        }
    });
    router
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce("FC", 1, &[endpoint]).unwrap(),
            side,
        )
        .unwrap();
    let packet = Packet::new(
        crate::telemetry_schema::data_type(QUERY_TYPE),
        &[endpoint],
        "GS",
        1793000002001,
        Arc::from([0u8; 32]),
    )
    .unwrap();
    router.tx_queue(packet.clone()).unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(
        attempts.lock().unwrap().len(),
        1,
        "actual callback must refuse first dispatch"
    );
    for _ in 0..8 {
        router.process_all_queues_with_timeout(0).unwrap();
    }
    assert_eq!(
        attempts.lock().unwrap().len(),
        1,
        "wall progress cannot mature frozen SDK deadline"
    );
    ticks.store(2002, Ordering::Release);
    router.process_all_queues_with_timeout(0).unwrap();
    let attempts = attempts.lock().unwrap();
    assert_eq!(
        attempts.len(),
        2,
        "next monotonic tick releases retained original"
    );
    for actual in attempts.iter() {
        assert_eq!(actual.packet_id(), packet.packet_id());
        assert_eq!(actual.timestamp(), packet.timestamp());
        assert_eq!(actual.payload(), packet.payload());
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_utc_prepare_wait_refreshes_queries_and_cold_rollback_refuses_ticket() {
    if isolated("manual_utc_prepare_wait_refreshes_queries_and_cold_rollback_refuses_ticket") {
        return;
    }
    use std::sync::atomic::AtomicU64;
    let ticks = Arc::new(AtomicU64::new(0));
    let clock_ticks = ticks.clone();
    let thaw = Arc::new(std::sync::OnceLock::<std::time::Instant>::new());
    let clock_thaw = thaw.clone();
    let fixture = Fixture::from_saved_with_clock(
        None,
        None,
        Some(Box::new(move || {
            clock_ticks.load(Ordering::Acquire).saturating_add(
                clock_thaw
                    .get()
                    .map_or(0, |start| start.elapsed().as_millis() as u64),
            )
        })),
    )
    .await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let router = state.topology_router.get().unwrap().clone();
    crate::manual_abort_utc::refresh(&state, &router).await;
    let key = state
        .launch_history
        .lock()
        .unwrap()
        .manual_utc_key()
        .unwrap();
    assert_eq!(key.ceiling, key.boundary + 2000);
    let before = fixture
        .models
        .iter()
        .map(|(_, m)| {
            m.lock()
                .unwrap()
                .requests
                .iter()
                .filter(|p| p.payload()[1] == 0)
                .count()
        })
        .collect::<Vec<_>>();
    let prepare_state = state.clone();
    let prepare = tokio::spawn(async move {
        super::super::tests::http(prepare_state.clone(),"POST","/api/board-recovery/prepare",Some("operator"),json!({"action":"reset_startup","boards":["RF","FC","PB","AB","VB","GB","DAQ"],"board":null,"mode":null,"backend_instance":hex(&prepare_state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&prepare_state))})).await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !state.board_recovery.manual_utc.is_revoked() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!prepare.is_finished());
    assert!(
        state
            .board_recovery
            .coordinator
            .0
            .lock()
            .unwrap()
            .ticket
            .is_none()
    );
    ticks.store(2001, Ordering::Release);
    // The ceiling crossing is explicit and retains the original intent.
    // Afterwards the SDK clock must advance like the independently live
    // peer clocks and HTTP deadlines. Public SDK deferred accepted originals
    // are eligible at now+1; freezing here strands a valid transient retry.
    thaw.set(std::time::Instant::now()).unwrap();
    let response = prepare.await.unwrap();
    let status = response.status();
    let ticket = body(response).await;
    // Failure-only, nonblocking RAM observations after the ORIGINAL prepare
    // future has completed. No second QUERY, clock advance, provider read,
    // SDK export, await or diagnostic mutex wait can repair this intent.
    let failed_query_snapshot = if status != StatusCode::OK {
        let wall = std::time::Instant::now();
        let queries = match state.board_recovery.inner.try_lock() {
            Ok(inner) => json!({
                "rejected_statuses":inner.rejected_statuses,
                "last_rejection":inner.last_rejection,
                "boards":BOARDS.iter().map(|board| {
                    let at=index(*board).unwrap();
                    json!({
                        "board":board.sender_id(),
                        "query":inner.queries[at].as_ref().map(|q|json!({
                            "nonce":q.nonce,"received":q.received,
                            "sent_model_ms":q.sent.model_ms,
                            "sent_wall_age_ms":wall.checked_duration_since(q.sent.wall).map(|v|v.as_millis())
                        })),
                        "observation":inner.values[at].as_ref().map(|v|json!({
                            "nonce":v.value.nonce,"issuer":v.value.issuer,
                            "result":v.value.result,"state":v.value.state,
                            "boot":v.value.boot,"epoch":v.value.epoch,
                            "received_model_ms":v.received.model_ms,
                            "received_wall_age_ms":wall.checked_duration_since(v.received.wall).map(|d|d.as_millis())
                        }))
                    })
                }).collect::<Vec<_>>()
            }),
            Err(error) => json!({"unavailable":format!("{error:?}")}),
        };
        let models=fixture.models.iter().map(|(board,model)|match model.try_lock() {
            Ok(model)=>json!({
                "board":board.sender_id(),"request_count":model.requests.len(),
                "last_requests":model.requests.iter().rev().take(4).map(|packet| {
                    let bytes=packet.payload();
                    json!({"packet_id":packet.packet_id(),"source_utc_ms":packet.timestamp(),
                        "command":bytes.get(1).copied(),
                        "nonce":bytes.get(4..12).map(|v|u64::from_le_bytes(v.try_into().unwrap()))})
                }).collect::<Vec<_>>()
            }),
            Err(error)=>json!({"board":board.sender_id(),"unavailable":format!("{error:?}")}),
        }).collect::<Vec<_>>();
        let snapshot = json!({"sdk_clock_ticks":ticks.load(Ordering::Acquire),
            "original_manual_boundary":key.boundary,"retained_manual_ceiling":key.ceiling,
            "queries":queries,"models":models,
            "scope":"post-response/non-atomic; last4requests perboard; no wire/reply/SDK-worker-progress or causality proof"});
        eprintln!("MANUAL_UTC_FRESH_QUERY_FAILURE {snapshot}");
        Some(snapshot)
    } else {
        None
    };
    let diagnostic = json!({
        "failure_query_snapshot":failed_query_snapshot,
        "response":ticket,
        "state":format!("{:?}",state.local_flight_state_snapshot()),
        "generation":crate::gse::automatic_generation(&state),
        "barrier":state.operator_admission_barrier.load(Ordering::Acquire),
        "recovery":state.launch_history.lock().unwrap().recovery_pending(),
        "manual_utc_revoked":state.board_recovery.manual_utc.is_revoked(),
        "wire_alive":!fixture.pump.is_finished(),"receiver_alive":!fixture.receiver.is_finished()
    });
    assert_eq!(
        status,
        StatusCode::OK,
        "original UTC prepare refused; no retry: {diagnostic}"
    );
    for ((_, model), before) in fixture.models.iter().zip(before) {
        let model = model.lock().unwrap();
        assert_eq!(
            model
                .requests
                .iter()
                .filter(|p| p.payload()[1] == 0)
                .count(),
            before + 1,
            "fresh dedicated query after ceiling wait"
        );
    }
    // A backward adjustment of a live router either slews or steps into a
    // newer epoch: either way its stamps stay newer than the ceiling. The
    // actual rollback threat here is a restarted router with retained disk.
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            key.boundary.ms as u64,
        ))
        .unwrap();
    assert!(crate::system_clock::required_control_network_stamp(&router).unwrap() > key.ceiling);
    assert!(ticket["ticket"].is_string());
    let journal = std::fs::read(fixture.http.directory.join("clock.json")).unwrap();
    let retained = fixture.models.clone();
    drop(fixture);
    let cold =
        Fixture::from_saved_with_clock(Some(journal), Some(retained), Some(Box::new(|| 0))).await;
    let cold_state = cold.state();
    assert!(
        crate::system_clock::required_control_network_stamp(
            cold_state.topology_router.get().unwrap()
        )
        .unwrap()
            < key.ceiling
    );
    let prepare_state = cold_state.clone();
    let prepare = tokio::spawn(async move {
        super::super::tests::http(prepare_state.clone(),"POST","/api/board-recovery/prepare",Some("operator"),json!({"action":"reset_startup","boards":["RF","FC","PB","AB","VB","GB","DAQ"],"board":null,"mode":null,"backend_instance":hex(&prepare_state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&prepare_state))})).await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !cold_state.board_recovery.manual_utc.is_revoked() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!prepare.is_finished());
    // PREPARE stays parked on the revoked clock until this Stop publishes.
    cold_state.manual_abort_intent.request_while_contended();
    let mut stop = cold_state.manual_abort_intent.try_claim().unwrap();
    assert!(
        crate::manual_abort_utc::publish_claim(
            &cold_state,
            cold_state.topology_router.get().unwrap(),
            &mut stop
        )
        .unwrap()
    );
    assert_eq!(
        stop.wire(),
        Some(crate::manual_abort_intent::WirePolicy::Untimed)
    );
    stop.accepted();
    let response = prepare.await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        cold_state
            .board_recovery
            .coordinator
            .0
            .lock()
            .unwrap()
            .ticket
            .is_none()
    );
    assert!(
        cold.models
            .iter()
            .all(|(_, m)| m.lock().unwrap().applied == 1)
    );
    assert_eq!(
        cold_state
            .launch_history
            .lock()
            .unwrap()
            .retained_manual_utc_ceiling()
            .unwrap(),
        key.ceiling
    );
}
