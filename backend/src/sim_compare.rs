//! `GET /api/sim/compare` (view data): the Simulator's runs against the
//! station's own recordings (docs/simulator-runs.md, "Compare").
//!
//! A flight comparison puts altitude against time from liftoff (sim runs and
//! recorded flights); a fire comparison puts thrust against time from
//! ignition (ground-test runs, flight runs' thrust and the fire archive).
//! The first recording (else the first run) is the reference: each other
//! series' figures carry the delta and percent against it. Reads only.
use crate::auth::Permission;
use crate::state::AppState;
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) const PATH: &str = "/api/sim/compare";
/// Series in one comparison.
pub(crate) const MAX_SERIES: usize = 6;
/// Points of each returned series.
pub(crate) const MAX_POINTS: usize = 400;
/// The fraction of the peak thrust that marks ignition when aligning burns.
const IGNITION_FRACTION: f64 = 0.05;

#[derive(Deserialize, Default)]
pub(crate) struct CompareQuery {
    /// `flight` (default) or `fire`.
    #[serde(default)]
    kind: Option<String>,
    /// Comma separated ids.
    #[serde(default)]
    runs: Option<String>,
    #[serde(default)]
    recordings: Option<String>,
    #[serde(default)]
    fires: Option<String>,
}

fn ids(list: &Option<String>) -> Vec<String> {
    list.as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// One aligned series and its figures.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Series {
    pub id: String,
    pub source: &'static str,
    pub label: String,
    pub simulated: bool,
    /// `[t_s from the alignment event, value]`.
    pub points: Vec<[f64; 2]>,
    /// (key, value) of the figures this series has.
    pub figures: Vec<(&'static str, f64)>,
}

/// The figures compared, by kind: (key, label, quantity for the app's units).
pub(crate) fn figure_rows(kind: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    if kind == "fire" {
        &[
            ("impulse_ns", "Total impulse", "impulse"),
            ("peak_thrust_n", "Peak thrust", "force"),
            ("burn_s", "Burn time", "time"),
        ]
    } else {
        &[
            ("apogee_m", "Apogee", "altitude"),
            ("time_to_apogee_s", "Time to apogee", "time"),
            ("max_speed_mps", "Max speed", "speed"),
        ]
    }
}

/// Every `n`-th point and the peak, at most [`MAX_POINTS`].
pub(crate) fn thin(points: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let pts: Vec<[f64; 2]> = points
        .iter()
        .copied()
        .filter(|p| p[0].is_finite() && p[1].is_finite())
        .collect();
    if pts.len() <= MAX_POINTS {
        return pts;
    }
    let peak = (0..pts.len())
        .max_by(|a, b| pts[*a][1].total_cmp(&pts[*b][1]))
        .unwrap_or(0);
    let step = pts.len().div_ceil(MAX_POINTS - 2);
    let mut picks: Vec<usize> = (0..pts.len()).step_by(step).collect();
    picks.push(peak);
    picks.push(pts.len() - 1);
    picks.sort_unstable();
    picks.dedup();
    picks.into_iter().map(|i| pts[i]).collect()
}

/// The time thrust first reaches [`IGNITION_FRACTION`] of its peak.
pub(crate) fn ignition_s(curve: &[[f64; 2]]) -> Option<f64> {
    let peak = curve.iter().map(|p| p[1]).fold(f64::NAN, f64::max);
    if peak.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return None;
    }
    curve
        .iter()
        .find(|p| p[1] >= peak * IGNITION_FRACTION)
        .map(|p| p[0])
}

fn shift(points: &[[f64; 2]], t0: f64) -> Vec<[f64; 2]> {
    points.iter().map(|p| [p[0] - t0, p[1]]).collect()
}

/// Impulse (trapezoid), peak and burn (above the ignition fraction) of a curve.
pub(crate) fn burn_figures(curve: &[[f64; 2]]) -> Vec<(&'static str, f64)> {
    let peak = curve.iter().map(|p| p[1]).fold(f64::NAN, f64::max);
    if peak.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return Vec::new();
    }
    let impulse: f64 = curve
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]) * (w[0][1] + w[1][1]) / 2.0)
        .sum();
    let lit: Vec<f64> = curve
        .iter()
        .filter(|p| p[1] >= peak * IGNITION_FRACTION)
        .map(|p| p[0])
        .collect();
    let burn = lit
        .last()
        .zip(lit.first())
        .map(|(b, a)| b - a)
        .unwrap_or(0.0);
    vec![
        ("impulse_ns", impulse),
        ("peak_thrust_n", peak),
        ("burn_s", burn),
    ]
}

fn column(series: &Value, key: &str) -> Vec<f64> {
    series[key]
        .as_array()
        .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(f64::NAN)).collect())
        .unwrap_or_default()
}

fn pairs(series: &Value, key: &str) -> Vec<[f64; 2]> {
    column(series, "t_s")
        .into_iter()
        .zip(column(series, key))
        .filter(|(t, v)| t.is_finite() && v.is_finite())
        .map(|(t, v)| [t, v])
        .collect()
}

/// A sim run's series for `kind`, aligned; None when it has none.
pub(crate) fn run_series(doc: &Value, kind: &str) -> Option<Series> {
    let result = &doc["result"];
    let label = doc["name"].as_str().unwrap_or("Sim run").to_owned();
    let id = doc["id"].as_str()?.to_owned();
    if kind == "fire" {
        let curve = pairs(&result["series"], "thrust_n");
        let t0 = ignition_s(&curve)?;
        let figures = burn_figures(&curve);
        return Some(Series {
            id,
            source: "sim_run",
            label,
            simulated: true,
            points: thin(&shift(&curve, t0)),
            figures,
        });
    }
    let alt = pairs(&result["series"], "altitude_m");
    if alt.len() < 2 {
        return None;
    }
    let liftoff = result["events"]
        .as_array()
        .and_then(|e| e.iter().find(|e| e["kind"] == "liftoff"))
        .and_then(|e| e["t_s"].as_f64())
        .unwrap_or(0.0);
    let s = &result["stats"];
    let mut figures = Vec::new();
    for key in ["apogee_m", "time_to_apogee_s", "max_speed_mps"] {
        if let Some(v) = s[key].as_f64().filter(|v| v.is_finite()) {
            figures.push((key, v));
        }
    }
    Some(Series {
        id,
        source: "sim_run",
        label,
        simulated: true,
        points: thin(&shift(&alt, liftoff)),
        figures,
    })
}

/// A recorded flight's altitude from liftoff and its figures.
pub(crate) fn recording_series(
    id: &str,
    label: &str,
    simulated: bool,
    f: &crate::flight_review::flight::FlightSummary,
) -> Option<Series> {
    if f.altitude_curve.len() < 2 {
        return None;
    }
    let zero = f.curve_zero_ms?;
    let liftoff = f
        .liftoff_ms
        .map(|l| (l - zero) as f64 / 1000.0)
        .unwrap_or(0.0);
    let ground = f
        .altitude_curve
        .iter()
        .take_while(|p| p[0] <= liftoff)
        .last()
        .map(|p| p[1])
        .unwrap_or(f.altitude_curve[0][1]);
    let points: Vec<[f64; 2]> = f
        .altitude_curve
        .iter()
        .map(|p| [p[0] - liftoff, p[1] - ground])
        .collect();
    let mut figures = Vec::new();
    if let Some(a) = &f.apogee {
        figures.push(("apogee_m", a.value));
    }
    if let Some(t) = f.time_to_apogee_s {
        figures.push(("time_to_apogee_s", t));
    }
    if let Some(v) = &f.max_velocity {
        figures.push(("max_speed_mps", v.value));
    }
    Some(Series {
        id: id.to_owned(),
        source: "recording",
        label: label.to_owned(),
        simulated,
        points: thin(&points),
        figures,
    })
}

/// An archived fire's thrust from ignition and its figures.
pub(crate) fn fire_series(
    record: &crate::fire_archive::FireRecord,
    curve: &[[f64; 2]],
) -> Option<Series> {
    let t0 = ignition_s(curve)?;
    let mut figures = burn_figures(curve);
    // The archive's own figures where it has them.
    for (key, v) in [
        ("impulse_ns", record.impulse_ns),
        ("peak_thrust_n", record.peak_thrust_n),
        ("burn_s", record.burn_time_s),
    ] {
        if let Some(v) = v.filter(|v| v.is_finite()) {
            figures.retain(|(k, _)| *k != key);
            figures.push((key, v));
        }
    }
    Some(Series {
        id: record.id.clone(),
        source: "fire",
        label: record.label.clone(),
        simulated: record.simulated,
        points: thin(&shift(curve, t0)),
        figures,
    })
}

/// The document: the series, then a row per figure with each series' value,
/// delta and percent against the reference (None where either lacks it).
pub(crate) fn document(kind: &str, series: &[Series], warnings: Vec<String>) -> Value {
    let reference = series
        .iter()
        .find(|s| s.source != "sim_run")
        .or(series.first());
    let rows: Vec<Value> = figure_rows(kind)
        .iter()
        .map(|(key, label, quantity)| {
            let base =
                reference.and_then(|r| r.figures.iter().find(|(k, _)| k == key).map(|(_, v)| *v));
            let values: Vec<Value> = series
                .iter()
                .map(|s| {
                    let v = s.figures.iter().find(|(k, _)| k == key).map(|(_, v)| *v);
                    let delta = v.zip(base).map(|(v, b)| v - b);
                    let pct = delta
                        .zip(base)
                        .filter(|(_, b)| b.abs() > 1e-9)
                        .map(|(d, b)| d / b * 100.0);
                    json!({"series": s.id, "value": v, "delta": delta, "pct": pct})
                })
                .collect();
            json!({"key": key, "label": label, "quantity": quantity, "values": values})
        })
        .collect();
    let (quantity, unit, aligned) = if kind == "fire" {
        ("thrust", "N", "ignition")
    } else {
        ("altitude", "m", "liftoff")
    };
    json!({
        "format": "gs26.sim_compare",
        "kind": kind,
        "quantity": quantity,
        "unit": unit,
        "aligned_on": aligned,
        "reference": reference.map(|r| r.id.clone()),
        "series": series.iter().map(|s| json!({
            "id": s.id, "source": s.source, "label": s.label, "simulated": s.simulated,
            "points": s.points,
        })).collect::<Vec<_>>(),
        "rows": rows,
        "warnings": warnings,
    })
}

fn refuse(status: StatusCode, text: &str) -> Response {
    (status, Json(json!({"error": text}))).into_response()
}

async fn get_compare(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CompareQuery>,
) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    let kind = match q.kind.as_deref() {
        Some("fire") => "fire",
        None | Some("flight") => "flight",
        Some(_) => return refuse(StatusCode::BAD_REQUEST, "kind is flight or fire."),
    };
    let (runs, recordings, fires) = (ids(&q.runs), ids(&q.recordings), ids(&q.fires));
    if runs.len() + recordings.len() + fires.len() > MAX_SERIES {
        return refuse(StatusCode::BAD_REQUEST, "Compare at most six at once.");
    }
    let mut series = Vec::new();
    let mut warnings = Vec::new();
    let dir = crate::sim_runs::store::directory(&state);
    for id in &runs {
        match crate::sim_runs::store::load(&dir, id) {
            Some(doc) => match run_series(&doc, kind) {
                Some(s) => series.push(s),
                None => warnings.push(format!(
                    "{} has no {} to compare.",
                    doc["name"].as_str().unwrap_or(id),
                    if kind == "fire" { "thrust" } else { "altitude" }
                )),
            },
            None => warnings.push(format!("Sim run {id} was not found.")),
        }
    }
    if kind == "flight" {
        for id in &recordings {
            let range = crate::flight_review::Range::default();
            match crate::flight_review::open_and_load(&state, id, &range).await {
                Ok(loaded) => {
                    let r = &loaded.review;
                    match r
                        .flight
                        .as_ref()
                        .and_then(|f| recording_series(id, &r.label, r.simulated, f))
                    {
                        Some(s) => series.push(s),
                        None => {
                            warnings.push(format!("{} has no altitude from a flight.", r.label))
                        }
                    }
                }
                Err(_) => warnings.push(format!("Recording {id} cannot be read.")),
            }
        }
    }
    if kind == "fire" {
        let data = crate::fire_archive::data_dir(&state);
        let all = crate::fire_archive::load_all(&data);
        for id in &fires {
            match all.iter().find(|r| &r.id == id) {
                Some(record) => match crate::fire_archive::curve(&data, id)
                    .and_then(|c| fire_series(record, &c))
                {
                    Some(s) => series.push(s),
                    None => warnings.push(format!("{} has no thrust trace.", record.label)),
                },
                None => warnings.push(format!("Fire {id} was not found.")),
            }
        }
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(document(kind, &series, warnings)),
    )
        .into_response()
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new().route(PATH, get(get_compare))
}

#[cfg(test)]
#[path = "sim_compare_tests.rs"]
mod tests;
