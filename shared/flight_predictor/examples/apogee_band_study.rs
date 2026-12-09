//! The apogee band study (docs/flight-predictor.md, "Apogee band"): the band
//! the predictor served before (a 40-sample Monte Carlo of wind and the
//! scaling fit's impulse) against the band now, its contributors, a check of
//! the response surface against a Monte Carlo of full flights, and what each
//! better measurement would buy.
//!
//!   cargo run --release -p flight_predictor --example apogee_band_study [surface_c]
use flight_predictor::band::{self, Basis, Case};
use flight_predictor::geo::Rng;
use flight_predictor::motor::{self, MotorModel};
use flight_predictor::predict::{self, Inputs, Model, PhysicsSpec, Stage};
use flight_predictor::weather::{Site, Snapshot};
use flight_predictor::{flight, hybrid_fit};

fn pct(sorted: &[f64], p: f64) -> f64 {
    let x = p * (sorted.len() - 1) as f64;
    let (i, f) = (x.floor() as usize, x - x.floor());
    let j = (i + 1).min(sorted.len() - 1);
    sorted[i] + (sorted[j] - sorted[i]) * f
}

fn ft(m: f64) -> f64 {
    m / 0.3048
}

fn main() {
    let surface_c: f64 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(4.0);
    let site = Site {
        lat_deg: 31.758,
        lon_deg: -102.046,
        alt_msl_m: 890.016,
    };
    let mut w = Snapshot::calm(site);
    w.provider = "open_meteo".into();
    w.surface_temp_c = surface_c;
    w.wind_mps = 4.0;
    w.wind_from_deg = 300.0;
    w.gust_mps = 1.0;
    let mut scaling = Model::default();
    scaling.max_fill_kg = 9.0;
    let basis = Basis {
        fill_tolerance_kg: 0.1,
        weather_lead_h: 2.0,
        gust_mps: 1.0,
        ..Default::default()
    };
    let inputs = Inputs {
        stage: Stage::PreFillTargets,
        site,
        weather: w.clone(),
        tank_temp_c: surface_c,
        supercharge_psi: 750.0,
        target_apogee_m: Some(3048.0),
        band: basis.clone(),
        ..Default::default()
    };

    // ---------------------------------------------------------------- before
    println!(
        "== BEFORE (origin/dev): scaling fit, 40-sample MC of wind ±25 % / ±20° and impulse, p05–p95"
    );
    let (fill, _) = predict::fill_for_apogee(&scaling, &inputs, &scaling.motor_fit, 3048.0);
    let fm = motor::motor_for_fill(
        &scaling.vehicle,
        &scaling.motor_fit,
        fill,
        surface_c,
        750.0,
        scaling.tank_volume_l,
        1.0,
    );
    let fit = &scaling.motor_fit;
    let x = (fm.mean_pressure_pa / fit.p_ref_pa).ln();
    let ext = motor::MASS_EXTRAPOLATION_SIGMA * (fill / motor::REF_FILL_KG).ln().abs();
    println!(
        "fill {fill:.3} kg, impulse {:.0} N·s ±{:.1} % = √(fire {:.1}² + pressure exponent {:.1}² + fill extrapolation {:.1}²) %",
        fm.impulse_ns,
        fm.sigma_rel * 100.0,
        fit.sigma_c_rel * 100.0,
        x.abs() * fit.sigma_n * 100.0,
        ext * 100.0
    );
    let fly = |w: &Snapshot, k: f64| {
        let m = motor::motor_for_fill(
            &scaling.vehicle,
            fit,
            fill,
            surface_c,
            750.0,
            scaling.tank_volume_l,
            k,
        );
        let env = w.environment(
            scaling.vehicle.environment.wind_shear_exponent,
            scaling.vehicle.environment.wind_profile_cap,
        );
        flight::fly(&scaling.vehicle, &env, &m.motor, scaling.dt_s).apogee_m
    };
    let old = |n: usize, wind: bool, imp: bool| {
        let mut rng = Rng::new(1);
        let mut a = Vec::new();
        for _ in 0..n {
            let mut ww = w.clone();
            let (z1, z2, z3) = (rng.normal(), rng.normal(), rng.normal());
            if wind {
                ww.wind_mps = (ww.wind_mps * (1.0 + 0.25 * z1)).max(0.0);
                ww.wind_from_deg = (ww.wind_from_deg + 20.0 * z2).rem_euclid(360.0);
            }
            let k = if imp {
                (1.0 + fm.sigma_rel * z3).max(0.5)
            } else {
                1.0
            };
            a.push(fly(&ww, k));
        }
        a.sort_by(f64::total_cmp);
        let mean = a.iter().sum::<f64>() / n as f64;
        let var = a.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
        (pct(&a, 0.05), pct(&a, 0.95), var)
    };
    let (lo, hi, _) = old(40, true, true);
    let (_, _, vi) = old(2000, false, true);
    let (_, _, vw) = old(2000, true, false);
    println!(
        "old band {lo:.0}–{hi:.0} m ({:.0}–{:.0} ft); shares: impulse {:.1} %, wind {:.1} %; tank temperature, fill, drag, dry mass, air: not in the band",
        ft(lo),
        ft(hi),
        100.0 * vi / (vi + vw),
        100.0 * vw / (vi + vw)
    );

    // ----------------------------------------------------------------- after
    let motor_data = match flight_predictor::hybrid::loaded() {
        Ok(m) => m,
        Err(why) => {
            eprintln!("{why}");
            return;
        }
    };
    let pf = hybrid_fit::spec_fit(motor_data);
    let env = w.environment(
        scaling.vehicle.environment.wind_shear_exponent,
        scaling.vehicle.environment.wind_profile_cap,
    );
    let pad = flight::atmosphere(env.site_msl_m, env.temp_offset_k, env.p_sl_pa).1;
    let param = hybrid_fit::parameter_impulse_sigma(motor_data, &pf, 8.0, surface_c, 750.0, pad);
    let mut physics = scaling.clone();
    physics.physics = Some(PhysicsSpec {
        values: pf.values.clone(),
        grain: None,
        impulse_sigma_rel: (pf.impulse_sigma_rel.powi(2) + param * param).sqrt(),
    });
    println!(
        "\nphysics impulse σ = √(fire {:.1}² + fitted parameters {:.1}²) = {:.1} %",
        pf.impulse_sigma_rel * 100.0,
        param * 100.0,
        physics.physics.as_ref().unwrap().impulse_sigma_rel * 100.0
    );
    let show = |name: &str, model: &Model, inputs: &Inputs| {
        let t0 = std::time::Instant::now();
        let out = predict::run(model, inputs).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        let f = out
            .targets
            .as_ref()
            .map(|t| &t.flight)
            .or(out.current_fill.as_ref())
            .unwrap();
        let b = f.apogee_band.as_ref().unwrap();
        println!(
            "\n== {name}: fill {:.2} kg, {} motor, impulse {:.0} N·s; apogee {:.0} m; {:.0} % band {:.0}–{:.0} m ({:.0}–{:.0} ft), σ {:.0} m; {} flights; run {ms:.0} ms",
            f.fill_kg,
            f.motor_model,
            f.impulse_ns,
            f.apogee_m,
            b.confidence * 100.0,
            b.low_m,
            b.high_m,
            ft(b.low_m),
            ft(b.high_m),
            b.sigma_m,
            b.flights
        );
        for c in &b.contributors {
            println!(
                "  {:<22} {:>10}  {:>6.1} %  ±{:>4.0} m  {}",
                c.label,
                c.spread,
                c.share * 100.0,
                c.sigma_m,
                c.source
            );
        }
        f.clone()
    };
    show(
        "AFTER, targets, scaling motor (method only)",
        &scaling,
        &inputs,
    );
    let t = show(
        "AFTER, targets, physics motor (the planner's)",
        &physics,
        &inputs,
    );
    let mut est = inputs.clone();
    est.stage = Stage::PostFillEstimate;
    est.fill_kg = Some(t.fill_kg);
    est.band.tank_pressure_measured = true;
    est.band.pressure_measured = true;
    est.band.weather_lead_h = 0.0;
    show(
        "AFTER, estimate from the loaded fill (fill, tank PT, pad barometer measured; weather now)",
        &physics,
        &est,
    );

    // ---------------------------------------------------- surface vs full MC
    let pm = physics
        .physics
        .as_ref()
        .unwrap()
        .motor(&physics.vehicle, &w)
        .unwrap();
    let case = Case {
        cfg: &physics.vehicle,
        weather: &w,
        motor: &pm,
        fill_kg: t.fill_kg,
        tank_c: surface_c,
        supercharge_psi: 750.0,
        tank_volume_l: physics.tank_volume_l,
        dt: physics.dt_s,
        impulse_correction: None,
    };
    let table = band::spreads(
        &basis,
        pm.fill_motor(
            &physics.vehicle,
            t.fill_kg,
            surface_c,
            750.0,
            physics.tank_volume_l,
            1.0,
        )
        .sigma_rel,
        "x",
    );
    let n = 600;
    let mut rng = Rng::new(7);
    let mut a = Vec::new();
    let t0 = std::time::Instant::now();
    for _ in 0..n {
        // All inputs at once: one full flight per sample.
        let mut cfg = physics.vehicle.clone();
        let mut ww = w.clone();
        let mut d = std::collections::HashMap::new();
        for s in &table {
            d.insert(s.key.as_str(), s.sigma * rng.normal());
        }
        cfg.aero.cd_scale *= 1.0 + d["drag"];
        cfg.vehicle.dry_mass_kg += d["dry_mass"];
        let f = (ww.wind_mps.max(0.5) + d["wind"]) / ww.wind_mps.max(0.5);
        ww.wind_mps *= f.max(0.0);
        ww.surface_temp_c += d["air_temp"];
        ww.surface_pressure_pa =
            Some(flight::atmosphere(site.alt_msl_m, 0.0, 101_325.0).1 + d["air_pressure"] * 100.0);
        let m = pm.fill_motor(
            &cfg,
            t.fill_kg + d["fill"],
            surface_c + d["tank_temp"],
            750.0 + d["tank_pressure"],
            physics.tank_volume_l,
            1.0 + d["impulse"],
        );
        let env = ww.environment(
            cfg.environment.wind_shear_exponent,
            cfg.environment.wind_profile_cap,
        );
        a.push(flight::fly(&cfg, &env, &m.motor, physics.dt_s).apogee_m);
    }
    a.sort_by(f64::total_cmp);
    let (_, sb, _) = case.band(&basis, band::CONFIDENCE);
    println!(
        "\ncheck: full-flight MC ({n} flights, {:.0} ms) 90 % {:.0}–{:.0} m vs response surface {:.0}–{:.0} m",
        t0.elapsed().as_secs_f64() * 1e3,
        pct(&a, 0.05),
        pct(&a, 0.95),
        sb.low_m,
        sb.high_m
    );

    // ------------------------------------------------------ what would narrow it
    println!("\nwhat each measurement buys (targets, physics motor):");
    let what = |name: &str, f: &dyn Fn(&mut Vec<band::Spread>)| {
        let mut table = band::spreads(&basis, case.motor_now().sigma_rel, "x");
        f(&mut table);
        let nominal = case.fly().apogee_m;
        let b = band::compute(&table, nominal, band::CONFIDENCE, &mut |k, d| {
            case.fly_with(Some((k, d))).apogee_m
        });
        println!(
            "  {name:<58} {:.0}–{:.0} m (width {:.0} m, {:.0} ft)",
            b.low_m,
            b.high_m,
            b.high_m - b.low_m,
            ft(b.high_m - b.low_m)
        );
    };
    let set = |k: &'static str, v: f64| {
        move |t: &mut Vec<band::Spread>| {
            for s in t.iter_mut() {
                if s.key == k {
                    s.sigma = v;
                }
            }
        }
    };
    what("as is", &|_| {});
    what("tank temperature sensor (±1 °C)", &set("tank_temp", 1.0));
    what("a flown flight calibrates drag (±3 %)", &set("drag", 0.03));
    what(
        "dry mass re-weighed, grain in/out known (±0.1 kg)",
        &set("dry_mass", 0.1),
    );
    what(
        "impulse ±5 % (KG1000 gain checked with weights + a 2nd fire)",
        &set("impulse", 0.05),
    );
    what("impulse ±3 %", &set("impulse", 0.03));
    what("impulse ±5 % and drag ±3 %", &|t| {
        set("impulse", 0.05)(t);
        set("drag", 0.03)(t);
    });
}
