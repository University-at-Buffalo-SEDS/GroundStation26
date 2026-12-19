//! Barometer/GPS fusion and gating, and the flight-track wind estimate.
use crate::flight::{self, Config, DescentScale, DescentStart, Trace};
use crate::fusion::{
    BaroReject, BaroSample, FusionConfig, GATE_LOCKOUT_MS, GPS_STALE_MS, GpsFix, MACH_TRANSONIC,
    StateEstimator,
};
use crate::inflight::Phase;
use crate::weather::{Level, Site, Snapshot};
use crate::winds::{self, DriftReject, DriftSample, FlightWinds, ProfileLevel};

const SITE: Site = Site {
    lat_deg: 31.758,
    lon_deg: -102.046,
    alt_msl_m: 890.0,
};

fn cfg() -> FusionConfig {
    FusionConfig {
        site_msl_m: SITE.alt_msl_m,
        temp_offset_k: 0.0,
        p_sl_pa: 101_325.0,
        burn_s: 5.0,
    }
}

fn gps(t_ms: i64, alt_msl: Option<f64>, vel: Option<[f64; 3]>) -> GpsFix {
    GpsFix {
        t_ms,
        lat_deg: SITE.lat_deg,
        lon_deg: SITE.lon_deg,
        alt_msl_m: alt_msl,
        vel_enu_mps: vel,
        h_acc_m: None,
        v_acc_m: None,
    }
}

fn baro(t_ms: i64, agl: f64) -> BaroSample {
    let p = flight::atmosphere(SITE.alt_msl_m + agl, 0.0, 101_325.0).1;
    BaroSample {
        t_ms,
        alt_agl_m: Some(agl),
        pressure_pa: Some(p),
    }
}

/// A slow ballistic arc (apogee 1500 m AGL at 20 s), then 20 m/s down.
fn truth(t: f64) -> (f64, f64) {
    if t <= 20.0 {
        (150.0 * t - 3.75 * t * t, 150.0 - 7.5 * t)
    } else {
        ((1500.0 - 20.0 * (t - 20.0)).max(0.0), -20.0)
    }
}

/// Small deterministic noise (m).
fn noise(k: i64) -> f64 {
    (((k * 7919) % 101) as f64 / 101.0 - 0.5) * 2.0
}

#[test]
fn fusion_survives_a_gps_altitude_dropout() {
    let mut est = StateEstimator::new(cfg());
    // GPS reads 12 m above the barometer: the bias absorbs it.
    for k in 0..=600 {
        let t_ms = k * 100;
        let t = t_ms as f64 / 1000.0;
        let (h, _) = truth(t);
        est.baro(&baro(t_ms, h + noise(k)));
        let dropout = (350..=450).contains(&k);
        if k % 10 == 0 {
            let alt = (!dropout).then_some(SITE.alt_msl_m + h + 12.0);
            est.gps(&gps(t_ms, alt, None));
        }
        if k == 420 {
            let a = est.altitude(t_ms);
            assert!(a.gps_altitude_dropout, "{a:?}");
            let fused = a.fused_msl_m.unwrap();
            let want = SITE.alt_msl_m + h + 12.0;
            assert!(
                (fused - want).abs() < 15.0,
                "fused {fused} want {want} ({a:?})"
            );
            assert!(!a.disagree);
        }
    }
    let a = est.altitude(60_000);
    assert!(!a.gps_altitude_dropout);
    let (h, v) = truth(60.0);
    assert!(
        (a.fused_msl_m.unwrap() - (SITE.alt_msl_m + h + 12.0)).abs() < 10.0,
        "{a:?}"
    );
    assert!((a.vu_mps.unwrap() - v).abs() < 5.0, "{a:?}");
    assert!((a.bias_m - 12.0).abs() < 3.0, "{a:?}");
}

#[test]
fn a_single_noisy_barometer_sample_does_not_kick_the_rate() {
    // A 15 m outlier at 50 Hz in the climb (the IGT noisy flight's 150 Pa)
    // is a spike, not a 70 m/s change of the vertical rate.
    let mut est = StateEstimator::new(cfg());
    for k in 0..200 {
        let t_ms = 40_000 + k * 20;
        let (h, _) = truth(t_ms as f64 / 1000.0);
        if k % 5 == 0 {
            est.gps(&gps(t_ms, Some(SITE.alt_msl_m + h), None));
        }
        let before = est.altitude(t_ms).vu_mps.unwrap_or(0.0);
        let r = est.baro(&baro(t_ms, if k == 150 { h + 15.0 } else { h }));
        if k == 150 {
            assert_eq!(r, Some(BaroReject::Spike));
            let after = est.altitude(t_ms).vu_mps.unwrap();
            assert!((after - before).abs() < 5.0, "{before} -> {after}");
        }
    }
}

#[test]
fn a_barometer_spike_is_rejected_and_disagreement_flagged() {
    let mut est = StateEstimator::new(cfg());
    for k in 0..100 {
        let t_ms = 40_000 + k * 100;
        let (h, _) = truth(t_ms as f64 / 1000.0);
        if k % 10 == 0 {
            est.gps(&gps(t_ms, Some(SITE.alt_msl_m + h), None));
        }
        let r = est.baro(&baro(t_ms, if k == 60 { h + 400.0 } else { h }));
        if k == 60 {
            assert_eq!(r, Some(BaroReject::Spike));
            let a = est.altitude(t_ms);
            let fused = a.fused_msl_m.unwrap();
            assert!((fused - (SITE.alt_msl_m + h)).abs() < 10.0, "{a:?}");
        }
    }
    // GPS walks 200 m away from the barometer: flagged.
    let mut est2 = est.clone();
    let t_ms = 50_100;
    let (h, _) = truth(t_ms as f64 / 1000.0);
    est2.gps(&gps(t_ms, Some(SITE.alt_msl_m + h + 200.0), None));
    assert!(est2.altitude(t_ms).disagree);
}

#[test]
fn a_transonic_estimate_with_no_gps_altitude_does_not_freeze_the_filter() {
    // The estimate says Mach ~0.9 but the barometer keeps reading a steady
    // 2000 m: while the GPS altitude is current the barometer is rejected;
    // once it has been gone (a GPS dropout in the boost) and the rejection
    // has lasted the lockout, the filter restarts on the barometer.
    let mut est = StateEstimator::new(cfg());
    let a = flight::atmosphere(SITE.alt_msl_m + 2000.0, 0.0, 101_325.0).3;
    est.gps(&gps(
        10_000,
        Some(SITE.alt_msl_m + 2000.0),
        Some([0.0, 0.0, 0.9 * a]),
    ));
    let mut first_used = None;
    for k in 1..=300 {
        let t = 10_000 + k * 20;
        let r = est.baro(&baro(t, 2000.0));
        if t <= 10_000 + GPS_STALE_MS {
            assert_eq!(r, Some(BaroReject::Transonic), "at {t} ms");
        } else if r.is_none() && first_used.is_none() {
            first_used = Some(t);
        }
    }
    let used = first_used.expect("the barometer is used again");
    assert!(used <= 10_000 + GPS_STALE_MS.max(GATE_LOCKOUT_MS) + 40);
    assert!(est.mach().unwrap() < 0.1);
    let alt = est.altitude(16_000);
    assert!((alt.fused_msl_m.unwrap() - (SITE.alt_msl_m + 2000.0)).abs() < 5.0);
}

#[test]
fn gating_rejects_transonic_burn_and_ejection_samples() {
    // Transonic: the receiver's velocity says Mach ~0.9.
    let mut est = StateEstimator::new(cfg());
    let a = flight::atmosphere(SITE.alt_msl_m + 2000.0, 0.0, 101_325.0).3;
    est.gps(&gps(
        10_000,
        Some(SITE.alt_msl_m + 2000.0),
        Some([0.0, 0.0, 0.9 * a]),
    ));
    assert!(est.mach().unwrap() >= MACH_TRANSONIC);
    assert_eq!(est.baro(&baro(10_050, 2000.0)), Some(BaroReject::Transonic));
    assert_eq!(est.pressure_input(10_060), Err(BaroReject::Transonic));

    // Burn: right after liftoff, subsonic.
    let mut est = StateEstimator::new(cfg());
    for k in 0..=20 {
        let t_ms = k * 100;
        let h = 0.5 * 60.0 * (k as f64 / 10.0).powi(2);
        est.gps(&gps(
            t_ms,
            Some(SITE.alt_msl_m + h),
            Some([0.0, 0.0, 6.0 * k as f64]),
        ));
        est.baro(&baro(t_ms, h));
    }
    assert!(est.mach().unwrap() < MACH_TRANSONIC);
    assert_eq!(est.pressure_input(2_000), Err(BaroReject::Burn));

    // Ejection: the drogue fires; the next 3 s of barometer are rejected.
    let mut est = StateEstimator::new(cfg());
    let run = |est: &mut StateEstimator, from: i64, to: i64| {
        let mut last = None;
        for k in from..to {
            let t_ms = k * 100;
            let (h, v) = truth(t_ms as f64 / 1000.0);
            if k % 10 == 0 {
                est.gps(&gps(t_ms, Some(SITE.alt_msl_m + h), Some([0.0, 0.0, v])));
            }
            last = est.baro(&baro(t_ms, h));
        }
        last
    };
    run(&mut est, 250, 300);
    assert_eq!(est.pressure_input(29_900).map(|_| ()), Ok(()));
    est.set_phase(Phase::Ascent, 29_900);
    est.set_phase(Phase::Drogue, 30_000);
    assert_eq!(run(&mut est, 300, 310), Some(BaroReject::Ejection));
    assert_eq!(est.pressure_input(30_900), Err(BaroReject::Ejection));
    // Afterwards, subsonic under the drogue and agreeing with GPS: accepted.
    assert_eq!(run(&mut est, 310, 360), None);
    let p = est.pressure_input(35_900).expect("gated pressure");
    let (h, _) = truth(35.9);
    assert!((p.h_agl_m - h).abs() < 25.0, "{p:?}");
    let want = flight::atmosphere(SITE.alt_msl_m + h, 0.0, 101_325.0).1;
    assert!((p.pressure_pa - want).abs() < 300.0);

    // GPS altitude far off: the pressure is not passed on.
    let mut off = est.clone();
    off.gps(&gps(
        36_000,
        Some(SITE.alt_msl_m + truth(36.0).0 + 500.0),
        None,
    ));
    off.baro(&baro(36_000, truth(36.0).0));
    assert_eq!(off.pressure_input(36_000), Err(BaroReject::Disagrees));
}

#[test]
fn drift_samples_are_weighted_by_phase_and_rejected_around_events() {
    let s = |phase, vu, since| DriftSample {
        t_ms: 0,
        h_agl_m: 500.0,
        ve_mps: 5.0,
        vn_mps: 0.0,
        vu_mps: vu,
        phase,
        since_event_s: since,
    };
    assert_eq!(
        winds::drift_weight(&s(Phase::Main, -6.0, Some(20.0))),
        Ok(1.0)
    );
    assert_eq!(
        winds::drift_weight(&s(Phase::Drogue, -25.0, Some(10.0))),
        Ok(0.6)
    );
    assert_eq!(
        winds::drift_weight(&s(Phase::Drogue, -25.0, Some(1.0))),
        Err(DriftReject::Ejection)
    );
    assert_eq!(
        winds::drift_weight(&s(Phase::Ascent, 150.0, None)),
        Err(DriftReject::Ascent)
    );
    assert_eq!(winds::drift_weight(&s(Phase::Ascent, 10.0, None)), Ok(0.15));
}

#[test]
fn a_known_wind_is_recovered_from_synthetic_descent_drift() {
    let cfg = Config::reference();
    let mut weather = Snapshot::calm(SITE);
    weather.wind_mps = 3.0;
    weather.wind_from_deg = 270.0;
    weather.levels = vec![
        Level {
            h_agl_m: 300.0,
            speed_mps: 6.0,
            from_deg: 280.0,
            temp_c: None,
        },
        Level {
            h_agl_m: 1000.0,
            speed_mps: 10.0,
            from_deg: 300.0,
            temp_c: None,
        },
        Level {
            h_agl_m: 2000.0,
            speed_mps: 14.0,
            from_deg: 320.0,
            temp_c: None,
        },
    ];
    let env = weather.environment(
        cfg.environment.wind_shear_exponent,
        cfg.environment.wind_profile_cap,
    );
    let mut trace = Trace::new(1.0, 1.0);
    flight::descend(
        &cfg,
        &env,
        DescentStart {
            e: 0.0,
            n: 0.0,
            h: 2400.0,
            t: 0.0,
            drogue_in_s: Some(1.0),
            main_open: false,
        },
        DescentScale::default(),
        0.05,
        Some(&mut trace),
    );
    let main_t = trace
        .events
        .iter()
        .find(|e| e.0 == "main")
        .map(|e| e.1)
        .unwrap();
    let mut fw = FlightWinds::default();
    let pts: Vec<_> = trace
        .points
        .iter()
        .filter(|p| matches!(p.phase, "drogue" | "main"))
        .collect();
    for w in pts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let dt = b.t - a.t;
        if dt <= 0.0 {
            continue;
        }
        let phase = if b.phase == "main" {
            Phase::Main
        } else {
            Phase::Drogue
        };
        let since = if b.t >= main_t {
            b.t - main_t
        } else {
            b.t - 1.0
        };
        let _ = fw.add(&DriftSample {
            t_ms: (b.t * 1000.0) as i64,
            h_agl_m: 0.5 * (a.pos[2] + b.pos[2]),
            ve_mps: (b.pos[0] - a.pos[0]) / dt,
            vn_mps: (b.pos[1] - a.pos[1]) / dt,
            vu_mps: (b.pos[2] - a.pos[2]) / dt,
            phase,
            since_event_s: Some(since),
        });
    }
    let layers = fw.layers();
    assert!(layers.len() >= 10, "{}", layers.len());
    for l in &layers {
        let (te, tn) = env.wind.at(l.h_agl_m);
        let err = ((l.e_mps - te).powi(2) + (l.n_mps - tn).powi(2)).sqrt();
        assert!(
            err < 0.6,
            "layer {} m: est ({:.2},{:.2}) true ({te:.2},{tn:.2})",
            l.h_agl_m,
            l.e_mps,
            l.n_mps
        );
    }
    // Blended over a deliberately wrong forecast, the full-weight layers win.
    let base: Vec<ProfileLevel> = [500.0, 1500.0]
        .iter()
        .map(|h| ProfileLevel {
            h_agl_m: *h,
            speed_mps: 2.0,
            from_deg: 90.0,
            source: winds::FORECAST.into(),
            label: "forecast (Open-Meteo)".into(),
            ..Default::default()
        })
        .collect();
    let blended = winds::blend(&base, &layers, 300_000);
    let full: Vec<_> = blended
        .iter()
        .filter(|l| l.source == winds::ESTIMATED && l.weight.unwrap() >= winds::FULL_WEIGHT)
        .collect();
    assert!(!full.is_empty());
    for l in full {
        assert_eq!(l.label, winds::FLIGHT_TRACK_LABEL);
        let (te, tn) = env.wind.at(l.h_agl_m);
        let (e, n) = winds::wind_at(std::slice::from_ref(l), l.h_agl_m);
        assert!(((e - te).powi(2) + (n - tn).powi(2)).sqrt() < 0.6, "{l:?}");
    }
    assert!(blended.windows(2).all(|w| w[0].h_agl_m <= w[1].h_agl_m));
}
