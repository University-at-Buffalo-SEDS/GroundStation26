//! Link version 2's turn plan and actual-size admission (radio link design
//! 5.1-5.2, rows A2-A5). Every test selects version 2 for its own thread.

use super::*;

/// The largest radio-side ABORT pair (design 5.1): a 192 B ABORT and a 45 B
/// FLIGHT_STATE=15, each behind a 5 B v2 header.
const WORST_PAIR: u64 = 192 + 5 + 45 + 5;
/// A real pair with the 96 B reason limit (about 183 B, design 5.1).
const REAL_PAIR: u64 = 183;
/// The bound of a real ABORT alone, the RRLS's repeat (design 5.1).
const REAL_ABORT: u64 = 156;

struct V2;
impl V2 {
    fn on() -> Self {
        set_link_version_for_test(LinkVersion::V2);
        V2
    }
}
impl Drop for V2 {
    fn drop(&mut self) {
        set_link_version_for_test(LinkVersion::V1);
        lock_grid_for_test(None);
    }
}

fn slotted_v2(owner: SlotOwner) -> crate::comms::rfd_capacity::Capacity {
    let mut cap = crate::comms::rfd_capacity::Capacity::new(64000, 100, 16)
        .with_turn_period(PLAN_V2.grid.period_ms)
        .with_turn_quiet_from_serial_break(10);
    cap.enable_turn_gate();
    cap.set_turn_slot_owner(Some(owner));
    if owner == SlotOwner::Rrls {
        cap.set_turn_standby(true);
    }
    cap
}

#[test]
fn the_v2_plan_is_the_approved_one() {
    let _v2 = V2::on();
    let plan = turn_plan();
    assert_eq!(plan.version, LinkVersion::V2);
    assert_eq!(plan.grid.period_ms, 250);
    assert_eq!(plan.rf_write_window_ms, 60);
    assert_eq!(plan.grid.rf_air_end_ms, 115);
    assert_eq!(plan.grid.abort_pair_bytes, 248);
    assert_eq!(plan.grid.rrls_slot_bytes, 200);
    assert_eq!(plan.join_turn_every, 4);
    assert_eq!(plan.link_metric_ewma_turns, 26.0);
    let p = plan.plan;
    assert_eq!(
        (
            p.rf_next_air_ms,
            p.station_open_ms,
            p.station_deadline_ms,
            p.station_alone_deadline_ms,
            p.abort_latest_open_ms,
            p.rrls_open_ms,
            p.rrls_deadline_ms
        ),
        (260, 106, 200, 259, 125, 191, 255)
    );
    // Capacities (design 5.2): station write 297 B, alone 531 B, RRLS 200 B.
    assert_eq!(window_capacity(window(SlotOwner::Station, 1, false)), 297);
    assert_eq!(window_capacity(window(SlotOwner::Station, 1, true)), 531);
    assert_eq!(window_capacity(window(SlotOwner::Rrls, 1, false)), 200);
    // Join turns: every fourth.
    assert_eq!(
        window(SlotOwner::Station, 4, true).deadline_ms,
        p.station_deadline_ms
    );
    assert_eq!(turn_phase(1_000), (4, 0));
    assert_eq!(turn_phase(1_249), (4, 249));
    // The FLIGHT_STATE=15 copies and the mesh control hold keep their share
    // of the turn (reviewer LOW).
    assert_eq!(plan.abort_state_copy_offsets_ms, [138, 275]);
    assert_eq!(plan.mesh_control_turn_hold_ms, 313);
    // Version 1 is untouched.
    set_link_version_for_test(LinkVersion::V1);
    assert_eq!(turn_plan().grid.period_ms, 200);
    assert_eq!(turn_plan().plan.station_deadline_ms, 173);
    assert_eq!(turn_plan().abort_state_copy_offsets_ms, [110, 220]);
    assert_eq!(turn_plan().mesh_control_turn_hold_ms, 250);
}

/// Reviewer M2: an Abort-critical write can never be larger than its window,
/// so it is never refused for size. The bound behind the compile-time check:
/// the largest ABORT (RADIO_SIDE_MAX_FRAME_BYTES) and the real FLIGHT_STATE=15.
#[test]
fn no_abort_critical_write_exceeds_its_v2_window() {
    let _v2 = V2::on();
    assert_eq!(V2_ABORT_WRITE_MAX_BYTES, 192 + 1 + 5);
    assert!(V2_ABORT_WRITE_MAX_BYTES <= turn_plan().largest_write(SlotOwner::Rrls, true, false));
    crate::telemetry_schema::initialize().unwrap();
    let state = sedsnet::wire_format::pack_packet(
        &sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "GS",
            u64::MAX,
            std::sync::Arc::from([15u8]),
        )
        .unwrap(),
    );
    assert!(
        state.len() as u64 <= ABORT_STATE_FRAME_MAX_BYTES,
        "FLIGHT_STATE=15 is {} B",
        state.len()
    );
    let wall = Instant::now();
    lock_grid_for_test(Some((60_000, 0)));
    let cap = slotted_v2(SlotOwner::Station);
    // 3 managed owners in FLIGHT_STATE=15's e2e contract: 69 B.
    assert!(69 < ABORT_STATE_FRAME_MAX_BYTES);
    assert_eq!(V2_ABORT_PAIR_MAX_BYTES, 198 + 80 + 6);
    for pair in [
        V2_ABORT_WRITE_MAX_BYTES + state.len() as u64 + 1 + 5,
        V2_K4_ABORT_PAIR_BYTES,
        V2_ABORT_PAIR_MAX_BYTES,
    ] {
        assert_eq!(
            cap.slot_write_impossible(pair as usize, true, wall, Some(60_000 + 106)),
            None,
            "a {pair} B pair"
        );
        assert!(
            cap.safety_slot_open_for(Some(pair as usize), wall, Some(60_000 + 106)),
            "a {pair} B pair at the window's opening"
        );
    }
    let mut rrls = slotted_v2(SlotOwner::Rrls);
    rrls.set_turn_sense(true, wall, Some(60_000 + 191));
    assert!(
        rrls.slot_write_impossible(
            V2_ABORT_WRITE_MAX_BYTES as usize + 3,
            false,
            wall,
            Some(60_000 + 191)
        )
        .is_some(),
        "the RRLS's slot rules apply here"
    );
    assert_eq!(
        rrls.slot_write_impossible(
            V2_ABORT_WRITE_MAX_BYTES as usize,
            true,
            wall,
            Some(60_000 + 191)
        ),
        None
    );
    lock_grid_for_test(None);
}

/// Reviewer LOW: on v2 RF's beacon is a link-own frame (B6, a command frame
/// in version 1's terms); a SEDSnet frame (B5, data) is never taken for one.
#[test]
fn a_v2_beacon_is_taken_from_link_frames_only() {
    let _v2 = V2::on();
    let bytes = beacon_v2_bytes(3, BEACON_FLAG_LOCKED, 1);
    assert!(heard_beacon(&bytes, true).is_some());
    assert_eq!(heard_beacon(&bytes, false), None);
    set_link_version_for_test(LinkVersion::V1);
    let v1 = [0x52, 0x42, 1, 7, 3, 15];
    assert!(heard_beacon(&v1, true).is_some());
    assert!(heard_beacon(&v1, false).is_some(), "version 1 unchanged");
}

#[test]
fn the_v2_guards_hold() {
    // As window_guards_hold, for version 2's numbers.
    let plan = PLAN_V2;
    let p = plan.plan;
    let err = NETWORK_TIME_ERROR_MS * 1000;
    let margin = GUARD_MARGIN_MS * 1000;
    let earliest_air = |open_ms: u64| (open_ms + SERIAL_BREAK_MS + TX_SETUP_MIN_MS) * 1000;
    assert!(plan.grid.rf_air_end_ms * 1000 + err + margin <= earliest_air(p.station_open_ms));
    assert!(p.station_deadline_ms * 1000 + margin <= earliest_air(p.rrls_open_ms) - err);
    let rf_next = (plan.grid.period_ms + SERIAL_BREAK_MS + TX_SETUP_MIN_MS) * 1000 - err;
    assert!(p.rrls_deadline_ms * 1000 + err + margin <= rf_next);
    assert!(p.station_alone_deadline_ms * 1000 + margin <= rf_next);
    // RF's 60 ms of writes end on air by 115 ms (design 5.2): 691 B of UART
    // at 115200 baud start by 60 ms and the air runs to 115.
    assert!(plan.rf_write_window_ms < plan.grid.rf_air_end_ms);
}

/// Row A2: the worst-case radio-side ABORT pair fits the station's safety
/// budget, checked at the latest moment an owed pair is still reserved.
#[test]
fn the_worst_case_abort_pair_fits_its_window() {
    let p = PLAN_V2.plan;
    assert!(WORST_PAIR <= PLAN_V2.grid.abort_pair_bytes, "{WORST_PAIR}");
    assert!(
        p.abort_latest_open_ms * 1000 + write_span_us(WORST_PAIR) <= p.station_deadline_ms * 1000,
        "the worst pair from {} ms ends by {} ms",
        p.abort_latest_open_ms,
        p.station_deadline_ms
    );
    // The real pair has until 139 ms by its actual size (design 5.2).
    let latest_real = (p.station_deadline_ms * 1000 - write_span_us(REAL_PAIR)) / 1000;
    assert_eq!(latest_real, 139);
    // And the RRLS repeats a real ABORT in its slot (row A3).
    assert!(REAL_ABORT <= PLAN_V2.grid.rrls_slot_bytes);
    assert!(
        p.rrls_open_ms * 1000 + write_span_us(REAL_ABORT) <= p.rrls_deadline_ms * 1000,
        "a 156 B repeat from the RRLS's opening ends by its deadline"
    );
}

/// Rows A2 and A4: an Abort-critical write is admitted by its actual size,
/// so a real pair goes until 139 ms and never ends past the shared deadline;
/// a pair checked later waits for the next turn.
#[test]
fn an_abort_pair_is_admitted_by_its_actual_size_and_never_overruns() {
    let _v2 = V2::on();
    let wall = Instant::now();
    // Simulation ms 10_000 is the start of turn 40.
    lock_grid_for_test(Some((10_000, 0)));
    let cap = slotted_v2(SlotOwner::Station);
    let bytes = REAL_PAIR as usize;
    assert!(!cap.safety_slot_open_for(Some(bytes), wall, Some(10_105)));
    assert!(cap.safety_slot_open_for(Some(bytes), wall, Some(10_106)));
    assert!(
        cap.safety_slot_open_for(Some(bytes), wall, Some(10_139)),
        "by its actual size the real pair still fits at 139 ms"
    );
    assert!(
        !cap.safety_slot_open_for(Some(bytes), wall, Some(10_140)),
        "at 140 ms it would end past the station deadline"
    );
    // Without a size (or the budget), only until the budget's 125 ms.
    assert!(cap.safety_slot_open(wall, Some(10_125)));
    assert!(!cap.safety_slot_open(wall, Some(10_126)));
    // Every admitted check ends by the shared deadline.
    for phase in 0..250 {
        if cap.safety_slot_open_for(Some(bytes), wall, Some(10_000 + phase)) {
            assert!(
                phase * 1000 + write_span_us(REAL_PAIR) <= PLAN_V2.plan.station_deadline_ms * 1000,
                "admitted at {phase} ms"
            );
        }
    }
}

/// The RRLS's repeat of a real ABORT goes in its slot by its actual size and
/// ends before RF's next turn (rows A3, A5).
#[test]
fn the_rrls_repeat_fits_its_slot_by_its_actual_size() {
    let _v2 = V2::on();
    let wall = Instant::now();
    lock_grid_for_test(Some((20_000, 0)));
    let mut rrls = slotted_v2(SlotOwner::Rrls);
    rrls.set_turn_sense(true, wall, Some(20_191));
    let bytes = Some(REAL_ABORT as usize);
    assert!(!rrls.safety_slot_open_for(bytes, wall, Some(20_190)));
    assert!(rrls.safety_slot_open_for(bytes, wall, Some(20_191)));
    for phase in 191..250 {
        if rrls.safety_slot_open_for(bytes, wall, Some(20_000 + phase)) {
            assert!(
                phase * 1000 + write_span_us(REAL_ABORT) <= PLAN_V2.plan.rrls_deadline_ms * 1000
            );
        }
    }
    // A station Abort copy of a real pair ending by 200 ms leaves the RRLS's
    // opening clear: the same-turn repeat (row A5).
    assert!(PLAN_V2.plan.station_deadline_ms < PLAN_V2.plan.rrls_open_ms + 14 - 4);
}

/// Row A4: version 2 has no oversize exception. A write that no window can
/// carry is reported impossible (the writer refuses and logs it) and never
/// fits, even at the window's opening into an idle modem. Version 1 still
/// lets it start there and run past the deadline.
#[test]
fn an_oversize_write_is_refused_not_run_past_its_deadline() {
    let wall = Instant::now();
    lock_grid_for_test(Some((30_000, 0)));
    {
        let _v2 = V2::on();
        lock_grid_for_test(Some((30_000, 0)));
        let cap = slotted_v2(SlotOwner::Station);
        let open = 30_000 + PLAN_V2.plan.station_open_ms;
        assert!(!cap.slot_write_fits(600, wall, Some(open)));
        assert_eq!(
            cap.slot_write_impossible(600, false, wall, Some(open)),
            Some((SlotOwner::Station, 297))
        );
        assert_eq!(
            cap.slot_write_impossible(297, false, wall, Some(open)),
            None
        );
        assert!(cap.slot_write_fits(297, wall, Some(open)));
        // An Abort-critical write must end by the shared deadline.
        assert_eq!(
            cap.slot_write_impossible(298, true, wall, Some(open)),
            Some((SlotOwner::Station, 297))
        );
        // Alone, a routine write may use the run-on: 531 B.
        let mut alone = slotted_v2(SlotOwner::Station);
        alone.set_turn_slot_context(true, false);
        assert_eq!(
            alone.slot_write_impossible(531, false, wall, Some(open)),
            None
        );
        assert_eq!(
            alone.slot_write_impossible(532, false, wall, Some(open)),
            Some((SlotOwner::Station, 531))
        );
        // Off the locked grid nothing is refused here.
        lock_grid_for_test(None);
        assert_eq!(
            cap.slot_write_impossible(600, false, wall, Some(open)),
            None
        );
    }
    // Version 1 (unchanged): the oversize exception.
    lock_grid_for_test(Some((30_000, 0)));
    let cap = slotted(SlotOwner::Station);
    assert!(cap.slot_write_fits(600, wall, Some(30_000 + STATION_OPEN_MS)));
    assert_eq!(
        cap.slot_write_impossible(600, false, wall, Some(30_000 + STATION_OPEN_MS)),
        None
    );
    lock_grid_for_test(None);
}
fn slotted(owner: SlotOwner) -> crate::comms::rfd_capacity::Capacity {
    let mut cap = crate::comms::rfd_capacity::Capacity::new(64000, 100, 16)
        .with_turn_period(GRID_PERIOD_MS)
        .with_turn_quiet_from_serial_break(10);
    cap.enable_turn_gate();
    cap.set_turn_slot_owner(Some(owner));
    cap
}

#[test]
fn the_station_writes_only_in_its_v2_window() {
    let _v2 = V2::on();
    let wall = Instant::now();
    // Turn 41 starts at 10_250 (not a join turn).
    lock_grid_for_test(Some((10_250, 0)));
    let mut cap = slotted_v2(SlotOwner::Station);
    cap.note_air_rx((wall, Some(10_340)));
    // Open while a 1 B write still ends on air by 200 ms (its span is about
    // 22 ms): 178 is the last check; 175 is v1's closed station deadline.
    for phase in [0, 60, 105, 180, 200, 230, 249] {
        assert!(
            !cap.turn_gap_open(wall, Some(10_250 + phase)),
            "closed at {phase}"
        );
    }
    for phase in [106, 150, 175] {
        assert!(
            cap.turn_gap_open(wall, Some(10_250 + phase)),
            "open at {phase}"
        );
    }
    // The 200 ms plan's period no longer matches: a v2 link with a 200 ms
    // turn keeps the heard-gap rules (slot owner refused).
    let mut wrong = crate::comms::rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
    wrong.enable_turn_gate();
    wrong.set_turn_slot_owner(Some(SlotOwner::Station));
    assert!(!wrong.turn_slots_locked(wall, Some(10_300)));
}

#[test]
fn beacon_v2_parses_without_flight_state() {
    let _v2 = V2::on();
    let bytes = beacon_v2_bytes(7, BEACON_FLAG_LOCKED, 0b101);
    assert_eq!(bytes.len(), BEACON_V2_BYTES);
    assert_eq!(
        parse_beacon(&bytes),
        Some(Beacon {
            turn_seq: 7,
            flags: BEACON_FLAG_LOCKED,
            flight_state: None,
            heard_nodes: Some(0b101),
        })
    );
    // A damaged beacon is not one.
    let mut damaged = bytes.clone();
    damaged[4] ^= 0x02;
    assert_eq!(parse_beacon(&damaged), None);
    // Version 1's beacon (with the flight state) is not taken on a v2 link,
    // nor version 2's on a v1 link.
    assert_eq!(parse_beacon(&[0x52, 0x42, 1, 7, 3, 15]), None);
    set_link_version_for_test(LinkVersion::V1);
    assert_eq!(parse_beacon(&bytes), None);
    assert!(parse_beacon(&[0x52, 0x42, 1, 7, 3, 15]).is_some());
}

/// Rows L10, A9: a v2 beacon locks the grid and feeds the link metric, and
/// carries nothing that could stop the station's ABORT repeats.
#[test]
fn a_v2_beacon_locks_the_grid_and_carries_no_abort_state() {
    let _v2 = V2::on();
    let mut lock = GridLock::default();
    let beacon = parse_beacon(&beacon_v2_bytes(1, BEACON_FLAG_LOCKED, 0b111)).unwrap();
    lock.note_beacon(0, beacon);
    assert!(lock.locked(1_000));
    assert_eq!(beacon.flight_state, None);
    // The metric's memory: 26 turns of 250 ms.
    for seq in 2..=60u8 {
        lock.note_beacon(
            u64::from(seq) * 250,
            parse_beacon(&beacon_v2_bytes(seq, 1, 7)).unwrap(),
        );
    }
    assert!((lock.rf_link.etx().unwrap() - 1.0).abs() < 1e-9);
}

#[test]
fn the_link_stats_report_the_v2_plan() {
    let _v2 = V2::on();
    let status = mesh_status();
    assert_eq!(status.link_version, LinkVersion::V2);
    assert_eq!(status.turn_period_ms, 250);
    assert_eq!(status.station_deadline_ms, 200);
    assert_eq!(status.rrls_open_ms, 191);
    assert_eq!(status.abort_pair_budget_bytes, 248);
    assert_eq!(status.rrls_slot_bytes, 200);
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["link_version"], "v2");
    assert!(json["size_refusals"].is_u64());
    // The declared link estimate follows the 250 ms plan.
    let (shared_rate, _) = window_link_estimate(false);
    assert_eq!(shared_rate, 297 * 1000 / 250);
}

/// Coordinator follow-up (rows A2, A4): an Abort-critical write too large to
/// end by the shared deadline even from the window's opening is never held
/// for ever and never refused: it is admitted by the budget early in the
/// window and runs late, as on version 1.
#[test]
fn an_abort_write_larger_than_its_window_goes_late_not_never() {
    let _v2 = V2::on();
    let wall = Instant::now();
    let cap = slotted_v2(SlotOwner::Station);
    let huge = turn_plan().largest_write(SlotOwner::Station, true, false) as usize + 23;
    let open_at = |phase: u64| {
        lock_grid_for_test(Some((60_000, 250 * 4 + phase)));
        cap.safety_slot_open_for(Some(huge), wall, Some(60_000))
    };
    assert!(open_at(106), "goes at the window's opening");
    assert!(open_at(125), "up to the budget's latest check");
    assert!(!open_at(140), "later in the window it waits for the next");
    assert!(!open_at(249));
    lock_grid_for_test(None);
}
