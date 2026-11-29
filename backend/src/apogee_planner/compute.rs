//! Preparing and applying a plan, post-flight calibration and firmware-sim conditions.

use super::*;

/// The planner's inputs (vehicle, weather, motor fit, limits) for the current
/// settings or the overrides of a manual simulation.
pub(crate) fn prepare_with(
    state: &AppState,
    overrides: Option<&Overrides>,
) -> Result<Prepared, (StatusCode, String)> {
    let now = overrides.and_then(|o| o.now_ms).unwrap_or_else(now_ms);
    let site = overrides
        .and_then(|o| o.site)
        .unwrap_or_else(|| site(state));
    let fire_inputs = crate::fire_archive::fit_inputs(state);
    let points = fit_points_from(fire_inputs.clone());
    let fit = motor::MotorFit::fit(&points);
    let targets = current_targets(state);
    let inner = rt(state).inner.lock().unwrap();
    let settings = overrides
        .map(|o| o.settings.clone())
        .unwrap_or_else(|| inner.settings.clone());
    let launch_ms = settings.launch_time_ms.unwrap_or(now);
    let mut extra = Vec::new();
    let snapshot = match settings.weather_source.as_str() {
        "manual" => settings.manual_weather.snapshot(site, now, launch_ms),
        _ => {
            let cached = inner.weather_cache.clone().ok_or((
                StatusCode::CONFLICT,
                "No forecast is cached: fetch one (online weather must be enabled) or use manual weather.".to_string(),
            ))?;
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
            let mut s = cached;
            s.site.alt_msl_m = site.alt_msl_m;
            s
        }
    };
    let mut cfg = flight::Config::reference();
    let vehicle_source = match &inner.vehicle {
        Some(v) => {
            cfg.vehicle = v.imported.vehicle.clone();
            format!("OpenRocket import: {}", v.imported.name)
        }
        None => "tools/flight_profile/vehicle.json (SWEET_V6.ork)".to_string(),
    };
    let cd_scale = inner.calibration.cd_scale();
    cfg.aero.cd_scale = cd_scale;
    let calibration_points = inner.calibration.points.len();
    let vehicle_ms = inner.vehicle.as_ref().map(|v| v.imported_ms);
    drop(inner);
    let (max_sc, sources) = pressure_limit(state, &settings);
    let tank_c = settings.tank_temp_c.unwrap_or(snapshot.surface_temp_c);
    let nominal = settings
        .nominal_supercharge_psi
        .unwrap_or(targets.nitrous_target_pressure_psi);
    let hash = fnv(&serde_json::to_string(&json!({
        "settings": settings,
        // Manual weather is part of the settings; a forecast is identified by its fetch time.
        "weather": if snapshot.provider == "manual" { 0 } else { snapshot.fetched_ms }, "weather_source": settings.weather_source,
        "vehicle": vehicle_ms, "calibration": calibration_points, "fit": points, "site": site,
        "max_sc": max_sc, "nominal": nominal,
    }))
    .unwrap_or_default());
    let weather_age_s = ((now - snapshot.fetched_ms).max(0) as f64) / 1000.0;
    let (mut physics, mut physics_fit, mut residual_active) = (None, None, false);
    if settings.motor_model == "physics" {
        let pf = hybrid_fit::cached_fit(&fire_inputs);
        let env = snapshot.environment(
            cfg.environment.wind_shear_exponent,
            cfg.environment.wind_profile_cap,
        );
        let pad_pa = flight::atmosphere(env.site_msl_m, env.temp_offset_k, env.p_sl_pa).1;
        let hyper = data_dir_of(state)
            .and_then(|d| read_json::<hybrid_fit::ResidualHyper>(&d, RESIDUAL_FILE))
            .unwrap_or_default();
        let residual = hybrid_fit::residual(&pf, &hybrid_fit::fire_data(&fire_inputs), hyper);
        residual_active = residual.is_some();
        let grain = hybrid::spec()["flight_grain"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let placeholder = hybrid::spec()["grains"][&grain]["_about"]
            .as_str()
            .is_some_and(|a| a.contains("PLACEHOLDER"));
        if placeholder {
            extra.push(format!("The flight grain ({grain}) uses PLACEHOLDER star dimensions until the real ones are entered (tools/flight_profile/motors/hybrid_motor.json)."));
        }
        if pf.source == "spec" {
            extra.push(
                "No accepted fire with a thrust curve: the motor uses the shipped calibration."
                    .into(),
            );
        }
        physics = Some(motor::PhysicsMotor {
            params: pf.params(None),
            sigma_rel: pf.impulse_sigma_rel,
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
        flight_grain: p.physics_fit.as_ref().map(|_| {
            hybrid::spec()["flight_grain"]
                .as_str()
                .unwrap_or("")
                .to_string()
        }),
        physics_fit: p.physics_fit,
        residual_active: p.residual_active,
        settings: p.settings,
    };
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
    let fit = motor::MotorFit::fit(&fit_points(state));
    let env = plan.weather.environment(
        cfg.environment.wind_shear_exponent,
        cfg.environment.wind_profile_cap,
    );
    let m = motor::motor_for_fill(
        &cfg,
        &fit,
        plan.solution.fill_mass_kg,
        plan.tank_temp_c,
        plan.solution.supercharge_psi,
        plan.settings.tank_volume_l,
        1.0,
    );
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
