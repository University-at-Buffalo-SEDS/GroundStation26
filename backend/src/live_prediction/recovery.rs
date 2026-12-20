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
//! Advisory only: map layers and text, never an input to recovery firing or
//! any command.
use crate::flight_plan::{distance_bearing, round};
use serde_json::{Value, json};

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
    block(
        inner.landing.as_ref(),
        predicted,
        inner.landing.as_ref().and_then(|_| station_now(pad)),
    )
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
    block(
        status.get("landing"),
        predicted,
        pad.map(|p| (p, "launch site (no ground station position)")),
    )
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
