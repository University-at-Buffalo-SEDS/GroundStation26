//! The legacy flow's bundle build (`--via-tiles`): packs a tile directory
//! into the SQLite bundle after the download.
use crate::*;

pub(crate) async fn build_tile_bundle_sqlite(tiles_root: &Path, bundle_path: &Path) -> Result<()> {
    let resume = should_resume_bundle();
    let existing_bundle = bundle_path.exists();
    let tmp_path = bundle_path.with_extension("sqlite.tmp");
    let directory = bundle_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let reserve = storage::minimum_free_bytes()?;
    storage::ensure_space(directory, reserve.saturating_add(16 * 1024 * 1024))?;
    if !resume && tmp_path.exists() {
        fs::remove_file(&tmp_path)?;
    }

    let working_path = if resume {
        bundle_path.to_path_buf()
    } else {
        tmp_path.clone()
    };

    println!(
        "building tile bundle sqlite from {} -> {}",
        tiles_root.display(),
        bundle_path.display()
    );
    if resume {
        if existing_bundle {
            println!(
                "bundle resume enabled: appending into existing {}",
                bundle_path.display()
            );
        } else {
            println!(
                "bundle resume enabled: creating new {}",
                bundle_path.display()
            );
        }
    } else {
        println!("bundle resume disabled: rebuilding from scratch");
    }

    let pool = open_bundle_database(&working_path).await?;
    sqlx::query("PRAGMA journal_mode = WAL;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA synchronous = NORMAL;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA locking_mode = NORMAL;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA temp_store = MEMORY;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA cache_size = -262144;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA page_size = 8192;")
        .execute(&pool)
        .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tile_blobs (
            id INTEGER PRIMARY KEY,
            hash BLOB NOT NULL UNIQUE,
            image BLOB NOT NULL
        );",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tiles (
            z INTEGER NOT NULL,
            x INTEGER NOT NULL,
            y INTEGER NOT NULL,
            blob_id INTEGER NOT NULL,
            PRIMARY KEY (z, x, y)
        ) WITHOUT ROWID;",
    )
    .execute(&pool)
    .await?;

    let mut tx = pool.begin().await?;
    let commit_every: u64 = 10_000;
    let mut pending_writes: u64 = 0;
    let mut pending_bytes: u64 = 0;

    let mut inserted: u64 = 0;
    let mut skipped_existing: u64 = 0;
    let mut z_dirs: Vec<_> = fs::read_dir(tiles_root)?
        .flatten()
        .filter(|e| e.path().is_dir())
        .collect();
    z_dirs.sort_by_key(|e| e.file_name());

    for z_entry in z_dirs {
        let z_name = z_entry.file_name();
        let Some(z_str) = z_name.to_str() else {
            continue;
        };
        let Ok(z) = z_str.parse::<u32>() else {
            continue;
        };

        let mut x_dirs: Vec<_> = fs::read_dir(z_entry.path())?
            .flatten()
            .filter(|e| e.path().is_dir())
            .collect();
        x_dirs.sort_by_key(|e| e.file_name());

        for x_entry in x_dirs {
            let x_name = x_entry.file_name();
            let Some(x_str) = x_name.to_str() else {
                continue;
            };
            let Ok(x) = x_str.parse::<u32>() else {
                continue;
            };

            let mut y_files: Vec<_> = fs::read_dir(x_entry.path())?
                .flatten()
                .filter(|e| e.path().is_file())
                .collect();
            y_files.sort_by_key(|e| e.file_name());

            for y_entry in y_files {
                let path = y_entry.path();
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if ext != TILE_EXT {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Ok(y) = stem.parse::<u32>() else {
                    continue;
                };
                if resume {
                    let present: Option<i64> = sqlx::query_scalar(
                        "SELECT blob_id FROM tiles WHERE z = ? AND x = ? AND y = ? LIMIT 1",
                    )
                    .bind(i64::from(z))
                    .bind(i64::from(x))
                    .bind(i64::from(y))
                    .fetch_optional(&mut *tx)
                    .await?;
                    if present.is_some() {
                        skipped_existing += 1;
                        if skipped_existing.is_multiple_of(50_000) {
                            println!(
                                "bundle resume progress: skipped existing {skipped_existing} tiles"
                            );
                        }
                        continue;
                    }
                }
                use std::io::Read;
                let mut bytes = Vec::new();
                fs::File::open(&path)?
                    .take((network::MAX_TILE_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                anyhow::ensure!(
                    bytes.len() <= network::MAX_TILE_BYTES,
                    "saved tile exceeds512KiB; input files retained"
                );
                storage::ensure_space(
                    directory,
                    reserve
                        .saturating_add(pending_bytes)
                        .saturating_add(bytes.len() as u64)
                        .saturating_add(16 * 1024 * 1024),
                )?;
                let mut hasher = Hasher::new();
                hasher.update(&bytes);
                let hash = hasher.finalize();
                let hash_bytes = hash.as_bytes().to_vec();
                let blob_id = sqlx::query_scalar::<_, i64>(
                    "INSERT INTO tile_blobs (hash, image)
                     VALUES (?, ?)
                     ON CONFLICT(hash) DO UPDATE SET hash = excluded.hash
                     RETURNING id",
                )
                .bind(&hash_bytes)
                .bind(&bytes)
                .fetch_one(&mut *tx)
                .await?;

                sqlx::query("INSERT OR REPLACE INTO tiles (z, x, y, blob_id) VALUES (?, ?, ?, ?)")
                    .bind(i64::from(z))
                    .bind(i64::from(x))
                    .bind(i64::from(y))
                    .bind(blob_id)
                    .execute(&mut *tx)
                    .await?;
                inserted += 1;
                pending_writes += 1;
                pending_bytes = pending_bytes.saturating_add(bytes.len() as u64);
                if pending_writes >= commit_every || pending_bytes >= 16 * 1024 * 1024 {
                    tx.commit().await?;
                    tx = pool.begin().await?;
                    pending_writes = 0;
                    pending_bytes = 0;
                }
                if inserted.is_multiple_of(50_000) {
                    println!("bundle progress: inserted {inserted} tiles");
                }
            }
        }
    }

    tx.commit().await?;
    sqlx::query("ANALYZE;").execute(&pool).await?;
    sqlx::query("PRAGMA optimize;").execute(&pool).await?;
    // Fresh/append-only bundles need no whole-database rewrite. VACUUM can
    // otherwise consume another database-sized temporary allocation after
    // the download already respected its disk reserve.
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE);")
        .execute(&pool)
        .await?;
    println!("Map bundle finalized without a full-database VACUUM rewrite.");
    let unique_blobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tile_blobs")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    pool.close().await;

    if !resume {
        if bundle_path.exists() {
            fs::remove_file(bundle_path)?;
        }
        fs::rename(&tmp_path, bundle_path)?;
    }
    println!(
        "tile bundle ready: {} (inserted {}, skipped existing {}, {} unique blobs)",
        bundle_path.display(),
        inserted,
        skipped_existing,
        unique_blobs
    );
    Ok(())
}
