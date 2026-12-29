//! The fill mass lock by itself: when it locks and releases, missing and
//! frozen readings, the ignore switch and the restart.
use super::*;

/// A live cell never repeats its exact value (a repeated one is frozen).
fn wobble(t: u64) -> f32 {
    (t % 7) as f32 * 0.001
}

fn feed(lock: &mut MassLock, from: u64, to: u64, step: u64, kg: impl Fn(u64) -> f32) {
    let mut t = from;
    while t <= to {
        lock.observe(t, Some(kg(t)));
        t += step;
    }
}

#[test]
fn locks_at_the_limit_and_releases_only_after_a_steady_drop() {
    let mut lock = MassLock::default();
    assert_eq!(lock.observe(0, Some(8.89)), Change::None);
    assert!(!lock.locked());
    assert_eq!(lock.observe(50, Some(8.9)), Change::Locked);
    assert!(lock.refuses_open());
    // Between release and limit: stays locked however long.
    feed(&mut lock, 100, 20_000, 50, |t| 8.75 + wobble(t));
    assert!(lock.locked());
    // Below the release level, but not for 3 s.
    feed(&mut lock, 20_050, 22_950, 50, |t| 8.5 + wobble(t));
    assert!(lock.locked());
    // One reading at the limit's side of the release level starts it again.
    lock.observe(23_000, Some(8.71));
    feed(&mut lock, 23_050, 26_000, 50, |t| 8.5 + wobble(t));
    assert!(
        lock.locked(),
        "3 s are counted from the last reading at 8.7 kg or more"
    );
    assert_eq!(lock.observe(26_100, Some(8.5)), Change::Released);
    assert!(!lock.refuses_open());
}

#[test]
fn a_gap_in_the_readings_starts_the_release_time_again() {
    let mut lock = MassLock::default();
    lock.observe(0, Some(9.2));
    feed(&mut lock, 100, 2_000, 100, |t| 1.0 + wobble(t));
    // 1.5 s without a reading, then 2 s of readings: not 3 s without a gap.
    feed(&mut lock, 3_500, 5_500, 100, |t| 1.0 + wobble(t));
    assert!(lock.locked());
    feed(&mut lock, 5_600, 6_600, 100, |t| 1.0 + wobble(t));
    assert!(!lock.locked());
}

#[test]
fn a_missing_reading_keeps_the_lock_as_it_was() {
    let mut lock = MassLock::default();
    lock.observe(0, Some(9.0));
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
    lock.observe(0, Some(9.0));
    // The same exact value, 20 per second, for a minute.
    feed(&mut lock, 100, 60_000, 50, |_| 4.25);
    assert!(lock.locked());
    assert!(lock.frozen(60_000));
    assert!(!lock.watched(60_000));
    // Live readings that move release it.
    feed(&mut lock, 60_050, 63_200, 50, |t| {
        4.0 + (t % 7) as f32 * 0.01
    });
    assert!(!lock.locked());
    assert!(lock.watched(63_200));
}

#[test]
fn the_ignore_switch_removes_only_the_lock_and_ends_on_request() {
    let mut lock = MassLock::default();
    lock.observe(0, Some(9.1));
    assert!(lock.refuses_open());
    assert!(lock.ignore(Some("op".into()), 1_700_000_000_000, 10));
    assert!(!lock.ignore(Some("other".into()), 1, 10), "already on");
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
    lock.observe(0, Some(9.0));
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
    lock.observe(0, Some(9.0));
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
    lock.observe(0, Some(9.0));
    lock.close_sent(0, 0);
    lock.note_report(false);
    lock.note_report(true);
    assert!(lock.close_due(true, IDLE));
    lock.close_sent(1, 0);
    lock.note_report(false);
    assert!(!lock.close_due(true, IDLE), "never a third");

    // A new lock (released, locked again) starts again.
    let mut lock = MassLock::default();
    for t in 0..5_000u64 {
        lock.observe(t, Some(if t == 0 { 9.0 } else { 8.0 + wobble(t) }));
    }
    assert!(!lock.locked());
    lock.observe(5_001, Some(9.0));
    assert!(lock.close_due(true, IDLE));
}

#[test]
fn a_lock_survives_a_restart_and_a_damaged_file_locks() {
    let dir = std::env::temp_dir().join(format!("mass-lock-{}", rand::random::<u64>()));
    let path = dir.join("fill_mass_lock.json");
    let mut before = MassLock::default();
    before.set_path_for_test(path.clone());
    before.observe(0, Some(9.0));
    before.ignore(None, 1, 0);
    let mut after = MassLock::default();
    after.restore(path.clone());
    assert!(after.locked());
    assert!(after.ignored().is_none(), "the switch is never kept");
    feed(&mut after, 0, 3_100, 100, |t| 0.5 + wobble(t));
    assert!(!after.locked());
    let mut again = MassLock::default();
    again.restore(path.clone());
    assert!(!again.locked(), "a release is kept too");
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
