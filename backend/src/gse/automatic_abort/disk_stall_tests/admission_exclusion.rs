// Observed Aborts against launches, admission and mode changes.

/// An observed automatic abort is accepted before a Launch is admitted, and
/// then refuses it, or not until the Launch is decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observed_abort_refuses_a_launch_it_precedes() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_observed_abort_refuses_a_launch_it_precedes") {
        return;
    }
    let rig = Rig::new().await;
    assert_eq!(
        accept_observed_abort(&rig.state, true, automatic_generation(&rig.state)),
        Some(true)
    );
    assert!(commit_fire_intent(&rig.state).is_err());
    assert!(
        rig.saved().is_empty(),
        "refused before anything was written"
    );
    assert!(
        launch_abort_latched(&rig.state).is_err(),
        "checked again once admitted"
    );
    let hold = rig.state.gse.abort.admit_launch(true).unwrap();
    rig.state.set_abort_indicator_latched(false);
    let (observer, drain) = crate::deferred_abort::spawn(rig.state.clone());
    crate::deferred_abort::observe(
        &rig.state,
        &board_abort("AB"),
        automatic_generation(&rig.state),
    );
    assert_eq!(
        accept_observed_abort(&rig.state, true, automatic_generation(&rig.state)),
        None
    );
    // The worker has it, and is told to wait for the Launch.
    let taken = |n| {
        rig.state
            .deferred_abort
            .claimed
            .load(std::sync::atomic::Ordering::Acquire)
            >= n
    };
    assert!(until(|| taken(1)).await);
    // A manual one is not held behind it.
    let manual = sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("ABORT"),
        &[crate::telemetry_schema::endpoint("ABORT")],
        "GS",
        crate::telemetry_task::get_current_timestamp_ms(),
        Arc::from(&b"Manual Abort"[..]),
    )
    .unwrap();
    crate::deferred_abort::observe(&rig.state, &manual, automatic_generation(&rig.state));
    assert!(
        until(|| !rig.state.deferred_abort.manual_pending()).await,
        "manual observed during the save"
    );
    assert!(rig.state.abort_indicator_latched());
    drop(hold);
    let _ = drain.send(());
    assert!(tokio::time::timeout(WAIT, observer).await.is_ok());
}
// ---- Admission and mode changes ----

/// Recovery closes admission under the dispatch gate; an automatic abort is
/// counted without it. One of them always sees the other.
#[tokio::test]
async fn a_closed_admission_and_an_uncounted_abort_never_meet() {
    let state = crate::state::tests::test_app_state().await;
    use std::sync::atomic::Ordering;
    for round in 0..3_000_u64 {
        let go = Arc::new(std::sync::Barrier::new(2));
        let (closing, start) = (state.clone(), go.clone());
        let close = std::thread::spawn(move || {
            start.wait();
            reset_generation::close_operator_admission(
                &closing,
                automatic_generation(&closing),
                77,
            )
            .unwrap();
            closing.operator_dispatch_inflight.load(Ordering::Acquire)
        });
        go.wait();
        let claim = claim_abort_dispatch(&state, automatic_generation(&state));
        let counted = close.join().unwrap();
        assert!(
            claim.is_none() || counted == 1,
            "round {round}: admitted and not counted"
        );
        drop(claim);
        assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
        state.operator_admission_barrier.store(0, Ordering::Release);
    }
    state
        .operator_admission_barrier
        .store(77, Ordering::Release);
    assert!(matches!(
        decide_automatic_abort(&state, automatic_generation(&state)),
        Decision::Unavailable
    ));
}
#[tokio::test]
async fn a_mode_change_and_an_abort_exclude_each_other() {
    crate::mode_suite!(Normal, Testing);
    if elsewhere("a_mode_change_and_an_abort_exclude_each_other") {
        return;
    }
    let rig = Rig::new().await;
    let token = crate::runtime_mode::token();
    let hold = hold_for_mode_switch(&rig.state).unwrap();
    assert!(
        matches!(rig.claim(), Decision::LaunchSaving),
        "decided again after the change"
    );
    drop(hold);
    {
        let _other =
            crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::TestFire);
        assert!(
            matches!(
                decide_liveness_abort(&rig.state, token),
                Decision::Unavailable
            ),
            "its mode is over"
        );
    }
    let stall = Stall::begin(Site::Qualification);
    rig.send();
    let recording = stall.entered();
    let refused = hold_for_mode_switch(&rig.state).is_err();
    drop(stall);
    assert!(
        recording && refused,
        "not while the record is being written"
    );
    rig.state.gse.abort.settle();
    assert_eq!(mode_switch_block_reason(&rig.state), None);
}
// ---- Found in review: intents held across a Launch save; one source of readings ----
#[tokio::test]
async fn a_queued_automatic_intent_passes_undecided_while_fire_is_saved() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_queued_automatic_intent_passes_undecided_while_fire_is_saved") {
        return;
    }
    let rig = Rig::new().await;
    let root = std::env::temp_dir().join(format!("gse-review-{}", rand::random::<u128>()));
    std::fs::create_dir(&root).unwrap();
    // The Fire's qualification save will fail.
    rig.state.gse.lock().unwrap().operational.path = Some(root.clone());
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    *rig.state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(root.join("launch-clock.json"), false, None, now, 0)
            .unwrap();
    qualified_launch_proofs_for_test(&rig.state);
    let generation = automatic_generation(&rig.state);
    let stall = Stall::begin(Site::Qualification);
    let fire = rig.fire();
    assert!(stall.entered());
    // The telemetry worker's dispatch filter, as a queued zero-failure abort
    // reaches it during the save.
    let during = crate::telemetry_task::command_at_dispatch(
        &rig.state,
        crate::types::TelemetryCommand::AutomaticAbort { generation },
    );
    let during_close = crate::telemetry_task::command_at_dispatch(
        &rig.state,
        crate::types::TelemetryCommand::AutomaticNitrousClose { generation },
    );
    drop(stall);
    let fire = fire.join().unwrap();
    assert!(fire.is_err(), "the Fire save failed: {fire:?}");
    let after = crate::telemetry_task::command_at_dispatch(
        &rig.state,
        crate::types::TelemetryCommand::AutomaticAbort { generation },
    );
    std::fs::remove_dir_all(&root).unwrap();
    assert!(
        after.is_some(),
        "after the failed Fire the abort is allowed"
    );
    assert!(
        during.is_some() && during_close.is_some(),
        "an automatic intent consumed during the Fire save was discarded: {during:?} {during_close:?}"
    );
}
// ---- Review: fresh watch readings mixed with a lagging runtime sample ----
fn boot_clock_tank_pressure(psi: f32, boot_ms: u64) -> sedsnet::packet::Packet {
    sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("OX_TANK_PRESSURE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "VB",
        boot_ms,
        Arc::from(psi.to_le_bytes().to_vec().into_boxed_slice()),
    )
    .unwrap()
}
async fn mixed_readings(stale: Option<f32>) -> (bool, bool) {
    let rig = Rig::new().await;
    overpressure::watch::spawn(rig.state.clone()).unwrap();
    let start = Instant::now();
    let mut boot = 100_000u64;
    while start.elapsed() < Duration::from_millis(1_200) {
        boot += 20;
        overpressure::watch::receive(&rig.state, &boot_clock_tank_pressure(900.0, boot));
        std::thread::sleep(Duration::from_millis(10));
        if let Some(stale) = stale {
            // The telemetry worker replaying its backlog after the GSE lock
            // was released: an older reading, stamped at processing time.
            {
                let mut rt = rig.state.gse.lock().unwrap();
                let now = rt.now();
                rt.valve_pressure = Some(Sample {
                    value: stale,
                    at_ms: now,
                });
            }
            overpressure::evaluate(&rig.state);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let monitor = rig.state.gse.overpressure.lock().clone();
    rig.state.request_shutdown();
    (monitor.latch.is_some(), monitor.sensor_fault.is_some())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lagging_runtime_sample_never_masks_fresh_overpressure() {
    crate::mode_suite!(Normal);
    if elsewhere("a_lagging_runtime_sample_never_masks_fresh_overpressure") {
        return;
    }
    let alone = mixed_readings(None).await;
    let mixed = mixed_readings(Some(600.0)).await;
    assert_eq!(
        alone,
        (true, false),
        "900 psi for 1.2 s trips relief from the watch alone"
    );
    assert_eq!(
        mixed,
        (true, false),
        "a lagging runtime sample neither masks the trip nor raises a sensor fault"
    );
}
/// A queued automatic Abort and a fill auto-close, consumed by the telemetry
/// worker while a Fire is being saved that then fails: both go afterwards.
async fn queued_intent_waits_for_a_failed_fire(
    intent: fn(u64) -> TelemetryCommand,
    expect: (&'static str, u8),
) {
    let mut rig = Rig::new().await;
    let root = std::env::temp_dir().join(format!("gse-held-intent-{}", rand::random::<u128>()));
    std::fs::create_dir(&root).unwrap();
    rig.state.gse.lock().unwrap().operational.path = Some(root.clone());
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    *rig.state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(root.join("launch-clock.json"), false, None, now, 0)
            .unwrap();
    qualified_launch_proofs_for_test(&rig.state);
    let stall = Stall::begin(Site::Qualification);
    let fire = rig.fire();
    assert!(tokio::task::block_in_place(|| stall.entered()));
    let (commands, receiver) = tokio::sync::mpsc::channel(4);
    let (_db_tx, db_rx) = tokio::sync::mpsc::channel(8);
    commands
        .try_send(intent(automatic_generation(&rig.state)))
        .unwrap();
    let worker = tokio::spawn(crate::telemetry_task::telemetry_task(
        rig.state.clone(),
        rig.router.clone(),
        vec![],
        receiver,
        db_rx,
        rig.state.shutdown_subscribe(),
    ));
    // The worker has it before the save ends.
    let taken = until(|| commands.capacity() == commands.max_capacity()).await;
    let early = rig.sent.lock().unwrap().clone();
    drop(stall);
    let fire = tokio::task::block_in_place(|| fire.join().unwrap());
    let sent = until(|| {
        rig.sent
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, byte)| kind == expect.0 && *byte == expect.1)
    })
    .await;
    rig.state.request_shutdown();
    tokio::time::timeout(WAIT, worker).await.unwrap().unwrap();
    rig.state.gse.abort.settle();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(taken && fire.is_err(), "{fire:?}");
    assert!(
        early
            .iter()
            .all(|(kind, byte)| kind != expect.0 || *byte != expect.1),
        "decided before the save ended"
    );
    assert!(
        sent,
        "{expect:?} held and sent once the Fire failed: {:?}",
        rig.sent.lock().unwrap()
    );
    rig.wire = channel().1;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_automatic_abort_waits_for_a_fire_save_and_goes_when_it_fails() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_queued_automatic_abort_waits_for_a_fire_save_and_goes_when_it_fails") {
        return;
    }
    queued_intent_waits_for_a_failed_fire(
        |generation| TelemetryCommand::AutomaticAbort { generation },
        ("ABORT", b'S'),
    )
    .await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fill_auto_close_waits_for_a_fire_save_and_goes_when_it_fails() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_fill_auto_close_waits_for_a_fire_save_and_goes_when_it_fails") {
        return;
    }
    queued_intent_waits_for_a_failed_fire(
        |generation| TelemetryCommand::AutomaticNitrousClose { generation },
        ("ACTUATOR_COMMAND", 13),
    )
    .await;
}
/// A fill auto-close during a mode change's reset is held, not dropped.
#[tokio::test]
async fn a_fill_auto_close_waits_out_a_mode_change() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_fill_auto_close_waits_out_a_mode_change") {
        return;
    }
    let rig = Rig::new().await;
    let hold = hold_for_mode_switch(&rig.state).unwrap();
    let generation = automatic_generation(&rig.state);
    assert!(
        crate::telemetry_task::command_at_dispatch(
            &rig.state,
            TelemetryCommand::AutomaticNitrogenClose { generation }
        )
        .is_some(),
        "passes undecided"
    );
    let (state, router) = (rig.state.clone(), rig.router.clone());
    let close = crate::runtime_mode::spawn_thread("close", move || {
        queue_automatic_supply_close(
            &state,
            &router,
            crate::rocket_commands::ActuatorBoardCommands::NitrogenClose as u8,
            generation,
        )
    })
    .unwrap();
    // It is waiting for the change, not refused by it.
    let deadline = Instant::now() + WAIT;
    while SUPPLY_CLOSE_WAITS.load(std::sync::atomic::Ordering::Acquire) == 0
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    let waited = SUPPLY_CLOSE_WAITS.load(std::sync::atomic::Ordering::Acquire) > 0;
    let early = rig.sent.lock().unwrap().is_empty();
    drop(hold);
    let sent = close.join().unwrap().unwrap();
    assert!(waited && early, "held while the change runs");
    assert!(sent, "sent once the change is done");
}
/// A mode change keeps automatic aborts undecided until the saved claim is
/// restored: an abort latched on disk is not raised twice meanwhile.
#[tokio::test]
async fn a_mode_change_restores_the_claim_before_any_abort_is_decided() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_mode_change_restores_the_claim_before_any_abort_is_decided") {
        return;
    }
    let rig = Rig::new().await;
    let saved = std::path::PathBuf::from(std::env::var_os("GS_GSE_QUALIFICATION").unwrap());
    rig.state.gse.lock().unwrap().operational.path = Some(saved.clone());
    rig.send();
    rig.state.gse.abort.settle();
    rig.state.set_abort_indicator_latched(false);
    assert!(
        operational::Saved::load(&saved)
            .unwrap()
            .automatic_abort_claimed
    );
    let stall = Stall::begin(Site::Qualification);
    let hold = hold_for_mode_switch(&rig.state).unwrap();
    let state = rig.state.clone();
    let reset = crate::runtime_mode::spawn_thread("reset", move || {
        mode_switch::reset_for_mode_switch(&state, hold)
    })
    .unwrap();
    // The restore saves the record again, and is held there.
    let restoring = stall.entered();
    let during = rig.claim();
    drop(stall);
    reset.join().unwrap();
    assert!(restoring);
    assert!(
        matches!(during, Decision::LaunchSaving),
        "undecided until restored"
    );
    assert!(
        matches!(rig.claim(), Decision::Unavailable),
        "the restored claim refuses it"
    );
    assert_eq!(rig.aborts_so_far(), 1, "raised once");
    let _ = std::fs::remove_file(saved);
}
/// The overpressure Abort, due while a Clear is being saved, is owed and sent
/// once the Clear is done; the main valve is never opened again.
#[tokio::test]
async fn an_overpressure_abort_due_during_a_clear_is_sent_after_it() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_overpressure_abort_due_during_a_clear_is_sent_after_it") {
        return;
    }
    let rig = Rig::new().await;
    let reading = |step: u64, psi: f32| {
        let mut rt = rig.state.gse.lock().unwrap();
        let now = rt.test_now_ms.take().unwrap_or_else(|| rt.now()) + step;
        rt.test_now_ms = Some(now);
        rt.valve_pressure = Some(Sample {
            value: psi,
            at_ms: now,
        });
    };
    for _ in 0..14 {
        reading(20, 960.0);
        overpressure::evaluate(&rig.state);
    }
    assert!(matches!(
        rig.state
            .gse
            .overpressure
            .lock()
            .latch
            .as_ref()
            .unwrap()
            .abort,
        overpressure::AbortStage::PilotOpen { .. }
    ));
    let clearing = reserve_abort_clear(&rig.state).unwrap();
    reading(3_000, 400.0);
    overpressure::evaluate(&rig.state);
    let owed = rig
        .state
        .gse
        .overpressure
        .lock()
        .latch
        .as_ref()
        .unwrap()
        .abort;
    assert_eq!(rig.aborts_so_far(), 0);
    overpressure::reassert_for_test(&rig.state);
    drop(clearing);
    reading(20, 400.0);
    overpressure::evaluate(&rig.state);
    rig.state.gse.abort.settle();
    assert_eq!(owed, overpressure::AbortStage::AbortOwed);
    assert_eq!(
        rig.aborts_so_far(),
        1,
        "sent once the Clear was done: {:?}",
        rig.sent.lock().unwrap()
    );
    let pilot_opens = rig
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter(|(kind, byte)| kind == "VALVE_COMMAND" && *byte == 0)
        .count();
    assert_eq!(
        pilot_opens,
        1,
        "the main valve opened once: {:?}",
        rig.sent.lock().unwrap()
    );
}
/// A relief reasserted after its main-valve window never reopens the valve.
#[tokio::test]
async fn a_late_reassertion_never_reopens_the_main_valve() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_late_reassertion_never_reopens_the_main_valve") {
        return;
    }
    let rig = Rig::new().await;
    let now = rig.state.gse.lock().unwrap().now();
    set_overpressure_latch_for_test(
        &rig.state,
        Some(overpressure::Latch {
            peak_psi: 960.0,
            threshold_psi: 850.0,
            at_ms: now,
            message: "test".into(),
            relief_commanded: true,
            abort: overpressure::AbortStage::PilotOpen {
                until_ms: now.saturating_sub(1),
            },
            ab_abort_sent: true,
        }),
    );
    overpressure::reassert_for_test(&rig.state);
    drain(&rig.router);
    let sent = rig.sent.lock().unwrap().clone();
    assert!(
        sent.iter()
            .any(|(kind, byte)| kind == "VALVE_COMMAND" && *byte == 2),
        "relief reasserted: {sent:?}"
    );
    assert!(
        !sent
            .iter()
            .any(|(kind, byte)| kind == "VALVE_COMMAND" && *byte == 0),
        "main valve reopened: {sent:?}"
    );
}
/// No recorder thread can be started: the abort is sent and its record waits
/// (latched, in flight) instead of being written by the sending thread under
/// a held runtime.
#[tokio::test]
async fn an_abort_whose_recorder_cannot_start_is_sent_and_recorded_later() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_abort_whose_recorder_cannot_start_is_sent_and_recorded_later") {
        return;
    }
    let rig = Rig::new().await;
    rig.state.gse.abort.refuse_recorder_starts(1);
    let (held, release) = (
        Arc::new(std::sync::Barrier::new(2)),
        Arc::new(std::sync::Barrier::new(2)),
    );
    let holder = {
        let (state, held, release) = (rig.state.clone(), held.clone(), release.clone());
        std::thread::spawn(move || {
            let _rt = state.gse.lock().unwrap();
            held.wait();
            release.wait();
        })
    };
    held.wait();
    let (done, returned) = channel();
    let sender = {
        let (state, router) = (rig.state.clone(), rig.router.clone());
        crate::runtime_mode::spawn_thread("send", move || {
            let Decision::Claimed(claim) =
                decide_automatic_abort(&state, automatic_generation(&state))
            else {
                panic!("eligible")
            };
            let cause = crate::abort_retirement::AbortCause::Unknown("test".into());
            send_claimed(&state, &router, &claim, "test", cause).unwrap();
            drop(claim);
            done.send(()).unwrap();
        })
        .unwrap()
    };
    let in_time = returned.recv_timeout(WAIT).is_ok();
    let waiting =
        rig.state.gse.abort.in_flight() && rig.state.gse.abort.admit_launch(true).is_none();
    release.wait();
    holder.join().unwrap();
    sender.join().unwrap();
    assert!(
        in_time,
        "the sending thread wrote the record itself, waiting for the held runtime"
    );
    assert!(waiting, "latched and in flight while the record waits");
    assert!(!rig.on_disk());
    rig.state.gse.abort.start();
    rig.state.gse.abort.settle();
    assert!(rig.on_disk());
}
/// A settlement that fails costs no later one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_overpressure_settlement_costs_no_later_one() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_failed_overpressure_settlement_costs_no_later_one") {
        return;
    }
    let rig = Rig::new().await;
    rig.state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .overpressure_pilot_ms = 500;
    overpressure::watch::spawn(rig.state.clone()).unwrap();
    overpressure::watch::PANIC_NEXT_SETTLE.store(true, std::sync::atomic::Ordering::Release);
    let settled = || overpressure::watch::SETTLED.load(std::sync::atomic::Ordering::Acquire);
    let feeding = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let feeder = {
        let (state, feeding) = (rig.state.clone(), feeding.clone());
        std::thread::spawn(move || {
            while feeding.load(std::sync::atomic::Ordering::Acquire) {
                overpressure::watch::receive(&state, &tank_pressure(960.0));
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let sent = tokio::task::block_in_place(|| rig.abort());
    feeding.store(false, std::sync::atomic::Ordering::Release);
    feeder.join().unwrap();
    sent.unwrap();
    // The relief's settlement failed; the window and Abort steps are settled.
    let later = until(|| settled() >= 2).await;
    let panicked =
        !overpressure::watch::PANIC_NEXT_SETTLE.load(std::sync::atomic::Ordering::Acquire);
    rig.state.request_shutdown();
    assert!(panicked && later, "settled {}", settled());
}
/// One pass over the router's queues. The station's own router worker drains
/// the same queues, and a contended ingress queue answers "rx queue busy":
/// pass again until it is free (nothing was taken from it).
fn drain(router: &Router) {
    let until = Instant::now() + WAIT;
    loop {
        match router.process_all_queues_with_timeout(0) {
            Err(sedsnet::TelemetryError::Io("rx queue busy")) if Instant::now() < until => {
                std::thread::yield_now()
            }
            result => break result.unwrap(),
        }
    }
}
/// The launch lock is for commands by hand: a fill auto-close the telemetry
/// worker takes while valves by hand are locked for a launch still goes out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fill_auto_close_goes_out_while_valves_by_hand_are_locked_for_launch() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_fill_auto_close_goes_out_while_valves_by_hand_are_locked_for_launch") {
        return;
    }
    let mut rig = Rig::new().await;
    crate::launch_lock::sent(&rig.state);
    let locked = crate::launch_lock::active(&rig.state)
        && !rig.state.is_command_allowed(&TelemetryCommand::NitrousClose);
    let (commands, receiver) = tokio::sync::mpsc::channel(4);
    let (_db_tx, db_rx) = tokio::sync::mpsc::channel(8);
    commands
        .try_send(TelemetryCommand::AutomaticNitrousClose {
            generation: automatic_generation(&rig.state),
        })
        .unwrap();
    let worker = tokio::spawn(crate::telemetry_task::telemetry_task(
        rig.state.clone(),
        rig.router.clone(),
        vec![],
        receiver,
        db_rx,
        rig.state.shutdown_subscribe(),
    ));
    let sent = until(|| {
        rig.sent
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, byte)| kind == "ACTUATOR_COMMAND" && *byte == 13)
    })
    .await;
    let still_locked = crate::launch_lock::active(&rig.state);
    rig.state.request_shutdown();
    tokio::time::timeout(WAIT, worker).await.unwrap().unwrap();
    assert!(locked, "locked for the launch when the close was queued");
    assert!(sent, "the station's own close went out: {:?}", rig.sent.lock().unwrap());
    assert!(still_locked, "and the lock for commands by hand stays");
    rig.wire = channel().1;
}
