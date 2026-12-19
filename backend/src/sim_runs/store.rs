//! Where runs live: `<data>/sim_runs/` holds each run as `<id>.json` (the
//! whole document) beside `<id>.meta.json` (what the list shows), the
//! settings (`settings.json`) and the saved presets (`presets.json`).
//! Retention removes unpinned runs from this directory only: nothing else on
//! the station (a recording, a flight plan) is ever touched.
use super::*;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) const DIR: &str = "sim_runs";
const SETTINGS: &str = "settings.json";
const PRESETS: &str = "presets.json";
const MAX_PRESETS: usize = 50;
/// A run document larger than this is refused (import).
pub(crate) const MAX_DOC_BYTES: usize = 16 << 20;

pub(crate) fn directory(state: &AppState) -> PathBuf {
    fp::directory(state)
        .parent()
        .unwrap_or(Path::new("."))
        .join(DIR)
}

/// `sim-<created_ms>-<8 hex>`: nothing else is ever read or removed.
pub(crate) fn valid_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("sim-") else {
        return false;
    };
    let Some((ms, hash)) = rest.split_once('-') else {
        return false;
    };
    !ms.is_empty()
        && ms.len() <= 16
        && ms.bytes().all(|b| b.is_ascii_digit())
        && hash.len() == 8
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn new_id(now_ms: i64, salt: &str) -> String {
    let hash = fp::fnv(&format!("{now_ms}{salt}{:?}", std::time::Instant::now()));
    format!("sim-{now_ms}-{}", &hash[..8])
}

// ------------------------------------------------------------------ settings

/// Retention and the landing circle (`GET/PUT /api/sim/settings`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct Settings {
    /// Unpinned runs older than this are removed (0: kept until `max_runs`).
    pub keep_days: u32,
    /// At most this many runs; the oldest unpinned go first.
    pub max_runs: u32,
    /// The allowed landing area around the pad (the checks and the maps).
    pub landing_radius_m: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            keep_days: 30,
            max_runs: 100,
            landing_radius_m: 2_000.0,
        }
    }
}

impl Settings {
    pub(crate) fn validate(&self) -> Result<(), Refusal> {
        if self.keep_days > 3650 {
            return Err(bad("keep_days must be 0..3650 (0: no age limit)."));
        }
        if !(1..=500).contains(&self.max_runs) {
            return Err(bad("max_runs must be 1..500."));
        }
        if !self.landing_radius_m.is_finite() || !(50.0..=50_000.0).contains(&self.landing_radius_m)
        {
            return Err(bad("landing_radius_m must be 50..50000 m."));
        }
        Ok(())
    }
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(value)?)?;
    std::fs::rename(tmp, path)
}

pub(crate) fn settings(dir: &Path) -> Settings {
    read_json(&dir.join(SETTINGS)).unwrap_or_default()
}

pub(crate) fn save_settings(dir: &Path, s: &Settings) -> std::io::Result<()> {
    write_json(&dir.join(SETTINGS), s)
}

// ------------------------------------------------------------------ presets

/// The station's own presets (always listed) then the saved ones.
pub(crate) fn presets(dir: &Path) -> Vec<Value> {
    let mut out = vec![
        json!({"id": "builtin-nominal", "name": "Nominal: the planner's settings", "builtin": true,
               "request": {"kind": "flight"}}),
        json!({"id": "builtin-windy", "name": "Windy: 9 m/s from the west", "builtin": true,
               "request": {"kind": "flight", "wind": {"speed_mps": 9.0, "from_deg": 270.0}}}),
        json!({"id": "builtin-loss50", "name": "50 % radio loss", "builtin": true,
               "request": {"kind": "flight", "radio_loss_pct": 50.0}}),
        json!({"id": "builtin-cut-apogee", "name": "Radio cut at 25 s (coast)", "builtin": true,
               "request": {"kind": "flight", "radio_cut_s": 25.0}}),
        json!({"id": "builtin-gt-loss30", "name": "Ground test, 30 % radio loss", "builtin": true,
               "request": {"kind": "ground_test", "radio_loss_pct": 30.0}}),
    ];
    out.extend(read_json::<Vec<Value>>(&dir.join(PRESETS)).unwrap_or_default());
    out
}

pub(crate) fn save_preset(dir: &Path, name: &str, request: &SimRequest) -> Result<Value, Refusal> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(bad("A preset needs a name of at most 80 characters."));
    }
    request.validate()?;
    let mut saved: Vec<Value> = read_json(&dir.join(PRESETS)).unwrap_or_default();
    saved.retain(|p| p["name"] != name);
    if saved.len() >= MAX_PRESETS {
        return Err(bad(format!("At most {MAX_PRESETS} saved presets.")));
    }
    let id = format!("preset-{}", &fp::fnv(name)[..8]);
    let preset = json!({"id": id, "name": name, "builtin": false, "request": request});
    saved.push(preset.clone());
    write_json(&dir.join(PRESETS), &saved).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The preset was not saved: {e}"),
        )
    })?;
    Ok(preset)
}

pub(crate) fn delete_preset(dir: &Path, id: &str) -> bool {
    let mut saved: Vec<Value> = read_json(&dir.join(PRESETS)).unwrap_or_default();
    let before = saved.len();
    saved.retain(|p| p["id"] != id);
    before != saved.len() && write_json(&dir.join(PRESETS), &saved).is_ok()
}

// ------------------------------------------------------------------ runs

pub(crate) fn doc_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

pub(crate) fn meta_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.meta.json"))
}

/// The list row of a document.
pub(crate) fn meta_of(doc: &Value) -> Value {
    let mut meta = serde_json::Map::new();
    for key in [
        "format",
        "version",
        "id",
        "label",
        "simulated",
        "name",
        "note",
        "pinned",
        "created_ms",
        "created_by",
        "kind",
        "engine",
        "status",
        "progress",
        "stage",
        "error",
        "inputs_summary",
        "headline",
        "preview",
        "imported",
        "station_mode",
        "request",
    ] {
        meta.insert(key.into(), doc[key].clone());
    }
    Value::Object(meta)
}

pub(crate) fn save(dir: &Path, doc: &Value) -> std::io::Result<()> {
    let id = doc["id"].as_str().unwrap_or_default();
    if !valid_id(id) {
        return Err(std::io::Error::other("invalid run id"));
    }
    write_json(&doc_path(dir, id), doc)?;
    write_json(&meta_path(dir, id), &meta_of(doc))
}

pub(crate) fn load(dir: &Path, id: &str) -> Option<Value> {
    valid_id(id).then(|| read_json(&doc_path(dir, id)))?
}

/// Every run's list row, newest first.
pub(crate) fn list(dir: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let id = name.strip_suffix(".meta.json")?;
            valid_id(id).then(|| read_json::<Value>(&e.path()))?
        })
        .collect();
    out.sort_by_key(|m| std::cmp::Reverse(m["created_ms"].as_i64().unwrap_or(0)));
    out
}

/// Changes the name, note or pin of a run (document and row).
pub(crate) fn edit(dir: &Path, id: &str, change: &Value) -> Result<Value, Refusal> {
    let mut doc = load(dir, id).ok_or((StatusCode::NOT_FOUND, "No such run.".to_string()))?;
    if let Some(name) = change.get("name") {
        let name = name.as_str().unwrap_or("").trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err(bad("A run's name is 1..80 characters."));
        }
        doc["name"] = json!(name);
    }
    if let Some(note) = change.get("note") {
        let note = note.as_str().unwrap_or("");
        if note.chars().count() > 2000 {
            return Err(bad("A note is limited to 2000 characters."));
        }
        doc["note"] = json!(note);
    }
    if let Some(pinned) = change.get("pinned") {
        doc["pinned"] = json!(
            pinned
                .as_bool()
                .ok_or_else(|| bad("pinned is true or false."))?
        );
    }
    save(dir, &doc).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}")))?;
    Ok(meta_of(&doc))
}

/// Removes one run (its two files): only a valid run id in this directory.
pub(crate) fn delete(dir: &Path, id: &str) -> bool {
    if !valid_id(id) {
        return false;
    }
    let a = std::fs::remove_file(doc_path(dir, id)).is_ok();
    let b = std::fs::remove_file(meta_path(dir, id)).is_ok();
    a || b
}

/// Applies the retention: unpinned runs older than `keep_days`, then the
/// oldest unpinned beyond `max_runs`. A running run is kept. Returns the ids
/// removed.
pub(crate) fn retain(dir: &Path, s: &Settings, now_ms: i64) -> Vec<String> {
    let rows = list(dir);
    let running = running_id();
    let mut removed = Vec::new();
    let mut kept = 0u32;
    for row in rows {
        let id = row["id"].as_str().unwrap_or("").to_string();
        let pinned = row["pinned"] == true;
        if pinned || running.as_deref() == Some(id.as_str()) {
            kept += 1;
            continue;
        }
        let age_days =
            (now_ms - row["created_ms"].as_i64().unwrap_or(now_ms)) as f64 / 86_400_000.0;
        let too_old = s.keep_days > 0 && age_days > f64::from(s.keep_days);
        if too_old || kept >= s.max_runs {
            if delete(dir, &id) {
                removed.push(id);
            }
        } else {
            kept += 1;
        }
    }
    if !removed.is_empty() {
        log::info!(
            "Simulator runs: retention removed {} run(s): {}",
            removed.len(),
            removed.join(", ")
        );
    }
    removed
}

/// Runs, pinned runs and bytes on disk.
pub(crate) fn storage(dir: &Path) -> Value {
    let rows = list(dir);
    let bytes: u64 = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("sim-"))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum();
    json!({"runs": rows.len(), "pinned": rows.iter().filter(|r| r["pinned"] == true).count(), "bytes": bytes})
}

// ------------------------------------------------------------------ running

/// The run in progress (one at a time per station) and stop requests.
#[derive(Default)]
struct Running {
    id: Option<String>,
    progress: f64,
    stage: String,
    stop: bool,
}

fn running() -> &'static Mutex<Running> {
    static RUNNING: std::sync::OnceLock<Mutex<Running>> = std::sync::OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

pub(crate) fn running_id() -> Option<String> {
    running().lock().unwrap().id.clone()
}

/// Claims the one run slot (false: another run is in progress).
pub(crate) fn claim(id: &str) -> bool {
    let mut r = running().lock().unwrap();
    if r.id.is_some() {
        return false;
    }
    *r = Running {
        id: Some(id.to_owned()),
        progress: 0.0,
        stage: "Queued".into(),
        stop: false,
    };
    true
}

pub(crate) fn set_progress(id: &str, progress: f64, stage: &str) {
    let mut r = running().lock().unwrap();
    if r.id.as_deref() == Some(id) {
        r.progress = progress;
        r.stage = stage.to_owned();
    }
}

/// `(progress, stage)` of the run in progress.
pub(crate) fn progress_of(id: &str) -> Option<(f64, String)> {
    let r = running().lock().unwrap();
    (r.id.as_deref() == Some(id)).then(|| (r.progress, r.stage.clone()))
}

/// Asks the run in progress to stop (true: it was running).
pub(crate) fn request_stop(id: &str) -> bool {
    let mut r = running().lock().unwrap();
    let hit = r.id.as_deref() == Some(id);
    if hit {
        r.stop = true;
    }
    hit
}

pub(crate) fn stop_requested(id: &str) -> bool {
    let r = running().lock().unwrap();
    r.id.as_deref() == Some(id) && r.stop
}

pub(crate) fn release(id: &str) {
    let mut r = running().lock().unwrap();
    if r.id.as_deref() == Some(id) {
        *r = Running::default();
    }
}
