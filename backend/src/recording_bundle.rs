//! Self-contained replay bundles (`<recording>.gsreplay`).
//!
//! `GET /api/recordings/{id}/bundle` packs everything a client needs to
//! replay a recording with no station. That is the recorded rows, the
//! configuration that labels them, the vehicle geometry, derived products and,
//! optionally, map tiles around the flight track. It is one ZIP file with a
//! `manifest.json`.
//!
//! Every entry is the body this station's own route returns for that
//! resource, fetched through the same handlers and with the caller's
//! credentials. So a bundle is a snapshot of the contract
//! (`docs/backend/replay-bundle.md` and the UI's `docs/replay-bundle.md`).
//! `data/telemetry.csv` is byte for byte the recording's
//! `GET /api/recordings/{id}/csv`, so a client can hand it out as the CSV
//! export with no station. Each manifest entry names the `route` (path and
//! query, as a client requests it) whose body it is, so a client can answer
//! those requests from the bundle; JSON bodies are stored with sorted keys.
use crate::{auth::Permission, state::AppState};
use axum::{
    Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

pub(crate) const FORMAT: &str = "gsreplay";
pub(crate) const VERSION: u64 = 1;
pub(crate) const MEDIA_TYPE: &str = "application/vnd.seds.gsreplay+zip";
const DEFAULT_TILE_BUDGET_MB: u32 = 8;
const MAX_TILE_BUDGET_MB: u32 = 32;
/// Largest body read from one internal route (the replay export caps itself at 64 MiB).
const MAX_ENTRY_BYTES: usize = 96 << 20;
/// The terrain heightmap entry is at most this large (a 129 x 129 grid is about 45 KB).
const MAX_TERRAIN_BYTES: usize = 1 << 20;
const TERRAIN_GRID_SIZE: u32 = 129;
/// The buildings entry (`GET /api/buildings` around the track) is at most this large.
const MAX_BUILDINGS_BYTES: usize = 4 << 20;
const BUILDINGS_MAX: u32 = 15_000;
/// The views the replay page offers (`/replay/layout?view=`).
const REPLAY_VIEWS: [&str; 5] = [
    "normal",
    "test_fire",
    "testing",
    "hitl",
    "integrated_ground_test",
];

/// An id usable as one route segment and one entry-path segment.
fn safe_segment(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// A query flag: `1`, `true`, `on` or `yes` (any case) is set.
fn flag<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let text = String::deserialize(deserializer)?;
    Ok(matches!(
        text.to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes"
    ))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct Options {
    /// Include cached map tiles around the recorded track.
    #[serde(default, deserialize_with = "flag")]
    pub tiles: bool,
    /// Tile budget in MiB (default 8, at most 32).
    pub tiles_max_mb: Option<u32>,
    /// Include the cached DEM heightmap around the track (default: with tiles).
    pub terrain: Option<bool>,
    /// Include the station records (checklists, recovery history;
    /// `recording_bundle_records`). Default: included.
    pub records: Option<bool>,
    /// SD-resolved recordings: include the original SD files (`recording_bundle_sd`).
    #[serde(default)]
    pub sd_files: bool,
    /// SD file budget in MiB (default 16, at most 64).
    pub sd_files_max_mb: Option<u32>,
    /// `false` leaves out the review inputs (`flight_review::offline`): the
    /// review and review exports of a custom window then need the station.
    pub review: Option<bool>,
    /// Include recorded camera segments overlapping the recording (`recording_bundle_media`).
    #[serde(default, deserialize_with = "flag")]
    pub video: bool,
    /// Video budget in MiB (default 32, at most 64).
    pub video_max_mb: Option<u32>,
    /// Include recorded voice chat overlapping the recording.
    #[serde(default, deserialize_with = "flag")]
    pub voice: bool,
    /// Voice budget in MiB (default 8, at most 16).
    pub voice_max_mb: Option<u32>,
    /// Media directories; the station's own when `None` (tests set them).
    #[serde(skip)]
    pub media_dirs: Option<crate::recording_bundle_media::MediaDirs>,
    /// Include the report studio's standard Excel and PDF reports
    /// (`recording_bundle_exports::reports`).
    #[serde(default, deserialize_with = "crate::recording_bundle_exports::flag")]
    pub reports: bool,
    /// Report budget in MiB (default 16, at most 64).
    pub reports_max_mb: Option<u32>,
}

/// `voice`: the stream's voice hub, whose relay's moderation a bundle with
/// recorded voice chat follows (a deafened account gets none).
pub(crate) fn routes(voice: Arc<crate::voice::VoiceHub>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/recordings/{id}/bundle", get(download))
        .layer(axum::Extension(voice))
}

async fn download(
    State(state): State<Arc<AppState>>,
    voice: Option<axum::Extension<Arc<crate::voice::VoiceHub>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(options): Query<Options>,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    // Recorded media keeps the access its own pages need: camera archives
    // are stream-manager material, voice chat is for voice participants.
    if options.video && !principal.can_manage_stream() {
        return (
            StatusCode::FORBIDDEN,
            "Camera video in a bundle requires stream-manager access",
        )
            .into_response();
    }
    if options.voice && !principal.permissions.allows(Permission::VoiceTransmit) {
        return (
            StatusCode::FORBIDDEN,
            "Voice chat in a bundle requires voice permission",
        )
            .into_response();
    }
    // Recorded crew audio is crew audio: not for a deafened account (fails
    // closed without the voice relay; `docs/backend/crew-voice.md`).
    // A deafened stream: no recorded crew audio for anyone, administrators
    // included (`voice::stream_cut`). Its state not read yet: refused too
    // (fails closed), as not available yet rather than deafened.
    if options.voice
        && let Some(axum::Extension(hub)) = &voice
        && let Some(refusal) = hub.bundle_cut_refusal()
    {
        return (StatusCode::FORBIDDEN, refusal).into_response();
    }
    if options.voice {
        let audible = match &voice {
            Some(axum::Extension(hub)) => hub.crew_audible(&principal).await,
            None => principal.is_admin(),
        };
        if !audible {
            return (
                StatusCode::FORBIDDEN,
                crate::voice::STREAM_DEAFENED_BUNDLE_TEXT,
            )
                .into_response();
        }
    }
    if !crate::recording_export::valid_id(&id) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match build(
        state,
        &headers,
        &id,
        &options,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64),
    )
    .await
    {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, MEDIA_TYPE.to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!(
                        "attachment; filename=\"{}.gsreplay\"",
                        id.trim_end_matches(".db")
                    ),
                ),
                (header::CACHE_CONTROL, "no-store".to_owned()),
            ],
            bytes,
        )
            .into_response(),
        Err((status, message)) => (status, message).into_response(),
    }
}

/// The station routes a bundle snapshots, with their real handlers.
fn sources(state: Arc<AppState>) -> Router {
    Router::new()
        .merge(crate::recording_export::routes())
        .merge(crate::recording_firmware::routes())
        .merge(crate::recording_bundle_settings::routes())
        .merge(crate::media::view_config_routes(state.clone()))
        .merge(crate::diagrams::routes())
        .merge(crate::vehicle_geometry::routes())
        .merge(crate::flight_review::routes())
        .merge(crate::burn_report::routes())
        .merge(crate::fire_archive::routes())
        .merge(crate::apogee_planner::routes())
        .merge(crate::recovery_search::routes())
        .merge(crate::web::bundle_config_routes())
        .merge(crate::checklists::routes())
        .merge(crate::launch_history::api::routes())
        .with_state(state)
}

pub(crate) async fn fetch(
    router: &Router,
    headers: &HeaderMap,
    path: &str,
) -> Result<Vec<u8>, u16> {
    let mut request = Request::get(path);
    if let Some(auth) = headers.get(header::AUTHORIZATION) {
        request = request.header(header::AUTHORIZATION, auth.clone());
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::empty()).map_err(|_| 400u16)?)
        .await
        .map_err(|_| 500u16)?;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), MAX_ENTRY_BYTES)
        .await
        .map_err(|_| 507u16)?;
    if status.is_success() {
        Ok(body.to_vec())
    } else {
        Err(status.as_u16())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Slippy-map tile of a coordinate.
fn tile_of(lat: f64, lon: f64, z: u32) -> (u32, u32) {
    let n = f64::from(1u32 << z);
    let x = ((lon + 180.0) / 360.0 * n).floor().clamp(0.0, n - 1.0) as u32;
    let rad = lat.clamp(-85.05, 85.05).to_radians();
    let y = ((1.0 - (rad.tan() + 1.0 / rad.cos()).ln() / std::f64::consts::PI) / 2.0 * n)
        .floor()
        .clamp(0.0, n - 1.0) as u32;
    (x, y)
}

/// The heightmap request for a track: centred on its first fix (the pad),
/// wide enough for the whole track plus a margin, 2..30 km.
/// The 3D map's finer grid of the heightmap's inner quarter (same centre and
/// size, a quarter of the side) and the station's buildings with their
/// appearance over the heightmap's square, for a heightmap `route`.
fn terrain_extra_routes(route: &str, extent_m: f64) -> Option<(String, String)> {
    let query = route.split_once('?')?.1;
    let param = |key: &str| {
        query
            .split('&')
            .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
    };
    let (lat, lon) = (param("lat")?, param("lon")?);
    Some((
        format!(
            "/api/terrain/heightmap?lat={lat}&lon={lon}&extent_m={}&size={TERRAIN_GRID_SIZE}",
            extent_m / 4.0
        ),
        format!(
            "/api/buildings?lat={lat}&lon={lon}&radius_m={}&max_buildings={BUILDINGS_MAX}&encoding=gs26-bldg-v2",
            (extent_m / 2.0).min(crate::buildings::MAX_RADIUS_M)
        ),
    ))
}

fn terrain_route(points: &[Value]) -> Option<(String, f64)> {
    let fix = |p: &Value| Some((p["latitude"].as_f64()?, p["longitude"].as_f64()?));
    let (lat0, lon0) = points.iter().find_map(fix)?;
    let mut reach = 0.0f64;
    for (lat, lon) in points.iter().filter_map(fix) {
        let north = (lat - lat0).to_radians() * crate::terrain::EARTH_RADIUS_M;
        let east =
            (lon - lon0).to_radians() * crate::terrain::EARTH_RADIUS_M * lat0.to_radians().cos();
        reach = reach.max(north.abs()).max(east.abs());
    }
    let extent = ((reach * 2.0 + 2_000.0) / 1_000.0).ceil() * 1_000.0;
    let extent = extent.clamp(2_000.0, 30_000.0);
    Some((
        format!(
            "/api/terrain/heightmap?lat={lat0}&lon={lon0}&extent_m={extent}&size={TERRAIN_GRID_SIZE}"
        ),
        extent,
    ))
}

/// Beside an included heightmap: its finer near grid (`terrain/heightmap-near.json`)
/// and the buildings over it (`buildings/area.json`), each only when the station has
/// them; `terrain` records `near` and `buildings` (count, 0 when none).
async fn add_terrain_extras(
    entries: &mut Entries,
    terrain: &mut Value,
    router: &axum::Router,
    headers: &HeaderMap,
    route: &str,
    extent_m: f64,
) {
    let Some((near_route, buildings_route)) = terrain_extra_routes(route, extent_m) else {
        return;
    };
    let available = |bytes: &[u8]| {
        serde_json::from_slice::<Value>(bytes)
            .ok()
            .filter(|v| v["available"] == true)
    };
    terrain["near"] = false.into();
    if let Ok(bytes) = fetch(router, headers, &near_route).await
        && bytes.len() <= MAX_TERRAIN_BYTES
        && available(&bytes).is_some()
    {
        terrain["near"] = true.into();
        entries.add(
            "terrain/heightmap-near.json",
            bytes,
            "application/json",
            Some(&near_route),
        );
    }
    terrain["buildings"] = 0.into();
    if let Ok(bytes) = fetch(router, headers, &buildings_route).await
        && bytes.len() <= MAX_BUILDINGS_BYTES
        && let Some(doc) = available(&bytes)
        && doc["buildings"].as_u64().unwrap_or(0) > 0
    {
        terrain["buildings"] = doc["buildings"].clone();
        entries.add(
            "buildings/area.json",
            bytes,
            "application/json",
            Some(&buildings_route),
        );
    }
}

struct Entry {
    path: String,
    bytes: Vec<u8>,
    media_type: &'static str,
    /// The station route (path and query, as a client requests it) whose
    /// response body this entry is; `None` for entries that are no route's body.
    route: Option<String>,
}

struct Entries {
    files: Vec<Entry>,
    missing: Vec<Value>,
}

impl Entries {
    fn add(&mut self, path: &str, bytes: Vec<u8>, media_type: &'static str, route: Option<&str>) {
        self.files.push(Entry {
            path: path.to_owned(),
            bytes,
            media_type,
            route: route.map(str::to_owned),
        });
    }
    fn add_json(&mut self, path: &str, value: &Value) {
        let mut value = value.clone();
        strip_motor_calibration(&mut value);
        self.add(
            path,
            serde_json::to_vec_pretty(&value).unwrap_or_default(),
            "application/json",
            None,
        );
    }
    /// An optional resource: kept when the station serves it, listed as missing otherwise.
    async fn optional(
        &mut self,
        router: &Router,
        headers: &HeaderMap,
        route: &str,
        path: &str,
    ) -> Option<Value> {
        match fetch(router, headers, route).await {
            Ok(bytes) => {
                let mut value = serde_json::from_slice::<Value>(&bytes).ok();
                if let Some(v) = value.as_mut() {
                    strip_motor_calibration(v);
                }
                // The route's JSON value with its keys sorted: some routes
                // serialize hash maps, whose order varies between calls.
                let bytes = value
                    .as_ref()
                    .and_then(|v| serde_json::to_vec(v).ok())
                    .unwrap_or(bytes);
                self.add(path, bytes, "application/json", Some(route));
                value
            }
            Err(status) => {
                self.missing
                    .push(json!({"path": path, "route": route, "status": status}));
                None
            }
        }
    }
}

/// A plan's `physics_fit` without its parameter values: they are the private
/// motor data's calibration, or a fit that starts from it (docs/motor-data.md).
/// The fit's source, fires and quality stay.
pub(crate) fn strip_motor_calibration(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(strip_motor_calibration),
        Value::Object(map) => {
            for (key, field) in map.iter_mut() {
                if key == "physics_fit" && field.is_object() {
                    field["values"] = json!([]);
                    field["sigma_rel"] = json!([]);
                } else {
                    strip_motor_calibration(field);
                }
            }
        }
        _ => {}
    }
}

pub(crate) async fn build(
    state: Arc<AppState>,
    headers: &HeaderMap,
    id: &str,
    options: &Options,
    now_ms: i64,
) -> Result<Vec<u8>, (StatusCode, String)> {
    let router = sources(state.clone());
    let required = |route: String| {
        let router = router.clone();
        async move {
            fetch(&router, headers, &route).await.map_err(|status| {
                (
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                    format!("{route} answered {status}"),
                )
            })
        }
    };
    let mut replay: Value =
        serde_json::from_slice(&required(format!("/api/recordings/{id}/replay/export")).await?)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let csv = required(format!("/api/recordings/{id}/csv")).await?;
    let mut entries = Entries {
        files: Vec::new(),
        missing: Vec::new(),
    };

    let fetched_context = entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/replay/context"),
            "derived/context.json",
        )
        .await;
    let context = replay
        .get("replay_context")
        .filter(|c| c.is_object())
        .cloned()
        .or(fetched_context);
    let view = context
        .as_ref()
        .and_then(|c| c["default_view"].as_str())
        .unwrap_or("normal")
        .to_owned();
    let layout = match entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/replay/layout?view={view}"),
            "config/layout.json",
        )
        .await
    {
        Some(layout) => Some(layout),
        None => {
            entries
                .optional(&router, headers, "/api/layout", "config/layout.json")
                .await
        }
    };
    // The replay page's other views, and the station layout the 3D player reads.
    for other in REPLAY_VIEWS.iter().filter(|v| **v != view) {
        entries
            .optional(
                &router,
                headers,
                &format!("/api/recordings/{id}/replay/layout?view={other}"),
                &format!("config/layout/{other}.json"),
            )
            .await;
    }
    if !entries
        .files
        .iter()
        .any(|e| e.route.as_deref() == Some("/api/layout"))
    {
        entries
            .optional(
                &router,
                headers,
                "/api/layout",
                "config/station_layout.json",
            )
            .await;
    }
    let view_config = entries
        .optional(
            &router,
            headers,
            "/api/vehicle_visualization",
            "config/vehicle_visualization.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/replay"),
            "derived/snapshot.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/replay/flight"),
            "derived/flight_snapshot.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/replay/overlays"),
            "derived/overlays.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/sd/sources"),
            "derived/sd_sources.json",
        )
        .await;
    // Boards heard, their health reports and any firmware identity the recording names.
    entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/firmware"),
            "derived/firmware.json",
        )
        .await;
    // The listing as a station holding only this recording would answer it.
    if let Ok(bytes) = fetch(&router, headers, "/api/recordings").await
        && let Ok(Value::Array(list)) = serde_json::from_slice::<Value>(&bytes)
    {
        let own: Vec<Value> = list
            .into_iter()
            .filter(|r| r["id"] == id)
            .map(|mut r| {
                r["active"] = false.into();
                r
            })
            .collect();
        if !own.is_empty() {
            entries.add(
                "derived/recordings.json",
                serde_json::to_vec(&own).unwrap_or_default(),
                "application/json",
                Some("/api/recordings"),
            );
        }
    }
    let boards = entries
        .optional(&router, headers, "/api/boards", "config/boards.json")
        .await;
    let geometry = entries
        .optional(
            &router,
            headers,
            crate::vehicle_geometry::PATH,
            "models/vehicle_geometry.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            "/api/calibration",
            "config/calibration.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            "/api/calibration_config",
            "config/calibration_config.json",
        )
        .await;
    entries
        .optional(&router, headers, "/api/diagrams", "config/diagrams.json")
        .await;
    let map_config = entries
        .optional(
            &router,
            headers,
            "/api/map_config",
            "config/map_config.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/replay/alerts"),
            "derived/alerts.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            &format!("/api/flight_review/recording/{id}"),
            "derived/flight_review.json",
        )
        .await;
    entries
        .optional(
            &router,
            headers,
            "/api/apogee_planner",
            "derived/apogee_planner.json",
        )
        .await;
    for (route, path) in crate::recording_bundle_settings::ROUTES {
        entries.optional(&router, headers, route, path).await;
    }
    let upper = replay["snapshot"]["upper_id"].as_i64().unwrap_or(0);
    let trajectory = entries
        .optional(
            &router,
            headers,
            &format!("/api/recordings/{id}/replay/trajectory?upper_id={upper}"),
            "derived/trajectory.json",
        )
        .await;
    // Burn reports and fire-archive entries made from this recording.
    let stem = id.trim_end_matches(".db");
    for (route, path) in [
        ("/api/burn_reports", "derived/burn_reports.json"),
        ("/api/fire_archive", "derived/fire_archive.json"),
    ] {
        if let Ok(bytes) = fetch(&router, headers, route).await
            && let Ok(list) = serde_json::from_slice::<Value>(&bytes)
        {
            let items = list
                .as_array()
                .cloned()
                // The burn report list also holds `missing`, which comes
                // first in key order.
                .or_else(|| list.get("reports")?.as_array().cloned())
                .or_else(|| {
                    list.as_object()
                        .and_then(|o| o.values().find_map(|v| v.as_array().cloned()))
                })
                .unwrap_or_default();
            let related: Vec<Value> = items
                .into_iter()
                .filter(|item| item.to_string().contains(stem))
                .collect();
            // Each related report's detail (`/api/burn_reports/{id}`) or thrust
            // curve (`/api/fire_archive/{id}/thrust`), as the review pages read them.
            for item_id in related
                .iter()
                .filter_map(|item| item["id"].as_str())
                .filter(|i| safe_segment(i))
            {
                let (item_route, item_path) = if route == "/api/burn_reports" {
                    (
                        format!("/api/burn_reports/{item_id}"),
                        format!("derived/burn_reports/{item_id}.json"),
                    )
                } else {
                    (
                        format!("/api/fire_archive/{item_id}/thrust"),
                        format!("derived/fire_archive/{item_id}/thrust.json"),
                    )
                };
                entries
                    .optional(&router, headers, &item_route, &item_path)
                    .await;
            }
            if !related.is_empty() {
                entries.add_json(path, &Value::Array(related));
            }
        }
    }

    // What the station's exports need beyond the CSV (recording_bundle_exports).
    for (path, bytes, media_type) in
        crate::recording_bundle_exports::entries(&state, id, now_ms).await
    {
        if options.review == Some(false) && crate::flight_review::offline::is_entry(&path) {
            continue;
        }
        entries.add(&path, bytes, media_type, None);
    }
    if options.reports {
        for (path, bytes, media_type) in
            crate::recording_bundle_exports::reports(&state, id, now_ms, options.reports_max_mb)
                .await
        {
            entries.add(&path, bytes, media_type, None);
        }
    }

    // Recovery search tracks from the recording's start until a few hours
    // after its last row (searches often outlast the capture). Only when
    // there are any: an empty search adds nothing to the bundle.
    if let Some(start) = replay["snapshot"]["start_ms"].as_i64() {
        let end = replay["snapshot"]["end_ms"].as_i64().unwrap_or(start)
            + crate::recovery_search::BUNDLE_AFTER_END_MS;
        if let Ok(bytes) = fetch(
            &router,
            headers,
            &format!("/api/recovery_search/export?from_ms={start}&to_ms={end}"),
        )
        .await
        {
            entries.add(
                "derived/recovery_search.json",
                bytes,
                "application/json",
                None,
            );
        }
    }
    // Ground-station and RRLS positions at export (the replay scene's
    // station camera and masts): station state like the records below, and
    // left out with them (`records=false`).
    if options.records != Some(false) {
        entries
            .optional(
                &router,
                headers,
                "/api/antenna/status",
                "derived/stations.json",
            )
            .await;
    }
    // An SD-resolved recording's receipt rows and SD sources (recording_bundle_sd).
    let mut sd_summary = Value::Null;
    if let Ok(path) =
        crate::recording_export::recording_path(&crate::recording_export::directory(&state), id)
            .await
        && let Some(sd) = crate::recording_bundle_sd::entries(
            &router,
            headers,
            id,
            &path,
            options.sd_files,
            options.sd_files_max_mb,
        )
        .await
    {
        for added in sd.entries {
            entries.add(
                &added.path,
                added.bytes,
                added.media_type,
                added.route.as_deref(),
            );
        }
        entries.missing.extend(sd.missing);
        sd_summary = sd.summary;
    }
    // Station records (recording_bundle_records).
    if options.records != Some(false) {
        let (found, missing) = crate::recording_bundle_records::entries(&router, headers).await;
        for (path, bytes, media_type, route) in found {
            entries.add(&path, bytes, media_type, Some(&route));
        }
        entries.missing.extend(missing);
    }

    // The replay document carries what a client needs even if it reads nothing else.
    if replay["layout"].is_null()
        && let Some(layout) = &layout
    {
        replay["layout"] = layout.clone();
    }
    if replay["boards"].is_null()
        && let Some(boards) = &boards
    {
        replay["boards"] = boards["boards"].clone();
    }
    if replay["view_config"].is_null()
        && let Some(view_config) = &view_config
    {
        replay["view_config"] = view_config.clone();
    }
    if replay["valve_mappings"].is_null() && replay["layout"].is_object() {
        // The portable replay format's mapping (each names its VALVE_STATE index).
        let mut mappings = crate::recording_report::valve_labels(&replay["layout"]);
        for mapping in mappings.as_array_mut().into_iter().flatten() {
            mapping["data_type"] = "VALVE_STATE".into();
        }
        replay["valve_mappings"] = mappings;
    }
    if replay["vehicle_geometry"].is_null()
        && let Some(geometry) = &geometry
    {
        replay["vehicle_geometry"] = geometry.clone();
    }
    if replay["mode"].is_null() {
        let test_fire = context
            .as_ref()
            .and_then(|c| c["test_fire"].as_bool())
            .unwrap_or(false);
        replay["mode"] = if test_fire { "test_fire" } else { "flight" }.into();
    }
    if replay["configuration_provenance"].is_null() {
        replay["configuration_provenance"] = "Station configuration at bundle export; not a claim of historical capture-time configuration.".into();
    }
    let rows = replay["samples"].as_array().map_or(0, Vec::len);

    // Optional tiles around the track, lowest zoom first, within the budget.
    let mut tiles = json!({"included": 0, "bytes": 0, "budget_bytes": 0, "complete": false});
    if options.tiles
        && let Some(points) = trajectory.as_ref().and_then(|t| t["points"].as_array())
        && !points.is_empty()
    {
        let track: Vec<(f64, f64)> = points
            .iter()
            .filter_map(|p| Some((p["latitude"].as_f64()?, p["longitude"].as_f64()?)))
            .collect();
        tiles = add_tiles(
            &mut entries,
            &router,
            headers,
            &track,
            map_config.as_ref(),
            options.tiles_max_mb,
        )
        .await;
    }
    // The station's most recent flight plans, for a predicted-vs-actual overlay offline.
    let plans = crate::flight_plan::list(&crate::flight_plan::directory(&state));
    if !plans.is_empty() {
        entries.add_json(
            "derived/flight_plans.json",
            &json!({"plans": plans.into_iter().take(5).collect::<Vec<_>>()}),
        );
    }

    // Optional DEM heightmap around the pad, covering the track.
    let mut terrain = json!({"included": false});
    if options.terrain.unwrap_or(options.tiles)
        && let Some(points) = trajectory.as_ref().and_then(|t| t["points"].as_array())
        && let Some((route, extent_m)) = terrain_route(points)
    {
        match fetch(&router, headers, &route).await {
            Ok(bytes) if bytes.len() <= MAX_TERRAIN_BYTES => {
                let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
                if value["available"] == true {
                    terrain = json!({
                        "included": true, "bytes": bytes.len(), "extent_m": extent_m, "size": value["size"],
                        "zoom": value["zoom"], "source": value["source"], "attribution": value["attribution"],
                    });
                    entries.add(
                        "terrain/heightmap.json",
                        bytes,
                        "application/json",
                        Some(&route),
                    );
                    add_terrain_extras(
                        &mut entries,
                        &mut terrain,
                        &router,
                        headers,
                        &route,
                        extent_m,
                    )
                    .await;
                } else {
                    terrain = json!({"included": false, "reason": value["reason"]});
                }
            }
            Ok(bytes) => {
                terrain = json!({"included": false, "reason": format!("heightmap of {} bytes exceeds the {MAX_TERRAIN_BYTES}-byte cap", bytes.len())})
            }
            Err(status) => entries
                .missing
                .push(json!({"path": "terrain/heightmap.json", "route": route, "status": status})),
        }
    }

    // Optional recorded camera video and voice chat overlapping the recording.
    let media_request = crate::recording_bundle_media::Request {
        video: options.video,
        video_max_mb: options.video_max_mb,
        voice: options.voice,
        voice_max_mb: options.voice_max_mb,
    };
    let dirs = options
        .media_dirs
        .clone()
        .unwrap_or_else(crate::recording_bundle_media::MediaDirs::station);
    let media = crate::recording_bundle_media::entries(
        &media_request,
        &dirs,
        replay["snapshot"]["start_ms"].as_i64(),
        replay["snapshot"]["end_ms"].as_i64(),
        now_ms,
    )
    .await;
    let media = media.map(|(files, summary)| {
        for (path, bytes, media_type) in files {
            entries.add(&path, bytes, media_type, None);
        }
        summary
    });

    let csv_entry = Entry {
        path: "data/telemetry.csv".into(),
        bytes: csv,
        media_type: "text/csv",
        route: Some(format!("/api/recordings/{id}/csv")),
    };
    let replay_entry = Entry {
        path: "replay.json".into(),
        bytes: serde_json::to_vec(&replay).unwrap_or_default(),
        media_type: "application/json",
        route: Some(format!("/api/recordings/{id}/replay/export")),
    };
    entries.files.splice(0..0, [replay_entry, csv_entry]);
    let mut manifest = json!({
        "format": FORMAT,
        "version": VERSION,
        "created_ms": now_ms,
        "generator": format!("groundstation_backend {}", env!("CARGO_PKG_VERSION")),
        "source": {"station_name": crate::host_power::station_name(), "recording": id},
        "mode": replay["mode"],
        "recorded_mode": context.as_ref().map(|c| c["recorded_mode"].clone()).unwrap_or(Value::Null),
        "time_range": {"start_ms": replay["snapshot"]["start_ms"], "end_ms": replay["snapshot"]["end_ms"]},
        "rows": rows,
        "tiles": tiles,
        "terrain": terrain,
        "missing": entries.missing,
        "entries": entries.files.iter().map(|entry| {
            let mut listed = json!({
                "path": entry.path, "bytes": entry.bytes.len(), "sha256": sha256_hex(&entry.bytes), "media_type": entry.media_type,
            });
            if let Some(route) = &entry.route {
                listed["route"] = route.as_str().into();
            }
            listed
        }).collect::<Vec<_>>(),
    });
    if !sd_summary.is_null() {
        manifest["sd"] = sd_summary;
    }
    if let Some(media) = media {
        manifest["media"] = media;
    }
    let mut zip = crate::flight_review::zip::Zip::new(now_ms);
    zip.add(
        "manifest.json",
        &serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );
    for entry in &entries.files {
        // Recorded media is compressed already.
        if entry.path.starts_with("media/") && entry.media_type != "application/json" {
            zip.add_stored(&entry.path, &entry.bytes);
        } else {
            zip.add(&entry.path, &entry.bytes);
        }
    }
    Ok(zip.finish())
}

/// Cached map tiles around a track, lowest zoom first, within the budget.
async fn add_tiles(
    entries: &mut Entries,
    router: &Router,
    headers: &HeaderMap,
    track: &[(f64, f64)],
    map_config: Option<&Value>,
    max_mb: Option<u32>,
) -> Value {
    let budget = (max_mb
        .unwrap_or(DEFAULT_TILE_BUDGET_MB)
        .min(MAX_TILE_BUDGET_MB) as usize)
        << 20;
    let max_zoom = map_config
        .and_then(|m| m["max_native_zoom"].as_u64())
        .unwrap_or(16)
        .min(17) as u32;
    let (mut la0, mut la1, mut lo0, mut lo1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for &(la, lo) in track {
        (la0, la1, lo0, lo1) = (la0.min(la), la1.max(la), lo0.min(lo), lo1.max(lo));
    }
    let (mut used, mut count, mut complete) = (0usize, 0u64, true);
    'zoom: for z in 10..=max_zoom {
        let (x0, y0) = tile_of(la1, lo0, z);
        let (x1, y1) = tile_of(la0, lo1, z);
        for x in x0.saturating_sub(1)..=x1 + 1 {
            for y in y0.saturating_sub(1)..=y1 + 1 {
                let Ok(bytes) = fetch(router, headers, &format!("/tiles/{z}/{x}/{y}.jpg")).await
                else {
                    continue;
                };
                if bytes.is_empty() {
                    continue;
                }
                if used + bytes.len() > budget {
                    complete = false;
                    break 'zoom;
                }
                used += bytes.len();
                count += 1;
                let route = format!("/tiles/{z}/{x}/{y}.jpg");
                entries.add(&route[1..], bytes, "image/jpeg", Some(&route));
            }
        }
    }
    json!({"included": count, "bytes": used, "budget_bytes": budget, "complete": complete})
}

/// A flight plan as a replay bundle (docs/flight-plans.md): the predicted
/// trajectory as FC rows in `replay.json`, the station's configuration and
/// geometry as for a recording, the plan itself, and tiles around its track.
pub(crate) async fn build_plan(
    state: Arc<AppState>,
    headers: &HeaderMap,
    plan: &Value,
    now_ms: i64,
) -> Result<Vec<u8>, (StatusCode, String)> {
    let router = sources(state);
    let mut entries = Entries {
        files: Vec::new(),
        missing: Vec::new(),
    };
    let mut replay = crate::flight_plan::replay_document(plan);
    let layout = entries
        .optional(&router, headers, "/api/layout", "config/layout.json")
        .await;
    // The live layout route serializes some maps in hash order: store it canonically.
    let boards = entries
        .optional(&router, headers, "/api/boards", "config/boards.json")
        .await;
    let geometry = entries
        .optional(
            &router,
            headers,
            crate::vehicle_geometry::PATH,
            "models/vehicle_geometry.json",
        )
        .await;
    entries
        .optional(&router, headers, "/api/diagrams", "config/diagrams.json")
        .await;
    let map_config = entries
        .optional(
            &router,
            headers,
            "/api/map_config",
            "config/map_config.json",
        )
        .await;
    let trajectory = crate::flight_plan::replay_trajectory(&replay);
    entries.add_json("derived/trajectory.json", &trajectory);
    entries.add_json("derived/flight_plan.json", plan);
    if let Some(layout) = &layout {
        replay["layout"] = layout.clone();
    }
    if let Some(boards) = &boards {
        replay["boards"] = boards["boards"].clone();
    }
    if let Some(geometry) = &geometry {
        replay["vehicle_geometry"] = geometry.clone();
    }
    let track: Vec<(f64, f64)> = plan["points"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["lat_deg"].as_f64()?, p["lon_deg"].as_f64()?)))
        .collect();
    let tiles = add_tiles(
        &mut entries,
        &router,
        headers,
        &track,
        map_config.as_ref(),
        None,
    )
    .await;
    let csv = crate::flight_plan::replay_csv(&replay);
    let rows = replay["samples"].as_array().map_or(0, Vec::len);
    let csv_entry = Entry {
        path: "data/telemetry.csv".into(),
        bytes: csv.into_bytes(),
        media_type: "text/csv",
        route: None,
    };
    let replay_entry = Entry {
        path: "replay.json".into(),
        bytes: serde_json::to_vec(&replay).unwrap_or_default(),
        media_type: "application/json",
        route: None,
    };
    entries.files.splice(0..0, [replay_entry, csv_entry]);
    let manifest = json!({
        "format": FORMAT,
        "version": VERSION,
        "created_ms": now_ms,
        "generator": format!("groundstation_backend {}", env!("CARGO_PKG_VERSION")),
        "source": {"station_name": crate::host_power::station_name(), "recording": replay["recording"], "flight_plan": plan["id"]},
        "predicted": true,
        "label": replay["label"],
        "mode": "flight",
        "recorded_mode": "normal",
        "time_range": {"start_ms": replay["snapshot"]["start_ms"], "end_ms": replay["snapshot"]["end_ms"]},
        "rows": rows,
        "tiles": tiles,
        "missing": entries.missing,
        "entries": entries.files.iter().map(|entry| {
            let mut listed = json!({
                "path": entry.path, "bytes": entry.bytes.len(), "sha256": sha256_hex(&entry.bytes), "media_type": entry.media_type,
            });
            if let Some(route) = &entry.route {
                listed["route"] = route.as_str().into();
            }
            listed
        }).collect::<Vec<_>>(),
    });
    let mut zip = crate::flight_review::zip::Zip::new(now_ms);
    zip.add(
        "manifest.json",
        &serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );
    for entry in &entries.files {
        zip.add(&entry.path, &entry.bytes);
    }
    Ok(zip.finish())
}

#[cfg(test)]
mod tests;
