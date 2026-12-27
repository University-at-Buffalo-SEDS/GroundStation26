// Automatic publication, Abort episodes, queue clears and receiver cancellation (R1-R12).

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_actual_auto_publisher_and_initial_recovery_owner() {
    crate::mode_suite!(TestFire);
    if separate("r1_actual_auto_publisher_and_initial_recovery_owner") {
        return;
    }
    let (f, p) = native(None, true).await;
    automatic_idle(&f, &p).await;
    let rows = pending(&f);
    assert!(!rows.is_empty());
    let pid = p.received.lock().unwrap()[0].id;
    assert!(rows.iter().any(|r| r.packet_id == pid));
    let ticket = prepare_selected_reset(&f).await;
    assert_eq!(f.confirm(&ticket).await.status(), StatusCode::OK);
    // Do not assert it must fail: natural 4.5s retirement may allow commissioning.
    let o = operation(&f, Duration::from_secs(16)).await;
    eprintln!("R1_ACTUAL_OUTCOME {o}");
    assert_ne!(
        o["success"], true,
        "commissioning IO must never be reset success"
    );
    if o["message"]
        .as_str()
        .unwrap()
        .contains("recovery waits until it is delivered")
    {
        assert_eq!(applies(&f), 0);
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_slow_model_natural_exhaustion_keeps_original_identity() {
    crate::mode_suite!(TestFire);
    if separate("r2_slow_model_natural_exhaustion_keeps_original_identity") {
        return;
    }
    let (f, p) = native(Some(10), true).await;
    r2_automatic_idle_with_finite_modeled_inputs(&f, &p).await;
    let original = p.received.lock().unwrap()[0].clone();
    let original_cache = cached_fstate(&f).expect("admitted original must be SDK-retained");
    assert_eq!(
        (
            original_cache.packet_id(),
            original_cache.timestamp(),
            original_cache.payload()
        ),
        (original.id, original.utc, &[1][..])
    );
    let ticket = prepare_selected_reset(&f).await;
    assert_eq!(f.confirm(&ticket).await.status(), StatusCode::OK);
    let o = operation(&f, Duration::from_secs(16)).await;
    assert_eq!(o["success"], false);
    // The Idle publication the Gateway Board never acknowledges no longer
    // holds the reset: after a bounded wait the recovery supersedes it and
    // goes on to the boards, where GB's own commissioning keeps it from
    // completing.
    assert!(
        !o["message"]
            .as_str()
            .unwrap()
            .contains("undelivered FLIGHT_STATE"),
        "{o}"
    );
    // This is a FAILED reset: the barrier remains closed and no Startup was
    // applied. Queued prelude tails are not claimed empty or drained.
    assert_ne!(
        f.state().operator_admission_barrier.load(Ordering::Acquire),
        0
    );
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Idle
    );
    let after_failure = cached_fstate(&f).unwrap();
    assert_eq!(
        (
            after_failure.packet_id(),
            after_failure.timestamp(),
            after_failure.payload()
        ),
        (original.id, original.utc, original_cache.payload())
    );
    let start = Instant::now();
    until(Duration::from_secs(55), || pending(&f).is_empty()).await;
    assert!(
        !f.pump.is_finished() && !f.receiver.is_finished(),
        "native wire/telemetry worker died"
    );
    assert_eq!(p.entries_dropped.load(Ordering::Acquire), 0);
    assert_eq!(p.observations_dropped.load(Ordering::Acquire), 0);
    assert_ne!(
        f.state().operator_admission_barrier.load(Ordering::Acquire),
        0
    );
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Idle
    );
    let after_retirement = cached_fstate(&f).unwrap();
    assert_eq!(
        (
            after_retirement.packet_id(),
            after_retirement.timestamp(),
            after_retirement.payload()
        ),
        (original.id, original.utc, original_cache.payload())
    );
    let rows = p.received.lock().unwrap();
    let attempts = sedsnet::config::runtime_tuning_config().reliable_max_retries as usize + 1;
    assert_eq!(
        rows.len(),
        attempts,
        "original initial plus every retransmission required"
    );
    assert!(
        rows.iter()
            .all(|r| r.id == original.id && r.utc == original.utc)
    );
    eprintln!(
        "R2_NATURAL_RETIREMENT after_failed_operation_wall={:?} rows={} originalid={:#x} UTC={} ACKs_not_synthesized=true",
        start.elapsed(),
        rows.len(),
        original.id,
        original.utc
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r3_managed_get_api_attempt_and_pending_owner_inventory() {
    crate::mode_suite!(TestFire);
    if separate("r3_managed_get_api_attempt_and_pending_owner_inventory") {
        return;
    }
    let (f, p) = native(None, true).await;
    automatic_idle(&f, &p).await;
    p.refresh.store(true, Ordering::Release);
    let started = Instant::now();
    let mut ledger = Vec::new();
    while started.elapsed() < Duration::from_secs(11) {
        let rows = pending(&f);
        ledger.push((
            started.elapsed().as_millis(),
            rows.iter()
                .map(|r| (r.packet_id, r.retries, r.last_send_ms))
                .collect::<Vec<_>>(),
        ));
        assert!(ledger.len() < 600);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    eprintln!("R3_REAL_GET_LEDGER {ledger:?}");
    assert!(!p.received.lock().unwrap().is_empty());
    // This is a measured inventory, not an assertion that quiet must occur.
    assert!(ledger.iter().any(|(_, rows)| !rows.is_empty()));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r4_new_abort_episode_refuses_second_prepare_after_actual_quiet() {
    crate::mode_suite!(TestFire);
    if separate("r4_new_abort_episode_refuses_second_prepare_after_actual_quiet") {
        return;
    }
    let (f, p) = native(None, true).await;
    // GB's reply to the first operation's request is lost on the radio. It
    // reads GB's Abort latch, and the station takes a latched status that
    // answers no query as that board's Abort: delivered, it would show the
    // Abort before the second PREPARE and leave nothing for that PREPARE's
    // query to discover (row 864).
    f.models
        .iter()
        .find(|(board, _)| *board == Board::GatewayBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .recover_delay = Duration::from_secs(600);
    automatic_idle(&f, &p).await;
    p.refresh.store(true, Ordering::Release);
    let first = prepare_selected_reset(&f).await;
    assert_eq!(f.confirm(&first).await.status(), StatusCode::OK);
    let old = operation(&f, Duration::from_secs(16)).await;
    assert_ne!(old["success"], true);
    let start = Instant::now();
    let mut quiet = None;
    // A bound for the premise, not a measured property: the automatic Idle
    // and then its settle re-send are each pending until the SDK's retries
    // to the refusing peer run out (about 8 s in all on an idle host).
    while start.elapsed() < Duration::from_secs(20) {
        let s = f.state();
        let r = s.topology_router.get().unwrap();
        // A momentary SDK core-busy try is unknown, not pending: the managed
        // refresh of this test-fire cohort keeps the core briefly busy. Only
        // an actually pending control frame breaks the quiet window.
        let pending = s.has_pending_recovery_control_tx()
            || crate::telemetry_task::RECOVERY_CONTROL_TYPES
                .iter()
                .any(|name| {
                    matches!(
                        r.try_has_pending_reliable_tx_type(crate::telemetry_schema::data_type(
                            name
                        )),
                        Ok(true)
                    )
                });
        // The latest FLIGHT_STATE write is sent once more three seconds after
        // the writes settle (8705f26): until that re-send is decided, a quiet
        // window could end with it, in the middle of the checks below.
        let pending = pending || crate::network_variables::flight_state_settle_outstanding();
        if !pending {
            let since = quiet.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(1250) {
                break;
            }
        } else {
            quiet = None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        quiet.is_some_and(|t| t.elapsed() >= Duration::from_millis(1250)),
        "UNAVAILABLE_PREREQUISITE: real managed refresh did not permit quiet; no new ticket was invented"
    );
    let state = f.state();
    let old_pending = state.launch_history.lock().unwrap().recovery_pending();
    let journal = std::fs::read(f.http.directory.join("clock.json")).unwrap();
    // Actual observational Store snapshot includes values, revision, volatile
    // identity and the bytes (or absence) at its real canonical path.
    let stored_before = crate::network_variables::automatic_idle_test_snapshot();
    let cached_before = {
        let packet =
            cached_fstate(&f).expect("actual original cached FSTATE before second PREPARE");
        (
            packet.packet_id(),
            packet.timestamp(),
            packet.sender().to_owned(),
            packet.payload().to_vec(),
        )
    };
    let startup_publications_before = f
        .incoming_startup
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, packet)| {
            packet.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE")
                && packet.payload() == [0]
        })
        .count();
    let applied = applies(&f);
    let controls = f.controller_receipts.lock().unwrap().len();
    let generation = crate::gse::automatic_generation(&state);
    let (before_scope, _, _) = state.board_abort.capture_reset_context(|| 0).unwrap();
    let before_errors = state.board_abort.snapshot(0).active_errors;
    assert!(!before_errors.iter().any(|error| error.board == "GB"));
    let old_gb_queries = f
        .models
        .iter()
        .find(|(board, _)| *board == Board::GatewayBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .requests
        .len();
    let response = prepare_reset_response(&f).await;
    let code = response.status();
    let refused = body(response).await;
    assert_eq!(code, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "recovery_unavailable");
    assert_eq!(
        refused["message"],
        "Scoped reset policy or Abort episode changed; prepare a new intent"
    );
    assert!(
        refused.get("ticket").is_none(),
        "refused PREPARE must not mint a ticket"
    );
    let (after_scope, _, _) = state.board_abort.capture_reset_context(|| 0).unwrap();
    assert_ne!(
        before_scope, after_scope,
        "actual queried Abort episode must fence the original selection"
    );
    assert!(
        state
            .board_abort
            .snapshot(0)
            .active_errors
            .iter()
            .any(|error| error.board == "GB")
    );
    let model = f
        .models
        .iter()
        .find(|(board, _)| *board == Board::GatewayBoard)
        .unwrap()
        .1
        .lock()
        .unwrap();
    assert!(model.requests.len() > old_gb_queries);
    let query = model.requests.last().unwrap().clone();
    assert_eq!(
        query.payload()[1],
        0,
        "second PREPARE only queried; no Apply"
    );
    assert!(model.retained_first.is_some() && model.applied == 0);
    let expected_boot_epoch = (model.boot, model.epoch);
    drop(model);
    let observation = state.board_recovery.inner.lock().unwrap().values
        [index(Board::GatewayBoard).unwrap()]
    .as_ref()
    .expect("actual correlated GB readback")
    .clone();
    assert!(observation.fresh(Stamp::now()));
    assert_eq!(
        observation.value.nonce,
        u64::from_le_bytes(query.payload()[4..12].try_into().unwrap())
    );
    assert_eq!(
        (observation.value.boot, observation.value.epoch),
        expected_boot_epoch
    );
    assert_eq!(
        observation.value.issuer,
        u64::from_le_bytes(query.payload()[24..32].try_into().unwrap())
    );
    assert_ne!(
        observation.value.flags & 1,
        0,
        "actual model reply raised Abort, not fabricated host state"
    );
    assert_eq!(applies(&f), applied);
    assert_eq!(f.controller_receipts.lock().unwrap().len(), controls);
    assert_eq!(crate::gse::automatic_generation(&state), generation);
    assert_eq!(
        state.launch_history.lock().unwrap().recovery_pending(),
        old_pending
    );
    assert_eq!(
        std::fs::read(f.http.directory.join("clock.json")).unwrap(),
        journal
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        stored_before,
        "protective refusal must not change actual Store/canonical bytes"
    );
    let cached_after = {
        let packet =
            cached_fstate(&f).expect("actual original cached FSTATE after protective refusal");
        (
            packet.packet_id(),
            packet.timestamp(),
            packet.sender().to_owned(),
            packet.payload().to_vec(),
        )
    };
    assert_eq!(
        cached_after, cached_before,
        "no new FSTATE identity/source UTC/payload in SDK cache"
    );
    assert_eq!(
        f.incoming_startup
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, packet)| packet.data_type()
                == crate::telemetry_schema::data_type("FLIGHT_STATE")
                && packet.payload() == [0])
            .count(),
        startup_publications_before,
        "no global Startup publication after the refused second PREPARE"
    );
    eprintln!("R4_PROTECTED_SECOND_PREPARE old={old} refused={refused}; no third confirmation");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r5_unshippable_queue_clear_does_not_retire_owner() {
    crate::mode_suite!(TestFire);
    if separate("r5_unshippable_queue_clear_does_not_retire_owner") {
        return;
    }
    let (f, p) = native(None, true).await;
    automatic_idle(&f, &p).await;
    let before = pending(&f);
    assert!(!before.is_empty());
    f.state().topology_router.get().unwrap().clear_tx_queue();
    let after = pending(&f);
    assert!(
        before
            .iter()
            .any(|a| after.iter().any(|b| a.packet_id == b.packet_id)),
        "clearing queued work must not falsely certify retained ownership retirement"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r6_abort_launch_and_unknown_origin_owners_not_discarded() {
    crate::mode_suite!(TestFire);
    if separate("r6_abort_launch_and_unknown_origin_owners_not_discarded") {
        return;
    }
    let (f, p) = native(None, true).await;
    let s = f.state();
    let router = s.topology_router.get().unwrap();
    for value in [15u8, 7u8, 1u8] {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "GS",
            router.network_time_ms().unwrap(),
            Arc::<[u8]>::from([value]),
        )
        .unwrap();
        let id = packet.packet_id();
        router.set_network_variable(packet).unwrap();
        until(Duration::from_secs(2), || {
            pending(&f).iter().any(|r| r.packet_id == id)
        })
        .await;
        assert!(pending(&f).iter().any(|r| r.packet_id == id));
    }
    // Actual manual-intent primitive; explicitly not an HTTP or actuator proof.
    let epoch = s.manual_abort_intent.request();
    assert_eq!(s.manual_abort_intent.pending_epoch(), Some(epoch));
    assert!(!pending(&f).is_empty());
    assert_eq!(applies(&f), 0);
    assert!(p.received.lock().unwrap().iter().all(|r| r.utc > 0));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r7_old_auto_publication_must_not_cross_closed_recovery() {
    crate::mode_suite!(TestFire);
    if separate("r7_old_auto_publication_must_not_cross_closed_recovery") {
        return;
    }
    let (f, p) = native(None, true).await;
    let release = Release(p.clone());
    hold_last_required(&f, &p).await;
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cache = cached_fstate(&f);
    let s = f.state();
    let g = crate::gse::automatic_generation(&s);
    crate::gse::reset_generation::close_operator_admission(&s, g, 77).unwrap();
    p.release();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(release);
    assert_eq!(
        s.local_flight_state_snapshot(),
        crate::types::FlightState::Startup,
        "EXPECTED_OLD_RED: automatic receive publication crossed closed admission"
    );
    assert!(p.received.lock().unwrap().is_empty());
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    assert!(
        !s.topology_router
            .get()
            .unwrap()
            .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_STATE"))
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r8_original_receive_must_not_survive_real_reset_aba() {
    crate::mode_suite!(TestFire);
    if separate("r8_original_receive_must_not_survive_real_reset_aba") {
        return;
    }
    let (f, p) = native(None, false).await;
    let release = Release(p.clone());
    hold_last_required(&f, &p).await;
    let old = crate::gse::automatic_generation(&f.state());
    let ticket = prepare_selected_reset(&f).await;
    assert_eq!(f.confirm(&ticket).await.status(), StatusCode::OK);
    let result = operation(&f, Duration::from_secs(12)).await;
    assert_eq!(
        result["success"], true,
        "native encoded context prerequisite {result}"
    );
    assert!(crate::gse::automatic_generation(&f.state()) > old);
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cache = cached_fstate(&f);
    p.release();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(release);
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup,
        "EXPECTED_OLD_RED: old captured receive crossed actual reset-generation ABA"
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    assert!(
        !p.received
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.value == Some(1)),
        "no new old-event Idle owner"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r9_actual_auto_publication_requires_inflight_claim() {
    crate::mode_suite!(TestFire);
    if separate("r9_actual_auto_publication_requires_inflight_claim") {
        return;
    }
    let (f, p) = native(None, true).await;
    let release = Release(p.clone());
    p.block_commit.store(true, Ordering::Release);
    native_contact_prelude(&f, &p, PreludeGoal::ActualPreparedHook)
        .await
        .unwrap();
    let count = f.state().operator_dispatch_inflight.load(Ordering::Acquire);
    p.release();
    drop(release);
    assert!(
        count > 0,
        "EXPECTED_OLD_RED: actual automatic publisher performing durable IO owns no counted dispatch claim"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r10_actual_stop_during_state_commit_must_prevent_late_idle() {
    crate::mode_suite!(TestFire);
    if separate("r10_actual_stop_during_state_commit_must_prevent_late_idle") {
        return;
    }
    let (f, p) = native(None, true).await;
    let release = Release(p.clone());
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cache = cached_fstate(&f);
    p.block_commit.store(true, Ordering::Release);
    native_contact_prelude(&f, &p, PreludeGoal::ActualPreparedHook)
        .await
        .unwrap();
    let epoch = f.state().manual_abort_intent.request();
    p.release();
    drop(release);
    // RAM-only successor: pause the real prepared-admission boundary, not a
    // removed automatic disk commit. Completion must be observed before the
    // no-effects assertion; absence of incoming traffic alone proves nothing.
    until(Duration::from_secs(3), || {
        p.automatic_completed.load(Ordering::Acquire)
    })
    .await;
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(crate::network_variables::flight_state(), 0);
    assert!(pending(&f).is_empty());
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    assert!(
        !p.received
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.value == Some(1) && r.manual >= epoch),
        "EXPECTED_OLD_RED: old automatic Idle reached SDK after independently retained Manual Stop"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r11_cancel_prepared_receiver_has_no_late_automatic_effects() {
    crate::mode_suite!(TestFire);
    if separate("r11_cancel_prepared_receiver_has_no_late_automatic_effects") {
        return;
    }
    let (f, p) = native(None, true).await;
    let release = Release(p.clone());
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cache = cached_fstate(&f);
    p.block_commit.store(true, Ordering::Release);
    native_contact_prelude(&f, &p, PreludeGoal::ActualPreparedHook)
        .await
        .unwrap();
    assert!(f.state().operator_dispatch_inflight.load(Ordering::Acquire) > 0);
    // telemetry_task is a parent wrapper; cancel the exact owning packet
    // worker, not its JoinHandle-owning parent. Outer cancellation alone does
    // NOT revoke a valid counted child intent (prior failure retained).
    let cancellation = p
        .packet_worker_abort
        .lock()
        .unwrap()
        .clone()
        .expect("actual packet worker registered");
    cancellation.abort();
    p.release();
    drop(release);
    until(Duration::from_secs(3), || cancellation.is_finished()).await;
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    assert!(pending(&f).is_empty());
    assert!(p.received.lock().unwrap().is_empty());
    assert_eq!(
        f.state().operator_dispatch_inflight.load(Ordering::Acquire),
        0
    );
}
fn r12_failure_snapshot(phase: &'static str, f: &Fixture, p: &Probe) {
    let state = f.state();
    let local = state
        .state
        .try_lock()
        .map(|v| format!("{v:?}"))
        .unwrap_or_else(|e| format!("unavailable:{e:?}"));
    let contacts = match state.board_status.try_lock() {
        Ok(map) => json!(FILL.iter().map(|board|json!({
            "board":board.sender_id(),"last_seen_ms":map.get(board).and_then(|r|r.last_seen_ms)
        })).collect::<Vec<_>>()),
        Err(error) => json!({"unavailable":format!("{error:?}")}),
    };
    let received = match p.received.try_lock() {
        Ok(rows) => json!({"count":rows.len(),"first8":rows.iter().take(8).map(|r|
            json!({"id":r.id,"utc":r.utc,"value":r.value,"manual":r.manual})).collect::<Vec<_>>()}),
        Err(error) => json!({"unavailable":format!("{error:?}")}),
    };
    let packet_worker = match p.packet_worker_abort.try_lock() {
        Ok(handle) => json!(handle.as_ref().map(tokio::task::AbortHandle::is_finished)),
        Err(error) => json!({"unavailable":format!("{error:?}")}),
    };
    let snapshot = json!({"phase":phase,"local_state":local,"contacts":contacts,
        "automatic_completed":p.automatic_completed.load(Ordering::Acquire),
        "final_commit_outcomes":p.final_commit_counts(),
        "final_outcome_observer_losses":crate::recovery_pending_probe::final_outcome_observer_losses(),
        "received":received,"refusal_errors":p.refusal_errors.load(Ordering::Acquire),
        "observations_dropped":p.observations_dropped.load(Ordering::Acquire),
        "entries_dropped":p.entries_dropped.load(Ordering::Acquire),
        "wire_dropped":p.wire_dropped.load(Ordering::Acquire),
        "sequence_ticks":p.sequence_ticks.load(Ordering::Acquire),
        "generation":crate::gse::automatic_generation(&state),
        "operator_inflight":state.operator_dispatch_inflight.load(Ordering::Acquire),
        "barrier":state.operator_admission_barrier.load(Ordering::Acquire),
        "shutdown_requested":state.shutdown_requested.load(Ordering::Acquire),
        "pump_finished":f.pump.is_finished(),"receiver_finished":f.receiver.is_finished(),
        "packet_worker_finished":packet_worker,
        "pending":"not_sampled_no_nonblocking_SDK_export",
        "scope":"post-expired-original/non-atomic/try-only; no extra heartbeat, query, SDK export, provider, clock or retry; completed is returned-not-success"});
    eprintln!("R12_ORIGINAL_PREREQUISITE_FAILURE {snapshot}");
}
// R12-only observation. Same original limit/20ms predicate cadence. A failed
// original wait is never retried, extended or repaired by this diagnostic.
async fn r12_until(
    phase: &'static str,
    f: &Fixture,
    p: &Probe,
    mut condition: impl FnMut() -> bool,
) {
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if result.is_err() {
        r12_failure_snapshot(phase, f, p);
    }
    result.unwrap_or_else(|error| {
        panic!("R12 original three-second prerequisite {phase} failed: {error}")
    });
}
