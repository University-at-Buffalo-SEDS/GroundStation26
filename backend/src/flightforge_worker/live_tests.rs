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
fn live_flights_run_in_every_phase_but_launch_and_abort() {
    for n in [N::Startup, N::Idle, N::Fill, N::Armed] {
        assert!(on_pad(n) && runs_in(n), "{n:?} flies the pad's fill");
    }
    for n in [N::InFlight, N::Landed] {
        assert!(!on_pad(n) && runs_in(n), "{n:?} flies the measured flight");
    }
    for n in [N::Launch, N::Aborted] {
        assert!(!runs_in(n), "{n:?} is paused");
        assert!(!paused_reason(n).is_empty());
    }
    let a = Job::Pad(inputs(7.5, 700.0));
    assert!(!a.moved(&Job::Pad(inputs(7.51, 700.0))));
    let key = crate::flightforge_worker::live_measured::Key {
        motor_label: "m".into(),
        factor: 1.0,
        burnout_s: None,
        winds: vec![],
        weather_rev: 0,
    };
    assert!(
        a.moved(&Job::Measured(key)),
        "a new kind of flight is always new"
    );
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
