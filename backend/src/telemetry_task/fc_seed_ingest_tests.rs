//! End to end for the start-up seed of the FC post-launch hold: a real FC
//! FLIGHT_STATE through packet ingest, the recording actor and its rolling
//! segment, then `fc_phase::seed` on the next start.
use super::*;
use crate::fc_phase::seed::{Seed, StartClock};

fn temp(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("fc-ingest-{tag}-{:032x}", rand::random::<u128>()))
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
/// the next start whatever the clock says; after a clean stop the same
/// recording seeds only by a clock that ran on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_fc_report_ingested_and_recorded_seeds_the_next_start() {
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
        };
        let ran_on = StartClock {
            now_ms: now,
            uptime_ms: Some(24 * 3_600_000),
        };
        for (root, clock, expected) in [
            (&crashed, restarted, true),
            (&root, restarted, false),
            (&root, ran_on, true),
        ] {
            let next = crate::state::tests::test_app_state().await;
            let seeded = crate::fc_phase::seed::seed_post_launch_hold(&next, root, clock).await;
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
