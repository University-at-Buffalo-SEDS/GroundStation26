//! Landing and recovery (docs/live-prediction.md, "Landing and recovery").
//!
//! - In flight, the map's `landing_area` layer is the loss-of-signal module's
//!   live estimate (its landing point and 95 % ellipse from the measured
//!   winds and descent, every 2 s while the signal holds) once one is fresh;
//!   after landing the post-landing area wins, and before the first estimate
//!   the pre-flight zone stays.
//! - After landing, `recovery`: where the rocket came down against the
//!   pre-flight prediction and the last in-flight estimate (how far off, and
//!   which way), its drift from the pad, and the bearing and distance from the
//!   ground station (the station's GPS, else the launch site, labelled).
//!
//! - The landing trace: every landing estimate as it came (the live estimate
//!   in flight, FlightForge's flight with the measured inputs, the
//!   post-landing estimate re-run with the latest winds from the last fix),
//!   each against where the rocket came down once the rocket's GPS says so.
//!   It is in the view and in every post-landing history record, so the
//!   flight review shows how the estimate converged.
//!
//! Advisory only: map layers and text, never an input to recovery firing or
//! any command.
use crate::flight_plan::{distance_bearing, round};
use crate::types::NetworkFlightState as N;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Mutex;

/// Landing trace entries kept (about 50 min of 5 s samples).
const TRACE_MAX: usize = 600;
/// A post-landing estimate is kept when it moved this far (m) or this long passed (ms).
const TRACE_MOVE_M: f64 = 1.0;
const TRACE_EVERY_MS: i64 = 60_000;

static TRACE: Mutex<VecDeque<Value>> = Mutex::new(VecDeque::new());

fn push(entry: Value) {
    let mut t = TRACE.lock().unwrap();
    let last = t.iter().rev().find(|e| e["source"] == entry["source"]);
    if let (Some(l), Some(p)) = (last, point(&entry)) {
        let same_time = l["t_ms"] == entry["t_ms"];
        let moved = point(l).map_or(f64::INFINITY, |q| distance_bearing(q.0, q.1, p.0, p.1).0);
        let since = entry["t_ms"].as_i64().unwrap_or(0) - l["t_ms"].as_i64().unwrap_or(0);
        if same_time || (moved < TRACE_MOVE_M && since < TRACE_EVERY_MS) {
            return;
        }
    }
    t.push_back(entry);
    while t.len() > TRACE_MAX {
        t.pop_front();
    }
}

/// Adds the landing estimates standing now to the trace (the live flight's
/// tick, every 5 s). A new fill or arming starts a new trace.
pub(crate) fn sample(n: N) {
    match n {
        N::Fill | N::Armed => return TRACE.lock().unwrap().clear(),
        N::Startup | N::Idle => return,
        _ => {}
    }
    let entry = |source: &str, label: &str, t: i64, lat: f64, lon: f64| json!({"source": source, "label": label, "t_ms": t, "lat_deg": round(lat, 7), "lon_deg": round(lon, 7)});
    if let Some(t) = crate::los_predict::tracking()
        && let (Some(ms), Some(p)) = (t["computed_ms"].as_i64(), point(&t["landing"]))
    {
        push(entry(
            "in_flight_estimate",
            "Live estimate (measured winds)",
            ms,
            p.0,
            p.1,
        ));
    }
    if let Some((ms, a, b)) = crate::flightforge_worker::live::latest_measured_landing() {
        push(entry(
            "flightforge",
            "FlightForge (measured inputs)",
            ms,
            a,
            b,
        ));
    }
    let landing = super::rt().lock().unwrap().landing.clone();
    if let Some(l) = landing
        && let (Some(ms), Some(p)) = (l["created_ms"].as_i64(), point(&l["area"]["estimate"]))
    {
        push(entry(
            "post_landing",
            "After landing (last fix, latest winds)",
            ms,
            p.0,
            p.1,
        ));
    }
}

/// Where the rocket came down, when its GPS says so (a fresh fix on the ground).
fn actual_of(landing: Option<&Value>) -> Option<(f64, f64)> {
    let a = &landing?["area"];
    (a["source"] == "rocket_gps")
        .then(|| point(&a["estimate"]))
        .flatten()
}

/// The landing trace with each estimate's error against the actual landing.
pub(crate) fn trace_json(landing: Option<&Value>) -> Value {
    let actual = actual_of(landing);
    let entries: Vec<Value> = TRACE
        .lock()
        .unwrap()
        .iter()
        .map(|e| {
            let mut e = e.clone();
            if let (Some(a), Some(p)) = (actual, point(&e)) {
                let (d, b) = distance_bearing(a.0, a.1, p.0, p.1);
                e["error_m"] = json!(round(d, 0));
                e["error_bearing_deg"] = json!(round(b, 1));
            }
            e
        })
        .collect();
    json!({"actual": actual.map(|(a, b)| json!({"lat_deg": a, "lon_deg": b, "source": "rocket GPS on the ground"})),
        "entries": entries, "label": "SIMULATION",
        "note": "Each landing estimate as it came; the error is from where the rocket came down (rocket GPS) to the estimate."})
}

/// A post-landing record's output with the landing trace (for the flight review).
pub(crate) fn with_trace(mut out: Value, landing: Option<&Value>) -> Value {
    out["landing_trace"] = trace_json(landing);
    out
}

/// Forgets the landing trace (tests).
#[cfg(test)]
pub(crate) fn clear_trace() {
    TRACE.lock().unwrap().clear();
}

/// An in-flight estimate older than this (ms) is not the map's landing area.
const TRACKING_FRESH_MS: i64 = 10_000;

/// The live in-flight landing estimate as the `landing_area` layer, when one
/// is fresh at `now_ms`.
pub(crate) fn tracking_layer(tracking: Option<&Value>, now_ms: i64, layer: &str) -> Option<Value> {
    let t = tracking?;
    if now_ms - t["computed_ms"].as_i64()? > TRACKING_FRESH_MS {
        return None;
    }
    let l = &t["landing"];
    l["lat_deg"].as_f64()?;
    let label = "Predicted landing area (in flight, measured winds)";
    let areas: Vec<Value> = t["landing_area"]["polygon"]
        .as_array()
        .filter(|p| p.len() > 2)
        .map(|p| {
            vec![json!({"id": layer, "kind": "landing_ellipse", "label": label, "polygon": p})]
        })
        .unwrap_or_default();
    Some(
        json!({"id": layer, "kind": layer, "label": label, "predicted": true, "tracks": [],
        "markers": [{"id": "predicted_landing", "kind": "landing", "label": "Predicted landing (in flight)", "lat_deg": l["lat_deg"], "lon_deg": l["lon_deg"], "alt_msl_m": l["alt_msl_m"]}],
        "areas": areas}),
    )
}

fn point(v: &Value) -> Option<(f64, f64)> {
    Some((v["lat_deg"].as_f64()?, v["lon_deg"].as_f64()?))
}

/// From `a` to `b`: distance (m) and bearing (°, from north).
fn leg(a: (f64, f64), b: (f64, f64)) -> Value {
    let (d, brg) = distance_bearing(a.0, a.1, b.0, b.1);
    json!({"distance_m": round(d, 0), "bearing_deg": round(brg, 1)})
}

/// Whether `p` lies inside a polygon of `[lat, lon]` points (ray casting).
pub(crate) fn inside(polygon: &Value, p: (f64, f64)) -> Option<bool> {
    let pts: Vec<(f64, f64)> = polygon
        .as_array()?
        .iter()
        .filter_map(|q| Some((q.get(0)?.as_f64()?, q.get(1)?.as_f64()?)))
        .collect();
    if pts.len() < 3 {
        return None;
    }
    let mut inside = false;
    let mut j = pts.len() - 1;
    for i in 0..pts.len() {
        let (yi, xi) = pts[i];
        let (yj, xj) = pts[j];
        if (yi > p.0) != (yj > p.0) && p.1 < (xj - xi) * (p.0 - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    Some(inside)
}

/// The ground station's position for bearings: its GPS, else the launch site.
pub(crate) fn station_now(pad: Option<(f64, f64)>) -> Option<((f64, f64), &'static str)> {
    crate::antenna::snapshot()
        .ground_station
        .map(|f| ((f.latitude, f.longitude), "ground station GPS"))
        .or(pad.map(|p| (p, "launch site (no ground station position)")))
}

/// What was predicted before and during the flight, against where it came down.
pub(crate) struct Predicted<'a> {
    /// The pre-flight zone (`lat_deg`, `lon_deg`, `polygon`).
    pub preflight: Option<&'a Value>,
    /// The last in-flight estimate (the loss-of-signal module's tracking).
    pub in_flight: Option<&'a Value>,
}

/// The recovery block once the station has a landed position (None before).
pub(crate) fn block(
    landing: Option<&Value>,
    predicted: Predicted,
    station: Option<((f64, f64), &str)>,
) -> Value {
    let Some(l) = landing else {
        return Value::Null;
    };
    let est = &l["area"]["estimate"];
    let Some(landed) = point(est) else {
        return Value::Null;
    };
    let pad = point(&l["inputs"]["site"]);
    let fix = &est["last_fix"];
    let vs = |p: Option<(f64, f64)>, label: &str| {
        p.map(|p| {
            let mut v = leg(p, landed);
            v["lat_deg"] = json!(p.0);
            v["lon_deg"] = json!(p.1);
            v["label"] = json!(label);
            v
        })
    };
    let pre = predicted.preflight.and_then(point);
    let flight = predicted.in_flight.and_then(|t| point(&t["landing"]));
    json!({
        "landed": {"lat_deg": landed.0, "lon_deg": landed.1, "radius_m": est["radius_m"], "source": l["area"]["source_label"],
            "last_fix": fix.is_object().then(|| fix.clone())},
        "drift_from_pad": pad.map(|p| leg(p, landed)),
        "preflight": vs(pre, "Pre-flight prediction").map(|mut v| {
            v["inside_area"] = json!(predicted.preflight.and_then(|z| inside(&z["polygon"], landed)));
            v
        }),
        "in_flight": vs(flight, "Last in-flight estimate").map(|mut v| {
            v["computed_ms"] = predicted.in_flight.map_or(Value::Null, |t| t["computed_ms"].clone());
            v
        }),
        "from_station": station.map(|(s, source)| {
            let mut v = leg(s, landed);
            v["source"] = json!(source);
            v
        }),
        "note": "Distances are from the prediction (or the station) to where the rocket came down; bearings are from north.",
        "label": "SIMULATION", "advisory": true,
    })
}

/// The recovery block from the live state.
pub(super) fn of(inner: &super::Inner) -> Value {
    let preflight = inner
        .estimate
        .as_ref()
        .map(|e| &e["output"]["current_fill"]["landing_zone"])
        .or_else(|| {
            inner
                .targets
                .as_ref()
                .map(|t| &t["output"]["targets"]["flight"]["landing_zone"])
        })
        .filter(|z| z.is_object());
    let tracking = crate::los_predict::tracking();
    let pad = inner
        .landing
        .as_ref()
        .and_then(|l| point(&l["inputs"]["site"]));
    let predicted = Predicted {
        preflight,
        in_flight: tracking.as_ref(),
    };
    let mut b = block(
        inner.landing.as_ref(),
        predicted,
        inner.landing.as_ref().and_then(|_| station_now(pad)),
    );
    if b.is_object() {
        b["landing_trace"] = trace_json(inner.landing.as_ref());
    }
    b
}

/// The contract fixture's block, from the fixture's own status and an
/// invented last in-flight estimate; the station is the launch site.
#[cfg(test)]
pub(crate) fn contract_example(status: &Value, t0: i64) -> Value {
    let tracking = json!({"computed_ms": t0 + 640_000, "landing": {"lat_deg": 31.7893, "lon_deg": -102.0221, "alt_msl_m": 890.0}});
    let zone = &status["estimate"]["output"]["current_fill"]["landing_zone"];
    let pad = point(&status["landing"]["inputs"]["site"]);
    let predicted = Predicted {
        preflight: zone.is_object().then_some(zone),
        in_flight: Some(&tracking),
    };
    let mut b = block(
        status.get("landing"),
        predicted,
        pad.map(|p| (p, "launch site (no ground station position)")),
    );
    let t0s = |s: i64| t0 + s * 1000;
    b["landing_trace"] = json!({"actual": {"lat_deg": 31.79, "lon_deg": -102.02, "source": "rocket GPS on the ground"}, "label": "SIMULATION",
        "note": "Each landing estimate as it came; the error is from where the rocket came down (rocket GPS) to the estimate.",
        "entries": [
            {"source": "in_flight_estimate", "label": "Live estimate (measured winds)", "t_ms": t0s(130), "lat_deg": 31.7861, "lon_deg": -102.0262, "error_m": 701.0, "error_bearing_deg": 233.0},
            {"source": "flightforge", "label": "FlightForge (measured inputs)", "t_ms": t0s(160), "lat_deg": 31.7882, "lon_deg": -102.0231, "error_m": 355.0, "error_bearing_deg": 236.0},
            {"source": "in_flight_estimate", "label": "Live estimate (measured winds)", "t_ms": t0s(520), "lat_deg": 31.7893, "lon_deg": -102.0221, "error_m": 213.0, "error_bearing_deg": 249.0},
            {"source": "post_landing", "label": "After landing (last fix, latest winds)", "t_ms": t0s(900), "lat_deg": 31.79, "lon_deg": -102.02, "error_m": 0.0, "error_bearing_deg": 0.0}]});
    b
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
