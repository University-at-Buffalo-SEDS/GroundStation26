//! Station start after a restart mid-flight: the FC's last FLIGHT_STATE
//! report in the rolling recording seeds the post-launch hold
//! (`fc_phase::seed`).
use super::*;
use crate::fc_phase::seed::{Seed, StartClock};

/// 2026-12-26 12:00:00 UTC.
const NOW_MS: u64 = 1_798_286_400_000;
const MIN: i64 = 60_000;
const DAY_MS: u64 = 24 * 60 * MIN as u64;
/// Up for a day: no restart since any row here, the clock ran on.
const RAN_ON: StartClock = StartClock {
    now_ms: NOW_MS,
    uptime_ms: Some(DAY_MS),
    boot_id: None,
};
/// Restarted a minute ago: the wall clock cannot judge older rows.
const RESTARTED: StartClock = StartClock {
    now_ms: NOW_MS,
    uptime_ms: Some(60_000),
    boot_id: None,
};

fn temp(tag: &str) -> std::path::PathBuf {
    // Not made yet: callers make it. Its parent is removed when the test ends.
    crate::test_tmp::file(&format!("fc-seed-{tag}"), "root")
}

/// One segment in `root`'s ring, named by `stamp_ms`, that the ring pointer
/// then names (as opening it does): FC reports (receipt ms, value) and alive
/// rows at the given times. `unfinished` leaves it as a crash would: rows
/// still in the write-ahead log, not checkpointed.
async fn segment(
    root: &std::path::Path,
    stamp_ms: i64,
    fc: &[(i64, u8)],
    alive: &[i64],
    unfinished: bool,
) -> std::path::PathBuf {
    segment_booted(root, stamp_ms, fc, alive, unfinished, None).await
}

/// [`segment`] with each row stamped with this time since boot (ms) and boot
/// id.
async fn segment_booted(
    root: &std::path::Path,
    stamp_ms: i64,
    fc: &[(i64, u8)],
    alive: &[i64],
    unfinished: bool,
    boot: Option<(i64, &str)>,
) -> std::path::PathBuf {
    let mut rows: Vec<Row> = fc
        .iter()
        .map(|(at, value)| (*at, *value, crate::fc_phase::RowKind::Live))
        .collect();
    rows.extend(
        alive
            .iter()
            .map(|at| (*at, 0, crate::fc_phase::RowKind::Alive)),
    );
    // Written in time order, as the station writes them.
    rows.sort_by_key(|row| row.0);
    segment_rows(root, stamp_ms, &rows, &[], unfinished, boot).await
}

/// One `fc_phase_report` row: receipt ms, value, kind.
type Row = (i64, u8, crate::fc_phase::RowKind);

/// [`segment`] with rows of any kind, in this order, and telemetry rows at
/// the given (packet or network clock) times.
async fn segment_rows(
    root: &std::path::Path,
    stamp_ms: i64,
    rows: &[Row],
    telemetry: &[i64],
    unfinished: bool,
    boot: Option<(i64, &str)>,
) -> std::path::PathBuf {
    let ring = crate::recording_store::rolling_dir(root);
    std::fs::create_dir_all(&ring).unwrap();
    let name = format!("segment_{}.db", crate::recording_store::stamp(stamp_ms));
    let work = temp("work");
    std::fs::create_dir_all(&work).unwrap();
    let (pool, _) = crate::telemetry_db::open_telemetry_db(&work.join(&name))
        .await
        .unwrap();
    if !rows.is_empty() {
        sqlx::query(crate::telemetry_db::FC_PHASE_REPORT_SCHEMA)
            .execute(&pool)
            .await
            .unwrap();
    }
    for (at, value, kind) in rows {
        sqlx::query(
            "INSERT INTO fc_phase_report (timestamp_ms, f_state, mono_ms, boot_id, kind) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(at)
        .bind(*value as i64)
        .bind(boot.map(|(mono, _)| mono))
        .bind(boot.map(|(_, id)| id))
        .bind(*kind as i64)
        .execute(&pool)
        .await
        .unwrap();
    }
    for at in telemetry {
        sqlx::query(
            "INSERT INTO telemetry (timestamp_ms, data_type, sender_id, values_json) VALUES (?1, 'GPS_DATA', 'FC', '[1.0]')",
        )
        .bind(at)
        .execute(&pool)
        .await
        .unwrap();
    }
    let target = ring.join(&name);
    if unfinished {
        // Copy while the writer still holds it: the crash image.
        for suffix in ["", "-wal", "-shm"] {
            let from = format!("{}{suffix}", work.join(&name).display());
            if std::path::Path::new(&from).exists() {
                std::fs::copy(&from, format!("{}{suffix}", target.display())).unwrap();
            }
        }
        pool.close().await;
    } else {
        pool.close().await;
        crate::telemetry_db::finalize_sqlite_after_pool_close(&work.join(&name).to_string_lossy())
            .await;
        std::fs::copy(work.join(&name), &target).unwrap();
    }
    let _ = std::fs::remove_dir_all(work);
    crate::recording_store::note_current_segment(&ring, &target).unwrap();
    target
}

async fn seed(state: &AppState, root: &std::path::Path, clock: StartClock) -> Seed {
    crate::fc_phase::seed::seed_post_launch_hold(state, root, clock).await
}

fn held(state: &AppState) -> bool {
    fc_reports_post_launch(state) && !automatic_abort_allowed(state)
}
fn free(state: &AppState) -> bool {
    !fc_reports_post_launch(state) && automatic_abort_allowed(state)
}

/// Restart with a silent FC 5 min after it reported In flight, the clock
/// having run on: refused, past the live 60 s hold, with a persistent notice.
#[tokio::test]
async fn a_recent_post_launch_report_holds_automatic_aborts_with_a_silent_fc() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let now = NOW_MS as i64;
    let root = temp("recent");
    segment(
        &root,
        now - 40 * MIN,
        &[
            (now - 20 * MIN, FlightState::Armed as u8),
            (now - 5 * MIN, FlightState::InFlight as u8),
        ],
        &[now - 5 * MIN + 2_000],
        false,
    )
    .await;
    let seeded = seed(&state, &root, RAN_ON).await;
    assert!(
        matches!(
            seeded,
            Seed::Seeded {
                age_ms: Some(_),
                ..
            }
        ),
        "{seeded:?}"
    );
    assert!(held(&state));
    assert_eq!(launch_happened(&state), Some(true));
    state
        .fc_phase
        .age_hold_for_test(std::time::Duration::from_secs(600));
    assert!(held(&state), "a seeded hold has no 60 s expiry");
    let notice = state
        .notifications_snapshot()
        .into_iter()
        .find(|n| {
            n.message
                .contains("automatic aborts, tank overpressure relief")
        })
        .expect("notice");
    assert!(notice.persistent, "{notice:?}");
    assert!(
        !notice.message.contains("Launch is unlocked"),
        "no Launch on record: {}",
        notice.message
    );
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_file(path);
}

/// The clock ran on: older than 30 min, a pre-launch last FC report, or an
/// FC that stopped reporting well before recording ended: nothing seeded.
#[tokio::test]
async fn an_old_pre_launch_or_stale_report_seeds_nothing() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let cases: [(&[(i64, u8)], &[i64]); 3] = [
        (&[(now - 31 * MIN, FlightState::Landed as u8)], &[]),
        (
            &[
                (now - 10 * MIN, FlightState::Launch as u8),
                (now - 2 * MIN, FlightState::Idle as u8),
            ],
            &[],
        ),
        (
            &[(now - 10 * MIN, FlightState::InFlight as u8)],
            &[now - 2 * MIN],
        ),
    ];
    for (fc, telemetry) in cases {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("old");
        segment(&root, now - 40 * MIN, fc, telemetry, true).await;
        let seeded = seed(&state, &root, RAN_ON).await;
        assert!(
            free(&state) && !matches!(seeded, Seed::Seeded { .. }),
            "{fc:?} {seeded:?}"
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// The wall clock cannot judge (restarted since, uptime unknown, clock unset
/// or behind the recording, as fake-hwclock leaves a Pi): a recording that
/// ends with the FC post-launch seeds whether a crash left it unfinished or a
/// clean stop or reboot mid-flight closed it (Rylan 2026-12-26). One that ends
/// with the FC pre-launch seeds nothing either way.
#[tokio::test]
async fn an_unjudgeable_clock_seeds_after_a_crash_or_a_clean_stop() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let clocks = [
        RESTARTED,
        StartClock {
            now_ms: NOW_MS,
            uptime_ms: None,
            boot_id: None,
        },
        StartClock {
            now_ms: 5_000,
            uptime_ms: Some(DAY_MS),
            boot_id: None,
        },
        StartClock {
            now_ms: NOW_MS - 3 * DAY_MS,
            uptime_ms: Some(DAY_MS),
            boot_id: None,
        },
    ];
    for clock in clocks {
        for (unfinished, last) in [
            (false, FlightState::InFlight),
            (true, FlightState::InFlight),
            (false, FlightState::Idle),
            (true, FlightState::Idle),
        ] {
            let (state, _router, _seen, path) = fixture().await;
            state.set_preexisting_flight_state_for_test(FlightState::Idle);
            let root = temp("clock");
            segment(
                &root,
                now - 40 * MIN,
                &[
                    (now - 9 * MIN, FlightState::InFlight as u8),
                    (now - 2 * MIN, last as u8),
                ],
                &[now - 2 * MIN + 1_000],
                unfinished,
            )
            .await;
            let seeded = seed(&state, &root, clock.clone()).await;
            if last == FlightState::InFlight {
                assert_eq!(
                    seeded,
                    Seed::Seeded {
                        phase: FlightState::InFlight,
                        age_ms: None
                    },
                    "{clock:?} unfinished {unfinished}"
                );
                assert!(held(&state), "{clock:?}");
            } else {
                assert_eq!(
                    seeded,
                    Seed::NotPostLaunch,
                    "{clock:?} unfinished {unfinished}"
                );
                assert!(free(&state), "{clock:?}");
            }
            let _ = std::fs::remove_dir_all(root);
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The newest rows exist only in the write-ahead log of a crashed segment:
/// the read-only open sees them and leaves the log as it was.
#[tokio::test]
async fn rows_only_in_the_write_ahead_log_are_read_and_the_log_is_kept() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let now = NOW_MS as i64;
    let root = temp("wal");
    let db = segment(
        &root,
        now - 40 * MIN,
        &[(now - 2 * MIN, FlightState::Descent as u8)],
        &[],
        true,
    )
    .await;
    let wal = std::path::PathBuf::from(format!("{}-wal", db.display()));
    let wal_bytes = std::fs::read(&wal).expect("crash image keeps its log");
    let main_bytes = std::fs::read(&db).unwrap();
    assert!(!wal_bytes.is_empty());
    // The main file alone does not hold the report.
    let alone = temp("alone");
    std::fs::create_dir_all(&alone).unwrap();
    std::fs::copy(&db, alone.join("main.db")).unwrap();
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}?mode=ro",
        alone.join("main.db").display()
    ))
    .await
    .unwrap();
    let rows: Option<i64> = sqlx::query_scalar("SELECT COUNT(*) FROM fc_phase_report")
        .fetch_one(&pool)
        .await
        .ok();
    pool.close().await;
    assert_ne!(rows, Some(1), "the report is only in the log");
    let seeded = seed(&state, &root, RESTARTED).await;
    assert_eq!(
        seeded,
        Seed::Seeded {
            phase: FlightState::Descent,
            age_ms: None
        }
    );
    assert!(held(&state));
    assert_eq!(std::fs::read(&wal).unwrap(), wal_bytes, "log untouched");
    assert_eq!(std::fs::read(&db).unwrap(), main_bytes, "no checkpoint");
    let _ = std::fs::remove_dir_all(alone);
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_file(path);
}

/// The segment written last is the one the ring pointer names, whatever the
/// clock in the names or the file times say: a Pi without a real-time clock
/// (fake-hwclock behind, or 1970) writes today's segment with an older name
/// and older file times than yesterday's.
#[tokio::test]
async fn the_ring_pointer_picks_the_segment_not_the_clock() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let set = |path: &std::path::Path, ago_s: u64| {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(ago_s))
            .unwrap();
    };
    // Yesterday ended in Recovery; today's restart (behind) ended Idle, and
    // the other way round.
    for (today, yesterday, expected) in [
        (
            FlightState::Idle,
            FlightState::Recovery,
            Seed::NotPostLaunch,
        ),
        (
            FlightState::Coast,
            FlightState::Idle,
            Seed::Seeded {
                phase: FlightState::Coast,
                age_ms: None,
            },
        ),
    ] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("order");
        let older = segment(
            &root,
            now - DAY_MS as i64,
            &[(now - DAY_MS as i64 + MIN, yesterday as u8)],
            &[],
            false,
        )
        .await;
        let newer = segment(
            &root,
            now - 3 * DAY_MS as i64,
            &[(now - 3 * DAY_MS as i64 + MIN, today as u8)],
            &[],
            false,
        )
        .await;
        set(&older, 60);
        set(&newer, 86_400);
        assert_eq!(seed(&state, &root, RESTARTED).await, expected, "{today:?}");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// No ring pointer while segments hold FC rows: the segment written last is
/// unknown, so the station holds fail-closed and says so. Without FC rows
/// anywhere (a ring from before FC rows were recorded) nothing is held.
#[tokio::test]
async fn no_ring_pointer_holds_fail_closed_only_with_fc_rows() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    for (rows, holds) in [(true, true), (false, false)] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("nopointer");
        let fc: &[(i64, u8)] = if rows {
            &[(now - 2 * MIN, FlightState::Idle as u8)]
        } else {
            &[]
        };
        segment(&root, now - 40 * MIN, fc, &[], false).await;
        std::fs::remove_file(
            crate::recording_store::rolling_dir(&root)
                .join(crate::recording_store::CURRENT_SEGMENT_FILE),
        )
        .unwrap();
        let seeded = seed(&state, &root, RESTARTED).await;
        assert_eq!(matches!(seeded, Seed::Unsure(_)), holds, "{seeded:?}");
        assert_eq!(held(&state), holds);
        assert_eq!(
            state.notifications_snapshot().iter().any(|n| n
                .message
                .contains("could not tell whether the Flight Computer")),
            holds
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// The segment written last is corrupt: held fail-closed, never judged by an
/// older readable segment (which ended Idle here).
#[tokio::test]
async fn a_corrupt_last_segment_holds_and_older_data_is_not_judged() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let now = NOW_MS as i64;
    let root = temp("corrupt");
    segment(
        &root,
        now - 40 * MIN,
        &[(now - 39 * MIN, FlightState::Idle as u8)],
        &[],
        false,
    )
    .await;
    let ring = crate::recording_store::rolling_dir(&root);
    let bad = ring.join(format!(
        "segment_{}.db",
        crate::recording_store::stamp(now - MIN)
    ));
    std::fs::write(&bad, b"not a database at all, just bytes").unwrap();
    crate::recording_store::note_current_segment(&ring, &bad).unwrap();
    let seeded = seed(&state, &root, RESTARTED).await;
    assert!(matches!(seeded, Seed::Unsure(_)), "{seeded:?}");
    assert!(held(&state));
    // The fail-closed hold is carried forward, and seeds the same way again.
    let carried = state
        .fc_phase
        .carry_write(crate::gse::automatic_generation(&state));
    assert!(matches!(
        carried,
        Some(crate::telemetry_db::DbWrite::FcPhase { f_state, kind, .. })
            if f_state == crate::fc_phase::UNSURE_PHASE as i64
                && kind == crate::fc_phase::RowKind::Carried as i64
    ));
    let (again, _router2, _seen2, path2) = fixture().await;
    again.set_preexisting_flight_state_for_test(FlightState::Idle);
    let next = temp("corrupt-next");
    segment_rows(
        &next,
        now,
        &[(
            now,
            crate::fc_phase::UNSURE_PHASE,
            crate::fc_phase::RowKind::Carried,
        )],
        &[],
        false,
        None,
    )
    .await;
    assert!(matches!(
        seed(&again, &next, RESTARTED).await,
        Seed::Unsure(_)
    ));
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(next);
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path2);
}

/// Reset all or a Launch unlock writes an ended marker: a restart seeds
/// nothing, even if the FC still reported a flight phase after it, until the
/// FC reports a pre-launch phase (a new flight).
#[tokio::test]
async fn an_ended_marker_stops_a_restart_seeding_again() {
    crate::mode_suite!(Normal, Testing);
    use crate::fc_phase::RowKind as K;
    let now = NOW_MS as i64;
    let in_flight = FlightState::InFlight as u8;
    let cases: [(&[Row], bool); 3] = [
        (
            &[
                (now - 30_000, in_flight, K::Carried),
                (now - 20_000, 0, K::Ended),
            ],
            false,
        ),
        (
            &[
                (now - 30_000, in_flight, K::Live),
                (now - 20_000, 0, K::Ended),
                (now - 10_000, in_flight, K::Live),
            ],
            false,
        ),
        (
            &[
                (now - 40_000, 0, K::Ended),
                (now - 30_000, FlightState::Idle as u8, K::Live),
                (now - 10_000, FlightState::Launch as u8, K::Live),
            ],
            true,
        ),
    ];
    for (rows, seeds) in cases {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("ended");
        segment_rows(&root, now - 40 * MIN, rows, &[], false, None).await;
        let seeded = seed(&state, &root, RESTARTED).await;
        assert_eq!(
            matches!(seeded, Seed::Seeded { .. }),
            seeds,
            "{rows:?}: {seeded:?}"
        );
        if !seeds {
            assert_eq!(seeded, Seed::Released);
        }
        assert_eq!(held(&state), seeds);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// Reset all (a new automatic generation) and a Launch unlock queue the ended
/// marker once this run has written FC rows; a new segment restates it.
#[tokio::test]
async fn reset_all_writes_the_ended_marker() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    assert!(state.fc_phase.ended_write().is_none(), "no FC row yet");
    let generation = crate::gse::automatic_generation(&state);
    state.fc_phase.seed_hold_for_test(generation);
    assert!(state.fc_phase.carry_write(generation).is_some());
    let kind = |w: Option<crate::telemetry_db::DbWrite>| match w {
        Some(crate::telemetry_db::DbWrite::FcPhase { kind, .. }) => Some(kind),
        _ => None,
    };
    assert_eq!(
        kind(state.fc_phase.ended_write()),
        Some(crate::fc_phase::RowKind::Ended as i64)
    );
    state
        .automatic_generation
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    assert_eq!(
        kind(state.fc_phase.segment_start_write(generation + 1)),
        Some(crate::fc_phase::RowKind::Ended as i64),
        "a new segment says the hold was ended"
    );
    let _ = std::fs::remove_file(path);
}

/// The end of the recording is judged by the host clock of the FC and alive
/// rows only: telemetry rows stamped by a network or packet clock far ahead
/// do not make the FC row look stale, and alive rows 70 s after it do.
#[tokio::test]
async fn the_end_is_judged_by_the_host_clock_rows_only() {
    crate::mode_suite!(Normal, Testing);
    use crate::fc_phase::RowKind as K;
    let now = NOW_MS as i64;
    let descent = FlightState::Descent as u8;
    for (rows, telemetry, seeds) in [
        (
            vec![(now - 2 * MIN, descent, K::Live)],
            vec![now + DAY_MS as i64],
            true,
        ),
        (
            vec![
                (now - 2 * MIN, descent, K::Live),
                (now - 2 * MIN + 70_000, 0, K::Alive),
            ],
            vec![],
            false,
        ),
    ] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("clock-rows");
        segment_rows(&root, now - 40 * MIN, &rows, &telemetry, false, None).await;
        let seeded = seed(&state, &root, RESTARTED).await;
        assert_eq!(matches!(seeded, Seed::Seeded { .. }), seeds, "{seeded:?}");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// A new segment restates the FC's phase whenever a hold lasts, even when
/// its last report is older than 5 s (a radio dropout in descent).
#[tokio::test]
async fn a_new_segment_restates_the_phase_while_a_live_hold_lasts() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    fc_reports(&state, FlightState::Descent as u8);
    let generation = crate::gse::automatic_generation(&state);
    let _ = state.fc_phase.live_report_write(FlightState::Descent as u8);
    state
        .fc_phase
        .age_records_for_test(std::time::Duration::from_secs(30));
    assert!(state.fc_phase.post_launch_hold(generation));
    assert!(matches!(
        state.fc_phase.segment_start_write(generation),
        Some(crate::telemetry_db::DbWrite::FcPhase { f_state, kind, .. })
            if f_state == FlightState::Descent as i64
                && kind == crate::fc_phase::RowKind::Restated as i64
    ));
    let _ = std::fs::remove_file(path);
}

/// A seeded hold ends with a pre-launch FC report. (Reset all through its
/// real admission path: board_recovery coordinator tests.)
#[tokio::test]
async fn a_seeded_hold_ends_with_a_pre_launch_fc_report() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let root = temp("idle");
    segment(
        &root,
        now - 40 * MIN,
        &[(now - 3 * MIN, FlightState::Landed as u8)],
        &[],
        false,
    )
    .await;
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    seed(&state, &root, RAN_ON).await;
    assert!(held(&state));
    fc_reports(&state, FlightState::Idle as u8);
    assert!(free(&state));
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_dir_all(root);
}

/// With a Launch on record, a seeded hold ends when Launch is unlocked, and
/// the notice says so.
#[tokio::test]
async fn a_seeded_hold_ends_with_a_launch_lock_release() {
    crate::mode_suite!(Hitl);
    let (state, _sent, _peer) = super::super::super::tests::button_test_state().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let journal = temp("journal").with_extension("json");
    *state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(journal.clone(), false, None, 10_000, 0).unwrap();
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    let now = NOW_MS as i64;
    let root = temp("unlock");
    segment(
        &root,
        now - 40 * MIN,
        &[(now - 3 * MIN, FlightState::Launch as u8)],
        &[],
        false,
    )
    .await;
    seed(&state, &root, RAN_ON).await;
    assert!(fc_reports_post_launch(&state));
    assert!(
        state
            .notifications_snapshot()
            .iter()
            .any(|n| n.message.contains("or Launch is unlocked"))
    );
    assert!(crate::board_recovery::try_release_launch_lock(&state));
    assert!(!fc_reports_post_launch(&state));
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_file(journal);
}

/// No ring or an empty segment: nothing is seeded. A file that is not a
/// database, with no pointer: held fail-closed. Nothing panics.
#[tokio::test]
async fn an_empty_recording_seeds_nothing_and_an_unreadable_one_holds() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    seed(&state, &temp("none"), RAN_ON).await;
    assert!(free(&state));
    let empty = temp("empty");
    segment(&empty, NOW_MS as i64 - MIN, &[], &[], true).await;
    assert_eq!(seed(&state, &empty, RESTARTED).await, Seed::NoRow);
    assert!(free(&state));
    let garbage = temp("bad");
    let ring = crate::recording_store::rolling_dir(&garbage);
    std::fs::create_dir_all(&ring).unwrap();
    std::fs::write(
        ring.join(format!(
            "segment_{}.db",
            crate::recording_store::stamp(NOW_MS as i64 - MIN)
        )),
        b"not a database at all, just bytes",
    )
    .unwrap();
    // No pointer, and a file that cannot be read: held fail-closed.
    assert!(matches!(
        seed(&state, &garbage, RESTARTED).await,
        Seed::Unsure(_)
    ));
    assert!(held(&state));
    let _ = std::fs::remove_dir_all(empty);
    let _ = std::fs::remove_dir_all(garbage);
    let _ = std::fs::remove_file(path);
}

/// A hold active when recording stopped is rebuilt: the FC's last row may be
/// up to the live hold plus one recording interval (65 s) before the end (a
/// radio dropout in descent), not more.
#[tokio::test]
async fn an_fc_row_within_the_live_hold_of_the_end_seeds() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    for (before_end, seeds) in [(50_000, true), (64_000, true), (70_000, false)] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("slack");
        segment(
            &root,
            now - 40 * MIN,
            &[(now - 2 * MIN - before_end, FlightState::Descent as u8)],
            &[now - 2 * MIN],
            false,
        )
        .await;
        let seeded = seed(&state, &root, RAN_ON).await;
        assert_eq!(
            matches!(seeded, Seed::Seeded { .. }),
            seeds,
            "{before_end} ms: {seeded:?}"
        );
        assert_eq!(held(&state), seeds, "{before_end} ms");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// A start in the row's boot (a service restart) judges the age by time
/// since boot, whatever the wall clock does (unset, or stepped by NTP or
/// GPS), and refuses after 30 min; a start in another boot cannot judge it
/// and seeds.
#[tokio::test]
async fn the_age_in_the_same_boot_is_judged_by_time_since_boot() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let mono = 3_600_000_i64;
    let clock = |wall: u64, since_row_ms: u64, boot: &str| StartClock {
        now_ms: wall,
        uptime_ms: Some(mono as u64 + since_row_ms),
        boot_id: Some(boot.to_string()),
    };
    let cases = [
        (
            clock(5_000, 2 * MIN as u64, "b1"),
            Some(Some(2 * MIN as u64)),
        ),
        (
            clock(NOW_MS - 3 * DAY_MS, 2 * MIN as u64, "b1"),
            Some(Some(2 * MIN as u64)),
        ),
        (
            clock(NOW_MS + 3 * DAY_MS, 2 * MIN as u64, "b1"),
            Some(Some(2 * MIN as u64)),
        ),
        (clock(NOW_MS, 40 * MIN as u64, "b1"), None),
        // Another boot, clean stop: the age is not judged; it seeds.
        (clock(NOW_MS, 2 * MIN as u64, "b2"), Some(None)),
    ];
    for (clock, expected) in cases {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("boot");
        segment_booted(
            &root,
            now - 40 * MIN,
            &[(now - 2 * MIN, FlightState::InFlight as u8)],
            &[now - 2 * MIN + 1_000],
            false,
            Some((mono, "b1")),
        )
        .await;
        let seeded = seed(&state, &root, clock.clone()).await;
        match expected {
            Some(age_ms) => {
                assert_eq!(
                    seeded,
                    Seed::Seeded {
                        phase: FlightState::InFlight,
                        age_ms
                    },
                    "{clock:?}"
                );
                assert!(held(&state), "{clock:?}");
            }
            None => {
                assert!(
                    !matches!(seeded, Seed::Seeded { .. }),
                    "{clock:?} {seeded:?}"
                );
                assert!(free(&state), "{clock:?}");
            }
        }
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// While a seeded hold is active and the FC unheard, its phase is carried
/// forward every 5 s, marked as carried; never once the hold has ended.
#[tokio::test]
async fn a_seeded_hold_is_carried_forward_until_it_ends() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let root = temp("carry");
    segment(
        &root,
        now - 40 * MIN,
        &[(now - 3 * MIN, FlightState::Coast as u8)],
        &[],
        false,
    )
    .await;
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    seed(&state, &root, RAN_ON).await;
    let generation = crate::gse::automatic_generation(&state);
    let carried = |w: Option<crate::telemetry_db::DbWrite>| match w {
        Some(crate::telemetry_db::DbWrite::FcPhase { f_state, kind, .. }) => Some((f_state, kind)),
        Some(other) => panic!("{other:?}"),
        None => None,
    };
    assert_eq!(
        carried(state.fc_phase.carry_write(generation)),
        Some((
            FlightState::Coast as i64,
            crate::fc_phase::RowKind::Carried as i64
        ))
    );
    assert_eq!(
        carried(state.fc_phase.carry_write(generation)),
        None,
        "every 5 s"
    );
    state
        .fc_phase
        .age_records_for_test(std::time::Duration::from_secs(6));
    assert!(carried(state.fc_phase.carry_write(generation)).is_some());
    fc_reports(&state, FlightState::Idle as u8);
    state
        .fc_phase
        .age_records_for_test(std::time::Duration::from_secs(6));
    assert_eq!(
        carried(state.fc_phase.carry_write(generation)),
        None,
        "hold ended"
    );
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_dir_all(root);
}

fn carried_row(state: &AppState) -> bool {
    state
        .fc_phase
        .age_records_for_test(std::time::Duration::from_secs(6));
    state
        .fc_phase
        .carry_write(crate::gse::automatic_generation(state))
        .is_some()
}

/// The carry stops at Reset all (a new automatic generation).
#[tokio::test]
async fn reset_all_stops_the_carry() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&state));
    assert!(carried_row(&state));
    state
        .automatic_generation
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    assert!(!carried_row(&state), "Reset all ends the carry");
    let _ = std::fs::remove_file(path);
}

/// The carry stops when Launch is unlocked.
#[tokio::test]
async fn a_launch_unlock_stops_the_carry() {
    crate::mode_suite!(Hitl);
    let (state, _sent, _peer) = super::super::super::tests::button_test_state().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let journal = temp("carry-journal").with_extension("json");
    *state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(journal.clone(), false, None, 10_000, 0).unwrap();
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&state));
    assert!(carried_row(&state));
    assert!(crate::board_recovery::try_release_launch_lock(&state));
    assert!(!carried_row(&state), "Launch unlock ends the carry");
    let _ = std::fs::remove_file(journal);
}

/// While a seeded hold is active and the station is on the pad, the commands
/// that raise the tank pressure are refused (overpressure protection and the
/// automatic supply closes are off); vent, dump and Abort are not. Reset all
/// lifts it.
#[tokio::test]
async fn a_seeded_hold_refuses_fills_until_reset_all() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let raising = [
        TelemetryCommand::StartFill,
        TelemetryCommand::StartFillDumpTest,
        TelemetryCommand::NitrogenTest,
        TelemetryCommand::Turbocharge,
    ];
    let refused = |cmd: &TelemetryCommand| {
        crate::gse::overpressure::seeded_hold_refusal(&state, cmd).is_some()
    };
    assert!(
        raising.iter().all(|cmd| !refused(cmd)),
        "no hold, no refusal"
    );
    let now = NOW_MS as i64;
    let root = temp("fill");
    segment(
        &root,
        now - 40 * MIN,
        &[(now - 2 * MIN, FlightState::Recovery as u8)],
        &[],
        false,
    )
    .await;
    assert!(matches!(
        seed(&state, &root, RESTARTED).await,
        Seed::Seeded { .. }
    ));
    for cmd in &raising {
        assert!(refused(cmd), "{cmd:?}");
    }
    assert_eq!(
        crate::gse::command_allowed(&state, &TelemetryCommand::StartFill),
        Some(false)
    );
    assert_eq!(
        crate::gse::command_refusal_reason(&state, &TelemetryCommand::StartFill).as_deref(),
        Some(crate::gse::overpressure::SEEDED_HOLD_REFUSAL)
    );
    for cmd in [
        TelemetryCommand::Abort,
        TelemetryCommand::Dump,
        TelemetryCommand::NormallyOpen,
        TelemetryCommand::CancelFill,
    ] {
        assert!(!refused(&cmd), "{cmd:?}");
    }
    let notice = state
        .notifications_snapshot()
        .into_iter()
        .find(|n| n.message.contains("automatic aborts"))
        .expect("notice");
    assert!(
        notice.message.contains("tank overpressure relief")
            && notice.message.contains("automatic supply closes")
            && notice.message.contains("fills are refused"),
        "{}",
        notice.message
    );
    state
        .automatic_generation
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    assert!(
        raising.iter().all(|cmd| !refused(cmd)),
        "Reset all lifts it"
    );
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_file(path);
}

/// Test fire has no Flight Computer: nothing holds there (the recording is
/// still judged, and a hold it carries kept), and a seeded hold does not
/// count there.
#[tokio::test]
async fn test_fire_seeds_nothing() {
    crate::mode_suite!(TestFire);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let now = NOW_MS as i64;
    let root = temp("tf");
    segment(
        &root,
        now - 40 * MIN,
        &[(now - 2 * MIN, FlightState::Recovery as u8)],
        &[],
        true,
    )
    .await;
    let seeded = seed(&state, &root, RAN_ON).await;
    assert!(
        matches!(&seeded, Seed::NoFcInMode(kept) if matches!(**kept, Seed::Seeded { .. })),
        "{seeded:?}"
    );
    assert!(free(&state), "kept, not held");
    assert!(
        state
            .fc_phase
            .carry_write(crate::gse::automatic_generation(&state))
            .is_some(),
        "kept: carried in the recording"
    );
    state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&state));
    assert!(free(&state), "a seeded hold does not exist in test fire");
    assert!(
        crate::gse::overpressure::seeded_hold_refusal(&state, &TelemetryCommand::StartFill)
            .is_none()
    );
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_file(path);
}

/// A runtime switch to a layout without the Flight Computer (a custom HITL
/// layout, say): a seeded hold stops counting and nothing is refused for it,
/// but it is still carried in the recording, and it counts again once the
/// layout names the FC (the carry tick reads the current layout each second).
#[tokio::test]
async fn a_layout_without_the_fc_ignores_a_seeded_hold() {
    crate::mode_suite!(Normal, Testing, Hitl);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let generation = crate::gse::automatic_generation(&state);
    state.fc_phase.seed_hold_for_test(generation);
    let refused = || {
        crate::gse::overpressure::seeded_hold_refusal(&state, &TelemetryCommand::StartFill)
            .is_some()
    };
    assert!(!free(&state) && refused());
    let without_fc: std::collections::HashSet<_> = crate::types::Board::ALL
        .iter()
        .copied()
        .filter(|board| *board != crate::types::Board::FlightComputer)
        .collect();
    state.fc_phase.note_layout(&without_fc);
    assert!(
        free(&state),
        "no FC in the layout: the seeded hold does not count"
    );
    assert!(!refused());
    assert!(!state.fc_phase.seeded_hold(generation));
    assert!(
        state.fc_phase.carry_write(generation).is_some(),
        "kept: still carried, so a restart with the FC holds again"
    );
    // This mode's layout names the FC: the tick restores the hold.
    crate::fc_phase::seed::carry_forward_once(&state);
    assert!(!free(&state) && refused(), "the FC back in the layout");
    let _ = std::fs::remove_file(path);
}

/// A pointer that cannot be replaced is removed, so it never names an older
/// segment than the one being written: the seed then scans the ring.
#[tokio::test]
async fn a_pointer_that_cannot_be_replaced_is_removed() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let root = temp("pointer-fail");
    let old = segment(&root, now - 40 * MIN, &[], &[], false).await;
    let ring = crate::recording_store::rolling_dir(&root);
    assert_eq!(crate::recording_store::current_segment(&ring), Some(old));
    // The temporary file cannot be created: a folder holds its name.
    std::fs::create_dir(ring.join(format!(
        "{}.tmp",
        crate::recording_store::CURRENT_SEGMENT_FILE
    )))
    .unwrap();
    let new = ring.join(format!("segment_{}.db", crate::recording_store::stamp(now)));
    std::fs::write(&new, b"").unwrap();
    assert!(crate::recording_store::note_current_segment(&ring, &new).is_err());
    assert_eq!(crate::recording_store::current_segment(&ring), None);
    assert!(
        !ring
            .join(crate::recording_store::CURRENT_SEGMENT_FILE)
            .exists()
    );
    let _ = std::fs::remove_dir_all(root);
}

/// After an ended marker the FC's next report is recorded at once, not up
/// to 5 s later, even with the same value.
#[tokio::test]
async fn the_fc_report_after_an_ended_marker_is_recorded_at_once() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    let descent = FlightState::Descent as u8;
    assert!(state.fc_phase.live_report_write(descent).is_some());
    assert!(
        state.fc_phase.live_report_write(descent).is_none(),
        "not due yet"
    );
    assert!(state.fc_phase.ended_write().is_some());
    assert!(matches!(
        state.fc_phase.live_report_write(descent),
        Some(crate::telemetry_db::DbWrite::FcPhase { kind, .. })
            if kind == crate::fc_phase::RowKind::Live as i64
    ));
    let _ = std::fs::remove_file(path);
}

/// The segment the pointer names has no FC rows (an earlier build wrote it:
/// this one starts every segment with one): held fail-closed only if an
/// older segment ended holding. Older segments with FC rows that did not
/// (a test fire session after Idle days) seed nothing, nor does a ring with
/// no FC rows anywhere (the first starts after the update).
#[tokio::test]
async fn a_pointer_segment_without_fc_rows_holds_only_if_an_older_one_ended_holding() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let recovery = FlightState::Recovery as u8;
    let idle = FlightState::Idle as u8;
    for (older, holds) in [
        (vec![(now - 39 * MIN, recovery)], true),
        (vec![(now - 39 * MIN, idle)], false),
        // Recovery, then Idle: it did not end holding.
        (
            vec![(now - 39 * MIN, recovery), (now - 38 * MIN, idle)],
            false,
        ),
        (vec![], false),
    ] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("pointer-empty");
        segment(&root, now - 40 * MIN, &older, &[], false).await;
        // Written after it, named by the pointer, without FC rows.
        segment(&root, now - 2 * MIN, &[], &[], false).await;
        let seeded = seed(&state, &root, RESTARTED).await;
        if holds {
            assert!(matches!(seeded, Seed::Unsure(_)), "{seeded:?}");
        } else {
            assert_eq!(seeded, Seed::NoRow, "{older:?}");
        }
        assert_eq!(held(&state), holds);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// Only the newest older segment with rows counts for a pointer segment
/// without them: an Idle segment 10 days old supersedes one 20 days old
/// that ended in Coast (nothing seeded), and a newer one that ended holding
/// over an older Idle one holds fail-closed.
#[tokio::test]
async fn the_newest_older_segment_with_rows_decides() {
    crate::mode_suite!(Normal, Testing);
    let now = NOW_MS as i64;
    let coast = FlightState::Coast as u8;
    let idle = FlightState::Idle as u8;
    for (oldest, newer, holds) in [(coast, idle, false), (idle, coast, true)] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = temp("superseded");
        let at = |days: i64| now - days * DAY_MS as i64;
        segment(&root, at(20), &[(at(20) + MIN, oldest)], &[], false).await;
        segment(&root, at(10), &[(at(10) + MIN, newer)], &[], false).await;
        // A legacy segment without FC rows, named by the pointer.
        segment(&root, now - 2 * MIN, &[], &[], false).await;
        let seeded = seed(&state, &root, RESTARTED).await;
        if holds {
            assert!(matches!(seeded, Seed::Unsure(_)), "{seeded:?}");
        } else {
            assert_eq!(seeded, Seed::NoRow);
        }
        assert_eq!(held(&state), holds);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// Every new segment starts with an FC row, in every mode, FC rows on
/// record or not: an alive row when nothing else is due.
#[tokio::test]
async fn every_segment_starts_with_an_fc_row() {
    crate::mode_suite!(Normal, Testing, TestFire);
    let (state, _router, _seen, path) = fixture().await;
    let generation = crate::gse::automatic_generation(&state);
    assert!(matches!(
        state.fc_phase.segment_start_write(generation),
        Some(crate::telemetry_db::DbWrite::FcPhase { kind, .. })
            if kind == crate::fc_phase::RowKind::Alive as i64
    ));
    let _ = std::fs::remove_file(path);
}

/// The rows a station writes for a segment: its start row, and the row due
/// 5 s later (carried or alive), as (value, kind).
fn segment_writes(state: &AppState) -> Vec<(u8, crate::fc_phase::RowKind)> {
    use crate::fc_phase::RowKind as K;
    let generation = crate::gse::automatic_generation(state);
    let start = state.fc_phase.segment_start_write(generation);
    state
        .fc_phase
        .age_records_for_test(std::time::Duration::from_secs(6));
    let next = state
        .fc_phase
        .carry_write(generation)
        .or_else(|| state.fc_phase.alive_write());
    [start, next]
        .into_iter()
        .map(|write| match write {
            Some(crate::telemetry_db::DbWrite::FcPhase { f_state, kind, .. }) => {
                let kind = [K::Live, K::Carried, K::Restated, K::Alive, K::Ended]
                    .into_iter()
                    .find(|k| *k as i64 == kind)
                    .unwrap();
                (f_state as u8, kind)
            }
            other => panic!("{other:?}"),
        })
        .collect()
}

/// All modes share one ring. A hold on record from a normal session, then a
/// test fire session (nothing held there, the hold kept and carried), then a
/// normal start: it still holds. Idle days, then test fire, then a normal
/// start with the FC off: nothing held.
#[tokio::test]
async fn a_test_fire_session_keeps_what_the_ring_says() {
    crate::mode_suite!(Normal);
    let now = NOW_MS as i64;
    for (phase, holds) in [(FlightState::Coast, true), (FlightState::Idle, false)] {
        let root = temp("modes");
        segment(
            &root,
            now - 40 * MIN,
            &[(now - 3 * MIN, phase as u8)],
            &[],
            false,
        )
        .await;
        // A test fire session.
        let writes = {
            let _mode =
                crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::TestFire);
            let (state, _router, _seen, path) = fixture().await;
            state.set_preexisting_flight_state_for_test(FlightState::Idle);
            let seeded = seed(&state, &root, RAN_ON).await;
            assert!(matches!(seeded, Seed::NoFcInMode(_)), "{seeded:?}");
            assert!(free(&state), "nothing held in test fire");
            let writes = segment_writes(&state);
            let _ = std::fs::remove_file(path);
            writes
        };
        let rows: Vec<Row> = writes
            .iter()
            .zip([now - 2 * MIN, now - 10_000])
            .map(|((value, kind), at)| (at, *value, *kind))
            .collect();
        segment_rows(&root, now - 2 * MIN, &rows, &[], false, None).await;
        // The next normal start, the FC off.
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let seeded = seed(&state, &root, RAN_ON).await;
        assert_eq!(held(&state), holds, "{phase:?}: {writes:?} {seeded:?}");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// The ended marker is written only when a hold was active: a Launch unlock
/// or Reset all with no hold leaves new segments without one.
#[tokio::test]
async fn no_ended_marker_without_an_active_hold() {
    crate::mode_suite!(Normal, Testing);
    let (state, _router, _seen, path) = fixture().await;
    let generation = crate::gse::automatic_generation(&state);
    let _ = state.fc_phase.live_report_write(FlightState::Idle as u8);
    crate::fc_phase::seed::note_hold_ended(&state, false);
    state.fc_phase.release_hold();
    let kind = |w: Option<crate::telemetry_db::DbWrite>| match w {
        Some(crate::telemetry_db::DbWrite::FcPhase { kind, .. }) => Some(kind),
        _ => None,
    };
    state
        .fc_phase
        .age_records_for_test(std::time::Duration::from_secs(6));
    assert_eq!(
        kind(state.fc_phase.segment_start_write(generation)),
        Some(crate::fc_phase::RowKind::Alive as i64),
        "no ended marker restated"
    );
    let _ = std::fs::remove_file(path);
}
