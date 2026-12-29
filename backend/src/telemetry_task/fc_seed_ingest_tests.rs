//! End to end for the start-up seed of the FC post-launch hold: a real FC
//! FLIGHT_STATE through packet ingest, the recording actor and its rolling
//! segment, then `fc_phase::seed` on the next start.
use super::*;
use crate::fc_phase::seed::{Seed, StartClock};

fn temp(tag: &str) -> std::path::PathBuf {
    // Not made yet: callers make it. Its parent is removed when the test ends.
    crate::test_tmp::file(&format!("fc-ingest-{tag}"), "root")
}

async fn wait_for(mut done: impl FnMut() -> bool, what: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

async fn fc_reports_recorded(db: &str) -> i64 {
    let Ok(pool) = sqlx::SqlitePool::connect(&format!("sqlite://{db}?mode=ro")).await else {
        return 0;
    };
    let count = sqlx::query_scalar("SELECT COUNT(*) FROM fc_phase_report WHERE f_state = ?1")
        .bind(FlightState::InFlight as i64)
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    pool.close().await;
    count
}

/// The station is Aborted (it accepts no FC FLIGHT_STATE) or Idle, and the FC
/// reports In flight. A crash image of the live segment seeds the hold on
/// the next start whatever the clock says, and so does the cleanly stopped
/// recording (Rylan 2026-12-26: a clean stop mid-flight still holds).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_fc_report_ingested_and_recorded_seeds_the_next_start() {
    // Test fire has no Flight Computer: nothing is seeded there.
    crate::mode_suite!(Normal, Testing, Hitl);
    for station in [FlightState::Aborted, FlightState::Idle] {
        let root = temp("live");
        let mut state = crate::state::tests::test_app_state().await;
        state.recording_store.enable_rolling();
        let owner = recording_owner::TestOwner::start(&mut state, &root);
        wait_for(
            || state.recording_status_snapshot().db_path.is_some(),
            "rolling segment",
        )
        .await;
        let db = state.recording_status_snapshot().db_path.unwrap();
        let router = Arc::new(Router::new(
            sedsnet::router::RouterConfig::new([]).with_sender("GS"),
        ));
        state.topology_router.set(router).unwrap();
        for board in Board::ALL {
            state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
        }
        state.set_preexisting_flight_state_for_test(station);
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "FC",
            1234,
            Arc::from([FlightState::InFlight as u8]),
        )
        .unwrap();
        let tx = state.db_queue_tx.clone();
        handle_packet(&state, &tx, &DbOverflow, packet).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while fc_reports_recorded(&db).await == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{station:?}: FC report recorded"));
        // A crash now: the segment as it is on disk, log included.
        let crashed = temp("crash");
        let ring = crate::recording_store::rolling_dir(&crashed);
        std::fs::create_dir_all(&ring).unwrap();
        let name = std::path::Path::new(&db).file_name().unwrap().to_owned();
        for suffix in ["", "-wal", "-shm"] {
            let from = format!("{db}{suffix}");
            if std::path::Path::new(&from).exists() {
                std::fs::copy(&from, format!("{}{suffix}", ring.join(&name).display())).unwrap();
            }
        }
        // The ring pointer names it, as it did on the station.
        crate::recording_store::note_current_segment(&ring, &ring.join(&name)).unwrap();
        // A clean stop finalizes the live one.
        drop(owner);
        assert!(
            crate::telemetry_db::sqlite_sidecars_present(&db).is_empty(),
            "{station:?}: clean stop finalized the segment"
        );
        // Restarted just now: every recorded row is from before the boot.
        let now = get_current_timestamp_ms() + 1;
        let restarted = StartClock {
            now_ms: now,
            uptime_ms: Some(0),
            boot_id: None,
        };
        let ran_on = StartClock {
            now_ms: now,
            uptime_ms: Some(24 * 3_600_000),
            boot_id: None,
        };
        for (root, clock, expected) in [
            (&crashed, restarted.clone(), true),
            (&root, restarted, true),
            (&root, ran_on, true),
        ] {
            let next = crate::state::tests::test_app_state().await;
            let seeded =
                crate::fc_phase::seed::seed_post_launch_hold(&next, root, clock.clone()).await;
            assert_eq!(
                matches!(
                    seeded,
                    Seed::Seeded {
                        phase: FlightState::InFlight,
                        ..
                    }
                ),
                expected,
                "{station:?} {clock:?} {seeded:?}"
            );
            assert_eq!(
                next.fc_phase
                    .post_launch_hold(crate::gse::automatic_generation(&next)),
                expected,
                "{station:?} {clock:?}"
            );
        }
        let _ = std::fs::remove_dir_all(crashed);
        let _ = std::fs::remove_dir_all(root);
    }
}

/// A live recording: the actor on `root`, an FC report path into it, and the
/// active segment's file.
async fn live(
    root: &std::path::Path,
    boards_seen: bool,
) -> (Arc<AppState>, recording_owner::TestOwner) {
    let mut state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    let owner = recording_owner::TestOwner::start(&mut state, root);
    wait_for(
        || state.recording_status_snapshot().db_path.is_some(),
        "rolling segment",
    )
    .await;
    let router = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    state.topology_router.set(router).unwrap();
    if boards_seen {
        for board in Board::ALL {
            state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
        }
    }
    (state, owner)
}

async fn fc_flight_state(state: &Arc<AppState>, phase: FlightState) {
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "FC",
        1234,
        Arc::from([phase as u8]),
    )
    .unwrap();
    let tx = state.db_queue_tx.clone();
    handle_packet(state, &tx, &DbOverflow, packet).await;
}

/// (f_state, kind) of every `fc_phase_report` row, in order.
async fn fc_rows(db: &str) -> Vec<(i64, i64)> {
    let Ok(pool) = sqlx::SqlitePool::connect(&format!("sqlite://{db}?mode=ro")).await else {
        return Vec::new();
    };
    let rows = sqlx::query_as("SELECT f_state, kind FROM fc_phase_report ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
    pool.close().await;
    rows
}

async fn wait_rows(db: &str, done: impl Fn(&[(i64, i64)]) -> bool, what: &str) {
    let waited = tokio::time::timeout(Duration::from_secs(3), async {
        while !done(&fc_rows(db).await) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    if waited.is_err() {
        panic!("timed out waiting for {what}: {:?}", fc_rows(db).await);
    }
}

/// The crash image of `db` under a fresh recordings root.
fn crash_image(db: &str) -> std::path::PathBuf {
    let crashed = temp("crash");
    let ring = crate::recording_store::rolling_dir(&crashed);
    std::fs::create_dir_all(&ring).unwrap();
    let name = std::path::Path::new(db).file_name().unwrap().to_owned();
    for suffix in ["", "-wal", "-shm"] {
        let from = format!("{db}{suffix}");
        if std::path::Path::new(&from).exists() {
            std::fs::copy(&from, format!("{}{suffix}", ring.join(&name).display())).unwrap();
        }
    }
    // The ring pointer names it, as it did on the station.
    crate::recording_store::note_current_segment(&ring, &ring.join(&name)).unwrap();
    crashed
}

/// A required board is missing (not heard since start): the FC's report
/// still feeds the post-launch hold and is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_fc_report_feeds_the_hold_and_the_recording_with_a_board_missing() {
    let root = temp("gate");
    let (state, owner) = live(&root, false).await;
    // No board marked seen: the required-boards gate applies wherever the
    // mode requires boards (HITL may require none).
    let db = state.recording_status_snapshot().db_path.unwrap();
    fc_flight_state(&state, FlightState::Descent).await;
    assert!(
        state
            .fc_phase
            .post_launch_hold(crate::gse::automatic_generation(&state))
    );
    wait_rows(
        &db,
        |rows| rows.contains(&(FlightState::Descent as i64, 0)),
        "the live FC row",
    )
    .await;
    drop(owner);
    let _ = std::fs::remove_dir_all(root);
}

/// A rotation starts the new segment with the FC's phase at once (restated,
/// not 5 s later), and the ring pointer names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_segment_starts_with_the_fc_phase() {
    let root = temp("rotate");
    let (state, owner) = live(&root, true).await;
    let first = state.recording_status_snapshot().db_path.unwrap();
    fc_flight_state(&state, FlightState::InFlight).await;
    // The live row itself: the segment starts with an alive row.
    wait_rows(
        &first,
        |rows| rows.contains(&(FlightState::InFlight as i64, 0)),
        "the live FC row",
    )
    .await;
    state
        .db_queue_tx
        .send(DbQueueItem::Control(
            crate::telemetry_db::RecordingCommand::RotateSegment,
        ))
        .await
        .unwrap();
    wait_for(
        || state.recording_status_snapshot().db_path.as_deref() != Some(first.as_str()),
        "rotation",
    )
    .await;
    let second = state.recording_status_snapshot().db_path.unwrap();
    wait_rows(
        &second,
        |rows| rows == [(FlightState::InFlight as i64, 2)],
        "the restated FC row",
    )
    .await;
    assert_eq!(
        crate::recording_store::current_segment(&crate::recording_store::rolling_dir(&root))
            .and_then(|path| path.file_name().map(|name| name.to_owned())),
        std::path::Path::new(&second)
            .file_name()
            .map(|name| name.to_owned())
    );
    drop(owner);
    let _ = std::fs::remove_dir_all(root);
}

/// A new segment whose start rows (the FC's phase among them) could not be
/// written removes the ring pointer: a crash now leaves the segment written
/// last unknown, and the next start holds fail-closed (FC rows in the ring).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_segment_whose_start_rows_failed_removes_the_pointer() {
    crate::mode_suite!(Normal, Testing, Hitl);
    let root = temp("start-fails");
    let (state, owner) = live(&root, true).await;
    let first = state.recording_status_snapshot().db_path.unwrap();
    fc_flight_state(&state, FlightState::InFlight).await;
    // The live row itself: the segment starts with an alive row.
    wait_rows(
        &first,
        |rows| rows.contains(&(FlightState::InFlight as i64, 0)),
        "the live FC row",
    )
    .await;
    recording_owner::test_hooks::fail_segment_start(&state);
    state
        .db_queue_tx
        .send(DbQueueItem::Control(
            crate::telemetry_db::RecordingCommand::RotateSegment,
        ))
        .await
        .unwrap();
    wait_for(
        || state.recording_status_snapshot().db_path.as_deref() != Some(first.as_str()),
        "rotation",
    )
    .await;
    assert_eq!(
        crate::recording_store::current_segment(&crate::recording_store::rolling_dir(&root)),
        None
    );
    let next = crate::state::tests::test_app_state().await;
    let seeded = crate::fc_phase::seed::seed_post_launch_hold(
        &next,
        &root,
        StartClock {
            now_ms: get_current_timestamp_ms() + 1,
            uptime_ms: Some(0),
            boot_id: None,
        },
    )
    .await;
    assert!(matches!(seeded, Seed::Unsure(_)), "{seeded:?}");
    drop(owner);
    let _ = std::fs::remove_dir_all(root);
}

/// Second restart: a station started on a seeded hold, with the FC unheard,
/// records the seeded phase (carried) from its first segment on, so a
/// further crash and restart seeds again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seeded_hold_survives_a_second_restart() {
    // Test fire has no Flight Computer: nothing is seeded there.
    crate::mode_suite!(Normal, Testing, Hitl);
    let first_root = temp("first");
    let (state, owner) = live(&first_root, true).await;
    let db = state.recording_status_snapshot().db_path.unwrap();
    fc_flight_state(&state, FlightState::Descent).await;
    // The live row itself: the segment starts with an alive row.
    wait_rows(
        &db,
        |rows| rows.contains(&(FlightState::Descent as i64, 0)),
        "the live FC row",
    )
    .await;
    let crashed = crash_image(&db);
    drop(owner);
    let restarted = || StartClock {
        now_ms: get_current_timestamp_ms() + 1,
        uptime_ms: Some(0),
        boot_id: None,
    };
    // First restart: seeded, recording again, the FC silent.
    let mut next = crate::state::tests::test_app_state().await;
    let seeded = crate::fc_phase::seed::seed_post_launch_hold(&next, &crashed, restarted()).await;
    assert!(matches!(seeded, Seed::Seeded { .. }), "{seeded:?}");
    let second_root = temp("second");
    next.recording_store.enable_rolling();
    let owner = recording_owner::TestOwner::start(&mut next, &second_root);
    wait_for(
        || next.recording_status_snapshot().db_path.is_some(),
        "rolling segment",
    )
    .await;
    let db = next.recording_status_snapshot().db_path.unwrap();
    let carried = (FlightState::Descent as i64, 1);
    wait_rows(
        &db,
        |rows| rows == [carried],
        "the carried row at the start",
    )
    .await;
    next.fc_phase.age_records_for_test(Duration::from_secs(6));
    assert!(crate::fc_phase::seed::carry_forward_once(&next));
    wait_rows(
        &db,
        |rows| rows == [carried, carried],
        "a carried row 5 s on",
    )
    .await;
    // Second crash and restart: seeded again.
    let crashed_again = crash_image(&db);
    drop(owner);
    let third = crate::state::tests::test_app_state().await;
    let seeded =
        crate::fc_phase::seed::seed_post_launch_hold(&third, &crashed_again, restarted()).await;
    assert_eq!(
        seeded,
        Seed::Seeded {
            phase: FlightState::Descent,
            age_ms: None
        }
    );
    for root in [first_root, second_root, crashed, crashed_again] {
        let _ = std::fs::remove_dir_all(root);
    }
}
