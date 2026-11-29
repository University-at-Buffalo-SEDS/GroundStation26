use super::*;

#[test]
fn coverage_keeps_north_america_at_low_zoom_and_launch_regions_at_high_zoom() {
    for z in MIN_ZOOM..=BASE_COVERAGE_MAX_ZOOM {
        assert_eq!(coverage_bounds(z), &[NA_BOUNDS]);
    }
    for z in BASE_COVERAGE_MAX_ZOOM + 1..=DEFAULT_MAX_ZOOM {
        assert_eq!(coverage_bounds(z), profile::detail_regions(z));
        assert!(coverage_bounds(z).contains(&profile::UB_BOUNDS));
        assert!(coverage_bounds(z).contains(&profile::MIDLAND_LAUNCH_BOUNDS));
        let (x, y) = lonlat_to_tile(-77.1941, 42.7004, z);
        let (x_min, x_max, y_min, y_max) = tile_range_for_bounds(URRG_BOUNDS, z);
        assert!((x_min..=x_max).contains(&x));
        assert!((y_min..=y_max).contains(&y));
    }
}

fn scratch(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "gs-map-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

#[tokio::test]
async fn first_download_creates_database_and_resume_keeps_tiles() {
    let root = scratch("create-resume");
    let path = root.join("new maps ?#%/tiles.sqlite3");
    assert!(!path.exists());
    let pool = init_direct_bundle_pool(&path, true).await.unwrap();
    upsert_tile_to_bundle(&pool, 0, 0, 0, b"tile-one")
        .await
        .unwrap();
    pool.close().await;
    assert!(path.is_file());
    let resumed = init_direct_bundle_pool(&path, true).await.unwrap();
    assert!(bundle_has_tile(&resumed, 0, 0, 0).await.unwrap());
    upsert_tile_to_bundle(&resumed, 1, 0, 0, b"tile-one")
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tile_blobs")
        .fetch_one(&resumed)
        .await
        .unwrap();
    assert_eq!(count, 1);
    resumed.close().await;
    let reset = init_direct_bundle_pool(&path, false).await.unwrap();
    assert!(!bundle_has_tile(&reset, 0, 0, 0).await.unwrap());
    reset.close().await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn station_can_read_committed_tiles_while_download_remains_open() {
    let root = scratch("concurrent-reader");
    let path = root.join("tiles.sqlite3");
    let writer = init_direct_bundle_pool(&path, true).await.unwrap();
    upsert_tile_to_bundle(&writer, 0, 0, 0, b"tile-one")
        .await
        .unwrap();
    let reader = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(&path).read_only(true))
        .await
        .unwrap();
    let mut transaction = writer.begin().await.unwrap();
    sqlx::query("INSERT INTO tiles(z,x,y,blob_id) SELECT 1,0,0,blob_id FROM tiles LIMIT 1")
        .execute(&mut *transaction)
        .await
        .unwrap();
    assert!(bundle_has_tile(&reader, 0, 0, 0).await.unwrap());
    assert!(!bundle_has_tile(&reader, 1, 0, 0).await.unwrap());
    transaction.commit().await.unwrap();
    assert!(bundle_has_tile(&reader, 1, 0, 0).await.unwrap());
    reader.close().await;
    writer.close().await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn legacy_bundling_creates_an_absent_output_database() {
    let root = scratch("legacy");
    let tiles = root.join("tiles");
    fs::create_dir_all(tiles.join("0/0")).unwrap();
    fs::write(tiles.join("0/0/0.jpg"), b"tile-one").unwrap();
    let path = root.join("output/tiles.sqlite3");
    build_tile_bundle_sqlite(&tiles, &path).await.unwrap();
    let pool = open_bundle_database(&path).await.unwrap();
    assert!(bundle_has_tile(&pool, 0, 0, 0).await.unwrap());
    pool.close().await;
    fs::remove_dir_all(root).unwrap();
}
