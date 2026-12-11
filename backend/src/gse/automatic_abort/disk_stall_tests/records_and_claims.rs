// Failed records, claims and clears.

// ---- The record ----

#[tokio::test]
async fn a_failed_record_latches_after_the_abort_is_sent() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_failed_record_latches_after_the_abort_is_sent") {
        return;
    }
    let rig = Rig::new().await;
    // A directory: the save fails at its rename, after the stalled sync.
    let blocked = std::env::temp_dir().join(format!("gse-abort-record-{}", rand::random::<u128>()));
    std::fs::create_dir(&blocked).unwrap();
    rig.state.gse.lock().unwrap().operational.path = Some(blocked.clone());
    let stall = Stall::begin(Site::Qualification);
    rig.send();
    let sent = rig.abort();
    let recording = stall.entered();
    drop(stall);
    sent.unwrap();
    assert!(recording);
    rig.state.gse.abort.settle();
    {
        let rt = rig.state.gse.lock().unwrap();
        assert!(rt.operational.saved.automatic_abort_claimed);
        assert!(rt.operational.persist_error.is_some());
        assert_eq!(
            rt.operational.saved.qualification.fault(),
            Some(Fault::MissingTelemetry)
        );
    }
    assert!(commit_fire_intent(&rig.state).is_err());
    assert!(clear_ground_abort(&rig.state).is_err());
    assert!(
        matches!(rig.claim(), Decision::Unavailable),
        "still latched, sent once"
    );
    std::fs::remove_dir(&blocked).unwrap();
}
/// A save whose snapshot is older than the claim, and one begun after it by
/// someone else: the last record has the claim either way.
#[tokio::test]
async fn no_older_record_overwrites_a_claim() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("no_older_record_overwrites_a_claim") {
        return;
    }
    let rig = Rig::new().await;
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    rig.send();
    // Queued behind the stalled save, like the claim's record: whichever of
    // the two gets the lock first, both write the claim.
    let state = rig.state.clone();
    let later =
        std::thread::spawn(move || state.gse.lock().unwrap().operational.persist().unwrap());
    drop(stall);
    saving.join().unwrap();
    later.join().unwrap();
    rig.state.gse.abort.settle();
    assert_eq!(rig.saved(), [(false, false), (true, false), (true, false)]);
    assert!(rig.on_disk());
}
#[tokio::test]
async fn a_clear_is_written_after_the_claim_it_clears() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_clear_is_written_after_the_claim_it_clears") {
        return;
    }
    let rig = Rig::new().await;
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    rig.send();
    let refused = automatic_abort_clear_refused(&rig.state);
    let state = rig.state.clone();
    let clear =
        crate::runtime_mode::spawn_thread("clear", move || clear_ground_abort(&state)).unwrap();
    drop(stall);
    saving.join().unwrap();
    assert!(refused, "no Clear is reserved before the record is written");
    let first = clear.join().unwrap();
    rig.state.gse.abort.settle();
    undeliverable(&rig.router);
    if first.is_err() {
        assert!(rig.on_disk(), "a refused Clear cleared nothing");
        clear_ground_abort(&rig.state).unwrap();
    }
    let saved = rig.saved();
    let claim = saved
        .iter()
        .position(|record| record.0)
        .expect("the claim was recorded");
    assert!(!saved[0].0 && !saved.last().unwrap().0, "{saved:?}");
    let clear = saved.iter().rposition(|record| record.0).unwrap();
    assert!(
        claim <= clear && saved[clear + 1..].iter().all(|record| !record.0),
        "{saved:?}"
    );
    assert!(!rig.on_disk());
    // The next abort is a new claim, recorded after the Clear.
    rig.send();
    rig.state.gse.abort.settle();
    assert_eq!(rig.saved(), [(true, false)]);
}
fn automatic_abort_clear_refused(state: &AppState) -> bool {
    reserve_abort_clear(state).is_none()
}
/// The ABORT's delivery no longer holds a Clear (its window is over).
fn undeliverable(router: &Router) {
    commands_still_in_delivery(router, &[crate::telemetry_schema::data_type("ABORT")]);
    age_delivery_tracking_for_test(crate::sim_freshness::wall(undeliverable_after()) * 2);
}
/// A Clear being saved: no abort, and the claim stays until it is on disk.
#[tokio::test]
async fn an_abort_during_a_stalled_clear_is_refused_and_the_next_is_not() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_abort_during_a_stalled_clear_is_refused_and_the_next_is_not") {
        return;
    }
    let rig = Rig::new().await;
    rig.send();
    rig.state.gse.abort.settle();
    undeliverable(&rig.router);
    rig.saved();
    let stall = Stall::begin(Site::Qualification);
    let state = rig.state.clone();
    let clear =
        crate::runtime_mode::spawn_thread("clear", move || clear_ground_abort(&state)).unwrap();
    let clearing = stall.entered();
    // Not now; decided again once the Clear is done.
    let refused = matches!(rig.claim(), Decision::Busy);
    let launch_refused = rig.state.gse.abort.admit_launch(true).is_none();
    drop(stall);
    clear.join().unwrap().unwrap();
    assert!(clearing && refused && launch_refused);
    let saved = rig.saved();
    assert!(!saved.last().unwrap().0, "{saved:?}");
    rig.state.set_abort_indicator_latched(false);
    rig.send();
    rig.state.gse.abort.settle();
    assert!(rig.on_disk());
}
/// A power cut between the ABORT and its record: the station restores as it
/// was last saved, without the claim.
#[tokio::test]
async fn a_record_that_was_never_written_restores_the_earlier_one() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_record_that_was_never_written_restores_the_earlier_one") {
        return;
    }
    let rig = Rig::new().await;
    let stall = Stall::begin(Site::Qualification);
    rig.send();
    let recording = stall.entered();
    let restored = operational::Saved::load(&rig.path);
    drop(stall);
    assert!(recording);
    let restored = restored.unwrap();
    assert!(!restored.automatic_abort_claimed);
    assert_eq!(
        restored.qualification.stage(),
        gse_sequence::qualification::MissionStage::Armed
    );
    rig.state.gse.abort.settle();
}
// ---- Against a Launch ----

#[tokio::test]
async fn a_claim_before_fire_refuses_it_with_the_record_stalled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_claim_before_fire_refuses_it_with_the_record_stalled") {
        return;
    }
    let rig = Rig::new().await;
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    rig.send();
    let sent = rig.abort();
    let fire = rig.fire();
    drop(stall);
    saving.join().unwrap();
    sent.unwrap();
    assert!(fire.join().unwrap().is_err());
    rig.state.gse.abort.settle();
    assert!(
        rig.saved().iter().all(|record| !record.1),
        "Fire was never written"
    );
    assert!(
        !rig.state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    );
}
/// Fire admitted and being saved. `outcome`: how its save ends.
async fn fire_first(site: Site, fails: bool) {
    let rig = Rig::new().await;
    let root = std::env::temp_dir().join(format!("gse-fire-first-{}", rand::random::<u128>()));
    std::fs::create_dir(&root).unwrap();
    if fails {
        rig.state.gse.lock().unwrap().operational.path = Some(root.clone());
    }
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    *rig.state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(root.join("launch-clock.json"), false, None, now, 0)
            .unwrap();
    rig.offline(crate::types::Board::ActuatorBoard);
    // Proofs are fresh for a moment only.
    qualified_launch_proofs_for_test(&rig.state);
    let stall = Stall::begin(site);
    let fire = rig.fire();
    let saving = stall.entered();
    let undecided = matches!(rig.claim(), Decision::LaunchSaving)
        && matches!(
            decide_liveness_abort(&rig.state, crate::runtime_mode::token()),
            Decision::LaunchSaving
        )
        && !automatic_abort_allowed(&rig.state)
        && accept_observed_abort(&rig.state, true, automatic_generation(&rig.state)).is_none();
    // Overpressure judges nothing meanwhile.
    let pending = overpressure_undecided(&rig.state);
    let latched = rig.state.abort_indicator_latched();
    let stalled = !fire.is_finished();
    drop(stall);
    let fire = fire.join().unwrap();
    assert!(saving && stalled, "Fire is being saved: {fire:?}");
    assert!(
        undecided && pending && !latched,
        "an admitted Fire is not overtaken"
    );
    assert_eq!(rig.aborts_so_far(), 0);
    if fails {
        fire.unwrap_err();
        // It was not a Launch: the abort is decided again, and goes.
        rig.send();
        assert!(rig.abort().is_ok());
        rig.state.gse.abort.settle();
    } else {
        fire.unwrap();
        assert!(matches!(rig.claim(), Decision::Unavailable));
        assert!(matches!(
            decide_liveness_abort(&rig.state, crate::runtime_mode::token()),
            Decision::Unavailable
        ));
        assert_eq!(
            accept_observed_abort(&rig.state, true, automatic_generation(&rig.state)),
            Some(false)
        );
        assert!(!rig.state.abort_indicator_latched());
        assert_eq!(
            rig.aborts_so_far(),
            0,
            "no automatic abort after a committed Fire"
        );
        assert!(rig.saved().iter().all(|record| !record.0));
    }
    std::fs::remove_dir_all(&root).unwrap();
}
fn overpressure_undecided(state: &Arc<AppState>) -> bool {
    // Evaluating settles nothing (and takes no lock Fire holds).
    overpressure::evaluate(state);
    state.gse.overpressure.lock().latch.is_none()
}
#[tokio::test]
async fn fire_being_saved_wins_over_an_abort() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("fire_being_saved_wins_over_an_abort") {
        return;
    }
    fire_first(Site::Qualification, false).await;
}
#[tokio::test]
async fn fire_saving_the_launch_journal_wins_over_an_abort() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("fire_saving_the_launch_journal_wins_over_an_abort") {
        return;
    }
    fire_first(Site::Journal, false).await;
}
#[tokio::test]
async fn an_abort_goes_once_the_fire_it_waited_for_was_not_saved() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_abort_goes_once_the_fire_it_waited_for_was_not_saved") {
        return;
    }
    fire_first(Site::Qualification, true).await;
}
/// The safety task itself, with a board offline since before Fire: it asks
/// during the save and after it, and sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_safety_task_sends_nothing_around_a_committed_fire() {
    crate::mode_suite!(Normal, Testing);
    if elsewhere("the_safety_task_sends_nothing_around_a_committed_fire") {
        return;
    }
    let rig = Rig::new().await;
    qualified_launch_proofs_for_test(&rig.state);
    let stall = Stall::begin(Site::Qualification);
    let fire = rig.fire();
    let saving = tokio::task::block_in_place(|| stall.entered());
    rig.offline(crate::types::Board::ActuatorBoard);
    let (stop, shutdown) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(crate::safety_task::safety_task(
        rig.state.clone(),
        rig.router.clone(),
        shutdown,
    ));
    let asked = |more: usize| {
        let target = rig.state.gse.abort_watch_cycles_for_test() + more;
        tokio::task::block_in_place(|| {
            let deadline = Instant::now() + WAIT;
            while rig.state.gse.abort_watch_cycles_for_test() < target && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    };
    asked(2);
    drop(stall);
    fire.join().unwrap().unwrap();
    asked(2);
    let _ = stop.send(());
    tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    assert!(saving);
    assert_eq!(rig.aborts_so_far(), 0);
    assert!(!rig.state.abort_indicator_latched());
}
/// A HITL Launch saves the journal only.
#[tokio::test]
async fn a_hitl_launch_being_saved_wins_over_an_abort() {
    crate::mode_suite!(Hitl);
    if elsewhere("a_hitl_launch_being_saved_wins_over_an_abort") {
        return;
    }
    let rig = Rig::new().await;
    let root = std::env::temp_dir().join(format!("gse-hitl-first-{}", rand::random::<u128>()));
    std::fs::create_dir(&root).unwrap();
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    *rig.state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(root.join("launch-clock.json"), false, None, now, 0)
            .unwrap();
    qualified_launch_proofs_for_test(&rig.state);
    let stall = Stall::begin(Site::Journal);
    let state = rig.state.clone();
    let launch = crate::runtime_mode::spawn_thread("launch", move || {
        inhibit_automatic_actions_for_launch(&state).map(drop)
    })
    .unwrap();
    let saving = stall.entered();
    let undecided = matches!(rig.claim(), Decision::LaunchSaving);
    drop(stall);
    let launch = launch.join().unwrap();
    assert!(saving, "{launch:?}");
    launch.unwrap();
    assert!(undecided && matches!(rig.claim(), Decision::Unavailable));
    std::fs::remove_dir_all(&root).unwrap();
}
/// How long a Fire takes with nothing in its way.
async fn fire_alone() -> Duration {
    let rig = Rig::new().await;
    let started = Instant::now();
    commit_fire_intent(&rig.state).unwrap();
    started.elapsed()
}
/// The other side of round `round` of 40 starts anywhere within a Fire.
fn spread(round: u32, alone: Duration) {
    let until = Instant::now() + alone * round / 40;
    while Instant::now() < until {
        std::hint::spin_loop();
    }
}
/// Both at once, many times: never both, and one of them always.
#[tokio::test]
async fn a_claim_and_a_fire_at_once_are_one_or_the_other() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_claim_and_a_fire_at_once_are_one_or_the_other") {
        return;
    }
    let alone = fire_alone().await;
    let (mut fires, mut aborts) = (0, 0);
    for round in 0..40 {
        let rig = Rig::new().await;
        let go = Arc::new(std::sync::Barrier::new(2));
        let (state, start) = (rig.state.clone(), go.clone());
        let fire = crate::runtime_mode::spawn_thread("fire", move || {
            start.wait();
            commit_fire_intent(&state).is_ok()
        })
        .unwrap();
        go.wait();
        spread(round, alone);
        let claimed = loop {
            match rig.claim() {
                Decision::Claimed(claim) => break Some(claim),
                Decision::LaunchSaving | Decision::Busy => {
                    std::thread::sleep(Duration::from_micros(100))
                }
                Decision::Unavailable | Decision::Startup(_) => break None,
            }
        };
        let fired = fire.join().unwrap();
        assert_ne!(claimed.is_some(), fired, "round {round}");
        drop(claimed);
        rig.state.gse.abort.settle();
        let saved = operational::Saved::load(&rig.path).unwrap();
        let on_disk =
            saved.qualification.stage() == gse_sequence::qualification::MissionStage::Fire;
        assert_eq!(
            (saved.automatic_abort_claimed, on_disk),
            (!fired, fired),
            "round {round}"
        );
        if fired { fires += 1 } else { aborts += 1 }
    }
    eprintln!("claims {aborts} fires {fires}");
}
/// Tank overpressure latches without the GSE lock: it refuses a Fire, or the
/// Fire is admitted first and nothing is commanded. Never both.
#[tokio::test]
async fn an_overpressure_and_a_fire_at_once_never_both_command() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_overpressure_and_a_fire_at_once_never_both_command") {
        return;
    }
    let alone = fire_alone().await;
    let (mut fires, mut reliefs) = (0, 0);
    for round in 0..40 {
        let rig = Rig::new().await;
        let reading = |step: u64| {
            let mut rt = rig.state.gse.lock().unwrap();
            let now = rt.test_now_ms.take().unwrap_or_else(|| rt.now()) + step;
            rt.test_now_ms = Some(now);
            rt.valve_pressure = Some(Sample {
                value: 860.0,
                at_ms: now,
            });
        };
        for _ in 0..13 {
            reading(20);
            overpressure::evaluate(&rig.state);
        }
        // This one trips.
        reading(20);
        assert!(!rig.state.gse.overpressure.latched());
        let go = Arc::new(std::sync::Barrier::new(2));
        let (state, start) = (rig.state.clone(), go.clone());
        let fire = crate::runtime_mode::spawn_thread("fire", move || {
            start.wait();
            commit_fire_intent(&state).is_ok()
        })
        .unwrap();
        go.wait();
        spread(round, alone);
        overpressure::evaluate(&rig.state);
        let fired = fire.join().unwrap();
        overpressure::evaluate(&rig.state);
        let relief = rig.state.gse.overpressure.owns_valves();
        assert_ne!(fired, relief, "round {round}");
        drain(&rig.router);
        assert_eq!(
            rig.sent.lock().unwrap().is_empty(),
            fired,
            "round {round}: {:?}",
            rig.sent.lock().unwrap()
        );
        if fired { fires += 1 } else { reliefs += 1 }
    }
    eprintln!("reliefs {reliefs} fires {fires}");
}
/// The three places a Launch and an automatic action can meet without a lock
/// in common, each with the other one arriving exactly there.
fn trip_reading(rig: &Rig) {
    let reading = |step: u64| {
        let mut rt = rig.state.gse.lock().unwrap();
        let now = rt.test_now_ms.take().unwrap_or_else(|| rt.now()) + step;
        rt.test_now_ms = Some(now);
        rt.valve_pressure = Some(Sample {
            value: 860.0,
            at_ms: now,
        });
    };
    for _ in 0..13 {
        reading(20);
        overpressure::evaluate(&rig.state);
    }
    // The next evaluation trips.
    reading(20);
}
#[tokio::test]
async fn an_overpressure_latched_after_fires_checks_refuses_it() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_overpressure_latched_after_fires_checks_refuses_it") {
        return;
    }
    let rig = Rig::new().await;
    trip_reading(&rig);
    let state = rig.state.clone();
    between::at(between::Point::FireAdmitted, move || {
        assert_eq!(overpressure::act_for_test(&state), 1)
    });
    assert!(
        commit_fire_intent(&rig.state)
            .unwrap_err()
            .contains("overpressure")
    );
    assert!(
        rig.saved().iter().all(|record| !record.1),
        "Fire was never written"
    );
    overpressure::evaluate(&rig.state);
    assert!(rig.state.gse.overpressure.owns_valves());
}
#[tokio::test]
async fn a_fire_admitted_while_overpressure_decides_is_not_overridden() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_fire_admitted_while_overpressure_decides_is_not_overridden") {
        return;
    }
    let rig = Rig::new().await;
    trip_reading(&rig);
    let state = rig.state.clone();
    let fired = Arc::new(Mutex::new(None));
    let result = fired.clone();
    between::at(between::Point::OverpressureDecided, move || {
        *result.lock().unwrap() = Some(commit_fire_intent(&state).map(drop));
    });
    overpressure::evaluate(&rig.state);
    fired.lock().unwrap().take().unwrap().unwrap();
    drain(&rig.router);
    assert!(
        rig.sent.lock().unwrap().is_empty(),
        "nothing commanded after Fire: {:?}",
        rig.sent.lock().unwrap()
    );
    let latch = rig
        .state
        .gse
        .overpressure
        .lock()
        .latch
        .clone()
        .expect("alarmed");
    assert!(!latch.relief_commanded);
}
#[tokio::test]
async fn a_launch_admitted_while_an_abort_is_claimed_is_noticed() {
    crate::mode_suite!(Hitl);
    if elsewhere("a_launch_admitted_while_an_abort_is_claimed_is_noticed") {
        return;
    }
    let rig = Rig::new().await;
    qualified_launch_proofs_for_test(&rig.state);
    let state = rig.state.clone();
    between::at(between::Point::ClaimTaken, move || {
        inhibit_automatic_actions_for_launch(&state).unwrap();
    });
    assert!(
        matches!(rig.claim(), Decision::Unavailable),
        "the claim is decided again, after the Launch"
    );
    assert_eq!(rig.aborts_so_far(), 0);
}
