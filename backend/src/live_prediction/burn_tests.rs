//! Burnout from the accelerometer and the moves by cause (synthetic values).
use super::*;
use flight_predictor::boost::BoostStatus;
use flight_predictor::inflight::Phase;
use flight_predictor::predict::Model;
use flight_predictor::weather::{Site, Snapshot};

const SITE: Site = Site {
    lat_deg: 31.0,
    lon_deg: -102.0,
    alt_msl_m: 900.0,
};
const SIGMA: StateSigma = StateSigma {
    alt_m: 5.0,
    vu_mps: 2.0,
    source: "test",
};

fn predictor() -> Predictor {
    Predictor::new(&Model::default(), SITE, &Snapshot::calm(SITE))
}

fn status(liftoff_ms: i64) -> BoostStatus {
    BoostStatus {
        liftoff_ms: Some(liftoff_ms),
        liftoff_source: None,
        accel_samples: 100,
        accel_last_ms: None,
        axis: Some((2, 1.0)),
        thrust_factor: None,
        thrust_updates: 0,
    }
}

fn sample(t_ms: i64, alt_agl: f64, vu: f64) -> Sample {
    Sample {
        t_ms,
        lat_deg: SITE.lat_deg,
        lon_deg: SITE.lon_deg,
        alt_msl_m: SITE.alt_msl_m + alt_agl,
        ve_mps: 0.0,
        vn_mps: 0.0,
        vu_mps: vu,
        phase: Phase::Ascent,
    }
}

#[test]
fn the_burnout_is_measured_once_the_thrust_is_gone_past_half_the_burn() {
    let p = predictor();
    let burn_ms = (p.burn_s() * 1000.0) as i64;
    let mut w = BurnWatch::default();
    // Early in the burn a negative reading (a jolt) does not end it.
    w.feed(
        &[
            (100, [0.0, 0.0, -3.0]),
            (110, [0.0, 0.0, -3.0]),
            (120, [0.0, 0.0, -3.0]),
        ],
        &status(0),
        &p,
    );
    assert_eq!(w.burnout_s(), None);
    // Past half the burn: two below zero and one above restart the count.
    let t = burn_ms * 6 / 10;
    w.feed(
        &[
            (t, [0.0, 0.0, -1.0]),
            (t + 10, [0.0, 0.0, -1.0]),
            (t + 20, [0.0, 0.0, 20.0]),
        ],
        &status(0),
        &p,
    );
    assert_eq!(w.burnout_s(), None);
    let b = Boost {
        motor_time_s: 1.0,
        thrust_factor: 1.0,
        thrust_sigma: 0.04,
        thrust_source: "accelerometer",
    };
    assert!(w.gate(Some(b)).is_some());
    w.feed(
        &[
            (t + 30, [0.0, 0.0, -1.0]),
            (t + 40, [0.0, 0.0, -1.0]),
            (t + 50, [0.0, 0.0, -1.0]),
        ],
        &status(0),
        &p,
    );
    let s = w.burnout_s().unwrap();
    assert!(
        s < p.burn_s(),
        "measured {s} before the model's {}",
        p.burn_s()
    );
    assert!(
        w.gate(Some(b)).is_none(),
        "the path coasts once the burnout is measured"
    );
    assert_eq!(
        w.status(&p)["source"],
        "accelerometer (no thrust for 3 samples)"
    );
    // Without the tracker's axis or liftoff nothing is decided.
    let mut none = BurnWatch::default();
    let mut st = status(0);
    st.axis = None;
    none.feed(&[(t, [0.0, 0.0, -1.0]); 5], &st, &p);
    assert_eq!(none.burnout_s(), None);
}

#[test]
fn a_thrust_change_is_explained_by_flying_the_apogee_again() {
    let p = predictor();
    let tb = p.liftoff_motor_time_s() + 1.0;
    let s = sample(1000, 30.0, 40.0);
    let boost = |k: f64| Boost {
        motor_time_s: tb,
        thrust_factor: k,
        thrust_sigma: 0.04,
        thrust_source: "accelerometer",
    };
    let mut m = Mover::default();
    let explain = |m: &mut Mover, b: &Boost, rev: u64| {
        let a = p.apogee(&s, Some(b), &SIGMA, None);
        let v = m.explain(Update {
            predictor: &p,
            sample: &s,
            burn: Some(b),
            sigma: &SIGMA,
            highest: None,
            apogee: &a,
            weather_rev: rev,
            burnout: false,
            preflight_m: Some(3000.0),
        });
        (a, v)
    };
    let (a1, first) = explain(&mut m, &boost(1.0), 0);
    assert_eq!(first["step_m"], json!(0.0));
    assert_eq!(
        first["since_preflight_m"],
        json!(((a1.apogee_m_agl - 3000.0) * 10.0).round() / 10.0)
    );
    // Same state, stronger thrust: the whole move is the thrust's.
    let (a2, second) = explain(&mut m, &boost(1.1), 0);
    let moved = a2.apogee_m_agl - a1.apogee_m_agl;
    assert!(moved > 50.0);
    let causes = second["causes"].as_array().unwrap();
    assert_eq!(causes[0]["id"], "thrust");
    assert!(
        (causes[0]["moved_m"].as_f64().unwrap() - moved).abs() < 1.0,
        "{second}"
    );
    assert!(causes.iter().all(|c| c["id"] != "state"), "{second}");
    assert_eq!(second["step_reasons"][0], "Thrust factor 1.000 → 1.100");
    // A new weather revision with nothing else changed: the weather's.
    let (_, third) = explain(&mut m, &boost(1.1), 1);
    assert_eq!(third["step_reasons"][0], "Weather re-resolved");
}
