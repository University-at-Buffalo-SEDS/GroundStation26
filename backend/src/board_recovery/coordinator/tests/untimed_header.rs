// A20: the header stamp of an untimed manual ABORT. The boards key it and
// retire a copy stamped below the floor of the Reset they completed (the
// header stamp of that Reset's RECOVER). Only this station's own completed
// recovery cohort, with its live proof (fresh QUERY rows from AB, VB and FC
// naming this station as issuer, same boots), shows which floor the boards
// hold; without it the header stays 0 and every board acts in full.

/// A station router with time sync on network UTC `ms` in `epoch`, its
/// local clock driven by `clock`.
fn untimed_timesync_router(
    epoch: u16,
    ms: i64,
    clock: &Arc<std::sync::atomic::AtomicU64>,
) -> Arc<Router> {
    let input = clock.clone();
    let router = Arc::new(Router::new_with_clock(
        RouterConfig::new([])
            .with_sender("GS")
            .with_timesync(sedsnet::timesync::TimeSyncConfig {
                role: sedsnet::timesync::TimeSyncRole::Source,
                priority: 50,
                ..Default::default()
            }),
        Box::new(move || input.load(Ordering::SeqCst)),
    ));
    router.raise_network_time_epoch(epoch);
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            ms as u64,
        ))
        .unwrap();
    assert_eq!(router.network_time_epoch(), epoch);
    router
}

fn untimed_cohort_boundary(state: &AppState) -> crate::network_stamp::Stamp {
    let key = state
        .launch_history
        .lock()
        .unwrap()
        .manual_utc_key()
        .expect("a completed recovery cohort");
    assert!(key.boundary.ms > crate::network_stamp::UTC_2020_MS);
    key.boundary
}

/// Reserve the journal's manual UTC ceiling at `ceiling`, as the manual UTC
/// service does while the cohort's proof holds.
fn untimed_reserve_ceiling(state: &AppState, ceiling: crate::network_stamp::Stamp) {
    let mut history = state.launch_history.lock().unwrap();
    let key = history.manual_utc_key().unwrap();
    let receipt = history.reserve_manual_utc_ceiling(key, ceiling).unwrap();
    drop(history);
    receipt.wait_and_verify().unwrap();
}

fn untimed_header_of(wire: Option<crate::manual_abort_intent::WirePolicy>) -> crate::network_stamp::Stamp {
    match wire {
        Some(crate::manual_abort_intent::WirePolicy::Untimed(header)) => header,
        other => panic!("not untimed: {other:?}"),
    }
}

/// One press through the station's real publication path on `router`
/// (not the fixture's, so no cached known original applies): its header.
fn untimed_press(state: &Arc<AppState>, router: &Router) -> crate::network_stamp::Stamp {
    state.manual_abort_intent.request();
    let mut claim = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(state, router, &mut claim).unwrap());
    let header = untimed_header_of(claim.wire());
    claim.accepted();
    header
}

#[tokio::test]
async fn untimed_press_with_cohort_proof_is_stamped_once_and_every_copy_keeps_it() {
    if isolated("untimed_press_with_cohort_proof_is_stamped_once_and_every_copy_keeps_it") {
        return;
    }
    use crate::manual_abort_intent::WirePolicy;
    use crate::network_stamp::Stamp;
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let boundary = untimed_cohort_boundary(&state);
    untimed_reserve_ceiling(&state, boundary + 600_000);
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(10_000));
    let router = untimed_timesync_router(boundary.epoch, boundary.ms + 1_000, &clock);
    let pressed_at = crate::system_clock::required_control_network_stamp(&router).unwrap();
    state.manual_abort_intent.request();
    let mut first = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut first).unwrap());
    let header = untimed_header_of(first.wire());
    assert_eq!(header, pressed_at, "the network stamp at its first freeze");
    let packet = crate::telemetry_task::manual_abort_packet(&router, first.wire().unwrap()).unwrap();
    let packet =
        sedsnet::wire_format::unpack_packet(&sedsnet::wire_format::pack_packet(&packet)).unwrap();
    assert_eq!(Stamp::of(&packet), header, "as a board reads it");
    // Refused by the SDK: the retry, later and after a network clock step
    // back (a newer epoch), is a copy of the same press.
    drop(first);
    clock.fetch_add(700, Ordering::SeqCst);
    router.set_timesync_steps_allowed(true);
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            (boundary.ms - 3_600_000) as u64,
        ))
        .unwrap();
    assert!(router.network_time_epoch() > header.epoch, "stepped");
    let mut retry = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut retry).unwrap());
    assert_eq!(retry.wire(), Some(WirePolicy::Untimed(header)));
    retry.accepted();
    let resent = crate::telemetry_task::manual_abort_packet(&router, WirePolicy::Untimed(header))
        .unwrap();
    assert_eq!(Stamp::of(&resent), header, "a station re-send: same stamp");
    // A new press on the stepped clock: its epoch is newer than the
    // cohort's, so newer than the boundary, but past the journal's ceiling
    // (still in the cohort's epoch) until the reservation follows it.
    assert_eq!(untimed_press(&state, &router), Stamp::default());
    let now = crate::system_clock::required_control_network_stamp(&router).unwrap();
    untimed_reserve_ceiling(&state, Stamp::new(now.epoch, now.ms + 600_000));
    let stepped = untimed_press(&state, &router);
    assert_eq!(stepped, now);
    assert!(stepped > header && stepped.epoch > boundary.epoch, "{stepped:?}");
    assert_eq!(untimed_press(&state, &router), stepped + 1, "same tick: 1 ms on");
}

/// The header is strictly above the cohort's Reset boundary (the boards'
/// floor) and not past the journal's ceiling (every later boundary is
/// chosen above it).
#[tokio::test]
async fn untimed_header_lies_strictly_above_the_boundary_and_within_the_ceiling() {
    if isolated("untimed_header_lies_strictly_above_the_boundary_and_within_the_ceiling") {
        return;
    }
    use crate::network_stamp::Stamp;
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let boundary = untimed_cohort_boundary(&state);
    untimed_reserve_ceiling(&state, boundary + 60_000);
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(10_000));
    let at = |ms: i64| untimed_timesync_router(boundary.epoch, ms, &clock);
    let sample = |ms: i64| crate::manual_abort_utc::untimed_header_sample(&state, &at(ms));
    assert_eq!(sample(boundary.ms - 60_000), None, "a clock behind the floor");
    assert_eq!(sample(boundary.ms), None, "equal is not newer");
    assert_eq!(
        sample(boundary.ms + 1).map(|h| (h.sample, h.ceiling)),
        Some((Stamp::new(boundary.epoch, boundary.ms + 1), boundary + 60_000))
    );
    assert_eq!(untimed_press(&state, &at(boundary.ms + 60_000)), boundary + 60_000);
    assert_eq!(
        untimed_press(&state, &at(boundary.ms + 60_001)),
        Stamp::default(),
        "past the ceiling: header 0"
    );
    assert_eq!(
        untimed_press(&state, &at(boundary.ms + 60_000)),
        Stamp::default(),
        "1 ms past the previous press would pass the ceiling"
    );
}

/// A board's floor this station cannot see makes every stamp unprovable:
/// header 0 (the board acts in full), never a stamp a board may retire.
#[tokio::test]
async fn untimed_header_needs_this_stations_live_cohort_proof() {
    if isolated("untimed_header_needs_this_stations_live_cohort_proof") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let boundary = untimed_cohort_boundary(&state);
    untimed_reserve_ceiling(&state, boundary + 600_000);
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(10_000));
    let router = untimed_timesync_router(boundary.epoch, boundary.ms + 1_000, &clock);
    let stamps = || crate::manual_abort_utc::untimed_header_sample(&state, &router).is_some();
    assert!(stamps(), "the cohort's proof holds");
    // A floor set by another station (a bench GS's Reset): the boards'
    // QUERY rows name another issuer.
    for board in [Board::ActuatorBoard, Board::ValveBoard, Board::FlightComputer] {
        let at = index(board).unwrap();
        let mut inner = state.board_recovery.inner.lock().unwrap();
        let row = &mut inner.values[at].as_mut().unwrap().value;
        let (issuer, boot) = (row.issuer, row.boot);
        row.issuer ^= 1;
        drop(inner);
        assert!(!stamps(), "{board:?}: another issuer");
        assert_eq!(untimed_press(&state, &router), crate::network_stamp::Stamp::default());
        // Power-cycled since the cohort (it may hold a later floor).
        let mut inner = state.board_recovery.inner.lock().unwrap();
        let row = &mut inner.values[at].as_mut().unwrap().value;
        row.issuer = issuer;
        row.boot = boot + 1;
        drop(inner);
        assert!(!stamps(), "{board:?}: another boot");
        let mut inner = state.board_recovery.inner.lock().unwrap();
        inner.values[at].as_mut().unwrap().value.boot = boot;
        drop(inner);
        assert!(stamps());
    }
    // Busy state proves nothing; it is never waited for.
    let held = state.board_recovery.inner.lock().unwrap();
    assert!(!stamps(), "recovery state busy");
    drop(held);
    let held = state.launch_history.lock().unwrap();
    assert!(!stamps(), "journal busy");
    drop(held);
    // No time base to judge by: no time sync, or an uptime.
    let plain = Router::new_with_clock(RouterConfig::new([]).with_sender("GS"), Box::new(|| 10_000));
    plain
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            (boundary.ms + 1_000) as u64,
        ))
        .unwrap();
    assert!(crate::manual_abort_utc::untimed_header_sample(&state, &plain).is_none());
    let uptime = untimed_timesync_router(boundary.epoch, 86_400_000, &clock);
    assert!(crate::manual_abort_utc::untimed_header_sample(&state, &uptime).is_none());
    assert!(stamps());
    // A lost or replaced journal: fresh and healthy, no Reset in it, on a
    // clock behind the boards' floor. The boards would retire that stamp.
    let journal = crate::test_tmp::file("gs-untimed-lost-journal", "launch_history.json");
    *state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(journal, false, None, 10_000, 0).unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .retained_manual_utc_ceiling()
            .is_ok(),
        "a healthy journal"
    );
    let behind = untimed_timesync_router(boundary.epoch, boundary.ms - 60_000, &clock);
    assert!(crate::manual_abort_utc::untimed_header_sample(&state, &behind).is_none());
    assert_eq!(untimed_press(&state, &behind), crate::network_stamp::Stamp::default());
    assert!(!stamps(), "nor ahead of it");
}

/// A recovery that finishes without publishing (its boards read back
/// healthy) removes the journal's marker, and with it the cohort; the boards
/// that applied it hold its newer floor. Header 0 from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untimed_header_stays_zero_once_a_satisfied_recovery_removed_the_marker() {
    if isolated("untimed_header_stays_zero_once_a_satisfied_recovery_removed_the_marker") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let boundary = untimed_cohort_boundary(&state);
    // A later prepare waits until the station's network UTC is past the
    // retained ceiling (every later Reset boundary lands above any stamp),
    // so keep it within that wait: the press at the ceiling still stamps.
    untimed_reserve_ceiling(&state, boundary + 1_000);
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(10_000));
    let router = untimed_timesync_router(boundary.epoch, boundary.ms + 1_000, &clock);
    assert!(crate::manual_abort_utc::untimed_header_sample(&state, &router).is_some());
    let daq = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::DaqBoard)
        .unwrap()
        .1
        .clone();
    daq.lock().unwrap().fail_result = Some(4);
    let ticket = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    assert_eq!(fixture.terminal().await["success"], false);
    {
        let mut m = daq.lock().unwrap();
        m.fail_result = None;
        m.state = 0;
    }
    for board in BOARDS {
        fixture.query(board).await;
    }
    assert!(complete_satisfied_pending(&state));
    assert!(state.launch_history.lock().unwrap().recovery_pending().is_none());
    // Proof rows are fresh and name this station, but the cohort is gone.
    let later = untimed_timesync_router(boundary.epoch, boundary.ms + 300_000, &clock);
    assert!(crate::manual_abort_utc::untimed_header_sample(&state, &later).is_none());
    assert_eq!(untimed_press(&state, &later), crate::network_stamp::Stamp::default());
}

/// An RRLS issues no Reset and holds no proof of the boards' floors: its
/// untimed ABORT keeps header 0 even when a cohort and proof would hold.
#[tokio::test]
async fn rrls_untimed_abort_keeps_header_zero() {
    if isolated("rrls_untimed_abort_keeps_header_zero") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let boundary = untimed_cohort_boundary(&state);
    untimed_reserve_ceiling(&state, boundary + 600_000);
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(10_000));
    let router = untimed_timesync_router(boundary.epoch, boundary.ms + 1_000, &clock);
    assert!(crate::manual_abort_utc::untimed_header_sample(&state, &router).is_some());
    // Isolated process: the role is read from the environment.
    unsafe {
        std::env::set_var("GS_RRLS_ROLE", "rrls");
    }
    assert!(crate::manual_abort_utc::untimed_header_sample(&state, &router).is_none());
    for request_untimed in [false, true] {
        if request_untimed {
            state.manual_abort_intent.request_untimed();
        } else {
            state.manual_abort_intent.request();
        }
        let mut claim = state.manual_abort_intent.try_claim().unwrap();
        assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut claim).unwrap());
        assert_eq!(claim.wire(), Some(crate::manual_abort_intent::WirePolicy::UNTIMED));
        claim.accepted();
    }
    unsafe {
        std::env::set_var("GS_RRLS_ROLE", "primary");
    }
}

/// A secondary-origin Stop (untimed from its request on) is stamped at its
/// first publication on a primary holding the proof; its retry is a copy.
#[tokio::test]
async fn secondary_origin_stop_with_cohort_proof_is_stamped_once() {
    if isolated("secondary_origin_stop_with_cohort_proof_is_stamped_once") {
        return;
    }
    let fixture = Fixture::new().await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let boundary = untimed_cohort_boundary(&state);
    untimed_reserve_ceiling(&state, boundary + 600_000);
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(10_000));
    let router = untimed_timesync_router(boundary.epoch, boundary.ms + 1_000, &clock);
    state.manual_abort_intent.request_untimed();
    let mut claim = state.manual_abort_intent.try_claim().unwrap();
    assert_eq!(claim.wire(), Some(crate::manual_abort_intent::WirePolicy::UNTIMED));
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut claim).unwrap());
    let header = untimed_header_of(claim.wire());
    assert_eq!(
        header,
        crate::system_clock::required_control_network_stamp(&router).unwrap()
    );
    drop(claim);
    clock.fetch_add(250, Ordering::SeqCst);
    let mut retry = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::manual_abort_utc::publish_claim(&state, &router, &mut retry).unwrap());
    assert_eq!(
        retry.wire(),
        Some(crate::manual_abort_intent::WirePolicy::Untimed(header))
    );
    retry.accepted();
}
