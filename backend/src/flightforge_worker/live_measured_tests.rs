//! The live flight in flight: what it flies and how it compares (synthetic values).
use super::*;
use crate::live_prediction::Measured;
use flight_predictor::flight::Motor;
use flight_predictor::winds::WindLayer;

fn measured(factor: f64, burnout: Option<f64>) -> Measured {
    Measured {
        motor: Motor::new(
            vec![0.0, 1.0, 2.0, 3.0, 4.0],
            vec![0.0, 1000.0, 1000.0, 1000.0, 0.0],
            5.0,
            0.05,
            0.0,
            0.0,
        ),
        motor_label: "test motor".into(),
        thrust_factor: factor,
        burnout_s: burnout,
        winds: vec![WindLayer {
            h_agl_m: 300.0,
            e_mps: 3.0,
            n_mps: 4.0,
            weight: 1.0,
            samples: 3,
            newest_ms: 0,
        }],
        weather_rev: 2,
        builtin_apogee_m: Some(3000.0),
        builtin_landing: Some((31.0, -102.0)),
    }
}

#[test]
fn a_new_flight_waits_for_the_measured_inputs_to_move() {
    let a = Key::of(&measured(1.02, None));
    assert_eq!(a.winds, vec![(300.0, 5.0, 217.0)]);
    assert!(!a.moved(&Key::of(&measured(1.025, None))));
    assert!(a.moved(&Key::of(&measured(1.035, None))));
    assert!(
        a.moved(&Key::of(&measured(1.02, Some(2.5)))),
        "the burnout measured"
    );
    let mut m = measured(1.02, None);
    m.winds[0].e_mps = 6.0;
    assert!(a.moved(&Key::of(&m)), "a wind layer changed");
    m = measured(1.02, None);
    m.weather_rev = 3;
    assert!(a.moved(&Key::of(&m)));
}

#[test]
fn the_motor_is_scaled_and_cut_at_the_measured_burnout() {
    let csv = motor_csv(&measured(1.1, Some(2.5))).unwrap();
    let rows: Vec<&str> = csv.lines().collect();
    assert_eq!(rows[0], "time_s,thrust_n");
    assert_eq!(rows[2], "1.0000,1100.000");
    assert_eq!(rows.last().unwrap(), &"2.5000,0", "{csv}");
    assert_eq!(rows.len(), 5);
    // Without a burnout the whole curve, scaled.
    assert_eq!(motor_csv(&measured(1.0, None)).unwrap().lines().count(), 6);
}

#[test]
fn measured_winds_replace_the_forecast_below_their_top() {
    let key = Key::of(&measured(1.0, None));
    let forecast = vec![
        json!({"altitude_agl_m": 100.0, "speed_m_s": 1.0}),
        json!({"altitude_agl_m": 1500.0, "speed_m_s": 9.0}),
    ];
    let p = wind_profile(&key, &forecast);
    let heights: Vec<f64> = p
        .iter()
        .map(|l| l["altitude_agl_m"].as_f64().unwrap())
        .collect();
    assert_eq!(heights, vec![300.0, 1500.0]);
    assert_eq!(p[0]["source"], "measured along the track");
}

#[test]
fn flightforge_and_the_built_in_predictor_are_side_by_side() {
    let summary = json!({"apogee_m": 3100.0, "landing": {"lat_deg": 31.001, "lon_deg": -102.0}});
    let c = comparison(&summary, &measured(1.0, None));
    assert_eq!(c["apogee_difference_m"], 100.0);
    assert_eq!(c["builtin"]["apogee_m"], 3000.0);
    let apart = c["landing_apart"]["distance_m"].as_f64().unwrap();
    assert!((apart - 111.0).abs() < 2.0, "{apart}");
    assert!(
        c["flightforge"]["label"]
            .as_str()
            .unwrap()
            .starts_with("FlightForge")
    );
}
