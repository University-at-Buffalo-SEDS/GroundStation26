//! Firmware-sim rehearsal, weather, settings, ORK import and HTTP routes.

use super::*;

/// Sends the plan's weather to the firmware sim (admin; only when this station runs simulated firmware).
pub(crate) fn rehearse_in_firmware_sim(
    state: &AppState,
    principal: &AuthPrincipal,
) -> Result<Value, (StatusCode, String)> {
    if principal.anonymous || !principal.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            "Firmware simulation controls need an administrator.".into(),
        ));
    }
    let env = sim_environment(state);
    let control = crate::firmware_sim_mode::set_conditions(env["firmware_sim_conditions"].clone())
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    crate::web::persist_message_db_only(
        state,
        format!(
            "Apogee plan weather sent to the firmware simulation by {}: {}.",
            actor(principal).unwrap_or_default(),
            control["conditions"]
        ),
    );
    Ok(json!({"control": control, "sim_environment": env}))
}
/// The weather the station flies now: the applied plan's, else the last plan's,
/// else the cached forecast, else the manual entry (works offline).
pub(crate) fn current_weather(state: &AppState) -> weather::Snapshot {
    let inner = rt(state).inner.lock().unwrap();
    inner
        .applied
        .as_ref()
        .map(|a| a.plan.weather.clone())
        .or_else(|| inner.last_plan.as_ref().map(|p| p.weather.clone()))
        .or_else(|| inner.weather_cache.clone())
        .unwrap_or_else(|| {
            inner
                .settings
                .manual_weather
                .snapshot(site(state), now_ms(), now_ms())
        })
}
/// The weather a flight in progress flies (the loss-of-signal estimate): the
/// applied plan's, else the last plan's, unless the cache holds a forecast
/// fetched after it (refreshed in flight, docs/flight-plans.md) and the source
/// is not `manual` — then that; with no plan, the cache, else the manual
/// entry. Returns which one, in words.
pub(crate) fn flight_weather(state: &AppState) -> (weather::Snapshot, &'static str) {
    let inner = rt(state).inner.lock().unwrap();
    let planned = inner
        .applied
        .as_ref()
        .map(|a| (a.plan.weather.clone(), "applied plan"))
        .or_else(|| {
            inner
                .last_plan
                .as_ref()
                .map(|p| (p.weather.clone(), "last plan"))
        });
    // With the source `manual` the operator keeps the plan's weather.
    let cache = inner
        .weather_cache
        .clone()
        .filter(|c| c.provider != "manual" && inner.settings.weather_source != "manual");
    match (planned, cache) {
        (Some((p, _)), Some(c)) if c.fetched_ms > p.fetched_ms => {
            (c, "forecast refreshed since the plan")
        }
        (Some((p, why)), _) => (p, why),
        (None, Some(c)) => (c, "cached forecast"),
        (None, None) => (
            inner
                .settings
                .manual_weather
                .snapshot(site(state), now_ms(), now_ms()),
            "manual entry",
        ),
    }
}
/// The apogee planner's "online weather" setting (the simulator's provider
/// source follows it until set there).
pub(crate) fn online_weather_enabled(state: &AppState) -> bool {
    rt(state)
        .inner
        .lock()
        .unwrap()
        .settings
        .online_weather_enabled
}
/// The cached forecast (the provider's last good copy, kept on disk).
pub(crate) fn cached_forecast(state: &AppState) -> Option<weather::Snapshot> {
    rt(state)
        .inner
        .lock()
        .unwrap()
        .weather_cache
        .clone()
        .filter(|c| c.provider != "manual")
}
/// The FC barometer's pressure on the pad (Pa, age s), before Launch only.
pub(crate) fn pad_pressure(state: &AppState) -> Option<(f64, f64)> {
    station_pressure(state, now_ms())
}
/// Whether the station may refresh the forecast by itself (source `auto` or
/// `open_meteo`, online weather on) and the cached forecast's fetch time.
pub(crate) fn auto_weather(state: &AppState) -> (bool, Option<i64>) {
    let inner = rt(state).inner.lock().unwrap();
    (
        inner.settings.online_weather_enabled
            && matches!(
                inner.settings.weather_source.as_str(),
                "auto" | "open_meteo"
            ),
        inner.weather_cache.as_ref().map(|c| c.fetched_ms),
    )
}
pub(crate) fn sim_environment(state: &AppState) -> Value {
    let inner = rt(state).inner.lock().unwrap();
    let snap = inner
        .applied
        .as_ref()
        .map(|a| a.plan.weather.clone())
        .or_else(|| inner.last_plan.as_ref().map(|p| p.weather.clone()))
        .or_else(|| inner.weather_cache.clone())
        .unwrap_or_else(|| {
            inner
                .settings
                .manual_weather
                .snapshot(site(state), now_ms(), now_ms())
        });
    let fill = inner.applied.as_ref().map(|a| a.new_targets);
    json!({
        "environment": {
            "ambient_temp_c": snap.surface_temp_c,
            "surface_pressure_pa": snap.surface_pressure_pa,
            "wind_mps": snap.wind_mps,
            "wind_from_deg": snap.wind_from_deg,
            "gust_sigma_mps": snap.gust_mps,
            "winds_aloft": snap.levels.iter().map(|l| json!({"h_agl_m": l.h_agl_m, "speed_mps": l.speed_mps, "from_deg": l.from_deg})).collect::<Vec<_>>(),
        },
        "fill": fill.map(|t| json!({"nitrous_target_mass_kg": t.nitrous_target_mass_kg, "nitrous_target_pressure_psi": t.nitrous_target_pressure_psi})),
        "firmware_sim_conditions": firmware_sim_conditions(&snap),
        "source": snap.provider,
        "valid_time_ms": snap.valid_time_ms,
        "fetched_ms": snap.fetched_ms,
    })
}
/// The vehicle's .ork stored simulations flown by the station's model, once per vehicle.
fn openrocket_check(state: &AppState) -> Arc<Vec<ork_sims::Comparison>> {
    let (cached, vehicle, dir) = {
        let inner = rt(state).inner.lock().unwrap();
        (
            inner.ork_check.clone(),
            inner.vehicle.as_ref().map(|v| v.imported.vehicle.clone()),
            inner.data_dir.clone(),
        )
    };
    if let Some(c) = cached {
        return c;
    }
    let bytes = match (&vehicle, &dir) {
        (Some(_), Some(d)) => std::fs::read(d.join(DIR).join(VEHICLE_ORK_FILE)).ok(),
        (Some(_), None) => None,
        (None, _) => Some(crate::vehicle_geometry::DEFAULT_ORK.to_vec()),
    };
    let mut base = flight::Config::reference();
    if let Some(v) = vehicle {
        base.vehicle = v;
    }
    let rows = bytes
        .and_then(|b| ork::rocket_xml(&b).ok())
        .and_then(|x| ork::parse_xml(&x).ok())
        .map(|root| ork_sims::compare(&root, &base))
        .unwrap_or_default();
    let rows = Arc::new(rows);
    rt(state).inner.lock().unwrap().ork_check = Some(rows.clone());
    rows
}

/// The archive fires the fit may use, with whether the selection uses each
/// (no selection: the most recent one).
fn available_fires(state: &AppState, selection: Option<&[String]>) -> Vec<Value> {
    let eligible = crate::fire_archive::fit_inputs(state);
    let default_id = most_recent(eligible.clone()).map(|f| f.id);
    eligible
        .into_iter()
        .map(|f| {
            let latest = default_id.as_deref() == Some(f.id.as_str());
            json!({
                "id": f.id, "label": f.label, "fire_ms": f.fire_ms, "fill_kg": f.fill_kg,
                "impulse_ns": f.impulse_ns, "impulse_sigma_ns": f.impulse_sigma_ns,
                "tank_psi_at_ignition": f.tank_psi_at_ignition, "ambient_c": f.ambient_c,
                "has_thrust_curve": f.thrust.len() >= 5,
                "most_recent": latest,
                "selected": selection.map_or(latest, |ids| ids.contains(&f.id)),
            })
        })
        .collect()
}

/// The archive records the fit never uses, with why (shown as excluded).
fn excluded_fires(state: &AppState) -> Vec<Value> {
    crate::fire_archive::load_all(&crate::fire_archive::data_dir(state))
        .into_iter()
        .filter(|r| !r.in_fit)
        .map(|r| {
            let why = if r.simulated {
                "simulated".to_string()
            } else if !r.burn_detected {
                crate::fire_archive::NO_BURN_REASON.to_string()
            } else if r.review.status != "accepted" {
                r.review.status.clone()
            } else {
                "excluded".to_string()
            };
            json!({
                "id": r.id, "label": r.label, "fire_ms": r.ignition_ms,
                "status": r.review.status, "status_label": r.status_label, "why": why,
                "reason": r.reason,
                "reviewed_by": r.review.reviewed_by, "reviewed_ms": r.review.reviewed_ms,
                "burn_detected": r.burn_detected, "simulated": r.simulated,
            })
        })
        .collect()
}

/// The fit's fires with their ignition times.
fn fit_fires(fit: &motor::MotorFit, fires: &[Value]) -> Vec<Value> {
    fit.fires
        .iter()
        .map(|f| {
            let mut v = serde_json::to_value(f).unwrap_or_default();
            v["fire_ms"] = fires
                .iter()
                .find(|a| a["id"] == f.id.as_str())
                .map_or(Value::Null, |a| a["fire_ms"].clone());
            v
        })
        .collect()
}

pub(crate) fn view(state: &AppState) -> Value {
    let fit = motor::MotorFit::fit(&fit_points(state));
    let gate = apply_refusal(state);
    let site = site(state);
    let ork_check = openrocket_check(state);
    let regs = regulators(state);
    let (window, tolerance) = launch_window(state);
    let station_pa = station_pressure(state, now_ms());
    let preview = apply_preview(state);
    let selection = rt(state)
        .inner
        .lock()
        .unwrap()
        .settings
        .fit_fire_ids
        .clone();
    let fires = available_fires(state, selection.as_deref());
    let excluded = excluded_fires(state);
    let fit_fires = fit_fires(&fit, &fires);
    let inner = rt(state).inner.lock().unwrap();
    let recovery = inner
        .vehicle
        .as_ref()
        .and_then(|v| v.imported.recovery.clone())
        .filter(|r| r.config.is_some())
        .map(|r| json!({"source": "ork", "config": r.config, "devices": r.devices, "notes": r.notes}))
        .unwrap_or_else(|| json!({"source": "vehicle.json", "config": flight::Config::reference().recovery, "devices": [], "notes": []}));
    let vehicle = match &inner.vehicle {
        Some(v) => json!({
            "source": "ork", "name": v.imported.name, "file_name": v.file_name,
            "dry_mass_kg": v.imported.vehicle.dry_mass_kg, "length_m": v.imported.vehicle.length_m,
            "diameter_m": v.imported.vehicle.diameter_m, "cn_alpha_per_rad": v.imported.vehicle.cn_alpha_per_rad,
            "static_margin_cal": v.imported.vehicle.static_margin_cal, "imported_ms": v.imported_ms,
            "warnings": v.imported.warnings, "components": v.imported.components,
        }),
        None => {
            let v = flight::Config::reference().vehicle;
            json!({
                "source": "default", "name": "tools/flight_profile/vehicle.json (SWEET_V6.ork)",
                "dry_mass_kg": v.dry_mass_kg, "length_m": v.length_m, "diameter_m": v.diameter_m,
                "cn_alpha_per_rad": v.cn_alpha_per_rad, "static_margin_cal": v.static_margin_cal,
                "imported_ms": null, "warnings": [],
            })
        }
    };
    json!({
        "settings": inner.settings,
        "last_plan": inner.last_plan,
        "applied": inner.applied,
        "weather_cache": inner.weather_cache,
        "vehicle": vehicle,
        "motor_fit": {
            "c_ref_ns_per_kg": fit.c_ref_ns_per_kg, "n": fit.n, "sigma_c_rel": fit.sigma_c_rel,
            "sigma_n": fit.sigma_n, "p_ref_psi": fit.p_ref_psi, "fires": fit_fires,
            "history": inner.fit_history,
        },
        "apply_gate": {"allowed": gate.is_none(), "reason": gate},
        "post_flight": post_flight(inner.applied.as_ref()),
        "flight_calibration": {"cd_scale": inner.calibration.cd_scale(), "points": inner.calibration.points},
        "online_request_preview": weather::open_meteo_url(site),
        "recovery": recovery,
        "openrocket_check": *ork_check,
        "available_fires": fires,
        "excluded_fires": excluded,
        "station_limits": {
            "regulators": regs,
            "launch_mass_window_kg": window,
            "fill_tolerance_kg": tolerance,
        },
        "station_pressure": station_pa.map(|(pa, age)| json!({"pressure_pa": pa, "age_s": age, "source": "FC barometer"})),
        "weather_fetch": {
            "last_attempt_ms": inner.last_fetch_attempt_ms,
            "last_error": inner.last_fetch_error,
            "in_flight": inner.fetch_in_flight,
            "min_interval_s": weather::MIN_FETCH_INTERVAL_MS / 1000,
            "auto_refresh_s": weather::AUTO_REFRESH_MS / 1000,
            "auto_max_age_s": weather::AUTO_MAX_AGE_MS / 1000,
        },
        "apply_preview": preview,
    })
}
/// A settings write applied to the stored settings: fields the client sends
/// replace the stored ones, fields it leaves out (`motor_model`, a tank limit
/// it shows as not set, anything a newer station adds) keep their stored
/// values. A client that names a settings `version` other than this
/// station's was built for another planner and is refused rather than
/// silently migrated or downgraded.
pub(crate) fn merge_settings(
    current: &Settings,
    patch: &Value,
) -> Result<Settings, (StatusCode, String)> {
    let Some(fields) = patch.as_object() else {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid planner settings: expected a JSON object.".into(),
        ));
    };
    if let Some(version) = fields.get("version") {
        match version.as_u64() {
            Some(v) if v == u64::from(SETTINGS_VERSION) => {}
            Some(v) => {
                return Err((
                    StatusCode::CONFLICT,
                    format!(
                        "These planner settings are version {v}; this station's are version {SETTINGS_VERSION}. Reload the planner and save again."
                    ),
                ));
            }
            None => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Invalid planner settings: version must be an integer.".into(),
                ));
            }
        }
    }
    let mut merged = serde_json::to_value(current)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if let Some(stored) = merged.as_object_mut() {
        for (key, value) in fields {
            stored.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(merged).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid planner settings: {e}"),
        )
    })
}
pub(crate) fn update_settings(
    state: &AppState,
    principal: &AuthPrincipal,
    mut settings: Settings,
) -> Result<Value, (StatusCode, String)> {
    // An administrator's settings are current whatever version the client sent.
    settings.version = SETTINGS_VERSION;
    if principal.anonymous || !principal.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            "Only an administrator may change the apogee planner settings.".into(),
        ));
    }
    settings
        .validate()
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    {
        let mut inner = rt(state).inner.lock().unwrap();
        if settings.weather_source == "open_meteo"
            && !settings.online_weather_enabled
            && inner.weather_cache.is_none()
        {
            return Err((
                StatusCode::BAD_REQUEST,
                "Enable online weather (or pick manual) to use the Open-Meteo forecast.".into(),
            ));
        }
        let enabled_now = settings.online_weather_enabled && !inner.settings.online_weather_enabled;
        if let Some(dir) = inner.data_dir.clone() {
            write_json(&dir, SETTINGS_FILE, &settings).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("The planner settings were not saved: {e}"),
                )
            })?;
        }
        inner.settings = settings;
        if enabled_now {
            let text = format!(
                "Online weather enabled for the apogee planner by {}: forecasts send the launch site rounded to 0.01° and its altitude to api.open-meteo.com.",
                actor(principal).unwrap_or_default()
            );
            drop(inner);
            crate::web::persist_message_db_only(state, text);
        }
    }
    Ok(view(state))
}
pub(crate) fn import_ork(
    state: &AppState,
    principal: &AuthPrincipal,
    bytes: &[u8],
    file_name: Option<String>,
) -> Result<Value, (StatusCode, String)> {
    if principal.anonymous || !principal.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            "Only an administrator may import a vehicle.".into(),
        ));
    }
    if bytes.len() > MAX_ORK_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "The .ork file is too large.".into(),
        ));
    }
    let imported = ork::import(bytes, &flight::Config::reference().vehicle)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let geometry = crate::vehicle_geometry::generate(
        bytes,
        "import",
        file_name.as_deref().unwrap_or("vehicle.ork"),
    )
    .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let record = VehicleImport {
        imported_ms: now_ms(),
        file_name,
        imported,
    };
    {
        let mut inner = rt(state).inner.lock().unwrap();
        if let Some(dir) = inner.data_dir.clone() {
            let saved = std::fs::create_dir_all(dir.join(DIR))
                .and_then(|_| std::fs::write(dir.join(DIR).join(VEHICLE_ORK_FILE), bytes));
            saved
                .and_then(|_| write_json(&dir, VEHICLE_FILE, &record))
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("The vehicle was not saved: {e}"),
                    )
                })?;
        }
        inner.vehicle = Some(record.clone());
        inner.geometry = Some(Arc::new(geometry));
        inner.ork_check = None;
    }
    crate::web::persist_message_db_only(
        state,
        format!(
            "Apogee planner vehicle imported from OpenRocket by {}: {} ({:.2} kg dry, {:.2} m, {:.2} cal).",
            actor(principal).unwrap_or_default(),
            record.imported.name,
            record.imported.vehicle.dry_mass_kg,
            record.imported.vehicle.length_m,
            record.imported.vehicle.static_margin_cal
        ),
    );
    Ok(view(state))
}
pub(crate) fn clear_ork(
    state: &AppState,
    principal: &AuthPrincipal,
) -> Result<Value, (StatusCode, String)> {
    if principal.anonymous || !principal.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            "Only an administrator may change the vehicle.".into(),
        ));
    }
    let mut inner = rt(state).inner.lock().unwrap();
    if let Some(dir) = inner.data_dir.clone() {
        let _ = std::fs::remove_file(dir.join(DIR).join(VEHICLE_FILE));
        let _ = std::fs::remove_file(dir.join(DIR).join(VEHICLE_ORK_FILE));
    }
    inner.vehicle = None;
    inner.geometry = None;
    inner.ork_check = None;
    drop(inner);
    Ok(view(state))
}
pub(super) fn store_weather(state: &AppState, snap: &weather::Snapshot) {
    let mut inner = rt(state).inner.lock().unwrap();
    if let Some(dir) = inner.data_dir.clone() {
        let _ = write_json(&dir, WEATHER_FILE, snap);
    }
    inner.weather_cache = Some(snap.clone());
}
// ------------------------------------------------------------ HTTP

pub(super) fn error((status, text): (StatusCode, String)) -> Response {
    (status, Json(json!({"error": text}))).into_response()
}
pub(super) async fn principal(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    permission: Permission,
) -> Result<AuthPrincipal, Response> {
    crate::web::authorize_headers(state, headers, permission).await
}
pub(super) async fn get_view(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = principal(&state, &headers, Permission::ViewData).await {
        return r;
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(view(&state)),
    )
        .into_response()
}
pub(super) async fn put_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let p = match principal(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let patch: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return error((
                StatusCode::BAD_REQUEST,
                format!("Invalid planner settings: {e}"),
            ));
        }
    };
    let current = rt(&state).inner.lock().unwrap().settings.clone();
    let settings = match merge_settings(&current, &patch) {
        Ok(s) => s,
        Err(e) => return error(e),
    };
    match update_settings(&state, &p, settings) {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(e),
    }
}
pub(super) async fn post_fetch_weather(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let p = match principal(&state, &headers, Permission::SendCommands).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if p.anonymous || !p.permissions.send_commands {
        return error((
            StatusCode::FORBIDDEN,
            "Fetching a forecast needs permission to send commands.".into(),
        ));
    }
    let (enabled, launch) = {
        let inner = rt(&state).inner.lock().unwrap();
        (
            inner.settings.online_weather_enabled,
            inner.settings.launch_time_ms,
        )
    };
    if !enabled {
        return error((
            StatusCode::CONFLICT,
            "Online weather is off: an administrator must enable it in the planner settings."
                .into(),
        ));
    }
    match fetch_weather(&state, launch, true).await {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => error(e),
    }
}
/// Asks the forecast service once (only when online weather is enabled):
/// one request at a time, none within [`weather::MIN_FETCH_INTERVAL_MS`] of
/// the last (`manual`: the operator pressed Fetch; the `auto` refresh waits
/// [`weather::AUTO_REFRESH_MS`]). A failure keeps the cache and is recorded so
/// the plan can say why it flies the cached or manual weather.
pub(crate) async fn fetch_weather(
    state: &AppState,
    launch: Option<i64>,
    manual: bool,
) -> Result<weather::Snapshot, (StatusCode, String)> {
    let gap = if manual {
        weather::MIN_FETCH_INTERVAL_MS
    } else {
        weather::AUTO_REFRESH_MS
    };
    fetch_weather_gap(state, launch, manual, gap).await
}
/// [`fetch_weather`] with its own minimum gap since the last attempt (the
/// in-flight refresh waits less than the pre-flight `auto` refresh).
pub(crate) async fn fetch_weather_gap(
    state: &AppState,
    launch: Option<i64>,
    manual: bool,
    min_gap: i64,
) -> Result<weather::Snapshot, (StatusCode, String)> {
    let now = now_ms();
    if !crate::sim_weather::provider_enabled(state) {
        return Err((
            StatusCode::CONFLICT,
            "The weather provider source is off (Settings › Ground Station › Weather): the station does not fetch forecasts.".into(),
        ));
    }
    {
        let mut inner = rt(state).inner.lock().unwrap();
        if inner.fetch_in_flight {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "A forecast request is already running.".into(),
            ));
        }
        if let Some(last) = inner.last_fetch_attempt_ms
            && now - last < min_gap
        {
            return match inner.weather_cache.clone() {
                Some(c) if manual => Ok(c),
                _ => Err((
                    StatusCode::TOO_MANY_REQUESTS,
                    format!(
                        "The forecast was requested {} s ago: wait {} s.",
                        (now - last) / 1000,
                        (min_gap - (now - last)).max(0) / 1000 + 1
                    ),
                )),
            };
        }
        inner.fetch_in_flight = true;
        inner.last_fetch_attempt_ms = Some(now);
    }
    // Cleared however the request ends (a dropped request included).
    struct InFlight<'a>(&'a AppState);
    impl Drop for InFlight<'_> {
        fn drop(&mut self) {
            rt(self.0).inner.lock().unwrap().fetch_in_flight = false;
        }
    }
    let guard = InFlight(state);
    let result = weather::fetch_open_meteo(site(state), launch.unwrap_or(now), now).await;
    drop(guard);
    let mut inner = rt(state).inner.lock().unwrap();
    match result {
        Ok(snap) => {
            inner.last_fetch_error = None;
            drop(inner);
            store_weather(state, &snap);
            Ok(snap)
        }
        Err(e) => {
            inner.last_fetch_error = Some(e.clone());
            Err((
                StatusCode::BAD_GATEWAY,
                format!("{e}. The cached forecast (if any), else the manual entry, is used."),
            ))
        }
    }
}
pub(super) async fn post_compute(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let p = match principal(&state, &headers, Permission::SendCommands).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if p.anonymous || !p.permissions.send_commands {
        return error((
            StatusCode::FORBIDDEN,
            "Computing a plan needs permission to send commands.".into(),
        ));
    }
    // `auto`: refresh a missing or old forecast first; offline, the compute
    // falls back to the cache or the manual entry.
    let (source, enabled, launch, cached_ms) = {
        let inner = rt(&state).inner.lock().unwrap();
        (
            inner.settings.weather_source.clone(),
            inner.settings.online_weather_enabled,
            inner.settings.launch_time_ms,
            inner.weather_cache.as_ref().map(|c| c.fetched_ms),
        )
    };
    if source == "auto"
        && enabled
        && cached_ms.is_none_or(|t| now_ms() - t > weather::AUTO_REFRESH_MS)
    {
        let _ = fetch_weather(&state, launch, false).await;
    }
    match tokio::task::spawn_blocking(move || compute(&state, Some(&p))).await {
        Ok(Ok(plan)) => Json(plan).into_response(),
        Ok(Err(e)) => error(e),
        Err(_) => error((
            StatusCode::INTERNAL_SERVER_ERROR,
            "The planner failed.".into(),
        )),
    }
}
#[derive(Deserialize)]
pub(super) struct ApplyRequest {
    pub(super) plan_id: String,
}
pub(super) async fn post_apply(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let p = match principal(&state, &headers, Permission::SendCommands).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let request: ApplyRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => return error((StatusCode::BAD_REQUEST, "Expected {plan_id}.".into())),
    };
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return crate::web::admission_refused(&state, "Applying the apogee plan");
    };
    match apply(&state, &p, &request.plan_id) {
        Ok(a) => Json(a).into_response(),
        Err(e) => error(e),
    }
}
pub(super) async fn post_ork(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let p = match principal(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = headers
        .get("x-file-name")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(120).collect());
    match tokio::task::spawn_blocking(move || import_ork(&state, &p, &body, name)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => error(e),
        Err(_) => error((
            StatusCode::INTERNAL_SERVER_ERROR,
            "The import failed.".into(),
        )),
    }
}
pub(super) async fn delete_ork(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let p = match principal(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    match clear_ork(&state, &p) {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(e),
    }
}
#[derive(Deserialize, Default)]
pub(super) struct CalibrateRequest {
    #[serde(default)]
    pub(super) actual_apogee_m: Option<f64>,
}
pub(super) async fn post_calibrate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let p = match principal(&state, &headers, Permission::SendCommands).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let request: CalibrateRequest = if body.is_empty() {
        Default::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    match tokio::task::spawn_blocking(move || calibrate_flight(&state, &p, request.actual_apogee_m))
        .await
    {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => error(e),
        Err(_) => error((
            StatusCode::INTERNAL_SERVER_ERROR,
            "The calibration failed.".into(),
        )),
    }
}
pub(super) async fn post_rehearse(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let p = match principal(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    match rehearse_in_firmware_sim(&state, &p) {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(e),
    }
}
pub(super) async fn get_sim_environment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = principal(&state, &headers, Permission::ViewData).await {
        return r;
    }
    Json(sim_environment(&state)).into_response()
}
pub(crate) fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route("/api/apogee_planner", get(get_view))
        .route("/api/apogee_planner/settings", put(put_settings))
        .route(
            "/api/apogee_planner/weather/fetch",
            post(post_fetch_weather),
        )
        .route("/api/apogee_planner/compute", post(post_compute))
        .route("/api/apogee_planner/apply", post(post_apply))
        .route(
            "/api/apogee_planner/ork",
            post(post_ork)
                .delete(delete_ork)
                .layer(DefaultBodyLimit::max(MAX_ORK_BYTES)),
        )
        .route("/api/apogee_planner/calibrate_flight", post(post_calibrate))
        .route(
            "/api/apogee_planner/sim_environment",
            get(get_sim_environment),
        )
        .route(
            "/api/apogee_planner/sim_environment/apply",
            post(post_rehearse),
        )
}
