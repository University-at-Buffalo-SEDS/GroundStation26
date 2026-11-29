use super::*;

#[tokio::test]
async fn missing_bundle_and_unfinished_schema_are_retried_after_download() {
    let dir = std::env::temp_dir().join(format!(
        "gs-map-late-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join("tiles.sqlite3");
    let pool_cell = OnceCell::new();
    let mode_cell = OnceCell::new();
    assert!(open_tile_bundle(&pool_cell, &path).await.is_none());
    assert!(
        !path.exists(),
        "a read request must not create an empty database"
    );
    assert!(pool_cell.get().is_none());
    let writer = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    let reader = open_tile_bundle(&pool_cell, &path).await.unwrap();
    assert!(tile_db_mode(&reader, &mode_cell).await.is_none());
    assert!(mode_cell.get().is_none());
    sqlx::query("CREATE TABLE tiles (z INTEGER, x INTEGER, y INTEGER, blob_id INTEGER)")
        .execute(&writer)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE tile_blobs (id INTEGER PRIMARY KEY, image BLOB)")
        .execute(&writer)
        .await
        .unwrap();
    sqlx::query("INSERT INTO tile_blobs VALUES (1, X'FFD8FFD9')")
        .execute(&writer)
        .await
        .unwrap();
    sqlx::query("INSERT INTO tiles VALUES (5, 8, 11, 1)")
        .execute(&writer)
        .await
        .unwrap();
    assert!(matches!(
        tile_db_mode(&reader, &mode_cell).await,
        Some(TileDbMode::Deduped)
    ));
    let bytes: Vec<u8> = sqlx::query_scalar("SELECT b.image FROM tiles t JOIN tile_blobs b ON b.id=t.blob_id WHERE z=5 AND x=8 AND y=11")
        .fetch_one(&reader).await.unwrap();
    assert_eq!(bytes, [255, 216, 255, 217]);
    writer.close().await;
    reader.close().await;
    tokio::fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn legacy_inline_bundles_remain_supported() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE tiles (z INTEGER, x INTEGER, y INTEGER, image BLOB)")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        tile_db_mode(&pool, &OnceCell::new()).await,
        Some(TileDbMode::LegacyInline)
    ));
    pool.close().await;
}
