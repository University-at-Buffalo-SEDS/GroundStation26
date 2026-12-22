//! Landing area in flight and the recovery block (synthetic positions).
use super::*;

fn landing() -> Value {
    json!({"area": {"source_label": "Drift from the last fix", "estimate": {"lat_deg": 31.79, "lon_deg": -102.02, "radius_m": 22.0,
        "last_fix": {"lat_deg": 31.79, "lon_deg": -102.02, "alt_msl_m": 891.0, "source": "RF GPS", "t_ms": 1000}}},
        "inputs": {"site": {"lat_deg": 31.758, "lon_deg": -102.046, "alt_msl_m": 890.0}}})
}

fn square(lat: f64, lon: f64, d: f64) -> Value {
    json!([
        [lat - d, lon - d],
        [lat - d, lon + d],
        [lat + d, lon + d],
        [lat + d, lon - d]
    ])
}

#[test]
fn a_fresh_in_flight_estimate_is_the_landing_layer() {
    let t = json!({"computed_ms": 10_000, "landing": {"lat_deg": 31.0, "lon_deg": -102.0, "alt_msl_m": 900.0},
        "landing_area": {"polygon": square(31.0, -102.0, 0.01)}});
    let layer = tracking_layer(Some(&t), 15_000, "landing_area").expect("fresh");
    assert_eq!(layer["id"], "landing_area");
    assert_eq!(layer["areas"][0]["kind"], "landing_ellipse");
    assert_eq!(layer["markers"][0]["lat_deg"], 31.0);
    // Stale, missing or without a landing: none (the pre-flight zone stays).
    assert!(tracking_layer(Some(&t), 30_000, "landing_area").is_none());
    assert!(tracking_layer(None, 15_000, "landing_area").is_none());
    assert!(
        tracking_layer(
            Some(&json!({"computed_ms": 10_000})),
            15_000,
            "landing_area"
        )
        .is_none()
    );
}

#[test]
fn the_recovery_block_compares_the_landing_with_each_prediction() {
    let pre =
        json!({"lat_deg": 31.758, "lon_deg": -102.029, "polygon": square(31.77, -102.03, 0.05)});
    let flight = json!({"computed_ms": 5, "landing": {"lat_deg": 31.7895, "lon_deg": -102.0205}});
    let l = landing();
    let b = block(
        Some(&l),
        Predicted {
            preflight: Some(&pre),
            in_flight: Some(&flight),
        },
        Some((
            (31.758, -102.046),
            "launch site (no ground station position)",
        )),
    );
    assert_eq!(b["advisory"], true);
    assert_eq!(b["landed"]["lat_deg"], 31.79);
    let drift = b["drift_from_pad"]["distance_m"].as_f64().unwrap();
    assert!((drift - 4300.0).abs() < 200.0, "{drift}");
    let bearing = b["drift_from_pad"]["bearing_deg"].as_f64().unwrap();
    assert!(bearing > 20.0 && bearing < 50.0, "north-east: {bearing}");
    assert_eq!(b["preflight"]["inside_area"], true);
    let miss = b["in_flight"]["distance_m"].as_f64().unwrap();
    assert!(miss < 100.0, "{miss}");
    assert!(b["preflight"]["distance_m"].as_f64().unwrap() > miss);
    assert_eq!(
        b["from_station"]["source"],
        "launch site (no ground station position)"
    );
    assert_eq!(
        b["from_station"]["distance_m"],
        b["drift_from_pad"]["distance_m"]
    );
    // Before landing: nothing.
    assert!(
        block(
            None,
            Predicted {
                preflight: Some(&pre),
                in_flight: None
            },
            None
        )
        .is_null()
    );
    // Outside the pre-flight area.
    let far = json!({"lat_deg": 31.0, "lon_deg": -103.0, "polygon": square(31.0, -103.0, 0.01)});
    let b = block(
        Some(&l),
        Predicted {
            preflight: Some(&far),
            in_flight: None,
        },
        None,
    );
    assert_eq!(b["preflight"]["inside_area"], false);
    assert!(b["in_flight"].is_null() && b["from_station"].is_null());
}

#[test]
fn inside_needs_a_polygon() {
    assert_eq!(inside(&json!([[0.0, 0.0], [1.0, 1.0]]), (0.5, 0.5)), None);
    assert_eq!(inside(&square(0.0, 0.0, 1.0), (0.5, 0.5)), Some(true));
    assert_eq!(inside(&square(0.0, 0.0, 1.0), (1.5, 0.5)), Some(false));
}

#[test]
fn the_landing_trace_keeps_each_estimate_and_its_error_once_landed() {
    clear_trace();
    let e = |source: &str, t: i64, lat: f64| json!({"source": source, "label": source, "t_ms": t, "lat_deg": lat, "lon_deg": -102.0});
    push(e("in_flight_estimate", 1_000, 31.01));
    push(e("in_flight_estimate", 1_000, 31.01));
    push(e("in_flight_estimate", 3_000, 31.0000001));
    push(e("in_flight_estimate", 5_000, 31.005));
    push(e("post_landing", 9_000, 31.0));
    let before = trace_json(None);
    assert_eq!(before["entries"].as_array().unwrap().len(), 4, "{before}");
    assert!(before["actual"].is_null() && before["entries"][0]["error_m"].is_null());
    // The rocket's GPS on the ground: each estimate's error from it.
    let landed =
        json!({"area": {"source": "rocket_gps", "estimate": {"lat_deg": 31.0, "lon_deg": -102.0}}});
    let after = trace_json(Some(&landed));
    let errors: Vec<f64> = after["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["error_m"].as_f64().unwrap())
        .collect();
    assert!(
        (errors[0] - 1112.0).abs() < 5.0 && errors[3] == 0.0,
        "{errors:?}"
    );
    assert_eq!(
        with_trace(json!({}), Some(&landed))["landing_trace"]["actual"]["lat_deg"],
        31.0
    );
    // A drift estimate is not where it came down.
    let drifting = json!({"area": {"source": "predicted_drift", "estimate": {"lat_deg": 31.0, "lon_deg": -102.0}}});
    assert!(trace_json(Some(&drifting))["actual"].is_null());
    clear_trace();
}
