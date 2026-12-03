//! Live HTFP (hybrid test-fire package) ingest: an external board streams
//! its load cells and tank PT to the station in HTTP POST batches
//! (docs/integration/htfp-live-ingest.md).
//!
//! Every accepted sample is recorded at full rate (`HTFP_LIVE`, sender
//! `HTFP`); the live display gets 20 ms means, the DAQ load-cell rate.
//! HTFP values are display and record only: they never reach the telemetry
//! task, the overpressure monitor, Abort, fill, the Launch mass gate or any
//! other automatic decision. The handler only takes short locks of its own,
//! never awaits the database queue (a full queue is a 503 to the client), and
//! leaves half of that queue free for the station's own telemetry.
use crate::auth::Permission;
use crate::state::AppState;
use crate::telemetry_db::{DbQueueItem, DbWrite, LaunchClockMsg};
use crate::types::TelemetryRow;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) mod tank_source;

pub const SOURCE: &str = "HTFP";
pub const DATA_TYPE: &str = "HTFP_LIVE";
pub const SCHEMA: &str = "gs26.htfp-live.v1";
pub const ROUTE: &str = "/api/ingest/live/HTFP";
pub const MAX_SAMPLES_PER_BATCH: usize = 1_000;
pub const MAX_BODY_BYTES: usize = 256 * 1024;
/// Rate limits over a one-second window.
pub const MAX_BATCHES_PER_S: u32 = 20;
pub const MAX_SAMPLES_PER_S: u32 = 2_500;
/// Display decimation: one mean row per bin (the DAQ load-cell rate).
pub const DISPLAY_BIN_MS: i64 = 20;
/// Clock skew of the newest sample against GS network time (now - utc_ms):
/// accepted silently inside [-FUTURE_OK, LATE_OK], accepted and flagged up to
/// [-FUTURE_REJECT, LATE_REJECT], refused beyond.
pub const FUTURE_OK_MS: i64 = 250;
pub const LATE_OK_MS: i64 = 5_000;
pub const FUTURE_REJECT_MS: i64 = 2_000;
pub const LATE_REJECT_MS: i64 = 30_000;
/// Retry hint for 429/503.
pub const RETRY_AFTER_MS: u64 = 500;
/// Sane value ranges; a sample outside them is dropped and counted.
pub const KG1000_RANGE: (f64, f64) = (-200.0, 1_500.0);
pub const KG50_RANGE: (f64, f64) = (-100.0, 150.0);
pub const LOAD_RANGE: (f64, f64) = (-200.0, 1_700.0);
pub const TANK_PSI_RANGE: (f64, f64) = (-50.0, 2_500.0);
const STREAM_ID_MAX: usize = 64;
/// The stream counts as connected for this long after its last batch.
const CONNECTED_MS: i64 = 2_000;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SampleIn {
    pub utc_ms: i64,
    pub kg1000: f64,
    /// Omitted or null only when the batch says `kg50_absent`.
    #[serde(default)]
    pub kg50: Option<f64>,
    pub load_kg: f64,
    #[serde(default)]
    pub tank_psi: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    pub schema: String,
    pub source: String,
    pub stream_id: String,
    #[serde(default)]
    pub seq: Option<u64>,
    #[serde(default)]
    pub tank_pressure_disabled: bool,
    /// The HTFP has no calibrated 50 kg cell: `kg50` is omitted and
    /// `load_kg` is KG1000 alone. Not a fault.
    #[serde(default)]
    pub kg50_absent: bool,
    pub samples: Vec<SampleIn>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Counts {
    pub accepted: usize,
    pub duplicates: usize,
    pub out_of_range: usize,
    pub tank_psi_missing: usize,
    pub tank_psi_ignored: usize,
    /// Samples without `kg50` while `kg50_absent` is false (dropped).
    pub kg50_missing: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Reply {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub seq: Option<u64>,
    #[serde(flatten)]
    pub counts: Counts,
    /// Resend only samples after this (None: nothing accepted on this stream).
    pub last_accepted_utc_ms: Option<i64>,
    pub server_utc_ms: i64,
    /// GS network time minus the newest sample (positive: the sample is late).
    pub clock_skew_ms: Option<i64>,
    pub flags: Vec<&'static str>,
    pub retry_after_ms: Option<u64>,
    pub max_samples_per_batch: usize,
    /// The station launch clock, as `GET /api/launch_clock`.
    pub launch_clock: LaunchClockMsg,
    /// T0 in GS network UTC ms (None while idle or without a UTC anchor).
    pub t0_utc_ms: Option<i64>,
    pub tank_pressure_source: tank_source::Choice,
}

/// One display bin of accepted samples.
#[derive(Clone, Debug, Default)]
struct Bin {
    index: i64,
    last_ms: i64,
    n: u32,
    sums: [f64; 3],
    kg50_n: u32,
    tank_sum: f64,
    tank_n: u32,
}
impl Bin {
    fn row(&self) -> TelemetryRow {
        let n = f64::from(self.n.max(1));
        TelemetryRow {
            timestamp_ms: self.last_ms,
            data_type: DATA_TYPE.into(),
            sender_id: SOURCE.into(),
            values: vec![
                Some((self.sums[0] / n) as f32),
                (self.kg50_n > 0).then(|| (self.sums[1] / f64::from(self.kg50_n)) as f32),
                Some((self.sums[2] / n) as f32),
                (self.tank_n > 0).then(|| (self.tank_sum / f64::from(self.tank_n)) as f32),
            ],
            over_range: 0,
            over_range_low: 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct Stream {
    stream_id: String,
    last_accepted_utc_ms: Option<i64>,
    bin: Option<Bin>,
    tank_pressure_disabled: bool,
    kg50_absent: bool,
    last_batch_ms: Option<i64>,
    last_skew_ms: Option<i64>,
    totals: Counts,
    batches: u64,
    refused: u64,
    rate_window_ms: i64,
    rate_batches: u32,
    rate_samples: u32,
}

/// The validated part of a batch.
#[derive(Debug, PartialEq)]
pub struct Accepted {
    pub samples: Vec<(i64, [f32; 3], Option<f32>)>,
    pub counts: Counts,
}

fn in_range(v: f64, (lo, hi): (f64, f64)) -> bool {
    v.is_finite() && v >= lo && v <= hi
}

/// Per-sample validation against the stream's last accepted time.
pub fn validate(batch: &Batch, last_accepted_utc_ms: Option<i64>) -> Accepted {
    let mut counts = Counts::default();
    let mut last = last_accepted_utc_ms;
    let mut samples = Vec::with_capacity(batch.samples.len());
    for s in &batch.samples {
        if last.is_some_and(|last| s.utc_ms <= last) {
            counts.duplicates += 1;
            continue;
        }
        let kg50 = if batch.kg50_absent { None } else { s.kg50 };
        if !batch.kg50_absent && s.kg50.is_none() {
            counts.kg50_missing += 1;
            continue;
        }
        let tank_ok = s.tank_psi.is_none_or(|p| in_range(p, TANK_PSI_RANGE));
        if !(in_range(s.kg1000, KG1000_RANGE)
            && kg50.is_none_or(|v| in_range(v, KG50_RANGE))
            && in_range(s.load_kg, LOAD_RANGE)
            && (tank_ok || batch.tank_pressure_disabled))
        {
            counts.out_of_range += 1;
            continue;
        }
        let tank = if batch.tank_pressure_disabled {
            if s.tank_psi.is_some() {
                counts.tank_psi_ignored += 1;
            }
            None
        } else {
            if s.tank_psi.is_none() {
                counts.tank_psi_missing += 1;
            }
            s.tank_psi.map(|p| p as f32)
        };
        last = Some(s.utc_ms);
        counts.accepted += 1;
        samples.push((
            s.utc_ms,
            [
                s.kg1000 as f32,
                kg50.map_or(f32::NAN, |v| v as f32),
                s.load_kg as f32,
            ],
            tank,
        ));
    }
    Accepted { samples, counts }
}

/// Structural checks; `Err((status, code, message))`.
pub fn check_batch(batch: &Batch) -> Result<(), (StatusCode, &'static str, String)> {
    if batch.schema != SCHEMA {
        return Err((
            StatusCode::BAD_REQUEST,
            "schema",
            format!("schema must be \"{SCHEMA}\""),
        ));
    }
    if batch.source != SOURCE {
        return Err((
            StatusCode::BAD_REQUEST,
            "source",
            format!("source must be \"{SOURCE}\""),
        ));
    }
    let id = batch.stream_id.as_str();
    if id.is_empty()
        || id.len() > STREAM_ID_MAX
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "stream_id",
            format!("stream_id must be 1-{STREAM_ID_MAX} characters of A-Z a-z 0-9 - _ . :"),
        ));
    }
    if batch.samples.len() > MAX_SAMPLES_PER_BATCH {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "batch_too_large",
            format!(
                "at most {MAX_SAMPLES_PER_BATCH} samples per batch ({} sent)",
                batch.samples.len()
            ),
        ));
    }
    Ok(())
}

/// Clock skew verdict for the newest sample: Ok(flagged) or Err(message).
pub fn skew_verdict(skew_ms: i64) -> Result<bool, String> {
    if skew_ms < -FUTURE_REJECT_MS {
        return Err(format!(
            "samples are {} ms ahead of GS network time (limit {FUTURE_REJECT_MS} ms); resync the HTFP clock",
            -skew_ms
        ));
    }
    if skew_ms > LATE_REJECT_MS {
        return Err(format!(
            "samples are {skew_ms} ms behind GS network time (limit {LATE_REJECT_MS} ms); drop them or resync the HTFP clock"
        ));
    }
    Ok(!(-FUTURE_OK_MS..=LATE_OK_MS).contains(&skew_ms))
}

impl Stream {
    /// Charge a batch to the rate window; false when over a limit.
    fn admit_rate(&mut self, now: i64, samples: usize) -> bool {
        if now - self.rate_window_ms >= 1_000 || now < self.rate_window_ms {
            self.rate_window_ms = now;
            self.rate_batches = 0;
            self.rate_samples = 0;
        }
        let samples = u32::try_from(samples).unwrap_or(u32::MAX);
        if self.rate_batches + 1 > MAX_BATCHES_PER_S
            || self.rate_samples.saturating_add(samples) > MAX_SAMPLES_PER_S
        {
            return false;
        }
        self.rate_batches += 1;
        self.rate_samples += samples;
        true
    }

    /// Fold accepted samples into display bins; returns the completed bins.
    fn display_rows(&mut self, samples: &[(i64, [f32; 3], Option<f32>)]) -> Vec<TelemetryRow> {
        let mut rows = Vec::new();
        for (t, v, tank) in samples {
            let index = t.div_euclid(DISPLAY_BIN_MS);
            if self.bin.as_ref().is_some_and(|b| b.index != index)
                && let Some(done) = self.bin.take()
            {
                rows.push(done.row());
            }
            let bin = self.bin.get_or_insert_with(|| Bin {
                index,
                ..Bin::default()
            });
            bin.last_ms = *t;
            bin.n += 1;
            for (sum, value) in bin.sums.iter_mut().zip(v) {
                if value.is_finite() {
                    *sum += f64::from(*value);
                }
            }
            if v[1].is_finite() {
                bin.kg50_n += 1;
            }
            if let Some(p) = tank {
                bin.tank_sum += f64::from(*p);
                bin.tank_n += 1;
            }
        }
        rows
    }
}

#[derive(Default)]
struct Ingest {
    stream: Stream,
    selector: tank_source::Selector,
}

static INGEST: OnceLock<Mutex<Ingest>> = OnceLock::new();
fn ingest() -> std::sync::MutexGuard<'static, Ingest> {
    INGEST
        .get_or_init(|| Mutex::new(Ingest::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn launch_clock_parts(state: &AppState) -> (LaunchClockMsg, Option<i64>) {
    let presented = state.launch_clock_presentation_snapshot();
    let t0 = crate::telemetry_task::launch_clock_t0_ms(&state.launch_clock_snapshot());
    (presented, t0)
}

/// Free DB queue slots this ingest must leave for the station's telemetry.
fn db_reserve(state: &AppState) -> usize {
    state.db_queue_tx.max_capacity() / 2
}

fn telemetry_write(
    t_ms: i64,
    data_type: &str,
    sender: &str,
    values: &[Option<f32>],
) -> DbQueueItem {
    DbQueueItem::Write(DbWrite::Telemetry {
        timestamp_ms: t_ms,
        source_timestamp_ms: Some(t_ms),
        data_type: data_type.into(),
        sender_id: sender.into(),
        values_json: crate::over_range::marked_values_json(values),
        payload_json: "[]".into(),
    })
}

/// Publish a display row (live view and reconnect cache), never awaiting.
fn publish(state: &AppState, row: TelemetryRow) {
    state.cache_recent_telemetry(row.clone());
    let _ = state.ws_tx.send(row);
}

/// A selected-source tank pressure row (display, and recorded when the
/// queue has room above the reserve).
fn publish_selected(state: &AppState, source: tank_source::Source, t_ms: i64, psi: f32) {
    let values = vec![Some(psi), Some(source.code())];
    if state.db_queue_tx.capacity() > db_reserve(state) {
        let _ = state.db_queue_tx.try_send(telemetry_write(
            t_ms,
            tank_source::SELECTED_DATA_TYPE,
            "GS",
            &values,
        ));
    }
    publish(
        state,
        TelemetryRow {
            timestamp_ms: t_ms,
            data_type: tank_source::SELECTED_DATA_TYPE.into(),
            sender_id: "GS".into(),
            values,
            over_range: 0,
            over_range_low: 0,
        },
    );
}

fn announce(state: &AppState, message: Option<String>) {
    if let Some(message) = message {
        log::info!("{message}");
        state.add_notification(message.clone());
        crate::web::persist_message_db_only(state, message);
    }
}

fn reply_json(status: StatusCode, reply: &Reply) -> Response {
    let mut response = (status, Json(reply)).into_response();
    if let Some(ms) = reply.retry_after_ms {
        let secs = ms.div_ceil(1000).max(1);
        if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
    }
    response
}

/// The outcome of one batch against the shared ingest state (no awaits).
pub(crate) fn handle_batch(state: &AppState, batch: Batch, now: i64) -> (StatusCode, Reply) {
    let (launch_clock, t0) = launch_clock_parts(state);
    let mut guard = ingest();
    let Ingest { stream, selector } = &mut *guard;
    if stream.stream_id != batch.stream_id {
        // A new stream (HTFP restart): its clock restarts the dedupe.
        *stream = Stream {
            stream_id: batch.stream_id.clone(),
            ..Stream::default()
        };
    }
    stream.last_batch_ms = Some(now);
    stream.tank_pressure_disabled = batch.tank_pressure_disabled;
    stream.kg50_absent = batch.kg50_absent;
    let clock = clock_ms();
    selector.observe_htfp(clock, batch.tank_pressure_disabled);
    let (choice, message) = selector.evaluate(clock, t0, tank_source::vb_trust(state));
    announce(state, message);
    let newest = batch.samples.iter().map(|s| s.utc_ms).max();
    let skew = newest.map(|t| now - t);
    stream.last_skew_ms = skew.or(stream.last_skew_ms);
    let mut reply = Reply {
        status: "ok",
        code: None,
        message: None,
        seq: batch.seq,
        counts: Counts::default(),
        last_accepted_utc_ms: stream.last_accepted_utc_ms,
        server_utc_ms: now,
        clock_skew_ms: skew,
        flags: Vec::new(),
        retry_after_ms: None,
        max_samples_per_batch: MAX_SAMPLES_PER_BATCH,
        launch_clock,
        t0_utc_ms: t0,
        tank_pressure_source: choice,
    };
    let refuse = |stream: &mut Stream,
                  mut reply: Reply,
                  status: StatusCode,
                  code: &'static str,
                  message: String,
                  retry: Option<u64>| {
        stream.refused += 1;
        reply.status = "error";
        reply.code = Some(code);
        reply.message = Some(message);
        reply.retry_after_ms = retry;
        (status, reply)
    };
    if crate::rrls::is_rrls() {
        return refuse(
            stream,
            reply,
            StatusCode::CONFLICT,
            "not_primary",
            "this station is an RRLS relay; stream to the primary GroundStation".into(),
            None,
        );
    }
    let flagged = match skew.map(skew_verdict) {
        Some(Err(message)) => {
            return refuse(
                stream,
                reply,
                StatusCode::CONFLICT,
                "clock_skew",
                message,
                None,
            );
        }
        Some(Ok(flagged)) => flagged,
        None => false,
    };
    if flagged {
        reply.flags.push("clock_skew");
    }
    if !stream.admit_rate(now, batch.samples.len()) {
        return refuse(
            stream,
            reply,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!(
                "over {MAX_BATCHES_PER_S} batches or {MAX_SAMPLES_PER_S} samples per second; resend this batch after retry_after_ms"
            ),
            Some(RETRY_AFTER_MS),
        );
    }
    let accepted = validate(&batch, stream.last_accepted_utc_ms);
    let needed = accepted.samples.len();
    if state.db_queue_tx.capacity() < needed + db_reserve(state) {
        return refuse(
            stream,
            reply,
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "the station recorder is busy; resend this batch after retry_after_ms (samples at or before last_accepted_utc_ms are dropped as duplicates)".into(),
            Some(RETRY_AFTER_MS),
        );
    }
    let mut recorded = 0usize;
    for (t, v, tank) in &accepted.samples {
        let values = [
            Some(v[0]),
            Some(v[1]).filter(|x| x.is_finite()),
            Some(v[2]),
            *tank,
        ];
        if state
            .db_queue_tx
            .try_send(telemetry_write(*t, DATA_TYPE, SOURCE, &values))
            .is_err()
        {
            break;
        }
        recorded += 1;
        stream.last_accepted_utc_ms = Some(*t);
    }
    let mut counts = accepted.counts;
    let partial = recorded < accepted.samples.len();
    counts.accepted = recorded;
    for (total, add) in [
        (&mut stream.totals.accepted, counts.accepted),
        (&mut stream.totals.duplicates, counts.duplicates),
        (&mut stream.totals.out_of_range, counts.out_of_range),
        (&mut stream.totals.tank_psi_missing, counts.tank_psi_missing),
        (&mut stream.totals.tank_psi_ignored, counts.tank_psi_ignored),
        (&mut stream.totals.kg50_missing, counts.kg50_missing),
    ] {
        *total += add;
    }
    stream.batches += 1;
    // The recorded tank readings feed the HTFP side of the source rule; the
    // reply carries the choice with them.
    selector.observe_htfp_tank(
        clock,
        accepted.samples[..recorded]
            .iter()
            .filter_map(|(t, _, tank)| tank.map(|psi| (*t, psi))),
    );
    let (choice, message) = selector.evaluate(clock, t0, tank_source::vb_trust(state));
    reply.tank_pressure_source = choice;
    let rows = stream.display_rows(&accepted.samples[..recorded]);
    let selected = selector.current() == tank_source::Source::Htfp;
    let mut selected_rows = Vec::new();
    for row in &rows {
        if selected
            && let Some(psi) = row.values.get(3).copied().flatten()
            && selector.selected_due(tank_source::Source::Htfp, row.timestamp_ms)
        {
            selected_rows.push((row.timestamp_ms, psi));
        }
    }
    drop(guard);
    announce(state, message);
    for row in rows {
        publish(state, row);
    }
    for (t, psi) in selected_rows {
        publish_selected(state, tank_source::Source::Htfp, t, psi);
    }
    reply.counts = counts;
    reply.last_accepted_utc_ms = ingest().stream.last_accepted_utc_ms;
    if reply.counts.out_of_range > 0 {
        reply.flags.push("out_of_range");
    }
    if reply.counts.kg50_missing > 0 {
        reply.flags.push("kg50_missing");
    }
    if reply.counts.tank_psi_missing > 0 {
        reply.flags.push("tank_psi_missing");
    }
    if partial {
        reply.status = "partial";
        reply.code = Some("busy");
        reply.message = Some(
            "the station recorder filled; resend the samples after last_accepted_utc_ms".into(),
        );
        reply.retry_after_ms = Some(RETRY_AFTER_MS);
        return (StatusCode::SERVICE_UNAVAILABLE, reply);
    }
    (StatusCode::OK, reply)
}

/// GS network time: the clock HTFP syncs to and stamps samples with.
fn now_ms() -> i64 {
    crate::telemetry_task::displayed_network_utc_ms()
}
/// The launch clock's own time base, for the tank source selector.
fn clock_ms() -> i64 {
    crate::telemetry_task::procedure_clock::timestamp_ms()
}

async fn post_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData).await
    {
        return response;
    }
    let batch: Batch = match serde_json::from_slice(&body) {
        Ok(batch) => batch,
        Err(err) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_json", err.to_string());
        }
    };
    if let Err((status, code, message)) = check_batch(&batch) {
        return error_response(status, code, message);
    }
    let (status, reply) = handle_batch(&state, batch, now_ms());
    reply_json(status, &reply)
}

fn error_response(status: StatusCode, code: &'static str, message: String) -> Response {
    (
        status,
        Json(serde_json::json!({"status": "error", "code": code, "message": message})),
    )
        .into_response()
}

#[derive(Serialize)]
pub struct Status {
    pub source: &'static str,
    pub connected: bool,
    pub stream_id: Option<String>,
    pub last_batch_age_ms: Option<i64>,
    pub last_accepted_utc_ms: Option<i64>,
    pub clock_skew_ms: Option<i64>,
    pub tank_pressure_disabled: bool,
    pub kg50_absent: bool,
    pub batches: u64,
    pub refused: u64,
    pub totals: Counts,
    pub tank_pressure_source: tank_source::Choice,
}

pub(crate) fn status(state: &AppState, now: i64) -> Status {
    let (_, t0) = launch_clock_parts(state);
    let mut guard = ingest();
    let (choice, message) = guard
        .selector
        .evaluate(clock_ms(), t0, tank_source::vb_trust(state));
    let s = &guard.stream;
    let status = Status {
        source: SOURCE,
        connected: s.last_batch_ms.is_some_and(|t| now - t <= CONNECTED_MS),
        stream_id: (!s.stream_id.is_empty()).then(|| s.stream_id.clone()),
        last_batch_age_ms: s.last_batch_ms.map(|t| now - t),
        last_accepted_utc_ms: s.last_accepted_utc_ms,
        clock_skew_ms: s.last_skew_ms,
        tank_pressure_disabled: s.tank_pressure_disabled,
        kg50_absent: s.kg50_absent,
        batches: s.batches,
        refused: s.refused,
        totals: s.totals.clone(),
        tank_pressure_source: choice,
    };
    drop(guard);
    announce(state, message);
    status
}

async fn get_status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    // A viewer, or the streaming client itself (an upload token holds only
    // upload_board_data).
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
        && crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData)
            .await
            .is_err()
    {
        return response;
    }
    Json(status(&state, now_ms())).into_response()
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        ROUTE,
        routing::get(get_status)
            .post(post_batch)
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
    )
}

/// Feeds the Valve Board tank PT into the source selector and keeps the
/// selected-source trace and the per-fire choice current while HTFP is quiet.
/// It only reads the live broadcast (lagging drops its own copies, never the
/// station's) and takes no lock the safety path holds.
pub(crate) async fn service(
    state: Arc<AppState>,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
) {
    let mut rows = state.ws_tx.subscribe();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let valve_board = crate::types::Board::ValveBoard.sender_id();
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => break,
            _ = tick.tick() => {
                let (_, t0) = launch_clock_parts(&state);
                let message = ingest()
                    .selector
                    .evaluate(clock_ms(), t0, tank_source::vb_trust(&state))
                    .1;
                announce(&state, message);
            }
            row = rows.recv() => match row {
                Ok(row) if row.sender_id == valve_board
                    && crate::telemetry_schema::canonical_type_name(&row.data_type)
                        == crate::telemetry_schema::OX_TANK_PRESSURE =>
                {
                    let psi = row.values.first().copied().flatten();
                    let now = clock_ms();
                    let emit = {
                        let mut guard = ingest();
                        guard.selector.observe_valve_board(now, psi);
                        let selected = guard.selector.current() == tank_source::Source::ValveBoard;
                        selected
                            && psi.is_some()
                            && guard.selector.selected_due(tank_source::Source::ValveBoard, row.timestamp_ms)
                    };
                    if emit && let Some(psi) = psi {
                        publish_selected(&state, tank_source::Source::ValveBoard, row.timestamp_ms, psi);
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *ingest() = Ingest::default();
}

#[cfg(test)]
pub(crate) mod tests;
