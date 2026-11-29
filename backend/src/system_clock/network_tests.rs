#[test]
fn controller_headers_follow_client_network_utc_without_changing_receipt_clock() {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let monotonic = Arc::new(AtomicU64::new(0));
    let input = monotonic.clone();
    let router = Arc::new(sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
        Box::new(move || input.load(Ordering::Relaxed)),
    ));
    assert!(super::required_control_network_utc_ms(&router).is_err());
    let receipt_before = crate::telemetry_task::get_current_timestamp_ms();
    let client = receipt_before + 3_600_000;
    // This is the same admitted-source operation used by Set Network UTC.
    super::select_client_network_source(&router, client as i64).unwrap();
    super::refresh_network_source(&router, receipt_before);
    monotonic.store(1250, Ordering::Relaxed);
    let expected = client + 1250;
    assert_eq!(
        super::required_control_network_utc_ms(&router).unwrap(),
        expected
    );
    let packet = crate::telemetry_task::controller_packet(
        &router,
        crate::telemetry_schema::data_type("VALVE_COMMAND"),
        &[1],
    )
    .unwrap();
    assert_eq!(packet.timestamp(), expected);
    let receipt_after = crate::telemetry_task::get_current_timestamp_ms();
    assert!(receipt_after >= receipt_before);
    assert!(
        receipt_after < client,
        "network UTC must not replace receipt wall time"
    );
}

#[test]
fn unsynchronized_control_fallback_does_not_authorize_recovery() {
    let router = sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([]),
        Box::new(|| 0),
    );
    let before = crate::telemetry_task::get_current_timestamp_ms();
    let fallback = super::control_packet_timestamp_ms(&router);
    let after = crate::telemetry_task::get_current_timestamp_ms();
    assert!((before..=after).contains(&fallback));
    assert!(super::required_control_network_utc_ms(&router).is_err());
    assert_eq!(router.network_time_ms(), None);
}

#[test]
fn client_source_survives_periodic_host_refresh_and_advances_monotonically() {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let clock = Arc::new(AtomicU64::new(0));
    let input = clock.clone();
    let router = Arc::new(sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([]),
        Box::new(move || input.load(Ordering::Relaxed)),
    ));
    let client = 1_800_000_000_000;
    super::select_client_network_source(&router, client).unwrap();
    for elapsed in 1..=5 {
        clock.store(elapsed * 1000, Ordering::Relaxed);
        super::refresh_network_source(&router, (client + 3_600_000) as u64);
        assert_eq!(
            router.network_time_ms(),
            Some(client as u64 + elapsed * 1000)
        );
    }
    // Failed input cannot replace the accepted source or its anchor.
    assert!(super::select_client_network_source(&router, -1).is_err());
    assert_eq!(router.network_time_ms(), Some(client as u64 + 5000));
}

#[test]
fn host_fallback_remains_available_on_other_routers() {
    use std::sync::Arc;
    let selected = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]),
    ));
    super::select_client_network_source(&selected, 1_800_000_000_000).unwrap();
    let other = sedsnet::router::Router::new(sedsnet::router::RouterConfig::new([]));
    super::refresh_network_source(&other, 1_900_000_000_000);
    let actual = other.network_time_ms().unwrap();
    assert!((1_900_000_000_000..1_900_000_001_000).contains(&actual));
}

/// A router on a test clock: the station leads (Source, priority 50, as
/// in main); a board is a default consumer.
fn station_router(
    clock: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    sender: &str,
    station: bool,
) -> sedsnet::router::Router {
    let input = clock.clone();
    let cfg = if station {
        sedsnet::timesync::TimeSyncConfig {
            role: sedsnet::timesync::TimeSyncRole::Source,
            priority: 50,
            ..Default::default()
        }
    } else {
        sedsnet::timesync::TimeSyncConfig::default()
    };
    sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([])
            .with_sender(sender)
            .with_timesync(cfg),
        Box::new(move || input.load(std::sync::atomic::Ordering::SeqCst)),
    )
}

type Wire = std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>;

/// The station and one board (a time sync follower) on a direct link.
struct Pair {
    clock: std::sync::Arc<std::sync::atomic::AtomicU64>,
    gs: sedsnet::router::Router,
    board: sedsnet::router::Router,
    sides: (sedsnet::router::RouterSideId, sedsnet::router::RouterSideId),
    wires: (Wire, Wire),
}

impl Pair {
    fn new() -> Self {
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(60_000));
        // Not "GS": this binary's compile-time DEVICE_IDENTIFIER is "GS",
        // and SEDSnet's process-wide identity would make the board's time
        // sync frames look like the station's own.
        let gs = station_router(&clock, "STATION", true);
        let board = station_router(&clock, "VB", false);
        let wires: (Wire, Wire) = Default::default();
        let tx = wires.0.clone();
        let gs_side = gs.add_side_packed("board", move |bytes: &[u8]| {
            tx.lock().unwrap().push(bytes.to_vec());
            Ok(())
        });
        let tx = wires.1.clone();
        let board_side = board.add_side_packed("gs", move |bytes: &[u8]| {
            tx.lock().unwrap().push(bytes.to_vec());
            Ok(())
        });
        Self {
            clock,
            gs,
            board,
            sides: (gs_side, board_side),
            wires,
        }
    }

    /// Advances `ms` in 1 ms ticks; a frame arrives on the next tick.
    fn run(&self, ms: u64) {
        for _ in 0..ms {
            self.clock.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let to_board = std::mem::take(&mut *self.wires.0.lock().unwrap());
            let to_gs = std::mem::take(&mut *self.wires.1.lock().unwrap());
            for bytes in to_board {
                let _ = self.board.rx_packed_from_side(&bytes, self.sides.1);
            }
            for bytes in to_gs {
                let _ = self.gs.rx_packed_from_side(&bytes, self.sides.0);
            }
            for router in [&self.gs, &self.board] {
                let _ = router.periodic(0);
                let _ = router.drain_queues_with_timeout(0);
            }
        }
    }

    fn utc(&self) -> i64 {
        self.gs.network_time_ms().unwrap() as i64
    }
}

/// Corrections within SEDSnet's step threshold slew; nothing steps.
#[test]
fn small_utc_corrections_slew_the_existing_network_clock() {
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let router = station_router(&clock, "GS", true);
    let base = 1_800_000_000_000;
    super::admit_network_utc(&router, base).unwrap();
    clock.store(1000, std::sync::atomic::Ordering::SeqCst);
    let steps = router.timesync_status().unwrap().steps;
    super::admit_network_utc(&router, base + 1_000 + 500).unwrap();
    assert_eq!(router.timesync_status().unwrap().steps, steps);
    let now = router.network_time_ms().unwrap();
    assert!(
        (base as u64 + 1000..base as u64 + 1010).contains(&now),
        "{now}"
    );
}

/// The test-fire fault: the station network clock 3.8 h off (either way).
/// An operator UTC set steps it at once (a new epoch); the board adopts
/// the epoch within an exchange; commands and reports stamped on either
/// side are fresh on the other, and a report stamped before the step is
/// judged by its true age.
#[test]
fn operator_utc_set_hours_off_steps_and_followers_stay_fresh() {
    for offset in [13_700_000i64, -14_400_000] {
        let pair = Pair::new();
        pair.gs.set_timesync_steps_allowed(true);
        super::admit_network_utc(&pair.gs, 1_800_000_000_000).unwrap();
        pair.run(5_000);
        let (board_ms, board_epoch) = pair.board.network_time_ms_with_epoch().unwrap();
        assert!(
            (board_ms as i64 - pair.utc()).abs() < 50,
            "board locked first"
        );
        let target = pair.utc() + offset;
        let epoch = pair.gs.network_time_epoch();
        super::admit_network_utc(&pair.gs, target).unwrap();
        let status = pair.gs.timesync_status().unwrap();
        assert!(status.epoch > epoch, "{offset}: stepped into a new epoch");
        assert!(
            (pair.utc() - target).abs() <= 5,
            "{offset}: read the operator's UTC at once"
        );
        // The report the board stamped just before the step is 0 s old,
        // not 3.8 h stale or 4 h ahead.
        assert!(
            pair.gs
                .network_stamp_is_fresh(board_epoch, board_ms, 2_000, 100)
        );
        pair.run(2_000);
        let (ms, board_epoch) = pair.board.network_time_ms_with_epoch().unwrap();
        assert_eq!(
            board_epoch, status.epoch,
            "{offset}: board adopted the epoch"
        );
        assert!(
            (ms as i64 - pair.utc()).abs() < 50,
            "{offset}: board follows"
        );
        assert!(pair.gs.network_stamp_is_fresh(board_epoch, ms, 2_000, 100));
        let (gs_ms, gs_epoch) = pair.gs.network_time_ms_with_epoch().unwrap();
        assert!(
            pair.board
                .network_stamp_is_fresh(gs_epoch, gs_ms, 15_000, 1_000)
        );
    }
}

/// Armed (steps inhibited): a 3.8 h operator set slews and never steps;
/// once the policy allows a step again, the next set steps.
#[test]
fn operator_utc_set_while_armed_slews_then_steps_when_allowed() {
    let pair = Pair::new();
    super::admit_network_utc(&pair.gs, 1_800_000_000_000).unwrap();
    pair.run(3_000);
    pair.gs
        .set_timesync_steps_allowed(crate::absolute_time::may_step(6, true));
    let steps = pair.gs.timesync_status().unwrap().steps;
    let before = pair.utc();
    super::admit_network_utc(&pair.gs, before + 13_700_000).unwrap();
    pair.run(1_000);
    let status = pair.gs.timesync_status().unwrap();
    assert_eq!(status.steps, steps, "no step while Armed");
    assert!(!status.steps_allowed);
    assert!(
        (pair.utc() - (before + 1_000)).abs() < 5,
        "slewed, not stepped"
    );
    pair.gs
        .set_timesync_steps_allowed(crate::absolute_time::may_step(1, true));
    let target = pair.utc() + 13_700_000;
    super::admit_network_utc(&pair.gs, target).unwrap();
    assert!(pair.gs.timesync_status().unwrap().steps > steps);
    assert!((pair.utc() - target).abs() <= 5);
}

/// After an OS clock set the host refresh resumes (it is not left
/// free-running from a one-off client source).
#[test]
fn os_clock_set_resumes_the_host_refresh() {
    use std::sync::Arc;
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]),
    ));
    super::select_client_network_source(&router, 1_800_000_000_000).unwrap();
    assert!(super::client_source_selected(&router));
    super::select_host_network_source(&router, 1_800_000_000_000).unwrap();
    assert!(
        !super::client_source_selected(&router),
        "the host refresh feeds again"
    );
    // While the step policy allows it (flight state and board locks are
    // process-wide here), the next host reading steps the clock to it.
    router.set_timesync_steps_allowed(true);
    super::admit_network_utc(&router, 1_900_000_000_000).unwrap();
    let actual = router.network_time_ms().unwrap();
    assert!(
        (1_900_000_000_000..1_900_000_001_000).contains(&actual),
        "{actual}"
    );
}

#[test]
fn network_utc_changes_the_router_without_invoking_a_system_clock_command() {
    let router = sedsnet::router::Router::new(sedsnet::router::RouterConfig::new([]));
    let desired = 1_800_000_000_000;
    super::set_network_utc(&router, desired).unwrap();
    let actual = router.network_time().unwrap().unix_time_ms.unwrap();
    assert!((desired as u64..desired as u64 + 1000).contains(&actual));
    assert!(super::set_network_utc(&router, -1).is_err());
    assert!(super::set_network_utc(&router, i64::MAX).is_err());
}
