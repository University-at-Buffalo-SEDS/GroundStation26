//! The motor fit (flight predictor `hybrid_fit`) on the station's seeded fire archive.
use flight_predictor::hybrid::{self};
use flight_predictor::hybrid_fit::*;

fn seed_inputs() -> Vec<FitInput> {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("hybrid-fit-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    crate::fire_archive::ensure_seeded(&dir).unwrap();
    let f = crate::fire_archive::fit_records(&crate::fire_archive::fit_inputs_in(&dir));
    let _ = std::fs::remove_dir_all(&dir);
    f
}

#[test]
fn the_station_fit_of_the_seed_matches_the_python_calibration() {
    let Some(model) = hybrid::loaded_or_skip() else {
        return;
    };
    let inputs = seed_inputs();
    assert_eq!(inputs.len(), 1, "the 2026-11-16 seed is the accepted fire");
    assert!(inputs[0].tank.len() > 50, "the seed ships its tank trace");
    let fires = fire_data(model, &inputs);
    let f = fit(model, &fires).unwrap();
    let spec = &model.spec["calibrated"]["values"];
    for (k, v) in &f.values {
        let want = spec[k].as_f64().unwrap();
        assert!(
            (v / want - 1.0).abs() < 0.05,
            "{k}: station {v} vs hybrid_calibrate.py {want}"
        );
    }
    let q = &f.quality[0];
    assert!(q.impulse_error_pct.abs() < 8.0, "{q:?}");
    assert!(
        q.thrust_rms_n < 320.0 && q.tank_rms_psi.unwrap() < 10.0,
        "{q:?}"
    );
}

#[test]
fn the_residual_is_off_below_three_fires_and_learns_a_bias_above() {
    let Some(model) = hybrid::loaded_or_skip() else {
        return;
    };
    let fit = spec_fit(model);
    let inputs = seed_inputs();
    let one = fire_data(model, &inputs);
    assert!(residual(model, &fit, &one, ResidualHyper::default()).is_none());
    // Synthetic: three more fires at other fills that all came in 10 % above the physics.
    // The seed's own grain (it names the one it burned), as the synthetic fires copy it.
    let p = fit.with_values(model.calibrated(Some(&one[0].grain)).unwrap());
    let mut fires = one.clone();
    for (i, fill) in [4.5, 6.5, 7.5].iter().enumerate() {
        let b = hybrid::simulate(&p, &model.data, *fill, 0.0, 0.0, p.test_ambient_pa, 0.01);
        let mut f = one[0].clone();
        f.id = format!("synthetic-{i}");
        f.fill_kg = *fill;
        f.tank_c = 0.0;
        f.impulse_ns = 1.10 * b.summary.impulse_ns;
        f.impulse_sigma_ns = 0.03 * f.impulse_ns;
        fires.push(f);
    }
    let gp = residual(model, &fit, &fires, ResidualHyper::default()).unwrap();
    let area0 = model.data.grain(&p.grain).at(0.0).0;
    let (m, v) = gp.predict(&features(6.0, 0.0, 0.0, area0));
    assert!(m > 0.03 && m < 0.12, "learns most of the +10 %: {m}");
    assert!(
        v < ResidualHyper::default().signal_sigma.powi(2),
        "and is surer near the data: {v}"
    );
    let (_, far) = gp.predict(&features(6.0, 900.0, 30.0, area0));
    assert!(far > v, "less sure far from the fires");
}
