//! Motor curves, Monte Carlo flight sampling, phase tracks and plan computation.

use super::*;

/// The motor a plan flies, and the hybrid burn it came from (physics motor).
pub(super) fn build_motor(r: &Resolved) -> (motor::FillMotor, Option<(hybrid::Burn, f64)>) {
    let i = &r.prepared.input;
    // The accepted learned motor correction (docs/model-learning.md; 1 without one).
    let k = i.impulse_correction(r.fill_kg, i.tank_c, r.supercharge_psi);
    if r.request.motor_model.as_deref() == Some("curve")
        && let Ok((t, f)) = parse_thrust_curve(r.request.thrust_curve_csv.as_deref().unwrap_or(""))
    {
        let mut m = flight::Motor::new(
            t,
            f,
            r.fill_kg * (1.0 + 1.0 / motor::OF_RATIO),
            i.cfg.motor.nozzle_exit_diameter_m,
            0.0,
            0.0,
        );
        m.prop_kg = m.prop_kg.max(1e-3);
        return (
            motor::FillMotor {
                impulse_ns: m.impulse,
                motor: m,
                // A supplied curve carries no uncertainty of its own: the
                // dispersion's impulse spread is the fit's typical 5 %.
                sigma_rel: 0.05,
                mean_pressure_pa: 0.0,
            },
            None,
        );
    }
    match &i.physics {
        Some(pm) => {
            let (m, burn, k) = motor::physics_burn_for_fill(
                &i.cfg,
                pm,
                r.fill_kg,
                i.tank_c,
                r.supercharge_psi,
                i.tank_volume_l,
                k,
            );
            (m, Some((burn, k)))
        }
        None => (
            motor::motor_for_fill(
                &i.cfg,
                &i.fit,
                r.fill_kg,
                i.tank_c,
                r.supercharge_psi,
                i.tank_volume_l,
                k,
            ),
            None,
        ),
    }
}
/// Burn curves (every 0.05 s), with the thrust scaled as the flight flies it,
/// and the liquid and vapour burn times (the model's, and with the learned
/// phase correction `phase_factors` when one is accepted).
pub(super) fn burn_json(burn: &hybrid::Burn, k: f64, phase_factors: Option<(f64, f64)>) -> Value {
    const PSI: f64 = 6894.757;
    let end = burn.samples.last().map_or(0.0, |s| s.t);
    let ts = burn.times();
    let mut cols: [Vec<f64>; 8] = Default::default();
    let mut t = 0.0;
    let mut i = 0usize;
    while t <= end + 1e-9 {
        while i + 1 < burn.samples.len() && burn.samples[i + 1].t <= t {
            i += 1;
        }
        let s = &burn.samples[i];
        let n2o = hybrid::interp(
            &ts,
            &burn.samples.iter().map(|x| x.m_n2o).collect::<Vec<_>>(),
            t,
        );
        let thrust = hybrid::interp(&ts, &burn.thrust(), t) * k;
        cols[0].push(round(t, 3));
        cols[1].push(round(thrust, 1));
        cols[2].push(round(s.pc / PSI - 14.696, 1).max(0.0));
        cols[3].push(round(s.p_tank / PSI - 14.696, 1));
        cols[4].push(round(s.mdot_ox, 4));
        cols[5].push(round(s.mdot_f, 4));
        cols[6].push(round(s.of, 3));
        cols[7].push(round(n2o, 3));
        t += 0.05;
    }
    let s = &burn.summary;
    let phases = crate::model_learning::burn_phases(burn).map(|(l, v)| {
        let (kl, kv) = phase_factors.unwrap_or((1.0, 1.0));
        json!({
            "model_liquid_burn_s": round(l, 3), "model_vapor_burn_s": round(v, 3),
            "liquid_burn_s": round(l * kl, 3), "vapor_burn_s": round(v * kv, 3),
            "burn_s": round(l * kl + v * kv, 3), "learned": phase_factors.is_some(),
        })
    });
    json!({
        "phases": phases,
        "t_s": cols[0], "thrust_n": cols[1], "chamber_psi": cols[2], "tank_psi": cols[3],
        "mdot_ox_kg_s": cols[4], "mdot_fuel_kg_s": cols[5], "of_ratio": cols[6], "n2o_kg": cols[7],
        "thrust_factor": round(k, 4),
        "summary": {
            "impulse_ns": round(s.impulse_ns * k, 1), "peak_thrust_n": round(s.peak_thrust_n * k, 1), "burn_time_s": round(s.burn_time_s, 3),
            "end_s": round(s.end_s, 3), "liquid_end_s": round(s.liquid_end_s, 3), "ox_used_kg": round(s.ox_used_kg, 3),
            "ox_left_kg": round(s.ox_left_kg, 3), "fuel_used_kg": round(s.fuel_used_kg, 3), "mean_of": round(s.mean_of, 3),
            "peak_chamber_psi": round(s.peak_pc_pa / PSI - 14.696, 1), "isp_s": round(s.isp_s, 1),
        },
    })
}
pub(super) fn thrust_curve_json(m: &flight::Motor) -> Value {
    json!({
        "t_s": m.t.iter().map(|x| round(*x, 3)).collect::<Vec<_>>(),
        "thrust_n": m.f.iter().map(|x| round(*x, 1)).collect::<Vec<_>>(),
    })
}
/// One Monte Carlo flight: (apogee AGL, landing east, north).
pub(super) fn sample_flight(
    cfg: &flight::Config,
    env: &flight::Environment,
    m: &flight::Motor,
    sig: &Sigmas,
    seed: u64,
    i: u32,
) -> (f64, f64, f64) {
    let mut rng =
        Rng::new(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ u64::from(i).wrapping_mul(0x9E37_79B9));
    let mut c = cfg.clone();
    let mut e = env.clone();
    e.wind = e
        .wind
        .scaled((1.0 + rng.normal() * sig.wind_speed_rel).max(0.0))
        .rotated(rng.normal() * sig.wind_dir_deg);
    let impulse = (1.0 + rng.normal() * sig.impulse_rel).max(0.3);
    c.aero.cd_scale *= (1.0 + rng.normal() * sig.cd_rel).max(0.5);
    c.recovery.drogue_descent_mps *= (1.0 + rng.normal() * sig.descent_rate_rel).max(0.5);
    c.recovery.main_descent_mps *= (1.0 + rng.normal() * sig.descent_rate_rel).max(0.5);
    // Drawn after the original five so their sequence is unchanged.
    e.temp_offset_k += rng.normal() * sig.temp_k;
    // The fill cutoff scatter, as impulse (the impulse is about proportional to the fill).
    let fill = (1.0 + rng.normal() * sig.fill_rel).max(0.5);
    c.recovery.main_deploy_alt_agl_m =
        (c.recovery.main_deploy_alt_agl_m + rng.normal() * sig.main_deploy_m).max(30.0);
    c.recovery.drogue_delay_after_apogee_s =
        (c.recovery.drogue_delay_after_apogee_s + rng.normal() * sig.drogue_delay_s).max(0.0);
    let motor = m.thrust_scaled(impulse * fill);
    let r = flight::fly(&c, &e, &motor, 0.002);
    let b = r.drift_bearing_deg.to_radians();
    (r.apogee_m, r.drift_m * b.sin(), r.drift_m * b.cos())
}
#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct Sigmas {
    pub wind_speed_rel: f64,
    pub wind_dir_deg: f64,
    pub impulse_rel: f64,
    pub cd_rel: f64,
    pub descent_rate_rel: f64,
    /// Air temperature (K, the whole column).
    pub temp_k: f64,
    /// The fill cutoff (relative: the GSE fill tolerance over the fill).
    pub fill_rel: f64,
    /// The main's deployment altitude (m) and the drogue's delay after apogee (s).
    pub main_deploy_m: f64,
    pub drogue_delay_s: f64,
}

/// The dispersion's 1σ values for a fill on a plan's inputs (the table in
/// docs/flight-plans.md): the weather's, the motor's impulse σ, the fill
/// cutoff, and the accepted learned dispersion scale on the wind.
pub(crate) fn sigmas(i: &planner::solver::Input, fill_kg: f64, impulse_sigma_rel: f64) -> Sigmas {
    let (sig_t, sig_w) = i.weather.sigmas(i.launch_ms);
    Sigmas {
        temp_k: round(sig_t, 2),
        fill_rel: round((i.fill_tolerance_kg / fill_kg.max(0.1)).min(0.2), 4),
        main_deploy_m: MAIN_DEPLOY_SIGMA_M,
        drogue_delay_s: DROGUE_DELAY_SIGMA_S,
        // The accepted learned dispersion scale widens or narrows the wind (docs/model-learning.md).
        wind_speed_rel: round(
            ((sig_w / i.weather.wind_mps.max(1.0)).min(0.5) * i.dispersion_scale).min(1.0),
            3,
        ),
        wind_dir_deg: if i.weather.provider == "manual" {
            20.0
        } else {
            15.0
        } * i.dispersion_scale,
        impulse_rel: round(impulse_sigma_rel.clamp(0.0, 0.5), 4),
        cd_rel: 0.05,
        descent_rate_rel: 0.08,
    }
}

/// The barometric main deployment and the apogee detection scatter (1σ).
pub(crate) const MAIN_DEPLOY_SIGMA_M: f64 = 15.0;
pub(crate) const DROGUE_DELAY_SIGMA_S: f64 = 0.4;
/// Runs the Monte Carlo flights on the available cores (deterministic per seed).
pub(crate) fn monte_carlo(
    cfg: &flight::Config,
    env: &flight::Environment,
    m: &flight::Motor,
    sig: &Sigmas,
    samples: u32,
    seed: u64,
) -> Vec<(f64, f64, f64)> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 8)
        .min(samples.max(1) as usize);
    let mut out = vec![(0.0, 0.0, 0.0); samples as usize];
    // The Simulator's run shows the flights done (sim_progress); the flights
    // and their order are the same with or without it.
    let hook = crate::sim_progress::dispersion_hook();
    let done = std::sync::atomic::AtomicU64::new(0);
    let every = u64::from(samples / 50).max(1);
    let total = u64::from(samples);
    std::thread::scope(|scope| {
        for (k, chunk) in out
            .chunks_mut(samples.div_ceil(threads as u32).max(1) as usize)
            .enumerate()
        {
            let base = k * samples.div_ceil(threads as u32).max(1) as usize;
            let (hook, done) = (hook.clone(), &done);
            scope.spawn(move || {
                for (j, slot) in chunk.iter_mut().enumerate() {
                    *slot = sample_flight(cfg, env, m, sig, seed, (base + j) as u32);
                    if let Some(report) = &hook {
                        let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        if n % every == 0 || n == total {
                            report(n, total);
                        }
                    }
                }
            });
        }
    });
    out
}
pub(super) fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let x = p * (sorted.len() - 1) as f64;
    let (i, f) = (x.floor() as usize, x - x.floor());
    sorted[i] + (sorted[(i + 1).min(sorted.len() - 1)] - sorted[i]) * f
}
pub(crate) const PHASE_LABELS: [(&str, &str); 6] = [
    ("pad", "On the pad"),
    ("boost", "Powered ascent"),
    ("coast", "Coast"),
    ("drogue", "Drogue descent"),
    ("main", "Main descent"),
    ("landed", "Landed"),
];
/// MapOverlay tracks from a phase-labelled path ([lat, lon, alt]): one track per
/// run of the same phase, each joined to the next so the drawn line has no gap.
pub(crate) fn phase_tracks(path: &[(String, [f64; 3])], style: &str) -> Vec<Value> {
    let mut tracks: Vec<Value> = Vec::new();
    let mut i = 0usize;
    while i < path.len() {
        let phase = path[i].0.clone();
        let mut j = i;
        while j + 1 < path.len() && path[j + 1].0 == phase {
            j += 1;
        }
        let end = (j + 1).min(path.len() - 1);
        let pts: Vec<Value> = path[i..=end].iter().map(|(_, p)| json!(p)).collect();
        if pts.len() >= 2 {
            let label = PHASE_LABELS
                .iter()
                .find(|(k, _)| *k == phase)
                .map_or(phase.as_str(), |(_, l)| l);
            let n = tracks
                .iter()
                .filter(|t| t["phase"] == phase.as_str())
                .count();
            let id = if n == 0 {
                phase.clone()
            } else {
                format!("{phase}-{n}")
            };
            tracks.push(
                json!({"id": id, "phase": phase, "label": label, "style": style, "points": pts}),
            );
        }
        i = j + 1;
    }
    tracks
}
/// The plan's MapOverlay: one track per phase, event markers, the landing ellipse.
pub(super) fn overlay(
    id: &str,
    label: &str,
    points: &[Point],
    events: &[Event],
    ellipse: Option<&Value>,
) -> Value {
    let path: Vec<(String, [f64; 3])> = points
        .iter()
        .map(|p| (p.phase.clone(), [p.lat_deg, p.lon_deg, p.alt_msl_m]))
        .collect();
    let tracks = phase_tracks(&path, "predicted");
    let markers: Vec<Value> = events
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "apogee" | "drogue" | "main" | "landing"))
        .map(|e| {
            let (kind, text) = match e.kind.as_str() {
                "apogee" => ("apogee", format!("Predicted apogee {:.0} m AGL", e.u_m)),
                "landing" => ("landing", "Predicted landing".to_string()),
                "drogue" => ("event", "Predicted drogue".to_string()),
                _ => ("event", "Predicted main".to_string()),
            };
            json!({"id": e.kind, "kind": kind, "label": text, "lat_deg": e.lat_deg, "lon_deg": e.lon_deg, "alt_msl_m": e.alt_msl_m})
        })
        .collect();
    let areas: Vec<Value> = ellipse
        .map(|el| vec![json!({"id": "landing_ellipse", "kind": "landing_ellipse", "label": "Predicted 95% landing area", "polygon": el["polygon"]})])
        .unwrap_or_default();
    json!({
        "id": format!("flight_plan:{id}"), "kind": "flight_plan", "label": format!("Predicted: {label}"), "predicted": true,
        "tracks": tracks, "markers": markers, "areas": areas,
    })
}
/// Computes a plan (blocking: run off the async runtime). `now_ms` stamps it.
pub(crate) fn compute(
    state: &AppState,
    request: &Request,
    created_by: Option<String>,
    now_ms: i64,
) -> Result<Value, (StatusCode, String)> {
    compute_with(state, request, created_by, now_ms, &Station)
}

/// [`compute`] with the motor provider `source` (FlightForge's burn for
/// `motor_model: "flightforge"`, and the provider recorded with the plan).
pub(crate) fn compute_with(
    state: &AppState,
    request: &Request,
    created_by: Option<String>,
    now_ms: i64,
    source: &dyn BurnSource,
) -> Result<Value, (StatusCode, String)> {
    let started = std::time::Instant::now();
    let r = resolve(state, request, now_ms)?;
    let i = &r.prepared.input;
    let env = i.weather.environment(
        i.cfg.environment.wind_shear_exponent,
        i.cfg.environment.wind_profile_cap,
    );
    let offer = source.offer();
    let provided = if r.request.motor_model.as_deref() == Some(FLIGHTFORGE_MODEL) {
        Some(provider_motor::burn_for(source, &offer, &r, &env)?)
    } else {
        None
    };
    let (fm, burn) = match &provided {
        Some(p) => (provider_motor::fill_motor(&r, p), None),
        None => build_motor(&r),
    };
    let motor_model = if provided.is_some() {
        FLIGHTFORGE_MODEL
    } else if r.request.motor_model.as_deref() == Some("curve") {
        "curve"
    } else if i.physics.is_some() {
        "physics"
    } else {
        "scaling"
    };
    let o = r.origin;
    let mut warnings = r.warnings.clone();
    if provided.is_some() && r.request.fill_kg.is_none() {
        warnings.push(format!(
            "The fill for the target apogee was chosen with the planner's {} motor model; the flight flies {}'s burn of it.",
            if i.physics.is_some() { "physics" } else { "scaling" },
            offer.label
        ));
    }
    let mut doc = json!({
        "format": FORMAT, "version": VERSION, "predicted": true,
        "kind": r.kind, "label": r.label, "created_ms": now_ms, "created_by": created_by,
        "station_mode": crate::runtime_mode::label(crate::runtime_mode::current()),
        "inputs": {
            "request": r.request,
            "fill_kg": r.fill_kg, "supercharge_psi": r.supercharge_psi, "tank_temp_c": round(i.tank_c, 2),
            "tank_volume_l": i.tank_volume_l, "launch": i.cfg.launch, "recovery": i.cfg.recovery,
            "weather": i.weather, "cd_scale": i.cfg.aero.cd_scale,
        },
        "vehicle_source": r.prepared.vehicle_source,
        "motor_model": motor_model,
        "motor_provider": provider_motor::record(&offer, motor_model, provided.as_ref()),
        "site": o,
        "thrust_curve": thrust_curve_json(&fm.motor),
        "burn": match &provided {
            Some(p) => provider_motor::burn_json(p),
            None => json!(burn.as_ref().map(|(b, k)| burn_json(
                b,
                *k,
                i.phase_correction
                    .is_some()
                    .then(|| i.phase_factors(r.fill_kg, i.tank_c, r.supercharge_psi)),
            ))),
        },
    });
    let mut summary = json!({
        "fill_kg": r.fill_kg, "supercharge_psi": r.supercharge_psi, "tank_temp_c": round(i.tank_c, 2),
        "impulse_ns": round(fm.impulse_ns, 1), "impulse_sigma_rel": round(fm.sigma_rel, 4), "burn_s": round(fm.motor.burn_s(), 3),
    });
    let mut points: Vec<Point> = Vec::new();
    let mut events: Vec<Event> = Vec::new();
    let mut landing = Value::Null;
    let mut dispersion = Value::Null;
    if r.kind == "flight" {
        let mut trace = flight::Trace::new(ASCENT_EVERY_S, DESCENT_EVERY_S);
        let res = flight::fly_traced(&i.cfg, &env, &fm.motor, i.dt, Some(&mut trace));
        if res.liftoff_s <= 0.0 {
            warnings.push("The motor does not lift the vehicle off the rail.".into());
        }
        if res.rail_exit_mps > 0.0 && res.rail_exit_mps < solver::MIN_RAIL_EXIT_MPS {
            warnings.push(format!(
                "Rail exit {:.1} m/s is below the {} m/s minimum.",
                res.rail_exit_mps,
                solver::MIN_RAIL_EXIT_MPS
            ));
        }
        let at = |pos: [f64; 3]| {
            let (lat, lon) = o.lat_lon(pos[0], pos[1]);
            (round(lat, 7), round(lon, 7), round(o.alt_msl_m + pos[2], 2))
        };
        points = trace
            .points
            .iter()
            .map(|p| {
                let (lat, lon, alt) = at(p.pos);
                Point {
                    t_s: round(p.t, 3),
                    phase: p.phase.to_string(),
                    e_m: round(p.pos[0], 2),
                    n_m: round(p.pos[1], 2),
                    u_m: round(p.pos[2], 2),
                    lat_deg: lat,
                    lon_deg: lon,
                    alt_msl_m: alt,
                    ve_mps: round(p.vel[0], 2),
                    vn_mps: round(p.vel[1], 2),
                    vu_mps: round(p.vel[2], 2),
                    attitude_q: p.q.map(|q| q.map(|x| round(x, 5))),
                }
            })
            .collect();
        events = trace
            .events
            .iter()
            .map(|(kind, t, pos)| {
                let (lat, lon, alt) = at(*pos);
                Event {
                    kind: kind.to_string(),
                    t_s: round(*t, 3),
                    e_m: round(pos[0], 2),
                    n_m: round(pos[1], 2),
                    u_m: round(pos[2], 2),
                    lat_deg: lat,
                    lon_deg: lon,
                    alt_msl_m: alt,
                }
            })
            .collect();
        let land = events.iter().find(|e| e.kind == "landing").cloned();
        if let Some(l) = &land {
            landing = json!({"lat_deg": l.lat_deg, "lon_deg": l.lon_deg, "alt_msl_m": l.alt_msl_m, "e_m": l.e_m, "n_m": l.n_m, "t_s": l.t_s});
        }
        summary["apogee_m"] = json!(round(res.apogee_m, 1));
        summary["apogee_msl_m"] = json!(round(o.alt_msl_m + res.apogee_m, 1));
        summary["time_to_apogee_s"] = json!(round(res.apogee_s - res.liftoff_s, 2));
        summary["liftoff_s"] = json!(round(res.liftoff_s, 3));
        summary["burnout_s"] = json!(round(res.burnout_s, 3));
        summary["max_speed_mps"] = json!(round(res.max_speed_mps, 1));
        summary["max_mach"] = json!(round(res.max_mach, 3));
        summary["rail_exit_mps"] = json!(round(res.rail_exit_mps, 2));
        summary["descent_s"] = json!(round(res.descent_s, 1));
        summary["landing_s"] = json!(land.as_ref().map(|l| l.t_s));
        summary["drift_m"] = json!(round(res.drift_m, 1));
        summary["drift_bearing_deg"] = json!(round(res.drift_bearing_deg, 1));
        if r.samples > 0 {
            let sig = sigmas(i, r.fill_kg, fm.sigma_rel);
            let mc_started = std::time::Instant::now();
            let runs = monte_carlo(&i.cfg, &env, &fm.motor, &sig, r.samples, r.seed);
            let mc_ms = mc_started.elapsed().as_secs_f64() * 1000.0;
            let mut apogees: Vec<f64> = runs.iter().map(|x| x.0).collect();
            apogees.sort_by(f64::total_cmp);
            let mean = apogees.iter().sum::<f64>() / apogees.len() as f64;
            let sd = (apogees.iter().map(|a| (a - mean).powi(2)).sum::<f64>()
                / (apogees.len().max(2) - 1) as f64)
                .sqrt();
            let landings: Vec<(f64, f64)> = runs.iter().map(|x| (x.1, x.2)).collect();
            let ellipse = Ellipse::of(&landings, CHI2_95).map(|el| {
                let (lat, lon) = o.lat_lon(el.e, el.n);
                json!({
                    "center_lat_deg": round(lat, 7), "center_lon_deg": round(lon, 7), "center_e_m": round(el.e, 1), "center_n_m": round(el.n, 1),
                    "semi_major_m": round(el.semi_major_m, 1), "semi_minor_m": round(el.semi_minor_m, 1),
                    "major_bearing_deg": round(el.major_bearing_deg, 1), "confidence": 0.95, "polygon": el.polygon(&o, 48),
                })
            });
            dispersion = json!({
                "samples": r.samples, "seed": r.seed, "sigmas": sig, "compute_ms": round(mc_ms, 1),
                "apogee_m": {"mean": round(mean, 1), "sd": round(sd, 1), "p05": round(percentile(&apogees, 0.05), 1), "p95": round(percentile(&apogees, 0.95), 1)},
                "landing_ellipse": ellipse,
                "landing_points": landings.iter().map(|(e, n)| { let (a, b) = o.lat_lon(*e, *n); json!([round(a, 6), round(b, 6)]) }).collect::<Vec<_>>(),
            });
        }
    }
    let hash = fnv(&format!(
        "{now_ms}{}",
        serde_json::to_string(&doc).unwrap_or_default()
    ));
    let id = format!("fp-{now_ms}-{}", &hash[..8]);
    let ov = if r.kind == "flight" && !points.is_empty() {
        overlay(
            &id,
            &r.label,
            &points,
            &events,
            dispersion.get("landing_ellipse"),
        )
    } else {
        Value::Null
    };
    doc["id"] = json!(id);
    doc["summary"] = summary;
    doc["events"] = json!(events);
    doc["points"] = json!(points);
    doc["landing"] = landing;
    doc["dispersion"] = dispersion;
    doc["warnings"] = json!(warnings);
    doc["overlay"] = ov;
    doc["compute_ms"] = json!(round(started.elapsed().as_secs_f64() * 1000.0, 1));
    Ok(doc)
}
pub(crate) fn fnv(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}
// ------------------------------------------------------------ storage

pub(crate) fn directory(state: &AppState) -> PathBuf {
    Path::new(&state.placeholder_db_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join(DIR)
}
pub(crate) fn valid_id(id: &str) -> bool {
    id.starts_with("fp-")
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
pub(crate) fn save(dir: &Path, plan: &Value) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let id = plan["id"].as_str().unwrap_or_default();
    let path = dir.join(format!("{id}.json"));
    let tmp = path.with_extension("pending");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(plan).unwrap_or_default())?;
    f.sync_all()?;
    std::fs::rename(tmp, path)?;
    // Keep the newest MAX_PLANS.
    let mut all = list_ids(dir);
    while all.len() > MAX_PLANS {
        let (oldest, _) = all.remove(0);
        log::info!(
            "Flight plans: removed the oldest plan {oldest} (at most {MAX_PLANS} are kept)."
        );
        let _ = std::fs::remove_file(dir.join(format!("{oldest}.json")));
    }
    Ok(())
}
