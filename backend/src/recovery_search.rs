//! Recovery search coverage (docs/backend/recovery-search.md).
//!
//! After landing, an operator starts a recovery search session. Searchers
//! who explicitly opt in on their phone or watch share their GPS track while
//! the session is on; the station unions the tracks, each buffered by the
//! swath width (how far either side a searcher can see the rocket), and
//! reports how much of the predicted landing area has been searched and which
//! parts have not. The result is a map overlay (`search_coverage`) plus stats.
//!
//! Privacy (the proximity lock keeps location on the device; this is the one
//! feature that sends a track, so it is opt-in and narrow):
//! - A device shares only after its user opts in for the current session.
//!   The opt-in is recorded here per user and device and returns an opt-in
//!   id that every upload must carry. Opting out (any time) voids the id.
//! - Uploads are refused when no session is on (apart from a short grace for
//!   fixes recorded before the stop that were buffered out of signal), for a
//!   different session, or without a valid opt-in. Fixes from before the
//!   opt-in are refused.
//! - Tracks live only for the session: starting a new session drops them, an
//!   administrator can clear them, a searcher can delete their own. They are
//!   kept in memory and in `recovery_search.json` in the data directory (so a
//!   station restart mid-search does not lose them), never in the telemetry
//!   database; station messages name devices, never places.
//!
//! Uploads are idempotent: each fix carries the device's sequence number, and
//! the station keeps one fix per (user, device, seq), so a retried or late
//! batch merges in place and coverage orders fixes by time.
use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod clear;
pub(crate) mod coverage;
pub(crate) mod peer_sync;
mod searched_area;
#[cfg(test)]
mod searched_area_tests;
#[cfg(test)]
mod tests;

mod control;
mod tracks_routes;
pub(crate) use control::*;
pub(crate) use searched_area::*;
pub(crate) use tracks_routes::*;

pub const FORMAT: &str = "gs26.recovery_search";
const FILE: &str = "recovery_search.json";
pub const SWATH_RANGE_M: std::ops::RangeInclusive<f64> = 2.0..=500.0;
pub const DEFAULT_SWATH_M: f64 = 30.0;
pub const MAX_BATCH_POINTS: usize = 500;
pub const MAX_POINTS_PER_DEVICE: usize = 20_000;
pub const MAX_POINTS_TOTAL: usize = 200_000;
pub const MAX_DEVICES: usize = 64;
const MAX_DEVICES_PER_USER: usize = 8;
/// After a stop, fixes recorded before the stop are still accepted this long
/// (a searcher out of signal uploads when back in range).
pub const LATE_UPLOAD_GRACE_S: i64 = 1800;
/// Device clock tolerance for the time checks.
const CLOCK_SKEW_MS: i64 = 120_000;
/// Worst accepted fix accuracy.
pub const MAX_ACCURACY_M: f64 = 100.0;
pub const POLYGON_MAX_POINTS: usize = 200;
/// Largest accepted target extent (bounding-box diagonal).
const POLYGON_MAX_SPAN_M: f64 = 30_000.0;
/// A replay bundle includes search fixes up to this long after the recording's last row.
pub const BUNDLE_AFTER_END_MS: i64 = 6 * 3600 * 1000;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const RATE_MAX: usize = 30;
/// Most displayed points per searcher track (the coverage uses all of them).
const TRACK_DISPLAY_MAX: usize = 2_000;
const NAME_MAX: usize = 48;
/// Per-searcher track colours (CONTRACT.md palette).
pub const COLORS: [&str; 6] = [
    "#0ea5e9", "#eab308", "#ec4899", "#14b8a6", "#f97316", "#8b5cf6",
];
/// Target sources an automatic caller may set. An operator's manual target
/// is never replaced automatically.
pub const SOURCE_MANUAL: &str = "manual";

// ---------------------------------------------------------------------------
// State

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub swath_width_m: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            swath_width_m: DEFAULT_SWATH_M,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Target {
    /// `[lat, lon]` closed ring, first point not repeated.
    pub polygon: Vec<[f64; 2]>,
    /// `los_prediction`, `flight_plan`, `manual`, ...
    pub source: String,
    pub label: Option<String>,
    pub set_ms: i64,
    pub set_by: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Point {
    t_ms: i64,
    lat: f64,
    lon: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    acc_m: Option<f32>,
    /// This station's change number when the fix was stored (`peer_sync`).
    #[serde(default, skip_serializing_if = "is_zero")]
    rev: u64,
    /// Arrived over the paired station link (on the primary: forwarded by
    /// the RRLS; on the RRLS: mirrored from the primary).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    peer: bool,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Searcher {
    username: String,
    device_id: String,
    name: String,
    platform: String,
    color: usize,
    sharing: bool,
    #[serde(default)]
    opt_in_id: Option<String>,
    opted_in_ms: Option<i64>,
    opted_out_ms: Option<i64>,
    /// This device's own sweep width (its user's setting), else the session's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    swath_width_m: Option<f64>,
    /// One fix per device sequence number.
    points: BTreeMap<u64, Point>,
    last_upload_ms: Option<i64>,
    #[serde(skip)]
    recent: VecDeque<Instant>,
    /// Change number of this searcher's last opt-in/out or colour change.
    #[serde(default, skip_serializing_if = "is_zero")]
    meta_rev: u64,
    /// Known only from the paired station link (`peer_sync`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    peer: bool,
    /// Fixes up to this time were cleared: a late batch does not bring them back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cleared_before_ms: Option<i64>,
}

impl Searcher {
    /// The sweep width this searcher's track is buffered by.
    fn width(&self, settings: &Settings) -> f64 {
        self.swath_width_m.unwrap_or(settings.swath_width_m)
    }
    /// Fixes in time order (ties by sequence).
    fn ordered(&self) -> Vec<Point> {
        let mut list: Vec<(u64, Point)> = self.points.iter().map(|(s, p)| (*s, *p)).collect();
        list.sort_by(|a, b| a.1.t_ms.cmp(&b.1.t_ms).then(a.0.cmp(&b.0)));
        list.into_iter().map(|(_, p)| p).collect()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Session {
    session_id: Option<String>,
    active: bool,
    started_ms: Option<i64>,
    started_by: Option<String>,
    stopped_ms: Option<i64>,
    stopped_by: Option<String>,
    settings: Settings,
    target: Option<Target>,
    searchers: BTreeMap<String, Searcher>,
    cleared_ms: Option<i64>,
    cleared_by: Option<String>,
    /// Change counter: every stored fix, opt-in/out, clear, header or target
    /// change takes the next number (`peer_sync` mirrors by it).
    rev: u64,
    header_rev: u64,
    target_rev: u64,
    /// The latest clears (newest last, at most `clear::LOG_MAX`).
    clears: Vec<clear::ClearEntry>,
    /// Change number of the newest clear dropped from `clears`.
    clear_floor: u64,
    /// RRLS: what it has mirrored from and forwarded to the primary.
    #[serde(skip_serializing_if = "peer_sync::PeerState::is_empty")]
    peer: peer_sync::PeerState,
}

impl Session {
    fn next_rev(&mut self) -> u64 {
        self.rev += 1;
        self.rev
    }
    /// The header (session state, settings, clear-all) changed.
    fn header_changed(&mut self) {
        self.header_rev = self.next_rev();
    }
}

struct Cached {
    revision: u64,
    body: Value,
}

#[derive(Default)]
struct Inner {
    data_dir: Option<PathBuf>,
    /// This station is a paired RRLS: its own searchers' changes and clears
    /// are forwarded to the primary (`peer_sync`).
    forward: bool,
    link: peer_sync::Link,
    /// Notified on every change, so the searched area is pushed at once.
    changed: Arc<tokio::sync::Notify>,
    session: Session,
    revision: u64,
    saved_revision: u64,
}

#[derive(Default)]
pub struct Store {
    inner: Mutex<Inner>,
    cache: Mutex<Option<Cached>>,
    /// The `searched_area` document, cached per revision.
    area_cache: Mutex<Option<Cached>>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn key_of(username: &str, device_id: &str) -> String {
    format!("{}:{device_id}", username.to_lowercase())
}

/// A stable public id for a searcher (never the raw device id).
fn public_id(key: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    digest.as_ref()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_hex(bytes: usize) -> String {
    (0..bytes)
        .map(|_| format!("{:02x}", rand::random::<u8>()))
        .collect()
}

fn valid_device_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn clean_text(text: &str, max: usize) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

fn signed_in(principal: &AuthPrincipal) -> Option<String> {
    principal
        .username
        .clone()
        .filter(|u| !principal.anonymous && !u.is_empty())
}

type Refusal = (StatusCode, &'static str, String);

fn refusal(status: StatusCode, code: &'static str, text: impl Into<String>) -> Refusal {
    (status, code, text.into())
}

fn distance_m(points: &[Point]) -> f64 {
    let Some(first) = points.first() else {
        return 0.0;
    };
    let frame = coverage::Frame::new(first.lat, first.lon);
    points
        .windows(2)
        .map(|w| {
            let (a, b) = (
                frame.to_local(w[0].lat, w[0].lon),
                frame.to_local(w[1].lat, w[1].lon),
            );
            let d = (b.0 - a.0).hypot(b.1 - a.1);
            // A jump across a gap is not distance walked.
            if d > coverage::GAP_M || w[1].t_ms - w[0].t_ms > coverage::GAP_MS {
                0.0
            } else {
                d
            }
        })
        .sum()
}

impl Store {
    fn bump(inner: &mut Inner) {
        inner.revision += 1;
        inner.changed.notify_one();
    }

    /// Woken after every change (`spawn_push`).
    fn changed(&self) -> Arc<tokio::sync::Notify> {
        self.inner.lock().unwrap().changed.clone()
    }

    /// Late uploads are accepted until this time after a stop.
    fn accepting(session: &Session, now_ms: i64) -> bool {
        session.session_id.is_some()
            && (session.active
                || session
                    .stopped_ms
                    .is_some_and(|s| now_ms <= s + LATE_UPLOAD_GRACE_S * 1000))
    }

    /// The status document (without the per-caller `you`), cached per revision.
    pub(crate) fn status_body(&self, now_ms: i64) -> Value {
        let (revision, session) = {
            let inner = self.inner.lock().unwrap();
            if let Some(cached) = self.cache.lock().unwrap().as_ref()
                && cached.revision == inner.revision
            {
                let mut body = cached.body.clone();
                body["accepting_uploads"] = Self::accepting(&inner.session, now_ms).into();
                return body;
            }
            (inner.revision, inner.session.clone())
        };
        let body = build_status(&session, now_ms);
        let mut cache = self.cache.lock().unwrap();
        if cache.as_ref().is_none_or(|c| c.revision <= revision) {
            *cache = Some(Cached {
                revision,
                body: body.clone(),
            });
        }
        body
    }
}

fn build_status(session: &Session, now_ms: i64) -> Value {
    let searchers: Vec<(&String, &Searcher, Vec<Point>)> = session
        .searchers
        .iter()
        .map(|(k, s)| (k, s, s.ordered()))
        .collect();
    let tracks: Vec<Vec<coverage::Fix>> = searchers
        .iter()
        .map(|(_, _, pts)| {
            pts.iter()
                .map(|p| coverage::Fix {
                    lat: p.lat,
                    lon: p.lon,
                    t_ms: p.t_ms,
                })
                .collect()
        })
        .collect();
    let widths: Vec<f64> = searchers
        .iter()
        .map(|(_, s, _)| s.width(&session.settings))
        .collect();
    let target = session.target.as_ref().map(|t| t.polygon.as_slice());
    let cov = coverage::compute_widths(&tracks, &widths, target, session.settings.swath_width_m);
    let session_tag = session.session_id.clone().unwrap_or_else(|| "none".into());
    let mut overlay_tracks = Vec::new();
    let mut list = Vec::new();
    let (mut points_total, mut distance_total) = (0usize, 0.0f64);
    for (key, s, pts) in &searchers {
        let id = public_id(key);
        let color = COLORS[s.color % COLORS.len()];
        let distance = distance_m(pts);
        points_total += pts.len();
        distance_total += distance;
        list.push(json!({
            "id": id, "name": s.name, "username": s.username, "platform": s.platform, "color": color,
            "sharing": s.sharing && session.active, "points": pts.len(), "distance_m": (distance * 10.0).round() / 10.0,
            "swath_width_m": s.width(&session.settings),
            "first_ms": pts.first().map(|p| p.t_ms), "last_ms": pts.last().map(|p| p.t_ms),
            "opted_in_ms": s.opted_in_ms, "opted_out_ms": s.opted_out_ms,
        }));
        if pts.is_empty() {
            continue;
        }
        let stride = pts.len().div_ceil(TRACK_DISPLAY_MAX).max(1);
        let mut shown: Vec<Value> = pts
            .iter()
            .step_by(stride)
            .map(|p| json!([p.lat, p.lon, Value::Null]))
            .collect();
        if (pts.len() - 1) % stride != 0 {
            let last = pts.last().unwrap();
            shown.push(json!([last.lat, last.lon, Value::Null]));
        }
        overlay_tracks.push(json!({
            "id": format!("searcher:{id}"), "phase": Value::Null, "label": s.name, "style": "search", "color": color,
            "points": shown,
        }));
    }
    // The searched area itself is the separate `searched_area` layer
    // (per user, `searched_area.rs`); this overlay keeps the tracks and the
    // part of the target not yet searched.
    let mut areas = Vec::new();
    for (i, polygon) in cov.uncovered_polygons.iter().enumerate() {
        areas.push(json!({"id": format!("uncovered-{i}"), "kind": "uncovered", "label": "Not yet searched", "polygon": polygon}));
    }
    let label = match cov.percent {
        Some(p) => format!("Search coverage {p:.0}%"),
        None => "Search coverage".to_owned(),
    };
    json!({
        "format": FORMAT,
        "version": 1,
        "active": session.active,
        "session_id": session.session_id,
        "started_ms": session.started_ms,
        "started_by": session.started_by,
        "stopped_ms": session.stopped_ms,
        "stopped_by": session.stopped_by,
        "cleared_ms": session.cleared_ms,
        "cleared_by": session.cleared_by,
        "accepting_uploads": Store::accepting(session, now_ms),
        "late_upload_until_ms": if session.active { None } else { session.stopped_ms.map(|s| s + LATE_UPLOAD_GRACE_S * 1000) },
        "settings": session.settings,
        "limits": {
            "swath_width_m": [SWATH_RANGE_M.start(), SWATH_RANGE_M.end()],
            "max_batch_points": MAX_BATCH_POINTS,
            "max_points_per_device": MAX_POINTS_PER_DEVICE,
            "max_points_total": MAX_POINTS_TOTAL,
            "max_devices": MAX_DEVICES,
            "late_upload_grace_s": LATE_UPLOAD_GRACE_S,
            "max_accuracy_m": MAX_ACCURACY_M,
            "polygon_max_points": POLYGON_MAX_POINTS,
        },
        "target": session.target,
        "stats": {
            "percent_covered": cov.percent,
            "target_m2": cov.target_m2,
            "covered_in_target_m2": cov.covered_in_target_m2,
            "uncovered_m2": cov.uncovered_m2,
            "swath_m2": cov.swath_m2,
            "cell_m": cov.cell_m,
            "target_cell_m": cov.target_cell_m,
            "searchers": list.len(),
            "sharing": searchers.iter().filter(|(_, s, _)| s.sharing && session.active).count(),
            "points": points_total,
            "distance_m": (distance_total * 10.0).round() / 10.0,
        },
        "searchers": list,
        "overlay": {
            "id": format!("search_coverage:{session_tag}"),
            "kind": "search_coverage",
            "label": label,
            "predicted": false,
            "tracks": overlay_tracks,
            "markers": [],
            "areas": areas,
        },
    })
}

// ---------------------------------------------------------------------------
// Requests

fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TargetInput {
    pub polygon: Vec<[f64; 2]>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsUpdate {
    #[serde(default)]
    pub swath_width_m: Option<f64>,
    /// Absent: unchanged. null: remove the target.
    #[serde(default, deserialize_with = "double_option")]
    pub target: Option<Option<TargetInput>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OptInRequest {
    device_id: String,
    device_name: String,
    #[serde(default)]
    platform: Option<String>,
    sharing: bool,
    /// This device's sweep width (2–500 m); absent: the session's.
    #[serde(default)]
    swath_width_m: Option<f64>,
    /// With `sharing: false`: also delete this device's uploaded track.
    #[serde(default)]
    delete_my_track: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackPoint {
    seq: u64,
    t_ms: i64,
    lat: f64,
    lon: f64,
    #[serde(default)]
    acc_m: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackBatch {
    v: u32,
    session_id: String,
    opt_in_id: String,
    device_id: String,
    points: Vec<TrackPoint>,
}

fn valid_polygon(polygon: &[[f64; 2]]) -> Result<(), String> {
    if polygon.len() < 3 || polygon.len() > POLYGON_MAX_POINTS {
        return Err(format!(
            "The search area needs 3–{POLYGON_MAX_POINTS} points."
        ));
    }
    if polygon
        .iter()
        .any(|p| !p[0].is_finite() || !p[1].is_finite() || p[0].abs() > 90.0 || p[1].abs() > 180.0)
    {
        return Err("Search area points are [lat, lon] in degrees.".into());
    }
    let frame = coverage::Frame::new(polygon[0][0], polygon[0][1]);
    let (mut lo, mut hi) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
    for p in polygon {
        let (x, y) = frame.to_local(p[0], p[1]);
        lo = (lo.0.min(x), lo.1.min(y));
        hi = (hi.0.max(x), hi.1.max(y));
    }
    if (hi.0 - lo.0).hypot(hi.1 - lo.1) > POLYGON_MAX_SPAN_M {
        return Err(format!(
            "The search area may span at most {} km.",
            POLYGON_MAX_SPAN_M / 1000.0
        ));
    }
    if (hi.0 - lo.0) < 1.0 || (hi.1 - lo.1) < 1.0 {
        return Err("The search area has no extent.".into());
    }
    Ok(())
}
