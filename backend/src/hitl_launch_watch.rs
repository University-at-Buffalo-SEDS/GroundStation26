//! HITL: a Launch was sent and Reset all boards has not completed since
//! (to-do 413). The boards may then still be in the launch state, so the
//! action policy carries a warning the app shows at a valve press.
//!
//! Presentation only. Nothing here sends, holds, delays, refuses or changes a
//! command, and nothing reads it for admission: the launch path, ABORT and
//! every gate are untouched. The watch observes from outside:
//! - set (HITL only) when the station's own "Launch was sent" latch rises, or
//!   when the local flight state enters a launch or flight state;
//! - cleared only when a Reset all boards completes (in any mode).
//!
//! It is kept in a small file so a station restart keeps it; the boards do
//! not forget their state when the station restarts.

use crate::types::FlightState;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The warning text the app shows.
pub const MESSAGE: &str = "A Launch was sent in HITL and Reset all boards has not been used since. The boards may still be in the launch state: a valve press may be ignored or act differently than shown. Use Reset all boards before using the valves.";

/// The commands the warning is shown for: the manual valves (both
/// directions) and the fill and dump test's two valve-moving presses (Start,
/// Open Dump and Vent; to-do 697). Only the notice and the post-press alert
/// read this list; what each command sends is unchanged.
pub const VALVE_COMMANDS: [&str; 9] = [
    "Dump",
    "NormallyOpen",
    "Pilot",
    "Nitrogen",
    "NitrogenClose",
    "Nitrous",
    "NitrousClose",
    "StartFillDumpTest",
    "OpenDumpForTest",
];

const POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// The action policy's `hitl_launch_reset` field.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Warning {
    pub message: String,
    /// When the station first saw the Launch (UTC ms).
    pub launch_seen_utc_ms: i64,
    /// Commands whose press shows the warning.
    pub commands: Vec<String>,
}

impl Warning {
    /// The warning for a Launch first seen at `launch_seen_utc_ms`. An RRLS
    /// builds it from the time its primary reports (primary_mirror).
    pub fn seen_at(launch_seen_utc_ms: i64) -> Self {
        Self {
            message: MESSAGE.to_string(),
            launch_seen_utc_ms,
            commands: VALVE_COMMANDS.iter().map(|c| c.to_string()).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Saved {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch_seen_utc_ms: Option<i64>,
}

#[derive(Debug, Default)]
struct Inner {
    saved: Saved,
    path: Option<PathBuf>,
    last_latched: bool,
    last_flying: bool,
    dirty: bool,
}

#[derive(Debug, Default)]
pub struct Watch {
    inner: Mutex<Inner>,
}

fn flying(state: FlightState) -> bool {
    matches!(
        state,
        FlightState::Launch
            | FlightState::Ascent
            | FlightState::Coast
            | FlightState::Apogee
            | FlightState::Descent
            | FlightState::Reefing
            | FlightState::InFlight
    )
}

impl Watch {
    /// The station's watch, restored from its file (`GS_HITL_LAUNCH_WATCH_STATE`,
    /// else `backend/data/hitl-launch-not-reset.json`). An unreadable file
    /// keeps the warning on: it only ever shows text.
    pub fn environment() -> Self {
        let path = std::env::var_os("GS_HITL_LAUNCH_WATCH_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("backend/data/hitl-launch-not-reset.json"));
        Self::open(
            path,
            crate::telemetry_task::get_current_timestamp_ms() as i64,
        )
    }

    fn open(path: PathBuf, now_utc_ms: i64) -> Self {
        let saved = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Saved>(&bytes).unwrap_or_else(|error| {
                log::warn!(
                    "HITL launch watch {} unreadable ({error}); keeping the valve warning on",
                    path.display()
                );
                Saved {
                    launch_seen_utc_ms: Some(now_utc_ms),
                }
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(error) => {
                log::warn!(
                    "HITL launch watch {} unreadable ({error}); keeping the valve warning on",
                    path.display()
                );
                Saved {
                    launch_seen_utc_ms: Some(now_utc_ms),
                }
            }
        };
        Self {
            inner: Mutex::new(Inner {
                saved,
                path: Some(path),
                ..Default::default()
            }),
        }
    }

    /// One observation. Marks on a rising edge only, and only in HITL, so a
    /// station left in Landed after a Reset all boards is not marked again.
    /// Returns true when the warning changed.
    pub fn observe(&self, hitl: bool, latched: bool, flight: FlightState, now_utc_ms: i64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let flying = flying(flight);
        let edge = (latched && !inner.last_latched) || (flying && !inner.last_flying);
        inner.last_latched = latched;
        inner.last_flying = flying;
        if hitl && edge && inner.saved.launch_seen_utc_ms.is_none() {
            inner.saved.launch_seen_utc_ms = Some(now_utc_ms);
            inner.dirty = true;
            return true;
        }
        false
    }

    /// A Reset all boards completed. Returns true when the warning cleared.
    pub fn note_reset_all_completed(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.saved.launch_seen_utc_ms.take().is_some() {
            inner.dirty = true;
            return true;
        }
        false
    }

    /// The warning, shown in HITL only.
    pub fn warning(&self, hitl: bool) -> Option<Warning> {
        if !hitl {
            return None;
        }
        let at = self.inner.lock().unwrap().saved.launch_seen_utc_ms?;
        Some(Warning::seen_at(at))
    }

    fn needs_save(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.dirty && inner.path.is_some()
    }

    /// Writes the file after a change (temp file, then rename).
    fn persist(&self) {
        let (path, saved) = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.dirty {
                return;
            }
            inner.dirty = false;
            let Some(path) = inner.path.clone() else {
                return;
            };
            (path, inner.saved)
        };
        let result = (|| -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&saved)?)?;
            std::fs::rename(&tmp, &path)
        })();
        if let Err(error) = result {
            log::warn!("HITL launch watch {} not saved: {error}", path.display());
            self.inner.lock().unwrap().dirty = true;
        }
    }
}

/// Polls the latch and the flight state; sends nothing.
pub async fn service(
    state: Arc<crate::state::AppState>,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
) {
    loop {
        let hitl = crate::runtime_mode::is_hitl();
        let changed = state.hitl_launch_watch.observe(
            hitl,
            state.launch_indicator_latched(),
            state.local_flight_state_snapshot(),
            crate::telemetry_task::get_current_timestamp_ms() as i64,
        );
        if state.hitl_launch_watch.needs_save() {
            let watch = state.hitl_launch_watch.clone();
            let _ = tokio::task::spawn_blocking(move || watch.persist()).await;
        }
        if changed {
            log::warn!("HITL: Launch seen; valve presses warn until Reset all boards completes");
            state.broadcast_action_policy_snapshot();
        }
        tokio::select! {
            _ = tokio::time::sleep(POLL) => {}
            _ = shutdown_rx.recv() => break,
        }
    }
}

/// Called when a Reset all boards completes.
pub(crate) fn reset_all_completed(state: &crate::state::AppState) {
    if state.hitl_launch_watch.note_reset_all_completed() {
        log::info!("Reset all boards completed: HITL valve warning cleared");
    }
}

#[cfg(test)]
#[path = "hitl_launch_watch/tests.rs"]
mod tests;
