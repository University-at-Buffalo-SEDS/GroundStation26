//! Board SD file upload without a recording id
//! (docs/integration/external-board-sd-format.md, "Uploading").
//!
//! An operator (the Recordings panel) or an unattended board client (an
//! upload token) posts one board SD file. The station matches it to the fire
//! capture its network-UTC rows overlap and attaches it there exactly as a
//! network download is attached (`recording_store::board_sd`), so the burn
//! report and the merged replay pick it up. Nobody names a recording.
//!
//! - `POST /api/board_sd/uploads?filename=<name>[&capture=<capture id>]`:
//!   the raw file is the request body;
//! - `GET /api/board_sd/uploads`: files waiting on the station (a capture
//!   still recording, several candidate captures, none);
//! - `GET /api/board_sd/uploads/{upload_id}`: one upload's current status;
//! - `POST /api/board_sd/uploads/{upload_id}/attach` `{"capture": id}`: the
//!   operator's choice for a waiting file;
//! - `DELETE /api/board_sd/uploads/{upload_id}`: drop a waiting file;
//! - `POST|GET /api/admin/upload-tokens`, `POST /api/admin/upload-tokens/{id}/revoke`:
//!   administrators issue, list and revoke board data upload tokens.
//!
//! Every endpoint but the token administration needs `upload_board_data`.
use crate::auth::{AuthFailure, Permission};
use crate::recording_store::{
    EventKind, RecordingId,
    board_sd::{self, BoardFile, Outcome, Provenance},
    events_dir, read_manifest, store_dir,
};
use crate::state::AppState;
use axum::{
    Json, Router,
    extract::{Path as UrlPath, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

pub const UPLOADS_PATH: &str = "/api/board_sd/uploads";
const TOKENS_PATH: &str = "/api/admin/upload-tokens";
/// Waiting files live here: `<upload id>.csv` and `<upload id>.json`.
pub(crate) const QUEUE_DIR: &str = "board_sd_uploads";
/// Default largest upload; `GS_BOARD_UPLOAD_MAX_BYTES` changes it (up to 4 GiB).
pub const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Waiting files the station keeps at most (an upload beyond answers 429).
pub const MAX_WAITING: usize = 64;
/// A waiting file nobody assigned is dropped after this long.
const WAITING_TTL_MS: i64 = 7 * 24 * 3_600_000;
/// Captures listed as choices for a file no capture covers.
const NEAREST: usize = 5;
/// The first line of every board SD file in the SEDS SD long format.
pub const SD_CSV_HEADER: &str = "timestamp_ms,monotonic_ms,sensor,value,raw_adc_code,raw_value,calibrated_value,time_source,adc_temperature_c,adc_temperature_code,uptime_ticks,uptime_frequency_hz,record_sequence";
/// `format=` of the external-board SD format and its only version.
pub const EXTERNAL_FORMAT: &str = "external";
pub const EXTERNAL_VERSION: u32 = 1;
const CONTENT_TYPES: [&str; 4] = [
    "text/csv",
    "text/plain",
    "application/csv",
    "application/octet-stream",
];

pub(crate) fn max_bytes() -> u64 {
    std::env::var("GS_BOARD_UPLOAD_MAX_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0 && *n <= 4 * 1024 * 1024 * 1024)
        .unwrap_or(DEFAULT_MAX_BYTES)
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(UPLOADS_PATH, get(list).post(upload))
        .route("/api/board_sd/uploads/{id}", get(one).delete(drop_waiting))
        .route("/api/board_sd/uploads/{id}/attach", post(attach))
        .route(TOKENS_PATH, get(list_tokens).post(issue_token))
        .route("/api/admin/upload-tokens/{id}/revoke", post(revoke_token))
}

// ---------------------------------------------------------------------------
// Router scope for upload tokens

/// Paths an upload token reaches: the upload endpoints (and any later
/// board-data ingest added here) plus its own logout.
fn upload_token_allowed(method: &Method, path: &str) -> bool {
    path == UPLOADS_PATH
        || path.starts_with("/api/board_sd/uploads/")
        // HTFP live ingest: the batches and the stream status
        // (docs/integration/htfp-live-ingest.md section 2).
        || ((method == Method::POST || method == Method::GET) && path == crate::htfp_live::ROUTE)
        // The station-owned HTFP calibration: the HTFP fetches it and
        // uploads the result of its own calibration routine.
        || ((method == Method::GET || method == Method::POST)
            && path == crate::htfp_live::calibration::ROUTE)
        || (method == Method::POST && path == "/api/auth/logout")
}

/// Router layer: an upload token reaches only the board-data upload
/// endpoints; everything else answers 403. Tokens in the query are refused.
pub async fn scope_upload_tokens(request: Request, next: Next) -> Response {
    let header = crate::web::bearer_token_from_headers(request.headers())
        .is_some_and(crate::auth::is_upload_token);
    let query = request.uri().query().is_some_and(|q| {
        q.split('&')
            .filter_map(|pair| pair.split_once('='))
            .any(|(k, v)| k == "token" && v.starts_with(crate::auth::UPLOAD_TOKEN_PREFIX))
    });
    if query || (header && !upload_token_allowed(request.method(), request.uri().path())) {
        return (
            StatusCode::FORBIDDEN,
            crate::auth::UPLOAD_TOKEN_SCOPE_MESSAGE,
        )
            .into_response();
    }
    next.run(request).await
}

fn auth_failure(err: AuthFailure) -> Response {
    match err {
        AuthFailure::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg).into_response(),
        AuthFailure::Forbidden(msg) => (StatusCode::FORBIDDEN, msg).into_response(),
        AuthFailure::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Matching

/// A capture a file can belong to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRef {
    /// Recording id (`event.<type>.<folder>.db`); None while still recording.
    pub id: Option<String>,
    pub event_type: EventKind,
    pub label: String,
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    /// Overlap of the file's network-UTC span with the window, ms (negative:
    /// the gap between them).
    pub overlap_ms: i64,
    /// The window (with the clock slack) holds the file's whole span.
    pub covers_file: bool,
    /// Still recording: the file waits until it is saved.
    pub open: bool,
    /// The burn report this capture has (launch and HITL captures).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burn_report_id: Option<String>,
}

/// A launch-type capture still recording (`recording_store::Store::captures`).
#[derive(Clone, Debug)]
pub(crate) struct OpenCapture {
    pub kind: EventKind,
    pub label: String,
    pub window_start_ms: i64,
    pub window_end_ms: i64,
}

pub(crate) fn open_captures(state: &AppState) -> Vec<OpenCapture> {
    state
        .recording_store
        .captures()
        .into_iter()
        .filter(|c| {
            matches!(
                c.kind,
                EventKind::Launch
                    | EventKind::Hitl
                    | EventKind::GroundTest
                    | EventKind::FillDumpTest
            )
        })
        .map(|c| OpenCapture {
            kind: c.kind,
            label: c.label.clone(),
            window_start_ms: c.window_start_ms,
            window_end_ms: c
                .event_end_ms
                .map(|end| end.saturating_add(c.post_roll_ms))
                .unwrap_or(c.max_end_ms),
        })
        .collect()
}

/// Launch and HITL captures rank above ground tests (`board_sd::matching_capture`).
fn rank(kind: EventKind) -> u8 {
    match kind {
        EventKind::Launch | EventKind::Hitl => 2,
        EventKind::GroundTest | EventKind::FillDumpTest => 1,
        _ => 0,
    }
}

fn reference(
    kind: EventKind,
    folder: Option<&str>,
    label: &str,
    start: i64,
    end: i64,
    from: i64,
    to: i64,
    open: bool,
) -> CaptureRef {
    let slack = board_sd::MATCH_SLACK_MS;
    CaptureRef {
        id: folder.map(|f| RecordingId::event_id(kind, f)),
        event_type: kind,
        label: label.to_owned(),
        window_start_ms: start,
        window_end_ms: end,
        overlap_ms: to.min(end + slack) - from.max(start - slack),
        covers_file: from >= start - slack && to <= end + slack,
        open,
        burn_report_id: folder
            .filter(|_| matches!(kind, EventKind::Launch | EventKind::Hitl))
            .map(|f| format!("{}.{f}", kind.id())),
    }
}

/// Every saved capture with its folder (all event types).
fn saved_captures(root: &Path, from: i64, to: i64) -> Vec<(CaptureRef, PathBuf)> {
    let mut out = Vec::new();
    for kind in EventKind::ALL {
        for entry in std::fs::read_dir(events_dir(root).join(kind.id()))
            .into_iter()
            .flatten()
            .flatten()
        {
            let folder = entry.path();
            let Some(manifest) = read_manifest(&folder) else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            out.push((
                reference(
                    kind,
                    Some(&name),
                    &manifest.label,
                    manifest.window_start_ms,
                    manifest.window_end_ms,
                    from,
                    to,
                    false,
                ),
                folder,
            ));
        }
    }
    out
}

#[derive(Debug, PartialEq)]
pub(crate) enum Decision {
    Matched(CaptureRef, PathBuf),
    /// A capture still recording overlaps the file.
    Pending(CaptureRef),
    Ambiguous(Vec<CaptureRef>),
    /// The nearest captures, for the operator to choose from.
    NoCapture(Vec<CaptureRef>),
}

/// The fire capture a file of network-UTC span `[from, to]` belongs to.
///
/// 1. A launch, HITL or ground-test capture still recording overlaps it:
///    the file waits for that capture.
/// 2. Saved launch and HITL captures it overlaps (ground tests only when no
///    launch or HITL capture does): one is the match.
/// 3. Several: the one whose window holds the file's whole span, if exactly
///    one does; otherwise the operator chooses.
pub(crate) fn decide(root: &Path, open: &[OpenCapture], from: i64, to: i64) -> Decision {
    let slack = board_sd::MATCH_SLACK_MS;
    if let Some(c) = open.iter().find(|c| {
        rank(c.kind) > 0 && to.min(c.window_end_ms + slack) >= from.max(c.window_start_ms - slack)
    }) {
        return Decision::Pending(reference(
            c.kind,
            None,
            &c.label,
            c.window_start_ms,
            c.window_end_ms,
            from,
            to,
            true,
        ));
    }
    let saved = saved_captures(root, from, to);
    let best = saved
        .iter()
        .filter(|(c, _)| c.overlap_ms >= 0)
        .map(|(c, _)| rank(c.event_type))
        .max()
        .unwrap_or(0);
    let mut overlapping: Vec<&(CaptureRef, PathBuf)> = saved
        .iter()
        .filter(|(c, _)| best > 0 && c.overlap_ms >= 0 && rank(c.event_type) == best)
        .collect();
    overlapping.sort_by(|(a, _), (b, _)| b.overlap_ms.cmp(&a.overlap_ms).then(a.id.cmp(&b.id)));
    match overlapping.as_slice() {
        [] => {}
        [(c, folder)] => return Decision::Matched(c.clone(), folder.clone()),
        several => {
            let covering: Vec<_> = several.iter().filter(|(c, _)| c.covers_file).collect();
            if let [(c, folder)] = covering.as_slice() {
                return Decision::Matched(c.clone(), folder.clone());
            }
            return Decision::Ambiguous(several.iter().map(|(c, _)| c.clone()).collect());
        }
    }
    let mut nearest: Vec<CaptureRef> = saved
        .into_iter()
        .map(|(c, _)| c)
        .filter(|c| rank(c.event_type) > 0 || c.event_type == EventKind::Manual)
        .collect();
    nearest.sort_by(|a, b| b.overlap_ms.cmp(&a.overlap_ms).then(a.id.cmp(&b.id)));
    nearest.truncate(NEAREST);
    Decision::NoCapture(nearest)
}

/// The saved capture folder of a capture id (any event type).
fn capture_folder(root: &Path, id: &str) -> Option<(CaptureRef, PathBuf)> {
    let RecordingId::Event {
        kind,
        folder,
        file: None,
    } = RecordingId::parse(id)?
    else {
        return None;
    };
    let path = events_dir(root).join(kind.id()).join(&folder);
    let manifest = read_manifest(&path)?;
    Some((
        reference(
            kind,
            Some(&folder),
            &manifest.label,
            manifest.window_start_ms,
            manifest.window_end_ms,
            0,
            0,
            false,
        ),
        path,
    ))
}

/// The capture that already holds a file with this SHA-256.
fn attached_with(root: &Path, sha: &str) -> Option<(CaptureRef, PathBuf, String)> {
    for kind in EventKind::ALL {
        for entry in std::fs::read_dir(events_dir(root).join(kind.id()))
            .into_iter()
            .flatten()
            .flatten()
        {
            let folder = entry.path();
            let Some(manifest) = read_manifest(&folder) else {
                continue;
            };
            if let Some(found) = manifest.board_sd.iter().find(|e| e.sha256 == sha) {
                let name = entry.file_name().to_string_lossy().into_owned();
                return Some((
                    reference(
                        kind,
                        Some(&name),
                        &manifest.label,
                        manifest.window_start_ms,
                        manifest.window_end_ms,
                        found.data_from_ms,
                        found.data_to_ms,
                        false,
                    ),
                    folder,
                    found.matched_by.clone(),
                ));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Content checks

/// Why a file cannot go through the upload path.
pub(crate) fn validate(path: &Path, name: &str) -> Result<BoardFile, String> {
    if !board_sd::safe_name(name) {
        return Err(
            "file name must be 1-96 characters of A-Z a-z 0-9 _ - . (not starting with .)".into(),
        );
    }
    let Some((board, _)) = board_sd::classify_name(name) else {
        return Err(format!(
            "unknown board file name {name:?}: FC files start with irec, DAQ files with DAQ, external boards' with <BOARD>_ ({}); all end in .csv",
            board_sd::EXTERNAL_BOARDS.join(", ")
        ));
    };
    if board_sd::EXTERNAL_BOARDS.contains(&board) {
        validate_external(path, board)?;
    }
    board_sd::scan(path, name).ok_or_else(|| {
        "no data row on network UTC (time_source=network): the file cannot be aligned with a capture".to_string()
    })
}

/// The external-board format's fixed header: the column line first, then a
/// `# seds-sd` line naming this format, its version and the board.
pub(crate) fn validate_external(path: &Path, board: &str) -> Result<board_sd::SdFormat, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut lines = BufReader::new(file).lines();
    let first = lines
        .next()
        .and_then(Result::ok)
        .ok_or("empty file or not UTF-8 text")?;
    if first
        .trim_end_matches(['\r', '\n'])
        .trim_start_matches('\u{feff}')
        != SD_CSV_HEADER
    {
        return Err(format!("line 1 must be the column header: {SD_CSV_HEADER}"));
    }
    let format = lines
        .take(16)
        .map_while(Result::ok)
        .find_map(|l| board_sd::parse_sd_format_line(&l))
        .ok_or("no '# seds-sd,format=external,version=1,board=...' line in the first lines")?;
    if format.format != EXTERNAL_FORMAT || format.version != EXTERNAL_VERSION {
        return Err(format!(
            "format={} version={} is not supported: use format={EXTERNAL_FORMAT},version={EXTERNAL_VERSION}",
            format.format, format.version
        ));
    }
    if format.board != board {
        return Err(format!(
            "the file name says board {board} but its # seds-sd line says board={}",
            format.board
        ));
    }
    let role = format.pressure_role()?;
    // The PT's rows must match its role: tank_pressure_v only as the ox tank
    // PT, chamber_pressure_v only as the chamber PT, neither when off.
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    for (number, line) in BufReader::new(file).lines().enumerate().skip(1) {
        let line = line.map_err(|e| e.to_string())?;
        if line.starts_with('#') {
            continue;
        }
        let sensor = line
            .split(',')
            .nth(2)
            .map(|s| s.trim().trim_matches('"'))
            .unwrap_or_default();
        if sensor == "kg50_v" && format.kg50_absent {
            return Err(format!(
                "line {}: kg50_v rows, but the # seds-sd line says kg50_absent=1 (no calibrated 50 kg cell); drop kg50_absent or the kg50_v rows",
                number + 1
            ));
        }
        let allowed = match sensor {
            "tank_pressure_v" => crate::chamber_source::PressureRole::OxTank,
            "chamber_pressure_v" => crate::chamber_source::PressureRole::Chamber,
            _ => continue,
        };
        if role != allowed {
            return Err(format!(
                "line {}: {sensor} rows belong to pressure_role={} but the # seds-sd line says pressure_role={}{}",
                number + 1,
                allowed.as_str(),
                role.as_str(),
                if format.pressure_role.is_empty() {
                    " (no pressure_role: ox_tank, or off with tank_pressure_disabled=1)"
                } else {
                    ""
                }
            ));
        }
    }
    Ok(format)
}

// ---------------------------------------------------------------------------
// The waiting queue

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    /// The file's SHA-256 (lowercase hex): also the upload's id.
    pub upload_id: String,
    pub file: String,
    pub board: String,
    pub bytes: u64,
    pub data_from_ms: i64,
    pub data_to_ms: i64,
    pub rows: u64,
    pub uploaded_ms: i64,
    pub uploaded_by: Option<String>,
    /// `pending`, `ambiguous` or `no_capture`.
    pub status: String,
    pub message: String,
    pub candidates: Vec<CaptureRef>,
}

fn queue_dir(root: &Path) -> PathBuf {
    store_dir(root).join(QUEUE_DIR)
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn waiting_csv(root: &Path, id: &str) -> PathBuf {
    queue_dir(root).join(format!("{id}.csv"))
}

fn waiting_json(root: &Path, id: &str) -> PathBuf {
    queue_dir(root).join(format!("{id}.json"))
}

fn read_waiting(root: &Path, id: &str) -> Option<Waiting> {
    if !valid_id(id) {
        return None;
    }
    serde_json::from_slice(&std::fs::read(waiting_json(root, id)).ok()?).ok()
}

fn write_waiting(root: &Path, w: &Waiting) -> std::io::Result<()> {
    let path = waiting_json(root, &w.upload_id);
    let tmp = path.with_extension("partial");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(w).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(tmp, path)
}

fn remove_waiting(root: &Path, id: &str) {
    if valid_id(id) {
        let _ = std::fs::remove_file(waiting_json(root, id));
        let _ = std::fs::remove_file(waiting_csv(root, id));
    }
}

pub(crate) fn list_waiting(root: &Path) -> Vec<Waiting> {
    let mut out: Vec<Waiting> = std::fs::read_dir(queue_dir(root))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            read_waiting(root, name.strip_suffix(".json")?)
        })
        .collect();
    out.sort_by_key(|w| w.uploaded_ms);
    out
}

/// The outcome of one upload or assignment, as the endpoints answer it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UploadResult {
    /// `matched`, `lead_up`, `pending`, `ambiguous`, `no_capture` or `invalid`.
    pub status: &'static str,
    pub upload_id: Option<String>,
    pub file: String,
    pub board: Option<String>,
    pub bytes: u64,
    pub data_from_ms: Option<i64>,
    pub data_to_ms: Option<i64>,
    pub rows: u64,
    /// The same file was uploaded before; nothing changed.
    pub already: bool,
    /// The capture it is attached to (matched) or waits for (pending).
    pub capture: Option<CaptureRef>,
    /// `utc_window` or `operator` (matched).
    pub matched_by: Option<String>,
    /// Choices for the operator (ambiguous, no_capture).
    pub candidates: Vec<CaptureRef>,
    pub message: String,
}

impl UploadResult {
    fn http(&self) -> StatusCode {
        match self.status {
            "matched" | "lead_up" => StatusCode::OK,
            "invalid" => StatusCode::UNPROCESSABLE_ENTITY,
            _ => StatusCode::ACCEPTED,
        }
    }
    fn invalid(file: &str, message: String) -> Self {
        Self {
            status: "invalid",
            upload_id: None,
            file: file.into(),
            board: None,
            bytes: 0,
            data_from_ms: None,
            data_to_ms: None,
            rows: 0,
            already: false,
            capture: None,
            matched_by: None,
            candidates: Vec::new(),
            message,
        }
    }
    fn from_waiting(w: &Waiting, already: bool) -> Self {
        Self {
            status: match w.status.as_str() {
                "pending" => "pending",
                "ambiguous" => "ambiguous",
                _ => "no_capture",
            },
            upload_id: Some(w.upload_id.clone()),
            file: w.file.clone(),
            board: Some(w.board.clone()),
            bytes: w.bytes,
            data_from_ms: Some(w.data_from_ms),
            data_to_ms: Some(w.data_to_ms),
            rows: w.rows,
            already,
            capture: w.candidates.first().filter(|c| c.open).cloned(),
            matched_by: None,
            candidates: if w.status == "pending" {
                Vec::new()
            } else {
                w.candidates.clone()
            },
            message: w.message.clone(),
        }
    }
    fn matched(w: &Waiting, capture: CaptureRef, matched_by: &str, already: bool) -> Self {
        let label = capture.label.clone();
        Self {
            status: "matched",
            upload_id: Some(w.upload_id.clone()),
            file: w.file.clone(),
            board: Some(w.board.clone()),
            bytes: w.bytes,
            data_from_ms: Some(w.data_from_ms),
            data_to_ms: Some(w.data_to_ms),
            rows: w.rows,
            already,
            capture: Some(capture),
            matched_by: Some(matched_by.into()),
            candidates: Vec::new(),
            message: if already {
                format!(
                    "{} is already attached to \"{label}\"; nothing changed",
                    w.file
                )
            } else {
                format!(
                    "{} attached to \"{label}\"; its burn report is being recomputed with it",
                    w.file
                )
            },
        }
    }
}

/// Places a queued file: attaches it (the operator's capture, or the
/// automatic match) or records why it waits. Blocking file work.
pub(crate) fn resolve(
    root: &Path,
    open: &[OpenCapture],
    mut w: Waiting,
    chosen: Option<&str>,
) -> Result<UploadResult, (StatusCode, String)> {
    let csv = waiting_csv(root, &w.upload_id);
    let Some(file) = board_sd::scan(&csv, &w.file) else {
        remove_waiting(root, &w.upload_id);
        return Ok(UploadResult::invalid(
            &w.file,
            "the waiting copy is no longer readable".into(),
        ));
    };
    let provenance = Provenance::new("upload");
    let (capture, folder, matched_by) = match chosen {
        Some(id) => {
            let Some((mut capture, folder)) = capture_folder(root, id) else {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("no saved capture {id:?}: choose one from the candidates"),
                ));
            };
            let other = reference(
                capture.event_type,
                None,
                "",
                capture.window_start_ms,
                capture.window_end_ms,
                w.data_from_ms,
                w.data_to_ms,
                false,
            );
            capture.overlap_ms = other.overlap_ms;
            capture.covers_file = other.covers_file;
            (capture, folder, "operator")
        }
        None => match decide(root, open, w.data_from_ms, w.data_to_ms) {
            Decision::Matched(capture, folder) => (capture, folder, "utc_window"),
            Decision::Pending(capture) => {
                w.status = "pending".into();
                w.message = format!(
                    "\"{}\" is still recording; {} is attached automatically when it is saved",
                    capture.label, w.file
                );
                w.candidates = vec![capture];
                write_waiting(root, &w).map_err(io_error)?;
                return Ok(UploadResult::from_waiting(&w, false));
            }
            Decision::Ambiguous(candidates) => {
                w.status = "ambiguous".into();
                w.message = format!(
                    "{} overlaps {} captures; choose the fire it belongs to",
                    w.file,
                    candidates.len()
                );
                w.candidates = candidates;
                write_waiting(root, &w).map_err(io_error)?;
                return Ok(UploadResult::from_waiting(&w, false));
            }
            Decision::NoCapture(nearest) => {
                w.status = "no_capture".into();
                w.message = format!(
                    "no launch, HITL or ground-test capture covers {}'s network-UTC rows; choose a capture (or save a manual capture covering that time first)",
                    w.file
                );
                w.candidates = nearest;
                write_waiting(root, &w).map_err(io_error)?;
                return Ok(UploadResult::from_waiting(&w, false));
            }
        },
    };
    attach_file(root, &folder, &csv, &w.file, &file, &provenance, matched_by).map_err(io_error)?;
    remove_waiting(root, &w.upload_id);
    Ok(UploadResult::matched(&w, capture, matched_by, false))
}

fn attach_file(
    root: &Path,
    folder: &Path,
    csv: &Path,
    name: &str,
    file: &BoardFile,
    provenance: &Provenance,
    matched_by: &str,
) -> std::io::Result<()> {
    match board_sd::attach_into(root, folder, csv, name, file, provenance, matched_by)?.as_slice() {
        [Outcome::Attached(_)] => Ok(()),
        _ => Err(std::io::Error::other("the capture did not take the file")),
    }
}

fn io_error(error: std::io::Error) -> (StatusCode, String) {
    log::warn!("board SD upload: {error}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("could not store the file: {error}"),
    )
}

/// Re-places waiting files once a capture is saved (and every 15 s): a
/// pending file whose capture closed is matched now (or becomes ambiguous /
/// no_capture); files left unassigned for 7 days are dropped. Blocking file
/// work.
pub(crate) fn process_waiting(root: &Path, open: &[OpenCapture]) {
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    for w in list_waiting(root) {
        // Only a file waiting for a capture to close places itself; the
        // operator chooses for the others.
        if w.status != "pending" {
            if now - w.uploaded_ms > WAITING_TTL_MS {
                log::info!("board SD upload {} dropped after 7 days unassigned", w.file);
                remove_waiting(root, &w.upload_id);
            }
            continue;
        }
        let name = w.file.clone();
        match resolve(root, open, w, None) {
            Ok(result) if result.status == "matched" => {
                log::info!("board SD upload {name}: {}", result.message)
            }
            Ok(_) => {}
            Err((_, error)) => log::warn!("board SD upload {name}: {error}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Endpoints

#[derive(Deserialize)]
struct UploadQuery {
    filename: Option<String>,
    capture: Option<String>,
}

fn content_type_ok(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .is_some_and(|v| CONTENT_TYPES.contains(&v.as_str()))
}

fn respond(result: UploadResult) -> Response {
    (result.http(), Json(result)).into_response()
}

/// Streams the body to a staging file, hashing it. (bytes, sha256)
async fn stage(
    body: axum::body::Body,
    path: &Path,
    maximum: u64,
    reserve_dir: &Path,
) -> Result<(u64, String), Response> {
    use futures::StreamExt;
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response())?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut stream = body.into_data_stream();
    let mut count = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            (StatusCode::BAD_REQUEST, "upload interrupted; nothing kept").into_response()
        })?;
        count = count.saturating_add(chunk.len() as u64);
        if count > maximum {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("the file exceeds the {maximum}-byte upload limit"),
            )
                .into_response());
        }
        if count / (4 * 1024 * 1024) != (count - chunk.len() as u64) / (4 * 1024 * 1024)
            && crate::recording_sd::free_disk(reserve_dir)
                .is_ok_and(|free| free < crate::recording_sd::reserve_bytes())
        {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                "the station's disk reserve is reached; nothing kept",
            )
                .into_response());
        }
        digest.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| (StatusCode::INSUFFICIENT_STORAGE, e.to_string()).into_response())?;
    }
    if count == 0 {
        return Err((StatusCode::BAD_REQUEST, "the upload is empty").into_response());
    }
    file.flush()
        .await
        .map_err(|e| (StatusCode::INSUFFICIENT_STORAGE, e.to_string()).into_response())?;
    file.sync_all()
        .await
        .map_err(|e| (StatusCode::INSUFFICIENT_STORAGE, e.to_string()).into_response())?;
    let sha = digest
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((count, sha))
}

struct StagedGuard(PathBuf);
impl Drop for StagedGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<UploadQuery>,
    body: axum::body::Body,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData).await {
            Ok(p) => p,
            Err(response) => return response,
        };
    let Some(name) = query
        .filename
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "filename query parameter required").into_response();
    };
    if !content_type_ok(&headers) {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("Content-Type must be one of {}", CONTENT_TYPES.join(", ")),
        )
            .into_response();
    }
    if !board_sd::safe_name(&name) || board_sd::classify_name(&name).is_none() {
        return respond(UploadResult::invalid(
            &name,
            validate(Path::new(""), &name).err().unwrap_or_default(),
        ));
    }
    let maximum = max_bytes();
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .is_some_and(|n| n > maximum)
    {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("the file exceeds the {maximum}-byte upload limit"),
        )
            .into_response();
    }
    let root = crate::recording_export::directory(&state);
    let dir = queue_dir(&root);
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response();
    }
    if list_waiting(&root).len() >= MAX_WAITING {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            format!("{MAX_WAITING} files already wait for a capture; assign or drop some first"),
        )
            .into_response();
    }
    let staged = dir.join(format!(".incoming-{:032x}.partial", rand::random::<u128>()));
    let guard = StagedGuard(staged.clone());
    let (bytes, sha) = match stage(body, &staged, maximum, &dir).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let open = open_captures(&state);
    let uploader = principal.username.clone();
    let capture = query.capture.filter(|c| !c.trim().is_empty());
    let result = tokio::task::spawn_blocking(move || {
        place_upload(
            &root,
            &open,
            &staged,
            &name,
            bytes,
            &sha,
            uploader,
            capture.as_deref(),
        )
    })
    .await;
    drop(guard);
    match result {
        Ok(Ok(result)) => respond(result),
        Ok(Err((status, message))) => (status, message).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// An uploaded file staged at `staged`: idempotent placement.
#[allow(clippy::too_many_arguments)]
pub(crate) fn place_upload(
    root: &Path,
    open: &[OpenCapture],
    staged: &Path,
    name: &str,
    bytes: u64,
    sha: &str,
    uploader: Option<String>,
    capture: Option<&str>,
) -> Result<UploadResult, (StatusCode, String)> {
    let file = match validate(staged, name) {
        Ok(file) => file,
        Err(message) => return Ok(UploadResult::invalid(name, message)),
    };
    let w = Waiting {
        upload_id: sha.to_owned(),
        file: name.to_owned(),
        board: file.board.to_owned(),
        bytes,
        data_from_ms: file.first_utc,
        data_to_ms: file.last_utc,
        rows: file.rows,
        uploaded_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
        uploaded_by: uploader,
        status: "pending".into(),
        message: String::new(),
        candidates: Vec::new(),
    };
    if let Some((capture, _, matched_by)) = attached_with(root, sha) {
        return Ok(UploadResult::matched(&w, capture, &matched_by, true));
    }
    if !file.launch {
        // An ordinary file only supplies the minute before attached launch files.
        let outcomes = board_sd::offer_file_with(root, staged, name, &Provenance::new("upload"))
            .map_err(io_error)?;
        let folders: Vec<&PathBuf> = outcomes
            .iter()
            .filter_map(|o| match o {
                Outcome::LeadUp(f) => Some(f),
                _ => None,
            })
            .collect();
        let mut result = UploadResult::invalid(name, String::new());
        result.upload_id = Some(sha.to_owned());
        result.board = Some(file.board.to_owned());
        result.bytes = bytes;
        result.data_from_ms = Some(file.first_utc);
        result.data_to_ms = Some(file.last_utc);
        result.rows = file.rows;
        if folders.is_empty() {
            result.status = "no_capture";
            result.message = format!(
                "{name} is an ordinary (not a launch) file: it only supplies the minute before an attached launch file of the same boot, and no attached launch file needed it; nothing kept"
            );
        } else {
            result.status = "lead_up";
            result.message = format!(
                "{name} supplied the lead-up of {} capture(s)",
                folders.len()
            );
            result.capture = folders.first().and_then(|f| {
                let kind = EventKind::from_id(f.parent()?.file_name()?.to_str()?)?;
                capture_folder(root, &RecordingId::event_id(kind, f.file_name()?.to_str()?))
                    .map(|(c, _)| c)
            });
        }
        return Ok(result);
    }
    if let Some(existing) = read_waiting(root, sha) {
        if capture.is_none() {
            // Re-evaluate: the capture it waited for may have closed.
            let mut result = resolve(root, open, existing, None)?;
            result.already = true;
            return Ok(result);
        }
        let mut result = resolve(root, open, existing, capture)?;
        result.already = true;
        return Ok(result);
    }
    std::fs::rename(staged, waiting_csv(root, sha)).map_err(io_error)?;
    write_waiting(root, &w).map_err(io_error)?;
    resolve(root, open, w, capture)
}

async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData).await
    {
        return response;
    }
    let root = crate::recording_export::directory(&state);
    let waiting = tokio::task::spawn_blocking(move || list_waiting(&root))
        .await
        .unwrap_or_default();
    let boards: Vec<&str> = ["FC", "DAQ"]
        .into_iter()
        .chain(board_sd::EXTERNAL_BOARDS)
        .collect();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "uploads": waiting,
            "max_bytes": max_bytes(),
            "max_waiting": MAX_WAITING,
            "boards": boards,
        })),
    )
        .into_response()
}

async fn one(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData).await
    {
        return response;
    }
    if !valid_id(&id) {
        return (
            StatusCode::BAD_REQUEST,
            "upload id is the file's SHA-256 (64 lowercase hex)",
        )
            .into_response();
    }
    let root = crate::recording_export::directory(&state);
    let found = tokio::task::spawn_blocking(move || {
        if let Some(w) = read_waiting(&root, &id) {
            return Some(UploadResult::from_waiting(&w, true));
        }
        let (capture, folder, matched_by) = attached_with(&root, &id)?;
        let entry = read_manifest(&folder)?
            .board_sd
            .into_iter()
            .find(|e| e.sha256 == id)?;
        let w = Waiting {
            upload_id: id.clone(),
            file: entry.file,
            board: entry.board,
            bytes: entry.bytes,
            data_from_ms: entry.data_from_ms,
            data_to_ms: entry.data_to_ms,
            rows: entry.rows,
            uploaded_ms: 0,
            uploaded_by: None,
            status: String::new(),
            message: String::new(),
            candidates: Vec::new(),
        };
        Some(UploadResult::matched(&w, capture, &matched_by, true))
    })
    .await
    .ok()
    .flatten();
    match found {
        Some(result) => (StatusCode::OK, Json(result)).into_response(),
        None => (StatusCode::NOT_FOUND, "no such upload").into_response(),
    }
}

#[derive(Deserialize)]
struct AttachRequest {
    capture: String,
}

async fn attach(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    body: Result<Json<AttachRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData).await
    {
        return response;
    }
    let Json(request) = match body {
        Ok(body) => body,
        Err(err) => return (StatusCode::BAD_REQUEST, err.body_text()).into_response(),
    };
    let root = crate::recording_export::directory(&state);
    let open = open_captures(&state);
    let result = tokio::task::spawn_blocking(move || {
        let Some(w) = read_waiting(&root, &id) else {
            return Err((StatusCode::NOT_FOUND, "no such waiting upload".to_string()));
        };
        resolve(&root, &open, w, Some(&request.capture))
    })
    .await;
    match result {
        Ok(Ok(result)) => respond(result),
        Ok(Err((status, message))) => (status, message).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn drop_waiting(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData).await
    {
        return response;
    }
    let root = crate::recording_export::directory(&state);
    if read_waiting(&root, &id).is_none() {
        return (StatusCode::NOT_FOUND, "no such waiting upload").into_response();
    }
    remove_waiting(&root, &id);
    StatusCode::NO_CONTENT.into_response()
}

// ---------------------------------------------------------------------------
// Token administration

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueRequest {
    label: String,
    #[serde(default)]
    ttl_hours: Option<u64>,
}

async fn issue_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<IssueRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let principal = match crate::admin::administrator(&state, &headers).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let Json(request) = match body {
        Ok(body) => body,
        Err(err) => return (StatusCode::BAD_REQUEST, err.body_text()).into_response(),
    };
    match state
        .auth
        .issue_upload_token(
            &state.auth_db,
            &principal,
            &request.label,
            request.ttl_hours,
        )
        .await
    {
        Ok(grant) => {
            log::info!(
                "Board data upload token {} ({:?}) issued by {}",
                grant.id,
                grant.label,
                grant.issuer
            );
            Json(grant).into_response()
        }
        Err(AuthFailure::Forbidden(msg)) if !msg.contains("administrator") => {
            (StatusCode::BAD_REQUEST, msg).into_response()
        }
        Err(err) => auth_failure(err),
    }
}

async fn list_tokens(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = crate::admin::administrator(&state, &headers).await {
        return response;
    }
    match state.auth.list_upload_tokens(&state.auth_db).await {
        Ok(tokens) => Json(tokens).into_response(),
        Err(err) => auth_failure(err),
    }
}

async fn revoke_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let principal = match crate::admin::administrator(&state, &headers).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    match state.auth.revoke_upload_token(&state.auth_db, &id).await {
        Ok(revoked) => {
            log::info!(
                "Board data upload token {id} revoked by {} ({revoked} removed)",
                principal.username.as_deref().unwrap_or("?")
            );
            Json(serde_json::json!({ "revoked": revoked })).into_response()
        }
        Err(AuthFailure::Forbidden(msg)) => (StatusCode::BAD_REQUEST, msg).into_response(),
        Err(err) => auth_failure(err),
    }
}

#[cfg(test)]
mod tests;
