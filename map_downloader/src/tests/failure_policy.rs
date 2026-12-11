use super::*;

fn progress() -> progress::Progress {
    progress::Progress::start_with(
        progress::Phase {
            name: "imagery",
            unit: "tiles",
            levels: vec![progress::Level {
                label: "z1".into(),
                planned: 4,
                pending: 4,
            }],
            disk: None,
            reserve: 0,
        },
        false,
        None,
    )
}

#[tokio::test]
async fn without_the_ui_a_failing_tile_is_requeued_once_then_fails_the_level() {
    // MAP_ON_FAILURE is unset in tests: the long-standing quit policy.
    let progress = progress();
    let tally = LevelTally::default();
    let exhausted = || async { TileOutcome::Exhausted };
    let completes = || async { TileOutcome::Complete };
    let pass = |coords: Vec<(u32, u32, u32)>| {
        let (tally, progress) = (&tally, &progress);
        async move {
            let queues = TileQueues::default();
            for (x, y, round) in coords {
                if x == 0 {
                    queues
                        .settle(1, x, y, round, exhausted, || false, tally, progress)
                        .await;
                } else {
                    queues
                        .settle(1, x, y, round, completes, || false, tally, progress)
                        .await;
                }
            }
            queues
        }
    };
    let failed = run_tile_passes(1, vec![(0, 0), (1, 0), (1, 1)], pass, || false, &progress).await;
    assert_eq!(failed, 1);
    let snap = progress.snapshot();
    assert_eq!(snap.fetched, vec![2]);
    assert_eq!(snap.failed, 1);
    // Complete tiles never reach a decision; a broken writer keeps the tile for the next run.
    let queues = TileQueues::default();
    queues
        .settle(1, 0, 0, 1, exhausted, || true, &tally, &progress)
        .await;
    assert_eq!(queues.requeued.into_inner(), vec![(0, 0, 2)]);
    assert_eq!(queues.failed.load(Ordering::Relaxed), 0);
    progress.finish().await;
}
