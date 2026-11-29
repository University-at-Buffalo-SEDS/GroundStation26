// Board output masks, settings freshness and motion v2.

#[tokio::test]
async fn actual_board_output_mask_never_ignores_bridge_signal_or_active_aux_bits() {
    let _serial = SERIAL.lock().await;
    for bit in [0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11, 12, 31] {
        let mut f = Fixture::new().await;
        f.outputs = 16 | (1u32 << bit);
        f.prime().await;
        assert_eq!(
            f.http(
                "POST",
                "/api/actuator/plumbing/settings",
                Some("operator"),
                f.body("auxiliary", true)
            )
            .await
            .status(),
            StatusCode::CONFLICT,
            "output bit {bit} must block release/persist/SET"
        );
        assert!(!f.state.plumbing_drive.path.exists());
        f.pump();
        assert!(f.sets().is_empty());
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn original_settings_time_expiring_during_file_io_never_becomes_fresh_sdk_set() {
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
    f.clock.fetch_add(6_000, Ordering::Relaxed);
    pause.release();
    assert_eq!(request.await.unwrap().status(), StatusCode::CONFLICT);
    assert!(
        Desired::load(&f.state.plumbing_drive.path)
            .unwrap()
            .is_some()
    );
    f.pump();
    assert!(f.sets().is_empty());
    assert!(motion_ready(&f.state).is_err());
}
#[tokio::test]
async fn motion_v2_actual_public_sdk_separate_static56_requires_correlated_start_identity() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new().await;
    fixture.prime().await;
    let mut bytes = vec![0; 56];
    bytes[0] = 2;
    bytes[2] = 0;
    bytes[3] = 5;
    bytes[12..20].copy_from_slice(&42u64.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[34] = 2;
    bytes[35] = 1;
    bytes[40..48].copy_from_slice(&10_000u64.to_le_bytes());
    bytes[52..56].copy_from_slice(&1u32.to_le_bytes());
    fixture.motion = Some(bytes);
    request_motion_query(&fixture.state).unwrap();
    fixture.pump();
    let inner = fixture.state.plumbing_drive.inner.lock().unwrap();
    let proof = inner
        .motion_observed
        .as_ref()
        .expect("actual typed56 SDK callback");
    assert!(proof.value.completed_retract());
    assert_eq!(proof.value.original_utc_ms, 10_000);
    assert_eq!(proof.value.origin_epoch, 1);
    let view = motion_view(&fixture.state, &inner);
    assert_eq!(view["completed_minimum_delay_proof"], true);
    assert_eq!(
        view["ready"], false,
        "board proof alone is not durable host intent"
    );
    drop(inner);
    let before = fixture.requests.lock().unwrap().len();
    for _ in 0..20 {
        request_motion_query(&fixture.state).unwrap();
    }
    fixture.pump();
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        before,
        "one bounded explicit motion query per cooldown"
    );
}
impl Fixture {
    async fn prime_motion_identity(&mut self) {
        self.prime().await;
        let mut proof = vec![0; 56];
        proof[0] = 2;
        proof[2] = self.mode;
        proof[3] = 5;
        proof[12..20].copy_from_slice(&self.board_boot.to_le_bytes());
        proof[20..24].copy_from_slice(&1u32.to_le_bytes());
        proof[48..52].copy_from_slice(&wire::TIMED_MOVE_MS.to_le_bytes());
        self.motion = Some(proof);
        // Explicit readiness may already have issued an old-mode query. A
        // new mode proof honors the real one-second query cooldown; no test
        // clears retained nonce/revision state or changes the production gate.
        if self
            .state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .motion_queries
            .back()
            .is_some_and(|query| query.sent.age().is_some_and(|age| age < 1_000))
        {
            tokio::time::sleep(std::time::Duration::from_millis(1_010)).await;
        }
        request_motion_query(&self.state).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                self.pump();
                let current = {
                    let inner = self.state.plumbing_drive.inner.lock().unwrap();
                    inner.motion_observed.as_ref().is_some_and(|row| {
                        row.mode_revision == inner.desired.revision
                            && row.value.setting.mode.map(|mode| mode as u8) == Some(self.mode)
                    })
                };
                if current {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual current-mode nonce-correlated MotionV2 response");
    }

    /// The normal backend service owns every QUERY here. No readiness page,
    /// explicit query endpoint or synthetic observation installs the proof.
    async fn prime_background_motion_identity(&mut self) {
        let mut proof = vec![0; 56];
        proof[0] = 2;
        proof[2] = self.mode;
        proof[3] = 5;
        proof[12..20].copy_from_slice(&42u64.to_le_bytes());
        proof[20..24].copy_from_slice(&1u32.to_le_bytes());
        proof[48..52].copy_from_slice(&wire::TIMED_MOVE_MS.to_le_bytes());
        self.motion = Some(proof);
        let mut refresh = crate::board_abort::ActuatorReadbackRefresh::default();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                self.state.network_health.lock().unwrap().observe("AB", std::time::Instant::now(),100);
                let _ = refresh.poll(&self.state);
                self.pump();
                let current = {
                    let inner=self.state.plumbing_drive.inner.lock().unwrap();
                    inner.motion_observed.as_ref().is_some_and(|row|
                        row.mode_revision==inner.desired.revision
                        &&row.value.setting.mode.map(|mode|mode as u8)==Some(self.mode)
                        &&row.after.age().is_some_and(|age|age<=FRESH_MS))
                };
                if current && crate::board_recovery::actuator_cached_motion_safe_proof(&self.state).is_some() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("backend background QUERY receives current-mode MotionV2 and actual safe-state identity");
    }

    fn retractions(&self) -> Vec<Packet> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| {
                p.data_type() == crate::telemetry_schema::data_type("ACTUATOR_COMMAND")
                    && p.payload() == [8]
            })
            .cloned()
            .collect()
    }
    async fn wait_motion_worker(&mut self) {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while self.state.plumbing_drive.motion_journal.pending() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual owned motion worker terminal");
        self.pump();
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn motion_journal_actual_owned_worker_retains_claim_but_stop_and_other_controls_remain_responsive()
 {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new().await;
    fixture.prime_motion_identity().await;
    let source = capture_motion_origin(
        &fixture.state,
        &crate::types::TelemetryCommand::RetractPlumbing,
    )
    .unwrap();
    let path = fixture
        .state
        .plumbing_drive
        .motion_journal
        .path()
        .to_owned();
    let pause = Pause::install(&path, false, true, false);
    crate::gse::queue_plumbing_with_stop_fence(&fixture.state, &fixture.host, Some(source))
        .unwrap();
    pause.entered().await;
    assert!(
        !path.exists(),
        "no SDK motion can precede durable pending intent"
    );
    assert_eq!(
        fixture
            .state
            .operator_dispatch_inflight
            .load(Ordering::Acquire),
        1
    );
    assert!(
        fixture.state.gse.try_lock().is_ok(),
        "no GSE lock held during journal IO"
    );
    fixture.pump();
    assert!(fixture.retractions().is_empty());
    let other = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        fixture.http(
            "POST",
            "/api/command",
            Some("operator"),
            json!("ToggleAvBayUnderglow"),
        ),
    )
    .await
    .unwrap();
    assert_eq!(other.status(), StatusCode::OK);
    let stop = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        fixture.http("POST", "/api/command", Some("operator"), json!("Abort")),
    )
    .await
    .unwrap();
    assert_eq!(stop.status(), StatusCode::ACCEPTED);
    assert!(fixture.state.manual_abort_intent.pending_epoch().is_some());
    pause.release();
    fixture.wait_motion_worker().await;
    assert_eq!(
        fixture
            .state
            .operator_dispatch_inflight
            .load(Ordering::Acquire),
        0
    );
    assert!(
        fixture.retractions().is_empty(),
        "Stop supersedes the original worker before SDK motion ownership"
    );
    let retained = motion_journal::load(&path).unwrap().unwrap();
    assert_eq!(retained.original_utc_ms, source.source_ms.unwrap());
    assert_ne!(
        retained.manual_epoch,
        fixture.state.manual_abort_intent.epoch()
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn motion_journal_actual_worker_durable_readback_precedes_original_sdk_motion_and_failures_are_closed()
 {
    let _serial = SERIAL.lock().await;
    for fail in [true, false] {
        let mut fixture = Fixture::new().await;
        fixture.prime_motion_identity().await;
        let source = capture_motion_origin(
            &fixture.state,
            &crate::types::TelemetryCommand::RetractPlumbing,
        )
        .unwrap();
        let path = fixture
            .state
            .plumbing_drive
            .motion_journal
            .path()
            .to_owned();
        let pause = Pause::install(&path, false, true, fail);
        crate::gse::queue_plumbing_with_stop_fence(&fixture.state, &fixture.host, Some(source))
            .unwrap();
        pause.entered().await;
        fixture.pump();
        assert!(fixture.retractions().is_empty());
        pause.release();
        fixture.wait_motion_worker().await;
        let (record, error) = fixture.state.plumbing_drive.motion_journal.snapshot();
        if fail {
            assert!(error.is_some());
            assert!(record.is_none());
            assert!(fixture.retractions().is_empty());
            assert!(
                !retraction_gate(&fixture.state).allowed,
                "a latched write failure cannot become unconfigured/ready"
            );
            assert!(
                crate::gse::queue_plumbing_with_stop_fence(
                    &fixture.state,
                    &fixture.host,
                    Some(source)
                )
                .is_err()
            );
        } else {
            assert!(error.is_none());
            let record = record.unwrap();
            assert_eq!(motion_journal::load(&path).unwrap(), Some(record));
            let motions = fixture.retractions();
            assert_eq!(motions.len(), 1);
            assert_eq!(motions[0].timestamp(), source.source_ms.unwrap());
        }
        assert_eq!(
            fixture
                .state
                .operator_dispatch_inflight
                .load(Ordering::Acquire),
            0
        );
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn motion_final_gate_uses_actual_minimum_proof_and_original_operation_not_source_utc_age() {
    if crate::runtime_mode::is_testing()
        && std::env::var_os("GS_MOTION_SDK_FIXTURE_CHILD").is_none()
    {
        let output=std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact","actuator_plumbing::http_tests::motion_final_gate_uses_actual_minimum_proof_and_original_operation_not_source_utc_age","--nocapture","--test-threads=1"])
            .env("GS_MOTION_SDK_FIXTURE_CHILD","1").env("GS_SIM_MODE","0").output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let child_stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            child_stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored"),
            "hardware SDK child must execute exactly one original control: {child_stdout}"
        );
        print!("{child_stdout}");
        return;
    }
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.prime_motion_identity().await;
    assert!(
        !retraction_gate(&f.state).configured,
        "legacy enum alone is not configuration"
    );
    let old_revision =
        crate::board_abort::capture_launch_revision_named(&f.state, "Launch").unwrap();
    let origin =
        capture_motion_origin(&f.state, &crate::types::TelemetryCommand::RetractPlumbing).unwrap();
    crate::gse::queue_plumbing_with_stop_fence(&f.state, &f.host, Some(origin)).unwrap();
    f.wait_motion_worker().await;
    assert_eq!(f.retractions().len(), 1);
    let record = f.state.plumbing_drive.motion_journal.snapshot().0.unwrap();
    assert!(
        retraction_gate(&f.state).configured,
        "actual durable intent seals the configured condition"
    );
    let mut proof = f.motion.clone().unwrap();
    proof[34] = 2;
    proof[35] = 1;
    proof[40..48].copy_from_slice(&record.original_utc_ms.to_le_bytes());
    proof[52..56].copy_from_slice(&record.epoch.to_le_bytes());
    proof[48..52].copy_from_slice(&(wire::TIMED_MOVE_MS - 1).to_le_bytes());
    f.motion = Some(proof.clone());
    // UTC age is deliberately past the 25 s window. Only actual accepted-start remaining may
    // release the minimum; this modeled peer response represents early legacy
    // completion. Real ThreadX timing is independently qualified in AB C tests.
    f.clock
        .fetch_add(u64::from(wire::TIMED_MOVE_MS) + 100, Ordering::Relaxed);
    // A continuously connected peer refreshes its discovery lease too; do not
    // accidentally turn this timer identity control into a route-expiry test.
    f.host
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "AB",
                1,
                &[
                    crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
                    crate::telemetry_schema::endpoint("BOARD_RECOVERY_AB"),
                ],
            )
            .unwrap(),
            f.host_side,
        )
        .unwrap();
    f.board
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "GS",
                1,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            )
            .unwrap(),
            f.board_side,
        )
        .unwrap();
    // Host query cooldown uses real monotonic time in normal mode; advancing
    // only the SDK test clock must not bypass its one-second rate limit.
    tokio::time::sleep(std::time::Duration::from_millis(1_010)).await;
    request_motion_query(&f.state).unwrap();
    f.pump();
    let gate = retraction_gate(&f.state);
    if !crate::runtime_mode::is_hitl() {
        assert!(!gate.allowed);
    } else {
        assert!(
            gate.allowed,
            "known board-owned operation may bypass the minimum window in HITL"
        );
        f.state.toggle_hitl_safety_interlock(0);
        assert!(!retraction_gate(&f.state).allowed);
    }
    assert_eq!(
        retraction_gate(&f.state).phase,
        "countdown",
        "{}; motion={}",
        retraction_gate(&f.state).message,
        motion_view(&f.state, &f.state.plumbing_drive.inner.lock().unwrap())
    );
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        f.host.network_time_ms().unwrap(),
        Arc::from([1u8]),
    )
    .unwrap();
    let before = f.host.queue_counters()[2];
    let revision = crate::board_abort::capture_launch_revision_named(&f.state, "Launch").unwrap();
    // Requiredmask0 isolates this final gate from independent required-board
    // qualification. All normal real callers retain their computed masks.
    assert!(
        f.state
            .board_abort
            .admit_launch(&f.state, 0, revision, || f.host.tx_queue(packet.clone()))
            .is_err()
    );
    assert_eq!(f.host.queue_counters()[2], before);
    proof[48..52].copy_from_slice(&0u32.to_le_bytes());
    f.motion = Some(proof);
    f.clock.fetch_add(1_100, Ordering::Relaxed);
    tokio::time::sleep(std::time::Duration::from_millis(1_010)).await;
    request_motion_query(&f.state).unwrap();
    f.pump();
    // Refresh actual safe-state proof independently; packet ACK is insufficient.
    assert_eq!(
        f.http(
            "POST",
            "/api/board-recovery/query",
            Some("viewer"),
            json!({"board":"AB"})
        )
        .await
        .status(),
        StatusCode::OK
    );
    f.pump();
    let gate = retraction_gate(&f.state);
    assert!(gate.allowed, "{}", gate.message);
    let before = f.host.queue_counters()[2];
    assert!(
        f.state
            .board_abort
            .admit_launch(&f.state, 0, old_revision, || f
                .host
                .tx_queue(packet.clone()))
            .is_err()
    );
    assert_eq!(f.host.queue_counters()[2], before);
    let fresh = crate::board_abort::capture_launch_revision_named(&f.state, "Launch").unwrap();
    f.state
        .board_abort
        .admit_launch(&f.state, 0, fresh, || f.host.tx_queue(packet.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(f.host.queue_counters()[2], before + 1);
    f.state.manual_abort_intent.request_untimed();
    assert!(
        !retraction_gate(&f.state).allowed,
        "a later Stop cannot reuse completed motion proof"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retraction_override_after_actuator_restart_is_hitl_only_and_preserves_other_gates() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "retraction_override_after_actuator_restart_is_hitl_only_and_preserves_other_gates",
    ) {
        return;
    }
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    f.prime_motion_identity().await;
    let origin =
        capture_motion_origin(&f.state, &crate::types::TelemetryCommand::RetractPlumbing).unwrap();
    crate::gse::queue_plumbing_with_stop_fence(&f.state, &f.host, Some(origin)).unwrap();
    f.wait_motion_worker().await;
    let record = f.state.plumbing_drive.motion_journal.snapshot().0.unwrap();
    assert_eq!(record.boot, 42);
    let journal_before = fs::read(f.root.join("motion.json")).unwrap();
    let retractions_before = f.retractions().len();
    assert_eq!(
        retractions_before, 1,
        "the original intent was actually dispatched through the SDK"
    );

    // Restarted peer reports a new boot and an idle MotionV2 with no accepted
    // action. Its retained host record must not be mistaken for completion.
    f.board_boot = 43;
    tokio::time::sleep(std::time::Duration::from_millis(1_010)).await;
    f.prime_motion_identity().await;
    let actual = crate::board_recovery::actuator_configuration_proof(&f.state).unwrap();
    assert_eq!(
        actual.boot, 43,
        "new identity came through the correlated SDK board response"
    );
    {
        let inner = f.state.plumbing_drive.inner.lock().unwrap();
        let current = inner.motion_observed.as_ref().unwrap();
        assert_eq!(current.value.setting.generation, 43);
        assert_eq!(current.value.accepted_action, 0);
        assert_eq!(current.value.original_utc_ms, 0);
    }
    async fn http_gate(f: &Fixture) -> Value {
        let response = f
            .http(
                "GET",
                "/api/actuator/plumbing/status",
                Some("viewer"),
                Value::Null,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 32_768)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["retraction_interlock"].clone()
    }
    if crate::runtime_mode::is_hitl() {
        assert!(!f.state.hitl_safety_interlock_enabled(0));
    }
    let gate = http_gate(&f).await;
    assert_eq!(gate["configured"], true);
    if crate::runtime_mode::is_hitl() {
        assert_eq!(gate["enforced"], false);
        assert_eq!(
            gate["allowed"], true,
            "explicit HITL override covers a restarted board: {gate}"
        );
        assert_eq!(gate["phase"], "hitl_bypassed");
        let revision =
            crate::board_abort::capture_launch_revision_named(&f.state, "Launch").unwrap();
        assert_eq!(
            f.state
                .board_abort
                .admit_launch(&f.state, 0, revision, || "admitted")
                .unwrap(),
            "admitted",
            "isolated final SDK admission observes the same plumbing policy"
        );
    }
    if !crate::runtime_mode::is_hitl() {
        assert_eq!(gate["enforced"], true);
        assert_eq!(
            gate["allowed"], false,
            "normal build cannot use the HITL setting"
        );
    }
    if crate::runtime_mode::is_hitl() {
        f.state.toggle_hitl_safety_interlock(0);
        assert_eq!(
            http_gate(&f).await["allowed"],
            false,
            "enforcement ON requires fresh same-operation proof"
        );
        f.state.toggle_hitl_safety_interlock(0);
    }

    // An override is not permission to race a writer, ignore persistence
    // failures, clear Stop, or manufacture a new accepted motion record.
    f.state.plumbing_drive.inner.lock().unwrap().settings_busy = true;
    assert_eq!(http_gate(&f).await["allowed"], false);
    f.state.plumbing_drive.inner.lock().unwrap().settings_busy = false;
    f.state.plumbing_drive.inner.lock().unwrap().pending_setting = Some(999);
    assert_eq!(http_gate(&f).await["allowed"], false);
    f.state.plumbing_drive.inner.lock().unwrap().pending_setting = None;
    assert!(f.state.plumbing_drive.motion_journal.reserve());
    assert_eq!(http_gate(&f).await["allowed"], false);
    f.state.plumbing_drive.motion_journal.finish();
    f.state.plumbing_drive.inner.lock().unwrap().storage_error =
        Some("injected configuration failure".into());
    assert_eq!(http_gate(&f).await["allowed"], false);
    f.state.plumbing_drive.inner.lock().unwrap().storage_error = None;
    if crate::runtime_mode::is_hitl() {
        assert_eq!(
            http_gate(&f).await["allowed"],
            true,
            "cleared independent blockers restore explicit override"
        );
    }
    f.state.manual_abort_intent.request_untimed();
    assert_eq!(
        http_gate(&f).await["allowed"],
        false,
        "pending manual Stop remains authoritative"
    );
    assert_eq!(
        fs::read(f.root.join("motion.json")).unwrap(),
        journal_before
    );
    assert_eq!(
        f.state.plumbing_drive.motion_journal.snapshot().0.unwrap(),
        record
    );
    assert_eq!(
        f.retractions().len(),
        retractions_before,
        "read-only status and override do not dispatch motion"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hitl_retraction_override_covers_closed_history_but_not_corrupt_history() {
    crate::mode_suite!(Hitl);
    let _serial = SERIAL.lock().await;
    let f = Fixture::new_with_history(Some(b"preserved-corrupt-retraction-history\n")).await;
    assert!(!f.state.hitl_safety_interlock_enabled(0));
    let fault = retraction_gate(&f.state);
    assert!(
        !fault.allowed,
        "an override cannot suppress a journal integrity failure"
    );
    assert_eq!(fault.phase, "fault");
    let response = f
        .http(
            "POST",
            "/api/actuator/plumbing/retraction-history/reset",
            Some("operator"),
            f.history_reset_body(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(f.state.plumbing_drive.motion_journal.sealed());
    assert_eq!(
        f.state.plumbing_drive.motion_journal.snapshot(),
        (None, None)
    );
    let gate = retraction_gate(&f.state);
    assert!(gate.configured && !gate.enforced && gate.allowed);
    assert_eq!(gate.phase, "hitl_bypassed");
    f.state.toggle_hitl_safety_interlock(0);
    assert!(
        !retraction_gate(&f.state).allowed,
        "enforcement ON retains the sealed-history requirement"
    );
    assert!(f.retractions().is_empty());
    assert!(f.sets().is_empty());
}
struct MotionCutGuard;
