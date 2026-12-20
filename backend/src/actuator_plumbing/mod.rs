//! Persistent desired drive plus nonce-correlated board confirmation.
//! Delivery ACKs and timed electrical cycles never certify mechanical position.
#[cfg(test)]
pub(crate) mod http_tests;
mod motion_journal;
mod motion_wire;
#[cfg(test)]
mod progress_tests;
#[cfg(test)]
mod refresh_tests;
mod set_resend;
#[cfg(test)]
mod set_resend_tests;
mod wire;

use crate::{
    auth::Permission,
    state::AppState,
    types::{Board, FlightState},
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sedsnet::packet::Packet;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub(crate) use set_resend::{
    note_drive_stream_retired, service as service_drive_set, take_give_up as take_drive_set_give_up,
};
use std::{
    collections::VecDeque,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
pub(crate) use wire::setting_identity;
use wire::{Mode, Request, Status};

mod motion;
mod readiness;
mod retract;
mod status;
pub(crate) use motion::*;
pub(crate) use readiness::*;
pub(crate) use retract::*;
pub(crate) use status::*;

const REQUEST_TYPE: &str = "AB_FILL_DRIVE_SETTINGS";
const STATUS_TYPE: &str = "AB_FILL_DRIVE_STATUS";
pub(crate) const FRESH_MS: u64 = 5_000;
const REQUEST_TTL: u64 = 5_000;

#[derive(Clone, Copy)]
struct Moment {
    wall: Instant,
    model: Option<u64>,
}
impl Moment {
    fn now() -> Self {
        Self {
            wall: Instant::now(),
            model: crate::simulation_clock_ms(),
        }
    }
    fn age(self) -> Option<u64> {
        let now = Self::now();
        match (now.model, self.model) {
            (Some(now), Some(then)) => now.checked_sub(then),
            (None, None) => now
                .wall
                .checked_duration_since(self.wall)
                .map(|d| d.as_millis().min(u64::MAX as u128) as u64),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Desired {
    version: u8,
    mode: u8,
    revision: u64,
    source_ms: u64,
    /// Time-base epoch of `source_ms` (files written before SEDSnet 6 read
    /// as epoch 0).
    #[serde(default)]
    source_epoch: u16,
}
impl Default for Desired {
    fn default() -> Self {
        Self {
            version: 1,
            mode: 0,
            revision: 0,
            source_ms: 0,
            source_epoch: 0,
        }
    }
}
impl Desired {
    fn source(&self) -> crate::network_stamp::Stamp {
        crate::network_stamp::Stamp::new(self.source_epoch, self.source_ms as i64)
    }
    fn load(path: &Path) -> Result<Option<Self>, String> {
        match fs::read(path) {
            Ok(bytes) => {
                let value: Self = serde_json::from_slice(&bytes)
                    .map_err(|_| "Saved drive configuration is invalid")?;
                if value.version != 1 || Mode::decode(value.mode).is_none() {
                    return Err("Saved drive configuration is unsupported".into());
                }
                Ok(Some(value))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err("Saved drive configuration could not be read".into()),
        }
    }
    fn save(self, path: &Path, nonce: u64) -> Result<(), String> {
        #[cfg(test)]
        http_tests::save_hook(path, false)?;
        let parent = path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent).map_err(|_| "Cannot create drive configuration directory")?;
        let temporary = path.with_extension(format!("{nonce:016x}.tmp"));
        let result = (|| {
            let bytes = serde_json::to_vec_pretty(&self)
                .map_err(|_| "Cannot encode drive configuration")?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(|_| "Cannot create drive configuration")?;
            file.write_all(&bytes)
                .map_err(|_| "Cannot write drive configuration")?;
            file.sync_all()
                .map_err(|_| "Cannot persist drive configuration")?;
            fs::rename(&temporary, path).map_err(|_| "Cannot replace drive configuration")?;
            #[cfg(test)]
            http_tests::save_hook(path, true)?;
            #[cfg(unix)]
            fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|_| "Cannot persist drive configuration directory")?;
            Ok::<(), String>(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

struct Context {
    request: Request,
    sent: Moment,
    complete: bool,
    recovery_generation: u64,
    desired_revision: u64,
}
struct Observation {
    value: Status,
    after: Moment,
    recovery_generation: u64,
}
struct MotionQuery {
    nonce: u64,
    sent: Moment,
    complete: bool,
    generation: u64,
    mode_revision: u64,
}
struct MotionObservation {
    value: motion_wire::MotionStatus,
    after: Moment,
    received: Instant,
    generation: u64,
    mode_revision: u64,
}
/// Testing mode only; always `None` in other modes.
#[derive(Clone, Copy)]
struct ModeledRetraction {
    source: u64,
    started: Instant,
    generation: u64,
    manual_epoch: u64,
    observed_manual_epoch: u64,
    mode_revision: u64,
}
struct Inner {
    desired: Desired,
    modeled_retraction: Option<ModeledRetraction>,
    durable: bool,
    storage_error: Option<String>,
    requests: VecDeque<Context>,
    observed: Option<Observation>,
    motion_queries: VecDeque<MotionQuery>,
    motion_observed: Option<MotionObservation>,
    post_motion_query_record: Option<motion_journal::Record>,
    settings_busy: bool,
    pending_setting: Option<u64>,
    last_motion_stamp: u64,
    last_motion_epoch: u16,
    message: String,
    /// The last retraction this station started that never reached the
    /// actuator, for the QD control's failed state.
    retract_failure: Option<RetractFailure>,
    /// When this station put its latest retraction on the network.
    retract_sent: Option<RetractSent>,
    /// The latest drive change, followed until the actuator confirms it.
    set_track: Option<set_resend::SetTrack>,
}
#[derive(Clone, Copy)]
struct RetractSent {
    at: Instant,
    mode: u8,
    mode_revision: u64,
    generation: u64,
}
#[derive(Clone)]
struct RetractFailure {
    at: Instant,
    message: String,
}
impl Inner {
    fn last_motion(&self) -> crate::network_stamp::Stamp {
        crate::network_stamp::Stamp::new(self.last_motion_epoch, self.last_motion_stamp as i64)
    }
}
pub(crate) struct Runtime {
    issuer: u64,
    path: PathBuf,
    inner: Mutex<Inner>,
    // Only settings workers take this mutex. SDK ingress and snapshots never
    // wait on filesystem IO, and all inner locks are released before IO.
    settings_gate: Mutex<()>,
    motion_journal: motion_journal::Journal,
}
impl Default for Runtime {
    fn default() -> Self {
        let issuer = rand::random::<u64>().max(1);
        let path = std::env::var_os("GS_ACTUATOR_PLUMBING_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if cfg!(test) {
                    std::env::temp_dir().join(format!(
                        "gs-plumbing-{}-{issuer:016x}/drive.json",
                        std::process::id()
                    ))
                } else {
                    PathBuf::from("backend/data/actuator_plumbing.json")
                }
            });
        let loaded = Desired::load(&path);
        let (desired, durable, storage_error) = match loaded {
            Ok(Some(value)) => (value, true, None),
            Ok(None) => (Desired::default(), false, None),
            Err(error) => (Desired::default(), false, Some(error)),
        };
        Self {
            issuer,
            motion_journal: motion_journal::Journal::new(path.with_extension("motion.json")),
            path,
            settings_gate: Mutex::new(()),
            inner: Mutex::new(Inner {
                desired,
                modeled_retraction: None,
                durable,
                storage_error,
                requests: VecDeque::new(),
                observed: None,
                motion_queries: VecDeque::new(),
                motion_observed: None,
                post_motion_query_record: None,
                settings_busy: false,
                pending_setting: None,
                last_motion_stamp: 0,
                last_motion_epoch: 0,
                message: "Query the actuator for its saved drive selection.".into(),
                retract_failure: None,
                retract_sent: None,
                set_track: None,
            }),
        }
    }
}

impl Runtime {
    pub(crate) fn motion_worker_pending(&self) -> bool {
        self.motion_journal.pending()
    }
    pub(crate) fn begin_settings(&self) {
        self.inner.lock().unwrap().settings_busy = true;
    }
}
struct SettingsBusy<'a>(&'a Runtime);
impl Drop for SettingsBusy<'_> {
    fn drop(&mut self) {
        self.0.inner.lock().unwrap().settings_busy = false;
    }
}

/// Local application provenance; this is never an SDK packet field.
#[derive(Clone, Copy, Debug)]
pub struct MotionOrigin {
    pub(crate) source_ms: Option<u64>,
    /// Time-base epoch of `source_ms` / `fallback_ms`.
    source_epoch: u16,
    fallback_ms: u64,
    revision: u64,
    backend: u64,
}

#[cfg(test)]
mod tests;
/// Test support: the AB reports an accepted retraction still moving.
#[cfg(test)]
pub(crate) fn observe_active_retraction_for_test(state: &AppState) {
    progress_tests::observe_active_retraction(state);
}

// The safety catalog (safety_catalog_rules.rs `enforced_in`) cites the
// functions below by this file's path, so they stay here.
pub(crate) fn completion_timeout_ms(state: &AppState) -> u64 {
    let inner = state.plumbing_drive.inner.lock().unwrap();
    if inner.observed.is_some() {
        // The drive's move plus 5 s for its completion report.
        if inner.desired.mode == 0 {
            u64::from(STEPPER_RETRACT_MOVE_MS) + 5_000
        } else {
            u64::from(RETRACT_MOVE_MS) + 5_000
        }
    } else {
        5_000
    }
}
