// Startup drive changes, held cores and HTTP permissions.

#[tokio::test]
async fn startup_drive_change_preserves_motion_interlocks_and_rejects_active_phase() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.state.set_local_flight_state(FlightState::Startup);
    f.board_state = FlightState::Startup;
    f.prime().await;
    let snapshot = view(&f.state, true);
    assert_eq!(snapshot["can_configure"], true);
    assert!(snapshot["blocked_reason"].is_null());
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", false)
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert!(f.sets().is_empty());
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", true)
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    f.pump();
    assert_eq!(f.sets().len(), 1);
    assert_eq!(f.sets()[0].payload()[2], 2);
    assert_eq!(view(&f.state, true)["board"]["mode"], "auxiliary");
    f.state.set_local_flight_state(FlightState::Armed);
    assert_eq!(view(&f.state, true)["can_configure"], false);
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("stepper", false)
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    f.pump();
    assert_eq!(
        f.sets().len(),
        1,
        "Active phase must not queue a second mode change"
    );
}
/// A drive SET whose SDK offer met a held core admitted nothing: the same
/// SET is offered again once the router pass ends instead of a 503.
#[tokio::test]
async fn drive_set_waits_out_a_held_sdk_core() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.state.set_local_flight_state(FlightState::Startup);
    f.board_state = FlightState::Startup;
    f.prime().await;
    let (reached, at_offer) = std::sync::mpsc::channel();
    let (proceed, go) = std::sync::mpsc::channel();
    *DRIVE_OFFER_GATE.lock().unwrap() = Some(DriveOfferGate {
        owner: Arc::as_ptr(&f.state) as usize,
        reached,
        proceed: go,
    });
    // The hold is taken on a plain thread, not on the test's runtime: the
    // paused handler holds the manual-abort lock, and a station task on the
    // (single-threaded) test runtime that reads it blocks that runtime until
    // the pause ends, so a hold taken there could never be reached.
    let (state, host) = (f.state.clone(), f.host.clone());
    let hold = std::thread::spawn(move || {
        at_offer
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        // Admission has passed; the router worker now holds the core for
        // exactly the SET's SDK offer.
        let core = hold_core(&state, &host);
        proceed.send(()).unwrap();
        core.release_after(std::time::Duration::from_millis(60))
            .join()
            .unwrap();
    });
    let response = f
        .http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", true),
        )
        .await;
    hold.join().unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    f.pump();
    assert_eq!(f.sets().len(), 1, "exactly one SET reaches the board");
    assert_eq!(f.sets()[0].payload()[2], 2);
}
#[tokio::test]
async fn public_http_auth_permissions_explicit_release_and_confirmed_durable_set() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.state.record_software_command_if_fresh(
        &crate::types::TelemetryCommand::RetractPlumbing,
        1234,
        500,
    );
    f.state
        .record_command_accepted(&crate::types::TelemetryCommand::RetractPlumbing, 1234);
    let before_dedup = f.state.last_command_ms.lock().unwrap().clone();
    let body = f.body("auxiliary", true);
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            None,
            body.clone()
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("viewer"),
            body.clone()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("limited"),
            body
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert!(!f.state.plumbing_drive.path.exists());
    f.prime().await;
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("stepper", false)
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert!(!f.state.plumbing_drive.path.exists());
    for (mode, release) in [("h_bridge", false), ("auxiliary", false)] {
        assert_eq!(
            f.http(
                "POST",
                "/api/actuator/plumbing/settings",
                Some("operator"),
                f.body(mode, release)
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        assert!(!f.state.plumbing_drive.path.exists());
    }
    assert_eq!(
        *f.state.last_command_ms.lock().unwrap(),
        before_dedup,
        "unauthorized, unchanged and invalid settings preserve dedup/history"
    );
    let origin = f.host.network_time_ms().unwrap();
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", true)
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    assert!(
        Desired::load(&f.state.plumbing_drive.path)
            .unwrap()
            .is_some()
    );
    assert!(motion_ready(&f.state).is_err());
    f.pump();
    let sets = f.sets();
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].timestamp(), origin);
    assert_eq!(sets[0].payload()[2], 2);
    assert!(motion_ready(&f.state).is_ok());
    // Fresh proof for the already-confirmed auxiliary mode permits an honest
    // no-op, preserving durable bytes and the new-mode dedup/history.
    f.clock.fetch_add(1_000, Ordering::Relaxed);
    f.outputs = 0;
    f.prime().await;
    assert!(f.state.record_software_command_if_fresh(
        &crate::types::TelemetryCommand::RetractPlumbing,
        2345,
        500
    ));
    let before_noop = f.state.last_command_ms.lock().unwrap().clone();
    let saved = fs::read(&f.state.plumbing_drive.path).unwrap();
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", false)
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(*f.state.last_command_ms.lock().unwrap(), before_noop);
    assert_eq!(fs::read(&f.state.plumbing_drive.path).unwrap(), saved);
    f.pump();
    assert_eq!(f.sets().len(), 1);
    assert_eq!(
        f.state.operator_dispatch_inflight.load(Ordering::Acquire),
        0
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_http_worker_keeps_ownership_ingress_and_stop_responsive() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.prime().await;
    let pause = Pause::install(&f.state.plumbing_drive.path, false, true, false);
    let state = f.state.clone();
    let body = f.body("auxiliary", true);
    let request = tokio::spawn(async move {
        Fixture::request(
            state,
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            body,
        )
        .await
    });
    pause.entered().await;
    request.abort();
    assert_eq!(
        f.state.operator_dispatch_inflight.load(Ordering::Acquire),
        1
    );
    assert!(
        f.state.plumbing_drive.inner.try_lock().is_ok(),
        "no metadata mutex across IO"
    );
    assert_eq!(
        f.http(
            "GET",
            "/api/actuator/plumbing/status",
            Some("viewer"),
            Value::Null
        )
        .await
        .status(),
        StatusCode::OK
    );
    f.pump();
    assert_eq!(
        f.http("POST", "/api/command", Some("operator"), json!("Abort"))
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    assert!(f.state.manual_abort_intent.pending_epoch().is_some());
    pause.release();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while f.state.operator_dispatch_inflight.load(Ordering::Acquire) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.pump();
    assert!(f.sets().is_empty());
    assert!(f.state.manual_abort_intent.pending_epoch().is_some());
    assert!(motion_ready(&f.state).is_err());
}
#[tokio::test]
async fn directory_flush_ambiguity_is_507_visible_and_never_admits_set() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.prime().await;
    f.state.record_software_command_if_fresh(
        &crate::types::TelemetryCommand::RetractPlumbing,
        1234,
        500,
    );
    let before_dedup = f.state.last_command_ms.lock().unwrap().clone();
    let _failure = Pause::install(&f.state.plumbing_drive.path, true, false, true);
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", true)
        )
        .await
        .status(),
        StatusCode::INSUFFICIENT_STORAGE
    );
    assert_eq!(
        Desired::load(&f.state.plumbing_drive.path)
            .unwrap()
            .unwrap()
            .mode,
        2
    );
    f.pump();
    assert!(f.sets().is_empty());
    assert_eq!(
        *f.state.last_command_ms.lock().unwrap(),
        before_dedup,
        "failed durability never clears dedup"
    );
    let inner = f.state.plumbing_drive.inner.lock().unwrap();
    assert!(!inner.durable);
    assert!(inner.storage_error.is_some());
    drop(inner);
    assert!(motion_ready(&f.state).is_err());
}
#[tokio::test]
async fn actual_sqlite_auth_wait_cannot_refresh_settings_origin_or_revoked_permission() {
    use futures::FutureExt;
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.prime().await;
    let held = f.state.auth_db.acquire().await.unwrap();
    assert_eq!(f.state.auth_db.num_idle(), 0);
    let body = f.body("auxiliary", true);
    let request = f.http(
        "POST",
        "/api/actuator/plumbing/settings",
        Some("operator"),
        body,
    );
    tokio::pin!(request);
    assert!(
        request.as_mut().now_or_never().is_none(),
        "actual polled authorization waits for held SQLite connection"
    );
    f.clock.fetch_add(6_000, Ordering::Relaxed);
    drop(held);
    assert_eq!(request.await.status(), StatusCode::CONFLICT);
    assert!(!f.state.plumbing_drive.path.exists());
    sqlx::query("UPDATE auth_sessions SET session_type='revoked',can_send_commands=0 WHERE token=?").bind(crate::auth::session_row_key("operator")).execute(&f.state.auth_db).await.unwrap();
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", true)
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert!(!f.state.plumbing_drive.path.exists());
}
#[tokio::test]
async fn metadata_io_retry_is_explicit_and_matching_actual_idle_proof_is_required() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.mode = 255;
    f.result = 6;
    f.outputs = 0;
    f.prime().await;
    assert!(motion_ready(&f.state).is_err());
    assert!(view(&f.state, true)["can_configure"].as_bool().unwrap());
    assert!(!f.state.plumbing_drive.path.exists());
    let mut stale = f.body("auxiliary", true);
    stale["expected_epoch"] = json!(2);
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            stale
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert!(!f.state.plumbing_drive.path.exists());
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", true)
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    f.result = 0;
    f.pump();
    assert_eq!(f.sets().len(), 1);
    assert!(motion_ready(&f.state).is_ok());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_motion_queue_cannot_cross_mode_commit_and_fresh_motion_keeps_original_stamp() {
    crate::mode_suite!(Normal, TestFire, Testing);
    // Testing mode's synthetic FlightSim owns commands; disable it in a
    // fresh process so normal and test_fire both exercise the production owner.
    const NAME: &str = "actuator_plumbing::http_tests::public_motion_queue_cannot_cross_mode_commit_and_fresh_motion_keeps_original_stamp";
    if crate::runtime_mode::is_testing() && std::env::var_os("GS_PLUMBING_OWNER_CHILD").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env("GS_PLUMBING_OWNER_CHILD", "1")
            .env("GS_SIM_MODE", "0")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.prime_background_motion_identity().await;
    let old_path = crate::gse::armed_fixture_for_test(&f.state, &f.host);
    for side in f
        .host
        .export_topology()
        .routes
        .iter()
        .filter(|s| s.side_name == "test_fixture_other_boards")
    {
        f.host.remove_side(side.side_id).unwrap();
    }
    crate::gse::reset_plumbing_qd_for_test(&f.state);
    f.host
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "FC",
                1,
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            )
            .unwrap(),
            f.host_side,
        )
        .unwrap();
    assert_eq!(
        f.http(
            "POST",
            "/api/command",
            Some("operator"),
            json!("RetractPlumbing")
        )
        .await
        .status(),
        StatusCode::OK
    );
    f.state
        .record_command_accepted(&crate::types::TelemetryCommand::RetractPlumbing, 1234);
    assert!(f.state.record_software_command_if_fresh(
        &crate::types::TelemetryCommand::Postinit,
        1234,
        500
    ));
    let before_generation = crate::gse::automatic_generation(&f.state);
    f.state.set_local_flight_state(FlightState::Idle);
    f.clock.fetch_add(1, Ordering::Relaxed);
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/settings",
            Some("operator"),
            f.body("auxiliary", true)
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    let dedup_after_set = f
        .state
        .last_command_ms
        .lock()
        .unwrap()
        .get("dedup:RetractPlumbing")
        .copied();
    assert_eq!(
        f.state
            .last_command_ms
            .lock()
            .unwrap()
            .get("RetractPlumbing"),
        Some(&1234)
    );
    assert_eq!(
        f.state
            .last_command_ms
            .lock()
            .unwrap()
            .get("dedup:Postinit"),
        Some(&1234)
    );
    assert_eq!(
        crate::gse::automatic_generation(&f.state),
        before_generation
    );
    f.state.set_local_flight_state(FlightState::Armed);
    assert_eq!(
        f.http(
            "POST",
            "/api/command",
            Some("operator"),
            json!("RetractPlumbing")
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.state
            .last_command_ms
            .lock()
            .unwrap()
            .get("dedup:RetractPlumbing")
            .copied(),
        dedup_after_set,
        "pending settings attempt must not consume dedup"
    );
    f.pump();
    assert!(motion_ready(&f.state).is_ok());
    let path = crate::gse::armed_fixture_for_test(&f.state, &f.host);
    for side in f
        .host
        .export_topology()
        .routes
        .iter()
        .filter(|s| s.side_name == "test_fixture_other_boards")
    {
        f.host.remove_side(side.side_id).unwrap();
    }
    crate::gse::reset_plumbing_qd_for_test(&f.state);
    f.host
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "FC",
                2,
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            )
            .unwrap(),
            f.host_side,
        )
        .unwrap();
    // Restore the actual peer route after the generic armed fixture announced GB.
    f.host
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "AB",
                2,
                &[
                    crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
                    crate::telemetry_schema::endpoint("BOARD_RECOVERY_AB"),
                ],
            )
            .unwrap(),
            f.host_side,
        )
        .unwrap();
    let shutdown = f.state.shutdown_subscribe();
    f.set_host_worker_running(true);
    let worker = tokio::spawn(crate::telemetry_task::telemetry_task(
        f.state.clone(),
        f.host.clone(),
        Vec::new(),
        f.cmd_rx.take().unwrap(),
        f.db_rx.take().unwrap(),
        shutdown,
    ));
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    f.pump();
    assert_eq!(
        f.state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .last_motion_stamp,
        0,
        "old application-queued request must be retired before SDK dispatch"
    );
    assert!(!f.requests.lock().unwrap().iter().any(|p| p.data_type()
        == crate::telemetry_schema::data_type("ACTUATOR_COMMAND")
        && p.payload() == [8]));
    // New protocol prerequisite: actual fresh current-mode/safe-state proof,
    // not a synthetic timer or an arbitrary sleep/dedup delay.
    f.prime_background_motion_identity().await;
    // Immediate new-mode intent must not need a dedup delay.
    let before_request_stamp = f.host.network_time_ms().unwrap();
    let started = std::time::Instant::now();
    let mut warnings = f.state.warnings_tx.subscribe();
    let mut notifications = f.state.notifications_tx.subscribe();
    // Test-fire dispatches RetractPlumbing on the umbilical, which needs the
    // Actuator Board's confirmed plumbing state. The real board reports it
    // every second; report it here as that board would.
    if crate::runtime_mode::is_test_fire() {
        f.report_plumbing_status(false);
    }
    let journal_pause = Pause::install(
        f.state.plumbing_drive.motion_journal.path(),
        true,
        true,
        false,
    );
    let fresh = f
        .http(
            "POST",
            "/api/command",
            Some("operator"),
            json!("RetractPlumbing"),
        )
        .await;
    assert_eq!(fresh.status(), StatusCode::OK);
    let body = axum::body::to_bytes(fresh.into_body(), 1024).await.unwrap();
    assert_ne!(
        &body[..],
        b"duplicate ignored",
        "old-mode dedup must not consume genuine immediate new-mode intent"
    );
    // Exercise the actual owned writer while repeatedly servicing packed
    // queues. Polling alone is not authority to expire the original command.
    let after_request_stamp = f.host.network_time_ms().unwrap();
    journal_pause.entered().await;
    let stamp = motion_journal::load(f.state.plumbing_drive.motion_journal.path())
        .unwrap()
        .unwrap()
        .original_utc_ms;
    assert!((before_request_stamp..=after_request_stamp).contains(&stamp));
    for _ in 0..80 {
        f.pump();
        tokio::task::yield_now().await;
    }
    assert!(f.state.plumbing_drive.motion_journal.pending());
    journal_pause.release();
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            f.pump();
            if f.requests.lock().unwrap().iter().any(|p| {
                p.data_type() == crate::telemetry_schema::data_type("ACTUATOR_COMMAND")
                    && p.payload() == [8]
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    if delivered.is_err() {
        while let Ok(warning) = warnings.try_recv() {
            eprintln!("PLUMBING_WARNING {:?}", warning.message);
        }
        while let Ok(notification) = notifications.try_recv() {
            eprintln!(
                "PLUMBING_NOTIFICATION {:?}",
                serde_json::to_string(&notification)
            );
        }
        eprintln!(
            "PLUMBING_TIMEOUT original={} now={} wall_ms={} pending={} journal={:?} motion_ready={:?} SDK={:?} proof={:?} outgoing={} incoming={} captured={}",
            stamp,
            f.host.network_time_ms().unwrap(),
            started.elapsed().as_millis(),
            f.state.plumbing_drive.motion_journal.pending(),
            f.state.plumbing_drive.motion_journal.snapshot(),
            motion_ready(&f.state),
            f.host.export_runtime_stats(),
            f.state
                .plumbing_drive
                .inner
                .lock()
                .unwrap()
                .motion_observed
                .as_ref()
                .map(|row| (
                    row.mode_revision,
                    row.generation,
                    row.after.wall.elapsed().as_millis()
                )),
            f.outgoing.lock().unwrap().len(),
            f.incoming.lock().unwrap().len(),
            f.requests.lock().unwrap().len()
        );
    }
    delivered.unwrap();
    let motions: Vec<_> = f
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|p| {
            p.data_type() == crate::telemetry_schema::data_type("ACTUATOR_COMMAND")
                && p.payload() == [8]
        })
        .cloned()
        .collect();
    assert_eq!(motions.len(), 1);
    assert_eq!(motions[0].timestamp(), stamp);
    assert_eq!(
        f.http(
            "POST",
            "/api/command",
            Some("operator"),
            json!("ToggleAvBayUnderglow")
        )
        .await
        .status(),
        StatusCode::OK
    );
    f.state.request_shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
    f.set_host_worker_running(false);
    if !crate::runtime_mode::is_test_fire() {
        use gse_sequence::qd_wait::QdStatus;
        assert_eq!(
            crate::gse::plumbing_qd_probe_for_test(&f.state, 0).0,
            QdStatus::AwaitingAck,
            "SDK admission is not completion"
        );
        let (status, floor) =
            crate::gse::plumbing_qd_probe_for_test(&f.state, u64::from(wire::TIMED_MOVE_MS));
        assert_eq!(
            status,
            QdStatus::AwaitingAck,
            "new auxiliary deadline must outlive the old five-second ACK timeout"
        );
        // The firmware peer's electrical timer is tested in actual C. Here a
        // modeled elapsed monotonic clock and actual packed positive readback
        // exercise the GS completion/settle contract after public dispatch.
        for (nonce, on) in [(901, 0), (902, 1)] {
            f.board
                .tx_queue(
                    Packet::new_with_nonce(
                        crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
                        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                        "AB",
                        floor + u64::from(wire::TIMED_MOVE_MS) + 1 + nonce,
                        nonce as u16,
                        Arc::from([8, on]),
                    )
                    .unwrap()
                    // A board follows the station's network time base (its
                    // epoch); this modeled board runs no time sync.
                    .with_time_epoch(f.state.topology_router.get().unwrap().network_time_epoch()),
                )
                .unwrap();
            f.pump();
            let status = crate::gse::plumbing_qd_probe_for_test(&f.state, 0).0;
            if on == 0 {
                assert_eq!(status, QdStatus::AwaitingAck);
            } else {
                assert!(matches!(status, QdStatus::Settling { .. }));
            }
        }
        assert!(matches!(
            crate::gse::plumbing_qd_probe_for_test(&f.state, 4_900).0,
            QdStatus::Settling { .. }
        ));
        assert_eq!(
            crate::gse::plumbing_qd_probe_for_test(&f.state, 200).0,
            QdStatus::Ready
        );
    }
    // Process shutdown has sealed ingress and joined the actual receiver above.
    // A new Stop must not be reported accepted when no owner can deliver it.
    let terminal_manual_epoch = f.state.deferred_abort.manual_epoch();
    assert_eq!(
        f.http("POST", "/api/command", Some("operator"), json!("Abort"))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(f.state.deferred_abort.manual_epoch(), terminal_manual_epoch);

    let _ = fs::remove_file(path);
    let _ = fs::remove_file(old_path);
}
