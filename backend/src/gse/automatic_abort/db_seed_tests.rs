//! Station start after a restart mid-flight: the FC's last FLIGHT_STATE in
//! the rolling recording seeds the post-launch hold (`fc_phase::seed`).
use super::*;

/// 2026-12-26 12:00:00 UTC.
const NOW_MS: u64 = 1_798_286_400_000;
const MIN: i64 = 60_000;

/// A recordings root whose rolling ring holds one segment with these
/// FLIGHT_STATE rows (receipt ms, sender, value).
async fn recordings(rows: &[(i64, &str, u8)]) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("fc-seed-{:032x}", rand::random::<u128>()));
    let ring = crate::recording_store::rolling_dir(&root);
    std::fs::create_dir_all(&ring).unwrap();
    let path = ring.join(format!(
        "segment_{}.db",
        crate::recording_store::stamp(NOW_MS as i64 - 40 * MIN)
    ));
    let (pool, _) = crate::telemetry_db::open_telemetry_db(&path).await.unwrap();
    for (at, sender, value) in rows {
        sqlx::query(
            "INSERT INTO telemetry (timestamp_ms, data_type, sender_id, values_json) VALUES (?1, 'FLIGHT_STATE', ?2, ?3)",
        )
        .bind(at)
        .bind(sender)
        .bind(format!("[{value}.0]"))
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;
    root
}

async fn seed(state: &AppState, root: &std::path::Path, now_ms: u64) {
    let _ = crate::fc_phase::seed::seed_post_launch_hold(state, root, now_ms).await;
}

fn held(state: &AppState) -> bool {
    fc_reports_post_launch(state) && !automatic_abort_allowed(state)
}
fn free(state: &AppState) -> bool {
    !fc_reports_post_launch(state) && automatic_abort_allowed(state)
}

/// Restart with a silent FC 5 min after it reported In flight: refused, and
/// it stays refused past the live 60 s hold.
#[tokio::test]
async fn a_recent_post_launch_row_holds_automatic_aborts_with_a_silent_fc() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, _router, _seen, path) = fixture().await;
    state.set_preexisting_flight_state_for_test(FlightState::Startup);
    let now = NOW_MS as i64;
    let root = recordings(&[
        (now - 20 * MIN, "FC", FlightState::Armed as u8),
        (now - 5 * MIN, "FC", FlightState::InFlight as u8),
        // The station's own newer pre-launch report is not the FC's.
        (now - MIN, "GS", FlightState::Idle as u8),
    ])
    .await;
    seed(&state, &root, NOW_MS).await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    assert!(held(&state));
    assert_eq!(launch_happened(&state), Some(true));
    state
        .fc_phase
        .age_hold_for_test(std::time::Duration::from_secs(600));
    assert!(held(&state), "a seeded hold has no 60 s expiry");
    assert!(
        state
            .notifications_snapshot()
            .iter()
            .any(|n| n.message.contains("automatic aborts stay off"))
    );
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_file(path);
}

/// Older than 30 min, or a pre-launch last FC report: nothing is seeded.
#[tokio::test]
async fn an_old_or_pre_launch_row_seeds_nothing() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let now = NOW_MS as i64;
    for rows in [
        vec![(now - 31 * MIN, "FC", FlightState::Landed as u8)],
        vec![
            (now - 10 * MIN, "FC", FlightState::Launch as u8),
            (now - 2 * MIN, "FC", FlightState::Idle as u8),
        ],
    ] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        let root = recordings(&rows).await;
        seed(&state, &root, NOW_MS).await;
        assert!(free(&state), "{rows:?}");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(path);
    }
}

/// A seeded hold ends with a pre-launch FC report, and with Reset all.
#[tokio::test]
async fn a_seeded_hold_ends_with_a_pre_launch_fc_report_or_reset_all() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let now = NOW_MS as i64;
    let root = recordings(&[(now - 3 * MIN, "FC", FlightState::Landed as u8)]).await;
    for end in ["fc idle", "reset all"] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        seed(&state, &root, NOW_MS).await;
        assert!(held(&state), "{end}");
        if end == "fc idle" {
            fc_reports(&state, FlightState::Idle as u8);
        } else {
            state
                .automatic_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        assert!(free(&state), "{end}");
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_dir_all(root);
}

/// A seeded hold ends when Launch is unlocked.
#[tokio::test]
async fn a_seeded_hold_ends_with_a_launch_lock_release() {
    crate::mode_suite!(Hitl);
    let (state, _sent, _peer) = super::super::super::tests::button_test_state().await;
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    let journal = std::env::temp_dir().join(format!(
        "fc-seed-journal-{:032x}.json",
        rand::random::<u128>()
    ));
    *state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(journal.clone(), false, None, 10_000, 0).unwrap();
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    let now = NOW_MS as i64;
    let root = recordings(&[(now - 3 * MIN, "FC", FlightState::Launch as u8)]).await;
    seed(&state, &root, NOW_MS).await;
    assert!(fc_reports_post_launch(&state));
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
    let missing =
        std::env::temp_dir().join(format!("fc-seed-none-{:032x}", rand::random::<u128>()));
    seed(&state, &missing, NOW_MS).await;
    assert!(free(&state));
    let empty = recordings(&[]).await;
    seed(&state, &empty, NOW_MS).await;
    assert!(free(&state));
    let garbage = std::env::temp_dir().join(format!("fc-seed-bad-{:032x}", rand::random::<u128>()));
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
    seed(&state, &garbage, NOW_MS).await;
    assert!(free(&state));
    let _ = std::fs::remove_dir_all(empty);
    let _ = std::fs::remove_dir_all(garbage);
    let _ = std::fs::remove_file(path);
}

/// Clock handling: a row newer than the station clock (a Pi without RTC
/// booted with an old time) or an unset station clock cannot be judged, so a
/// post-launch row is seeded.
#[tokio::test]
async fn a_post_launch_row_the_clock_cannot_judge_is_seeded() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let now = NOW_MS as i64;
    let root = recordings(&[(now + 10 * MIN, "FC", FlightState::InFlight as u8)]).await;
    for clock in [NOW_MS, 5_000] {
        let (state, _router, _seen, path) = fixture().await;
        state.set_preexisting_flight_state_for_test(FlightState::Idle);
        seed(&state, &root, clock).await;
        assert!(held(&state), "clock {clock}");
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_dir_all(root);
}
