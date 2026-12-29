// First-uncertainty reconciliation, marker failures, proxy leases and journal restarts.

#[tokio::test]
async fn retained_first_uncertainty_reconciles_only_identity_then_requires_third_human_intent() {
    if isolated(
        "retained_first_uncertainty_reconciles_only_identity_then_requires_third_human_intent",
    ) {
        return;
    }
    let fixture = Fixture::new().await;
    {
        let mut m = fixture
            .models
            .iter()
            .find(|(b, _)| *b == Board::ActuatorBoard)
            .unwrap()
            .1
            .lock()
            .unwrap();
        m.boot = u64::MAX;
        m.result = 7;
        m.fail_first_readback = true;
    }
    for board in BOARDS {
        fixture.query(board).await;
    }
    let recoveries = || crate::launch_lock::valve_board_recoveries_for_test(&fixture.http.state);
    let before = recoveries();
    let first = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&first).await.status(), StatusCode::OK);
    assert_eq!(fixture.terminal().await["success"], false);
    // The commissioning leg failed first: the Valve Board was not reached,
    // so the launch lock does not end.
    assert_eq!(recoveries(), before, "VB not reached");
    let marker = fixture
        .http
        .state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .unwrap();
    let first_target = marker
        .targets
        .iter()
        .find(|target| target.board == "AB")
        .unwrap();
    let original = first_target.original_first.clone().unwrap();
    assert_eq!(original, first_target.intent);
    let counts: Vec<_> = fixture
        .models
        .iter()
        .map(|(_, m)| m.lock().unwrap().applied)
        .collect();
    for board in BOARDS {
        fixture.query(board).await;
    }
    let status = body(
        super::super::tests::http(
            fixture.state(),
            "GET",
            "/api/board-recovery/status",
            Some("operator"),
            Value::Null,
        )
        .await,
    )
    .await;
    let ab = status["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "AB")
        .unwrap();
    assert_eq!(ab["boot"], "0000000000000000");
    assert_eq!(ab["identity_kind"], "retained_first_uncertainty");
    assert_eq!(ab["first_uncertainty_reconcilable"], true);
    assert_eq!(ab["capabilities"]["reset_startup"], true);
    let second = fixture.prepare("reset_startup", None).await;
    assert!(
        second["summary"]
            .as_str()
            .unwrap()
            .contains("Identity reconciliation ONLY")
    );
    assert_eq!(fixture.confirm(&second).await.status(), StatusCode::OK);
    let op = fixture.terminal().await;
    assert_eq!(op["success"], false, "{op}");
    assert_eq!(
        fixture
            .models
            .iter()
            .map(|(_, m)| m.lock().unwrap().applied)
            .collect::<Vec<_>>(),
        counts,
        "no normal target may reset/apply in identity-only attempt"
    );
    // Identity reconciliation resets no board: the launch lock stays.
    assert_eq!(recoveries(), before, "reconcile-only");
    let marker = fixture
        .http
        .state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .unwrap();
    let target = marker.targets.iter().find(|t| t.board == "AB").unwrap();
    assert_eq!(target.original_first.as_ref(), Some(&original));
    assert_eq!(target.uncertain_first.as_ref(), Some(&original));
    assert_eq!(target.intent.boot(), u64::MAX);
    assert_ne!(target.intent.nonce(), original.nonce());
    assert!(target.intent.source_utc_ms > original.source_utc_ms);
    assert!(!marker.published);
    for board in BOARDS {
        fixture.query(board).await;
    }
    let third = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&third).await.status(), StatusCode::OK);
    let op = fixture.terminal().await;
    assert_eq!(op["success"], true, "{op}");
    assert_eq!(recoveries(), before + 1, "VB reset by the third attempt");
    let marker = fixture
        .http
        .state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .unwrap();
    let target = marker.targets.iter().find(|t| t.board == "AB").unwrap();
    assert_eq!(target.intent.boot(), 1);
    assert_eq!(target.original_first.as_ref(), Some(&original));
    assert_eq!(target.uncertain_first.as_ref(), Some(&original));
    assert!(marker.published);
    let model = fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::ActuatorBoard)
        .unwrap()
        .1
        .lock()
        .unwrap();
    assert_eq!(model.applied, 1);
    let failed_nonce = original.nonce();
    let cached = model.seen.get(&failed_nonce).unwrap();
    assert_eq!(
        u64::from_le_bytes(cached[12..20].try_into().unwrap()),
        0,
        "failed FIRST tuple remains readonly retired, never rewritten as current success"
    );
}
#[tokio::test]
async fn unsealed_supported_io_generation_zero_never_becomes_virgin_or_recovery_authority() {
    if isolated("unsealed_supported_io_generation_zero_never_becomes_virgin_or_recovery_authority")
    {
        return;
    }
    let fixture = Fixture::new().await;
    {
        let mut m = fixture
            .models
            .iter()
            .find(|(b, _)| *b == Board::ActuatorBoard)
            .unwrap()
            .1
            .lock()
            .unwrap();
        m.boot = 0;
        m.result = 7;
    }
    fixture.query(Board::ActuatorBoard).await;
    let state = fixture.state();
    let status = body(
        super::super::tests::http(
            state.clone(),
            "GET",
            "/api/board-recovery/status",
            Some("operator"),
            Value::Null,
        )
        .await,
    )
    .await;
    let ab = status["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "AB")
        .unwrap();
    assert_eq!(ab["first_uncertainty_reconcilable"], false);
    assert_eq!(ab["capabilities"]["recover"], false);
    let response=super::super::tests::http(state.clone(),"POST","/api/board-recovery/prepare",Some("operator"),json!({"action":"recover_abort","board":"AB","mode":null,"backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .is_none()
    );
    assert!(fixture.models.iter().all(|(_, model)| {
        model
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|packet| packet.payload()[1] == 0)
    }));
}
#[tokio::test]
async fn actual_marker_write_failure_has_zero_sdk_recovery_effects_and_keeps_closed() {
    if isolated("actual_marker_write_failure_has_zero_sdk_recovery_effects_and_keeps_closed") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    std::fs::create_dir(fixture.http.directory.join("clock.json")).unwrap();
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], false, "{operation}");
    assert_ne!(
        fixture
            .http
            .state
            .operator_admission_barrier
            .load(Ordering::Acquire),
        0
    );
    assert!(
        fixture.models.iter().all(|(_, model)| model
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|packet| packet.payload()[1] == 0)),
        "no board mutation may precede durable marker verification"
    );
}
#[tokio::test]
async fn actual_proxy_lease_blocks_mutation_and_old_capability_cannot_reopen_after_actor() {
    if isolated("actual_proxy_lease_blocks_mutation_and_old_capability_cannot_reopen_after_actor") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let proxy = crate::command_proxy::recovery::TestPrimaryAdmission::register();
    let old_boot = proxy.boot();
    let lease = proxy.admit(old_boot).unwrap();
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !proxy.closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(proxy.admit(old_boot).is_err());
    assert_ne!(proxy.boot(), old_boot);
    assert!(
        fixture.models.iter().all(|(_, model)| model
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|packet| packet.payload()[1] == 0)),
        "no mutation while actual pre-recovery proxy lease lives"
    );
    drop(lease);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], true, "{operation}");
    assert!(!proxy.closed());
    assert!(proxy.admit(old_boot).is_err());
    drop(proxy.admit(proxy.boot()).unwrap());
}
#[tokio::test]
async fn actual_operator_claim_quiesces_before_receiver_and_durable_board_intent() {
    if isolated("actual_operator_claim_quiesces_before_receiver_and_durable_board_intent") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let state = fixture.state();
    let generation = crate::gse::automatic_generation(&state);
    let claim = crate::gse::claim_operator_dispatch(&state, generation).unwrap();
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.operator_admission_barrier.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 1);
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .is_none()
    );
    assert!(fixture.models.iter().all(|(_, model)| {
        model
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|packet| packet.payload()[1] == 0)
    }));
    drop(claim);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], true, "{operation}");
}
#[tokio::test]
async fn metadata_only_first_uncertainty_keeps_unknown_state_and_no_physical_proof() {
    if isolated("metadata_only_first_uncertainty_keeps_unknown_state_and_no_physical_proof") {
        return;
    }
    let fixture = Fixture::new().await;
    {
        let mut model = fixture
            .models
            .iter()
            .find(|(board, _)| *board == Board::RFBoard)
            .unwrap()
            .1
            .lock()
            .unwrap();
        model.boot = u64::MAX;
        model.result = 7;
        model.state = 255;
        model.fail_first_readback = true;
    }
    for board in BOARDS {
        fixture.query(board).await;
    }
    let first = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&first).await.status(), StatusCode::OK);
    assert_eq!(fixture.terminal().await["success"], false);
    for board in BOARDS {
        fixture.query(board).await;
    }
    let status = body(
        super::super::tests::http(
            fixture.state(),
            "GET",
            "/api/board-recovery/status",
            Some("operator"),
            Value::Null,
        )
        .await,
    )
    .await;
    let rf = status["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "RF")
        .unwrap();
    assert!(rf["state"].is_null());
    assert!(rf["safe_outputs"].is_null());
    assert!(rf["commanded_outputs"].is_null());
    assert_eq!(rf["physical_position_verified"], false);
    assert_eq!(rf["first_uncertainty_reconcilable"], true);
    // Supported targeted metadata Startup is explicit; it certifies no
    // physical state or successful reconciliation of this uncertain board.
    assert_eq!(rf["capabilities"]["recover"], true);
    assert_eq!(rf["capabilities"]["reset_startup"], true);
    let second = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&second).await.status(), StatusCode::OK);
    assert_eq!(fixture.terminal().await["success"], false);
    for (_, model) in &fixture.models {
        assert_eq!(
            model.lock().unwrap().applied,
            0,
            "metadata reconciliation must not apply any normal/physical target"
        );
    }
    let rf = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::RFBoard)
        .unwrap()
        .1
        .lock()
        .unwrap();
    assert_eq!((rf.boot, rf.state), (1, 255));
    assert_ne!(
        fixture
            .http
            .state
            .operator_admission_barrier
            .load(Ordering::Acquire),
        0
    );
}
#[tokio::test]
async fn actual_vb_preflight_rejects_false_safe_mask_zero_and_preserves_real_safe_six() {
    if isolated("actual_vb_preflight_rejects_false_safe_mask_zero_and_preserves_real_safe_six") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::ValveBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .output_override = Some(0);
    fixture.query(Board::ValveBoard).await;
    let state = fixture.state();
    let response=super::super::tests::http(state.clone(),"POST","/api/board-recovery/prepare",Some("operator"),json!({"action":"recover_abort","board":"VB","mode":null,"backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(fixture.models.iter().all(|(_, model)| {
        model
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|packet| packet.payload()[1] == 0)
    }));
    fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::ValveBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .output_override = None;
    fixture.query(Board::ValveBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("VB")).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], true, "{operation}");
    let row = state.board_recovery.inner.lock().unwrap().values[index(Board::ValveBoard).unwrap()]
        .as_ref()
        .unwrap()
        .value
        .clone();
    assert_eq!(row.outputs, 6);
    assert!(row.flags & 2 != 0);
}
#[tokio::test]
async fn real_journal_restart_starts_closed_and_fresh_backend_can_only_explicitly_reconcile() {
    if isolated(
        "real_journal_restart_starts_closed_and_fresh_backend_can_only_explicitly_reconcile",
    ) {
        return;
    }
    let first = Fixture::new().await;
    {
        let mut model = first
            .models
            .iter()
            .find(|(board, _)| *board == Board::ActuatorBoard)
            .unwrap()
            .1
            .lock()
            .unwrap();
        model.boot = u64::MAX;
        model.result = 7;
        model.fail_first_readback = true;
    }
    first.query(Board::ActuatorBoard).await;
    let old_ticket = first.prepare("recover_abort", Some("AB")).await;
    assert_eq!(first.confirm(&old_ticket).await.status(), StatusCode::OK);
    assert_eq!(first.terminal().await["success"], false);
    let journal = std::fs::read(first.http.directory.join("clock.json")).unwrap();
    let old_marker = first
        .http
        .state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .unwrap();
    let original = old_marker.targets[0].original_first.clone().unwrap();
    let retained = first.models.clone();
    let counts: Vec<_> = retained
        .iter()
        .map(|(_, model)| model.lock().unwrap().requests.len())
        .collect();
    drop(first);
    tokio::task::yield_now().await;
    // Retain the same board application owner/failed tuple; reconnect its
    // in-memory SDK wire to a fresh host process-style state/auth/runtime.
    let restarted = Fixture::from_saved(Some(journal), Some(retained)).await;
    assert_eq!(
        restarted
            .http
            .state
            .operator_admission_barrier
            .load(Ordering::Acquire),
        old_marker.owner
    );
    assert!(crate::gse::capture_operator_origin(&restarted.http.state).is_none());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        restarted
            .models
            .iter()
            .map(|(_, model)| model.lock().unwrap().requests.len())
            .collect::<Vec<_>>(),
        counts,
        "restart cannot autoquery/apply/replay pending intents"
    );
    assert_eq!(
        restarted.confirm(&old_ticket).await.status(),
        StatusCode::CONFLICT
    );
    restarted.query(Board::ActuatorBoard).await;
    let fresh = restarted.prepare("recover_abort", Some("AB")).await;
    assert_ne!(fresh["backend_instance"], old_ticket["backend_instance"]);
    assert_ne!(fresh["principal_context"], old_ticket["principal_context"]);
    assert_eq!(restarted.confirm(&fresh).await.status(), StatusCode::OK);
    let operation = restarted.terminal().await;
    assert_eq!(
        operation["success"], false,
        "identity reconciliation is never stateapply: {operation}"
    );
    let marker = restarted
        .http
        .state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .unwrap();
    assert_eq!(marker.targets[0].original_first.as_ref(), Some(&original));
    assert_eq!(marker.targets[0].intent.boot(), u64::MAX);
    assert_ne!(marker.backend, old_marker.backend);
    assert!(marker.origin_utc_ms > old_marker.origin_utc_ms);
    let model = restarted
        .models
        .iter()
        .find(|(board, _)| *board == Board::ActuatorBoard)
        .unwrap()
        .1
        .lock()
        .unwrap();
    assert_eq!(model.boot, 1);
    assert_eq!(model.applied, 0);
}
