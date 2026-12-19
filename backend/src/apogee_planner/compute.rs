//! Preparing and applying a plan, post-flight calibration and firmware-sim conditions.

use super::*;

/// The planner's inputs (vehicle, weather, motor fit, limits) for the current
/// settings or the overrides of a manual simulation. Refused with the reason
/// when the settings fly the physics motor and its data files are not
/// installed (docs/motor-data.md): another motor is never flown in its place.
pub(crate) fn prepare_with(
    state: &AppState,
    overrides: Option<&Overrides>,
) -> Result<Prepared, (StatusCode, String)> {
    prepare_inner(state, overrides, true, true)
}
/// The inputs for the stages that fly no motor: the path in flight and the
/// landing area (the vehicle, recovery and weather). Never refused for the
/// motor model's data files.
pub(crate) fn prepare_without_motor(state: &AppState) -> Result<Prepared, (StatusCode, String)> {
    prepare_inner(state, None, true, false)
}
/// The planner's inputs without any learned model version: the base models
/// the learning corrects (docs/model-learning.md).
pub(crate) fn prepare_base(state: &AppState) -> Result<Prepared, (StatusCode, String)> {
    prepare_inner(state, None, false, true)
}
/// What the operator reads when the physics motor cannot fly.
pub(crate) fn physics_refusal(why: &str) -> String {
    format!(
        "{why} Until then the motor model \"scaling\" (the measured curve, impulse-scaled) can be selected instead."
    )
}
fn prepare_inner(
    state: &AppState,
    overrides: Option<&Overrides>,
    with_learned: bool,
    with_motor: bool,
) -> Result<Prepared, (StatusCode, String)> {
    let learned = if with_learned {
        crate::model_learning::active(state)
    } else {
        None
    };
    let now = overrides.and_then(|o| o.now_ms).unwrap_or_else(now_ms);
    let site = overrides
        .and_then(|o| o.site)
        .unwrap_or_else(|| site(state));
    let selection = overrides
        .map(|o| o.settings.fit_fire_ids.clone())
        .unwrap_or_else(|| {
            rt(state)
                .inner
                .lock()
                .unwrap()
                .settings
                .fit_fire_ids
                .clone()
        });
    let (fire_inputs, selection_warnings) =
        selected_fires(crate::fire_archive::fit_inputs(state), selection.as_deref());
    let points = fit_points_from(fire_inputs.clone());
    let fit = motor::MotorFit::fit(&points);
    let targets = current_targets(state);
    let station_pa = station_pressure(state, now);
    let launch_plan = crate::launch_weather::current(state);
    let inner = rt(state).inner.lock().unwrap();
    let settings = overrides
        .map(|o| o.settings.clone())
        .unwrap_or_else(|| inner.settings.clone());
    // A launch plan (docs/launch-weather.md) is flown while it is set, unless
    // a run asked for the manual or cached weather itself.
    let launch_plan = launch_plan.filter(|_| overrides.is_none_or(|o| o.launch_plan));
    let launch_ms = launch_plan
        .as_ref()
        .map(|w| w.launch_time_ms)
        .or(settings.launch_time_ms)
        .unwrap_or(now);
    let mut extra = selection_warnings;
    let manual = |extra: &mut Vec<String>, why: Option<String>| {
        if let Some(why) = why {
            extra.push(why);
        }
        settings.manual_weather.snapshot(site, now, launch_ms)
    };
    let mut snapshot = match (
        settings.weather_source.as_str(),
        inner.weather_cache.clone(),
    ) {
        _ if launch_plan.is_some() => {
            let w = launch_plan.as_ref().unwrap();
            if let Some(note) = &w.note {
                extra.push(format!("Launch weather: {note}"));
            }
            w.snapshot()
        }
        ("manual", _) => manual(&mut extra, None),
        (source, None) => manual(
            &mut extra,
            Some(format!(
                "No forecast is cached ({}): the plan uses the manual weather entry.",
                if settings.online_weather_enabled {
                    inner
                        .last_fetch_error
                        .clone()
                        .unwrap_or_else(|| "none fetched yet".into())
                } else {
                    "online weather is off".into()
                }
            ))
            .filter(|_| source != "manual"),
        ),
        ("auto", Some(cached)) if now - cached.fetched_ms > weather::AUTO_MAX_AGE_MS => manual(
            &mut extra,
            Some(format!(
                "The cached forecast is {:.1} h old (more than {} h): the plan uses the manual weather entry.",
                (now - cached.fetched_ms) as f64 / 3.6e6,
                weather::AUTO_MAX_AGE_MS / 3_600_000
            )),
        ),
        (_, Some(cached)) => {
            let moved = (cached.site.lat_deg - site.lat_deg).abs() > 0.05
                || (cached.site.lon_deg - site.lon_deg).abs() > 0.05;
            if moved {
                extra.push("The cached forecast is for a different launch site.".into());
            }
            let age_h = (now - cached.fetched_ms) as f64 / 3.6e6;
            if age_h > 6.0 {
                extra.push(format!("The forecast is {age_h:.1} h old."));
            }
            if ((cached.valid_time_ms - launch_ms) as f64).abs() / 3.6e6 > 3.0 {
                extra.push(
                    "The forecast hour is more than 3 h from the planned launch time.".into(),
                );
            }
            if let Some(e) = inner.last_fetch_error.clone() {
                extra.push(format!(
                    "The last forecast fetch failed ({e}): flying the cached one."
                ));
            }
            let mut s = cached;
            s.site.alt_msl_m = site.alt_msl_m;
            s
        }
    };
    let manual_pressure =
        snapshot.provider == "manual" && settings.manual_weather.surface_pressure_hpa.is_some();
    // The pad barometer reads now and here, not at the launch plan's hour and place.
    if settings.use_station_pressure && !manual_pressure && launch_plan.is_none() {
        if let Some((pa, age_s)) = station_pa {
            snapshot.surface_pressure_pa = Some(pa);
            snapshot.pressure_source = Some(format!(
                "FC barometer on the pad, {:.1} hPa, {age_s:.0} s old",
                pa / 100.0
            ));
        }
    }
    let mut cfg = flight::Config::reference();
    let vehicle_source = match &inner.vehicle {
        Some(v) => {
            cfg.vehicle = v.imported.vehicle.clone();
            format!("OpenRocket import: {}", v.imported.name)
        }
        None => "tools/flight_profile/vehicle.json (SWEET_V6.ork)".to_string(),
    };
    if let Some(r) = inner
        .vehicle
        .as_ref()
        .and_then(|v| v.imported.recovery.as_ref())
        .and_then(|r| r.config.clone())
    {
        cfg.recovery = r;
    }
    let mut cd_scale = inner.calibration.cd_scale();
    if let Some((_, p)) = &learned {
        p.apply_cfg(&mut cfg);
        if !p.cd_mach.is_empty() {
            // The learned drag table replaces the single flight-calibration scale.
            cd_scale = 1.0;
        }
    }
    cfg.aero.cd_scale = cd_scale;
    let calibration_points = inner.calibration.points.len();
    let drag = inner.calibration.drag_sigma();
    let vehicle_ms = inner.vehicle.as_ref().map(|v| v.imported_ms);
    drop(inner);
    let (max_sc, sources) = pressure_limit(state, &settings);
    let regulators = regulators(state);
    let (window, fill_tolerance) = launch_window(state);
    let tank_c = settings.tank_temp_c.unwrap_or(snapshot.surface_temp_c);
    let nominal = settings
        .nominal_supercharge_psi
        .unwrap_or(targets.nitrous_target_pressure_psi);
    let mut hashed = json!({
        "settings": settings,
        // Manual weather is part of the settings; a forecast is identified by its fetch time.
        "weather": if snapshot.provider == "manual" { 0 } else { snapshot.fetched_ms }, "weather_source": settings.weather_source,
        "vehicle": vehicle_ms, "calibration": calibration_points, "fit": points, "site": site,
        "max_sc": max_sc, "nominal": nominal,
        "regulators": regulators, "window": window, "fill_tolerance": fill_tolerance,
        "learned": learned.as_ref().map(|l| l.0),
    });
    // The launch plan (its typed values too), only when there is one.
    if let Some(w) = &launch_plan {
        hashed["launch_plan"] =
            json!({"plan": w.plan, "fetched_ms": w.fetched_ms, "status": w.status});
    }
    let hash = fnv(&serde_json::to_string(&hashed).unwrap_or_default());
    let weather_age_s = ((now - snapshot.fetched_ms).max(0) as f64) / 1000.0;
    let (mut physics, mut physics_fit, mut residual_active) = (None, None, false);
    if with_motor && settings.motor_model == "physics" {
        let model =
            hybrid::loaded().map_err(|why| (StatusCode::CONFLICT, physics_refusal(&why)))?;
        let records = crate::fire_archive::fit_records(&fire_inputs);
        let pf = hybrid_fit::cached_fit(model, &records);
        let env = snapshot.environment(
            cfg.environment.wind_shear_exponent,
            cfg.environment.wind_profile_cap,
        );
        let pad_pa = flight::atmosphere(env.site_msl_m, env.temp_offset_k, env.p_sl_pa).1;
        let hyper = data_dir_of(state)
            .and_then(|d| read_json::<hybrid_fit::ResidualHyper>(&d, RESIDUAL_FILE))
            .unwrap_or_default();
        let residual =
            hybrid_fit::residual(model, &pf, &hybrid_fit::fire_data(model, &records), hyper);
        residual_active = residual.is_some();
        let grain = model.flight_grain();
        let placeholder = model.spec["grains"][grain]["_about"]
            .as_str()
            .is_some_and(|a| a.contains("PLACEHOLDER"));
        if placeholder {
            extra.push(format!("The flight grain ({grain}) uses PLACEHOLDER star dimensions until the real ones are entered (hybrid_motor.json, docs/motor-data.md)."));
        }
        if pf.source == "spec" {
            extra.push(
                "No accepted fire with a thrust curve: the motor uses the shipped calibration."
                    .into(),
            );
        }
        // The impulse 1σ: the fires' measured impulse and the fitted
        // parameters' spread carried to the flight's fill and tank state.
        let param_sigma = hybrid_fit::cached_parameter_impulse_sigma(
            model,
            &pf,
            window.map_or(8.0, |w| w[1].min(8.0)),
            tank_c,
            nominal,
            pad_pa,
        );
        physics = Some(motor::PhysicsMotor {
            model,
            params: pf.params(model),
            sigma_rel: (pf.impulse_sigma_rel.powi(2) + param_sigma.powi(2)).sqrt(),
            residual,
            pad_pa,
        });
        physics_fit = Some(pf);
    }
    let hash = fnv(&format!(
        "{hash}{}{}",
        settings.motor_model,
        serde_json::to_string(&physics_fit).unwrap_or_default()
    ));
    let input = solver::Input {
        cfg,
        weather: snapshot,
        fit: fit.clone(),
        physics,
        target_m: settings.target_apogee_m,
        tank_c,
        tank_volume_l: settings.tank_volume_l,
        min_ullage: settings.min_ullage_frac,
        min_fill_kg: settings.min_fill_kg,
        max_supercharge_psi: max_sc,
        limit_sources: sources,
        nominal_supercharge_psi: nominal,
        launch_ms,
        dt: 0.001,
        regulators,
        launch_mass_window_kg: window,
        fill_tolerance_kg: fill_tolerance,
        motor_correction: learned.as_ref().and_then(|l| l.1.motor.clone()),
        phase_correction: learned.as_ref().and_then(|l| l.1.phases.clone()),
        dispersion_scale: learned
            .as_ref()
            .and_then(|l| l.1.dispersion_scale)
            .unwrap_or(1.0),
        band_basis: flight_predictor::band::Basis {
            fill_tolerance_kg: fill_tolerance,
            drag_sigma_rel: drag.0,
            drag_flights: drag.1,
            ..Default::default()
        },
    };
    Ok(Prepared {
        physics_fit,
        residual_active,
        input,
        vehicle_source,
        fit,
        targets,
        cd_scale,
        hash,
        weather_age_s,
        settings,
        extra_warnings: extra,
        learned,
    })
}
/// Computes a plan from the current settings and weather (blocking: run off the async runtime).
pub(crate) fn compute(
    state: &AppState,
    principal: Option<&AuthPrincipal>,
) -> Result<Plan, (StatusCode, String)> {
    let p = prepare(state)?;
    let mut solution = solver::solve(&p.input);
    solution.warnings.extend(p.extra_warnings.iter().cloned());
    let now = now_ms();
    let fire_ids: Vec<String> = p.fit.fires.iter().map(|f| f.id.clone()).collect();
    let plan = Plan {
        id: format!("plan-{now}-{}", &p.hash[..8]),
        computed_ms: now,
        computed_by: principal.and_then(actor),
        solution,
        weather: p.input.weather.clone(),
        weather_age_s: p.weather_age_s,
        vehicle_source: p.vehicle_source,
        motor_fit: FitSummary {
            c_ref_ns_per_kg: p.fit.c_ref_ns_per_kg,
            n: p.fit.n,
            sigma_c_rel: p.fit.sigma_c_rel,
            fires: fire_ids.len(),
            fire_ids: fire_ids.clone(),
        },
        current_targets: p.targets,
        cd_scale: p.cd_scale,
        tank_temp_c: p.input.tank_c,
        station_mode: crate::runtime_mode::label(crate::runtime_mode::current()).to_string(),
        inputs_hash: p.hash,
        motor_model: p.settings.motor_model.clone(),
        flight_grain: p
            .input
            .physics
            .as_ref()
            .map(|pm| pm.model.flight_grain().to_string()),
        physics_fit: p.physics_fit,
        residual_active: p.residual_active,
        landing_zone: None,
        learned_model: p
            .learned
            .as_ref()
            .map(|(v, l)| crate::model_learning::plan_note(*v, l)),
        settings: p.settings,
    };
    let mut plan = plan;
    plan.landing_zone = landing_zone(state, &plan, principal.and_then(actor), now);
    let mut inner = rt(state).inner.lock().unwrap();
    let changed = inner.fit_history.last().is_none_or(|h| {
        h.fire_ids != fire_ids
            || (h.c_ref_ns_per_kg - p.fit.c_ref_ns_per_kg).abs() > 1e-6
            || (h.n - p.fit.n).abs() > 1e-9
    });
    if changed {
        inner.fit_history.push(FitHistory {
            at_ms: now,
            c_ref_ns_per_kg: p.fit.c_ref_ns_per_kg,
            n: p.fit.n,
            sigma_c_rel: p.fit.sigma_c_rel,
            fires: fire_ids.len(),
            fire_ids,
        });
        if let Some(dir) = inner.data_dir.clone() {
            let _ = write_json(&dir, FIT_HISTORY_FILE, &inner.fit_history);
        }
    }
    inner.last_plan = Some(plan.clone());
    Ok(plan)
}
/// Flies the plan's fill and supercharge as a stored flight plan (the full
/// trajectory and the landing zone) and summarises it for the plan. A failure
/// only loses the landing zone, never the plan.
fn landing_zone(state: &AppState, plan: &Plan, by: Option<String>, now: i64) -> Option<Value> {
    use crate::flight_plan as fp;
    let request = fp::Request {
        kind: Some("flight".into()),
        label: Some(format!(
            "Apogee plan: {:.2} kg, {:.0} psi",
            plan.solution.fill_mass_kg, plan.solution.supercharge_psi
        )),
        fill_kg: Some(plan.solution.fill_mass_kg),
        supercharge_psi: Some(plan.solution.supercharge_psi),
        dispersion: Some(fp::DispersionRequest {
            samples: Some(plan.settings.landing_samples),
            seed: Some(1),
        }),
        ..Default::default()
    };
    let doc = match fp::compute(state, &request, by, now) {
        Ok(d) => d,
        Err((_, e)) => {
            log::warn!("Apogee planner: the landing zone was not computed: {e}");
            return None;
        }
    };
    if let Err(e) = fp::save(&fp::directory(state), &doc) {
        log::warn!("Apogee planner: the plan's flight was not stored: {e}");
    }
    let d = &doc["dispersion"];
    Some(json!({
        "flight_plan_id": doc["id"],
        "landing": doc["landing"],
        "landing_ellipse": d["landing_ellipse"],
        "apogee_m": d["apogee_m"],
        "samples": d["samples"],
        "sigmas": d["sigmas"],
        "compute_ms": d["compute_ms"],
        "drift_m": doc["summary"]["drift_m"],
        "drift_bearing_deg": doc["summary"]["drift_bearing_deg"],
        "landing_s": doc["summary"]["landing_s"],
    }))
}

/// For the launch capture manifest (`details.apogee_plan`).
pub(crate) fn capture_details(state: &AppState) -> Value {
    let inner = rt(state).inner.lock().unwrap();
    match &inner.applied {
        Some(a) => json!({
            "plan_id": a.plan.id,
            "applied_ms": a.applied_ms,
            "applied_by": a.applied_by,
            "target_apogee_m": a.plan.solution.target_apogee_m,
            "predicted_apogee_m": a.plan.solution.apogee_m,
            "apogee_band_m": a.plan.solution.apogee_band_m,
            "apogee_band_confidence": a.plan.solution.apogee_band_confidence,
            "fill_mass_kg": a.new_targets.nitrous_target_mass_kg,
            "supercharge_psi": a.new_targets.nitrous_target_pressure_psi,
            "impulse_ns": a.plan.solution.impulse_ns,
            "impulse_sigma_ns": a.plan.solution.impulse_sigma_ns,
            "weather": a.plan.weather,
            "vehicle_source": a.plan.vehicle_source,
            "motor_fit": a.plan.motor_fit,
            "cd_scale": a.plan.cd_scale,
        }),
        None => Value::Null,
    }
}
/// The flight's apogee: the FC's own report, else the preferred GS maximum.
pub(super) fn actual_apogee() -> Option<(f64, String)> {
    let m = crate::flight_maxima::snapshot();
    if let Some(e) = m.fc_altitude {
        return Some((e.value, e.source));
    }
    m.altitude.first().map(|e| (e.value, e.source.clone()))
}
pub(super) fn post_flight(applied: Option<&Applied>) -> Value {
    let Some(a) = applied else { return Value::Null };
    let Some((actual, source)) = actual_apogee() else {
        return Value::Null;
    };
    json!({
        "applied_plan_id": a.plan.id,
        "predicted_apogee_m": a.plan.solution.apogee_m,
        "band_m": a.plan.solution.apogee_band_m,
        "band_confidence": a.plan.solution.apogee_band_confidence,
        "actual_apogee_m": actual,
        "source": source,
        "error_m": actual - a.plan.solution.apogee_m,
    })
}
/// Solves the drag scale that makes the applied plan reach `actual_m`.
pub(super) fn solve_cd_scale(state: &AppState, plan: &Plan, actual_m: f64) -> Result<f64, String> {
    let mut cfg = flight::Config::reference();
    if let Some(v) = &rt(state).inner.lock().unwrap().vehicle {
        cfg.vehicle = v.imported.vehicle.clone();
    }
    let env = plan.weather.environment(
        cfg.environment.wind_shear_exponent,
        cfg.environment.wind_profile_cap,
    );
    // The motor the plan flew: the physics motor with the plan's fit, else the scaling model.
    let m = match plan
        .physics_fit
        .as_ref()
        .filter(|_| plan.motor_model == "physics")
    {
        Some(pf) => {
            let model = hybrid::loaded()?;
            let pad_pa = flight::atmosphere(env.site_msl_m, env.temp_offset_k, env.p_sl_pa).1;
            let pm = motor::PhysicsMotor {
                model,
                params: pf.params(model),
                sigma_rel: pf.impulse_sigma_rel,
                residual: None,
                pad_pa,
            };
            motor::physics_motor_for_fill(
                &cfg,
                &pm,
                plan.solution.fill_mass_kg,
                plan.tank_temp_c,
                plan.solution.supercharge_psi,
                plan.settings.tank_volume_l,
                1.0,
            )
        }
        None => motor::motor_for_fill(
            &cfg,
            &motor::MotorFit::fit(&fit_points(state)),
            plan.solution.fill_mass_kg,
            plan.tank_temp_c,
            plan.solution.supercharge_psi,
            plan.settings.tank_volume_l,
            1.0,
        ),
    };
    let apogee = |k: f64| {
        let mut c = cfg.clone();
        c.aero.cd_scale = k;
        flight::fly(&c, &env, &m.motor, 0.002).apogee_m
    };
    let (mut lo, mut hi) = (0.3, 3.0);
    if actual_m > apogee(lo) || actual_m < apogee(hi) {
        return Err("The actual apogee is outside what a drag scale of 0.3..3 explains: check the flight data.".into());
    }
    for _ in 0..30 {
        let mid = 0.5 * (lo + hi);
        if apogee(mid) > actual_m {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(0.5 * (lo + hi))
}
pub(crate) fn calibrate_flight(
    state: &AppState,
    principal: &AuthPrincipal,
    actual: Option<f64>,
) -> Result<Value, (StatusCode, String)> {
    if principal.anonymous || !principal.permissions.send_commands {
        return Err((
            StatusCode::FORBIDDEN,
            "Adding a calibration point needs permission to send commands.".into(),
        ));
    }
    let applied = rt(state).inner.lock().unwrap().applied.clone().ok_or((
        StatusCode::CONFLICT,
        "No plan has been applied.".to_string(),
    ))?;
    let actual = match actual {
        Some(a) if a.is_finite() && a > 10.0 => a,
        Some(_) => {
            return Err((
                StatusCode::BAD_REQUEST,
                "The actual apogee must be a positive number of metres.".into(),
            ));
        }
        None => actual_apogee().map(|a| a.0).ok_or((
            StatusCode::CONFLICT,
            "No flight apogee is known yet.".to_string(),
        ))?,
    };
    let k = solve_cd_scale(state, &applied.plan, actual).map_err(|e| (StatusCode::CONFLICT, e))?;
    let point = CalibrationPoint {
        at_ms: now_ms(),
        cd_scale: k,
        predicted_m: applied.plan.solution.apogee_m,
        actual_m: actual,
        plan_id: Some(applied.plan.id.clone()),
    };
    {
        let mut inner = rt(state).inner.lock().unwrap();
        inner.calibration.points.push(point.clone());
        if let Some(dir) = inner.data_dir.clone() {
            write_json(&dir, CALIBRATION_FILE, &inner.calibration).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("The calibration was not saved: {e}"),
                )
            })?;
            let _ = append_log(
                &dir,
                &json!({"event": "flight_calibration", "by": actor(principal), "point": point}),
            );
        }
    }
    crate::web::persist_message_db_only(
        state,
        format!(
            "Apogee planner flight calibration added by {}: predicted {:.0} m, actual {actual:.0} m, drag scale {k:.3}.",
            actor(principal).unwrap_or_default(),
            point.predicted_m
        ),
    );
    Ok(view(state))
}
/// The snapshot as the firmware sim's plant `conditions`, clamped to its ranges.
pub(super) fn firmware_sim_conditions(snap: &weather::Snapshot) -> Value {
    json!({
        "ambient_c": snap.surface_temp_c.clamp(-30.0, 50.0),
        "wind_mps": snap.wind_mps.clamp(0.0, 40.0),
        "wind_from_deg": snap.wind_from_deg.rem_euclid(360.0),
        "gust_mps": snap.gust_mps.clamp(0.0, 20.0),
    })
}
