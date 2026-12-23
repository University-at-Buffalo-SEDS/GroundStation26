//! The status's view (`GET /api/live_prediction`, docs/live-prediction.md):
//! the in-flight prediction's age, the map overlays and the whole view.
use super::*;

/// The in-flight view with its age at `now`: `age_s` since the newest
/// prediction, `data_age_s` of the data it started from, and `stale` once
/// the prediction is older than [`STALE_AFTER_S`] (no fresh rocket data:
/// the link is quiet or the predictor stopped).
pub(super) fn aged(path: &Value, now: i64) -> Value {
    let mut v = path.clone();
    let created = path["created_ms"].as_i64().unwrap_or(now);
    let from = path["from"]["t_ms"].as_i64().unwrap_or(created);
    let age = ((now - created).max(0) as f64 / 100.0).round() / 10.0;
    v["age_s"] = json!(age);
    v["data_age_s"] = json!(((now - from).max(0) as f64 / 100.0).round() / 10.0);
    v["stale"] = json!(age > STALE_AFTER_S);
    v["stale_after_s"] = json!(STALE_AFTER_S);
    v
}

/// The map overlays: the landing area (`landing_area`) and the path ahead (`predicted_path`).
pub(super) fn overlays(inner: &Inner) -> Value {
    let mut landing = Value::Null;
    if let Some(l) = &inner.landing {
        let a = &l["area"];
        let label = format!(
            "Predicted landing area — {}",
            a["source_label"].as_str().unwrap_or("")
        );
        let fix = &a["estimate"]["last_fix"];
        let markers: Vec<Value> = if fix.is_object() {
            vec![
                json!({"id": "last_known_position", "kind": "last_fix", "label": format!("Last known position ({})", fix["source"].as_str().unwrap_or("GPS")), "lat_deg": fix["lat_deg"], "lon_deg": fix["lon_deg"], "alt_msl_m": fix["alt_msl_m"]}),
            ]
        } else {
            Vec::new()
        };
        landing = json!({"id": LAYER_LANDING_AREA, "kind": LAYER_LANDING_AREA, "label": label, "predicted": true, "tracks": [], "markers": markers,
            "areas": [{"id": LAYER_LANDING_AREA, "kind": "landing_ellipse", "label": label, "polygon": a["polygon"]}]});
    } else if let Some(t) = recovery::tracking_layer(
        crate::los_predict::tracking().as_ref(),
        now_ms(),
        LAYER_LANDING_AREA,
    ) {
        landing = t;
    } else if let Some(zone) = inner
        .estimate
        .as_ref()
        .map(|e| &e["output"]["current_fill"]["landing_zone"])
        .or_else(|| {
            inner
                .targets
                .as_ref()
                .map(|t| &t["output"]["targets"]["flight"]["landing_zone"])
        })
        .filter(|z| z.is_object())
    {
        let label = "Predicted 95% landing area (pre-flight)";
        landing = json!({"id": LAYER_LANDING_AREA, "kind": LAYER_LANDING_AREA, "label": label, "predicted": true, "tracks": [], "markers": [{"id": "predicted_landing", "kind": "landing", "label": "Predicted landing", "lat_deg": zone["lat_deg"], "lon_deg": zone["lon_deg"], "alt_msl_m": null}],
            "areas": [{"id": LAYER_LANDING_AREA, "kind": "landing_ellipse", "label": label, "polygon": zone["polygon"]}]});
    }
    let path = inner.path.as_ref().map(|p| {
        let pts: Vec<Value> = p["prediction"]["path"].as_array().map(|a| a.iter().map(|q| json!([q["lat_deg"], q["lon_deg"], q["alt_msl_m"]])).collect()).unwrap_or_default();
        let markers: Vec<Value> = p["prediction"]["events"].as_array().map(|a| a.iter().map(|e| json!({"id": format!("predicted_{}", e["kind"].as_str().unwrap_or("")), "kind": e["kind"], "label": format!("Predicted {}", e["kind"].as_str().unwrap_or("")), "lat_deg": e["lat_deg"], "lon_deg": e["lon_deg"], "alt_msl_m": e["alt_msl_m"]})).collect()).unwrap_or_default();
        json!({"id": LAYER_PREDICTED_PATH, "kind": LAYER_PREDICTED_PATH, "label": "Predicted path (from the live rocket state)", "predicted": true,
            "tracks": [{"id": LAYER_PREDICTED_PATH, "phase": "predicted", "label": "Predicted path", "style": "predicted", "points": pts}], "markers": markers, "areas": []})
    });
    json!({LAYER_LANDING_AREA: landing, LAYER_PREDICTED_PATH: path})
}

fn stage_for(fs: FlightState) -> Stage {
    if crate::los_predict::in_flight(fs) {
        Stage::InFlight
    } else if post_landing(fs) {
        Stage::PostLanding
    } else if pre_fill(fs) {
        Stage::PreFillTargets
    } else {
        Stage::PostFillEstimate
    }
}

pub(super) fn view_of(
    inner: &Inner,
    fs: FlightState,
    motor: Value,
    display_unit: &str,
    now: i64,
) -> Value {
    json!({
        "motor_prediction": motor,
        // The altitude unit the station's settings choose (Settings › Flight ›
        // Apogee planner, `display_unit`: "ft" or "m"); the stored values stay metres.
        "display_unit": display_unit,
        "label": predict::LABEL, "predicted": true, "advisory": true,
        "layers": {"landing_area": LAYER_LANDING_AREA, "predicted_path": LAYER_PREDICTED_PATH},
        "stage_now": stage_for(fs), "flight_state": format!("{fs:?}"),
        "targets": inner.targets, "estimate": inner.estimate, "in_flight": inner.path.as_ref().map(|p| aged(p, now)),
        // This flight's live apogee per update (seq, created_ms, from_t_ms, apogee_m_agl, low_m, high_m, basis).
        "apogee_trace": inner.apogee_trace,
        "landing": inner.landing,
        "overlays": overlays(inner),
        "history": inner.history.iter().rev().cloned().collect::<Vec<_>>(),
    })
}
