//! The live apogee: the committed IGT flights (`test-data/igt`, the FC's SD
//! sensor files: barometer 50 Hz, GPS 10 Hz, IMU 100 Hz) replayed through the
//! station's in-flight pipeline (fusion, burn tracker, path, band) at their
//! own rates, and the band and burn pieces on their own.
use crate::boost::{BoostTracker, LiftoffSource};
use crate::flight::{self, G0};
use crate::fusion::{BaroSample, FusionConfig, GpsFix, LIFTOFF_VU, StateEstimator};
use crate::inflight::{Boost, LiveApogee, Phase, Predictor, Sample, StateSigma};
use crate::predict::Model;
use crate::weather::{Site, Snapshot};
use serde_json::Value;
use std::path::PathBuf;

fn igt(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-data/igt")
        .join(name)
}

fn csv(path: PathBuf) -> Vec<Vec<f64>> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .skip(1)
        .map(|l| l.split(',').map(|v| v.trim().parse().unwrap()).collect())
        .collect()
}

/// One update of the replay.
struct Step {
    t_ms: i64,
    apogee: LiveApogee,
    path_apogee: Option<f64>,
    compute_ms: f64,
}

struct Replay {
    summary: Value,
    steps: Vec<Step>,
    tracker: BoostTracker,
}

impl Replay {
    fn actual(&self) -> f64 {
        self.summary["apogee_m_agl"].as_f64().unwrap()
    }
    fn t(&self, key: &str) -> i64 {
        (self.summary[key].as_f64().unwrap() * 1000.0) as i64
    }
    /// The newest update at or before `t_ms`.
    fn at(&self, t_ms: i64) -> &Step {
        self.steps.iter().rev().find(|s| s.t_ms <= t_ms).unwrap()
    }
}

#[derive(Clone, Copy)]
struct Opts {
    /// The motor the predictor is told (N·s); None: the flight's own.
    impulse_ns: Option<f64>,
    accel: bool,
    boost: bool,
    /// The told motor: the flight's own with its thrust scaled by this
    /// (same burn time).
    thrust_scale: Option<f64>,
}

const OPTS: Opts = Opts {
    impulse_ns: None,
    accel: true,
    boost: true,
    thrust_scale: None,
};

/// Replays `name` the way the station runs it: every sample feeds the fusion
/// (fixes and barometer) or the burn tracker (accelerometer) as it arrives;
/// an update runs on each fix and at most every 100 ms on the other sources,
/// always from the newest state (nothing queued).
fn replay(name: &str, o: Opts) -> Replay {
    let dir = igt(name);
    let summary: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("summary.json")).unwrap()).unwrap();
    let mut model = Model::default();
    model.vehicle.motor.total_impulse_ns = o
        .impulse_ns
        .or(summary["motor"]["total_impulse_ns"].as_f64());
    let site = Site {
        lat_deg: model.vehicle.environment.site_lat_deg,
        lon_deg: model.vehicle.environment.site_lon_deg,
        alt_msl_m: model.vehicle.environment.site_msl_m,
    };
    let mut weather = Snapshot::calm(site);
    weather.wind_mps = summary["wind"]["mps"].as_f64().unwrap();
    weather.wind_from_deg = summary["wind"]["from_deg"].as_f64().unwrap();
    let mut p = Predictor::new(&model, site, &weather);
    if let Some(k) = o.thrust_scale {
        let weak = p.motor().0.scaled(k, 1.0);
        p.set_motor(weak, "told motor");
    }
    let env = p.environment().clone();
    let mut est = StateEstimator::new(FusionConfig {
        site_msl_m: env.site_msl_m,
        temp_offset_k: env.temp_offset_k,
        p_sl_pa: env.p_sl_pa,
        burn_s: p.burn_s(),
    });
    let mut tracker = BoostTracker::default();
    // (t, kind, row): 0 GPS, 1 barometer, 2 IMU.
    let mut rows: Vec<(i64, u8, Vec<f64>)> = Vec::new();
    rows.extend(
        csv(dir.join("IGT/GPS0.CSV"))
            .into_iter()
            .map(|r| (r[0] as i64, 0, r)),
    );
    rows.extend(
        csv(dir.join("IGT/BARO0.CSV"))
            .into_iter()
            .map(|r| (r[0] as i64, 1, r)),
    );
    if o.accel {
        rows.extend(
            csv(dir.join("IGT/IMU0.CSV"))
                .into_iter()
                .map(|r| (r[0] as i64, 2, r)),
        );
    }
    rows.sort_by_key(|r| (r.0, r.1));
    let ms = |k: &str| (summary[k].as_f64().unwrap() * 1000.0) as i64;
    let (drogue, main, landing) = (ms("drogue_s"), ms("main_s"), ms("landing_s"));
    let launch = (summary["ignition_s"].as_f64().unwrap() * 1000.0) as i64;
    let mut steps = Vec::new();
    let mut last_update = i64::MIN;
    for (t, kind, r) in rows {
        let phase = if t >= landing {
            Phase::Landed
        } else if t >= main {
            Phase::Main
        } else if t >= drogue {
            Phase::Drogue
        } else {
            Phase::Ascent
        };
        est.set_phase(phase, t);
        match kind {
            0 => est.gps(&GpsFix {
                t_ms: t,
                lat_deg: r[1],
                lon_deg: r[2],
                alt_msl_m: Some(r[3]),
                vel_enu_mps: None,
                h_acc_m: None,
                v_acc_m: None,
            }),
            1 => {
                est.baro(&BaroSample {
                    t_ms: t,
                    alt_agl_m: Some(r[1]),
                    pressure_pa: Some(r[2]),
                });
            }
            _ => tracker.accel(t, [r[1], r[2], r[3]]),
        }
        if t < launch || t >= landing || (kind != 0 && t - last_update < 100) {
            continue;
        }
        last_update = t;
        let Some(s) = est.latest(phase) else {
            continue;
        };
        let started = std::time::Instant::now();
        if let Some(l) = est.liftoff_ms() {
            tracker.climb_liftoff(&p, l, LIFTOFF_VU);
        }
        let speed = (s.ve_mps.powi(2) + s.vn_mps.powi(2) + s.vu_mps.powi(2)).sqrt();
        tracker.update_thrust(&p, speed, s.alt_msl_m - site.alt_msl_m);
        let boost = tracker.boost(&p, s.t_ms).filter(|_| o.boost);
        let path = p.update_with(&s, boost.as_ref());
        let highest = est.highest_msl_m().map(|h| h - site.alt_msl_m);
        let apogee = p.apogee(&s, boost.as_ref(), &est.state_sigma(t), highest);
        steps.push(Step {
            t_ms: t,
            apogee,
            path_apogee: path.apogee_m_agl,
            compute_ms: started.elapsed().as_secs_f64() * 1000.0,
        });
    }
    let _ = &mut p;
    Replay {
        summary,
        steps,
        tracker,
    }
}

fn err_pct(r: &Replay, t_ms: i64) -> f64 {
    (r.at(t_ms).apogee.apogee_m_agl - r.actual()) / r.actual() * 100.0
}

fn report(name: &str, r: &Replay) {
    for (label, t) in [
        ("liftoff+2s", r.t("liftoff_s") + 2000),
        ("5% burnout", r.t("burnout_5pct_peak_s")),
        ("burnout+1s", r.t("burnout_s") + 1000),
        ("apogee-10s", r.t("apogee_s") - 10_000),
        ("apogee-5s", r.t("apogee_s") - 5000),
        ("apogee+2s", r.t("apogee_s") + 2000),
    ] {
        let s = r.at(t);
        eprintln!(
            "{name} {label}: {:.0} m [{:.0}, {:.0}] ({}) actual {:.0}, error {:+.1} %",
            s.apogee.apogee_m_agl,
            s.apogee.band.low_m,
            s.apogee.band.high_m,
            s.apogee.basis,
            r.actual(),
            err_pct(r, t)
        );
    }
}

/// Convergence on a clean flight: within 8 % off the burn, 3 % 5 s before
/// apogee, 1 % once it is measured; the band holds the actual apogee from
/// burnout on at least 80 % of the time and narrows as apogee comes.
fn assert_converges(name: &str) {
    let r = replay(name, OPTS);
    report(name, &r);
    let a = r.actual();
    assert!(
        err_pct(&r, r.t("burnout_s") + 1000).abs() < 8.0,
        "{name} after burnout"
    );
    assert!(
        err_pct(&r, r.t("apogee_s") - 5000).abs() < 3.0,
        "{name} 5 s before apogee"
    );
    assert!(
        err_pct(&r, r.t("apogee_s") + 2000).abs() < 1.0,
        "{name} after apogee"
    );
    let after: Vec<&Step> = r
        .steps
        .iter()
        .filter(|s| s.t_ms >= r.t("burnout_s") && s.t_ms <= r.t("apogee_s") + 5000)
        .collect();
    let held = after
        .iter()
        .filter(|s| s.apogee.band.low_m - 1.0 <= a && a <= s.apogee.band.high_m + 1.0)
        .count();
    assert!(
        held as f64 >= 0.8 * after.len() as f64,
        "{name}: the band held the apogee {held} of {} updates",
        after.len()
    );
    let width = |t: i64| {
        let b = &r.at(t).apogee.band;
        b.high_m - b.low_m
    };
    assert!(
        width(r.t("apogee_s") - 2000) < width(r.t("burnout_s") + 1000),
        "{name}: the band narrows toward apogee"
    );
    // The measured apogee wins once the climb is over.
    let late = r.at(r.t("drogue_s") + 3000);
    assert_eq!(late.apogee.basis, "measured");
    assert!(late.path_apogee.is_none());
}

#[test]
fn the_live_apogee_converges_on_the_committed_nominal_flight() {
    assert_converges("nominal_10k");
}

#[test]
fn the_live_apogee_converges_on_the_measured_motor_flight() {
    assert_converges("measured_motor");
}

#[test]
fn the_live_apogee_converges_in_high_wind() {
    assert_converges("high_wind");
}

/// The stress flights (noisy barometer, a false-descent step, ejection
/// spikes; IMU saturation, a barometer freeze, a GPS dropout and jump) still
/// end within 2 % once apogee is measured, and never on a wild value.
#[test]
fn the_live_apogee_stays_sane_on_the_stress_flights() {
    for name in ["early_apogee_noise", "off_nominal"] {
        let r = replay(name, OPTS);
        report(name, &r);
        assert!(
            err_pct(&r, r.t("apogee_s") + 3000).abs() < 2.0,
            "{name} after apogee"
        );
        assert!(
            err_pct(&r, r.t("apogee_s") - 5000).abs() < 6.0,
            "{name} 5 s before apogee"
        );
        for s in r.steps.iter().filter(|s| s.t_ms >= r.t("burnout_s")) {
            let e = (s.apogee.apogee_m_agl - r.actual()).abs() / r.actual();
            assert!(
                e < 0.25,
                "{name} at {} ms: {} m",
                s.t_ms,
                s.apogee.apogee_m_agl
            );
        }
    }
}

/// During the burn the path flies the rest of the motor: a coast-only
/// prediction from the same state is far short, the boost one is close.
#[test]
fn the_burn_is_flown_on_the_motor_and_beats_a_coast_from_the_same_state() {
    let with = replay("nominal_10k", OPTS);
    let without = replay(
        "nominal_10k",
        Opts {
            boost: false,
            ..OPTS
        },
    );
    let mid = with.t("liftoff_s") + 3000;
    let (w, c) = (err_pct(&with, mid).abs(), err_pct(&without, mid).abs());
    eprintln!("mid-burn error: boost {w:.1} %, coast only {c:.1} %");
    assert!(w < 10.0, "boost {w}");
    assert!(c > 3.0 * w, "coast {c} vs boost {w}");
    assert_eq!(with.at(mid).apogee.basis, "boost");
    let st = with.tracker.status();
    assert_eq!(st.liftoff_source, Some(LiftoffSource::Accelerometer));
    // Liftoff from the accelerometer within 0.1 s of the flight's.
    let liftoff = with.t("liftoff_s");
    assert!(
        (st.liftoff_ms.unwrap() - liftoff).abs() <= 100,
        "{:?}",
        st.liftoff_ms
    );
    assert_eq!(st.axis.map(|a| a.0), Some(2));
}

/// A motor model 15 % weak in thrust: the measured acceleration scales the rest of
/// the burn, so mid-burn the prediction is far nearer than the model alone.
#[test]
fn the_measured_acceleration_corrects_a_wrong_motor_model() {
    // The predictor is told a motor 15 % weaker in thrust over the same burn
    // (a burn-time error is not a thrust factor's to fix: that is what a
    // refined motor is for).
    let told = Opts {
        thrust_scale: Some(0.85),
        ..OPTS
    };
    let accel = replay("nominal_10k", told);
    let blind = replay(
        "nominal_10k",
        Opts {
            accel: false,
            ..told
        },
    );
    // Against the prediction with the right motor at the same moment, so the
    // model's own bias in the burn does not enter.
    let right = replay("nominal_10k", OPTS);
    let t = accel.t("liftoff_s") + 4000;
    let apo = |r: &Replay| r.at(t).apogee.apogee_m_agl;
    let (a, b) = (
        (apo(&accel) - apo(&right)).abs(),
        (apo(&blind) - apo(&right)).abs(),
    );
    let k = accel.tracker.thrust_factor().unwrap();
    eprintln!(
        "motor 15 % weak, 4 s into the burn: off the right-motor prediction by {a:.0} m with the accelerometer, {b:.0} m without; factor {k:.3}"
    );
    assert!((1.10..1.26).contains(&k), "factor {k}");
    assert!(a < 0.4 * b, "with {a} vs without {b}");
    assert_eq!(
        accel.at(t).apogee.boost.unwrap().thrust_source,
        "accelerometer"
    );
    // Without an accelerometer liftoff comes from the climb rate.
    assert_eq!(
        blind.tracker.status().liftoff_source,
        Some(LiftoffSource::ClimbRate)
    );
}

/// Timing: every update (path and band) on the replay, in budget.
#[test]
fn live_apogee_updates_stay_in_their_time_budget() {
    let r = replay("nominal_10k", OPTS);
    let mut t: Vec<f64> = r.steps.iter().map(|s| s.compute_ms).collect();
    t.sort_by(f64::total_cmp);
    let (median, p95, max) = (t[t.len() / 2], t[t.len() * 95 / 100], t[t.len() - 1]);
    eprintln!(
        "{} updates: median {median:.2} ms, p95 {p95:.2} ms, max {max:.2} ms",
        t.len()
    );
    // The station runs release builds; debug builds are about 10x slower.
    let (b50, b95) = if cfg!(debug_assertions) {
        (150.0, 400.0)
    } else {
        (15.0, 40.0)
    };
    assert!(median < b50 && p95 < b95, "median {median} p95 {p95}");
    // Updates keep coming at the data rate: no gap over 0.5 s in flight.
    let gaps = r
        .steps
        .windows(2)
        .map(|w| w[1].t_ms - w[0].t_ms)
        .max()
        .unwrap();
    assert!(gaps <= 500, "largest gap {gaps} ms");
}

fn site() -> Site {
    Site {
        lat_deg: 31.758,
        lon_deg: -102.046,
        alt_msl_m: 890.0,
    }
}

fn coasting(t_ms: i64, agl: f64, vu: f64, phase: Phase) -> Sample {
    Sample {
        t_ms,
        lat_deg: 31.758,
        lon_deg: -102.046,
        alt_msl_m: 890.0 + agl,
        ve_mps: 3.0,
        vn_mps: 1.0,
        vu_mps: vu,
        phase,
    }
}

const SIGMA: StateSigma = StateSigma {
    alt_m: 4.0,
    vu_mps: 3.0,
    source: "test",
};

#[test]
fn the_band_is_a_90_percent_interval_around_the_apogee_and_narrows_with_less_climb_left() {
    let p = Predictor::new(&Model::default(), site(), &Snapshot::calm(site()));
    let early = p.apogee(
        &coasting(0, 800.0, 180.0, Phase::Ascent),
        None,
        &SIGMA,
        None,
    );
    let late = p.apogee(
        &coasting(0, 1400.0, 40.0, Phase::Ascent),
        None,
        &SIGMA,
        None,
    );
    for a in [&early, &late] {
        assert_eq!(a.basis, "coast");
        assert!((a.band.confidence - 0.9).abs() < 1e-9);
        assert!(
            a.band.low_m < a.apogee_m_agl && a.apogee_m_agl < a.band.high_m,
            "{a:?}"
        );
        assert!(a.predicted);
        assert!(a.time_to_apogee_s.unwrap() > 0.0);
        let keys: Vec<&str> = a.band.contributors.iter().map(|c| c.key.as_str()).collect();
        for k in ["altitude", "climb_rate", "drag"] {
            assert!(keys.contains(&k), "{keys:?}");
        }
        let shares: f64 = a.band.contributors.iter().map(|c| c.share).sum();
        assert!((shares - 1.0).abs() < 0.01);
    }
    let w = |a: &LiveApogee| a.band.high_m - a.band.low_m;
    assert!(w(&late) < w(&early), "{} vs {}", w(&late), w(&early));
    // A wider state σ widens the band.
    let loose = StateSigma {
        alt_m: 20.0,
        vu_mps: 12.0,
        source: "test",
    };
    let wide = p.apogee(
        &coasting(0, 800.0, 180.0, Phase::Ascent),
        None,
        &loose,
        None,
    );
    assert!(w(&wide) > w(&early));
}

#[test]
fn once_the_climb_ends_the_apogee_is_the_highest_altitude_measured() {
    let p = Predictor::new(&Model::default(), site(), &Snapshot::calm(site()));
    // Descending before the drogue: the highest altitude, not the current one.
    let a = p.apogee(
        &coasting(0, 2980.0, -12.0, Phase::Ascent),
        None,
        &SIGMA,
        Some(3000.0),
    );
    assert_eq!(a.basis, "measured");
    assert_eq!(a.apogee_m_agl, 3000.0);
    assert!(a.band.low_m <= 3000.0 && a.band.high_m >= 3000.0);
    assert!(a.band.high_m - a.band.low_m < 20.0);
    assert!(a.time_to_apogee_s.is_none());
    // Under a canopy too.
    let d = p.apogee(
        &coasting(0, 2500.0, -25.0, Phase::Drogue),
        None,
        &SIGMA,
        Some(3000.0),
    );
    assert_eq!((d.basis.as_str(), d.apogee_m_agl), ("measured", 3000.0));
    // Climbing, nothing is predicted below what was measured, and the band
    // reaches below the measured peak only by that reading's own error.
    let c = p.apogee(
        &coasting(0, 100.0, 5.0, Phase::Ascent),
        None,
        &SIGMA,
        Some(400.0),
    );
    let z = crate::band::z_for(crate::band::CONFIDENCE);
    assert!(c.apogee_m_agl >= 400.0);
    assert!(c.band.low_m >= 400.0 - z * SIGMA.alt_m - 0.1);
}

#[test]
fn the_burn_adds_the_thrust_input_and_a_stronger_motor_flies_higher() {
    let p = Predictor::new(&Model::default(), site(), &Snapshot::calm(site()));
    let tb = p.liftoff_motor_time_s() + 1.0;
    let s = coasting(0, 30.0, 40.0, Phase::Ascent);
    let boost = |k: f64| Boost {
        motor_time_s: tb,
        thrust_factor: k,
        thrust_sigma: 0.1,
        thrust_source: "motor_model",
    };
    let nominal = p.apogee(&s, Some(&boost(1.0)), &SIGMA, None);
    assert_eq!(nominal.basis, "boost");
    assert_eq!(nominal.band.contributors[0].key, "thrust");
    let strong = p.apogee(&s, Some(&boost(1.1)), &SIGMA, None);
    assert!(strong.apogee_m_agl > nominal.apogee_m_agl + 50.0);
    let coast = p.apogee(&s, None, &SIGMA, None);
    assert!(nominal.apogee_m_agl > coast.apogee_m_agl + 500.0);
    // Past the burn the boost is ignored.
    let over = Boost {
        motor_time_s: p.burn_s() + 1.0,
        ..boost(1.0)
    };
    assert_eq!(p.apogee(&s, Some(&over), &SIGMA, None).basis, "coast");
}

/// The thrust ratio reads the predictor's own model back: the specific force
/// the model's thrust gives (less drag) at a burn time is a ratio of 1.
#[test]
fn the_thrust_ratio_of_the_models_own_acceleration_is_one() {
    let p = Predictor::new(&Model::default(), site(), &Snapshot::calm(site()));
    let tb = p.liftoff_motor_time_s() + 2.0;
    let thrust = p
        .motor()
        .0
        .thrust_at(tb, flight::atmosphere(890.0 + 300.0, 0.0, 101_325.0).1);
    let m = p.mass_at(tb);
    let r_zero_speed = p.thrust_ratio(tb, thrust / m, 0.0, 300.0).unwrap();
    assert!((r_zero_speed - 1.0).abs() < 0.02, "{r_zero_speed}");
    // At speed the drag adds back: the same reading is more thrust.
    assert!(p.thrust_ratio(tb, thrust / m, 150.0, 300.0).unwrap() > r_zero_speed);
    // Not in the tail-off.
    assert!(
        p.thrust_ratio(p.burn_s() - 0.01, 10.0, 100.0, 1000.0)
            .is_none()
    );
}

#[test]
fn the_tracker_finds_the_axis_on_the_pad_and_liftoff_from_two_high_samples() {
    let p = Predictor::new(&Model::default(), site(), &Snapshot::calm(site()));
    let mut t = BoostTracker::default();
    // Mounted upside down along x: −1 g on the pad.
    for i in 0..50 {
        t.accel(i * 10, [-G0, 0.1, 0.2]);
    }
    assert!(t.liftoff_ms().is_none() && t.boost(&p, 500).is_none());
    t.accel(500, [-3.0 * G0, 0.0, 0.0]);
    assert!(t.liftoff_ms().is_none(), "one sample is not liftoff");
    t.accel(510, [-3.0 * G0, 0.0, 0.0]);
    assert_eq!(t.liftoff_ms(), Some(510));
    assert_eq!(t.status().axis, Some((0, -1.0)));
    // The climb-rate fallback never overrides the accelerometer.
    t.climb_liftoff(&p, 900, LIFTOFF_VU);
    assert_eq!(t.liftoff_ms(), Some(510));
    let b = t.boost(&p, 1510).unwrap();
    assert!((b.motor_time_s - (p.liftoff_motor_time_s() + 1.0)).abs() < 1e-6);
    assert_eq!((b.thrust_factor, b.thrust_source), (1.0, "motor_model"));
    // Non-finite samples are ignored.
    t.accel(1600, [f64::NAN, 0.0, 0.0]);
    assert_eq!(t.status().accel_samples, 52);
}

#[test]
fn a_better_motor_can_be_supplied_and_a_broken_one_is_refused() {
    let mut p = Predictor::new(&Model::default(), site(), &Snapshot::calm(site()));
    let base = p.motor().0.clone();
    p.set_motor(base.thrust_scaled(1.2), "refined motor model");
    assert_eq!(p.motor().1, "refined motor model");
    let s = coasting(0, 30.0, 40.0, Phase::Ascent);
    let b = Boost {
        motor_time_s: p.liftoff_motor_time_s() + 1.0,
        thrust_factor: 1.0,
        thrust_sigma: 0.04,
        thrust_source: "accelerometer",
    };
    let a = p.apogee(&s, Some(&b), &SIGMA, None);
    assert_eq!(a.motor, "refined motor model");
    p.set_motor(
        flight::Motor::new(vec![0.0], vec![0.0], 1.0, 0.07, 0.0, 0.0),
        "empty",
    );
    assert_eq!(p.motor().1, "refined motor model");
}

/// Back-pressure: F(h) = F_pad + (p_pad − p(h)) · A_exit on synthetic
/// numbers: a flat 1000 N curve through a 100 mm exit gains the pressure
/// drop times 78.5 cm² at altitude, nothing at the pad; a physics motor keeps
/// its own area and reference; no exit diameter, no correction (the hook).
#[test]
fn the_thrust_follows_the_back_pressure_with_altitude() {
    use crate::inflight::with_back_pressure;
    let env = Predictor::new(&Model::default(), site(), &Snapshot::calm(site()))
        .environment()
        .clone();
    let p_at =
        |h_agl: f64| flight::atmosphere(env.site_msl_m + h_agl, env.temp_offset_k, env.p_sl_pa).1;
    let flat = flight::Motor::new(
        vec![0.0, 1.0, 2.0],
        vec![1000.0, 1000.0, 1000.0],
        5.0,
        0.1,
        0.0,
        0.0,
    );
    let (m, text) = with_back_pressure(flat.clone(), &env);
    let area = std::f64::consts::PI / 4.0 * 0.01;
    assert!((m.exit_area_m2 - area).abs() < 1e-12);
    assert!(text.unwrap().contains("100 mm"));
    assert!(
        (m.thrust_at(0.5, p_at(0.0)) - 1000.0).abs() < 1e-6,
        "the pad thrust is the curve"
    );
    let expected = 1000.0 + (p_at(0.0) - p_at(3000.0)) * area;
    assert!((m.thrust_at(0.5, p_at(3000.0)) - expected).abs() < 1e-6);
    // About 25 kPa less at 3 km: roughly 200 N more through this exit.
    assert!(
        expected - 1000.0 > 150.0 && expected - 1000.0 < 300.0,
        "{expected}"
    );
    // A physics motor keeps the area and pad pressure it was computed with.
    let mut physics = flat.clone();
    physics.exit_area_m2 = 0.004;
    physics.pa_ref = 95_000.0;
    let (kept, _) = with_back_pressure(physics, &env);
    assert_eq!((kept.exit_area_m2, kept.pa_ref), (0.004, 95_000.0));
    // No exit diameter: the curve flies unchanged and nothing is claimed.
    let bare = flight::Motor::new(vec![0.0, 1.0, 2.0], vec![1000.0; 3], 5.0, 0.0, 0.0, 0.0);
    let (same, none) = with_back_pressure(bare, &env);
    assert!(none.is_none());
    assert_eq!(same.thrust_at(0.5, p_at(3000.0)), 1000.0);
    // The predictor says which correction it flies.
    let mut p = Predictor::new(&Model::default(), site(), &Snapshot::calm(site()));
    assert!(p.back_pressure().is_some());
    p.set_motor(flat, "synthetic");
    let a = p.apogee(&coasting(0, 30.0, 40.0, Phase::Ascent), None, &SIGMA, None);
    assert!(a.back_pressure.unwrap().contains("100 mm"));
}
