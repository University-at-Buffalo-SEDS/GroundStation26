//! Folding leftovers from older installs into the one bundle per layer.
//!
//! Older runs could leave, beside `tiles.sqlite3` / `terrain.sqlite3`:
//! - a tile directory (`tiles/{z}/{x}/{y}.jpg`, `terrain/{z}/{x}/{y}.png`) from
//!   the `--via-tiles` flow or an interrupted packaging step;
//! - a half-built bundle (`tiles.sqlite.tmp` from the Rust packager,
//!   `tiles.sqlite3.tmp` from tile_bundle.py).
//!
//! A direct-to-DB run reports them. With `MAP_MIGRATE_LEGACY=1`
//! (`download_map.py --migrate-legacy`, or yes at its prompt) it imports every
//! valid tile the bundle does not already have (keeping the file's time as the
//! fetch time), reads each imported tile back and compares it with its source,
//! and only then deletes the leftover file; tiles the bundle already holds make
//! the leftover redundant. Invalid files are left in place and counted. Empty
//! directories are removed afterwards. Inserts use small transactions with the
//! same reserve and RRLS checks as downloads; tiles outside the coverage are
//! pruned at the end of the run like any other.
use crate::budget::DatasetBudget;
use anyhow::{Context, Result};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// Tiles per import transaction (and at most 16 MiB of image data).
const BATCH_TILES: usize = 32;
const BATCH_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn requested() -> bool {
    std::env::var("MAP_MIGRATE_LEGACY")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// What an older install left beside a bundle.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Leftovers {
    pub directory: Option<PathBuf>,
    pub files: u64,
    pub bytes: u64,
    pub partial_bundles: Vec<PathBuf>,
}

impl Leftovers {
    pub(crate) fn is_empty(&self) -> bool {
        self.directory.is_none() && self.partial_bundles.is_empty()
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&entry.path(), out)?;
        } else if kind.is_file() {
            out.push(entry.path());
        }
    }
    Ok(())
}

/// The leftovers beside `bundle` for a layer whose tile directory is `tile_dir`.
pub(crate) fn find(bundle: &Path, tile_dir: &Path) -> Result<Leftovers> {
    let mut out = Leftovers::default();
    if tile_dir.is_dir() {
        let mut files = Vec::new();
        walk(tile_dir, &mut files)?;
        out.files = files.len() as u64;
        out.bytes = files
            .iter()
            .filter_map(|f| f.metadata().ok())
            .map(|m| m.len())
            .sum();
        out.directory = Some(tile_dir.to_path_buf());
    }
    for candidate in [bundle.with_extension("sqlite.tmp"), {
        let mut name = bundle.as_os_str().to_os_string();
        name.push(".tmp");
        PathBuf::from(name)
    }] {
        if candidate.is_file() && !out.partial_bundles.contains(&candidate) {
            out.partial_bundles.push(candidate);
        }
    }
    Ok(out)
}

pub(crate) fn describe(leftovers: &Leftovers) -> String {
    let mut parts = Vec::new();
    if let Some(dir) = &leftovers.directory {
        parts.push(format!(
            "{} ({} files, {})",
            dir.display(),
            crate::progress::count_text(leftovers.files),
            crate::progress::bytes_text(leftovers.bytes)
        ));
    }
    parts.extend(
        leftovers
            .partial_bundles
            .iter()
            .map(|p| p.display().to_string()),
    );
    parts.join(", ")
}

/// (z, x, y) of `root/{z}/{x}/{y}.{ext}`.
fn coordinate(root: &Path, file: &Path, ext: &str) -> Option<(u32, u32, u32)> {
    if !file.extension()?.to_str()?.eq_ignore_ascii_case(ext) {
        return None;
    }
    let rel = file.strip_prefix(root).ok()?;
    let parts: Vec<&str> = rel.iter().filter_map(|p| p.to_str()).collect();
    let [z, x, y] = parts.as_slice() else {
        return None;
    };
    let y = y.rsplit_once('.')?.0;
    Some((z.parse().ok()?, x.parse().ok()?, y.parse().ok()?))
}

/// What a migration did.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Migrated {
    pub imported: u64,
    pub already_saved: u64,
    pub invalid_kept: u64,
    pub removed_files: u64,
}

async fn saved_ok(pool: &SqlitePool, z: u32, x: u32, y: u32) -> Result<bool> {
    let row: Option<(i64, Vec<u8>, Vec<u8>)> = sqlx::query_as("SELECT length(b.image), substr(b.image, 1, 32), substr(b.image, -12) FROM tiles t JOIN tile_blobs b ON b.id = t.blob_id WHERE t.z = ? AND t.x = ? AND t.y = ?")
        .bind(i64::from(z))
        .bind(i64::from(x))
        .bind(i64::from(y))
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some_and(|(n, head, tail)| {
        n >= 0 && crate::raster::cached_header_ok(&head, &tail, n as u64)
    }))
}

struct Pending {
    z: u32,
    x: u32,
    y: u32,
    bytes: Vec<u8>,
    fetched_at: Option<i64>,
    source: Option<PathBuf>,
}

/// Inserts a batch in one transaction, then reads every row back and compares
/// it with its source; returns the verified sources.
async fn commit(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    reserve: u64,
    batch: &mut Vec<Pending>,
) -> Result<Vec<Option<PathBuf>>> {
    if batch.is_empty() {
        return Ok(Vec::new());
    }
    let incoming: u64 = batch.iter().map(|p| p.bytes.len() as u64).sum();
    crate::storage::ensure_space(
        directory,
        reserve
            .saturating_add(incoming)
            .saturating_add(16 * 1024 * 1024),
    )?;
    crate::prune::before_step(pool, budget, directory, reserve).await?;
    let mut tx = pool.begin().await?;
    for p in batch.iter() {
        let hash = blake3::hash(&p.bytes);
        let blob: i64 = sqlx::query_scalar("INSERT INTO tile_blobs(hash,image) VALUES(?,?) ON CONFLICT(hash) DO UPDATE SET hash=excluded.hash RETURNING id")
            .bind(hash.as_bytes().as_slice())
            .bind(&p.bytes)
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query("INSERT OR REPLACE INTO tiles(z,x,y,blob_id,fetched_at) VALUES(?,?,?,?,?)")
            .bind(i64::from(p.z))
            .bind(i64::from(p.x))
            .bind(i64::from(p.y))
            .bind(blob)
            .bind(p.fetched_at)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    crate::prune::after_step(pool, budget).await?;
    let mut verified = Vec::new();
    for p in batch.drain(..) {
        let saved: Vec<u8> = sqlx::query_scalar("SELECT b.image FROM tiles t JOIN tile_blobs b ON b.id = t.blob_id WHERE t.z = ? AND t.x = ? AND t.y = ?")
            .bind(i64::from(p.z))
            .bind(i64::from(p.x))
            .bind(i64::from(p.y))
            .fetch_one(pool)
            .await?;
        anyhow::ensure!(
            saved == p.bytes,
            "imported tile {}/{}/{} does not read back identically; leftovers kept",
            p.z,
            p.x,
            p.y
        );
        verified.push(p.source);
    }
    Ok(verified)
}

fn remove_empty_dirs(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                remove_empty_dirs(&entry.path());
            }
        }
    }
    // Fails (and keeps the directory) unless it is empty.
    let _ = std::fs::remove_dir(dir);
}

/// Imports a tile directory and deletes each file once the bundle verifiably
/// holds its tile.
pub(crate) async fn migrate_directory(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    root: &Path,
    ext: &str,
) -> Result<Migrated> {
    let reserve = crate::storage::minimum_free_bytes()?;
    let mut files = Vec::new();
    walk(root, &mut files)?;
    files.sort();
    let mut out = Migrated::default();
    let mut batch: Vec<Pending> = Vec::new();
    let mut batch_bytes = 0usize;
    let mut done: Vec<PathBuf> = Vec::new();
    for file in files {
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".part") {
            // An interrupted atomic write: never a complete tile.
            done.push(file);
            continue;
        }
        let Some((z, x, y)) = coordinate(root, &file, ext) else {
            out.invalid_kept += 1;
            continue;
        };
        if !crate::raster::cached_file_ok(&file).unwrap_or(false) {
            out.invalid_kept += 1;
            continue;
        }
        if saved_ok(pool, z, x, y).await? {
            out.already_saved += 1;
            done.push(file);
            continue;
        }
        let bytes = std::fs::read(&file).with_context(|| format!("read {}", file.display()))?;
        let fetched_at = file
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        batch_bytes += bytes.len();
        batch.push(Pending {
            z,
            x,
            y,
            bytes,
            fetched_at,
            source: Some(file),
        });
        if batch.len() >= BATCH_TILES || batch_bytes >= BATCH_BYTES {
            let verified = commit(pool, budget, directory, reserve, &mut batch).await?;
            out.imported += verified.len() as u64;
            done.extend(verified.into_iter().flatten());
            batch_bytes = 0;
        }
    }
    let verified = commit(pool, budget, directory, reserve, &mut batch).await?;
    out.imported += verified.len() as u64;
    done.extend(verified.into_iter().flatten());
    for file in done {
        if std::fs::remove_file(&file).is_ok() {
            out.removed_files += 1;
        }
    }
    remove_empty_dirs(root);
    Ok(out)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

/// Imports the tiles of a half-built bundle, then deletes it (and its WAL
/// files) once every tile it held is verifiably in the bundle.
pub(crate) async fn migrate_bundle(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    partial: &Path,
) -> Result<Migrated> {
    use futures::TryStreamExt;
    use sqlx::Row;
    let reserve = crate::storage::minimum_free_bytes()?;
    let mut out = Migrated::default();
    {
        // Opened read-write so SQLite can apply a leftover WAL before reading.
        let source = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(partial))
            .await
            .with_context(|| format!("open {}", partial.display()))?;
        let mut rows = sqlx::query(
            "SELECT t.z, t.x, t.y, b.image FROM tiles t JOIN tile_blobs b ON b.id = t.blob_id",
        )
        .fetch(&source);
        let mut batch = Vec::new();
        let mut batch_bytes = 0usize;
        while let Some(row) = rows.try_next().await? {
            let (z, x, y): (i64, i64, i64) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
            let bytes: Vec<u8> = row.try_get(3)?;
            let (Ok(z), Ok(x), Ok(y)) = (u32::try_from(z), u32::try_from(x), u32::try_from(y))
            else {
                out.invalid_kept += 1;
                continue;
            };
            let valid = bytes.len() <= crate::network::MAX_TILE_BYTES
                && crate::raster::cached_header_ok(
                    &bytes[..bytes.len().min(32)],
                    &bytes[bytes.len().saturating_sub(12)..],
                    bytes.len() as u64,
                );
            if !valid {
                out.invalid_kept += 1;
                continue;
            }
            if saved_ok(pool, z, x, y).await? {
                out.already_saved += 1;
                continue;
            }
            batch_bytes += bytes.len();
            batch.push(Pending {
                z,
                x,
                y,
                bytes,
                fetched_at: None,
                source: None,
            });
            if batch.len() >= BATCH_TILES || batch_bytes >= BATCH_BYTES {
                out.imported += commit(pool, budget, directory, reserve, &mut batch)
                    .await?
                    .len() as u64;
                batch_bytes = 0;
            }
        }
        out.imported += commit(pool, budget, directory, reserve, &mut batch)
            .await?
            .len() as u64;
        drop(rows);
        source.close().await;
    }
    for path in [
        partial.to_path_buf(),
        sidecar(partial, "-wal"),
        sidecar(partial, "-shm"),
        sidecar(partial, "-journal"),
    ] {
        if path.exists() && std::fs::remove_file(&path).is_ok() {
            out.removed_files += 1;
        }
    }
    Ok(out)
}

/// Reports leftovers, or migrates them when asked. Called before planning, so
/// imported tiles are not downloaded again.
pub(crate) async fn handle(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    bundle: &Path,
    tile_dir: &Path,
    ext: &str,
) -> Result<()> {
    let leftovers = find(bundle, tile_dir)?;
    if leftovers.is_empty() {
        return Ok(());
    }
    // In the session's terminal UI, ask instead of only pointing at the flag.
    let asked = !requested()
        && crate::events::ask(
            "Older map data found",
            &format!(
                "Older map data beside {}: {}. Import it into the bundle and remove each leftover once its tiles are verified there?",
                bundle.display(),
                describe(&leftovers)
            ),
            &["Import and remove the leftovers", "Leave it (ask again next run)"],
            1,
        )
        .await
            == 0;
    if !requested() && !asked {
        println!(
            "Older map data beside {}: {}. Run with --migrate-legacy to import it into the bundle and remove the leftovers after verification.",
            bundle.display(),
            describe(&leftovers)
        );
        return Ok(());
    }
    let directory = bundle
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    println!(
        "Migrating older map data into {}: {}",
        bundle.display(),
        describe(&leftovers)
    );
    for partial in &leftovers.partial_bundles {
        let m = migrate_bundle(pool, budget, directory, partial)
            .await
            .with_context(|| format!("migrating {}; nothing removed from it", partial.display()))?;
        println!(
            "  {}: imported {}, already saved {}, invalid {}; {}",
            partial.display(),
            m.imported,
            m.already_saved,
            m.invalid_kept,
            if m.invalid_kept == 0 {
                "removed"
            } else {
                "removed (invalid rows were not importable)"
            }
        );
    }
    if let Some(root) = &leftovers.directory {
        let m = migrate_directory(pool, budget, directory, root, ext)
            .await
            .with_context(|| {
                format!(
                    "migrating {}; verified files only were removed",
                    root.display()
                )
            })?;
        println!(
            "  {}: imported {}, already saved {}, removed {} file(s){}",
            root.display(),
            m.imported,
            m.already_saved,
            m.removed_files,
            if m.invalid_kept > 0 {
                format!(
                    "; {} invalid or unrecognised file(s) left in place",
                    m.invalid_kept
                )
            } else {
                String::new()
            }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "gs-legacy-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    async fn image_at(pool: &SqlitePool, z: i64, x: i64, y: i64) -> Option<Vec<u8>> {
        sqlx::query_scalar("SELECT b.image FROM tiles t JOIN tile_blobs b ON b.id = t.blob_id WHERE t.z = ? AND t.x = ? AND t.y = ?").bind(z).bind(x).bind(y).fetch_optional(pool).await.unwrap()
    }

    #[test]
    fn coordinates_come_only_from_z_x_y_files() {
        let root = Path::new("/r/tiles");
        assert_eq!(
            coordinate(root, Path::new("/r/tiles/3/2/1.jpg"), "jpg"),
            Some((3, 2, 1))
        );
        assert_eq!(
            coordinate(root, Path::new("/r/tiles/3/2/1.JPG"), "jpg"),
            Some((3, 2, 1))
        );
        assert_eq!(
            coordinate(root, Path::new("/r/tiles/3/2/1.png"), "jpg"),
            None
        );
        assert_eq!(coordinate(root, Path::new("/r/tiles/3/1.jpg"), "jpg"), None);
        assert_eq!(
            coordinate(root, Path::new("/r/tiles/a/2/1.jpg"), "jpg"),
            None
        );
    }

    #[tokio::test]
    async fn directory_tiles_are_imported_verified_and_removed_one_clean_bundle_remains() {
        let root = scratch("dir");
        let bundle = root.join("tiles.sqlite3");
        let tiles = root.join("tiles");
        let image = crate::raster::image();
        let mut other = image.clone();
        let middle = other.len() / 2;
        other[middle] ^= 0x33;
        write(&tiles.join("2/1/1.jpg"), &image);
        write(&tiles.join("2/1/2.jpg"), &other);
        write(&tiles.join("2/1/3.jpg.part"), b"half");
        write(&tiles.join("2/1/4.jpg"), b"<html>not a tile</html>");
        write(&tiles.join("notes.txt"), b"x");
        let pool = crate::init_direct_bundle_pool(&bundle, true).await.unwrap();
        // The bundle already has 2/1/2 (newer): it wins and the file goes.
        crate::upsert_tile_to_bundle(&pool, 2, 1, 2, &image)
            .await
            .unwrap();
        let found = find(&bundle, &tiles).unwrap();
        assert_eq!(found.files, 5);
        assert!(found.partial_bundles.is_empty());
        let m = migrate_directory(&pool, None, &root, &tiles, "jpg")
            .await
            .unwrap();
        assert_eq!(
            m,
            Migrated {
                imported: 1,
                already_saved: 1,
                invalid_kept: 2,
                removed_files: 3
            }
        );
        assert_eq!(image_at(&pool, 2, 1, 1).await.unwrap(), image);
        assert_eq!(image_at(&pool, 2, 1, 2).await.unwrap(), image);
        assert!(image_at(&pool, 2, 1, 4).await.is_none());
        // Imported tiles keep the file's time, so --refresh-older-than sees their age.
        let at: Option<i64> =
            sqlx::query_scalar("SELECT fetched_at FROM tiles WHERE z = 2 AND x = 1 AND y = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(at.is_some());
        // Only the invalid/unrecognised files remain.
        assert!(tiles.join("2/1/4.jpg").exists() && tiles.join("notes.txt").exists());
        assert!(!tiles.join("2/1/1.jpg").exists() && !tiles.join("2/1/3.jpg.part").exists());
        std::fs::remove_file(tiles.join("2/1/4.jpg")).unwrap();
        std::fs::remove_file(tiles.join("notes.txt")).unwrap();
        remove_empty_dirs(&tiles);
        assert!(!tiles.exists());
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_half_built_bundle_is_folded_in_and_removed() {
        let root = scratch("partial");
        let bundle = root.join("tiles.sqlite3");
        let partial = root.join("tiles.sqlite.tmp");
        let image = crate::raster::image();
        let old = crate::init_direct_bundle_pool(&partial, true)
            .await
            .unwrap();
        crate::upsert_tile_to_bundle(&old, 4, 3, 2, &image)
            .await
            .unwrap();
        crate::upsert_tile_to_bundle(&old, 4, 3, 3, &image)
            .await
            .unwrap();
        old.close().await;
        let pool = crate::init_direct_bundle_pool(&bundle, true).await.unwrap();
        crate::upsert_tile_to_bundle(&pool, 4, 3, 3, &image)
            .await
            .unwrap();
        let found = find(&bundle, &root.join("tiles")).unwrap();
        assert_eq!(found.partial_bundles, vec![partial.clone()]);
        let m = migrate_bundle(&pool, None, &root, &partial).await.unwrap();
        assert_eq!((m.imported, m.already_saved, m.invalid_kept), (1, 1, 0));
        assert!(!partial.exists());
        assert_eq!(image_at(&pool, 4, 3, 2).await.unwrap(), image);
        assert!(find(&bundle, &root.join("tiles")).unwrap().is_empty());
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }
}
