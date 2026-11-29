//! Fresh-process launch-core fixtures: suffix busy, queueing and zero-admission Abort.

use super::*;

// These three legacy cases own fresh processes, so process-wide checklist
// STORE initialization and prior background tasks are independent. Their
// original case bodies and all deadlines stay unchanged.
pub(super) fn launch_core_fixture_in_fresh_process(name: &str) -> bool {
    const CHILD: &str = "GS_LAUNCH_CORE_FIXTURE_CHILD";
    if std::env::var(CHILD).as_deref() == Ok("1") {
        return false;
    }
    struct OwnedRoot(std::path::PathBuf);
    impl Drop for OwnedRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let root = OwnedRoot(std::env::temp_dir().join(format!(
        "gs-launch-core-child-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir(&root.0).unwrap();
    let config = root.0.join("config");
    std::fs::create_dir(&config).unwrap();
    for name in [
        "flight_setup.json",
        "fill_targets.json",
        "gse_sequence.json",
        "calibration_config.json",
        "station_positions.json",
    ] {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config")
            .join(name);
        if source.exists() {
            std::fs::copy(source, config.join(name)).unwrap();
        }
    }
    let stdout = root.0.join("stdout.log");
    let stderr = root.0.join("stderr.log");
    let output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stdout)
        .unwrap();
    let errors = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stderr)
        .unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("GS_SIM_MODE", "0")
        .env("GS_LOADCELL_CALIBRATION_PATH", root.0.join("loadcell.json"))
        .env("GS_CHECKLISTS_FILE", root.0.join("checklists.json"))
        .env("GS_FLIGHT_SETUP_CONFIG", config.join("flight_setup.json"))
        .env("GS_FILL_TARGETS_CONFIG", config.join("fill_targets.json"))
        .env("GS_GSE_CONFIG", config.join("gse_sequence.json"))
        .env("GS_AUTO_ZERO_CONFIG", config.join("auto_zero.json"))
        .env(
            "GS_CALIBRATION_CONFIG_PATH",
            config.join("calibration_config.json"),
        )
        .env(
            "GS_STATION_POSITIONS_PATH",
            config.join("station_positions.json"),
        )
        .env("GS_GSE_QUALIFICATION", config.join("qualification.json"))
        .env("GS_ZERO_CAPTURE_DIR", root.0.join("zero-captures"))
        .stdout(std::process::Stdio::from(output))
        .stderr(std::process::Stdio::from(errors))
        .spawn()
        .unwrap();
    // This is only a process-leak guard, not the original prepared/SDK budget.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut exceeded = false;
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline
            || [&stdout, &stderr]
                .into_iter()
                .any(|p| std::fs::metadata(p).unwrap().len() > 1_048_576)
        {
            exceeded = true;
            let _ = child.kill();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let status = child.wait().unwrap();
    let read = |path: &std::path::Path| {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .unwrap()
            .take(1_048_577)
            .read_to_end(&mut bytes)
            .unwrap();
        assert!(
            bytes.len() <= 1_048_576,
            "owned child output exceeded bound"
        );
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let text = format!("{}{}", read(&stdout), read(&stderr));
    assert!(
        !exceeded,
        "owned Launch fixture exceeded30s/output guard: {text}"
    );
    assert!(
        status.success(),
        "fresh-process actual Launch fixture failed: {text}"
    );
    assert!(
        text.contains("1 passed"),
        "child did not execute original case: {text}"
    );
    println!("{text}");
    true
}
pub(super) async fn launch_suffix_busy_case(hold: Duration, rest_gets_in: bool) {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let sent_clone = sent.clone();
    let owner = Arc::as_ptr(&state) as usize;
    let clock = std::time::Instant::now();
    let router = Arc::new(Router::new_with_clock(
        sedsnet::router::RouterConfig::new([crate::ignition_pair::fixture::handler(
            &state,
            |_| Ok(()),
        )]),
        Box::new(move || {
            crate::gse::nonwaiting_admission_tests::clock_pause(owner);
            clock.elapsed().as_millis() as u64
        }),
    ));
    let valve_side = router.add_side_packed_with_options(
        "umbilical_comms",
        move |bytes| {
            sent_clone.lock().unwrap().push(bytes.to_vec());
            Ok(())
        },
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let discovery = sedsnet::discovery::build_discovery_announce(
        Board::ValveBoard.sender_id(),
        123,
        &[crate::telemetry_schema::endpoint("VALVE_BOARD")],
    )
    .unwrap();
    router
        .rx_packed_from_side(&serialize::pack_packet(&discovery), valve_side)
        .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    let qualification = (!crate::runtime_mode::is_hitl())
        .then(|| crate::gse::armed_fixture_for_test(&state, &router));
    let _actual_peers = crate::ignition_pair::fixture::Peers::warm(&state, router.clone()).await;
    let launch_revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    if state.topology_router.get().is_none() {
        state.topology_router.set(router.clone()).unwrap();
    }
    if !rest_gets_in {
        // The Valve Board also takes ABORT and FLIGHT_STATE, so the Abort
        // shows on its wire.
        let abort_route = sedsnet::discovery::build_discovery_announce(
            Board::ValveBoard.sender_id(),
            124,
            &[
                crate::telemetry_schema::endpoint("VALVE_BOARD"),
                crate::telemetry_schema::endpoint("ABORT"),
                crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            ],
        )
        .unwrap();
        router
            .rx_packed_from_side(&serialize::pack_packet(&abort_route), valve_side)
            .unwrap();
        router.process_all_queues_with_timeout(0).unwrap();
    }
    // The station's operator Abort publisher, as main runs it.
    let publisher = (!rest_gets_in).then(|| {
        let (stop_state, stop_router) = (state.clone(), router.clone());
        tokio::spawn(crate::manual_abort_intent::service_with_claim(
            state.manual_abort_intent.clone(),
            state.shutdown_subscribe(),
            move |claim| match crate::manual_abort_utc::publish_local_claim(
                &stop_state,
                &stop_router,
                claim,
            ) {
                Ok(true) => {
                    flush_command_tx(&stop_router, "partial Launch Abort");
                    true
                }
                _ => false,
            },
        ))
    });
    let pause = crate::gse::nonwaiting_admission_tests::Pause::install(&state);
    // [state, FLIGHT_COMMAND Launch, VALVE_COMMAND Sequence] (HITL has no
    // state packet): stop right after the FC Launch admission.
    let reached = pause
        .suffix
        .arm(if crate::runtime_mode::is_hitl() { 1 } else { 2 });
    let (owned_state, owned_router) = (state.clone(), router.clone());
    let worker = tokio::spawn(async move {
        handle_flight_computer_launch_command(owned_state, owned_router, launch_revision).await;
    });
    pause.prepared.recv_timeout(Duration::from_secs(2)).unwrap();
    pause.proceed.send(()).unwrap();
    reached.recv_timeout(Duration::from_secs(2)).unwrap();
    let seed = Packet::new(
        crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        100,
        Arc::from([0u8]),
    )
    .unwrap();
    let held = router.clone();
    let holder = std::thread::Builder::new()
        .name("production-sdk-core-holder".into())
        .spawn(move || held.seed_managed_variable(seed))
        .unwrap();
    pause
        .core_entered
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    pause.suffix.proceed();
    // The third offer is refused while the core is held.
    pause.busy.recv_timeout(Duration::from_secs(2)).unwrap();
    std::thread::sleep(hold);
    pause.release_core();
    holder.join().unwrap().unwrap();
    worker.await.unwrap();
    drop(pause);
    for _ in 0..20 {
        router.process_all_queues_with_timeout(0).unwrap();
    }
    let notes = state.notifications_snapshot();
    let partial = notes
        .iter()
        .any(|n| n.message.contains("Launch SDK admission accepted"));
    let partly = notes
        .iter()
        .any(|n| n.message.contains("Launch only partly delivered"));
    let wires = || -> Vec<Packet> {
        sent.lock()
            .unwrap()
            .iter()
            .filter_map(|w| serialize::unpack_packet(w).ok())
            .collect()
    };
    let sequences = wires()
        .iter()
        .filter(|p| {
            p.data_type() == crate::telemetry_schema::data_type("VALVE_COMMAND")
                && p.payload() == [ValveBoardCommands::Sequence as u8]
        })
        .count();
    assert!(
        !partial,
        "a partial Launch is never left as an inhibited half-admission: {notes:?}"
    );
    // A packet was taken: the attempt is never undone.
    assert!(
        !notes
            .iter()
            .any(|n| n.message.starts_with(crate::gse::LAUNCH_UNDONE_MESSAGE)),
        "{notes:?}"
    );
    assert!(
        state.launch_history.lock().unwrap().launch_locked(),
        "the attempt stays recorded"
    );
    if let Some(qualification) = &qualification {
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(qualification).unwrap()).unwrap();
        assert_eq!(saved["qualification"]["fire_started"], true);
    }
    if rest_gets_in {
        assert!(!partly, "the rest got in: no Abort: {notes:?}");
        assert_eq!(
            sequences,
            1,
            "exactly one valve Sequence; SDK={:?}",
            router.export_runtime_stats()
        );
        assert_eq!(
            state.manual_abort_intent.epoch(),
            0,
            "no Abort was requested"
        );
        if !crate::runtime_mode::is_hitl() {
            assert_eq!(state.local_flight_state_snapshot(), FlightState::Launch);
        }
    } else {
        let expected = if crate::runtime_mode::is_hitl() {
            "(1/2)"
        } else {
            "(2/3)"
        };
        assert!(
            notes.iter().any(|n| n.message.contains(&format!(
                "Launch only partly delivered {expected}: aborted so every board agrees"
            ))),
            "{notes:?}"
        );
        assert_eq!(sequences, 0, "the Valve Board never gets its Sequence");
        let aborted = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for _ in 0..4 {
                    let _ = router.process_all_queues_with_timeout(0);
                }
                if state.local_flight_state_snapshot() == FlightState::Aborted
                    && wires()
                        .iter()
                        .any(|p| p.data_type() == crate::telemetry_schema::types::ABORT)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            aborted.is_ok(),
            "ABORT sent and the station shows Aborted: state={:?} notes={notes:?}",
            state.local_flight_state_snapshot()
        );
        state.request_shutdown();
        if let Some(publisher) = publisher {
            let _ = tokio::time::timeout(Duration::from_secs(2), publisher).await;
        }
    }
    if let Some(qualification) = qualification {
        std::fs::remove_file(qualification).unwrap();
    }
}
pub(super) async fn launch_queue_case(force_core_busy: bool) {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let sent_clone = sent.clone();
    let router = if force_core_busy {
        let owner = Arc::as_ptr(&state) as usize;
        let clock = std::time::Instant::now();
        Arc::new(Router::new_with_clock(
            sedsnet::router::RouterConfig::new([crate::ignition_pair::fixture::handler(
                &state,
                |_| Ok(()),
            )]),
            Box::new(move || {
                crate::gse::nonwaiting_admission_tests::clock_pause(owner);
                clock.elapsed().as_millis() as u64
            }),
        ))
    } else {
        Arc::new(Router::new(sedsnet::router::RouterConfig::new([
            crate::ignition_pair::fixture::handler(&state, |_| Ok(())),
        ])))
    };
    let valve_side = router.add_side_packed_with_options(
        "umbilical_comms",
        move |bytes| {
            sent_clone
                .lock()
                .expect("failed to lock sent packets")
                .push(bytes.to_vec());
            Ok(())
        },
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let discovery = sedsnet::discovery::build_discovery_announce(
        Board::ValveBoard.sender_id(),
        123,
        &[crate::telemetry_schema::endpoint("VALVE_BOARD")],
    )
    .expect("failed to build valve-board discovery");
    router
        .rx_packed_from_side(&serialize::pack_packet(&discovery), valve_side)
        .expect("failed to queue valve-board discovery");
    router
        .process_all_queues_with_timeout(0)
        .expect("failed to process valve-board discovery");

    let qualification = (!crate::runtime_mode::is_hitl())
        .then(|| crate::gse::armed_fixture_for_test(&state, &router));
    let _actual_peers = crate::ignition_pair::fixture::Peers::warm(&state, router.clone()).await;
    let launch_revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    let journal = std::env::temp_dir().join(format!(
        "launch-core-busy-journal-{:032x}.json",
        rand::random::<u128>()
    ));
    *state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(journal.clone(), false, None, 10_000, 0).unwrap();
    if force_core_busy {
        if state.topology_router.get().is_none() {
            state.topology_router.set(router.clone()).unwrap();
        }
        let pause = crate::gse::nonwaiting_admission_tests::Pause::install(&state);
        let owned_state = state.clone();
        let owned_router = router.clone();
        let worker = tokio::spawn(async move {
            handle_flight_computer_launch_command(owned_state, owned_router, launch_revision).await;
        });
        pause.prepared.recv_timeout(Duration::from_secs(2)).unwrap();
        let seed = Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            100,
            Arc::from([0u8]),
        )
        .unwrap();
        let held = router.clone();
        let holder = std::thread::Builder::new()
            .name("production-sdk-core-holder".into())
            .spawn(move || held.seed_managed_variable(seed))
            .unwrap();
        pause
            .core_entered
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        pause.proceed.send(()).unwrap();
        let refused = tokio::time::timeout(Duration::from_secs(2), async {
            while !state.notifications_snapshot().iter().any(|n| {
                n.message.contains("Launch SDK admission accepted 0/")
                    && n.message.contains("router core busy")
            }) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await;
        pause.release();
        holder.join().unwrap().unwrap();
        worker.await.unwrap();
        assert!(
            refused.is_ok(),
            "actual nonwaiting core refusal was not reported: {:?}",
            state.notifications_snapshot()
        );
        // Nothing was sent: what the press recorded is undone.
        let total = if crate::runtime_mode::is_hitl() { 2 } else { 3 };
        assert!(
            state.notifications_snapshot().iter().any(|n| n
                .message
                .starts_with(crate::gse::LAUNCH_UNDONE_MESSAGE)
                && n.message.contains(&format!("accepted 0/{total}"))
                && !n.message.contains("manual recovery")),
            "{:?}",
            state.notifications_snapshot()
        );
        {
            let history = state.launch_history.lock().unwrap();
            assert!(!history.automatic_actions_inhibited() && !history.launch_locked());
            assert_eq!(history.undone_launches().len(), 1);
            assert_eq!(history.undone_launches()[0].packets, total);
        }
        assert!(
            state.launch_mode_gate.launch_hold().is_none(),
            "nothing is on its way: no mode change is held"
        );
        // A restart right after the undo keeps it undone.
        let reopened =
            crate::launch_history::Store::open(journal.clone(), false, None, 10_000, 0).unwrap();
        assert!(!reopened.automatic_actions_inhibited() && !reopened.launch_locked());
        assert_eq!(reopened.undone_launches().len(), 1);
        assert!(
            router
                .export_reliable_pending_stats()
                .iter()
                .all(|entry| entry.data_type
                    != crate::telemetry_schema::data_type("FLIGHT_COMMAND")
                    && entry.data_type != crate::telemetry_schema::data_type("VALVE_COMMAND"))
        );
        eprintln!(
            "LAUNCH_CORE_BUSY_ZERO_OWNERS: notifications={:?} SDK={:?}",
            state.notifications_snapshot(),
            router.export_runtime_stats()
        );
    } else {
        handle_flight_computer_launch_command(state.clone(), router.clone(), launch_revision).await;
    }
    if let Some(qualification) = qualification {
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&qualification).unwrap()).unwrap();
        // An undone Launch leaves the station armed, on disk too.
        assert_eq!(saved["qualification"]["fire_started"], !force_core_busy);
        assert_eq!(saved["qualification"]["fill_target"], force_core_busy);
        std::fs::remove_file(qualification).unwrap();
    }
    let _ = std::fs::remove_file(&journal);
    router
        .process_all_queues_with_timeout(0)
        .expect("failed to process launch command queues");

    let diagnostic_notifications = state.notifications_snapshot();
    let diagnostic_sdk = router.export_runtime_stats();
    let sent = sent.lock().expect("failed to lock sent packets");
    let valve_sequence_seen = sent
        .iter()
        .filter_map(|wire| serialize::unpack_packet(wire).ok())
        .any(|pkt| {
            pkt.data_type() == crate::telemetry_schema::data_type("VALVE_COMMAND")
                && pkt.payload() == [ValveBoardCommands::Sequence as u8]
                && pkt
                    .endpoints()
                    .contains(&crate::telemetry_schema::endpoint("VALVE_BOARD"))
        });
    if force_core_busy {
        assert!(
            !valve_sequence_seen,
            "zero SDK admission cannot fabricate a sequence wire"
        );
        assert!(
            !sent
                .iter()
                .filter_map(|wire| serialize::unpack_packet(wire).ok())
                .any(|packet| packet.data_type()
                    == crate::telemetry_schema::data_type("FLIGHT_COMMAND")
                    && packet.payload() == [1])
        );
    } else {
        assert!(
            valve_sequence_seen,
            "normal launch should also queue valve sequence; notifications={:?} SDK={:?}",
            diagnostic_notifications, diagnostic_sdk
        );
    }
}
pub(super) async fn zero_admission_abort_case() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let sent_clone = sent.clone();
    let owner = Arc::as_ptr(&state) as usize;
    let clock = std::time::Instant::now();
    let router = Arc::new(Router::new_with_clock(
        sedsnet::router::RouterConfig::new([crate::ignition_pair::fixture::handler(
            &state,
            |_| Ok(()),
        )]),
        Box::new(move || {
            crate::gse::nonwaiting_admission_tests::clock_pause(owner);
            clock.elapsed().as_millis() as u64
        }),
    ));
    let valve_side = router.add_side_packed_with_options(
        "umbilical_comms",
        move |bytes| {
            sent_clone.lock().unwrap().push(bytes.to_vec());
            Ok(())
        },
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    // The Valve Board also takes ABORT and FLIGHT_STATE, so the Abort
    // shows on its wire.
    let discovery = sedsnet::discovery::build_discovery_announce(
        Board::ValveBoard.sender_id(),
        123,
        &[
            crate::telemetry_schema::endpoint("VALVE_BOARD"),
            crate::telemetry_schema::endpoint("ABORT"),
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
        ],
    )
    .unwrap();
    router
        .rx_packed_from_side(&serialize::pack_packet(&discovery), valve_side)
        .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    let qualification = (!crate::runtime_mode::is_hitl())
        .then(|| crate::gse::armed_fixture_for_test(&state, &router));
    let _actual_peers = crate::ignition_pair::fixture::Peers::warm(&state, router.clone()).await;
    let launch_revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    if state.topology_router.get().is_none() {
        state.topology_router.set(router.clone()).unwrap();
    }
    let journal = std::env::temp_dir().join(format!(
        "launch-abort-wait-journal-{:032x}.json",
        rand::random::<u128>()
    ));
    *state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(journal.clone(), false, None, 10_000, 0).unwrap();
    // The station's operator Abort publisher, as main runs it.
    let publisher = {
        let (stop_state, stop_router) = (state.clone(), router.clone());
        tokio::spawn(crate::manual_abort_intent::service_with_claim(
            state.manual_abort_intent.clone(),
            state.shutdown_subscribe(),
            move |claim| match crate::manual_abort_utc::publish_local_claim(
                &stop_state,
                &stop_router,
                claim,
            ) {
                Ok(true) => {
                    flush_command_tx(&stop_router, "Abort during the Launch wait");
                    true
                }
                _ => false,
            },
        ))
    };
    let pause = crate::gse::nonwaiting_admission_tests::Pause::install(&state);
    let (owned_state, owned_router) = (state.clone(), router.clone());
    let worker = tokio::spawn(async move {
        handle_flight_computer_launch_command(owned_state, owned_router, launch_revision).await;
    });
    pause.prepared.recv_timeout(Duration::from_secs(2)).unwrap();
    let seed = Packet::new(
        crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        100,
        Arc::from([0u8]),
    )
    .unwrap();
    let held = router.clone();
    let holder = std::thread::Builder::new()
        .name("production-sdk-core-holder".into())
        .spawn(move || held.seed_managed_variable(seed))
        .unwrap();
    pause
        .core_entered
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    pause.proceed.send(()).unwrap();
    // The Launch is waiting out the core with nothing admitted.
    pause.busy.recv_timeout(Duration::from_secs(2)).unwrap();
    // The Abort request returns at once: it waits for nothing the Launch holds.
    let epoch = state.manual_abort_intent.request_while_contended();
    assert_eq!(epoch, 1);
    // The Launch is refused at its next attempt, with the core still held
    // (its refusal flush then waits for the core, as before).
    let refused = tokio::time::timeout(Duration::from_secs(2), async {
        while !state.notifications_snapshot().iter().any(|n| {
            n.message
                .contains("Manual Abort invalidated launch admission")
        }) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    pause.release();
    holder.join().unwrap().unwrap();
    assert!(
        refused.is_ok(),
        "the Launch ends at its next attempt: {:?}",
        state.notifications_snapshot()
    );
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("the Launch handler returns")
        .unwrap();
    drop(pause);
    let aborted = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for _ in 0..4 {
                let _ = router.process_all_queues_with_timeout(0);
            }
            if state.local_flight_state_snapshot() == FlightState::Aborted
                && state.abort_indicator_latched()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let notes = state
        .notifications_snapshot()
        .iter()
        .map(|n| n.message.clone())
        .collect::<Vec<_>>();
    assert!(
        aborted.is_ok(),
        "the station ends Aborted: state={:?} notes={notes:?}",
        state.local_flight_state_snapshot()
    );
    assert!(
        !notes
            .iter()
            .any(|n| n.starts_with(crate::gse::LAUNCH_UNDONE_MESSAGE)),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n.contains("Manual Abort invalidated launch admission")
                && n.contains("not undone")),
        "{notes:?}"
    );
    {
        let history = state.launch_history.lock().unwrap();
        assert!(
            history.launch_locked() && history.automatic_actions_inhibited(),
            "the attempt stays recorded"
        );
        assert!(history.undone_launches().is_empty());
    }
    let wires = sent
        .lock()
        .unwrap()
        .iter()
        .filter_map(|w| serialize::unpack_packet(w).ok())
        .collect::<Vec<_>>();
    assert!(
        !wires.iter().any(
            |p| p.data_type() == crate::telemetry_schema::data_type("VALVE_COMMAND")
                && p.payload() == [ValveBoardCommands::Sequence as u8]
        ),
        "no Launch went out"
    );
    if let Some(qualification) = qualification {
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&qualification).unwrap()).unwrap();
        assert_eq!(
            saved["qualification"]["fire_started"], true,
            "the Fire stage stays recorded"
        );
        std::fs::remove_file(qualification).unwrap();
    }
    state.request_shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(2), publisher).await;
    let _ = std::fs::remove_file(&journal);
}
