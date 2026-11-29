// Motion history: resets, durable prefixes and cancelled writers.

impl MotionCutGuard {
    fn install(path: &Path, stage: u8) -> Self {
        *MOTION_CUT.get_or_init(Default::default).lock().unwrap() = Some((path.into(), stage));
        Self
    }
}
impl Drop for MotionCutGuard {
    fn drop(&mut self) {
        *MOTION_CUT.get().unwrap().lock().unwrap() = None;
    }
}
impl Fixture {
    fn history_reset_body(&self) -> Value {
        let fault = self.state.plumbing_drive.motion_journal.fault_context();
        json!({"backend_instance":format!("{:016x}",self.state.plumbing_drive.issuer),
            "reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&self.state)),
            "fault_fingerprint":fault.fingerprint,"fault_revision":fault.revision,
            "confirmation":"RESET RETRACTION JOURNAL"})
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn motion_history_actual_authorized_reset_is_evidence_preserving_one_use_and_always_closed() {
    let _serial = SERIAL.lock().await;
    let f = Fixture::new_with_history(Some(b"preserved-corrupt-retraction-history\n")).await;
    if crate::runtime_mode::is_hitl() {
        f.state.toggle_hitl_safety_interlock(0); // This regression qualifies enforced history, not the explicit HITL override.
    }
    let path = f.root.join("motion.json");
    let original = fs::read(&path).unwrap();
    let body = f.history_reset_body();
    for (token, wanted) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("viewer"), StatusCode::FORBIDDEN),
        (Some("limited"), StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            f.http(
                "POST",
                "/api/actuator/plumbing/retraction-history/reset",
                token,
                body.clone()
            )
            .await
            .status(),
            wanted
        );
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    let mut stale = body.clone();
    stale["fault_revision"] = json!(999);
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/retraction-history/reset",
            Some("operator"),
            stale
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/retraction-history/reset",
            Some("operator"),
            body.clone()
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(motion_journal::load(&path).unwrap(), None);
    assert!(f.state.plumbing_drive.motion_journal.sealed());
    let gate = retraction_gate(&f.state);
    assert!(gate.configured);
    assert!(!gate.allowed);
    assert_eq!(gate.phase, "needs_check");
    let reload = motion_journal::Journal::new(path);
    assert!(reload.sealed());
    assert_eq!(reload.snapshot(), (None, None));
    let archives: Vec<_> = fs::read_dir(&f.root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".retraction-evidence-")
        })
        .collect();
    assert_eq!(archives.len(), 1);
    assert_eq!(fs::read(archives[0].path()).unwrap(), original);
    assert_eq!(
        f.http(
            "POST",
            "/api/actuator/plumbing/retraction-history/reset",
            Some("operator"),
            body
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert!(f.retractions().is_empty());
    assert!(f.sets().is_empty());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn motion_history_each_durable_prefix_reloads_old_fault_or_sealed_closed_never_absent() {
    let _serial = SERIAL.lock().await;
    for stage in 0..=6 {
        let f = Fixture::new_with_history(Some(b"preserved-corrupt-retraction-history\n")).await;
        if crate::runtime_mode::is_hitl() {
            f.state.toggle_hitl_safety_interlock(0); // This regression qualifies enforced history, not the explicit HITL override.
        }
        let path = f.root.join("motion.json");
        let original = fs::read(&path).unwrap();
        let body = f.history_reset_body();
        let cut = MotionCutGuard::install(&path, stage);
        let response = f
            .http(
                "POST",
                "/api/actuator/plumbing/retraction-history/reset",
                Some("operator"),
                body,
            )
            .await;
        assert_eq!(
            response.status(),
            StatusCode::INSUFFICIENT_STORAGE,
            "prefix{stage}"
        );
        drop(cut);
        assert!(
            path.exists(),
            "readable original cannot disappear at prefix{stage}"
        );
        let reload = motion_journal::Journal::new(path.clone());
        assert!(reload.sealed(), "prefix{stage}");
        let (record, error) = reload.snapshot();
        assert!(record.is_none());
        if error.is_some() {
            assert_eq!(fs::read(&path).unwrap(), original);
        } else {
            assert_eq!(motion_journal::load(&path).unwrap(), None);
        }
        assert!(!retraction_gate(&f.state).allowed);
        assert!(f.retractions().is_empty());
        assert!(f.sets().is_empty());
        assert_eq!(
            f.state.operator_dispatch_inflight.load(Ordering::Acquire),
            0
        );
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn motion_history_cancelled_http_keeps_owned_writer_and_stop_prevents_stale_publication() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new_with_history(Some(b"preserved-corrupt-retraction-history\n")).await;
    let path = f.root.join("motion.json");
    let original = fs::read(&path).unwrap();
    let body = f.history_reset_body();
    let pause = Pause::install(&path, false, true, false);
    let state = f.state.clone();
    let request = tokio::spawn(async move {
        Fixture::request(
            state,
            "POST",
            "/api/actuator/plumbing/retraction-history/reset",
            Some("operator"),
            body,
        )
        .await
    });
    pause.entered().await;
    request.abort();
    let _ = request.await;
    assert_eq!(
        fs::read(&path).unwrap(),
        original,
        "archive is durable before replacement; original remains in place"
    );
    assert_eq!(
        f.state.operator_dispatch_inflight.load(Ordering::Acquire),
        1
    );
    assert!(f.state.gse.try_lock().is_ok());
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            f.http("POST", "/api/command", Some("operator"), json!("Abort"))
        )
        .await
        .unwrap()
        .status(),
        StatusCode::ACCEPTED
    );
    pause.release();
    f.wait_motion_worker().await;
    assert_eq!(
        f.state.operator_dispatch_inflight.load(Ordering::Acquire),
        0
    );
    assert_eq!(motion_journal::load(&path).unwrap(), None);
    assert!(motion_journal::Journal::new(path).sealed());
    assert!(
        f.state.plumbing_drive.motion_journal.snapshot().1.is_some(),
        "new Stop forbids stale success publication"
    );
    assert!(!retraction_gate(&f.state).allowed);
    assert!(f.retractions().is_empty());
    assert!(f.sets().is_empty());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public438_actual_prepared_control_retract_and_launch_refuse_held_core_without_delaying_stop()
 {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "public438_actual_prepared_control_retract_and_launch_refuse_held_core_without_delaying_stop",
    ) {
        return;
    }
    let _serial = SERIAL.lock().await;
    for case in ["control", "retract", "launch"] {
        let mut f = Fixture::new().await;
        if case == "retract" {
            f.prime_motion_identity().await;
        }
        let mut actual_peers = crate::ignition_pair::fixture::Peers::attach(
            &f.state,
            f.host.clone(),
            &[crate::types::Board::ActuatorBoard],
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                f.pump();
                actual_peers.pump();
                if crate::ignition_pair::require_routes(&f.state).is_ok() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("real AB and added VB command discovery must be observed");
        let state = f.state.clone();
        actual_peers.refresh_with(&state, || f.pump()).await;
        f.pump();
        actual_peers.pump();
        let original = crate::gse::plumbing_admission_ticket(&f.state);
        let revision =
            crate::board_abort::capture_launch_revision_named(&f.state, "Launch").unwrap();
        let seed = Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            100,
            Arc::from([0u8]),
        )
        .unwrap();
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            100,
            Arc::from([1u8]),
        )
        .unwrap();
        let before = f.host.queue_counters()[2];
        let pause = crate::gse::nonwaiting_admission_tests::Pause::install(&f.state);
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker = if case == "retract" {
            let origin =
                capture_motion_origin(&f.state, &crate::types::TelemetryCommand::RetractPlumbing)
                    .unwrap();
            crate::gse::queue_plumbing_with_stop_fence(&f.state, &f.host, Some(origin)).unwrap();
            None
        } else {
            let state = f.state.clone();
            let router = f.host.clone();
            Some(std::thread::spawn(move || {
                let result = if case == "control" {
                    crate::gse::queue_controller_with_launch_revision(
                        &state,
                        &router,
                        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                        &[crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8],
                        None,
                    )
                    .map(|accepted| format!("accepted={accepted}"))
                    .map_err(|e| e.to_string())
                } else {
                    crate::gse::queue_prepared_launch_packets(
                        &state,
                        &router,
                        crate::gse::nonwaiting_admission_tests::launch_ticket(&state, revision),
                        vec![packet],
                        None,
                    )
                    .map(|n| format!("admitted={n}"))
                };
                result_tx.send(result).unwrap();
            }))
        };
        pause
            .prepared
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("real packet preparation completed outside final gates");
        let router = f.host.clone();
        let holder = std::thread::Builder::new()
            .name("production-sdk-core-holder".into())
            .spawn(move || router.seed_managed_variable(seed))
            .unwrap();
        pause
            .core_entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("actual public SDK core held");
        pause.proceed.send(()).unwrap();
        // Completion while the core is STILL held proves this is the real
        // nonwaiting enqueue path, rather than a Stop that just ran first.
        let attempt = if case == "retract" {
            tokio::time::timeout(std::time::Duration::from_millis(500), async {
                while f.state.plumbing_drive.motion_journal.pending() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("actual motion worker refuses busy core before holder release");
            "owned worker terminal".to_owned()
        } else if case == "launch" {
            // A Launch none of whose packets is admitted waits out a held
            // core (bounded, holding no guard); the Stop below must still be
            // prompt, and it refuses the waiting Launch.
            assert!(
                result_rx
                    .recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "a zero-owner Launch waits out the held core"
            );
            "waiting for the core".to_owned()
        } else {
            format!(
                "{:?}",
                result_rx
                    .recv_timeout(std::time::Duration::from_millis(500))
                    .expect("actual final enqueue refuses held core")
            )
        };
        let stop = f.state.manual_abort_intent.clone();
        let (accepted, received) = std::sync::mpsc::channel();
        let requester = std::thread::spawn(move || {
            accepted.send(stop.request_untimed()).unwrap();
        });
        let epoch = received
            .recv_timeout(std::time::Duration::from_millis(100))
            .expect("manual Stop retained before SDK core release");
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                f.http("POST", "/api/command", Some("operator"), json!("Abort"))
            )
            .await
            .expect("actual HTTP manual Stop stays prompt while SDK core is held")
            .status(),
            StatusCode::ACCEPTED
        );
        pause.release();
        holder.join().unwrap().unwrap();
        requester.join().unwrap();
        if let Some(worker) = worker {
            worker.join().unwrap();
        }
        if case == "launch" {
            let result = result_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert!(
                result.is_err(),
                "the Stop refuses the Launch that waited for the core: {result:?}"
            );
        }
        assert_eq!(
            f.host.queue_counters()[2],
            before,
            "{case}: no SDK ownership on core refusal"
        );
        let retry = Packet::new(
            crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
            &[crate::telemetry_schema::endpoint("ACTUATOR_BOARD")],
            "GS",
            100,
            Arc::from([1u8]),
        )
        .unwrap();
        assert!(
            crate::gse::with_plumbing_admission(&f.state, original, || f.host.try_tx_queue(retry))
                .is_err(),
            "the original ticket cannot silently retry after Stop"
        );
        assert_eq!(f.host.queue_counters()[2], before);
        println!(
            "PUBLIC438_HELD_CORE case={case} prepared_before_hold=true attempt={attempt} prompt_stop_epoch={epoch} SDK_owners=0 stale_retry_refused=true"
        );
        drop(pause);
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn motion_post_admission_checks_are_two_bounded_queries_and_cancel_before_each_without_sleeping_lease()
 {
    let _serial = SERIAL.lock().await;
    for cancel_after in [Some(0), Some(1), None] {
        let mut f = Fixture::new().await;
        f.prime_motion_identity().await;
        let origin =
            capture_motion_origin(&f.state, &crate::types::TelemetryCommand::RetractPlumbing)
                .unwrap();
        crate::gse::queue_plumbing_with_stop_fence(&f.state, &f.host, Some(origin)).unwrap();
        f.wait_motion_worker().await;
        let record = f.state.plumbing_drive.motion_journal.snapshot().0.unwrap();
        let count = |f: &Fixture| {
            f.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|packet| {
                    packet.data_type() == crate::telemetry_schema::data_type(REQUEST_TYPE)
                        && packet.payload().first() == Some(&2)
                })
                .count()
        };
        let before = count(&f);
        // Neither duplicate observer work nor repeat scheduling creates a poller.
        schedule_post_motion_queries(f.state.clone(), record.clone());
        schedule_post_motion_queries(f.state.clone(), record);
        assert_eq!(
            f.state.operator_dispatch_inflight.load(Ordering::Acquire),
            0,
            "no lease across timer sleep"
        );
        if cancel_after == Some(0) {
            f.state.manual_abort_intent.request_untimed();
        }
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        f.pump();
        let first = count(&f) - before;
        assert_eq!(first, if cancel_after == Some(0) { 0 } else { 1 });
        assert_eq!(
            f.state.operator_dispatch_inflight.load(Ordering::Acquire),
            0
        );
        if cancel_after == Some(1) {
            f.state.manual_abort_intent.request_untimed();
        }
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        f.pump();
        let total = count(&f) - before;
        assert_eq!(
            total,
            match cancel_after {
                Some(0) => 0,
                Some(1) => 1,
                None => 2,
                _ => unreachable!(),
            }
        );
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        f.pump();
        assert_eq!(count(&f) - before, total, "no recurring/reconnect polling");
        assert_eq!(
            f.retractions().len(),
            1,
            "read-only checks never retry motion"
        );
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modeled_retraction_actual_acceptance_uses_monotonic45_and_original_stop_context_not_utc_age()
 {
    crate::mode_suite!(Testing);
    if std::env::var_os("MODEL_RETRACTION_CHILD").is_none() {
        let output=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","actuator_plumbing::http_tests::modeled_retraction_actual_acceptance_uses_monotonic45_and_original_stop_context_not_utc_age","--nocapture"]).env("MODEL_RETRACTION_CHILD","1").env("GS_SIM_MODE","1").env("GS_RRLS_ROLE","primary").output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    if !crate::runtime_mode::is_hitl_or_test_fire() {
        crate::flight_sim::initialize_model_owners(&f.state, 0, 0);
        let rocket = crate::comms::DummyComms::new("Rocket Comms");
        let fill = crate::comms::DummyComms::new("Umbilical Comms");
        crate::testing_board_lifecycle::bind_selected(
            crate::comms::CommsDevice::testing_model_link(&rocket),
            crate::comms::CommsDevice::testing_model_link(&fill),
        );
    }
    crate::flight_sim::reset_simulation();
    let origin =
        capture_motion_origin(&f.state, &crate::types::TelemetryCommand::RetractPlumbing).unwrap();
    let command = crate::types::TelemetryCommand::RetractPlumbing;
    let before_gate = retraction_gate(&f.state);
    let before_journal = f.state.plumbing_drive.motion_journal.snapshot();
    let result =
        crate::gse::admit_simulated_retraction_stamped(&f.state, Some(origin), |source, now| {
            crate::flight_sim::handle_command_stamped(&command, source, now)
        });
    if crate::runtime_mode::is_hitl_or_test_fire() {
        // Stamped application owners exist only in pure Testing. Mixed builds
        // must exercise their real refusal, never invent a model acceptance.
        assert_eq!(
            result.unwrap_err(),
            "The model did not accept the original retraction intent"
        );
        assert!(
            f.state
                .plumbing_drive
                .inner
                .lock()
                .unwrap()
                .modeled_retraction
                .is_none()
        );
        assert!(
            before_journal.0.is_none(),
            "no accepted motion journal before this request"
        );
        assert_eq!(
            f.state.plumbing_drive.motion_journal.snapshot(),
            before_journal
        );
        assert_eq!(
            retraction_gate(&f.state),
            before_gate,
            "refusal cannot fabricate readiness"
        );
        f.pump();
        assert!(
            f.retractions().is_empty(),
            "refused model request cannot reach an SDK retract owner"
        );
        return;
    }
    result.unwrap();
    let start = f
        .state
        .plumbing_drive
        .inner
        .lock()
        .unwrap()
        .modeled_retraction
        .unwrap()
        .started;
    let gate = retraction_gate(&f.state);
    assert!(gate.configured);
    assert!(!gate.allowed);
    assert_eq!(gate.phase, "countdown");
    assert_eq!(
        modeled_remaining(
            start,
            start + std::time::Duration::from_millis(u64::from(wire::TIMED_MOVE_MS) - 1)
        ),
        1
    );
    assert_eq!(
        modeled_remaining(
            start,
            start + std::time::Duration::from_millis(u64::from(wire::TIMED_MOVE_MS))
        ),
        0
    );
    crate::gse::admit_simulated_retraction_stamped(&f.state, Some(origin), |source, now| {
        crate::flight_sim::handle_command_stamped(&command, source, now)
    })
    .unwrap();
    assert_eq!(
        f.state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .modeled_retraction
            .unwrap()
            .started,
        start,
        "duplicate original intent cannot restart the modeled anchor"
    );
    f.clock.fetch_add(60_000, Ordering::Relaxed);
    assert!(
        !retraction_gate(&f.state).allowed,
        "a network UTC jump is not elapsed physical/model time"
    );
    assert!(
        crate::gse::admit_simulated_retraction_stamped(&f.state, Some(origin), |source, now| {
            crate::flight_sim::handle_command_stamped(&command, source, now)
        })
        .is_err(),
        "expired original command cannot produce another effect"
    );
    assert_eq!(
        f.state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .modeled_retraction
            .unwrap()
            .started,
        start,
        "expiry cannot refresh the accepted monotonic anchor"
    );
    // Explicit test-only monotonic elapsed boundary; no hardware completion or
    // wall-clock authority is fabricated by the production model.
    f.state
        .plumbing_drive
        .inner
        .lock()
        .unwrap()
        .modeled_retraction
        .as_mut()
        .unwrap()
        .started = Instant::now() - std::time::Duration::from_secs(25);
    let gate = retraction_gate(&f.state);
    assert!(gate.allowed);
    assert!(gate.message.contains("Testing model"));
    f.state.manual_abort_intent.request_untimed();
    assert!(
        !retraction_gate(&f.state).allowed,
        "a later Stop invalidates the original modeled operation"
    );
    assert!(
        crate::gse::admit_simulated_retraction_stamped(&f.state, Some(origin), |source, now| {
            crate::flight_sim::handle_command_stamped(&command, source, now)
        })
        .is_err()
    );
    assert!(
        f.retractions().is_empty(),
        "pure model did not acquire physical SDK motion ownership"
    );
    crate::flight_sim::reset_simulation();
}
