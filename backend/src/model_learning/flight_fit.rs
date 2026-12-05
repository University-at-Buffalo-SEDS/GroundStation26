//! What a flown flight teaches (docs/model-learning.md, "Flights"): the drag
//! against Mach in the coast, the descent rates under the drogue and the main,
//! the deployment timing, and how far the landing fell from the prediction
//! against the predicted landing ellipse.
use super::stats::{self, Shrunk};
use crate::apogee_planner::flight::{self, Config, Environment};
use crate::apogee_planner::weather::{Site, Snapshot};
use crate::fire_archive::Review;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One recorded sample: time (s, any zero), the barometric altitude AGL and,
/// from a GPS fix, the position east/north of the pad and the GPS altitude AGL.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sample {
    pub t_s: f64,
    pub alt_agl_m: Option<f64>,
    pub e_m: Option<f64>,
    pub n_m: Option<f64>,
    pub gps_alt_m: Option<f64>,
}

/// The altitude series: the barometer's when it has one, else the GPS's.
fn altitudes(rec: &FlightRecord) -> Vec<(f64, f64)> {
    let baro: Vec<(f64, f64)> = rec
        .samples
        .iter()
        .filter_map(|s| s.alt_agl_m.map(|a| (s.t_s, a)))
        .collect();
    if baro.len() >= 20 {
        return baro;
    }
    rec.samples
        .iter()
        .filter_map(|s| s.gps_alt_m.or(s.alt_agl_m).map(|a| (s.t_s, a)))
        .collect()
}

/// Flight events on the samples' clock.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Events {
    pub ignition_s: Option<f64>,
    pub burnout_s: Option<f64>,
    pub apogee_s: Option<f64>,
    pub apogee_agl_m: Option<f64>,
    pub drogue_s: Option<f64>,
    pub main_s: Option<f64>,
    pub main_alt_agl_m: Option<f64>,
    pub landing_s: Option<f64>,
}

/// The landing ellipse a prediction gave (95 %).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PredictedEllipse {
    pub semi_major_m: f64,
    pub semi_minor_m: f64,
    pub major_bearing_deg: f64,
}

/// What the station predicted before the flight.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Predicted {
    pub plan_id: Option<String>,
    pub apogee_m: Option<f64>,
    pub landing_en_m: Option<[f64; 2]>,
    pub ellipse: Option<PredictedEllipse>,
}

/// A flown flight kept for the learning: `<data>/model_learning/flights/<id>.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FlightRecord {
    pub id: String,
    pub label: String,
    /// `live` (recorded by the station), `import` or `igt` (a committed mock flight).
    pub source: String,
    pub created_ms: i64,
    /// Simulated data (a simulated source: firmware sim or flight sim; the
    /// integrated ground test's replayed flight; a mock flight) stays out of
    /// the learning unless the operator includes it. HITL on hardware is real.
    pub simulated: bool,
    pub site: Option<Site>,
    /// The weather the flight flew (the applied plan's, else the station's).
    pub weather: Option<Snapshot>,
    /// The mass under the canopies and in the coast (dry + residual), kg.
    pub descent_mass_kg: Option<f64>,
    pub samples: Vec<Sample>,
    pub events: Events,
    pub landing_en_m: Option<[f64; 2]>,
    pub predicted: Option<Predicted>,
    pub review: Review,
}

impl FlightRecord {
    pub(crate) fn usable(&self) -> bool {
        self.review.status == "accepted" && !self.review.exclude_from_fit
    }
}

/// Mach bins of the drag table: (low, high) edges.
pub(crate) const MACH_BINS: [(f64, f64); 6] = [
    (0.25, 0.40),
    (0.40, 0.55),
    (0.55, 0.70),
    (0.70, 0.85),
    (0.85, 1.00),
    (1.00, 1.30),
];
/// Coast windows slower than this carry too little drag to measure against
/// barometer noise (under 0.5 m/s² of drag on this vehicle).
const MIN_COAST_SPEED: f64 = 70.0;
/// The coast is measured in windows this long (s), every half window: the
/// acceleration of a quadratic fit improves as the window's length to the 2.5.
const DRAG_WINDOW_S: f64 = 4.0;

/// What one flight measured (each with its σ), or why not.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub(crate) struct FlightObs {
    pub id: String,
    /// Drogue rate at the vehicle's drogue reference altitude, m/s.
    pub drogue_rate: Option<(f64, f64)>,
    /// Main rate at the ground, m/s.
    pub main_rate: Option<(f64, f64)>,
    pub drogue_delay_s: Option<(f64, f64)>,
    pub main_alt_m: Option<(f64, f64)>,
    /// Per Mach bin: (measured Cd / model Cd, σ, points).
    pub cd_ratio: Vec<Option<(f64, f64, usize)>>,
    /// Landing miss (east, north m) and its squared Mahalanobis distance in the
    /// predicted 95 % ellipse (None without an ellipse).
    pub landing_miss: Option<([f64; 2], Option<f64>)>,
    pub notes: Vec<String>,
}

fn environment(rec: &FlightRecord, cfg: &Config) -> Environment {
    match &rec.weather {
        Some(w) => {
            let mut w = w.clone();
            if let Some(s) = rec.site {
                w.site = s;
            }
            w.environment(
                cfg.environment.wind_shear_exponent,
                cfg.environment.wind_profile_cap,
            )
        }
        None => {
            let site = rec.site.unwrap_or(Site {
                lat_deg: cfg.environment.site_lat_deg,
                lon_deg: cfg.environment.site_lon_deg,
                alt_msl_m: cfg.environment.site_msl_m,
            });
            Environment {
                site_msl_m: site.alt_msl_m,
                site_lat_deg: site.lat_deg,
                temp_offset_k: 0.0,
                p_sl_pa: 101_325.0,
                wind: flight::WindProfile::power_law(0.0, 0.0, 0.14, 1.4),
                gusts: None,
            }
        }
    }
}

fn rho(env: &Environment, h_agl: f64) -> f64 {
    flight::atmosphere(
        env.site_msl_m + h_agl.max(0.0),
        env.temp_offset_k,
        env.p_sl_pa,
    )
    .2
}

/// Descent rates over 4 s windows in [t0, t1], each scaled to the density at
/// `ref_h` (terminal speed goes as 1/√ρ): (median, σ of the median, windows).
fn rate_in(
    rec: &FlightRecord,
    env: &Environment,
    t0: f64,
    t1: f64,
    ref_h: f64,
) -> Option<(f64, f64)> {
    let pts: Vec<(f64, f64)> = altitudes(rec)
        .into_iter()
        .filter(|p| p.0 >= t0 && p.0 <= t1)
        .collect();
    let rho_ref = rho(env, ref_h);
    let mut rates = Vec::new();
    let mut start = t0;
    while start + 4.0 <= t1 {
        let w: Vec<&(f64, f64)> = pts
            .iter()
            .filter(|p| p.0 >= start && p.0 < start + 4.0)
            .collect();
        let xs: Vec<f64> = w.iter().map(|p| p.0).collect();
        let ys: Vec<f64> = w.iter().map(|p| p.1).collect();
        if let Some((_, b, _)) = stats::line(&xs, &ys)
            && b < -0.5
        {
            let h = ys.iter().sum::<f64>() / ys.len() as f64;
            rates.push(-b * (rho(env, h) / rho_ref).sqrt());
        }
        start += 4.0;
    }
    if rates.len() < 2 {
        return None;
    }
    let m = stats::median(&rates);
    let s = (stats::mad(&rates) / (rates.len() as f64).sqrt()).max(0.02 * m);
    Some((m, s))
}

/// A local quadratic fit of a series around `t` over ±`half` s: (value, rate, acceleration).
fn local_quad(pts: &[(f64, f64)], t: f64, half: f64) -> Option<[f64; 3]> {
    let w: Vec<(f64, f64)> = pts
        .iter()
        .filter(|p| (p.0 - t).abs() <= half)
        .map(|p| (p.0 - t, p.1))
        .collect();
    if w.len() < 5 {
        return None;
    }
    let mut a = vec![vec![0.0; 3]; 3];
    let mut b = vec![0.0; 3];
    for (x, y) in &w {
        let f = [1.0, *x, x * x];
        for i in 0..3 {
            b[i] += f[i] * y;
            for j in 0..3 {
                a[i][j] += f[i] * f[j];
            }
        }
    }
    let c = stats::solve(&a, &b)?;
    Some([c[0], c[1], 2.0 * c[2]])
}

/// The coast's drag, measured against the model's, per Mach bin. The drag
/// acts along the airflow, so the vertical acceleration alone gives it:
/// `a_z = −k·v_z/v − g`, from a quadratic fit of the altitude over 4 s
/// windows; the horizontal velocity (GPS) only enters the airspeed. Windows
/// where the flight is less than 30° from horizontal are skipped.
fn cd_ratios(
    rec: &FlightRecord,
    cfg: &Config,
    env: &Environment,
) -> Vec<Option<(f64, f64, usize)>> {
    let (Some(t0), Some(t1)) = (
        rec.events.burnout_s.map(|b| b + 0.5 + DRAG_WINDOW_S / 2.0),
        rec.events.apogee_s.map(|a| a - 1.0 - DRAG_WINDOW_S / 2.0),
    ) else {
        return vec![None; MACH_BINS.len()];
    };
    let near = |t: f64| t >= t0 - DRAG_WINDOW_S && t <= t1 + DRAG_WINDOW_S;
    let alt: Vec<(f64, f64)> = altitudes(rec).into_iter().filter(|p| near(p.0)).collect();
    let east: Vec<(f64, f64)> = rec
        .samples
        .iter()
        .filter(|s| near(s.t_s))
        .filter_map(|s| Some((s.t_s, s.e_m?)))
        .collect();
    let north: Vec<(f64, f64)> = rec
        .samples
        .iter()
        .filter(|s| near(s.t_s))
        .filter_map(|s| Some((s.t_s, s.n_m?)))
        .collect();
    let mass = rec.descent_mass_kg.unwrap_or(
        cfg.vehicle.dry_mass_kg + cfg.motor.propellant_mass_kg * cfg.motor.residual_fraction,
    );
    let (aref, len) = flight::reference_area_length(cfg);
    let mut model = cfg.clone();
    model.aero.cd_scale = 1.0;
    model.aero.cd_mach.clear();
    // Per bin: (observed drag deceleration, the model's) at each point.
    let mut pairs: Vec<Vec<(f64, f64)>> = vec![Vec::new(); MACH_BINS.len()];
    let mut t = t0;
    while t <= t1 {
        if let Some(z) = local_quad(&alt, t, DRAG_WINDOW_S / 2.0) {
            let h = z[0];
            let ve = local_quad(&east, t, DRAG_WINDOW_S / 2.0).map_or(0.0, |f| f[1]);
            let vn = local_quad(&north, t, DRAG_WINDOW_S / 2.0).map_or(0.0, |f| f[1]);
            let (_, _, rho, a_snd, mu) =
                flight::atmosphere(env.site_msl_m + h.max(0.0), env.temp_offset_k, env.p_sl_pa);
            let g = flight::gravity(env.site_lat_deg, env.site_msl_m + h);
            let (we, wn) = env.wind.at(h);
            let vair = [ve - we, vn - wn, z[1]];
            let v = (vair[0].powi(2) + vair[1].powi(2) + vair[2].powi(2)).sqrt();
            if v >= MIN_COAST_SPEED && vair[2] / v >= 0.5 {
                let k_obs = -(z[2] + g) * v / vair[2];
                let mach = v / a_snd;
                let cd_model = flight::drag_coefficient(&model, mach, rho * v * len / mu);
                let k_model = 0.5 * rho * v * v * aref * cd_model / mass;
                if let Some(b) = MACH_BINS
                    .iter()
                    .position(|(lo, hi)| mach >= *lo && mach < *hi)
                    && k_obs.is_finite()
                    && k_model > 0.0
                {
                    pairs[b].push((k_obs, k_model));
                }
            }
        }
        t += DRAG_WINDOW_S / 2.0;
    }
    pairs
        .iter()
        .map(|v| {
            // The least-squares scale of the model's drag to the observed, so
            // the windows with the most drag count most; its σ from the scatter,
            // with the half-window overlap (two windows per independent one).
            (v.len() >= 2).then(|| {
                let skk: f64 = v.iter().map(|p| p.1 * p.1).sum();
                let s = v.iter().map(|p| p.0 * p.1).sum::<f64>() / skk;
                let rss: f64 = v.iter().map(|p| (p.0 - s * p.1).powi(2)).sum();
                let sigma = (rss / (v.len() - 1).max(1) as f64 / skk * 2.0).sqrt();
                (s, sigma.max(0.01), v.len())
            })
        })
        .collect()
}

/// Everything one flight measures.
pub(crate) fn observe(rec: &FlightRecord, cfg: &Config) -> FlightObs {
    let env = environment(rec, cfg);
    let ev = &rec.events;
    let r = &cfg.recovery;
    let mut o = FlightObs {
        id: rec.id.clone(),
        ..Default::default()
    };
    let end = ev
        .landing_s
        .or_else(|| rec.samples.last().map(|s| s.t_s))
        .unwrap_or(0.0);
    if let Some(d) = ev.drogue_s {
        let stop = ev.main_s.unwrap_or(end) - 2.0;
        o.drogue_rate = rate_in(rec, &env, d + 4.0, stop, r.drogue_rate_ref_alt_agl_m);
        if o.drogue_rate.is_none() {
            o.notes
                .push("too few altitude samples under the drogue for a rate".into());
        }
    }
    if let Some(m) = ev.main_s {
        // Stop above the ground: the last metres include the touchdown.
        let stop = rec
            .samples
            .iter()
            .filter(|s| s.t_s > m && s.alt_agl_m.is_some_and(|a| a > 15.0))
            .map(|s| s.t_s)
            .fold(m, f64::max);
        o.main_rate = rate_in(rec, &env, m + 4.0, stop.min(end), 0.0);
    }
    if let (Some(a), Some(d)) = (ev.apogee_s, ev.drogue_s) {
        o.drogue_delay_s = Some((d - a, 0.15));
    }
    if let Some(h) = ev.main_alt_agl_m {
        o.main_alt_m = Some((h, 8.0));
    }
    o.cd_ratio = cd_ratios(rec, cfg, &env);
    if let (Some(land), Some(p)) = (rec.landing_en_m, rec.predicted.as_ref())
        && let Some(pl) = p.landing_en_m
    {
        let d = [land[0] - pl[0], land[1] - pl[1]];
        let m2 = p.ellipse.filter(|e| e.semi_minor_m > 0.0).map(|e| {
            let k = 5.991_f64.sqrt();
            let (s1, s2) = (e.semi_major_m / k, e.semi_minor_m / k);
            let b = e.major_bearing_deg.to_radians();
            let u = [b.sin(), b.cos()];
            let along = d[0] * u[0] + d[1] * u[1];
            let across = -d[0] * u[1] + d[1] * u[0];
            (along / s1).powi(2) + (across / s2).powi(2)
        });
        o.landing_miss = Some((d, m2));
    }
    o
}

/// The flights' learned recovery, drag table and dispersion scale.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub(crate) struct FlightFit {
    pub drogue_rate: Option<Shrunk>,
    pub main_rate: Option<Shrunk>,
    pub drogue_delay: Option<Shrunk>,
    pub main_alt: Option<Shrunk>,
    /// (Mach centre, estimate) for bins any flight measured.
    pub cd_bins: Vec<(f64, Shrunk)>,
    pub dispersion_scale: Option<f64>,
    pub dispersion_flights: usize,
    pub landing_bias_en_m: Option<[f64; 2]>,
    /// (flight id, component, reason).
    pub rejected: Vec<(String, String, String)>,
    pub observations: Vec<FlightObs>,
}

/// Flights of prior weight in the dispersion scale (it starts at 1).
const DISPERSION_PRIOR_FLIGHTS: f64 = 3.0;
/// A landing further than this (squared Mahalanobis, about 7 σ) is a recovery
/// failure (no main, a tangle), not dispersion.
const DISPERSION_GATE_M2: f64 = 50.0;

/// Combines the flights with the vehicle's values as the prior.
pub(crate) fn aggregate(flights: &[FlightRecord], cfg: &Config) -> FlightFit {
    let obs: Vec<FlightObs> = flights.iter().map(|f| observe(f, cfg)).collect();
    let r = &cfg.recovery;
    let mut fit = FlightFit::default();
    let mut component = |name: &str,
                         get: &dyn Fn(&FlightObs) -> Option<(f64, f64)>,
                         prior: (f64, f64),
                         plausible: (f64, f64)|
     -> Option<Shrunk> {
        let idx: Vec<usize> = (0..obs.len()).filter(|i| get(&obs[*i]).is_some()).collect();
        if idx.is_empty() {
            return None;
        }
        let vals: Vec<(f64, f64)> = idx.iter().map(|i| get(&obs[*i]).unwrap()).collect();
        let s = stats::shrink(prior, &vals, plausible, name);
        for rj in &s.rejected {
            fit.rejected.push((
                obs[idx[rj.index]].id.clone(),
                name.to_string(),
                rj.reason.clone(),
            ));
        }
        Some(Shrunk {
            used: s.used.iter().map(|k| idx[*k]).collect(),
            ..s
        })
    };
    let dr = r.drogue_descent_mps;
    fit.drogue_rate = component(
        "drogue descent rate",
        &|o| o.drogue_rate,
        (dr, 0.10 * dr),
        (0.5 * dr, 2.0 * dr),
    );
    let mr = r.main_descent_mps;
    fit.main_rate = component(
        "main descent rate",
        &|o| o.main_rate,
        (mr, 0.10 * mr),
        (0.5 * mr, 2.0 * mr),
    );
    fit.drogue_delay = component(
        "drogue delay after apogee",
        &|o| o.drogue_delay_s,
        (r.drogue_delay_after_apogee_s, 0.5),
        (0.0, 10.0),
    );
    let ma = r.main_deploy_alt_agl_m;
    fit.main_alt = component(
        "main deployment altitude",
        &|o| o.main_alt_m,
        (ma, 30.0),
        (0.4 * ma, 2.0 * ma),
    );
    for (b, (lo, hi)) in MACH_BINS.iter().enumerate() {
        let name = format!("drag at Mach {lo:.2}-{hi:.2}");
        let get = |o: &FlightObs| o.cd_ratio.get(b).copied().flatten().map(|(m, s, _)| (m, s));
        if let Some(s) = component(&name, &get, (1.0, 0.10), (0.5, 2.0)) {
            fit.cd_bins.push((0.5 * (lo + hi), s));
        }
    }
    let mut m2s = Vec::new();
    let mut misses = Vec::new();
    for o in &obs {
        if let Some((d, m2)) = o.landing_miss {
            match m2 {
                Some(m2) if m2 > DISPERSION_GATE_M2 => fit.rejected.push((
                    o.id.clone(),
                    "landing dispersion".into(),
                    format!("landed {:.1} σ outside the predicted ellipse: a recovery failure, not dispersion", m2.sqrt()),
                )),
                Some(m2) => {
                    m2s.push(m2);
                    misses.push(d);
                }
                None => misses.push(d),
            }
        }
    }
    if !m2s.is_empty() {
        let k2 = (DISPERSION_PRIOR_FLIGHTS + m2s.iter().sum::<f64>() / 2.0)
            / (DISPERSION_PRIOR_FLIGHTS + m2s.len() as f64);
        fit.dispersion_scale = Some(k2.sqrt().clamp(0.5, 3.0));
        fit.dispersion_flights = m2s.len();
    }
    if !misses.is_empty() {
        let n = misses.len() as f64;
        fit.landing_bias_en_m = Some([
            misses.iter().map(|d| d[0]).sum::<f64>() / n,
            misses.iter().map(|d| d[1]).sum::<f64>() / n,
        ]);
    }
    fit.observations = obs;
    fit
}

/// The flight's numbers for display.
pub(crate) fn obs_json(o: &FlightObs) -> Value {
    let pair =
        |p: Option<(f64, f64)>| p.map(|(m, s)| json!({"value": round(m, 3), "sigma": round(s, 3)}));
    json!({
        "id": o.id,
        "drogue_rate_mps": pair(o.drogue_rate),
        "main_rate_mps": pair(o.main_rate),
        "drogue_delay_s": pair(o.drogue_delay_s),
        "main_alt_agl_m": pair(o.main_alt_m),
        "cd_ratio": o.cd_ratio.iter().zip(MACH_BINS).filter_map(|(c, (lo, hi))| c.map(|(m, s, n)| json!({"mach": [lo, hi], "ratio": round(m, 3), "sigma": round(s, 3), "points": n}))).collect::<Vec<_>>(),
        "landing_miss_m": o.landing_miss.map(|(d, _)| [round(d[0], 1), round(d[1], 1)]),
        "landing_sigma": o.landing_miss.and_then(|(_, m2)| m2.map(|m| round(m.sqrt(), 2))),
        "notes": o.notes,
    })
}

pub(crate) fn round(x: f64, d: i32) -> f64 {
    let k = 10f64.powi(d);
    (x * k).round() / k
}

/// A committed IGT mock flight (`test-data/igt/<name>`: BARO0.CSV, GPS0.CSV,
/// summary.json) as a flight record: the "recorded flights" of the validation
/// replay and of the learning tests. The events come from summary.json, the
/// samples from the sensor files (barometer altitude, GPS position).
#[cfg(test)]
pub(crate) fn record_from_igt(dir: &std::path::Path) -> Result<FlightRecord, String> {
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .map_err(|e| format!("{}: {e}", dir.join(name).display()))
    };
    let summary: Value =
        serde_json::from_str(&read("summary.json")?).map_err(|e| format!("summary.json: {e}"))?;
    let num = |k: &str| summary[k].as_f64();
    let site = summary["site"].as_array().and_then(|s| {
        Some(Site {
            lat_deg: s.first()?.as_f64()?,
            lon_deg: s.get(1)?.as_f64()?,
            alt_msl_m: s.get(2)?.as_f64()?,
        })
    });
    let site = site.ok_or("summary.json has no site")?;
    let origin = crate::flight_plan::Origin {
        lat_deg: site.lat_deg,
        lon_deg: site.lon_deg,
        alt_msl_m: site.alt_msl_m,
    };
    let mut samples = Vec::new();
    for line in read("IGT/BARO0.CSV")?.lines().skip(1) {
        let v: Vec<f64> = line
            .split(',')
            .filter_map(|x| x.trim().parse().ok())
            .collect();
        if v.len() >= 2 {
            samples.push(Sample {
                t_s: v[0] / 1000.0,
                alt_agl_m: Some(v[1]),
                ..Default::default()
            });
        }
    }
    for line in read("IGT/GPS0.CSV")?.lines().skip(1) {
        let v: Vec<f64> = line
            .split(',')
            .filter_map(|x| x.trim().parse().ok())
            .collect();
        if v.len() >= 4 && (v[1] != 0.0 || v[2] != 0.0) {
            let (e, n) = origin.en(v[1], v[2]);
            samples.push(Sample {
                t_s: v[0] / 1000.0,
                alt_agl_m: None,
                e_m: Some(e),
                n_m: Some(n),
                gps_alt_m: Some(v[3] - site.alt_msl_m),
            });
        }
    }
    samples.sort_by(|a, b| a.t_s.total_cmp(&b.t_s));
    let (drift, bearing) = (num("landing_drift_m"), num("landing_bearing_deg"));
    let landing = drift.zip(bearing).map(|(d, b)| {
        let b = b.to_radians();
        [d * b.sin(), d * b.cos()]
    });
    let wind = &summary["wind"];
    // The mock flights fly the standard atmosphere (vehicle.json temp_offset_k 0).
    let isa_c = flight::atmosphere(site.alt_msl_m, 0.0, 101_325.0).0 - 273.15;
    let weather = crate::apogee_planner::weather::ManualWeather {
        surface_temp_c: isa_c,
        wind_mps: wind["mps"].as_f64().unwrap_or(0.0),
        wind_from_deg: wind["from_deg"].as_f64().unwrap_or(0.0),
        gust_mps: wind["gust_sigma_mps"].as_f64().unwrap_or(0.0),
        ..Default::default()
    }
    .snapshot(site, 0, 0);
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(FlightRecord {
        id: format!("igt_{name}"),
        label: format!("IGT mock flight {name}"),
        source: "igt".into(),
        simulated: true,
        site: Some(site),
        weather: Some(weather),
        descent_mass_kg: summary["mass_kg"]["burnout"].as_f64(),
        samples,
        events: Events {
            ignition_s: num("ignition_s"),
            burnout_s: num("burnout_s"),
            apogee_s: num("apogee_s"),
            apogee_agl_m: num("apogee_m_agl"),
            drogue_s: num("drogue_s"),
            main_s: num("main_s"),
            main_alt_agl_m: num("main_alt_m"),
            landing_s: num("landing_s"),
        },
        landing_en_m: landing,
        review: Review {
            status: "accepted".into(),
            ..Default::default()
        },
        ..Default::default()
    })
}
