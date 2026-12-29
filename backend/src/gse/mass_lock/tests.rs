//! The fill mass lock by itself: when it locks and releases, missing and
//! frozen readings, the ignore switch and the restart.
use super::*;

/// A live cell never repeats its exact value (a repeated one is frozen).
fn wobble(t: u64) -> f32 {
    (t % 7) as f32 * 0.001
}

/// Valid readings of `kg` until the lock trips, from `t` at 20 Hz.
fn trip(lock: &mut MassLock, t: u64, kg: f32) {
    for i in 0..u64::from(TRIP_COUNT) {
        lock.observe(t + i * 50, Some(kg));
    }
    assert!(lock.locked());
}

fn feed(lock: &mut MassLock, from: u64, to: u64, step: u64, kg: impl Fn(u64) -> f32) {
    let mut t = from;
    while t <= to {
        lock.observe(t, Some(kg(t)));
        t += step;
    }
}

#[test]
fn locks_on_three_readings_in_a_row_and_a_release_only_allows_nitrous_again() {
    let mut lock = MassLock::default();
    assert_eq!(lock.observe(0, Some(8.89)), Change::None);
    assert_eq!(
        lock.observe(50, Some(8.9)),
        Change::None,
        "one reading is not a crossing"
    );
    assert_eq!(lock.observe(100, Some(8.95)), Change::None);
    assert_eq!(
        lock.observe(150, Some(9.0)),
        Change::Locked,
        "the third in a row"
    );
    assert!(lock.refuses_open());
    // Between release and limit: stays locked however long.
    feed(&mut lock, 200, 20_000, 50, |t| 8.75 + wobble(t));
    assert!(lock.locked() && !lock.release_ready());
    // Below the release level, but not for 3 s.
    feed(&mut lock, 20_050, 22_950, 50, |t| 8.5 + wobble(t));
    assert!(!lock.release_ready());
    // One reading at the limit's side of the release level starts it again.
    lock.observe(23_000, Some(8.71));
    feed(&mut lock, 23_050, 26_000, 50, |t| 8.5 + wobble(t));
    assert!(
        !lock.release_ready(),
        "3 s are counted from the last reading at 8.7 kg or more"
    );
    assert_eq!(lock.observe(26_100, Some(8.5)), Change::ReleaseReady);
    // The release only allows it: Nitrous stays locked for a minute more.
    feed(&mut lock, 26_150, 86_150, 50, |t| 8.5 + wobble(t));
    assert!(lock.locked() && lock.refuses_open() && lock.release_ready());
    // Back above the release level: no longer ready, and reopen is refused.
    lock.observe(86_200, Some(8.8));
    assert!(!lock.release_ready());
    assert!(!lock.reopen(86_200));
    assert!(lock.locked());
    feed(&mut lock, 86_250, 89_400, 50, |t| 8.5 + wobble(t));
    assert!(lock.release_ready());
    assert!(lock.reopen(89_400), "the operator allows Nitrous again");
    assert!(!lock.locked() && !lock.refuses_open());
    assert!(!lock.reopen(89_400), "nothing to reopen");
}

#[test]
fn a_single_spike_or_noise_does_not_trip_and_a_real_crossing_trips_at_once() {
    // Recorded-like noise: 8.80 kg with +-0.08 kg, one 0.36 kg spike every
    // second, 20 Hz for two minutes.
    let mut lock = MassLock::default();
    for i in 0..2_400u64 {
        let noise = ((i * 7919) % 17) as f32 / 16.0 * 0.16 - 0.08;
        let spike = if i % 20 == 10 { 0.36 } else { 0.0 };
        lock.observe(i * 50, Some(8.80 + noise + spike));
    }
    assert!(!lock.locked(), "noise and single spikes do not trip it");
    // Two spikes in a row still do not.
    lock.observe(120_000, Some(9.2));
    lock.observe(120_050, Some(9.2001));
    lock.observe(120_100, Some(8.8));
    assert!(!lock.locked());
    // A real crossing at the fastest modelled fill rate (0.47 kg/s, 20 Hz):
    // locked on the third reading above, at most 0.05 kg past the limit.
    let mut lock = MassLock::default();
    let mut kg = 8.5f32;
    let mut t = 0;
    let mut first_above = None;
    while !lock.locked() {
        lock.observe(t, Some(kg));
        if kg >= FILL_MASS_LIMIT_KG && first_above.is_none() {
            first_above = Some(kg);
        }
        kg += 0.47 * 0.05;
        t += 50;
    }
    let locked_at = kg - 0.47 * 0.05;
    let first = first_above.unwrap();
    assert!(locked_at - first <= 0.05 + 1e-4, "{first} -> {locked_at}");
    assert!(locked_at - FILL_MASS_LIMIT_KG <= 0.075, "{locked_at}");
}

#[test]
fn railed_out_of_range_or_frozen_values_count_neither_way() {
    let mut lock = MassLock::default();
    lock.observe(0, Some(9.0));
    lock.observe(50, Some(9.01));
    // Railed, non-finite and out-of-range values between them change nothing.
    for (i, v) in [f32::INFINITY, f32::NAN, 75.0, -20.0]
        .into_iter()
        .enumerate()
    {
        assert_eq!(lock.observe(60 + i as u64, Some(v)), Change::None);
    }
    assert!(!lock.locked());
    assert_eq!(lock.reading(70), Some(9.01), "the last valid reading stays");
    assert_eq!(
        lock.observe(100, Some(9.02)),
        Change::Locked,
        "they did not reset the count"
    );
    // Only out-of-range values: the reading goes stale, nothing releases.
    let mut locked = MassLock::default();
    trip(&mut locked, 0, 9.0);
    for t in (200..60_000).step_by(50) {
        locked.observe(t, Some(f32::INFINITY));
    }
    assert!(locked.locked() && !locked.release_ready());
    assert!(!locked.watched(60_000));
    // Locked, then the cell freezes below the release level: frozen readings
    // do not count toward the release.
    let mut frozen = MassLock::default();
    trip(&mut frozen, 0, 9.0);
    feed(&mut frozen, 150, 10_000, 50, |_| 8.0);
    assert!(frozen.frozen(10_000));
    assert!(frozen.locked() && !frozen.release_ready());
    // A cell that jumps above the limit and sticks there trips on its third
    // reading, long before it could be judged frozen (stuck high fails safe).
    let mut stuck = MassLock::default();
    feed(&mut stuck, 0, 4_000, 50, |_| 4.25);
    assert!(stuck.frozen(4_000));
    feed(&mut stuck, 4_050, 4_100, 50, |_| 9.5);
    assert!(!stuck.locked(), "two readings");
    stuck.observe(4_150, Some(9.5));
    assert!(stuck.locked(), "the third");
}

#[test]
fn a_gap_in_the_readings_starts_the_release_time_again() {
    let mut lock = MassLock::default();
    trip(&mut lock, 0, 9.2);
    feed(&mut lock, 100, 2_000, 100, |t| 1.0 + wobble(t));
    // 1.5 s without a reading, then 2 s of readings: not 3 s without a gap.
    feed(&mut lock, 3_500, 5_500, 100, |t| 1.0 + wobble(t));
    assert!(!lock.release_ready());
    feed(&mut lock, 5_600, 6_600, 100, |t| 1.0 + wobble(t));
    assert!(lock.release_ready());
}

#[test]
fn a_missing_reading_keeps_the_lock_as_it_was() {
    let mut lock = MassLock::default();
    trip(&mut lock, 0, 9.0);
    for t in (100..60_000).step_by(100) {
        lock.observe(t, None);
    }
    assert!(lock.locked(), "locked stays locked");
    assert!(!lock.watched(60_000));
    let mut free = MassLock::default();
    free.observe(0, None);
    assert!(!free.locked(), "unlocked stays unlocked, only not watched");
    assert!(!free.watched(0));
    assert!(free.reading(0).is_none());
    // A reading older than 2 s is none.
    free.observe(0, Some(3.0));
    assert_eq!(free.reading(2_000), Some(3.0));
    assert_eq!(free.reading(2_001), None);
}

#[test]
fn a_frozen_low_reading_never_releases_the_lock() {
    let mut lock = MassLock::default();
    trip(&mut lock, 0, 9.0);
    // The same exact value, 20 per second, for a minute.
    feed(&mut lock, 100, 60_000, 50, |_| 4.25);
    assert!(lock.locked());
    assert!(lock.frozen(60_000));
    assert!(!lock.watched(60_000));
    // Live readings that move release it.
    feed(&mut lock, 60_050, 63_200, 50, |t| {
        4.0 + (t % 7) as f32 * 0.01
    });
    assert!(lock.release_ready());
    assert!(lock.watched(63_200));
}

#[test]
fn the_ignore_switch_removes_only_the_lock_and_ends_on_request() {
    let mut lock = MassLock::default();
    trip(&mut lock, 0, 9.1);
    assert!(lock.refuses_open());
    assert!(lock.ignore(Some("op".into()), 1_700_000_000_000, 110));
    assert!(!lock.ignore(Some("other".into()), 1, 110), "already on");
    let ignore = lock.ignored().unwrap().clone();
    assert_eq!(ignore.by.as_deref(), Some("op"));
    assert_eq!(ignore.reading_kg, Some(9.1));
    assert!(
        lock.locked(),
        "the lock itself stays: only its effect is off"
    );
    assert!(!lock.refuses_open());
    assert!(!lock.close_due(true, IDLE));
    assert!(lock.end_ignore());
    assert!(!lock.end_ignore());
    assert!(lock.refuses_open());
}

const IDLE: Delivery = Delivery {
    idle: true,
    close_pending: false,
    gave_up: 0,
};

#[test]
fn one_close_per_lock_waits_for_any_close_on_its_way() {
    let mut lock = MassLock::default();
    trip(&mut lock, 0, 9.0);
    assert!(
        !lock.close_due(false, IDLE),
        "nothing open, nothing to close"
    );
    let busy = Delivery {
        idle: false,
        ..IDLE
    };
    assert!(
        !lock.close_due(true, busy),
        "SEDSnet holds an actuator command: a close may be on its way"
    );
    let operator_close = Delivery {
        close_pending: true,
        ..IDLE
    };
    assert!(
        !lock.close_due(true, operator_close),
        "an operator close or Cancel waits for its report"
    );
    assert!(lock.close_due(true, IDLE), "the first close");
    lock.close_sent(0, 0);
    // Delivered (idle, nothing given up, board present): never again, even
    // with Nitrous still reading open (a stuck valve or limit switch).
    for _ in 0..100 {
        lock.note_report(true);
        assert!(!lock.close_due(true, IDLE));
    }
}

#[test]
fn one_more_close_only_after_sedsnet_gave_up_or_the_board_was_away() {
    let mut lock = MassLock::default();
    trip(&mut lock, 0, 9.0);
    lock.close_sent(0, 4);
    assert!(!lock.close_due(true, Delivery { gave_up: 4, ..IDLE }));
    assert!(
        !lock.close_due(
            true,
            Delivery {
                gave_up: 5,
                idle: false,
                ..IDLE
            }
        ),
        "still delivering"
    );
    assert!(lock.close_due(true, Delivery { gave_up: 5, ..IDLE }));
    lock.close_sent(10, 5);
    assert!(
        !lock.close_due(true, Delivery { gave_up: 9, ..IDLE }),
        "never a third"
    );
    lock.note_report(false);
    assert!(!lock.close_due(true, Delivery { gave_up: 9, ..IDLE }));

    // The board away after the first close: one more when it is back.
    let mut lock = MassLock::default();
    trip(&mut lock, 0, 9.0);
    lock.close_sent(0, 0);
    lock.note_report(false);
    lock.note_report(true);
    assert!(lock.close_due(true, IDLE));
    lock.close_sent(1, 0);
    lock.note_report(false);
    assert!(!lock.close_due(true, IDLE), "never a third");

    // A new lock (released, locked again) starts again.
    let mut lock = MassLock::default();
    trip(&mut lock, 0, 9.0);
    lock.close_sent(0, 0);
    for t in 200..5_000u64 {
        lock.observe(t, Some(8.0 + wobble(t)));
    }
    assert!(lock.reopen(4_999));
    trip(&mut lock, 5_001, 9.0);
    assert!(lock.close_due(true, IDLE));
}

#[test]
fn a_lock_survives_a_restart_and_a_damaged_file_locks() {
    let dir = std::env::temp_dir().join(format!("mass-lock-{}", rand::random::<u64>()));
    let path = dir.join("fill_mass_lock.json");
    let mut before = MassLock::default();
    before.set_path_for_test(path.clone());
    trip(&mut before, 0, 9.0);
    before.set_filled_for_test(true);
    before.ignore(None, 1, 0);
    let mut after = MassLock::default();
    after.restore(path.clone());
    assert!(after.locked());
    assert!(after.filled(), "a fill since the checkout is kept");
    assert!(after.ignored().is_none(), "the switch is never kept");
    feed(&mut after, 0, 3_100, 100, |t| 0.5 + wobble(t));
    assert!(after.locked(), "a release alone does not unlock");
    let mut still = MassLock::default();
    still.restore(path.clone());
    assert!(still.locked(), "nor is it kept as an unlock");
    assert!(after.reopen(3_100));
    let mut again = MassLock::default();
    again.restore(path.clone());
    assert!(!again.locked(), "the operator's reopen is kept");
    std::fs::write(&path, b"{not json").unwrap();
    let mut damaged = MassLock::default();
    damaged.restore(path.clone());
    assert!(damaged.locked());
    let mut fresh = MassLock::default();
    fresh.restore(dir.join("missing.json"));
    assert!(!fresh.locked());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_window_holds_the_last_three_seconds() {
    let mut lock = MassLock::default();
    feed(&mut lock, 0, 10_000, 100, |t| t as f32 / 1000.0);
    let values: Vec<f32> = lock.window(10_000).collect();
    assert!(values.iter().all(|v| *v >= 7.0), "{values:?}");
    assert!(values.len() >= 30);
    lock.observe(10_100, None);
    assert_eq!(lock.window(10_100).count(), 0);
}

/// Review M1: the release allows Nitrous again only while the cell is still
/// watched. Silence, a railed value or a frozen reading withdraw it.
#[test]
fn a_release_needs_the_cell_still_watched() {
    let ready = || {
        let mut lock = MassLock::default();
        trip(&mut lock, 0, 9.0);
        feed(&mut lock, 200, 3_400, 50, |t| 8.0 + wobble(t));
        assert!(lock.release_ready() && lock.may_reopen(3_400));
        lock
    };
    // The cell goes silent: 2 s later nothing is watched, no reopen.
    let mut silent = ready();
    assert!(silent.may_reopen(5_300));
    assert!(!silent.may_reopen(5_500), "the last reading is stale");
    assert!(!silent.reopen(5_500));
    assert!(silent.locked());
    // A missing reading (uncalibrated) withdraws the release.
    let mut missing = ready();
    missing.observe(3_450, None);
    assert!(!missing.release_ready() && !missing.reopen(3_450));
    // A railed value withdraws it, and the 3 s start again.
    let mut railed = ready();
    railed.observe(3_450, Some(1.0e6));
    assert!(!railed.release_ready() && !railed.reopen(3_450));
    feed(&mut railed, 3_500, 6_400, 50, |t| 8.0 + wobble(t));
    assert!(!railed.release_ready(), "not 3 s since the railed value");
    feed(&mut railed, 6_450, 6_600, 50, |t| 8.0 + wobble(t));
    assert!(railed.release_ready() && railed.reopen(6_600));
    // A reading that freezes below the release level withdraws it.
    let mut frozen = ready();
    feed(&mut frozen, 3_450, 7_000, 50, |_| 8.0);
    assert!(frozen.frozen(7_000));
    assert!(!frozen.may_reopen(7_000) && !frozen.reopen(7_000));
}
