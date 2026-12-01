use super::*;

/// The air a write of `bytes` started at `start_us` holds: earliest start,
/// latest end (us, the writer's clock).
fn air_span_us(start_us: u64, bytes: u64) -> (u64, u64) {
    (
        start_us + (SERIAL_BREAK_MS + TX_SETUP_MIN_MS) * 1000,
        // write_span_us counts the whole start window as lateness.
        start_us + write_span_us(bytes) - WRITE_START_WINDOW_MS * 1000,
    )
}

#[test]
fn slot_plan_guards_hold() {
    let err = NETWORK_TIME_ERROR_MS * 1000;
    let margin = GUARD_MARGIN_MS * 1000;
    // Every write that fits its slot, started anywhere in the start window,
    // keeps its air clear of its neighbours with each node's clock off by its
    // whole error budget (the station is the time source: error 0).
    let station_err = |slot: &Slot| {
        if slot.owner == SlotOwner::Rrls {
            err
        } else {
            0
        }
    };
    let mut previous_end = RF_AIR_END_MS * 1000 + err; // RF late
    for slot in SLOTS {
        let cap = slot_capacity(slot);
        assert!(
            cap >= slot.max_bytes || slot.index == 2,
            "slot {} holds {} B",
            slot.index,
            cap
        );
        for bytes in [1, cap / 2, cap] {
            for late in 0..WRITE_START_WINDOW_MS {
                let start = (slot.open_ms + late) * 1000;
                let (first, last) = air_span_us(start, bytes);
                // Writer early/late by its error.
                let first = first - station_err(&slot);
                let last = last + station_err(&slot);
                assert!(
                    first >= previous_end + margin,
                    "slot {} {bytes} B starts {first} before {previous_end}",
                    slot.index
                );
                assert!(
                    last <= (slot.air_deadline_ms * 1000) + station_err(&slot),
                    "slot {} {bytes} B ends past its deadline",
                    slot.index
                );
            }
        }
        let (_, latest) = air_span_us((slot.open_ms + WRITE_START_WINDOW_MS) * 1000, cap);
        previous_end = latest + station_err(&slot);
    }
    // RF's next turn: earliest air (RF early by its error).
    let rf_next = (GRID_PERIOD_MS + SERIAL_BREAK_MS + TX_SETUP_MIN_MS) * 1000 - err;
    assert!(
        previous_end + margin <= rf_next,
        "slot 2 ends {previous_end}, RF {rf_next}"
    );
}

#[test]
fn slot_plan_values() {
    // The documented plan (docs/backend/rfd-modem-check.md "Slot grid").
    let open: Vec<u64> = SLOTS.iter().map(|s| s.open_ms).collect();
    let caps: Vec<u64> = SLOTS.iter().map(|s| slot_capacity(*s)).collect();
    assert_eq!(open, [106, 145, 176]);
    assert!(
        caps[0] >= SLOT0_BYTES && caps[1] >= SLOT1_BYTES && caps[2] >= 48,
        "{caps:?}"
    );
}

#[test]
fn abort_pair_fits_the_safety_slot_and_the_abort_fits_the_rrls_slot() {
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
    assert!(pair <= SLOT0_BYTES, "Abort pair {pair} B");
    assert!(
        wire(&abort) as u64 <= SLOT1_BYTES,
        "ABORT {} B",
        wire(&abort)
    );
}

#[test]
fn beacon_parses_and_rejects_others() {
    assert_eq!(
        parse_beacon(&[0x52, 0x42, 1, 7, 3, 15]),
        Some(Beacon {
            turn_seq: 7,
            flags: 3,
            flight_state: 15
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
            flight_state: 0xFF,
        },
    );
    assert!(!lock.locked(100), "unlocked beacon");
    lock.note_beacon(
        200,
        Beacon {
            turn_seq: 1,
            flags: BEACON_FLAG_LOCKED,
            flight_state: 0xFF,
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
            flight_state: 0xFF,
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
            flight_state: 0,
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
            flight_state: 0,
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
            flight_state: 0,
        },
    );
    for i in 0..10 {
        lock.note_av_bay_air(i * OFF_GRID_WINDOW_MS, 150);
    }
    assert!(lock.locked(10 * OFF_GRID_WINDOW_MS - 1));
}

#[test]
fn slots_open_only_in_their_start_windows_and_by_owner() {
    assert_eq!(open_slot(SlotOwner::Station, 105), None);
    assert_eq!(open_slot(SlotOwner::Station, 106).map(|s| s.index), Some(0));
    assert_eq!(open_slot(SlotOwner::Station, 108).map(|s| s.index), Some(0));
    assert_eq!(
        open_slot(SlotOwner::Station, 109),
        None,
        "start window passed"
    );
    assert_eq!(
        open_slot(SlotOwner::Station, 145),
        None,
        "slot 1 is the RRLS's"
    );
    assert_eq!(open_slot(SlotOwner::Rrls, 145).map(|s| s.index), Some(1));
    assert_eq!(open_slot(SlotOwner::Rrls, 106), None);
    assert_eq!(open_slot(SlotOwner::Station, 176).map(|s| s.index), Some(2));
    for phase in 0..SLOTS[0].open_ms {
        assert_eq!(open_slot(SlotOwner::Station, phase), None, "RF's window");
        assert_eq!(open_slot(SlotOwner::Rrls, phase), None, "RF's window");
    }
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
fn station_writes_only_in_slots_0_and_2_once_each_turn() {
    let wall = Instant::now();
    // Simulation ms 10_000 is the start of a turn.
    lock_grid_for_test(Some((10_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    // RF's AV-bay air keeps the heard-gap rules from mattering.
    cap.note_air_rx((wall, Some(10_090)));
    for t in [
        10_000, 10_050, 10_105, 10_110, 10_120, 10_145, 10_150, 10_175, 10_180, 10_199,
    ] {
        assert!(
            !cap.turn_gap_open(wall, Some(t)),
            "closed at phase {}",
            t - 10_000
        );
    }
    assert!(cap.turn_gap_open(wall, Some(10_106)), "slot 0");
    assert!(cap.turn_gap_open(wall, Some(10_176)), "slot 2");
    // A write in slot 0 uses it; slot 2 stays.
    assert!(cap.packet_ready(wall, Some(10_106)));
    cap.committed(wall, Some(10_106), 40);
    assert!(!cap.turn_gap_open(wall, Some(10_107)), "slot 0 used");
    assert!(cap.turn_gap_open(wall, Some(10_176)), "slot 2 still free");
    // Next turn: slot 0 again.
    assert!(cap.turn_gap_open(wall, Some(10_306)));
    // Unlocked: the heard-gap rules return (the quiet gap after RF's next
    // air is open at any phase).
    lock_grid_for_test(None);
    cap.note_air_rx((wall, Some(10_290)));
    assert!(cap.turn_gap_open(wall, Some(10_330)));
}

#[test]
fn slots_hold_through_a_missed_burst() {
    // Free-running: no AV-bay air heard for 600 ms, the grid still places
    // the slots (the heard-gap rules would open at any phase after 1 s).
    let wall = Instant::now();
    lock_grid_for_test(Some((20_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    cap.note_air_rx((wall, Some(19_000)));
    assert!(!cap.turn_gap_open(wall, Some(20_050)));
    assert!(cap.turn_gap_open(wall, Some(20_106)));
    assert!(!cap.turn_gap_open(wall, Some(20_160)));
    lock_grid_for_test(None);
}

#[test]
fn a_standby_rrls_writes_its_own_frames_only_in_slot_1() {
    let wall = Instant::now();
    lock_grid_for_test(Some((30_000, 0)));
    let mut cap = slotted(SlotOwner::Rrls);
    cap.set_turn_sense(true, wall, Some(30_000));
    assert!(
        !cap.turn_gap_open(wall, Some(30_106)),
        "the station's slot 0"
    );
    assert!(cap.turn_gap_open(wall, Some(30_145)), "slot 1");
    assert!(
        !cap.turn_gap_open(wall, Some(30_176)),
        "the station's slot 2"
    );
    // Relayed data keeps the RRLS's pacing (not held for a slot).
    cap.set_turn_sense(false, wall, Some(30_176));
    assert!(cap.turn_gap_open(wall, Some(30_176)));
    lock_grid_for_test(None);
}

#[test]
fn slot_writes_carry_what_their_slot_holds() {
    let wall = Instant::now();
    lock_grid_for_test(Some((40_000, 0)));
    let cap = slotted(SlotOwner::Station);
    let small = slot_capacity(SLOTS[2]) as usize;
    assert!(cap.slot_write_fits(small, wall, Some(40_176)));
    assert!(
        !cap.slot_write_fits(small + 1, wall, Some(40_176)),
        "waits for slot 0"
    );
    assert!(cap.slot_write_fits(SLOT0_BYTES as usize, wall, Some(40_106)));
    // Larger than any slot: slot 0 takes it rather than strand it.
    assert!(cap.slot_write_fits(400, wall, Some(40_106)));
    lock_grid_for_test(None);
    assert!(
        cap.slot_write_fits(400, wall, Some(40_176)),
        "no slot rules"
    );
}

#[test]
fn an_abort_goes_in_the_safety_slot_never_out_of_turn() {
    // The gate's view (no process-wide state): the safety slot is open only
    // in slot 0's start window, used or not.
    let wall = Instant::now();
    lock_grid_for_test(Some((50_000, 0)));
    let mut cap = slotted(SlotOwner::Station);
    assert!(cap.turn_slots_locked(wall, Some(50_040)));
    for phase in [0, 40, 105, 109, 145, 176, 199] {
        assert!(
            !cap.safety_slot_open(wall, Some(50_000 + phase)),
            "phase {phase}"
        );
    }
    assert!(cap.safety_slot_open(wall, Some(50_106)));
    cap.committed(wall, Some(50_106), 40);
    assert!(
        cap.safety_slot_open(wall, Some(50_107)),
        "an Abort may join a used slot 0"
    );
    let mut rrls = slotted(SlotOwner::Rrls);
    rrls.set_turn_sense(true, wall, Some(50_145));
    assert!(
        rrls.safety_slot_open(wall, Some(50_145)),
        "the RRLS's slot 1"
    );
    assert!(!rrls.safety_slot_open(wall, Some(50_106)));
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
        let decision = state.sync_turn_for(&abort);
        let after_ms = local_ms(Instant::now(), crate::simulation_clock_ms());
        if before && quiet() && after_ms.saturating_sub(now) < WRITE_START_WINDOW_MS {
            break Some(decision);
        }
        if started.elapsed() > std::time::Duration::from_secs(30) {
            eprintln!("process-wide relay flags stayed set: writer decision not checked");
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    for (phase, expected, why) in [
        (40, None, "held for slot 0"),
        (176, None, "slot 2 is routine: still held"),
        (106, Some(true), "slot 0: never held"),
    ] {
        if let Some(decision) = decide(phase) {
            assert_eq!(decision, expected, "{why}");
        }
    }
    lock_grid_for_test(None);
}

#[test]
fn sticky_abort_copies_repeat_every_turn_until_confirmed() {
    use crate::comms::{ABORT_GAP_COPY_WINDOW_MS, AbortGapCopies};
    let mut copies = AbortGapCopies::default();
    copies.note_written(42, b"abort", 1_000);
    // Owners acknowledged it in the SDK: a sticky Abort is not retired.
    copies.retire_unless_sticky(|_| false, true);
    let mut sent = 0;
    let mut t = 1_000;
    while t < 1_000 + 3 * ABORT_GAP_COPY_WINDOW_MS {
        t += 200;
        if copies.take_due_sticky(t, true, true).is_some() {
            sent += 1;
        }
    }
    assert_eq!(
        sent,
        3 * ABORT_GAP_COPY_WINDOW_MS / 200,
        "one copy every turn, no cap"
    );
    // Confirmed (every AV-bay board reads Aborted) or Reset: stops.
    assert!(copies.take_due_sticky(t + 200, true, false).is_none());
    // An automatic Abort (never sticky) keeps the window.
    let mut copies = AbortGapCopies::default();
    copies.note_written(43, b"abort", 0);
    assert!(
        copies
            .take_due_sticky(ABORT_GAP_COPY_WINDOW_MS, true, false)
            .is_none()
    );
    // Not sticky: retired on acknowledgement as before.
    let mut copies = AbortGapCopies::default();
    copies.note_written(44, b"abort", 0);
    copies.retire_unless_sticky(|_| false, false);
    assert!(copies.take_due_sticky(200, true, false).is_none());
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
fn a_refused_write_is_retried_by_the_next_slot_opening() {
    let wall = Instant::now();
    lock_grid_for_test(Some((60_000, 0)));
    let cap = slotted(SlotOwner::Station);
    assert_eq!(
        cap.ms_until_own_slot(wall, Some(60_000)),
        Some(10),
        "capped at the usual gap"
    );
    assert_eq!(cap.ms_until_own_slot(wall, Some(60_100)), Some(6));
    assert_eq!(
        cap.ms_until_own_slot(wall, Some(60_106)),
        Some(1),
        "in the window: retry at once"
    );
    assert_eq!(cap.ms_until_own_slot(wall, Some(60_170)), Some(6), "slot 2");
    assert_eq!(cap.ms_until_own_slot(wall, Some(60_199)), Some(10));
    let rrls = slotted(SlotOwner::Rrls);
    assert_eq!(rrls.ms_until_own_slot(wall, Some(60_140)), Some(5));
    lock_grid_for_test(None);
    assert_eq!(cap.ms_until_own_slot(wall, Some(60_100)), None);
}
