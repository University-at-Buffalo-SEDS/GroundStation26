use super::*;
use crate::flight_review::flight::{FlightSummary, Point};

/// A synthetic burn: a ramp to `peak` from `start` s, flat, then off.
fn burn(start: f64, peak: f64, len_s: f64) -> Vec<[f64; 2]> {
    (0..=200)
        .map(|i| {
            let t = i as f64 * 0.05;
            let x = t - start;
            let f = if x < 0.0 || x > len_s {
                0.0
            } else if x < 0.5 {
                peak * x / 0.5
            } else {
                peak
            };
            [t, f]
        })
        .collect()
}

fn point(value: f64) -> Option<Point> {
    Some(Point {
        t_ms: 0,
        value,
        source: "test".into(),
    })
}

#[test]
fn burns_line_up_on_ignition_whatever_the_file_starts_with() {
    let a = burn(1.0, 1000.0, 4.0);
    let b = burn(2.5, 1100.0, 4.0);
    let (ta, tb) = (ignition_s(&a).unwrap(), ignition_s(&b).unwrap());
    assert!(
        (ta - 1.05).abs() < 1e-9 && (tb - 2.55).abs() < 1e-9,
        "{ta} {tb}"
    );
    let figures = burn_figures(&a);
    let get = |k: &str| figures.iter().find(|(key, _)| *key == k).unwrap().1;
    assert_eq!(get("peak_thrust_n"), 1000.0);
    // Ramp 0.5 s to 1000 N then 3.5 s flat: about 3750 N·s.
    assert!(
        (get("impulse_ns") - 3750.0).abs() < 60.0,
        "{}",
        get("impulse_ns")
    );
    assert!((get("burn_s") - 3.95).abs() < 0.11, "{}", get("burn_s"));
    assert!(
        ignition_s(&[[0.0, 0.0], [1.0, 0.0]]).is_none(),
        "no thrust, no ignition"
    );
}

#[test]
fn a_recorded_flight_starts_at_liftoff_from_the_ground() {
    let f = FlightSummary {
        curve_zero_ms: Some(10_000),
        liftoff_ms: Some(12_000),
        altitude_curve: vec![
            [0.0, 210.0],
            [2.0, 210.0],
            [5.0, 600.0],
            [20.0, 3210.0],
            [40.0, 900.0],
        ],
        apogee: point(3000.0),
        time_to_apogee_s: Some(18.0),
        max_velocity: point(310.0),
        ..Default::default()
    };
    let s = recording_series("capture-1", "Flight 2", false, &f).unwrap();
    assert_eq!(s.points.first(), Some(&[-2.0, 0.0]));
    assert!(s.points.contains(&[18.0, 3000.0]));
    assert_eq!(
        s.figures,
        vec![
            ("apogee_m", 3000.0),
            ("time_to_apogee_s", 18.0),
            ("max_speed_mps", 310.0)
        ]
    );
    assert!(recording_series("x", "x", false, &FlightSummary::default()).is_none());
}

#[test]
fn the_table_compares_each_run_with_the_recording() {
    let recorded = Series {
        id: "rec".into(),
        source: "recording",
        label: "Recorded".into(),
        figures: vec![("apogee_m", 3000.0), ("time_to_apogee_s", 20.0)],
        ..Default::default()
    };
    let run = Series {
        id: "run".into(),
        source: "sim_run",
        label: "Sim".into(),
        simulated: true,
        figures: vec![("apogee_m", 3150.0), ("max_speed_mps", 300.0)],
        ..Default::default()
    };
    // The recording is the reference even when listed after the run.
    let doc = document("flight", &[run, recorded], vec![]);
    assert_eq!(doc["reference"], "rec");
    assert_eq!(doc["aligned_on"], "liftoff");
    let apogee = &doc["rows"][0];
    assert_eq!(apogee["key"], "apogee_m");
    assert_eq!(apogee["quantity"], "altitude");
    let run_value = &apogee["values"][0];
    assert_eq!(run_value["value"], json!(3150.0));
    assert_eq!(run_value["delta"], json!(150.0));
    assert!((run_value["pct"].as_f64().unwrap() - 5.0).abs() < 1e-9);
    assert_eq!(apogee["values"][1]["delta"], json!(0.0));
    // A figure the reference lacks has no delta; one the run lacks no value.
    let speed = &doc["rows"][2];
    assert_eq!(speed["values"][0]["value"], json!(300.0));
    assert!(speed["values"][0]["delta"].is_null());
    let time = &doc["rows"][1];
    assert!(time["values"][0]["value"].is_null());
}

#[test]
fn long_series_are_thinned_but_keep_the_peak_and_the_end() {
    let pts: Vec<[f64; 2]> = (0..5000)
        .map(|i| [i as f64 * 0.01, if i == 1234 { 99.0 } else { 1.0 }])
        .collect();
    let out = thin(&pts);
    assert!(out.len() <= MAX_POINTS);
    assert!(out.contains(&[12.34, 99.0]));
    assert_eq!(out.last(), pts.last());
}

#[test]
fn a_sim_run_lines_up_on_its_liftoff_event() {
    let doc = json!({"id": "sim-1", "name": "Run A", "result": {
        "series": {"t_s": [0.0, 0.5, 1.0, 10.0], "altitude_m": [0.0, 0.0, 5.0, 2500.0], "thrust_n": [0.0, 900.0, 1000.0, 0.0]},
        "events": [{"kind": "liftoff", "t_s": 0.5}],
        "stats": {"apogee_m": 2500.0, "time_to_apogee_s": 9.5, "max_speed_mps": 280.0}}});
    let s = run_series(&doc, "flight").unwrap();
    assert_eq!(s.points[0], [-0.5, 0.0]);
    assert_eq!(s.figures.len(), 3);
    let fire = run_series(&doc, "fire").unwrap();
    assert_eq!(fire.points[1], [0.0, 900.0], "ignition at the first thrust");
}
