//! Station-owned HTFP calibration (docs/integration/htfp-live-ingest.md
//! section 2.6): kg = f(volts) for the HTFP's two load cells and psi =
//! f(volts) for its PT, calibrated in the calibration tab from the live raw
//! volts (`HTFP_KG1000_V`, `HTFP_KG50_V`, `HTFP_PT_V`).
//!
//! A store of its own (`htfp_calibration*.json`, never the load-cell file)
//! with its own revision: saving it never moves the load-cell revision or
//! the mass calibration signature and never publishes anything to the DAQ.
//! The HTFP fetches it (`GET /api/ingest/live/HTFP/calibration`) and applies
//! it itself; the station does not recompute the HTFP's live values.
use crate::auth::Permission;
use crate::loadcell::{GenericCalibrationChannel, eval_generic_channel};
use crate::state::AppState;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// What the HTFP fetches (upload token or `view_data`).
pub const ROUTE: &str = "/api/ingest/live/HTFP/calibration";
/// The calibration tab's document of this store (`/api/calibration_config`
/// `sensors[].store.endpoint`): GET the document, POST a one-channel save,
/// both in the shape of `/api/calibration`.
pub const EDITOR_ROUTE: &str = "/api/calibration/htfp";
/// The channels, in kg (load cells) or psi (PT) over volts.
pub const CHANNELS: [&str; 3] = ["htfp_kg1000", "htfp_kg50", "htfp_pt"];
/// The editor document's format version (as `/api/calibration`'s).
const EDITOR_VERSION: u32 = 2;

/// The stored file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Store {
    /// Never moves backwards; every save adds one.
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub channels: BTreeMap<String, GenericCalibrationChannel>,
    /// Where each channel's calibration came from: the calibration tab
    /// (`station`) or the HTFP's own calibration routine (`htfp`, uploaded).
    #[serde(default)]
    pub sources: BTreeMap<String, ChannelSource>,
}

/// Who set a channel, and when.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ChannelSource {
    /// `station` (calibration tab) or `htfp` (uploaded by the HTFP).
    pub origin: String,
    /// Station wall-clock ms of the save or upload.
    pub at_ms: i64,
    /// The account that saved it in the calibration tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// The station revision the HTFP said its upload was based on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<u64>,
}

impl Store {
    /// Known channels only, without the load cells' MCP reference field.
    fn normalized(mut self) -> Self {
        self.channels
            .retain(|name, _| CHANNELS.contains(&name.as_str()));
        let channels = &self.channels;
        self.sources.retain(|name, _| channels.contains_key(name));
        for channel in self.channels.values_mut() {
            channel.fitted_mcp_vref_v = None;
        }
        self
    }

    /// `GET /api/ingest/live/HTFP/calibration`: every channel, null when it
    /// has no usable fit (the HTFP then keeps its own calibration).
    pub fn view(&self) -> serde_json::Value {
        let channels: serde_json::Map<String, serde_json::Value> = CHANNELS
            .iter()
            .map(|name| {
                let channel = self.channels.get(*name).filter(|c| usable(c));
                (
                    (*name).to_string(),
                    serde_json::to_value(channel).unwrap_or_default(),
                )
            })
            .collect();
        serde_json::json!({"revision": self.revision, "channels": channels})
    }

    /// The calibration tab's document: `/api/calibration`'s shape, with the
    /// channels under `extra_channels`.
    pub fn editor_document(&self) -> serde_json::Value {
        serde_json::json!({
            "version": EDITOR_VERSION,
            "revision": self.revision,
            "extra_channels": self.channels,
            "channel_sources": self.sources,
        })
    }
}

/// A channel the HTFP applies, by the HTFP's own rule: a `poly2`..`poly4`
/// fit with `a` and `b` set, or `linear.m` set; and it evaluates to a
/// finite value at its zero. Anything else is served as null.
pub fn usable(channel: &GenericCalibrationChannel) -> bool {
    let fit = channel.fit.as_ref();
    let poly = fit.is_some_and(|f| {
        matches!(f.fit_type.as_deref(), Some("poly2" | "poly3" | "poly4"))
            && f.a.is_some()
            && f.b.is_some()
    });
    (poly || channel.linear.m.is_some())
        && eval_generic_channel(channel, channel.zero_raw.unwrap_or(0.0)).is_some()
}

/// The file this station mode uses: `calibration/htfp_calibration_testing.json`
/// in testing (a sim), `data/htfp_calibration.json` otherwise, as the
/// load-cell calibration picks its files. `GS_HTFP_CALIBRATION_PATH`
/// overrides it.
pub fn path() -> PathBuf {
    if let Ok(path) = std::env::var("GS_HTFP_CALIBRATION_PATH") {
        return PathBuf::from(path);
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = if crate::runtime_mode::is_testing() {
        manifest_dir
            .join("calibration")
            .join("htfp_calibration_testing.json")
    } else {
        manifest_dir.join("data").join("htfp_calibration.json")
    };
    #[cfg(test)]
    let path = crate::loadcell::test_calibration_copy(&manifest_dir, &path);
    path
}

/// The loaded store and the file it came from: a mode switch that changes
/// the file reloads it.
static STORE: Mutex<Option<(PathBuf, Store)>> = Mutex::new(None);

fn load(path: &std::path::Path) -> Store {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Store>(&raw).ok())
        .unwrap_or_default()
        .normalized()
}

/// The current store, loaded from this mode's file on first use.
fn store() -> MutexGuard<'static, Option<(PathBuf, Store)>> {
    let mut guard = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let path = path();
    if guard.as_ref().is_none_or(|(loaded, _)| *loaded != path) {
        let store = load(&path);
        *guard = Some((path, store));
    }
    guard
}

pub fn current() -> Store {
    store().as_ref().map(|(_, s)| s.clone()).unwrap_or_default()
}

/// The current revision (every ingest reply and the stream status).
pub fn revision() -> u64 {
    store().as_ref().map_or(0, |(_, s)| s.revision)
}

/// A one-channel save from the calibration tab (the shape of
/// `POST /api/calibration`).
#[derive(Debug, Deserialize)]
pub struct EditorSave {
    pub channel: String,
    #[serde(default)]
    pub calibration: EditorDocument,
    /// The revision the edit started from: required, and refused once the
    /// station's has moved on.
    #[serde(default)]
    pub revision: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct EditorDocument {
    #[serde(default)]
    pub extra_channels: BTreeMap<String, GenericCalibrationChannel>,
}

/// Why a save was refused: (status, message).
pub type Refusal = (StatusCode, String);

fn finite(v: Option<f32>) -> bool {
    v.is_none_or(f32::is_finite)
}

fn check_channel(channel: &GenericCalibrationChannel) -> Result<(), String> {
    let fit = channel.fit.clone().unwrap_or_default();
    let values = [
        channel.linear.m,
        channel.linear.b,
        channel.zero_raw,
        fit.a,
        fit.b,
        fit.c,
        fit.d,
        fit.e,
        fit.x0,
    ];
    let points = channel
        .points
        .iter()
        .all(|p| p.raw.is_finite() && p.expected.is_finite());
    if values.into_iter().all(finite) && points {
        Ok(())
    } else {
        Err("The calibration has a value that is not a finite number. Nothing was saved.".into())
    }
}

/// Applies a save to `current`: the new store (revision not yet advanced).
pub fn merge(current: &Store, save: &EditorSave) -> Result<Store, Refusal> {
    let channel = save.channel.as_str();
    if !CHANNELS.contains(&channel) {
        return Err((
            StatusCode::CONFLICT,
            format!("Unknown HTFP calibration channel \"{channel}\""),
        ));
    }
    let Some(revision) = save.revision else {
        return Err((
            StatusCode::PRECONDITION_REQUIRED,
            "This client did not say which HTFP calibration revision it edited. Reload the calibration and re-apply your changes.".into(),
        ));
    };
    if revision != current.revision {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "HTFP calibration changed on the station since it was loaded (loaded revision {revision}, station revision {}). Nothing was saved: reload the calibration and re-apply your changes.",
                current.revision
            ),
        ));
    }
    let mut next = current.clone();
    // An omitted channel is an explicit reset (the HTFP falls back to its
    // own calibration for it).
    match save.calibration.extra_channels.get(channel) {
        Some(incoming) => {
            check_channel(incoming).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
            let mut incoming = incoming.clone();
            incoming.fitted_mcp_vref_v = None;
            crate::loadcell::stamp_from(current.channels.get(channel), &mut incoming);
            next.channels.insert(channel.into(), incoming);
        }
        None => {
            next.channels.remove(channel);
        }
    }
    Ok(next)
}

/// A calibration tab save as a new revision, `by` the signed-in account.
pub fn save(save: &EditorSave, by: Option<String>) -> Result<Store, Refusal> {
    commit(|current| {
        let mut next = merge(current, save)?;
        if next.channels.contains_key(&save.channel) {
            next.sources.insert(
                save.channel.clone(),
                ChannelSource {
                    origin: "station".into(),
                    at_ms: wall_ms(),
                    by,
                    base_revision: None,
                },
            );
        } else {
            next.sources.remove(&save.channel);
        }
        Ok(next)
    })
}

pub(crate) fn wall_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

/// Copies the stored file to `calibration_backups/<name>-r<revision>-<ms>.json`
/// beside it before it is replaced (as the load-cell calibration does), so
/// every earlier calibration with its points can be put back.
fn keep_previous(path: &std::path::Path, revision: u64) -> std::io::Result<()> {
    let previous = match std::fs::read(path) {
        Ok(previous) => previous,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let dir = path
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("calibration_backups");
    std::fs::create_dir_all(&dir)?;
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    crate::recording_store::write_atomic(
        &dir.join(format!("{name}-r{revision}-{}.json", wall_ms())),
        &previous,
    )
}

/// Persists `change(current)` as the next revision and makes it current.
pub(crate) fn commit(
    change: impl FnOnce(&Store) -> Result<Store, Refusal>,
) -> Result<Store, Refusal> {
    let mut guard = store();
    let Some((path, current)) = guard.as_mut() else {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "no store".into()));
    };
    let mut next = change(current)?;
    next.revision = current.revision.wrapping_add(1);
    let bytes = serde_json::to_vec_pretty(&next)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    keep_previous(path, current.revision).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("back up the previous HTFP calibration: {e}. Nothing was saved."),
        )
    })?;
    crate::recording_store::write_atomic(path, &bytes).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("save HTFP calibration: {e}"),
        )
    })?;
    *current = next.clone();
    Ok(next)
}

/// A viewer, or the HTFP itself (an upload token holds only
/// `upload_board_data`).
pub(super) fn check_channel_pub(channel: &GenericCalibrationChannel) -> Result<(), String> {
    check_channel(channel)
}

async fn authorize_viewer_or_upload(
    state: &Arc<AppState>,
    headers: &HeaderMap,
) -> Option<Response> {
    let viewer = crate::web::authorize_headers(state, headers, Permission::ViewData).await;
    match viewer {
        Ok(_) => None,
        Err(response) => crate::web::authorize_headers(state, headers, Permission::UploadBoardData)
            .await
            .err()
            .map(|_| response),
    }
}

async fn get_calibration(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_viewer_or_upload(&state, &headers).await {
        return response;
    }
    Json(current().view()).into_response()
}

async fn get_editor(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    Json(current().editor_document()).into_response()
}

/// Same permission as every calibration save: `view_data` plus calibration
/// edit access.
async fn post_editor(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<EditorSave>,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    if !crate::web::principal_can_edit_calibration(&principal) {
        return crate::web::calibration_edit_forbidden_response();
    }
    match save(&request, principal.username.clone()) {
        Ok(store) => {
            log::info!(
                "HTFP calibration {} saved (revision {})",
                request.channel,
                store.revision
            );
            Json(store.editor_document()).into_response()
        }
        Err((status, message)) => (status, message).into_response(),
    }
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            ROUTE,
            routing::get(get_calibration).post(super::calibration_upload::post_upload),
        )
        .route(EDITOR_ROUTE, routing::get(get_editor).post(post_editor))
}

/// Back to an empty store at revision 0: this test process's scratch file
/// is removed (never a file outside the temp directory).
#[cfg(test)]
pub(crate) fn reset_for_test() {
    let mut guard = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let path = path();
    if path.starts_with(std::env::temp_dir()) {
        let _ = std::fs::remove_file(&path);
    }
    *guard = None;
}
