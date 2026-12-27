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
};
/// Restarted a minute ago: the wall clock cannot judge older rows.
const RESTARTED: StartClock = StartClock {
    now_ms: NOW_MS,
    uptime_ms: Some(60_000),
};

fn temp(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("fc-seed-{tag}-{:032x}", rand::random::<u128>()))
}

/// One segment in `root`'s ring, named by `stamp_ms`: FC reports (receipt
/// ms, value) and telemetry rows at the given times. `unfinished` leaves it
/// as a crash would: rows still in the write-ahead log, not checkpointed.
async fn segment(
    root: &std::path::Path,
    stamp_ms: i64,
    fc: &[(i64, u8)],
    telemetry: &[i64],
    unfinished: bool,
) -> std::path::PathBuf {
    let ring = crate::recording_store::rolling_dir(root);
    std::fs::create_dir_all(&ring).unwrap();
    let name = format!("segment_{}.db", crate::recording_store::stamp(stamp_ms));
    let work = temp("work");
    std::fs::create_dir_all(&work).unwrap();
    let (pool, _) = crate::telemetry_db::open_telemetry_db(&work.join(&name))
        .await
        .unwrap();
    if !fc.is_empty() {
        sqlx::query(crate::telemetry_db::FC_PHASE_REPORT_SCHEMA)
            .execute(&pool)
            .await
            .unwrap();
    }
    for (at, value) in fc {
        sqlx::query("INSERT INTO fc_phase_report (timestamp_ms, f_state) VALUES (?1, ?2)")
            .bind(at)
            .bind(*value as i64)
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
    crate::mode_suite!(Normal, TestFire, Testing);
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
        .find(|n| n.message.contains("automatic aborts stay off"))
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
    crate::mode_suite!(Normal, TestFire, Testing);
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
/// or behind the recording, as fake-hwclock leaves a Pi): a cleanly closed
/// segment seeds nothing however recent it looks; one left unfinished by a
/// crash or power loss seeds.
#[tokio::test]
async fn an_unjudgeable_clock_seeds_only_from_an_unfinished_segment() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let now = NOW_MS as i64;
    let clocks = [
        RESTARTED,
        StartClock {
            now_ms: NOW_MS,
            uptime_ms: None,
        },
        StartClock {
            now_ms: 5_000,
            uptime_ms: Some(DAY_MS),
        },
        StartClock {
            now_ms: NOW_MS - 3 * DAY_MS,
            uptime_ms: Some(DAY_MS),
        },
    ];
    for clock in clocks {
        for unfinished in [false, true] {
            let (state, _router, _seen, path) = fixture().await;
            state.set_preexisting_flight_state_for_test(FlightState::Idle);
            let root = temp("clock");
            segment(
                &root,
                now - 40 * MIN,
                &[(now - 2 * MIN, FlightState::InFlight as u8)],
                &[now - 2 * MIN + 1_000],
                unfinished,
            )
            .await;
            let seeded = seed(&state, &root, clock).await;
            if unfinished {
                assert_eq!(
                    seeded,
                    Seed::Seeded {
                        phase: FlightState::InFlight,
                        age_ms: None
                    },
                    "{clock:?}"
                );
                assert!(held(&state), "{clock:?}");
            } else {
                assert_eq!(seeded, Seed::CleanStop, "{clock:?}");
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
    crate::mode_suite!(Normal, TestFire, Testing);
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

/// The segment written last is chosen by modification time, not by the
/// clock in its name (a clock that stepped back names a newer segment older).
#[tokio::test]
async fn the_segment_written_last_wins_over_a_later_name() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let now = NOW_MS as i64;
    let root = temp("order");
    let later_name = segment(
        &root,
        now - 10 * MIN,
        &[(now - 9 * MIN, FlightState::Idle as u8)],
        &[],
        false,
    )
    .await;
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3_600);
    std::fs::File::options()
        .write(true)
        .open(&later_name)
        .unwrap()
        .set_modified(old)
        .unwrap();
    segment(
        &root,
        now - 300 * MIN,
        &[(now - 299 * MIN, FlightState::Coast as u8)],
        &[],
        true,
    )
    .await;
    let seeded = seed(&state, &root, RESTARTED).await;
    assert_eq!(
        seeded,
        Seed::Seeded {
            phase: FlightState::Coast,
            age_ms: None
        }
    );
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_file(path);
}

/// A seeded hold ends with a pre-launch FC report. (Reset all through its
/// real admission path: board_recovery coordinator tests.)
#[tokio::test]
async fn a_seeded_hold_ends_with_a_pre_launch_fc_report() {
    crate::mode_suite!(Normal, TestFire, Testing);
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

/// No ring, an empty segment, or a file that is not a database: nothing is
/// seeded and nothing panics.
#[tokio::test]
async fn an_empty_or_unreadable_recording_seeds_nothing() {
    crate::mode_suite!(Normal, TestFire, Testing);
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
    assert!(matches!(
        seed(&state, &garbage, RESTARTED).await,
        Seed::Unreadable(_)
    ));
    assert!(free(&state));
    let _ = std::fs::remove_dir_all(empty);
    let _ = std::fs::remove_dir_all(garbage);
    let _ = std::fs::remove_file(path);
}
