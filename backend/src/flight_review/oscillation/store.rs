//! The analysis' saved settings and custom runs, one file per recording in
//! `<data>/loadcell_oscillation/`, apart from the recording: a recording is
//! never written. Saving needs an administrator (settings access
//! `loadcell_oscillation`); `routes.rs` checks.
use super::custom::RunSpec;
use super::{FORMAT, Saved, Settings};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub(crate) const DIR: &str = "loadcell_oscillation";
/// At most this many saved runs per recording.
pub(crate) const MAX_RUNS: usize = 24;

/// A custom FFT run saved with a recording: its settings (the result is
/// computed again from the recording when shown).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedRun {
    pub id: String,
    pub spec: RunSpec,
    pub saved_by: String,
    pub saved_ms: i64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    format: String,
    version: u32,
    source_id: String,
    settings: Option<Settings>,
    saved_by: String,
    saved_ms: i64,
    runs: Vec<SavedRun>,
}

/// The file of one recording: its id made file-safe, plus a short hash of
/// the exact id so two ids never share a file.
pub(crate) fn settings_path(root: &Path, id: &str) -> PathBuf {
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    let digest = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
    let hash: String = digest.as_ref()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    root.join(DIR).join(format!("{safe}-{hash}.json"))
}

fn read(root: &Path, id: &str) -> Stored {
    std::fs::read(settings_path(root, id))
        .ok()
        .and_then(|b| serde_json::from_slice::<Stored>(&b).ok())
        .filter(|s| s.source_id == id)
        .unwrap_or_default()
}

fn write(root: &Path, id: &str, mut stored: Stored) -> std::io::Result<()> {
    stored.format = format!("{FORMAT}-settings");
    stored.version = 2;
    stored.source_id = id.to_owned();
    crate::recording_store::write_atomic(
        &settings_path(root, id),
        &serde_json::to_vec_pretty(&stored).unwrap_or_default(),
    )
}

/// The saved settings of a recording, when there are valid ones.
pub(crate) fn read_saved(root: &Path, id: &str) -> Option<(Settings, Saved)> {
    let stored = read(root, id);
    let settings = stored.settings.filter(|s| s.validate().is_ok())?;
    Some((
        settings,
        Saved {
            saved_by: stored.saved_by,
            saved_ms: stored.saved_ms,
        },
    ))
}

/// Saves the settings, keeping the saved runs.
pub(crate) fn write_saved(
    root: &Path,
    id: &str,
    settings: &Settings,
    actor: &str,
    now_ms: i64,
) -> std::io::Result<Saved> {
    let mut stored = read(root, id);
    stored.settings = Some(settings.clone());
    stored.saved_by = actor.to_owned();
    stored.saved_ms = now_ms;
    write(root, id, stored)?;
    Ok(Saved {
        saved_by: actor.to_owned(),
        saved_ms: now_ms,
    })
}

/// The saved runs of a recording (valid ones only).
pub(crate) fn runs(root: &Path, id: &str) -> Vec<SavedRun> {
    read(root, id)
        .runs
        .into_iter()
        .filter(|r| r.spec.validate().is_ok())
        .collect()
}

/// Saves a run (a new id), keeping the settings; at most [`MAX_RUNS`].
pub(crate) fn add_run(
    root: &Path,
    id: &str,
    spec: &RunSpec,
    actor: &str,
    now_ms: i64,
) -> Result<Vec<SavedRun>, String> {
    let mut stored = read(root, id);
    if stored.runs.len() >= MAX_RUNS {
        return Err(format!(
            "At most {MAX_RUNS} runs are saved per recording; remove one first."
        ));
    }
    let next = stored
        .runs
        .iter()
        .filter_map(|r| r.id.strip_prefix("run-")?.parse::<u32>().ok())
        .max()
        .unwrap_or(0)
        + 1;
    stored.runs.push(SavedRun {
        id: format!("run-{next}"),
        spec: spec.clone(),
        saved_by: actor.to_owned(),
        saved_ms: now_ms,
    });
    let runs = stored.runs.clone();
    write(root, id, stored).map_err(|e| format!("Not saved: {e}"))?;
    Ok(runs)
}

/// Removes a saved run; None when there is no such run.
pub(crate) fn remove_run(
    root: &Path,
    id: &str,
    run: &str,
) -> Result<Option<Vec<SavedRun>>, String> {
    let mut stored = read(root, id);
    let before = stored.runs.len();
    stored.runs.retain(|r| r.id != run);
    if stored.runs.len() == before {
        return Ok(None);
    }
    let runs = stored.runs.clone();
    write(root, id, stored).map_err(|e| format!("Not removed: {e}"))?;
    Ok(Some(runs))
}
