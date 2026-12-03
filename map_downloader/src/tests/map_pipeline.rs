use super::*;
#[test]
fn direct_interface_runs_default_to_modest_concurrency() {
    assert_eq!(concurrency(None, false), DEFAULT_MAX_CONCURRENT);
    assert_eq!(concurrency(None, true), DEFAULT_DIRECT_MAX_CONCURRENT);
    assert_eq!(concurrency(Some("256"), true), 256);
    assert_eq!(concurrency(Some("0"), false), 1);
    assert_eq!(
        concurrency(Some("junk"), true),
        DEFAULT_DIRECT_MAX_CONCURRENT
    );
}
#[test]
fn eta_handles_stalls_invalid_rates_and_counter_limits() {
    for seconds in [
        None,
        Some(f64::MAX),
        Some(f64::NAN),
        Some(f64::INFINITY),
        Some(-1.0),
    ] {
        assert_eq!(progress::eta_text(seconds), "--");
    }
    assert_eq!(progress::eta_text(Some(0.0)), "0h00m00s");
    assert_eq!(progress::eta_text(Some(90.0)), "0h01m30s");
}
#[tokio::test]
async fn resume_scan_then_concurrent_writes_completes_with_one_pool_connection() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(100))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE tile_blobs(id INTEGER PRIMARY KEY,hash BLOB UNIQUE,image BLOB)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE tiles(z INTEGER,x INTEGER,y INTEGER,blob_id INTEGER,fetched_at INTEGER,PRIMARY KEY(z,x,y))",
    )
    .execute(&pool)
    .await
    .unwrap();
    upsert_tile_to_bundle(&pool, 17, 0, 0, &raster::image())
        .await
        .unwrap();
    upsert_tile_to_bundle(&pool, 16, 1, 0, b"other zoom")
        .await
        .unwrap();
    let mut pending: HashSet<_> = (0..257).map(|x| (x, 0)).collect();
    remove_saved_coords(&pool, 17, &[plan::ALL], &mut pending, 0)
        .await
        .unwrap();
    assert_eq!(pending.len(), 256);
    assert!(!pending.contains(&(0, 0)));
    let (writer, task) = storage::spawn(pool.clone(), std::env::temp_dir(), 0);
    tokio::time::timeout(
        Duration::from_secs(5),
        futures::future::join_all(pending.into_iter().map(|(x, y)| {
            let writer = writer.clone();
            async move {
                writer.save(17, x, y, b"new tile").await.unwrap();
            }
        })),
    )
    .await
    .unwrap();
    drop(writer);
    task.await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tiles WHERE z=17")
            .fetch_one(&pool)
            .await
            .unwrap(),
        257
    );
    let mut pending = HashSet::from([(999, 0)]);
    sqlx::query("DROP TABLE tiles")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        remove_saved_coords(&pool, 17, &[plan::ALL], &mut pending, 0)
            .await
            .is_err()
    );
    assert_eq!(
        pending,
        HashSet::from([(999, 0)]),
        "failed read must not be treated as a missing-tile scan"
    );
}
#[tokio::test]
async fn legacy_low_space_refuses_before_touching_old_tile_or_partial_file() {
    let dir = std::env::temp_dir().join(format!("gs-legacy-reserve-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("tile.jpg");
    fs::write(&path, b"old cached data").unwrap();
    assert!(
        write_tile_atomic_with_reserve(&path, &raster::image(), u64::MAX)
            .await
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), b"old cached data");
    assert!(!dir.join("tile.jpg.part").exists());
    fs::remove_dir_all(dir).unwrap();
}
#[tokio::test]
async fn oversized_tile_is_permanent_before_retry_budget_is_consumed() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = [0; 1024];
        let _ = stream.read(&mut request);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            network::MAX_TILE_BYTES + 1
        )
        .unwrap();
    });
    let root = std::env::temp_dir().join(format!("gs-oversized-tile-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let client = TileClient::from(
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap(),
    );
    let bytes = Arc::new(AtomicU64::new(0));
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        fetch_tile_with_retries(
            0,
            0,
            0,
            &root,
            &client,
            &bytes,
            None,
            None,
            40,
            &format!("http://{addr}"),
            false,
        ),
    )
    .await
    .unwrap();
    assert_eq!(outcome, TileOutcome::Permanent);
    assert_eq!(bytes.load(Ordering::Relaxed), 0);
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}
#[tokio::test]
async fn absent_imagery_is_unavailable_without_claiming_a_saved_tile() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        }
    });
    let root = std::env::temp_dir().join(format!("gs-unavailable-tile-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let client = TileClient::from(
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap(),
    );
    let bytes = Arc::new(AtomicU64::new(0));
    let url = format!("http://{addr}");
    assert_eq!(
        fetch_tile_with_retries(0, 0, 0, &root, &client, &bytes, None, None, 40, &url, false).await,
        TileOutcome::Unavailable
    );
    assert!(!root.join("0/0.jpg").exists());
    let pool = init_direct_bundle_pool(&root.join("tiles.sqlite3"), true)
        .await
        .unwrap();
    let (writer, task) = storage::spawn(pool.clone(), root.clone(), 0);
    assert_eq!(
        fetch_tile_with_retries_to_db(0, 0, 0, &client, &writer, &bytes, None, None, 40, &url)
            .await,
        TileOutcome::Unavailable
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tiles")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    drop(writer);
    task.await.unwrap();
    pool.close().await;
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}
#[cfg(unix)]
#[tokio::test]
async fn legacy_pack_low_space_preserves_committed_bundle_and_input_tiles() {
    const CHILD: &str = "GS_MAP_PACK_RESERVE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","map_pipeline_tests::legacy_pack_low_space_preserves_committed_bundle_and_input_tiles","--test-threads=1"]).env(CHILD,"1").env("MAP_MIN_FREE_MIB","1000000000").status().unwrap();
        assert!(status.success());
        return;
    }
    let root = std::env::temp_dir().join(format!("gs-map-pack-reserve-{}", std::process::id()));
    fs::create_dir_all(root.join("tiles/0/0")).unwrap();
    let tile = root.join("tiles/0/0/0.jpg");
    fs::write(&tile, b"input tile").unwrap();
    let path = root.join("tiles.sqlite3");
    let pool = init_direct_bundle_pool(&path, true).await.unwrap();
    upsert_tile_to_bundle(&pool, 1, 0, 0, b"committed tile")
        .await
        .unwrap();
    pool.close().await;
    let error = build_tile_bundle_sqlite(&root.join("tiles"), &path)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("disk space"));
    assert_eq!(fs::read(&tile).unwrap(), b"input tile");
    let pool = open_bundle_database(&path).await.unwrap();
    assert!(bundle_has_tile(&pool, 1, 0, 0).await.unwrap());
    assert!(!bundle_has_tile(&pool, 0, 0, 0).await.unwrap());
    pool.close().await;
    fs::remove_dir_all(root).unwrap();
}
