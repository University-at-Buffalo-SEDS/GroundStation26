use super::*;
fn isolated(name: &str) -> bool {
    if std::env::var_os("RETAINED_CONCURRENT_CHILD").is_some() {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env("RETAINED_CONCURRENT_CHILD", "1")
        .env("GS_RRLS_ROLE", "rrls")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    true
}
fn observation(revision: u64, first: bool) -> Vec<u8> {
    let mut bytes = vec![0; 88];
    bytes[0] = 1;
    bytes[57] = 5;
    bytes[75..83].copy_from_slice(&revision.to_le_bytes());
    bytes[83] = 0b111110 | u8::from(first);
    bytes[85..87].copy_from_slice(&u16::MAX.to_le_bytes());
    bytes[87] = 2;
    bytes
}
async fn entered(pause: &WritePause) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !pause.entered() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_write_keeps_actual_cp_readiness_and_http_manual_stop_responsive() {
    if isolated(
        "command_proxy::retained_config::tests::held_write_keeps_actual_cp_readiness_and_http_manual_stop_responsive",
    ) {
        return;
    }
    use tower::ServiceExt;
    assert!(
        crate::rrls::is_rrls(),
        "real RRLS HTTP Stop path is the production-reachable case"
    );
    let (root, p, r, mut primary, mut rr, pv, rv) = super::super::tests::connected();
    let mut worker = Worker::open_at(
        Arc::new(Pairing::from_file(&root.0.join("rrls.json")).unwrap()),
        root.0.join("configuration.json"),
    );
    worker.idle().await;
    let pause = hold_next_write();
    let before = Instant::now();
    worker.accepted(Mode::Hitl, [1; 16], &observation(9, false), 0);
    assert!(before.elapsed() < std::time::Duration::from_secs(1));
    entered(&pause).await;
    tokio::time::timeout(std::time::Duration::from_millis(200), worker.service())
        .await
        .expect("CP tick must not wait for filesystem");
    assert!(snapshot(Some(Mode::Hitl), true).persistence_pending);
    let query = rr.query_for_readiness(&r, rv, true).unwrap();
    let super::super::Received::Reply(reply) = primary.receive(&p, pv, Mode::Hitl, &query).unwrap()
    else {
        panic!("readiness reply")
    };
    assert!(primary.take_readiness_demand());
    assert!(matches!(
        rr.receive(&r, rv, Mode::Normal, &reply).unwrap(),
        super::super::Received::Capability { .. }
    ));
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    super::super::handler_tests::user(&state.auth, true, false, false, &["Abort"]);
    crate::ensure_auth_sessions_table(&state.auth_db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES (?,'operator','password',1,1,0,9223372036854775807)").bind(crate::auth::session_row_key("retained-token")).execute(&state.auth_db).await.unwrap();
    let old = state.manual_abort_intent.epoch();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::web::router(state.clone(), String::new()).oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/command")
                .header("content-type", "application/json")
                .header("authorization", "Bearer retained-token")
                .body(axum::body::Body::from("\"Abort\""))
                .unwrap(),
        ),
    )
    .await
    .expect("manual Stop must not wait for metadata fsync")
    .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
    assert!(state.manual_abort_intent.epoch() > old);
    let closing_before = presentation().lock().unwrap().connection;
    let shutdown = tokio::spawn(worker.shutdown());
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let entered = presentation().lock().unwrap().connection != closing_before;
            if entered {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual writer shutdown must reach its closure boundary");
    assert!(
        !shutdown.is_finished(),
        "actual owned writer must be joined before terminal receipt"
    );
    pause.release();
    shutdown.await.unwrap();
    assert_eq!(snapshot(Some(Mode::Hitl), false).status, "disconnected");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coalesced_saturation_mode_change_disconnect_and_shutdown_never_publish_old_current() {
    if isolated(
        "command_proxy::retained_config::tests::coalesced_saturation_mode_change_disconnect_and_shutdown_never_publish_old_current",
    ) {
        return;
    }
    let (root, _, pairing) = fixture();
    let path = root.0.join("configuration.json");
    let pairing = Arc::new(pairing);
    let mut worker = Worker::open_at(pairing.clone(), path.clone());
    worker.idle().await;
    let first = hold_next_write();
    worker.accepted(Mode::Hitl, [1; 16], &observation(9, false), 0);
    entered(&first).await;
    for index in 10..1011 {
        worker.accepted(Mode::Hitl, [1; 16], &observation(index, index % 2 == 0), 0);
    }
    assert!(worker.job.is_some());
    assert!(
        worker.pending.is_some(),
        "only one fixed latest slot, not a growing queue"
    );
    worker.accepted(Mode::Normal, [2; 16], &observation(1, false), 0);
    let second = hold_next_write();
    first.release();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !second.entered() {
            worker.service().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        snapshot(Some(Mode::Hitl), true).status,
        "unknown",
        "late old-boot write must not publish old settings"
    );
    assert_eq!(snapshot(Some(Mode::Normal), true).status, "unknown");
    disconnected();
    second.release();
    worker.idle().await;
    let value = snapshot(Some(Mode::Normal), true);
    assert_eq!(value.status, "disconnected");
    assert_eq!(value.settings, [None, None, None, Some(false)]);
    assert!(
        value.record_generation.unwrap() <= 3,
        "intermediate coalesced changes do not fsync per packet"
    );
    let (_, saved) = Store::open(path, &pairing).unwrap();
    let saved = saved.unwrap();
    assert_eq!(saved.boot, [2; 16]);
    assert_eq!(saved.mode, Mode::Normal);
    // Finite publication serials never permit an old completion to become
    // Current after a conflicting offer at exhaustion.
    let third = hold_next_write();
    worker.serial = u64::MAX - 1;
    worker.accepted(Mode::Hitl, [3; 16], &observation(2, false), 0);
    entered(&third).await;
    worker.accepted(Mode::Hitl, [3; 16], &observation(2, true), 0);
    assert_eq!(snapshot(Some(Mode::Hitl), true).status, "unknown");
    third.release();
    worker.idle().await;
    assert_eq!(snapshot(Some(Mode::Hitl), true).status, "unknown");
    assert!(snapshot(Some(Mode::Hitl), true).error.is_some());
    worker.shutdown().await;
}
#[test]
fn same_revision_knowledge_enrichment_is_not_a_contradiction() {
    let (root, _, pairing) = fixture();
    let (mut store, _) = Store::open(root.0.join("configuration.json"), &pairing).unwrap();
    let partial = Policy {
        settings: [Some(false), None, None, None],
        source_revision: 9,
        signed_test_fire_scope: None,
    };
    store
        .accept(&pairing, Mode::Hitl, [1; 16], Some(partial))
        .unwrap();
    let complete = store
        .accept(&pairing, Mode::Hitl, [1; 16], policy())
        .unwrap()
        .unwrap();
    assert_eq!(complete.policies, policy().unwrap().settings);
}

fn fixture() -> (
    crate::recording_export::tests::TestDirectory,
    Pairing,
    Pairing,
) {
    super::super::tests::fixtures()
}
fn policy() -> Option<Policy> {
    Some(Policy {
        settings: [Some(false), Some(true), Some(true), Some(false)],
        source_revision: 9,
        signed_test_fire_scope: Some(false),
    })
}
#[test]
fn signed_roundtrip_deduplicates_unrelated_source_revisions_and_binds_mode_boot_key() {
    let (root, _, pairing) = fixture();
    let path = root.0.join("configuration.json");
    let (mut store, saved) = Store::open(path.clone(), &pairing).unwrap();
    assert!(saved.is_none());
    let first = store.save(&pairing, Mode::Hitl, [1; 16], policy()).unwrap();
    assert_eq!(first.generation, 1);
    let original = read(&path).unwrap();
    let unchanged = store
        .save(
            &pairing,
            Mode::Hitl,
            [1; 16],
            Some(Policy {
                source_revision: 700,
                ..policy().unwrap()
            }),
        )
        .unwrap();
    assert_eq!(unchanged, first);
    assert_eq!(read(&path).unwrap(), original);
    let (_, restored) = Store::open(path.clone(), &pairing).unwrap();
    assert_eq!(restored, Some(first));
    let changed = store
        .save(
            &pairing,
            Mode::Normal,
            [2; 16],
            Some(Policy {
                settings: [None, None, None, Some(true)],
                source_revision: 900,
                signed_test_fire_scope: Some(false),
            }),
        )
        .unwrap();
    assert_eq!(changed.generation, 2);
    assert!(changed.policies[..3].iter().all(Option::is_none));
    let (_, _, mut wrong) = fixture();
    wrong.public.installation_id = "other".into();
    assert!(Store::open(path.clone(), &wrong).is_err());
    wrong.public.installation_id = pairing.public.installation_id.clone();
    wrong.public.station_id = "other-rrls".into();
    assert!(Store::open(path.clone(), &wrong).is_err());
    wrong.public.station_id = pairing.public.station_id.clone();
    wrong.public.verify_key = "changed-public-key".into();
    assert!(Store::open(path.clone(), &wrong).is_err());
    let mut tampered: serde_json::Value = serde_json::from_slice(&read(&path).unwrap()).unwrap();
    tampered["configuration"]["policies"][3] = serde_json::json!(false);
    std::fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();
    assert!(Store::open(path, &pairing).is_err());
}
#[test]
fn older_changed_source_revision_keeps_newer_receipt_and_equal_conflict_refuses() {
    let (root, _, pairing) = fixture();
    let path = root.0.join("configuration.json");
    let (mut store, _) = Store::open(path.clone(), &pairing).unwrap();
    let latest = store
        .accept(
            &pairing,
            Mode::Hitl,
            [1; 16],
            Some(Policy {
                source_revision: 20,
                ..policy().unwrap()
            }),
        )
        .unwrap()
        .unwrap();
    let bytes = read(&path).unwrap();
    let mut older = policy().unwrap();
    older.source_revision = 19;
    older.settings[0] = Some(true);
    assert!(
        store
            .accept(&pairing, Mode::Hitl, [1; 16], Some(older))
            .unwrap()
            .is_none()
    );
    assert_eq!(store.saved, Some(latest.clone()));
    assert_eq!(read(&path).unwrap(), bytes);
    older.source_revision = 20;
    assert!(
        store
            .accept(&pairing, Mode::Hitl, [1; 16], Some(older))
            .is_err()
    );
    assert_eq!(read(&path).unwrap(), bytes);
    older.source_revision = 21;
    let next = store
        .accept(&pairing, Mode::Hitl, [1; 16], Some(older))
        .unwrap()
        .unwrap();
    assert_eq!(next.generation, latest.generation + 1);
    // A verified new boot does not borrow the old boot's revision domain.
    older.source_revision = 1;
    assert_eq!(
        store
            .accept(&pairing, Mode::Hitl, [2; 16], Some(older))
            .unwrap()
            .unwrap()
            .boot,
        [2; 16]
    );
}

#[test]
fn signed_compile_scope_is_distinct_from_hitl_mode_and_unknown_never_inherits() {
    let (root, _, pairing) = fixture();
    let path = root.0.join("configuration.json");
    let (mut store, _) = Store::open(path.clone(), &pairing).unwrap();
    let flight = store.save(&pairing, Mode::Hitl, [1; 16], policy()).unwrap();
    let test_fire = store
        .save(
            &pairing,
            Mode::Hitl,
            [1; 16],
            Some(Policy {
                signed_test_fire_scope: Some(true),
                ..policy().unwrap()
            }),
        )
        .unwrap();
    assert_eq!(test_fire.generation, flight.generation + 1);
    assert_eq!(test_fire.signed_test_fire_scope, Some(true));
    let unknown = store.save(&pairing, Mode::Hitl, [2; 16], None).unwrap();
    assert_eq!(unknown.signed_test_fire_scope, None);
    assert_eq!(unknown.policies, [None; 4]);
    let (_, restored) = Store::open(path, &pairing).unwrap();
    assert_eq!(restored, Some(unknown));
}

#[test]
fn corrupt_unknown_oversize_and_failed_disk_never_become_saved_proof_off() {
    let (root, _, pairing) = fixture();
    let path = root.0.join("configuration.json");
    std::fs::write(&path, b"{broken").unwrap();
    assert!(Store::open(path.clone(), &pairing).is_err());
    assert_eq!(read(&path).unwrap(), b"{broken");
    std::fs::write(&path, vec![0; MAX_BYTES as usize + 1]).unwrap();
    assert!(Store::open(path.clone(), &pairing).is_err());
    std::fs::remove_file(&path).unwrap();
    let (mut store, _) = Store::open(path.clone(), &pairing).unwrap();
    std::fs::create_dir(path.with_extension("config-pending")).unwrap();
    assert!(store.save(&pairing, Mode::Hitl, [1; 16], policy()).is_err());
    assert_eq!(store.generation, 1);
    assert!(store.saved.is_none());
    assert!(!path.exists());
    std::fs::remove_dir(path.with_extension("config-pending")).unwrap();
    let unknown = store.save(&pairing, Mode::Hitl, [1; 16], None).unwrap();
    assert_eq!(unknown.policies, [None; 4]);
    assert_eq!(unknown.source_revision, None);
    store.generation = u64::MAX;
    assert!(store.save(&pairing, Mode::Hitl, [2; 16], policy()).is_err());
}
#[tokio::test]
async fn worker_restart_ttl_disconnect_and_save_failure_are_presentation_only() {
    if std::env::var_os("RETAINED_CONFIG_CHILD").is_none() {
        let output=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","command_proxy::retained_config::tests::worker_restart_ttl_disconnect_and_save_failure_are_presentation_only","--nocapture"]).env("RETAINED_CONFIG_CHILD","1").output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let (root, _, pairing) = fixture();
    let pairing = Arc::new(pairing);
    let path = root.0.join("configuration.json");
    let mut worker = Worker::open_at(pairing.clone(), path.clone());
    worker.idle().await;
    assert_eq!(snapshot(Some(Mode::Hitl), true).status, "unknown");
    // Valid signed-observation format; actual signed CP acceptance integration
    // is covered separately by the cross-compiled producer/receiver fixture.
    let mut bytes = vec![0; 88];
    bytes[0] = 1;
    bytes[57] = 5;
    bytes[75..83].copy_from_slice(&9u64.to_le_bytes());
    bytes[83] = 0b111110;
    bytes[84] = 0;
    bytes[85..87].copy_from_slice(&u16::MAX.to_le_bytes());
    bytes[87] = 2;
    worker.accepted(Mode::Hitl, [1; 16], &bytes, 0);
    worker.idle().await;
    let current = snapshot(Some(Mode::Hitl), true);
    assert_eq!(current.status, "current");
    assert_eq!(current.signed_test_fire_scope, Some(false));
    assert_eq!(
        current.settings,
        [Some(false), Some(true), Some(true), Some(false)]
    );
    presentation().lock().unwrap().accepted =
        Some(Instant::now() - std::time::Duration::from_millis(1501));
    assert_eq!(snapshot(Some(Mode::Hitl), true).status, "last_known");
    disconnected();
    assert_eq!(snapshot(Some(Mode::Hitl), true).status, "disconnected");
    assert_eq!(snapshot(Some(Mode::Normal), true).settings, [None; 4]);
    worker.shutdown().await;
    let mut restarted = Worker::open_at(pairing.clone(), path.clone());
    restarted.idle().await;
    assert_eq!(snapshot(Some(Mode::Hitl), false).status, "disconnected");
    assert_eq!(snapshot(Some(Mode::Hitl), false).settings, current.settings);
    let state = crate::state::tests::test_app_state().await;
    assert!(
        crate::primary_mirror::capture_launch_origin(&state).is_none(),
        "historical metadata cannot create live launch authority"
    );
    std::fs::create_dir(path.with_extension("config-pending")).unwrap();
    bytes[83] = 0b111111;
    bytes[75..83].copy_from_slice(&10u64.to_le_bytes());
    restarted.accepted(Mode::Hitl, [1; 16], &bytes, 0);
    restarted.idle().await;
    let failed = snapshot(Some(Mode::Hitl), false);
    assert_eq!(failed.status, "unknown");
    assert_eq!(failed.settings, [None; 4]);
    assert!(failed.error.is_some());
    assert!(
        restarted.store.as_ref().unwrap().generation > current.record_generation.unwrap(),
        "actual failed write allocated a new local generation"
    );
    // Failed writes preserve the prior verified historical record.
    let (_, old) = Store::open(path, &pairing).unwrap();
    assert_eq!(old.unwrap().policies, current.settings);
    restarted.shutdown().await;
}
