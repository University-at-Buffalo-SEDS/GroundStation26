//! Re-zero: a new zero for one calibration channel, without redoing the
//! calibration (docs/backend/calibration-rezero.md).
//!
//! The station averages the channel's own live raw stream (the calibration
//! tab's `data_type` from its `sender_id`) over the last `WINDOW_MS` and
//! saves only that channel's `zero_raw`: points, fit, span and the MCP
//! reference stamp are kept, so the calibrated curve shifts and keeps its
//! shape (value = base(raw) - base(zero_raw)). Each re-zero is one save of
//! its store, so one new revision: the load-cell store is published to the
//! DAQ once, the HTFP store's `htfp_calibration_revision` moves and the HTFP
//! refetches. Undo puts back the zero a re-zero replaced, as another save.
//!
//! Two steps so the operator confirms what is saved: `preview` measures and
//! returns the old and new zero (kept here for `PREVIEW_TTL_MS`), `apply`
//! saves exactly the previewed value if nothing changed in between.
use crate::loadcell::{self, CalibrationSensorSpec, GenericCalibrationChannel};
use crate::types::TelemetryRow;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;

pub(crate) mod guards;
pub(crate) mod routes;
#[cfg(test)]
mod tests;

/// Averaging window: the last 2 s of the live stream (KG1000 ~100 samples at
/// 50 Hz, KG50 ~40 at 20 Hz, the HTFP's 20 ms means ~100).
pub const WINDOW_MS: i64 = 2_000;
/// Fewest samples a window must hold.
pub const MIN_SAMPLES: usize = 10;
/// The newest sample must be at most this old.
pub const FRESH_MS: i64 = 500;
/// How long a preview can be applied.
pub const PREVIEW_TTL_MS: i64 = 60_000;
/// `calibration_history.sender_id` of zero-change rows: never a board's, so
/// replay and reports (which look rows up by the sample's sender) skip them.
pub const HISTORY_SENDER: &str = "GS_CALIBRATION";

/// (status, operator message) of a refused request.
pub type Refusal = (StatusCode, String);

fn refuse<T>(status: StatusCode, message: impl Into<String>) -> Result<T, Refusal> {
    Err((status, message.into()))
}

/// The calibration document a channel lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreKind {
    /// `/api/calibration` (load cells, ox tank PT, DAQ chamber PT).
    Loadcell,
    /// `/api/calibration/htfp`.
    Htfp,
}

impl StoreKind {
    pub fn of(spec: &CalibrationSensorSpec) -> Option<Self> {
        match spec.store.as_ref().map(|s| s.id.as_str()) {
            None => Some(Self::Loadcell),
            Some("htfp") => Some(Self::Htfp),
            Some(_) => None,
        }
    }
}

/// A re-zero candidate: the station's measurement, awaiting confirmation.
#[derive(Clone, Debug, Serialize)]
pub struct Preview {
    pub preview_id: String,
    pub sensor_id: String,
    pub channel: String,
    pub store: StoreKind,
    /// The store revision the preview was measured against; `apply` refuses
    /// once it has moved.
    pub revision: u64,
    pub previous_zero_raw: Option<f32>,
    pub zero_raw: f32,
    /// What the channel reads at the new zero with the current calibration:
    /// the offset the re-zero removes (it reads 0 after).
    pub reading_before: Option<f32>,
    /// What the old zero will read after the re-zero (`-reading_before` for
    /// a linear fit).
    pub previous_zero_reading_after: Option<f32>,
    pub raw_unit: String,
    pub unit: String,
    pub samples: usize,
    pub window_ms: i64,
    pub first_sample_ms: i64,
    pub last_sample_ms: i64,
    pub expires_ms: i64,
    /// Load-cell store, MCP3564R channels: the reference the volts are in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_vref_v: Option<f32>,
}

/// A saved zero change (re-zero or undo), as returned and recorded.
#[derive(Clone, Debug, Serialize)]
pub struct Change {
    /// Always `zero`: only the zero changed, not a full calibration.
    pub kind: &'static str,
    /// `rezero` or `undo`.
    pub action: &'static str,
    pub sensor_id: String,
    pub channel: String,
    pub store: StoreKind,
    pub previous_zero_raw: Option<f32>,
    pub zero_raw: Option<f32>,
    pub previous_revision: u64,
    pub revision: u64,
    pub at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samples: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_ms: Option<i64>,
    /// The channel as saved.
    pub calibration: GenericCalibrationChannel,
    /// Saved, but something after the save did not complete (the DAQ
    /// publish); board config sync finishes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// The averaged window of one channel's live raw stream.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub mean: f32,
    pub samples: usize,
    pub first_ms: i64,
    pub last_ms: i64,
}

/// The raw value a row gives `spec`, `Some(None)` for a row of this stream
/// without a usable value, `None` for a row of another stream.
fn row_value(
    spec: &CalibrationSensorSpec,
    kg50_input: loadcell::Kg50Input,
    row: &TelemetryRow,
) -> Option<Option<f32>> {
    if let Some(sender) = spec.sender_id.as_deref()
        && crate::types::canonical_sender_id(row.sender_id.trim())
            != crate::types::canonical_sender_id(sender)
    {
        return None;
    }
    if spec.id == loadcell::RAW_LOADCELL_DATA_TYPE_50KG
        && matches!(row.data_type.as_str(), "KG50" | "DAQ_KG50_SELECTED")
    {
        // The station already records the selected 50 kg input as `KG50`
        // (one value; `telemetry_task::derived::packet_values`), for P6 as
        // well as AMP2. A raw DAQ report is checked against the selection (a
        // late row of the other input is not this calibration's).
        let value = if row.data_type == "KG50" {
            station_kg50_value(&row.values)?
        } else {
            loadcell::selected_kg50_value(kg50_input, &row.data_type, &row.values)?
        };
        return Some(Some(value));
    }
    if row.data_type != spec.data_type {
        return None;
    }
    Some(row.values.first().copied().flatten())
}

/// The value of a station `KG50` row: its single value, or the volts of an
/// older recorded tagged P6 form `[1.0, volts]`. NaN is no data; ±Inf (the
/// DAQ's over-range marker) is kept for the over-range guard.
fn station_kg50_value(values: &[Option<f32>]) -> Option<f32> {
    match values {
        [Some(v)] => Some(*v),
        [Some(tag), Some(v)] if *tag == 1.0 => Some(*v),
        _ => None,
    }
    .filter(|v| !v.is_nan())
}

/// Averages the live stream of `spec` in `[now - WINDOW_MS, now]`. Refuses
/// when the channel is faulted (over range, a sample without a value) or the
/// stream is not live (no sample in the window, the newest older than
/// `FRESH_MS`, fewer than `MIN_SAMPLES`).
pub fn average<'a>(
    spec: &CalibrationSensorSpec,
    kg50_input: loadcell::Kg50Input,
    rows: impl IntoIterator<Item = &'a TelemetryRow>,
    now_ms: i64,
) -> Result<Window, Refusal> {
    let since = now_ms - WINDOW_MS;
    let (mut sum, mut n, mut first, mut last, mut faulted, mut over) =
        (0f64, 0usize, i64::MAX, i64::MIN, 0usize, 0usize);
    for row in rows {
        if row.timestamp_ms < since || row.timestamp_ms > now_ms {
            continue;
        }
        let Some(value) = row_value(spec, kg50_input, row) else {
            continue;
        };
        let index = usize::from(row.data_type == "DAQ_KG50_SELECTED");
        if row.is_over_range(index) {
            over += 1;
            continue;
        }
        match value.filter(|v| v.is_finite()) {
            Some(v) => {
                sum += f64::from(v);
                n += 1;
                first = first.min(row.timestamp_ms);
                last = last.max(row.timestamp_ms);
            }
            None => faulted += 1,
        }
    }
    let label = &spec.label;
    if over > 0 {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "{label} is over range ({over} sample(s) in the last {} s): the channel is faulted. Fix the input; nothing was changed.",
                WINDOW_MS / 1000
            ),
        );
    }
    if faulted > 0 {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "{label} reported {faulted} sample(s) without a value in the last {} s: the channel is faulted. Fix the input; nothing was changed.",
                WINDOW_MS / 1000
            ),
        );
    }
    if n == 0 || now_ms - last > FRESH_MS {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "No fresh live {label} sample (none in the last {} ms): the zero is taken from the live stream. Check the board is streaming; nothing was changed.",
                FRESH_MS
            ),
        );
    }
    if n < MIN_SAMPLES {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "Only {n} live {label} sample(s) in the last {} s; a re-zero averages at least {MIN_SAMPLES}. Wait for the stream; nothing was changed.",
                WINDOW_MS / 1000
            ),
        );
    }
    Ok(Window {
        mean: (sum / n as f64) as f32,
        samples: n,
        first_ms: first,
        last_ms: last,
    })
}

/// A channel with a calibration to re-zero: a `poly2`..`poly4` fit with `a`
/// and `b`, or `linear.m` (the rule the HTFP applies, `htfp_live::calibration::usable`).
pub fn has_fit(channel: &GenericCalibrationChannel) -> bool {
    let poly = channel.fit.as_ref().is_some_and(|f| {
        matches!(f.fit_type.as_deref(), Some("poly2" | "poly3" | "poly4"))
            && f.a.is_some()
            && f.b.is_some()
    });
    poly || channel.linear.m.is_some()
}

/// `channel` with only its zero replaced.
pub fn with_zero(
    channel: &GenericCalibrationChannel,
    zero: Option<f32>,
) -> GenericCalibrationChannel {
    GenericCalibrationChannel {
        zero_raw: zero,
        ..channel.clone()
    }
}

/// The old/new readings a preview shows.
pub fn readings(channel: &GenericCalibrationChannel, zero: f32) -> (Option<f32>, Option<f32>) {
    let before = loadcell::eval_generic_channel(channel, zero);
    let after = channel
        .zero_raw
        .and_then(|old| loadcell::eval_generic_channel(&with_zero(channel, Some(zero)), old));
    (before, after)
}

/// Same f32 (bit for bit) or both none.
pub fn same_zero(a: Option<f32>, b: Option<f32>) -> bool {
    a.map(f32::to_bits) == b.map(f32::to_bits)
}

static PREVIEWS: Mutex<BTreeMap<String, Preview>> = Mutex::new(BTreeMap::new());
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Keeps `preview` for `apply` (expired ones are dropped).
pub fn remember(mut preview: Preview, now_ms: i64) -> Preview {
    let n = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    preview.preview_id = format!("{now_ms:x}-{n}");
    preview.expires_ms = now_ms + PREVIEW_TTL_MS;
    let mut previews = PREVIEWS.lock().unwrap_or_else(|p| p.into_inner());
    previews.retain(|_, p| p.expires_ms >= now_ms);
    if previews.len() >= 64 {
        previews.clear();
    }
    previews.insert(preview.preview_id.clone(), preview.clone());
    preview
}

/// Takes the preview `id` of `sensor_id` (once): refused when unknown,
/// expired or of another sensor.
pub fn take(id: &str, sensor_id: &str, now_ms: i64) -> Result<Preview, Refusal> {
    let mut previews = PREVIEWS.lock().unwrap_or_else(|p| p.into_inner());
    match previews.remove(id) {
        Some(p) if p.sensor_id == sensor_id && p.expires_ms >= now_ms => Ok(p),
        Some(p) if p.sensor_id != sensor_id => refuse(
            StatusCode::CONFLICT,
            "That re-zero measurement is for another sensor; measure again.",
        ),
        _ => refuse(
            StatusCode::CONFLICT,
            format!(
                "The re-zero measurement expired (they last {} s) or was already used; measure again.",
                PREVIEW_TTL_MS / 1000
            ),
        ),
    }
}

/// Records a saved change in this recording's `calibration_history`, marked
/// as a zero change (`change.kind = "zero"`), under `HISTORY_SENDER`.
pub fn record(state: &crate::state::AppState, change: &Change) {
    let config_json = serde_json::json!({ "change": change }).to_string();
    let write = crate::telemetry_db::DbWrite::Calibration {
        timestamp_ms: change.at_ms,
        sender_id: HISTORY_SENDER.into(),
        sensor_id: change.sensor_id.clone(),
        config_json,
    };
    if let Err(error) = state
        .db_queue_tx
        .try_send(crate::telemetry_db::DbQueueItem::Write(write))
    {
        log::warn!(
            "{} zero change not recorded in calibration_history: {error}",
            change.sensor_id
        );
    }
}
