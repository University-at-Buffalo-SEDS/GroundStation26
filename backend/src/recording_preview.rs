//! The small chart on each saved fire and flight in the station's lists
//! (`GET /api/fire_archive`, `GET /api/recordings/flights`): about 100
//! points of thrust (N) or altitude (m) against time, so a client (the app,
//! FlightForge's station integration) can draw a card without downloading
//! the record.
//!
//! `preview: {x_s: [...], y: [...], kind: "thrust_n" | "altitude_m"}`, null
//! when the record has no such data. Peaks survive the downsampling (each
//! bucket keeps its minimum and maximum).
//!
//! Computed once and kept in a sidecar, `preview.json`, beside the record (the
//! fire's archive folder, the capture's folder). The sidecar names the files
//! it was made from (size and modification time), so a list reads only that
//! small file, and a record whose data changed (an SD file merged in, a thrust
//! curve rewritten) gets a fresh preview on its next list. Old records get
//! theirs on their first list. Read only otherwise: nothing here changes a
//! record, a capture or live state.
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Most points in a preview.
pub(crate) const PREVIEW_POINTS: usize = 100;
/// The sidecar beside each record.
pub(crate) const SIDECAR: &str = "preview.json";
/// Bumped when the preview's computation changes: every sidecar is redone.
const VERSION: u32 = 1;

pub(crate) const THRUST: &str = "thrust_n";
pub(crate) const ALTITUDE: &str = "altitude_m";

fn r(v: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    let out = (v * scale).round() / scale;
    if out == 0.0 { 0.0 } else { out }
}

/// At most `max` of `points` (time-ordered): the first and last, then each
/// bucket's minimum and maximum in time order, so peaks and dips survive.
pub(crate) fn downsample(points: &[[f64; 2]], max: usize) -> Vec<[f64; 2]> {
    let n = points.len();
    if n <= max.max(4) {
        return points.to_vec();
    }
    let inner = &points[1..n - 1];
    let buckets = (max - 2) / 2;
    let mut out = Vec::with_capacity(max);
    out.push(points[0]);
    for b in 0..buckets {
        let slice = &inner[b * inner.len() / buckets..(b + 1) * inner.len() / buckets];
        if slice.is_empty() {
            continue;
        }
        let (mut lo, mut hi) = (0, 0);
        for (i, p) in slice.iter().enumerate() {
            if p[1] < slice[lo][1] {
                lo = i;
            }
            if p[1] > slice[hi][1] {
                hi = i;
            }
        }
        out.push(slice[lo.min(hi)]);
        if lo != hi {
            out.push(slice[lo.max(hi)]);
        }
    }
    out.push(points[n - 1]);
    out
}

/// A list row's preview of `points` (`[t_s, value]`), or null with fewer
/// than two finite points. Times to 0.01 s, values to 0.1.
pub(crate) fn preview(points: &[[f64; 2]], kind: &str) -> Value {
    let finite: Vec<[f64; 2]> = points
        .iter()
        .copied()
        .filter(|p| p[0].is_finite() && p[1].is_finite())
        .collect();
    if finite.len() < 2 {
        return Value::Null;
    }
    let picked = downsample(&finite, PREVIEW_POINTS);
    json!({
        "x_s": picked.iter().map(|p| r(p[0], 2)).collect::<Vec<_>>(),
        "y": picked.iter().map(|p| r(p[1], 1)).collect::<Vec<_>>(),
        "kind": kind,
    })
}

/// What a preview was made from: the version and each file's size and
/// modification time (`-` for a missing file).
fn basis(tag: &str, files: &[PathBuf]) -> String {
    let mut out = format!("v{VERSION}|{tag}");
    for file in files {
        let name = file.file_name().map(|n| n.to_string_lossy().into_owned());
        let stamp = std::fs::metadata(file).ok().map(|m| {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("{}:{mtime}", m.len())
        });
        out.push_str(&format!(
            "|{}={}",
            name.unwrap_or_default(),
            stamp.as_deref().unwrap_or("-")
        ));
    }
    out
}

/// The sidecar's preview, when it was made from `basis`.
fn read_cached(folder: &Path, basis: &str) -> Option<Value> {
    let text = std::fs::read(folder.join(SIDECAR)).ok()?;
    let doc: Value = serde_json::from_slice(&text).ok()?;
    (doc["basis"] == basis).then(|| doc["preview"].clone())
}

fn write_cached(folder: &Path, basis: &str, preview: &Value) {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = folder.join(format!("{SIDECAR}.{}-{n}.partial", std::process::id()));
    let doc = json!({"format": "gs26.list_preview", "basis": basis, "preview": preview});
    let result = std::fs::write(&tmp, serde_json::to_vec(&doc).unwrap_or_default())
        .and_then(|_| std::fs::rename(&tmp, folder.join(SIDECAR)));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&tmp);
        log::info!("list preview not kept in {}: {error}", folder.display());
    }
}

/// The cached preview of `folder` made from `basis`, else `compute`'s, kept.
fn cached_or(folder: &Path, basis: &str, compute: impl FnOnce() -> Value) -> Value {
    if let Some(hit) = read_cached(folder, basis) {
        return hit;
    }
    let preview = compute();
    write_cached(folder, basis, &preview);
    preview
}

/// A fire archive record's preview: its thrust curve (`thrust.csv`, the burn
/// report's curve, `t_s` from ignition). `folder` is the record's folder.
pub(crate) fn fire(folder: &Path) -> Value {
    let csv = folder.join("thrust.csv");
    if !csv.is_file() {
        return Value::Null;
    }
    let basis = basis("fire", std::slice::from_ref(&csv));
    cached_or(folder, &basis, || {
        let text = std::fs::read_to_string(&csv).unwrap_or_default();
        let points: Vec<[f64; 2]> = text
            .lines()
            .filter(|l| !l.starts_with('#') && !l.starts_with("t_s"))
            .filter_map(|l| {
                let (t, f) = l.split_once(',')?;
                Some([t.trim().parse().ok()?, f.trim().parse().ok()?])
            })
            .collect();
        preview(&points, THRUST)
    })
}

/// A saved flight's preview: the altitude curve the flight review draws
/// (`altitude_curve`, seconds from its curve zero) from `replay_id`, the
/// flight's best data.
pub(crate) async fn flight(root: &Path, capture_id: &str, replay_id: &str) -> Value {
    use crate::recording_replay::sources;
    let Some(folder) = sources::capture_folder(root, capture_id).await else {
        return Value::Null;
    };
    let Some(manifest) = crate::recording_store::read_manifest(&folder) else {
        return Value::Null;
    };
    let db = folder.join(crate::recording_store::CAPTURE_FILE);
    let mut files = vec![db.clone()];
    files.extend(sources::attached_sd_files(&db).into_iter().map(|f| f.2));
    let basis = basis(replay_id, &files);
    if let Some(hit) = read_cached(&folder, &basis) {
        return hit;
    }
    let points = async {
        let pool = sources::open_uncached(root, replay_id).await.ok()?;
        let data = crate::flight_review::data::read_pool(&pool, None, None).await;
        pool.close().await;
        let summary =
            crate::flight_review::flight::compute(&data.ok()?, manifest.provenance.as_deref())?;
        Some(summary.altitude_curve)
    }
    .await;
    let preview = preview(&points.unwrap_or_default(), ALTITUDE);
    let (folder_owned, basis_owned, kept) = (folder.clone(), basis.clone(), preview.clone());
    let _ =
        tokio::task::spawn_blocking(move || write_cached(&folder_owned, &basis_owned, &kept)).await;
    preview
}

/// A launch or HITL capture was just saved: make the flight list's previews
/// now, in the background, so the next list only reads them.
pub(crate) fn flight_saved(root: &Path) {
    let root = root.to_path_buf();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            for f in crate::recording_replay::data_source::flights(&root).await {
                flight(&root, &f.capture_id, &f.replay_id).await;
            }
        });
    }
}

/// A fire record's curve was just saved: make its preview now.
pub(crate) fn fire_saved(folder: &Path) {
    fire(folder);
}

#[cfg(test)]
mod tests;
