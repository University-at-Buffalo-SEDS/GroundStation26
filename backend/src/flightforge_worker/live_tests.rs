//! The live FlightForge flight on the pad (synthetic values; FlightForge is never run).
use super::*;

fn inputs(fill: f64, psi: f64) -> Inputs {
    Inputs {
        motor: "test-motor".into(),
        fill_kg: fill,
        tank_psig: psi,
        tank_c: 15.0,
        sources: json!({}),
        weather: "station".into(),
        wind_m_s: Some(4.0),
    }
}

#[test]
fn a_new_flight_waits_for_the_values_to_move() {
    let a = inputs(7.50, 700.0);
    assert!(
        !a.moved(&inputs(7.53, 705.0)),
        "within the steps: no new flight"
    );
    assert!(a.moved(&inputs(7.56, 700.0)));
    assert!(a.moved(&inputs(7.50, 711.0)));
    let mut b = inputs(7.50, 700.0);
    b.wind_m_s = Some(5.5);
    assert!(a.moved(&b));
    b.wind_m_s = None;
    assert!(a.moved(&b), "a wind that came or went");
    let mut c = inputs(7.50, 700.0);
    c.motor = "other".into();
    assert!(a.moved(&c));
    assert_eq!(
        a.package_inputs(),
        json!({"oxidizer_mass_kg": 7.5, "nitrogen_to_psig": 700.0, "tank_temperature_c": 15.0})
    );
}

#[test]
fn only_the_pad_runs_live_flights() {
    assert!(on_pad(N::Startup) && on_pad(N::Idle) && on_pad(N::Fill));
    for n in [N::Armed, N::Launch, N::InFlight, N::Landed, N::Aborted] {
        assert!(!on_pad(n), "{n:?}");
    }
}

#[test]
fn the_pad_burn_becomes_the_predictor_s_motor() {
    let result = json!({"curves": {"time_s": [0.0, 1.0, 2.0, 3.0], "pad_thrust_n": [0.0, 1000.0, 1000.0, 0.0],
        "flight_thrust_n": [0.0, 1010.0, 1012.0, 0.0]}});
    let m = burn_motor(&result, None).unwrap();
    assert!(
        (m.impulse - 2000.0).abs() < 1.0,
        "the pad thrust, not the in-flight one: {}",
        m.impulse
    );
    // Time going back, or one point: no motor.
    let bad = json!({"curves": {"time_s": [0.0, 2.0, 1.0], "pad_thrust_n": [0.0, 10.0, 0.0]}});
    assert!(burn_motor(&bad, None).is_none());
    assert!(
        burn_motor(
            &json!({"curves": {"time_s": [0.0], "pad_thrust_n": [5.0]}}),
            None
        )
        .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn off_or_off_the_pad_nothing_flies_and_the_view_says_why() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::contract_fixtures::station(&root.0).await;
    reset();
    tick(&state);
    let v = view(&state);
    assert_eq!(v["enabled"], false);
    assert_eq!(v["state"], "off");
    assert!(v["reason"].as_str().unwrap().contains("Simulator settings"));
    assert!(v["latest"].is_null());
    assert!(rt().lock().unwrap().running.is_none());
}
