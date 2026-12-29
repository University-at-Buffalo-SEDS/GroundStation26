use super::*;

/// A tiny deterministic generator for the property checks below.
struct XorShift(u64);
impl XorShift {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

/// What the modem does with a run of writes (us into the turn, the writer's
/// clock): bytes that reach it within S6 of the last join its open packet;
/// a packet goes on air S6 after its last UART bit plus a 4-7 ms setup, after
/// the packet before it, split at AIR_PACKET_MAX_BYTES. Returns each packet's
/// (air start, air end).
fn modem_air(writes: &[(u64, u64)], rng: &mut XorShift) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut packet: Option<(u64, u64)> = None; // (bytes, last UART bit)
    let flush = |packet: (u64, u64), out: &mut Vec<(u64, u64)>, rng: &mut XorShift| {
        let setup = TX_SETUP_MIN_MS * 1000 + rng.below(PHY.tx_setup_jitter_ms * 1000 + 1);
        let ready = packet.1 + SERIAL_BREAK_MS * 1000;
        let start = ready.max(out.last().map_or(0, |last| last.1)) + setup;
        out.push((start, start + air_us(packet.0)));
    };
    for &(at, bytes) in writes {
        // The UART starts up to WRITE_LATENCY_MS after the check.
        let begin = at + rng.below(WRITE_LATENCY_MS * 1000 + 1);
        packet = Some(match packet {
            Some((open, last)) if begin < last + SERIAL_BREAK_MS * 1000 => {
                (open + bytes, begin.max(last) + uart_us(bytes))
            }
            Some(closed) => {
                flush(closed, &mut out, rng);
                (bytes, begin + uart_us(bytes))
            }
            None => (bytes, begin + uart_us(bytes)),
        });
    }
    if let Some(open) = packet {
        flush(open, &mut out, rng);
    }
    out
}

#[test]
fn window_plan_values() {
    // The documented plan (docs/backend/radio-slot-grid.md "The turn").
    assert_eq!(STATION_OPEN_MS, 106);
    assert_eq!(RRLS_OPEN_MS, 164);
    assert_eq!(STATION_DEADLINE_MS, 173);
    assert_eq!(RRLS_DEADLINE_MS, 205);
    assert_eq!(STATION_ALONE_DEADLINE_MS, 209);
    let shared = window_capacity(window(SlotOwner::Station, 0, false));
    let alone = window_capacity(window(SlotOwner::Station, 1, true));
    let rrls = window_capacity(window(SlotOwner::Rrls, 1, false));
    eprintln!(
        "station {shared} B (alone {alone} B), RRLS {rrls} B, Abort by {ABORT_LATEST_OPEN_MS} ms"
    );
    assert!(shared >= 210, "{shared}");
    assert!(alone >= 330, "{alone}");
    assert!(rrls >= RRLS_SLOT_BYTES, "{rrls}");
    assert!(ABORT_LATEST_OPEN_MS >= 126, "{ABORT_LATEST_OPEN_MS}");
    // Join turns keep the RRLS's slot clear even with no RRLS heard.
    assert_eq!(
        window(SlotOwner::Station, 5, true).deadline_ms,
        STATION_DEADLINE_MS
    );
}

#[test]
fn window_guards_hold() {
    // Neighbouring air with each follower's clock off by its whole error
    // budget (the station is the time source: error 0).
    let err = NETWORK_TIME_ERROR_MS * 1000;
    let margin = GUARD_MARGIN_MS * 1000;
    let earliest_air = |open_ms: u64| (open_ms + SERIAL_BREAK_MS + TX_SETUP_MIN_MS) * 1000;
    // RF (late) -> station.
    assert!(RF_AIR_END_MS * 1000 + err + margin <= earliest_air(STATION_OPEN_MS));
    // Station -> RRLS (early).
    assert!(STATION_DEADLINE_MS * 1000 + margin <= earliest_air(RRLS_OPEN_MS) - err);
    // RRLS (late) -> RF's next turn (early).
    let rf_next = (GRID_PERIOD_MS + SERIAL_BREAK_MS + TX_SETUP_MIN_MS) * 1000 - err;
    assert!(RRLS_DEADLINE_MS * 1000 + err + margin <= rf_next);
    // Station alone -> RF's next turn.
    assert!(STATION_ALONE_DEADLINE_MS * 1000 + margin <= rf_next);
}

#[test]
fn the_cursor_bounds_what_the_modem_puts_on_air() {
    // Random runs of writes admitted by WindowCursor::fits, played through
    // the modem model with random host latency and setup jitter: every air
    // packet starts after the window opens (RF clear) and ends by the
    // window's deadline.
    let mut rng = XorShift(0x5eed_1234_9876_abcd);
    for case in 0..4_000u64 {
        let owner = if case % 3 == 0 {
            SlotOwner::Rrls
        } else {
            SlotOwner::Station
        };
        let w = window(owner, case, case % 2 == 0);
        let mut cursor = WindowCursor::default();
        let mut writes = Vec::new();
        let mut t = w.open_ms * 1000 + rng.below(4_000);
        while t < w.deadline_ms * 1000 {
            let bytes = 1 + rng.below(160);
            let phase_ms = t / 1000;
            if cursor.fits(case, phase_ms, bytes, w) {
                cursor.note(case, phase_ms * 1000, bytes, shared_deadline_ms(owner));
                writes.push((phase_ms * 1000, bytes));
                t = phase_ms * 1000 + uart_us(bytes) + rng.below(14_000);
            } else {
                t += 1_000;
            }
        }
        for _ in 0..8 {
            for (start, end) in modem_air(&writes, &mut rng) {
                assert!(
                    start >= (w.open_ms + SERIAL_BREAK_MS + TX_SETUP_MIN_MS) * 1000,
                    "case {case}: air at {start} before the window"
                );
                assert!(
                    end <= w.deadline_ms * 1000,
                    "case {case}: air to {end} past {} ({writes:?})",
                    w.deadline_ms
                );
            }
        }
    }
}

#[test]
fn abort_pair_fits_the_station_window_and_the_abort_fits_the_rrls_slot() {
    use sedsnet::packet::Packet;
    use std::sync::Arc;
    let ts = 1_800_000_000_123;
    let abort = Packet::new(
        crate::telemetry_schema::data_type("ABORT"),
        &[
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            crate::telemetry_schema::endpoint("VALVE_BOARD"),
            crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
            crate::telemetry_schema::endpoint("ABORT"),
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            crate::telemetry_schema::endpoint("SD_CARD"),
        ],
        "GS",
        ts,
        Arc::from(&b"Manual Abort Command Issued"[..]),
    )
    .unwrap();
    let state = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "GS",
        ts,
        Arc::from(&[15u8][..]),
    )
    .unwrap();
    let wire = |p: &Packet| {
        let sdk = crate::comms::serialize::pack_packet(p).to_vec();
        // RR envelope (one marker byte at most +5) and UART header.
        crate::rrls::encode(5, &sdk).len() + 4
    };
    let pair = (wire(&abort) + wire(&state)) as u64;
    eprintln!("ABORT {} B, FLIGHT_STATE {} B", wire(&abort), wire(&state));
    assert!(pair <= ABORT_PAIR_BYTES, "Abort pair {pair} B");
    assert!(
        wire(&abort) as u64 <= RRLS_SLOT_BYTES,
        "ABORT {} B",
        wire(&abort)
    );
}

#[test]
fn over_budget_safety_writes_are_counted_and_logged_rate_limited() {
    // Within budget: nothing.
    assert_eq!(over_budget(SlotOwner::Station, ABORT_PAIR_BYTES), None);
    assert_eq!(over_budget(SlotOwner::Rrls, RRLS_SLOT_BYTES), None);
    assert!(!note_safety_write(
        SlotOwner::Rrls,
        RRLS_OPEN_MS,
        RRLS_SLOT_BYTES,
        1
    ));
    // Over it: each owner by its own budget, and every write is counted.
    assert_eq!(
        over_budget(SlotOwner::Station, ABORT_PAIR_BYTES + 1),
        Some(ABORT_PAIR_BYTES)
    );
    assert_eq!(
        over_budget(SlotOwner::Rrls, RRLS_SLOT_BYTES + 1),
        Some(RRLS_SLOT_BYTES)
    );
    let before = over_budget_writes();
    assert!(note_safety_write(
        SlotOwner::Station,
        ABORT_LATEST_OPEN_MS,
        ABORT_PAIR_BYTES + 80,
        5
    ));
    assert!(note_safety_write(
        SlotOwner::Rrls,
        RRLS_OPEN_MS,
        RRLS_SLOT_BYTES + 40,
        6
    ));
    assert!(over_budget_writes() >= before + 2);
    // The log: the first line, then at most one per OVER_BUDGET_LOG_EVERY_MS.
    assert!(over_budget_log_due_after(0, 0));
    assert!(!over_budget_log_due_after(
        1_001,
        1_000 + OVER_BUDGET_LOG_EVERY_MS - 1
    ));
    assert!(over_budget_log_due_after(
        1_001,
        1_000 + OVER_BUDGET_LOG_EVERY_MS
    ));
}

#[test]
fn beacon_parses_and_rejects_others() {
    assert_eq!(
        parse_beacon(&[0x52, 0x42, 1, 7, 3, 15]),
        Some(Beacon {
            turn_seq: 7,
            flags: 3,
            flight_state: Some(15),
            heard_nodes: None,
        })
    );
    assert_eq!(
        parse_beacon(&[0x52, 0x53, 1, 0, 0, 0, 0]),
        None,
        "an RS window update"
    );
    assert_eq!(
        parse_beacon(&[0x52, 0x42, 2, 7, 3, 15]),
        None,
        "another version"
    );
    assert_eq!(parse_beacon(&[0x52, 0x42, 1]), None);
}

#[test]
fn lock_needs_a_locked_beacon_and_expires() {
    let mut lock = GridLock::default();
    assert!(!lock.locked(0));
    lock.note_beacon(
        100,
        Beacon {
            turn_seq: 0,
            flags: 0,
            flight_state: Some(0xFF),
            heard_nodes: None,
        },
    );
    assert!(!lock.locked(100), "unlocked beacon");
    lock.note_beacon(
        200,
        Beacon {
            turn_seq: 1,
            flags: BEACON_FLAG_LOCKED,
            flight_state: Some(0xFF),
            heard_nodes: None,
        },
    );
    assert!(lock.locked(200));
    // Through a fade the grid holds.
    assert!(lock.locked(200 + 5_000));
    assert!(!lock.locked(200 + GRID_LOCK_HOLD_MS + 1));
    // An unlocked beacon drops it at once.
    lock.note_beacon(
        300,
        Beacon {
            turn_seq: 2,
            flags: 0,
            flight_state: Some(0xFF),
            heard_nodes: None,
        },
    );
    assert!(!lock.locked(300));
}

#[test]
fn off_grid_air_drops_the_lock_for_a_while() {
    let mut lock = GridLock::default();
    lock.note_beacon(
        0,
        Beacon {
            turn_seq: 0,
            flags: BEACON_FLAG_LOCKED,
            flight_state: Some(0),
            heard_nodes: None,
        },
    );
    // In-plan air never counts.
    for i in 0..10 {
        lock.note_av_bay_air(i * 200, 80);
    }
    assert!(lock.locked(2_000));
    lock.note_av_bay_air(2_000, 150);
    lock.note_av_bay_air(2_200, 160);
    assert!(lock.locked(2_200), "two are not enough");
    lock.note_av_bay_air(2_400, 170);
    assert!(!lock.locked(2_400));
    assert!(!lock.locked(2_400 + OFF_GRID_HOLDOFF_MS - 1));
    lock.note_beacon(
        2_400 + OFF_GRID_HOLDOFF_MS,
        Beacon {
            turn_seq: 9,
            flags: 1,
            flight_state: Some(0),
            heard_nodes: None,
        },
    );
    assert!(lock.locked(2_400 + OFF_GRID_HOLDOFF_MS));
    // Violations spread wider than the window never trip it.
    let mut lock = GridLock::default();
    lock.note_beacon(
        0,
        Beacon {
            turn_seq: 0,
            flags: 1,
            flight_state: Some(0),
            heard_nodes: None,
        },
    );
    for i in 0..10 {
        lock.note_av_bay_air(i * OFF_GRID_WINDOW_MS, 150);
    }
    assert!(lock.locked(10 * OFF_GRID_WINDOW_MS - 1));
}

#[test]
fn turn_phase_follows_network_time() {
    assert_eq!(turn_phase(1_800_000_000_000), (9_000_000_000, 0));
    assert_eq!(turn_phase(1_800_000_000_106), (9_000_000_000, 106));
    assert_eq!(turn_phase(1_800_000_000_399), (9_000_000_001, 199));
}

#[test]
fn ground_nodes_with_a_drifting_follower_stay_in_their_slots() {
    // A follower whose clock runs 1 % fast between samples, resampled every
    // 20 ms as note_network_time does, never strays more than 0.2 ms: well
    // inside NETWORK_TIME_ERROR_MS.
    let mut worst = 0i64;
    let mut offset = 0i64;
    for local in 0..10_000u64 {
        if local % 20 == 0 {
            // True network time at this local reading (1 % drift).
            offset = (local as i64 * 101 / 100) - local as i64;
        }
        let estimate = local as i64 + offset;
        let truth = local as i64 * 101 / 100;
        worst = worst.max((estimate - truth).abs());
    }
    assert!(worst <= 1, "{worst} ms");
}

// --- The turn gate, the Abort and the RRLS on the locked grid -------------

fn abort_sdk(id_seed: u64) -> Vec<u8> {
    crate::telemetry_schema::initialize().unwrap();
    crate::comms::serialize::pack_packet(
        &sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("ABORT"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            1_800_000_000_000 + id_seed,
            std::sync::Arc::from(&b"Manual Abort Command Issued"[..]),
        )
        .unwrap(),
    )
    .to_vec()
}
fn slotted(owner: SlotOwner) -> crate::comms::rfd_capacity::Capacity {
    let mut cap = crate::comms::rfd_capacity::Capacity::new(64000, 100, 16)
        .with_turn_period(GRID_PERIOD_MS)
        .with_turn_quiet_from_serial_break(10);
    cap.enable_turn_gate();
    cap.set_turn_slot_owner(Some(owner));
    if owner == SlotOwner::Rrls {
        cap.set_turn_standby(true);
    }
    cap
}

#[test]
fn the_station_writes_only_in_its_window() {
    let wall = Instant::now();
    // Simulation ms 10_000 is the start of a turn (turn 50: not a join turn).
    lock_grid_for_test(Some((10_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    // RF's AV-bay air keeps the heard-gap rules from mattering.
    cap.note_air_rx((wall, Some(10_090)));
    for t in [10_000, 10_050, 10_105, 10_175, 10_180, 10_199] {
        assert!(
            !cap.turn_gap_open(wall, Some(t)),
            "closed at phase {}",
            t - 10_000
        );
    }
    for t in [10_106, 10_120, 10_150] {
        assert!(cap.turn_gap_open(wall, Some(t)), "open at {}", t - 10_000);
    }
    // Several frames go in one turn, packed back to back, while they fit.
    let mut at = 10_106;
    let mut sent = 0;
    while cap.packet_ready(wall, Some(at)) && cap.slot_write_fits(60, wall, Some(at)) {
        cap.committed(wall, Some(at), 60);
        sent += 1;
        at += 6;
    }
    assert!(sent >= 3, "{sent} frames of 60 B");
    assert!(!cap.slot_write_fits(60, wall, Some(10_174)));
    // Next turn: open again.
    assert!(cap.turn_gap_open(wall, Some(10_306)));
    // Unlocked: the heard-gap rules return (the quiet gap after RF's next
    // air is open at any phase).
    lock_grid_for_test(None);
    cap.note_air_rx((wall, Some(10_290)));
    assert!(cap.turn_gap_open(wall, Some(10_330)));
}

#[test]
fn with_no_rrls_the_station_window_runs_on_in_a_packet_of_its_own() {
    let wall = Instant::now();
    lock_grid_for_test(Some((20_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    cap.note_air_rx((wall, Some(19_990)));
    // Turn 101 (20_200): not a join turn.
    cap.set_turn_slot_context(true, false);
    assert!(
        cap.turn_gap_open(wall, Some(20_380)),
        "open past the shared deadline"
    );
    cap.set_turn_slot_context(false, false);
    assert!(!cap.turn_gap_open(wall, Some(20_380)), "RRLS heard: closed");
    cap.set_turn_slot_context(true, false);
    // 200 B at 106 end by the shared deadline; 100 B more joining that
    // packet would not.
    assert!(cap.slot_write_fits(200, wall, Some(20_306)));
    cap.committed(wall, Some(20_306), 200);
    assert!(
        !cap.slot_write_fits(100, wall, Some(20_326)),
        "would join the first packet past 175"
    );
    // Once the first packet closed (S6 after its last byte) it goes on its own.
    assert!(cap.slot_write_fits(100, wall, Some(20_336)));
    // A join turn (turn 105) keeps 175.
    assert!(!cap.turn_gap_open(wall, Some(21_000 + 180)));
    lock_grid_for_test(None);
}

#[test]
fn an_owed_abort_goes_first_in_the_window() {
    let wall = Instant::now();
    lock_grid_for_test(Some((30_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    cap.note_air_rx((wall, Some(29_990)));
    cap.set_turn_slot_context(false, true);
    assert!(!cap.turn_gap_open(wall, Some(30_106)), "the Abort first");
    assert!(cap.safety_slot_open(wall, Some(30_106)));
    assert!(
        !cap.turn_gap_open(wall, Some(30_000 + ABORT_LATEST_OPEN_MS)),
        "held while the Abort could still go"
    );
    assert!(
        cap.turn_gap_open(wall, Some(30_001 + ABORT_LATEST_OPEN_MS)),
        "past the Abort's latest start: routine frames go"
    );
    // Written: the rest of the window is open.
    cap.set_turn_slot_context(false, false);
    assert!(cap.turn_gap_open(wall, Some(30_107)));
    lock_grid_for_test(None);
}

#[test]
fn an_abort_goes_in_the_station_window_never_out_of_turn() {
    // The gate's view (no process-wide state).
    let wall = Instant::now();
    lock_grid_for_test(Some((50_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    assert!(cap.turn_slots_locked(wall, Some(50_040)));
    for phase in [0, 40, 105, 140, 176, 199] {
        assert!(
            !cap.safety_slot_open(wall, Some(50_000 + phase)),
            "phase {phase}"
        );
    }
    assert!(cap.safety_slot_open(wall, Some(50_106)));
    cap.committed(wall, Some(50_106), 40);
    assert!(
        cap.safety_slot_open(wall, Some(50_110)),
        "an Abort may follow 40 B in the window"
    );
    cap.committed(wall, Some(50_110), 150);
    assert!(
        !cap.safety_slot_open(wall, Some(50_125)),
        "the Abort pair no longer ends by the station deadline"
    );
    let mut rrls = slotted(SlotOwner::Rrls);
    rrls.set_turn_sense(true, wall, Some(50_000 + RRLS_OPEN_MS));
    assert!(
        rrls.safety_slot_open(wall, Some(50_000 + RRLS_OPEN_MS)),
        "the RRLS's slot"
    );
    assert!(!rrls.safety_slot_open(wall, Some(50_106)));
    assert!(
        !rrls.safety_slot_open(wall, Some(50_004 + RRLS_OPEN_MS)),
        "its Abort no longer fits"
    );
    lock_grid_for_test(None);
    assert!(!cap.turn_slots_locked(wall, Some(50_040)));

    // The writer's decision (sync_turn_for). It also reads process-wide
    // relay/takeover flags that parallel tests set for a while: it is checked
    // whenever they are clear.
    let abort = abort_sdk(7);
    let mut state = crate::comms::UartWriteState {
        radio_capacity: Some(slotted(SlotOwner::Station)),
        ..Default::default()
    };
    let quiet = || {
        !crate::rrls::primary_relaying()
            && !crate::rrls::takeover_active()
            && !crate::rrls::is_rrls()
            && !crate::comms::sending_abort_gap_copy_for_test()
    };
    let started = Instant::now();
    let mut decide = |phase: u64| loop {
        let now = local_ms(Instant::now(), crate::simulation_clock_ms());
        lock_grid_for_test(Some((now, phase)));
        let before = quiet();
        let decision = state.sync_turn_for(&abort, None);
        let after_ms = local_ms(Instant::now(), crate::simulation_clock_ms());
        if before && quiet() && after_ms.saturating_sub(now) < 2 {
            break Some(decision);
        }
        if started.elapsed() > std::time::Duration::from_secs(30) {
            eprintln!("process-wide relay flags stayed set: writer decision not checked");
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    for (phase, expected, why) in [
        (40, None, "held for the window"),
        (176, None, "past the Abort's latest start: next turn"),
        (106, Some(true), "the window: never held"),
        (115, Some(true), "still in time"),
    ] {
        if let Some(decision) = decide(phase) {
            assert_eq!(decision, expected, "{why}");
        }
    }
    lock_grid_for_test(None);
}

#[test]
fn a_standby_rrls_writes_its_own_frames_only_in_its_slot() {
    let wall = Instant::now();
    lock_grid_for_test(Some((60_000, 0)));
    let mut cap = slotted(SlotOwner::Rrls);
    cap.set_turn_sense(true, wall, Some(60_000));
    assert!(
        !cap.turn_gap_open(wall, Some(60_106)),
        "the station's window"
    );
    assert!(!cap.turn_gap_open(wall, Some(60_000 + RRLS_OPEN_MS - 1)));
    assert!(
        cap.turn_gap_open(wall, Some(60_000 + RRLS_OPEN_MS)),
        "its slot"
    );
    assert!(cap.slot_write_fits(RRLS_SLOT_BYTES as usize, wall, Some(60_000 + RRLS_OPEN_MS)));
    assert!(!cap.slot_write_fits(RRLS_SLOT_BYTES as usize, wall, Some(60_002 + RRLS_OPEN_MS)));
    // Relayed data keeps the RRLS's pacing (not held for a slot).
    cap.set_turn_sense(false, wall, Some(60_106));
    assert!(cap.turn_gap_open(wall, Some(60_106)));
    lock_grid_for_test(None);
}

#[test]
fn a_write_larger_than_the_window_starts_at_its_opening() {
    let wall = Instant::now();
    lock_grid_for_test(Some((40_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    cap.note_air_rx((wall, Some(39_990)));
    // Larger than the window: it takes the opening rather than strand.
    assert!(cap.slot_write_fits(512, wall, Some(40_106)));
    assert!(!cap.slot_write_fits(512, wall, Some(40_110)));
    // Not with an Abort owed.
    cap.set_turn_slot_context(false, true);
    assert!(!cap.slot_write_fits(512, wall, Some(40_306)));
    lock_grid_for_test(None);
    assert!(
        cap.slot_write_fits(512, wall, Some(40_176)),
        "no slot rules"
    );
}

#[test]
fn sticky_abort_copies_go_in_every_window_until_confirmed() {
    use crate::comms::{ABORT_GAP_COPY_WINDOW_MS, AbortGapCopies};
    let mut copies = AbortGapCopies::default();
    copies.note_written(42, b"abort", 1_000);
    // Owners acknowledged it in the SDK: a sticky Abort is not retired.
    copies.retire_unless_sticky(|_| false, true);
    let mut sent = 0;
    let mut t = 1_000;
    while t < 1_000 + 3 * ABORT_GAP_COPY_WINDOW_MS {
        t += 200;
        // A window that already carried the Abort this turn takes no copy.
        assert!(copies.take_due_slot(t, false, true).is_none());
        if copies.take_due_slot(t, true, true).is_some() {
            sent += 1;
        }
    }
    assert_eq!(
        sent,
        3 * ABORT_GAP_COPY_WINDOW_MS / 200,
        "one copy every turn, no cap"
    );
    // Confirmed (every AV-bay board reads Aborted) or Reset: an automatic
    // Abort's window applies, and it is long over.
    assert!(copies.take_due_slot(t + 200, true, false).is_none());
    // Not sticky: retired on acknowledgement as before.
    let mut copies = AbortGapCopies::default();
    copies.note_written(44, b"abort", 0);
    copies.retire_unless_sticky(|_| false, false);
    assert!(copies.take_due_slot(200, true, false).is_none());
}

#[test]
fn the_rrls_repeats_the_station_abort_once_per_turn_while_it_hears_it() {
    use crate::comms::{RRLS_ABORT_REPEAT_HOLD_MS, RrlsAbortRepeat};
    let mut repeat = RrlsAbortRepeat::default();
    repeat.note_heard(9, b"abort", 1_000);
    assert!(repeat.take_due(1_045, 5, false).is_some());
    assert!(repeat.take_due(1_046, 5, false).is_none(), "one per turn");
    // The station's copies keep coming: so do the repeats.
    repeat.note_heard(9, b"abort", 1_200);
    assert!(repeat.take_due(1_245, 6, false).is_some());
    // The AV bay shows the Abort: stop.
    assert!(repeat.take_due(1_445, 7, true).is_none());
    // The station stopped (confirmed or Reset): stop within the hold.
    let mut repeat = RrlsAbortRepeat::default();
    repeat.note_heard(10, b"abort", 0);
    assert!(
        repeat
            .take_due(RRLS_ABORT_REPEAT_HOLD_MS, 1, false)
            .is_some()
    );
    assert!(
        repeat
            .take_due(RRLS_ABORT_REPEAT_HOLD_MS + 1, 2, false)
            .is_none()
    );
}

#[test]
fn the_process_grid_locks_on_beacons_and_network_time() {
    // The process-wide path (grid_now in a running station).
    reset_for_test();
    set_network_time(1_000, 1_800_000_000_000);
    assert_eq!(grid_now_locked(1_100), None, "no beacon yet");
    note_heard(&[0x52, 0x42, 1, 0, BEACON_FLAG_LOCKED, 0xFF], true, 1_020);
    assert_eq!(grid_now_locked(1_106), Some((9_000_000_000, 106)));
    assert_eq!(
        grid_now_locked(1_000 + NET_SAMPLE_MAX_AGE_MS + 1),
        None,
        "network time stale"
    );
    reset_for_test();
}

#[test]
fn a_refused_write_is_retried_by_the_window_opening() {
    let wall = Instant::now();
    lock_grid_for_test(Some((70_000, 0)));
    let cap = slotted(SlotOwner::Station);
    assert_eq!(
        cap.ms_until_own_slot(wall, Some(70_000)),
        Some(10),
        "capped at the usual gap"
    );
    assert_eq!(cap.ms_until_own_slot(wall, Some(70_100)), Some(6));
    assert_eq!(
        cap.ms_until_own_slot(wall, Some(70_150)),
        Some(1),
        "in the window: retry at once"
    );
    assert_eq!(cap.ms_until_own_slot(wall, Some(70_199)), Some(10));
    let rrls = slotted(SlotOwner::Rrls);
    assert_eq!(
        rrls.ms_until_own_slot(wall, Some(70_000 + RRLS_OPEN_MS - 6)),
        Some(6)
    );
    lock_grid_for_test(None);
    assert_eq!(cap.ms_until_own_slot(wall, Some(70_100)), None);
}

#[test]
fn the_first_abort_write_never_goes_out_of_turn_with_the_rules_on() {
    use crate::comms::first_abort_waits_for_gap;
    assert!(
        first_abort_waits_for_gap(true, true, false),
        "taking turns, gap closed: wait for it"
    );
    assert!(!first_abort_waits_for_gap(true, true, true), "the gap: go");
    assert!(
        !first_abort_waits_for_gap(true, false, false),
        "no turns (RF silent, relaying): go"
    );
    assert!(
        !first_abort_waits_for_gap(false, true, false),
        "GS_RADIO_SLOTS=0: out of turn, as before"
    );
}

#[test]
fn the_slot_rules_are_on_unless_turned_off() {
    assert!(slots_enabled_by(None));
    assert!(slots_enabled_by(Some("1")));
    assert!(slots_enabled_by(Some("")));
    for off in ["0", " 0 ", "off", "FALSE", "no"] {
        assert!(!slots_enabled_by(Some(off)), "{off:?}");
    }
}

#[test]
fn the_station_keeps_the_rrls_slot_clear_once_it_hears_an_rrls() {
    reset_for_test();
    assert!(rrls_absent(5_000));
    note_rrls_heard(5_000);
    assert!(!rrls_absent(5_001));
    assert!(!rrls_absent(5_000 + RRLS_ABSENT_HOLD_MS - 1));
    assert!(rrls_absent(5_000 + RRLS_ABSENT_HOLD_MS));
    reset_for_test();
}

#[test]
fn the_declared_link_estimate_follows_the_window_plan() {
    let (shared_rate, shared_latency) = window_link_estimate(false);
    let (alone_rate, alone_latency) = window_link_estimate(true);
    eprintln!(
        "declared: RRLS heard {shared_rate} B/s {shared_latency} us; \
         no RRLS {alone_rate} B/s {alone_latency} us"
    );
    // One write per turn at the window's opening: what the window carries.
    let shared = window_capacity(window(SlotOwner::Station, 1, false));
    assert_eq!(shared_rate, shared * 1000 / GRID_PERIOD_MS);
    // Absent-RRLS reuse: four of five turns run on to 209 ms.
    let alone = window_capacity(window(SlotOwner::Station, 1, true));
    assert!(alone > shared);
    assert_eq!(
        alone_rate,
        (4 * alone + shared) * 1000 / (5 * GRID_PERIOD_MS)
    );
    assert!(alone_latency < shared_latency);
    // The latency is at least the write's own span and at most a turn more.
    assert!(shared_latency >= write_span_us(100));
    assert!(shared_latency <= write_span_us(100) + GRID_PERIOD_MS * 1000);
    // A lossy link: rate over ETX, a turn per expected retransmission.
    let (rate, latency) = link_estimate(false, 2.0);
    assert_eq!(rate, (shared_rate as f64 / 2.0).round() as u64);
    assert_eq!(u64::from(latency), shared_latency + GRID_PERIOD_MS * 1000);
    // Re-declared only when the plan or the link quality moved.
    assert!(link_estimate_stale(None, true, 1.0));
    assert!(!link_estimate_stale(Some((true, 1.0)), true, 1.05));
    assert!(link_estimate_stale(Some((true, 1.0)), true, 1.2));
    assert!(link_estimate_stale(Some((true, 1.0)), false, 1.0));
}

#[test]
fn fec_repairs_fit_the_window_and_never_cost_the_abort() {
    let wall = Instant::now();
    lock_grid_for_test(Some((50_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    cap.note_air_rx((wall, Some(49_990)));
    cap.set_turn_slot_context(false, false);
    // Early in the window a bundle and its repair fit, and the Abort pair
    // still fits behind both.
    assert!(cap.repair_fits(120, 120 + 80, wall, Some(50_106)));
    // Never past the window's deadline (no oversize exception for repairs).
    assert!(!cap.repair_fits(120, 120 + 400, wall, Some(50_106)));
    assert!(!cap.repair_fits(40, 40 + 80, wall, Some(50_160)));
    // Never while an Abort is owed and not yet written this turn.
    cap.set_turn_slot_context(false, true);
    assert!(!cap.repair_fits(0, 80, wall, Some(50_106)));
    assert!(!cap.repair_fits(0, 80, wall, Some(50_150)));
    cap.set_turn_slot_context(false, false);
    // Never closing the safety slot: find a frame after which the Abort pair
    // just still fits; a repair behind it that would push the pair past the
    // shared deadline is refused, though the window would hold it.
    let pair_fits_after = |bytes: usize| {
        let mut c = slotted(SlotOwner::Station);
        c.note_air_rx((wall, Some(49_990)));
        c.set_turn_slot_context(false, false);
        c.committed(wall, Some(50_106), bytes);
        c.safety_slot_open(wall, Some(50_106))
    };
    let mut found = false;
    for base in (20..200).step_by(4) {
        if !pair_fits_after(base) {
            break;
        }
        let pair_fits_after_repair = pair_fits_after(base + 60);
        if !pair_fits_after_repair {
            assert!(
                !cap.repair_fits(base, base + 60, wall, Some(50_106)),
                "a repair behind {base} B would close the safety slot"
            );
            found = true;
            break;
        }
    }
    assert!(found, "a frame size at the safety slot's edge exists");
    // Off the grid: no repairs at all.
    lock_grid_for_test(None);
    assert!(!cap.repair_fits(0, 80, wall, Some(50_120)));
}

#[test]
fn the_fec_flush_runs_at_the_end_of_the_window() {
    let wall = Instant::now();
    lock_grid_for_test(Some((60_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    cap.note_air_rx((wall, Some(59_990)));
    cap.set_turn_slot_context(false, false);
    let bytes = crate::comms::radio_fec::FLUSH_REPAIR_BYTES;
    let lead = crate::comms::radio_fec::FLUSH_LEAD_MS;
    let latest = (STATION_DEADLINE_MS * 1000 - write_span_us(bytes as u64)) / 1000;
    assert!(
        latest >= STATION_OPEN_MS,
        "a bundle's repair fits the window"
    );
    // Not before the window opens, nor after the latest check.
    assert!(
        cap.window_end_turn(bytes, lead, wall, Some(60_105))
            .is_none()
    );
    assert!(
        cap.window_end_turn(bytes, lead, wall, Some(60_000 + latest))
            .is_some()
    );
    assert!(
        cap.window_end_turn(bytes, lead, wall, Some(60_001 + latest))
            .is_none()
    );
    // Small repairs wait for the end of a longer window (no RRLS heard, not
    // a join turn: turn 301).
    cap.set_turn_slot_context(true, false);
    assert!(cap.window_end_turn(40, lead, wall, Some(60_306)).is_none());
    let alone_latest = (STATION_ALONE_DEADLINE_MS * 1000 - write_span_us(40)) / 1000;
    assert!(
        cap.window_end_turn(40, lead, wall, Some(60_200 + alone_latest))
            .is_some()
    );
    cap.set_turn_slot_context(false, false);
    // Not while an Abort is owed.
    cap.set_turn_slot_context(false, true);
    assert!(
        cap.window_end_turn(bytes, lead, wall, Some(60_000 + latest))
            .is_none()
    );
    lock_grid_for_test(None);
}
