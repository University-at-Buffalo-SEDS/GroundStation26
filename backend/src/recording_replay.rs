//! Bounded, read-only replay windows from a selected recording. Never live caches.
use crate::{auth::Permission, recording_export, state::AppState};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use std::sync::Arc;
pub(crate) mod context;
#[cfg(test)]
mod replay_modes_tests;
pub(crate) mod sources;
const PAGE: i64 = 512;
const MAX_WINDOW_MS: i64 = 30_000;

#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub upper_id: i64,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
}
#[derive(Debug, Deserialize)]
pub struct Window {
    pub upper_id: i64,
    pub after_id: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub types: String,
}
impl Window {
    fn types(&self) -> anyhow::Result<Vec<String>> {
        anyhow::ensure!(
            self.upper_id >= 0 && self.after_id >= 0 && self.after_id <= self.upper_id,
            "invalid replay cursor"
        );
        anyhow::ensure!(
            self.start_ms >= 0
                && self.end_ms >= self.start_ms
                && self
                    .end_ms
                    .checked_sub(self.start_ms)
                    .is_some_and(|n| n <= MAX_WINDOW_MS),
            "replay window must be at most30 seconds"
        );
        anyhow::ensure!(self.types.len() <= 8192, "replay type filter too large");
        let types: Vec<String> = serde_json::from_str(&self.types)?;
        anyhow::ensure!(
            !types.is_empty()
                && types.len() <= 32
                && types.iter().all(|v| !v.is_empty() && v.len() <= 128),
            "invalid replay type filter"
        );
        // Recordings made before the ox tank PT rename carry its legacy name.
        Ok(crate::telemetry_schema::expand_type_filter(&types))
    }
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Sample {
    pub id: i64,
    pub timestamp_ms: i64,
    pub source_timestamp_ms: Option<i64>,
    pub sender_id: String,
    pub data_type: String,
    pub values: Vec<Option<f32>>,
    pub phase: Option<String>,
    /// Bounded recording-local metadata; exact counters remain decimal strings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until_ms: Option<i64>,
    /// Version-aware decoding of a packed status row (DAQ_INPUT_HEALTH v1/v2/v3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoded: Option<serde_json::Value>,
    /// ADC over-range bits of `values` (null there), as on a live
    /// TelemetryRow; omitted when 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub over_range: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub over_range_low: u32,
}
fn is_zero(value: &u32) -> bool {
    *value == 0
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Page {
    pub upper_id: i64,
    pub next_id: i64,
    pub has_more: bool,
    pub rows: Vec<Sample>,
    pub seeds: Vec<Sample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_streams: Option<serde_json::Value>,
}
async fn open(state: &AppState, id: &str) -> Result<SqlitePool, StatusCode> {
    sources::open(state, id).await
}
/// The u32 words of a packet payload saved as a JSON byte array.
pub(crate) fn payload_words(payload: &str) -> Option<Vec<u32>> {
    let bytes: Vec<u8> = serde_json::from_str(payload).ok()?;
    (bytes.len() % 4 == 0 && !bytes.is_empty()).then(|| {
        bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    })
}
/// DAQ_INPUT_HEALTH decoded with the station's decoder, which reads both the
/// version-1 (10 word), version-2 (18 word) and version-3 (28 word) layouts.
fn decode_input_health(payload: &str) -> Option<serde_json::Value> {
    let words = payload_words(payload)?;
    let report = crate::daq_input_health::Report::decode(&words)?;
    let mut value = serde_json::json!({
        "version": words[0] & 0xFF,
        "active": report.active, "latched": report.latched, "episodes": report.episodes,
        "vmain_mv": report.vmain_mv, "vmain_min_mv": report.vmain_min_mv,
        "chamber_mv": report.chamber_mv, "chamber_min_mv": report.chamber_min_mv,
        "faults": crate::daq_input_health::FAULTS.iter().filter(|f| report.active & f.bit() != 0).map(|f| f.label()).collect::<Vec<_>>(),
    });
    if let Some(v2) = &report.v2 {
        value["noise"] = serde_json::to_value(v2.noise).unwrap_or_default();
        value["excitation_mv"] = serde_json::to_value(v2.excitation_mv).unwrap_or_default();
        value["frames_skipped"] = v2.frames_skipped.into();
        value["scans_restarted"] = v2.scans_restarted.into();
    }
    if let Some(v3) = &report.v3 {
        let names = |bits: u16| -> Vec<&str> {
            (0..crate::daq_input_health::ADC_CHANNELS)
                .filter(|i| bits & (1 << i) != 0)
                .map(|i| crate::daq_input_health::ADC_CHANNEL_NAMES[i].1)
                .collect()
        };
        value["over_range_now"] = serde_json::json!(names(v3.over_now));
        value["over_range_latched"] = serde_json::json!(names(v3.over_latched));
        value["over_range_low"] = serde_json::json!(names(v3.over_low & v3.over_now));
        value["over_range_counts"] = serde_json::json!(v3.over_counts);
        value["vdda_mv"] = serde_json::to_value(v3.vdda_mv).unwrap_or_default();
        value["vdda_max_mv"] = serde_json::to_value(v3.vdda_max_mv).unwrap_or_default();
        value["mcp_vref_mv"] = v3.mcp_vref_mv.into();
        value["mcp_vref_source"] = v3.mcp_vref_source.key().into();
    }
    Some(value)
}
async fn snapshot_from(db: &SqlitePool) -> anyhow::Result<Snapshot> {
    let row=sqlx::query("SELECT COALESCE(MAX(id),0) AS upper_id, MIN(timestamp_ms) AS start_ms, MAX(timestamp_ms) AS end_ms FROM telemetry").fetch_one(db).await?;
    Ok(Snapshot {
        upper_id: row.try_get("upper_id")?,
        start_ms: row.try_get("start_ms")?,
        end_ms: row.try_get("end_ms")?,
    })
}
async fn diagnostic_payload_expression(db: &SqlitePool) -> anyhow::Result<bool> {
    let columns = sqlx::query("PRAGMA table_info(telemetry)")
        .fetch_all(db)
        .await?;
    let present = columns
        .iter()
        .any(|r| r.try_get::<String, _>("name").ok().as_deref() == Some("payload_json"));
    Ok(present)
}
async fn page_from(db: &SqlitePool, window: &Window) -> anyhow::Result<Page> {
    let types = window.types()?;
    let volts_from_id = crate::telemetry_db::loadcell_volts_from_id(db).await;
    let diagnostic_payload = diagnostic_payload_expression(db).await?;
    let rows=sqlx::query(if diagnostic_payload { "SELECT id,timestamp_ms,source_timestamp_ms,substr(COALESCE(sender_id,''),1,257) AS sender_id,data_type,substr(COALESCE(values_json,'[]'),1,32769) AS values_json, CASE WHEN substr(data_type,1,4)='REC_' OR data_type IN ('BOARD_HEALTH','DAQ_SD_HEALTH','DAQ_LAUNCH_LOG_STATUS') THEN substr(payload_json,1,16385) ELSE NULL END AS recorded_diagnostic_payload, CASE WHEN data_type IN ('KG50','DAQ_INPUT_HEALTH') THEN substr(payload_json,1,512) END AS loadcell_payload FROM telemetry WHERE id > ? AND id <= ? AND timestamp_ms >= ? AND timestamp_ms <= ? AND data_type IN (SELECT value FROM json_each(?)) ORDER BY id LIMIT ?" } else { "SELECT id,timestamp_ms,source_timestamp_ms,substr(COALESCE(sender_id,''),1,257) AS sender_id,data_type,substr(COALESCE(values_json,'[]'),1,32769) AS values_json, NULL AS recorded_diagnostic_payload, NULL AS loadcell_payload FROM telemetry WHERE id > ? AND id <= ? AND timestamp_ms >= ? AND timestamp_ms <= ? AND data_type IN (SELECT value FROM json_each(?)) ORDER BY id LIMIT ?" })
        .bind(window.after_id).bind(window.upper_id).bind(window.start_ms).bind(window.end_ms).bind(serde_json::to_string(&types)?).bind(PAGE+1).fetch_all(db).await?;
    let has_more = rows.len() > PAGE as usize;
    let mut samples = Vec::new();
    let mut next_id = window.after_id;
    for row in rows.into_iter().take(PAGE as usize) {
        let sample = decode(row, volts_from_id)?;
        next_id = sample.id;
        samples.push(sample);
    }
    let mut seeds = Vec::new();
    if window.after_id == 0 {
        let rows = sqlx::query(if diagnostic_payload { "SELECT id,timestamp_ms,source_timestamp_ms,substr(COALESCE(sender_id,''),1,257) AS sender_id,data_type,substr(COALESCE(values_json,'[]'),1,32769) AS values_json, CASE WHEN substr(data_type,1,4)='REC_' OR data_type IN ('BOARD_HEALTH','DAQ_SD_HEALTH','DAQ_LAUNCH_LOG_STATUS') THEN substr(payload_json,1,16385) ELSE NULL END AS recorded_diagnostic_payload, CASE WHEN data_type IN ('KG50','DAQ_INPUT_HEALTH') THEN substr(payload_json,1,512) END AS loadcell_payload FROM (SELECT *,ROW_NUMBER() OVER(PARTITION BY data_type,sender_id ORDER BY timestamp_ms DESC,id DESC) AS rank FROM telemetry WHERE id <= ? AND timestamp_ms < ? AND data_type IN (SELECT value FROM json_each(?))) WHERE rank=1 LIMIT 257" } else { "SELECT id,timestamp_ms,source_timestamp_ms,substr(COALESCE(sender_id,''),1,257) AS sender_id,data_type,substr(COALESCE(values_json,'[]'),1,32769) AS values_json, NULL AS recorded_diagnostic_payload, NULL AS loadcell_payload FROM (SELECT *,ROW_NUMBER() OVER(PARTITION BY data_type,sender_id ORDER BY timestamp_ms DESC,id DESC) AS rank FROM telemetry WHERE id <= ? AND timestamp_ms < ? AND data_type IN (SELECT value FROM json_each(?))) WHERE rank=1 LIMIT 257" })
            .bind(window.upper_id).bind(window.start_ms).bind(serde_json::to_string(&types)?).fetch_all(db).await?;
        anyhow::ensure!(rows.len() <= 256, "too many replay source series");
        for row in rows {
            seeds.push(decode(row, volts_from_id)?);
        }
    }

    apply_sd_validity(db, &mut samples).await?;
    apply_sd_validity(db, &mut seeds).await?;
    apply_over_range(db, &mut samples).await?;
    apply_over_range(db, &mut seeds).await?;
    Ok(Page {
        upper_id: window.upper_id,
        next_id,
        has_more,
        diagnostic_streams: samples
            .iter()
            .chain(seeds.iter())
            .any(|s| s.diagnostic.is_some())
            .then(crate::telemetry_task::recording_diagnostics::descriptors),
        rows: samples,
        seeds,
    })
}
#[cfg(test)]
pub(crate) async fn test_page_from(db: &SqlitePool, window: &Window) -> anyhow::Result<Page> {
    page_from(db, window).await
}
/// Load-cell inputs are served in ADC-pin volts; rows recorded before
/// `volts_from_id` carried the DAQ legacy raw scale and are converted.
fn decode(row: sqlx::sqlite::SqliteRow, volts_from_id: i64) -> anyhow::Result<Sample> {
    let raw: String = row.try_get("values_json")?;
    let sender: String = row.try_get("sender_id")?;
    let data_type: String = row.try_get("data_type")?;
    let data_type = crate::telemetry_schema::canonical_type_name(&data_type).to_string();
    anyhow::ensure!(
        raw.len() <= 32768 && sender.len() <= 256,
        "oversized recorded replay sample"
    );
    let mut values: Vec<Option<f32>> = serde_json::from_str(&raw)?;
    let id: i64 = row.try_get("id")?;
    let payload: Option<String> = row.try_get("loadcell_payload").unwrap_or(None);
    if id < volts_from_id {
        crate::loadcell::legacy_loadcell_row_to_volts(&data_type, payload.as_deref(), &mut values);
    }
    let decoded = (data_type == "DAQ_INPUT_HEALTH")
        .then(|| payload.as_deref().and_then(decode_input_health))
        .flatten();
    anyhow::ensure!(
        values.len() <= 1024 && values.iter().flatten().all(|v| v.is_finite()),
        "invalid recorded replay values"
    );
    let diagnostic_raw: Option<String> = row.try_get("recorded_diagnostic_payload").unwrap_or(None);
    let diagnostic = diagnostic_raw
        .map(|raw| -> anyhow::Result<serde_json::Value> {
            anyhow::ensure!(
                raw.len() <= 16384,
                "oversized recorded diagnostic payload; no truncation accepted"
            );
            Ok(serde_json::from_str(&raw)?)
        })
        .transpose()?;
    let phase = if data_type == "FLIGHT_STATE" && crate::types::canonical_sender_id(&sender) == "FC"
    {
        values
            .first()
            .copied()
            .flatten()
            .filter(|v| *v >= 0. && *v <= 255. && v.fract() == 0.)
            .and_then(|v| crate::types::u8_to_flight_state(v as u8))
            .map(|v| format!("{v:?}"))
    } else {
        None
    };
    Ok(Sample {
        id,
        timestamp_ms: row.try_get("timestamp_ms")?,
        source_timestamp_ms: row.try_get("source_timestamp_ms")?,
        sender_id: sender,
        data_type,
        values,
        phase,
        diagnostic,
        valid_until_ms: None,
        decoded,
        over_range: 0,
        over_range_low: 0,
    })
}

/// The recorded over-range masks (telemetry.over_range; absent in
/// recordings made before over-range support).
async fn apply_over_range(db: &SqlitePool, samples: &mut [Sample]) -> anyhow::Result<()> {
    if samples.is_empty() || !crate::over_range::table_has_column(db, "telemetry").await {
        return Ok(());
    }
    for chunk in samples.chunks_mut(512) {
        let ids = serde_json::to_string(&chunk.iter().map(|s| s.id).collect::<Vec<_>>())?;
        let masks = sqlx::query_as::<_, (i64, i64)>(
            "SELECT id,over_range FROM telemetry WHERE id IN (SELECT value FROM json_each(?)) AND over_range IS NOT NULL",
        )
        .bind(ids)
        .fetch_all(db)
        .await?;
        for (id, packed) in masks {
            let (mask, low) = crate::over_range::unpack(Some(packed));
            for sample in chunk.iter_mut().filter(|s| s.id == id) {
                sample.over_range = mask;
                sample.over_range_low = low;
            }
        }
    }
    Ok(())
}

async fn apply_sd_validity(db: &SqlitePool, samples: &mut [Sample]) -> anyhow::Result<()> {
    let exists = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE name='sd_coverage_segments'",
    )
    .fetch_one(db)
    .await?;
    if exists == 0 {
        return Ok(());
    }
    for chunk in samples.chunks_mut(512) {
        let ids = serde_json::to_string(&chunk.iter().map(|s| s.id).collect::<Vec<_>>())?;
        let bounds=sqlx::query_as::<_,(i64,i64)>("SELECT r.id,c.end_ms FROM main.sd_replay_telemetry r JOIN sd_coverage_segments c ON c.id=json_extract(r.provenance_json,'$.coverage_segment_id') WHERE r.id IN(SELECT value FROM json_each(?))").bind(ids).fetch_all(db).await?;
        for sample in chunk {
            sample.valid_until_ms = bounds
                .iter()
                .find(|(id, _)| *id == sample.id)
                .map(|(_, end)| *end);
        }
    }
    Ok(())
}

fn json<T: Serialize>(value: T) -> Response {
    let mut response = Json(value).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}
/// A finite, frozen saved-data export. Config is attached by the client from
/// the same station; no live cache, authentication material or hardware actions.
#[cfg(test)]
pub(crate) async fn test_export_from(db: &SqlitePool) -> anyhow::Result<serde_json::Value> {
    export_from(db).await
}

async fn export_from(db: &SqlitePool) -> anyhow::Result<serde_json::Value> {
    let snapshot = snapshot_from(db).await?;
    let diagnostic_payload = diagnostic_payload_expression(db).await?;
    let volts_from_id = crate::telemetry_db::loadcell_volts_from_id(db).await;
    let mut samples = Vec::new();
    let mut bytes = 0usize;
    let mut after = 0i64;
    loop {
        let rows = sqlx::query(if diagnostic_payload { "SELECT id,timestamp_ms,source_timestamp_ms,substr(COALESCE(sender_id,''),1,257) AS sender_id,data_type,substr(COALESCE(values_json,'[]'),1,32769) AS values_json, CASE WHEN substr(data_type,1,4)='REC_' OR data_type IN ('BOARD_HEALTH','DAQ_SD_HEALTH','DAQ_LAUNCH_LOG_STATUS') THEN substr(payload_json,1,16385) ELSE NULL END AS recorded_diagnostic_payload, CASE WHEN data_type IN ('KG50','DAQ_INPUT_HEALTH') THEN substr(payload_json,1,512) END AS loadcell_payload FROM telemetry WHERE id>? AND id<=? ORDER BY id LIMIT 512" } else { "SELECT id,timestamp_ms,source_timestamp_ms,substr(COALESCE(sender_id,''),1,257) AS sender_id,data_type,substr(COALESCE(values_json,'[]'),1,32769) AS values_json, NULL AS recorded_diagnostic_payload, NULL AS loadcell_payload FROM telemetry WHERE id>? AND id<=? ORDER BY id LIMIT 512" })
            .bind(after).bind(snapshot.upper_id).fetch_all(db).await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let sample = decode(row, volts_from_id)?;
            anyhow::ensure!(
                samples.len() < 200_000,
                "Replay exceeds 200,000 rows; select a smaller recording. No rows were truncated."
            );
            bytes = bytes.saturating_add(serde_json::to_vec(&sample)?.len());
            anyhow::ensure!(
                bytes <= 64 * 1024 * 1024,
                "Replay exceeds 64 MiB; select a smaller recording."
            );
            after = sample.id;
            samples.push(sample);
        }
    }
    apply_sd_validity(db, &mut samples).await?;
    let sd_provenance =
        crate::recording_sd::bundle_provenance(db, (64 * 1024 * 1024usize).saturating_sub(bytes))
            .await?;
    let mut value = serde_json::json!({"sd_provenance":sd_provenance,"format":"seds-replay","version":1,"loadcell_units":"adc_volts","snapshot":snapshot,
        "samples":samples,"recording_diagnostics_schema":crate::telemetry_task::recording_diagnostics::descriptors(),"schema":serde_json::from_str::<serde_json::Value>(include_str!("../config/telemetry_config.json"))?});
    if let Some(config) = value["sd_provenance"]["imports"][0]["manifest"]["config"]
        .as_object()
        .cloned()
    {
        for field in ["schema", "view_config", "layout", "valve_mappings"] {
            if let Some(saved) = config.get(field) {
                value[field] = saved.clone();
            }
        }
        // A layout saved before the barometer label fix names the values in the old order.
        if crate::layout::relabel_legacy_barometer(&mut value["layout"]) {
            value["layout_relabelled"] = true.into();
        }
        // A layout or view saved before the ox tank PT rename names its legacy type.
        for field in ["layout", "view_config"] {
            crate::layout::canonicalize_legacy_type_names(&mut value[field]);
        }
        value["configuration_provenance"]="Imported capture configuration; all source-specific snapshots retained in sd_provenance.imports".into();
    }
    Ok(value)
}

pub async fn export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let db = match open(&state, &id).await {
        Ok(db) => db,
        Err(code) => return code.into_response(),
    };
    match export_from(&db).await {
        Ok(mut value) => {
            if let Some(source) = sources::Source::parse(&id)
                && let Ok(ctx) =
                    context::context_from(&recording_export::directory(&state), &id, &source, &db)
                        .await
            {
                value["replay_context"] = serde_json::to_value(ctx).unwrap_or_default();
            }
            value["recording"] = id.into();
            if serde_json::to_vec(&value).map_or(true, |bytes| bytes.len() > 64 * 1024 * 1024) {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Replay including SD provenance exceeds 64 MiB; select a smaller recording",
                )
                    .into_response();
            }
            json(value)
        }
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    }
}

pub async fn snapshot(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let db = match open(&state, &id).await {
        Ok(db) => db,
        Err(code) => return code.into_response(),
    };
    match snapshot_from(&db).await {
        Ok(value) => json(value),
        Err(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Recording has no readable telemetry table",
        )
            .into_response(),
    }
}
pub async fn window(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(window): Query<Window>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    if let Err(e) = window.types() {
        return (StatusCode::BAD_REQUEST, e.to_string()).into_response();
    }
    let db = match open(&state, &id).await {
        Ok(db) => db,
        Err(code) => return code.into_response(),
    };
    match page_from(&db, &window).await {
        Ok(value) => json(value),
        Err(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Recording contains unreadable replay samples",
        )
            .into_response(),
    }
}
const MAX_TRAJECTORY_POINTS: usize = 8192;
const MAX_TRAJECTORY_ROWS: i64 = 2_000_000;
const TRAJECTORY_GAP_MS: i64 = 5_000;

#[derive(Debug, Deserialize)]
pub struct TrajectoryQuery {
    pub upper_id: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrajectoryPoint {
    pub timestamp_ms: i64,
    pub latitude: f64,
    pub longitude: f64,
    pub altitude_m: f64,
    pub break_before: bool,
    /// Flight phase at this point (crate::flight_phases); absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<crate::flight_phases::Phase>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Trajectory {
    pub upper_id: i64,
    pub source_sender_id: Option<String>,
    pub points: Vec<TrajectoryPoint>,
    pub truncated: bool,
    pub sampled: bool,
    /// Phase segments and events from the recorded flight states (crate::flight_phases).
    #[serde(default, skip_deserializing)]
    pub phases: Vec<crate::flight_phases::PhaseSegment>,
    #[serde(default, skip_deserializing)]
    pub events: Vec<crate::flight_phases::PhaseEvent>,
}
#[derive(Clone)]
struct SegmentPoint {
    point: TrajectoryPoint,
    segment: u64,
}
#[derive(Default)]
struct TrajectorySampler {
    points: Vec<SegmentPoint>,
    segment: u64,
    previous_ms: Option<i64>,
    invalid_since_previous: bool,
    sampled: bool,
    truncated: bool,
}
impl TrajectorySampler {
    fn push(&mut self, timestamp_ms: i64, raw: &str) {
        let Some(mut point) = saved_gps_point(timestamp_ms, raw) else {
            self.invalid_since_previous = true;
            return;
        };
        point.break_before = self.previous_ms.is_none_or(|previous| {
            self.invalid_since_previous || timestamp_ms.saturating_sub(previous) > TRAJECTORY_GAP_MS
        });
        if point.break_before {
            self.segment = self.segment.saturating_add(1);
        }
        self.previous_ms = Some(timestamp_ms);
        self.invalid_since_previous = false;
        self.points.push(SegmentPoint {
            point,
            segment: self.segment,
        });
        if self.points.len() > MAX_TRAJECTORY_POINTS * 2 {
            self.compact(MAX_TRAJECTORY_POINTS);
        }
    }
    fn compact(&mut self, budget: usize) {
        use std::collections::BTreeSet;
        let len = self.points.len();
        if len <= budget {
            return;
        }
        self.sampled = true;
        let min = (0..len)
            .min_by(|&a, &b| {
                self.points[a]
                    .point
                    .altitude_m
                    .total_cmp(&self.points[b].point.altitude_m)
            })
            .unwrap();
        let max = (0..len)
            .max_by(|&a, &b| {
                self.points[a]
                    .point
                    .altitude_m
                    .total_cmp(&self.points[b].point.altitude_m)
            })
            .unwrap();
        let required = BTreeSet::from([0, len - 1, min, max]);
        let mut boundaries = required.clone();
        for i in 1..len {
            if self.points[i].segment != self.points[i - 1].segment {
                boundaries.insert(i - 1);
                boundaries.insert(i);
            }
        }
        let mut chosen = if boundaries.len() <= budget {
            boundaries
        } else {
            // Too many real gaps to represent every boundary. Omit whole
            // portions explicitly rather than joining across a missing segment.
            self.truncated = true;
            required
        };
        let optional: Vec<_> = (0..len).filter(|i| !chosen.contains(i)).collect();
        let slots = budget.saturating_sub(chosen.len());
        for i in 0..slots {
            chosen.insert(optional[i * optional.len() / slots]);
        }
        let mut kept = Vec::with_capacity(chosen.len());
        for (i, mut value) in self.points.drain(..).enumerate() {
            if chosen.contains(&i) {
                value.point.break_before = kept
                    .last()
                    .is_none_or(|previous: &SegmentPoint| previous.segment != value.segment);
                kept.push(value);
            }
        }
        self.points = kept;
    }
}
fn saved_gps_point(timestamp_ms: i64, raw: &str) -> Option<TrajectoryPoint> {
    if timestamp_ms < 0 || raw.len() > 32768 {
        return None;
    }
    let values: Vec<Option<f64>> = serde_json::from_str(raw).ok()?;
    if values.len() > 1024 {
        return None;
    }
    let latitude = *values.first()?.as_ref()?;
    let longitude = *values.get(1)?.as_ref()?;
    let altitude_m = *values.get(2)?.as_ref()?;
    if !latitude.is_finite()
        || !(-90.0..=90.0).contains(&latitude)
        || !longitude.is_finite()
        || !(-180.0..=180.0).contains(&longitude)
        || !altitude_m.is_finite()
        || !(-20_000.0..=10_000_000.0).contains(&altitude_m)
    {
        return None;
    }
    Some(TrajectoryPoint {
        timestamp_ms,
        latitude,
        longitude,
        altitude_m,
        break_before: false,
        phase: None,
    })
}
/// The recording's flight-state reports up to the snapshot: the station's
/// and the FC's FLIGHT_STATE rows, the station's GS_FC_PHASE rows (the FC's
/// detailed phase) and the station's `flight_state` table.
async fn phase_reports(
    db: &SqlitePool,
    upper_id: i64,
) -> anyhow::Result<(Vec<(i64, u8)>, Option<i64>)> {
    let rows = sqlx::query_as::<_, (i64, Option<f64>)>("SELECT timestamp_ms, CASE WHEN json_valid(values_json) THEN CAST(json_extract(values_json,'$[0]') AS REAL) END FROM telemetry WHERE id <= ? AND data_type IN ('FLIGHT_STATE','GS_FC_PHASE') ORDER BY timestamp_ms, id LIMIT 200000")
        .bind(upper_id).fetch_all(db).await?;
    let end_ms: Option<i64> =
        sqlx::query_scalar("SELECT MAX(timestamp_ms) FROM telemetry WHERE id <= ?")
            .bind(upper_id)
            .fetch_one(db)
            .await?;
    let mut reports: Vec<(i64, u8)> = rows
        .into_iter()
        .filter_map(|(t, v)| {
            v.filter(|v| (0.0..=255.0).contains(v))
                .map(|v| (t, v as u8))
        })
        .collect();
    let has_table = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='flight_state'",
    )
    .fetch_one(db)
    .await?
        > 0;
    if has_table && let Some(end) = end_ms {
        let states = sqlx::query_as::<_, (i64, i64)>("SELECT timestamp_ms, f_state FROM flight_state WHERE timestamp_ms <= ? ORDER BY timestamp_ms LIMIT 100000")
            .bind(end).fetch_all(db).await?;
        reports.extend(
            states
                .into_iter()
                .filter_map(|(t, code)| u8::try_from(code).ok().map(|c| (t, c))),
        );
    }
    Ok((reports, end_ms))
}
async fn trajectory_from(db: &SqlitePool, upper_id: i64) -> anyhow::Result<Trajectory> {
    use futures::TryStreamExt;
    anyhow::ensure!(upper_id >= 0, "invalid replay snapshot");
    let mut radio = TrajectorySampler::default();
    let mut fc = TrajectorySampler::default();
    let mut rows = sqlx::query("SELECT timestamp_ms,sender_id,substr(COALESCE(values_json,'[]'),1,32769) AS values_json FROM telemetry WHERE id <= ? AND sender_id IN ('RF','FC') AND data_type IN ('GPS_DATA','GPS','ROCKET_GPS') ORDER BY timestamp_ms,id LIMIT ?")
        .bind(upper_id).bind(MAX_TRAJECTORY_ROWS + 1).fetch(db);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut count = 0;
    let mut truncated = false;
    loop {
        let row = match tokio::time::timeout_at(deadline, rows.try_next()).await {
            Ok(result) => match result? {
                Some(row) => row,
                None => break,
            },
            Err(_) => {
                truncated = true;
                break;
            }
        };
        count += 1;
        if count > MAX_TRAJECTORY_ROWS {
            truncated = true;
            break;
        }
        let sender: String = row.try_get("sender_id")?;
        let sampler = if sender == "RF" { &mut radio } else { &mut fc };
        sampler.push(
            row.try_get("timestamp_ms")?,
            &row.try_get::<String, _>("values_json")?,
        );
    }
    // Match antenna GPS's rocket source whitelist, preferring RF receiver fixes.
    // A single frozen source prevents mixing FC-relative and RF-MSL altitudes.
    let (mut selected, source) = if !radio.points.is_empty() {
        (radio, Some("RF"))
    } else if !fc.points.is_empty() {
        (fc, Some("FC"))
    } else {
        (radio, None)
    };
    selected.compact(MAX_TRAJECTORY_POINTS);
    let (reports, end_ms) = phase_reports(db, upper_id).await.unwrap_or_default();
    let mut segmentation = crate::flight_phases::segment(&reports, end_ms);
    let mut points: Vec<TrajectoryPoint> = selected
        .points
        .into_iter()
        .map(|value| value.point)
        .collect();
    for point in &mut points {
        point.phase = crate::flight_phases::phase_at(&segmentation.phases, point.timestamp_ms);
    }
    let track: Vec<(i64, f64, f64, f64)> = points
        .iter()
        .map(|p| (p.timestamp_ms, p.latitude, p.longitude, p.altitude_m))
        .collect();
    crate::flight_phases::place_events(&mut segmentation.events, &track);
    Ok(Trajectory {
        upper_id,
        source_sender_id: source.map(str::to_owned),
        points,
        truncated: truncated || selected.truncated,
        sampled: selected.sampled,
        phases: segmentation.phases,
        events: segmentation.events,
    })
}

pub async fn trajectory(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<TrajectoryQuery>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    if query.upper_id < 0 {
        return (StatusCode::BAD_REQUEST, "Invalid replay snapshot").into_response();
    }
    let db = match open(&state, &id).await {
        Ok(db) => db,
        Err(code) => return code.into_response(),
    };
    match snapshot_from(&db).await {
        Ok(snapshot) if query.upper_id <= snapshot.upper_id => {}
        Ok(_) => {
            return (StatusCode::BAD_REQUEST, "Replay snapshot exceeds recording").into_response();
        }
        Err(_) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "Recording has no readable telemetry table",
            )
                .into_response();
        }
    }
    match trajectory_from(&db, query.upper_id).await {
        Ok(value) => json(value),
        Err(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Recording contains unreadable trajectory data",
        )
            .into_response(),
    }
}

#[derive(Serialize)]
pub(crate) struct FlightSnapshot {
    pub(crate) upper_id: i64,
    pub(crate) start_ms: Option<i64>,
    pub(crate) end_ms: Option<i64>,
    flight_detected: bool,
}
async fn flight_snapshot_from(db: &SqlitePool) -> anyhow::Result<FlightSnapshot> {
    let snapshot = snapshot_from(db).await?;
    // Repeated phase samples are not repeated launches. Select the latest
    // actual saved transition into Ascent, with Launch as a pre-ascent fallback.
    let row=sqlx::query("WITH flight AS (SELECT id,timestamp_ms,CASE WHEN json_valid(values_json) THEN json_extract(values_json,'$[0]') END AS phase FROM telemetry WHERE id <= ? AND sender_id='FC' AND data_type='FLIGHT_STATE'), edges AS (SELECT *,LAG(phase) OVER(ORDER BY id) AS previous FROM flight) SELECT id,timestamp_ms FROM edges WHERE phase IN (7,8,16) AND (previous IS NULL OR previous != phase) ORDER BY id DESC LIMIT 1")
        .bind(snapshot.upper_id).fetch_optional(db).await?;
    let first_id = row
        .as_ref()
        .map(|row| row.try_get::<i64, _>("id"))
        .transpose()?;
    let start = row
        .map(|row| row.try_get::<i64, _>("timestamp_ms"))
        .transpose()?;
    let end = if let Some(start) = start {
        let prior: Option<i64> =
            sqlx::query_scalar("SELECT MAX(timestamp_ms) FROM telemetry WHERE id<?")
                .bind(first_id.unwrap())
                .fetch_one(db)
                .await?;
        anyhow::ensure!(
            prior.is_none_or(|time| time <= start),
            "Saved clock epochs overlap the selected flight"
        );
        let row=sqlx::query("SELECT MIN(timestamp_ms) AS landed FROM telemetry WHERE id<=? AND id>=? AND timestamp_ms>=? AND sender_id='FC' AND data_type='FLIGHT_STATE' AND CASE WHEN json_valid(values_json) THEN json_extract(values_json,'$[0]') IN (13,14) ELSE 0 END")
            .bind(snapshot.upper_id).bind(first_id.unwrap()).bind(start).fetch_one(db).await?;
        row.try_get::<Option<i64>, _>("landed")?
            .map(|end| end.saturating_add(5000).min(snapshot.end_ms.unwrap_or(end)))
            .or(snapshot.end_ms)
    } else {
        snapshot.end_ms
    };
    Ok(FlightSnapshot {
        upper_id: snapshot.upper_id,
        start_ms: start.or(snapshot.start_ms),
        end_ms: end,
        flight_detected: start.is_some(),
    })
}
pub async fn flight_snapshot(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let db = match open(&state, &id).await {
        Ok(db) => db,
        Err(code) => return code.into_response(),
    };
    match flight_snapshot_from(&db).await {
        Ok(value) => json(value),
        Err(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Recording contains unreadable flight bounds",
        )
            .into_response(),
    }
}

/// Internal read-only entry points. Media callers authorize a narrow selected
/// replay capability before invoking these; recording IDs still use the same
/// guarded directory lookup as the authenticated recording APIs.
pub(crate) async fn saved_flight_snapshot(
    state: &AppState,
    id: &str,
) -> anyhow::Result<FlightSnapshot> {
    let db = open(state, id)
        .await
        .map_err(|status| anyhow::anyhow!("Recording unavailable ({status})"))?;
    flight_snapshot_from(&db).await
}
pub(crate) async fn saved_snapshot(state: &AppState, id: &str) -> anyhow::Result<Snapshot> {
    let db = open(state, id)
        .await
        .map_err(|status| anyhow::anyhow!("Recording unavailable ({status})"))?;
    snapshot_from(&db).await
}
pub(crate) async fn saved_window(
    state: &AppState,
    id: &str,
    upper_id: i64,
    after_id: i64,
    start_ms: i64,
    end_ms: i64,
    types: Vec<String>,
) -> anyhow::Result<Page> {
    let window = Window {
        upper_id,
        after_id,
        start_ms,
        end_ms,
        types: serde_json::to_string(&types)?,
    };
    window.types()?;
    let db = open(state, id)
        .await
        .map_err(|status| anyhow::anyhow!("Recording unavailable ({status})"))?;
    page_from(&db, &window).await
}
pub(crate) async fn saved_trajectory(
    state: &AppState,
    id: &str,
    upper_id: i64,
) -> anyhow::Result<Trajectory> {
    let db = open(state, id)
        .await
        .map_err(|status| anyhow::anyhow!("Recording unavailable ({status})"))?;
    trajectory_from(&db, upper_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn offline_export_freezes_saved_rows_and_keeps_nulls_and_source_clocks() {
        let db = db().await;
        insert(&db, 1000, "VALVE_STATE", "[1,null,0]").await;
        insert(&db, 2000, "ROLL", "[4]").await;
        sqlx::query("UPDATE telemetry SET source_timestamp_ms=900 WHERE id=1")
            .execute(&db)
            .await
            .unwrap();
        let exported = export_from(&db).await.unwrap();
        assert_eq!(exported["format"], "seds-replay");
        assert_eq!(exported["samples"].as_array().unwrap().len(), 2);
        assert_eq!(
            exported["samples"][0]["values"],
            serde_json::json!([1.0, null, 0.0])
        );
        assert_eq!(exported["snapshot"]["upper_id"], 2);
        assert_eq!(exported["samples"][0]["source_timestamp_ms"], 900);
        assert!(exported["schema"].is_object());
        insert(&db, 3000, "ROLL", "[99]").await;
        assert_eq!(exported["samples"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn flight_selection_skips_fill_and_repeated_phase_samples_and_stops_after_landing() {
        let db = db().await;
        insert(&db, 1000, "ROLL", "[1]").await;
        insert(&db, 5000, "FLIGHT_STATE", "[7]").await;
        insert(&db, 6000, "FLIGHT_STATE", "[8]").await;
        insert(&db, 7000, "FLIGHT_STATE", "[8]").await;
        insert(&db, 10000, "FLIGHT_STATE", "[13]").await;
        insert(&db, 30000, "ROLL", "[99]").await;
        let bounds = flight_snapshot_from(&db).await.unwrap();
        assert!(bounds.flight_detected);
        assert_eq!(bounds.start_ms, Some(6000));
        assert_eq!(bounds.end_ms, Some(15000));
        insert(&db, 31000, "FLIGHT_STATE", "[7]").await;
        insert(&db, 32000, "FLIGHT_STATE", "[8]").await;
        let next = flight_snapshot_from(&db).await.unwrap();
        assert_eq!(next.start_ms, Some(32000));
        assert_eq!(next.end_ms, Some(32000));
        insert(&db, 1000, "FLIGHT_STATE", "[1]").await;
        insert(&db, 2000, "FLIGHT_STATE", "[8]").await;
        assert!(
            flight_snapshot_from(&db).await.is_err(),
            "overlappingwallclockepochs mustnotmixdifferentflights"
        );
    }
    /// The FC now reports InFlight (16) for Ascent..Reefing.
    #[tokio::test]
    async fn flight_selection_starts_at_the_network_in_flight_value() {
        let db = db().await;
        insert(&db, 1000, "ROLL", "[1]").await;
        insert(&db, 5000, "FLIGHT_STATE", "[7]").await;
        insert(&db, 6000, "FLIGHT_STATE", "[16]").await;
        insert(&db, 7000, "FLIGHT_STATE", "[16]").await;
        insert(&db, 10000, "FLIGHT_STATE", "[13]").await;
        let bounds = flight_snapshot_from(&db).await.unwrap();
        assert!(bounds.flight_detected);
        assert_eq!(bounds.start_ms, Some(6000));
    }
    #[tokio::test]
    async fn replay_http_routes_authorize_and_read_only_the_selected_recording() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let root = recording_export::tests::TestDirectory::new();
        let id = "groundstation_recording_1.db";
        let path = format!("/api/recordings/{id}/replay");
        let denied = recording_export::routes()
            .with_state(recording_export::tests::export_state(&root.0, false).await);
        let response = denied
            .clone()
            .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ));
        let response = denied
            .oneshot(
                Request::builder()
                    .uri(format!("{path}/export"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ));
        assert!(!root.0.join(id).exists());
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
            .await
            .unwrap();
        insert(&db, 1000, "ATTITUDE", "[1,2,3]").await;
        let app = recording_export::routes()
            .with_state(recording_export::tests::export_state(&root.0, true).await);
        let response = app
            .clone()
            .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let saved: Snapshot =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        insert(&db, 1000, "ATTITUDE", "[99,99,99]").await;
        let url = format!(
            "{path}/window?upper_id={}&after_id=0&start_ms=0&end_ms=2000&types=%5B%22ATTITUDE%22%5D",
            saved.upper_id
        );
        let response = app
            .clone()
            .oneshot(Request::builder().uri(url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page: Page =
            serde_json::from_slice(&to_bytes(response.into_body(), 32768).await.unwrap()).unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].values[0], Some(1.));
        let exported = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{path}/export"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(exported.status(), StatusCode::OK);
        assert_eq!(exported.headers()[header::CACHE_CONTROL], "no-store");
        let exported: serde_json::Value =
            serde_json::from_slice(&to_bytes(exported.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(exported["recording"], id);
        assert_eq!(exported["samples"].as_array().unwrap().len(), 2);
        assert!(exported["schema"].is_object());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/recordings/auth.json/replay")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        db.close().await;
    }
    async fn db() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::telemetry_db::ensure_telemetry_schema(&db)
            .await
            .unwrap();
        db
    }
    async fn insert(db: &SqlitePool, time: i64, kind: &str, value: &str) {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json) VALUES (?,?, 'FC',?,?)").bind(time).bind(time-10).bind(kind).bind(value).execute(db).await.unwrap();
    }
    fn query(upper: i64) -> Window {
        Window {
            upper_id: upper,
            after_id: 0,
            start_ms: 0,
            end_ms: 30000,
            types: "[\"ATTITUDE\"]".into(),
        }
    }
    #[tokio::test]
    async fn active_recording_append_cannot_enter_frozen_snapshot() {
        let db = db().await;
        insert(&db, 1000, "ATTITUDE", "[1,2,3]").await;
        let saved = snapshot_from(&db).await.unwrap();
        insert(&db, 1000, "ATTITUDE", "[9,9,9]").await;
        let page = page_from(&db, &query(saved.upper_id)).await.unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].values[0], Some(1.));
        assert!(!page.has_more);
    }
    #[tokio::test]
    async fn filtered_cursor_pages_preserve_saved_rows_across_clock_reversal() {
        let db = db().await;
        for n in 0..515 {
            insert(&db, 2000 - n, "ATTITUDE", "[1,null,3]").await;
            insert(&db, 2000 - n, "IGNORED", "[99]").await;
        }
        let saved = snapshot_from(&db).await.unwrap();
        let mut q = query(saved.upper_id);
        let first = page_from(&db, &q).await.unwrap();
        assert_eq!(first.rows.len(), 512);
        assert!(first.has_more);
        q.after_id = first.next_id;
        let last = page_from(&db, &q).await.unwrap();
        assert_eq!(last.rows.len(), 3);
        assert!(!last.has_more);
        assert!(last.rows[0].id > first.rows.last().unwrap().id);
        assert!(first.rows[0].timestamp_ms > last.rows[0].timestamp_ms);
        assert_eq!(last.rows[0].values[1], None);
    }
    /// A recording made before the ox tank PT rename keys its rows by
    /// FUEL_TANK_PRESSURE; replay serves them (rows, seeds and the full
    /// export) as OX_TANK_PRESSURE, also for a client that asks by either name.
    #[tokio::test]
    async fn legacy_fuel_tank_pressure_rows_replay_as_ox_tank_pressure() {
        let db = db().await;
        insert(&db, 500, "FUEL_TANK_PRESSURE", "[300.5]").await;
        insert(&db, 1000, "FUEL_TANK_PRESSURE", "[310.5]").await;
        insert(&db, 1500, "OX_TANK_PRESSURE", "[320.5]").await;
        let saved = snapshot_from(&db).await.unwrap();
        for requested in ["OX_TANK_PRESSURE", "FUEL_TANK_PRESSURE"] {
            let window = Window {
                start_ms: 800,
                types: format!("[\"{requested}\"]"),
                ..query(saved.upper_id)
            };
            let page = page_from(&db, &window).await.unwrap();
            assert_eq!(
                page.rows
                    .iter()
                    .map(|r| (r.data_type.as_str(), r.values[0]))
                    .collect::<Vec<_>>(),
                vec![
                    ("OX_TANK_PRESSURE", Some(310.5)),
                    ("OX_TANK_PRESSURE", Some(320.5))
                ],
                "{requested}"
            );
            assert_eq!(page.seeds.len(), 1, "{requested}");
            assert_eq!(page.seeds[0].data_type, "OX_TANK_PRESSURE");
            assert_eq!(page.seeds[0].values[0], Some(300.5));
        }
        let exported = export_from(&db).await.unwrap();
        let types: Vec<&str> = exported["samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["data_type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["OX_TANK_PRESSURE"; 3]);
    }

    #[test]
    fn invalid_or_unbounded_requests_are_rejected() {
        for q in [
            Window {
                upper_id: -1,
                ..query(1)
            },
            Window {
                after_id: 2,
                ..query(1)
            },
            Window {
                end_ms: 30001,
                ..query(1)
            },
            Window {
                types: "[]".into(),
                ..query(1)
            },
            Window {
                types: "not json".into(),
                ..query(1)
            },
        ] {
            assert!(q.types().is_err());
        }
    }
    #[tokio::test]
    async fn corrupt_values_fail_without_replacing_them_with_live_or_zero_data() {
        let db = db().await;
        insert(&db, 1000, "ATTITUDE", "[1e300]").await;
        assert!(page_from(&db, &query(1)).await.is_err());
    }
    #[tokio::test]
    async fn empty_recording_has_no_invented_time_or_pose() {
        let db = db().await;
        let saved = snapshot_from(&db).await.unwrap();
        assert_eq!(saved.upper_id, 0);
        assert!(saved.start_ms.is_none());
        assert!(page_from(&db, &query(0)).await.unwrap().rows.is_empty());
    }
    #[tokio::test]
    async fn window_seeds_last_saved_state_per_source_without_reading_new_live_rows() {
        let db = db().await;
        insert(&db, 1000, "ATTITUDE", "[1,2,3]").await;
        insert(&db, 2000, "ATTITUDE", "[4,5,6]").await;
        let saved = snapshot_from(&db).await.unwrap();
        insert(&db, 2500, "ATTITUDE", "[99,99,99]").await;
        let q = Window {
            start_ms: 3000,
            end_ms: 4000,
            ..query(saved.upper_id)
        };
        let page = page_from(&db, &q).await.unwrap();
        assert!(page.rows.is_empty());
        assert_eq!(page.seeds.len(), 1);
        assert_eq!(page.seeds[0].values[0], Some(4.));
        assert_eq!(page.seeds[0].timestamp_ms, 2000);
    }
    #[test]
    fn trajectory_compaction_preserves_extrema_ends_and_true_gaps() {
        let mut sampler = TrajectorySampler::default();
        for n in 0..40_000_i64 {
            let time = n * 10 + if n >= 20_000 { 10_000 } else { 0 };
            let altitude = match n {
                12_345 => 99_999,
                23_456 => -20_000,
                _ => 100,
            };
            sampler.push(time, &format!("[43,-78,{altitude}]"));
            assert!(sampler.points.len() <= MAX_TRAJECTORY_POINTS * 2);
        }
        sampler.compact(MAX_TRAJECTORY_POINTS);
        let points: Vec<_> = sampler.points.iter().map(|p| &p.point).collect();
        assert!(points.len() <= MAX_TRAJECTORY_POINTS);
        assert_eq!(points.first().unwrap().timestamp_ms, 0);
        assert_eq!(points.last().unwrap().timestamp_ms, 409_990);
        assert!(points.iter().any(|p| p.altitude_m == 99_999.0));
        assert!(points.iter().any(|p| p.altitude_m == -20_000.0));
        assert!(points.iter().any(|p| p.timestamp_ms == 199_990));
        assert!(
            points
                .iter()
                .any(|p| p.timestamp_ms == 210_000 && p.break_before)
        );
        assert_eq!(points.iter().filter(|p| p.break_before).count(), 2);
        assert!(sampler.sampled);
        assert!(!sampler.truncated);
    }
    #[test]
    fn trajectory_decimation_does_not_invent_time_gaps() {
        let mut sampler = TrajectorySampler::default();
        for n in 0..1000 {
            sampler.push(n * 1000, "[0,0,100]");
        }
        sampler.compact(32);
        assert_eq!(sampler.points.len(), 32);
        assert!(
            sampler
                .points
                .windows(2)
                .any(
                    |pair| pair[1].point.timestamp_ms - pair[0].point.timestamp_ms
                        > TRAJECTORY_GAP_MS
                )
        );
        assert!(sampler.points[0].point.break_before);
        assert!(sampler.points[1..].iter().all(|p| !p.point.break_before));
        assert!(!sampler.truncated);
    }
    #[test]
    fn invalid_gps_breaks_saved_path_without_substituting_zero() {
        let mut sampler = TrajectorySampler::default();
        sampler.push(0, "[43,-78,100]");
        sampler.push(1000, "[null,-78,100]");
        sampler.push(2000, "[43,-78,101]");
        assert_eq!(sampler.points.len(), 2);
        assert!(sampler.points[1].point.break_before);
        for raw in [
            "[91,0,0]",
            "[0,181,0]",
            "[0,0,1e300]",
            "[0,0,null]",
            "[0,0]",
            "[\"43\",0,0]",
            "not json",
        ] {
            assert!(saved_gps_point(0, raw).is_none(), "{raw}");
        }
        assert!(saved_gps_point(-1, "[0,0,0]").is_none());
        assert!(saved_gps_point(0, "[0,0,0]").is_some());
    }
    #[test]
    fn pathological_gap_counts_truncate_without_drawing_false_connections() {
        let mut sampler = TrajectorySampler::default();
        for n in 0..1000 {
            sampler.push(n * 10_000, "[43,-78,100]");
        }
        sampler.compact(32);
        assert!(sampler.truncated);
        assert_eq!(sampler.points.len(), 32);
        assert_eq!(sampler.points.first().unwrap().point.timestamp_ms, 0);
        assert_eq!(sampler.points.last().unwrap().point.timestamp_ms, 9_990_000);
        assert!(sampler.points.iter().all(|p| p.point.break_before));
    }
    #[tokio::test]
    async fn saved_trajectory_uses_one_rocket_source_and_frozen_ids_in_time_order() {
        let db = db().await;
        for (sender, time, values) in [
            ("FC", 1000, "[43,-78,10]"),
            ("RRLS", 1000, "[44,-79,9999]"),
            ("GS", 1000, "[45,-80,9999]"),
            ("GB", 1000, "[46,-81,9999]"),
            ("RF", 3000, "[43,-78,300]"),
            ("RF", 2000, "[43,-78,200]"),
        ] {
            sqlx::query("INSERT INTO telemetry(timestamp_ms,sender_id,data_type,values_json) VALUES(?,?,'GPS_DATA',?)")
                .bind(time).bind(sender).bind(values).execute(&db).await.unwrap();
        }
        let upper = snapshot_from(&db).await.unwrap().upper_id;
        sqlx::query("INSERT INTO telemetry(timestamp_ms,sender_id,data_type,values_json) VALUES(2000,'RF','GPS_DATA','[43,-78,999]')").execute(&db).await.unwrap();
        let trajectory = trajectory_from(&db, upper).await.unwrap();
        assert_eq!(trajectory.upper_id, upper);
        assert_eq!(trajectory.source_sender_id.as_deref(), Some("RF"));
        assert_eq!(trajectory.points.len(), 2);
        assert_eq!(trajectory.points[0].timestamp_ms, 2000);
        assert_eq!(trajectory.points[0].altitude_m, 200.0);
        assert_eq!(trajectory.points[1].altitude_m, 300.0);
        assert!(!trajectory.sampled && !trajectory.truncated);
        let fc = trajectory_from(&db, 1).await.unwrap();
        assert_eq!(fc.source_sender_id.as_deref(), Some("FC"));
        assert_eq!(fc.points[0].altitude_m, 10.0);
        let empty = trajectory_from(&db, 0).await.unwrap();
        assert!(empty.points.is_empty());
        assert!(empty.source_sender_id.is_none());
    }
    #[tokio::test]
    async fn trajectory_http_authorizes_and_validates_frozen_recording() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let root = recording_export::tests::TestDirectory::new();
        let id = "groundstation_recording_2.db";
        let url = format!("/api/recordings/{id}/replay/trajectory?upper_id=0");
        let denied = recording_export::routes()
            .with_state(recording_export::tests::export_state(&root.0, false).await);
        let response = denied
            .oneshot(Request::builder().uri(&url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ));
        assert!(!root.0.join(id).exists());
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
            .await
            .unwrap();
        let app = recording_export::routes()
            .with_state(recording_export::tests::export_state(&root.0, true).await);
        let response = app
            .clone()
            .oneshot(Request::builder().uri(&url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let value: Trajectory =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(value.upper_id, 0);
        assert!(value.points.is_empty() && value.source_sender_id.is_none());
        for url in [
            format!("/api/recordings/{id}/replay/trajectory?upper_id=1"),
            format!("/api/recordings/{id}/replay/trajectory?upper_id=-1"),
            "/api/recordings/auth.json/replay/trajectory?upper_id=0".to_owned(),
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(url).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        db.close().await;
    }
}

#[cfg(test)]
mod diagnostic_payload_tests {
    use super::*;
    include!("recording_diagnostics_replay_tests.rs");
}

#[cfg(test)]
mod loadcell_volts_replay_tests {
    use super::*;
    use crate::loadcell::{self, HistoryCalibration, LoadcellCalibrationFile};

    const FIXTURE: &str = include_str!("test-fixtures/loadcell-volts/fire-2026-11-17-loadcell.csv");
    const CALIBRATION_V1: &str =
        include_str!("test-fixtures/loadcell-volts/fire-2026-11-17-calibration-v1.json");

    /// Rail limits of the station before load cells were volts (legacy raw):
    /// KG1000 floor 0.0025, 2^23 codes on the raw scale, P6 +/-0.15 V.
    fn legacy_rail(cfg: &LoadcellCalibrationFile, sensor: &str, raw: f32) -> bool {
        let high = (8_388_608.0 * 2.2104 / 16_777_216.0 * 2.0 / 16.0) as f32;
        match (sensor, cfg.kg50_input) {
            ("KG1000", _) => raw <= 0.0025 || raw >= high,
            ("KG50", loadcell::Kg50Input::P6Differential) => raw.abs() >= 0.15,
            _ => raw.abs() >= high,
        }
    }

    async fn legacy_recording() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        // Recorded by the station before the change: no loadcell_units table.
        sqlx::query("CREATE TABLE telemetry (id INTEGER PRIMARY KEY, timestamp_ms INTEGER NOT NULL, source_timestamp_ms INTEGER, sender_id TEXT, data_type TEXT NOT NULL, values_json TEXT, payload_json TEXT)")
            .execute(&db).await.unwrap();
        for line in FIXTURE.lines().skip(1) {
            let cells: Vec<&str> = line.splitn(7, ',').collect();
            sqlx::query("INSERT INTO telemetry VALUES (?,?,?,?,?,?,?)")
                .bind(cells[0].parse::<i64>().unwrap())
                .bind(cells[1].parse::<i64>().unwrap())
                .bind(cells[2].parse::<i64>().unwrap())
                .bind(cells[3])
                .bind(cells[4])
                .bind(cells[5])
                .bind(cells[6].trim_matches('"'))
                .execute(&db)
                .await
                .unwrap();
        }
        db
    }

    /// The 2026-11-17 test-fire recording (KG1000 on AMP1 in legacy raw, KG50
    /// on P6 in volts) replays with the same kg after the calibration file is
    /// migrated, including the railed samples that carry no weight.
    #[tokio::test]
    async fn pre_volts_recording_replays_with_unchanged_kg() {
        crate::mode_suite!(TestFire);
        let db = legacy_recording().await;
        assert_eq!(
            crate::telemetry_db::loadcell_volts_from_id(&db).await,
            i64::MAX
        );
        let exported = export_from(&db).await.unwrap();
        let samples: Vec<Sample> = serde_json::from_value(exported["samples"].clone()).unwrap();
        let recorded: std::collections::BTreeMap<i64, f32> = FIXTURE
            .lines()
            .skip(1)
            .map(|line| line.splitn(7, ',').collect::<Vec<_>>())
            .filter(|cells| matches!(cells[4], "KG1000" | "KG50"))
            .map(|cells| {
                (
                    cells[0].parse().unwrap(),
                    cells[5].trim_matches(['[', ']']).parse().unwrap(),
                )
            })
            .collect();

        let old: LoadcellCalibrationFile = serde_json::from_str(CALIBRATION_V1).unwrap();
        assert_eq!(old.version, 1);
        let mut new = old.clone();
        loadcell::migrate_calibration(&mut new);
        assert_eq!(new.version, loadcell::CALIBRATION_VERSION);
        let mut replay = HistoryCalibration::new(
            new.clone(),
            &crate::fill_targets::FillTargetsConfig::default(),
            crate::types::FlightState::Startup,
        );
        let (mut weighed, mut railed, mut p6) = (0, 0, 0);
        for sample in samples
            .iter()
            .filter(|s| matches!(s.data_type.as_str(), "KG1000" | "KG50"))
        {
            let raw = recorded[&sample.id];
            let served = sample.values[0].unwrap();
            if sample.data_type == "KG1000" {
                assert_eq!(
                    served,
                    loadcell::legacy_raw_to_volts(raw),
                    "id {}",
                    sample.id
                );
            } else {
                assert_eq!(served, raw, "P6 KG50 was already volts (id {})", sample.id);
                p6 += 1;
            }
            let before = (!legacy_rail(&old, &sample.data_type, raw))
                .then(|| loadcell::calibrated_weight_kg(&old, &sample.data_type, raw))
                .flatten();
            let row = crate::types::TelemetryRow {
                timestamp_ms: sample.timestamp_ms,
                data_type: sample.data_type.clone(),
                sender_id: sample.sender_id.clone(),
                values: sample.values.clone(),
                over_range: 0,
                over_range_low: 0,
            };
            let after = replay.project(row)[1].values[0];
            match (before, after) {
                (Some(before), Some(after)) => {
                    assert!(
                        (before - after).abs() <= 2e-3 + before.abs() * 2e-6,
                        "id {}: {before} kg before, {after} kg after",
                        sample.id
                    );
                    weighed += 1;
                }
                (None, None) => railed += 1,
                other => panic!("id {}: rail classification changed: {other:?}", sample.id),
            }
        }
        assert_eq!(weighed + railed, 222);
        assert_eq!(p6, 61);
        assert!(
            railed > 0 && weighed > 100,
            "{weighed} weighed, {railed} railed"
        );
    }

    #[tokio::test]
    async fn recordings_made_after_the_change_are_served_unconverted() {
        let db = legacy_recording().await;
        crate::telemetry_db::mark_loadcell_volts(&db).await.unwrap();
        let first = crate::telemetry_db::loadcell_volts_from_id(&db).await;
        let last_legacy: i64 = FIXTURE
            .lines()
            .last()
            .unwrap()
            .split(',')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(first, last_legacy + 1, "rows already recorded stay legacy");
        sqlx::query("INSERT INTO telemetry VALUES (?, 1794878858999, 1794878858990, 'DAQ', 'KG1000', '[0.25]', '[]')")
            .bind(first)
            .execute(&db).await.unwrap();
        // Reopening keeps the first mark.
        crate::telemetry_db::mark_loadcell_volts(&db).await.unwrap();
        assert_eq!(
            crate::telemetry_db::loadcell_volts_from_id(&db).await,
            first
        );
        let exported = export_from(&db).await.unwrap();
        let last = exported["samples"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(
            (last["id"].as_i64(), last["values"][0].as_f64()),
            (Some(first), Some(0.25))
        );
        assert_eq!(exported["loadcell_units"], "adc_volts");
    }

    #[tokio::test]
    async fn an_activated_sd_resolved_view_uses_its_own_mark() {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE telemetry (id INTEGER PRIMARY KEY, timestamp_ms INTEGER NOT NULL, source_timestamp_ms INTEGER, sender_id TEXT, data_type TEXT NOT NULL, values_json TEXT, payload_json TEXT)")
            .execute(&db).await.unwrap();
        crate::telemetry_db::mark_loadcell_volts(&db).await.unwrap();
        sqlx::query("CREATE TABLE sd_replay_telemetry (id INTEGER PRIMARY KEY, timestamp_ms INTEGER NOT NULL, source_timestamp_ms INTEGER, data_type TEXT NOT NULL, sender_id TEXT, values_json TEXT, payload_json TEXT, provenance_json TEXT NOT NULL)")
            .execute(&db).await.unwrap();
        crate::recording_sd::activate_resolved(&db).await.unwrap();
        // Resolved before the resolver converted legacy rows: all legacy raw.
        assert_eq!(
            crate::telemetry_db::loadcell_volts_from_id(&db).await,
            i64::MAX
        );
        sqlx::query("CREATE TABLE sd_replay_loadcell_units (id INTEGER PRIMARY KEY CHECK(id=1), unit TEXT NOT NULL)")
            .execute(&db).await.unwrap();
        assert_eq!(
            crate::telemetry_db::loadcell_volts_from_id(&db).await,
            i64::MIN
        );
    }
}
