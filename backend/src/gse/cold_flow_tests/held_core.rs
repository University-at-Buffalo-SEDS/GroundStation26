// Cold flow against a held SDK core.

/// Only the independently named owned worker pauses. Normal controller calls
/// and all inherited fixtures take no synthetic admission result.
pub(super) fn before_packet_admission(state: &AppState, packet: &sedsnet::packet::Packet) {
    if std::thread::current().name() == Some("coldflow-packet-attempt") {
        super::super::nonwaiting_admission_tests::after_prepared_packet(state, packet);
    }
}
/// The operator's Cancel found the SDK core held: nothing was decided, so the
/// same Cancel is admitted once the router pass ends instead of refused.
#[tokio::test]
async fn cold_flow_cancel_waits_out_a_held_sdk_core() {
    const NAME: &str = "gse::cold_flow::tests::cold_flow_cancel_waits_out_a_held_sdk_core";
    const CHILD: &str = "GS_COLD_FLOW_WAIT_CORE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_RRLS_ROLE", "off")
            .env("GS_SIM_MODE", "0")
            .env_remove("GS_SIM_CLOCK_FILE")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}"
        );
        return;
    }
    let mut f = Fixture::configured(true).await;
    let key = f.start().await;
    f.hold();
    let pause = super::super::nonwaiting_admission_tests::Pause::install(&f.state);
    let router = f.state.topology_router.get().unwrap().clone();
    let seed = sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        100,
        Arc::from([0u8]),
    )
    .unwrap();
    let held = std::thread::Builder::new()
        .name("production-sdk-core-holder".into())
        .spawn(move || router.seed_managed_variable(seed))
        .unwrap();
    pause
        .core_entered
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    let busy = perform(
        &f.state,
        &key,
        LaunchAdmission::capture(&f.state),
        Request::Cancel,
    );
    assert_eq!(
        busy,
        Err(ADMISSION_BUSY.into()),
        "a held core is a busy refusal, never a final one"
    );
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        pause.release();
        let result = held.join().unwrap();
        drop(pause);
        result
    });
    perform_waiting_out_core(
        &f.state,
        &key,
        LaunchAdmission::capture(&f.state),
        Request::Cancel,
    )
    .await
    .expect("the same Cancel is admitted once the core is free");
    assert!(release.join().unwrap().is_ok());
    assert!(matches!(
        f.phase(),
        ColdPhase::CancelClosing | ColdPhase::CancelRelieving | ColdPhase::Cancelled
    ));
}
/// CancelFill sent as a command while the SDK core is held: the synchronous
/// command handler must not drop the operator's Cancel.
#[tokio::test]
async fn cold_flow_cancel_command_is_never_dropped_on_a_held_sdk_core() {
    const NAME: &str =
        "gse::cold_flow::tests::cold_flow_cancel_command_is_never_dropped_on_a_held_sdk_core";
    const CHILD: &str = "GS_COLD_FLOW_CANCEL_COMMAND_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_RRLS_ROLE", "off")
            .env("GS_SIM_MODE", "0")
            .env_remove("GS_SIM_CLOCK_FILE")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}"
        );
        return;
    }
    let mut f = Fixture::configured(true).await;
    let _key = f.start().await;
    f.hold();
    let pause = super::super::nonwaiting_admission_tests::Pause::install(&f.state);
    let router = f.state.topology_router.get().unwrap().clone();
    let seed = sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        100,
        Arc::from([0u8]),
    )
    .unwrap();
    let held = std::thread::Builder::new()
        .name("production-sdk-core-holder".into())
        .spawn(move || router.seed_managed_variable(seed))
        .unwrap();
    pause
        .core_entered
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        pause.release();
        let result = held.join().unwrap();
        drop(pause);
        result
    });
    assert!(super::super::handle_command(
        &f.state,
        &TelemetryCommand::CancelFill
    ));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(
            f.phase(),
            ColdPhase::CancelClosing | ColdPhase::CancelRelieving | ColdPhase::Cancelled
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the operator's Cancel must be applied once the core is free, never dropped");
    assert!(release.join().unwrap().is_ok());
}
#[tokio::test]
async fn actual_cold_flow_held_core_preserves_run_packet_and_stop_revokes() {
    const NAME: &str =
        "gse::cold_flow::tests::actual_cold_flow_held_core_preserves_run_packet_and_stop_revokes";
    const CHILD: &str = "GS_COLD_FLOW_CORE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_RRLS_ROLE", "off")
            .env("GS_SIM_MODE", "0")
            .env_remove("GS_SIM_CLOCK_FILE")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(45);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("owned ColdFlow core control timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"));
        println!("{text}");
        return;
    }
    fn holder(state: &Arc<AppState>) -> std::thread::JoinHandle<sedsnet::TelemetryResult<()>> {
        let router = state.topology_router.get().unwrap().clone();
        let seed = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            100,
            Arc::from([0u8]),
        )
        .unwrap();
        std::thread::Builder::new()
            .name("production-sdk-core-holder".into())
            .spawn(move || router.seed_managed_variable(seed))
            .unwrap()
    }
    // Actual public SDK's clock callback holds its core, not a mock queue result.
    let mut f = Fixture::configured(true).await;
    let key = f.start().await;
    f.hold();
    let original = {
        let rt = f.state.gse.lock().unwrap();
        let s = rt.cold_flow.as_ref().unwrap();
        (s.key.clone(), s.revision, s.controller.observation())
    };
    let pause = super::super::nonwaiting_admission_tests::Pause::install(&f.state);
    let held = holder(&f.state);
    pause
        .core_entered
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let state = f.state.clone();
    let request = key.clone();
    let worker = std::thread::spawn(move || {
        assert!(tick(&state, true));
        let result = perform(
            &state,
            &request,
            LaunchAdmission::capture(&state),
            Request::Cancel,
        );
        // A different actual DGate consumer must also complete before SDK release.
        {
            let _gate = recording_publication_gate();
        }
        tx.send(result).unwrap();
    });
    let result = rx
        .recv_timeout(std::time::Duration::from_millis(500))
        .expect("ColdFlow tick/cancel and unrelated DGate complete while SDK core remains held");
    assert!(result.unwrap_err().contains("busy"));
    worker.join().unwrap();
    {
        let rt = f.state.gse.lock().unwrap();
        let s = rt.cold_flow.as_ref().unwrap();
        assert_eq!(
            (s.key.clone(), s.revision, s.controller.observation()),
            original
        );
        assert!(!s.retired);
    }
    pause.release();
    assert!(held.join().unwrap().is_ok());
    drop(pause);
    println!("COLD_FLOW_CORE held_sdk_tick_cancel_dispatch_completed_before_release=true");
    // Pause after real packet construction, then acquire the actual SDK core.
    // Exact retained PacketID/nonce/time must survive; a new Stop must revoke it.
    let selected = std::env::var("GS_COLD_FLOW_FLOOR_CASE").ok();
    for scenario in [
        "resume",
        "manual_stop",
        "sdk_abort",
        "stale_evidence",
        "backward_capture",
        "equal_capture",
    ] {
        if selected
            .as_ref()
            .is_some_and(|selected| selected != scenario)
        {
            continue;
        }
        let mut f = Fixture::configured(true).await;
        let _key = f.start().await;
        // Select the genuine last re-isolation close immediately before the
        // source opening; no Effects or source timestamp is synthesized.
        let mut pilot_floor = 0;
        for _ in 0..20 {
            let observation = f
                .state
                .gse
                .lock()
                .unwrap()
                .cold_flow
                .as_ref()
                .unwrap()
                .controller
                .observation();
            if observation.phase == ColdPhase::Pressurizing && observation.waiting == Some(0) {
                pilot_floor = observation.command_since_ms;
            }
            if observation.phase == ColdPhase::Pressurizing
                && observation.waiting == Some(1)
                && observation.pending_mask & (1 << 3) != 0
            {
                break;
            }
            f.step(0.);
        }
        {
            let o = f
                .state
                .gse
                .lock()
                .unwrap()
                .cold_flow
                .as_ref()
                .unwrap()
                .controller
                .observation();
            assert_eq!(o.phase, ColdPhase::Pressurizing);
            assert_eq!(o.waiting, Some(1));
            assert_ne!(o.pending_mask & (1 << 3), 0);
        }
        f.pump();
        {
            let mut rt = f.state.gse.lock().unwrap();
            let now = rt.test_now_ms.unwrap() + 10;
            rt.test_now_ms = Some(now);
            rt.observe_pressure(Some(0.));
            for (i, key) in KEYS.into_iter().enumerate() {
                rt.observe_valve(key, f.actual[i]);
            }
        }
        assert!(
            pilot_floor > 0,
            "original PILOT close command floor observed from actual controller"
        );
        const SOURCE_UTC: i64 = 1_793_563_201_000;
        if matches!(scenario, "backward_capture" | "equal_capture") {
            let mut rt = f.state.gse.lock().unwrap();
            let now = rt.now();
            assert!(now > pilot_floor);
            let receipt = super::super::ValveReceipt {
                source_epoch: 0,
                network_ms: SOURCE_UTC,
                monotonic_at: Instant::now(),
                simulation_ms: Some(now),
            };
            assert_eq!(
                rt.observe_valve_source(KEYS[0], false, SOURCE_UTC, 900001, receipt),
                Some(0)
            );
            assert_eq!(rt.valves[0].unwrap().at_ms, now);
        }
        let before = f.packets.lock().unwrap().len();
        let pause = super::super::nonwaiting_admission_tests::Pause::install(&f.state);
        let state = f.state.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("coldflow-packet-attempt".into())
            .spawn(move || {
                tx.send(tick(&state, true)).unwrap();
            })
            .unwrap();
        pause
            .prepared
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let packet = pause.packet.lock().unwrap().as_ref().unwrap().clone();
        assert_eq!(
            packet.data_type(),
            crate::telemetry_schema::data_type("ACTUATOR_COMMAND")
        );
        assert_eq!(
            packet.payload(),
            &[OPEN[3] | 0x80],
            "the retained effect is the actual N2 opening"
        );
        let expected = (packet.packet_id(), packet.nonce(), packet.timestamp());
        let held = holder(&f.state);
        pause
            .core_entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        pause.proceed.send(()).unwrap();
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(500))
                .expect("constructed Busy plan returns while SDK held")
        );
        worker.join().unwrap();
        {
            let rt = f.state.gse.lock().unwrap();
            let p = &rt
                .cold_flow
                .as_ref()
                .unwrap()
                .pending
                .as_ref()
                .unwrap()
                .plan;
            let actual = p.packet.as_ref().unwrap();
            assert_eq!(
                (actual.packet_id(), actual.nonce(), actual.timestamp()),
                expected
            );
            assert_eq!(p.next_effect, 0);
        }
        if scenario == "manual_stop" {
            f.state.manual_abort_intent.request();
        }
        pause.release();
        assert!(held.join().unwrap().is_ok());
        drop(pause);
        if scenario == "sdk_abort" {
            let router = f.state.topology_router.get().unwrap();
            crate::telemetry_task::queue_manual_abort_wire(
                router,
                crate::manual_abort_intent::WirePolicy::Untimed,
            )
            .unwrap();
            assert!(
                router
                    .try_has_pending_reliable_tx_type(crate::telemetry_schema::types::ABORT)
                    .unwrap()
            );
        }
        if matches!(scenario, "backward_capture" | "equal_capture") {
            let mut rt = f.state.gse.lock().unwrap();
            let now = rt.now();
            let capture = if scenario == "equal_capture" {
                pilot_floor
            } else {
                pilot_floor - 1
            };
            let newer_utc = SOURCE_UTC + 1;
            let network_ms = newer_utc + i64::try_from(now - capture).unwrap();
            assert!(network_ms > SOURCE_UTC && newer_utc > SOURCE_UTC);
            let receipt = super::super::ValveReceipt {
                source_epoch: 0,
                network_ms,
                monotonic_at: Instant::now(),
                simulation_ms: Some(now),
            };
            let age = rt
                .observe_valve_source(KEYS[0], false, newer_utc, 900002, receipt)
                .expect("newer UTC is genuinely accepted by actual Runtime ingestion");
            assert_eq!(age, now - capture);
            assert!(age < 2000);
            assert_eq!(rt.valves[0].unwrap().at_ms, capture);
            assert_eq!(rt.last_valve_captures[0].source().ms, newer_utc);
            assert!(capture <= pilot_floor);
            println!(
                "COLD_FLOW_FLOOR scenario={scenario} original_since={pilot_floor} accepted_newer_utc={newer_utc} captured_at={capture} now={now} age={age} original_packet={expected:?}"
            );
        }
        if scenario == "stale_evidence" {
            let mut rt = f.state.gse.lock().unwrap();
            rt.test_now_ms = Some(rt.test_now_ms.unwrap() + 2200);
        }
        tick(&f.state, true);
        f.pump();
        let delivered = f.packets.lock().unwrap();
        let matching = delivered[before..]
            .iter()
            .filter(|p| (p.packet_id(), p.nonce(), p.timestamp()) == expected)
            .count();
        assert_eq!(
            matching,
            usize::from(scenario == "resume"),
            "exact original packet outcome {scenario}"
        );
        if matches!(
            scenario,
            "stale_evidence" | "backward_capture" | "equal_capture"
        ) {
            assert!(
                delivered[before..]
                    .iter()
                    .all(|p| CLOSE.into_iter().any(|c| p.payload() == [c | 0x80])),
                "only closure requests follow stale evidence"
            );
            let rt = f.state.gse.lock().unwrap();
            let controller = &rt.cold_flow.as_ref().unwrap().controller;
            assert_eq!(controller.observation().phase, ColdPhase::PauseClosing);
            assert!(!controller.paused_ready());
        } else {
            assert_eq!(
                delivered.len() - before,
                usize::from(scenario == "resume"),
                "no extra or substituted outputs"
            );
        }
        drop(delivered);
        if matches!(scenario, "manual_stop" | "sdk_abort") {
            assert!(
                f.state
                    .gse
                    .lock()
                    .unwrap()
                    .cold_flow
                    .as_ref()
                    .unwrap()
                    .retired
            );
        } else if scenario == "resume" {
            tick(&f.state, true);
            f.pump();
            assert_eq!(
                f.packets.lock().unwrap().len() - before,
                1,
                "successful original effect never republished"
            );
        }
        println!(
            "COLD_FLOW_CORE original_packet_preserved=true scenario={scenario} delivered={matching}"
        );
    }
    // A manual PILOT release is different: a raced Busy response must restore
    // only its own unadmitted AwaitingRelease state, never create an auto-open.
    let mut f = Fixture::configured(true).await;
    let key = f.start().await;
    f.hold();
    let before = f.packets.lock().unwrap().len();
    let pause = super::super::nonwaiting_admission_tests::Pause::install(&f.state);
    let state = f.state.clone();
    let requested = key.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("coldflow-packet-attempt".into())
        .spawn(move || {
            tx.send(perform(
                &state,
                &requested,
                LaunchAdmission::capture(&state),
                Request::Release,
            ))
            .unwrap();
        })
        .unwrap();
    pause
        .prepared
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    let refused = pause.packet.lock().unwrap().as_ref().unwrap().packet_id();
    let held = holder(&f.state);
    pause
        .core_entered
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    pause.proceed.send(()).unwrap();
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(500))
            .expect("manual release refuses Busy before holder release")
            .is_err()
    );
    worker.join().unwrap();
    assert_eq!(f.phase(), ColdPhase::AwaitingRelease);
    assert!(
        f.state
            .gse
            .lock()
            .unwrap()
            .cold_flow
            .as_ref()
            .unwrap()
            .pending
            .is_none()
    );
    write_users(&f.users, true);
    pause.release();
    assert!(held.join().unwrap().is_ok());
    drop(pause);
    tick(&f.state, true);
    f.pump();
    assert_eq!(f.packets.lock().unwrap().len(), before);
    let response = f
        .call(
            "/api/gse/cold-flow/release",
            serde_json::to_value(&key).unwrap(),
            Some("cold-origin-token"),
        )
        .await;
    assert!(matches!(
        response.0,
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
    ));
    assert_eq!(f.packets.lock().unwrap().len(), before);
    let response = f
        .call(
            "/api/gse/cold-flow/release",
            serde_json::to_value(&key).unwrap(),
            Some("cold-other-token"),
        )
        .await;
    assert_eq!(response.0, StatusCode::OK, "{response:?}");
    f.pump();
    let packets = f.packets.lock().unwrap();
    assert_eq!(packets.len(), before + 1);
    assert!(packets.iter().all(|p| p.packet_id() != refused));
    assert_eq!(packets.last().unwrap().payload(), &[OPEN[0] | 0x80]);
    assert!(
        std::mem::size_of::<Controller>() <= 256,
        "release snapshot must stay bounded primitive state"
    );
    println!(
        "COLD_FLOW_CORE release_busy_no_automatic_pilot=true revoked_actor_refused=true fresh_other_actor_release=true controller_bytes={}",
        std::mem::size_of::<Controller>()
    );
}
#[test]
fn cold_flow_only_temporary_sdk_owners_are_retryable() {
    use sedsnet::router::TryQueuedPacketError::*;
    for (error, expected) in [
        (CoreBusy, true),
        (SchemaBusy, true),
        (BlockedPendingReliableType, false),
        (Capacity, false),
        (StalePreparation, false),
        (AlreadyAdmitted, false),
        (OriginNotAllowed, false),
    ] {
        assert_eq!(retryable_queue_error(error), expected, "{error:?}");
    }
}
