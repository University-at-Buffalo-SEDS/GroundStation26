//! The plan's inputs and bounds: regulators, the Launch mass window, the
//! weather fetch (mocked HTTP, cache, offline fallback), the FC barometer, the
//! fire selection, the .ork's recovery and stored simulations, the band factor
//! by factor and the "Set as fill targets" checks.
use super::tests::{SWEET_V6, principal, rig, solver_input};
use super::*;
use crate::station_mode::Mode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Supercharged (GSE Turbocharge configured): the N2 regulator caps the tank.
fn regs(n2: Option<f64>, n2o: Option<f64>) -> solver::Regulators {
    solver::Regulators {
        n2_psi: n2,
        n2o_psi: n2o,
        source: "test".into(),
        supercharge: Some(true),
    }
}

/// Configures GSE Turbocharge (a maximum added nitrogen mass), so the
/// station supercharges the tank, or switches it off (the GSE default).
fn set_turbocharge(state: &AppState, on: bool) {
    state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .turbocharge_max_added_mass_kg = on.then_some(0.3);
}

/// Saves station parameters through the normal edit path (as Settings >
/// Ground Station does), so the planner reads them as the station would.
fn set_parameters(state: &AppState, values: serde_json::Value) {
    let revision = state.station_parameters.list(None).revision;
    let body = json!({"expected_revision": revision, "values": values});
    state
        .station_parameters
        .update(&principal(false, true), body.to_string().as_bytes())
        .unwrap();
}

fn default_of(id: &str) -> f64 {
    crate::station_parameters::definition(id).unwrap().default
}

// ------------------------------------------------------------ solve

#[test]
fn apogee_rises_with_fill_and_the_solve_tracks_the_target() {
    let input = solver_input(2000.0);
    let fly = |fill: f64| {
        let mut i = input.clone();
        i.min_fill_kg = fill;
        i.target_m = 0.0; // below reach: the minimum fill is flown
        solver::solve(&i).apogee_m
    };
    let apogees: Vec<f64> = [4.0, 5.0, 6.0, 7.0, 8.0].into_iter().map(fly).collect();
    assert!(apogees.windows(2).all(|w| w[1] > w[0]), "{apogees:?}");
    let mut last_fill = 0.0;
    for target in [1500.0, 2000.0, 2500.0] {
        let s = solver::solve(&solver_input(target));
        assert_eq!(s.status, "ok", "{target}: {:?}", s.warnings);
        assert!(
            (s.apogee_m - target).abs() < 40.0,
            "{target}: {}",
            s.apogee_m
        );
        assert!(
            s.fill_mass_kg >= last_fill,
            "a higher target never needs less fill"
        );
        last_fill = s.fill_mass_kg;
    }
}

#[test]
fn the_n2_regulator_caps_the_supercharge_and_says_so() {
    let mut input = solver_input(2000.0);
    input.regulators = regs(Some(700.0), None);
    let s = solver::solve(&input);
    assert!(s.supercharge_psi <= 700.0 + 1e-9, "{}", s.supercharge_psi);
    assert!((s.limits.max_supercharge_psi - 700.0).abs() < 1e-9);
    assert!(
        s.warnings
            .iter()
            .any(|w| w.contains("N2 regulator set pressure (700 psi)")),
        "{:?}",
        s.warnings
    );
    assert!(
        s.limits
            .limit_sources
            .iter()
            .any(|l| l.contains("N2 regulator"))
    );
    // A target beyond the reach at the regulator: never a pressure above it.
    input.target_m = 6000.0;
    let high = solver::solve(&input);
    assert_eq!(high.status, "unreachable_high");
    assert!(high.supercharge_psi <= 700.0 + 1e-9);
    assert!(
        high.warnings
            .iter()
            .any(|w| w.contains("never proposes a pressure above it"))
    );
    // A regulator above every other limit changes nothing.
    let mut loose = solver_input(2000.0);
    loose.regulators = regs(Some(3000.0), None);
    assert_eq!(
        solver::solve(&loose).supercharge_psi,
        solver::solve(&solver_input(2000.0)).supercharge_psi
    );
}

#[test]
fn without_supercharge_the_n2o_regulator_caps_the_tank_pressure() {
    let mut input = solver_input(2000.0);
    input.regulators = solver::Regulators {
        supercharge: Some(false),
        ..regs(Some(3000.0), Some(700.0))
    };
    let s = solver::solve(&input);
    assert!(s.supercharge_psi <= 700.0 + 1e-9, "{}", s.supercharge_psi);
    assert!((s.limits.max_supercharge_psi - 700.0).abs() < 1e-9);
    assert!(
        s.limits
            .limit_sources
            .iter()
            .any(|l| l.contains("N2O regulator set pressure 700 psi")),
        "{:?}",
        s.limits.limit_sources
    );
    assert!(
        s.limits
            .limit_sources
            .iter()
            .any(|l| l.contains("Supercharge is off")),
        "{:?}",
        s.limits.limit_sources
    );
    // The N2 regulator does not cap an unsupercharged tank.
    let mut n2_low = input.clone();
    n2_low.regulators.n2_psi = Some(500.0);
    assert_eq!(solver::solve(&n2_low).supercharge_psi, s.supercharge_psi);
    // Supercharge state unknown: the N2 regulator, as the station assumes.
    let unknown = solver::Regulators {
        supercharge: None,
        ..regs(Some(650.0), Some(700.0))
    };
    assert_eq!(unknown.tank_cap(), (Some(650.0), "N2 regulator"));
}

#[test]
fn an_n2o_regulator_below_the_vapour_pressure_warns() {
    let mut input = solver_input(2000.0);
    input.tank_c = 20.0;
    input.regulators = regs(None, Some(600.0));
    let s = solver::solve(&input);
    assert!(
        s.warnings
            .iter()
            .any(|w| w.contains("N2O regulator set pressure (600 psi)")),
        "{:?}",
        s.warnings
    );
    input.regulators = regs(None, Some(900.0));
    assert!(
        !solver::solve(&input)
            .warnings
            .iter()
            .any(|w| w.contains("N2O regulator"))
    );
}

#[test]
fn the_launch_mass_window_bounds_the_fill() {
    let mut input = solver_input(2000.0);
    input.launch_mass_window_kg = Some([4.0, 8.0]);
    input.fill_tolerance_kg = 0.1;
    let lim = solver::limits(&input);
    assert!((lim.max_fill_kg - 7.9).abs() < 1e-9, "{}", lim.max_fill_kg);
    assert!((lim.min_fill_kg - 4.1).abs() < 1e-9, "{}", lim.min_fill_kg);
    assert!(
        lim.fill_limit_sources
            .iter()
            .any(|l| l.contains("Launch mass window"))
    );
    input.target_m = 6000.0;
    let high = solver::solve(&input);
    assert!(high.fill_mass_kg <= 7.9 + 1e-9);
    assert!(
        high.warnings
            .iter()
            .any(|w| w.contains("Launch mass window"))
    );
    input.target_m = 100.0;
    let low = solver::solve(&input);
    assert_eq!(low.status, "unreachable_low");
    assert!(low.fill_mass_kg >= 4.1 - 1e-9);
}

#[test]
fn the_band_is_a_stated_confidence_interval_with_each_inputs_share() {
    let mut input = solver_input(2000.0);
    input.fill_tolerance_kg = 0.1;
    let s = solver::solve(&input);
    let mut names: Vec<&str> = s.sensitivity.iter().map(|f| f.factor.as_str()).collect();
    // Largest share first: the motor impulse dominates on one fire.
    assert_eq!(names[0], "impulse");
    names.sort();
    assert_eq!(
        names,
        [
            "air_pressure",
            "air_temp",
            "drag",
            "dry_mass",
            "fill",
            "impulse",
            "tank_pressure",
            "tank_temp",
            "wind"
        ]
    );
    assert_eq!(s.apogee_band_confidence, 0.9);
    let band = s.apogee_band.as_ref().unwrap();
    assert_eq!([band.low_m, band.high_m], s.apogee_band_m);
    assert!(s.apogee_band_m[0] < s.apogee_m && s.apogee_m < s.apogee_band_m[1]);
    let shares: f64 = s.sensitivity.iter().map(|f| f.share).sum();
    assert!((shares - 1.0).abs() < 1e-3, "{shares}");
    let rss = s
        .sensitivity
        .iter()
        .map(|f| f.sigma_m.powi(2))
        .sum::<f64>()
        .sqrt();
    assert!(
        (rss - s.apogee_sigma_m).abs() < 1.0,
        "{rss} {}",
        s.apogee_sigma_m
    );
    // No worst-case stacking: narrower than the inputs' ±1.645σ added up.
    let stacked: f64 = s.sensitivity.iter().map(|f| 1.645 * f.sigma_m).sum();
    assert!(s.apogee_band_m[1] - s.apogee_m < stacked);
    let by = |s: &solver::Solution, k: &str| {
        s.sensitivity
            .iter()
            .find(|f| f.factor == k)
            .unwrap()
            .clone()
    };
    let fill = by(&s, "fill");
    assert!(fill.plus_apogee_m > fill.minus_apogee_m);
    assert!(fill.label.contains("kg"), "{}", fill.label);
    assert!(s.apogee_per_kg_m > 100.0, "{}", s.apogee_per_kg_m);
    let imp = by(&s, "impulse");
    assert!(imp.plus_apogee_m > s.apogee_m && imp.minus_apogee_m < s.apogee_m);
    // More wind uncertainty widens the wind input.
    let mut gusty = input.clone();
    gusty.weather.gust_mps = 6.0;
    gusty.weather.wind_mps = 10.0;
    let g = solver::solve(&gusty);
    assert!(by(&g, "wind").sigma_m > by(&s, "wind").sigma_m);
}

#[test]
fn wind_and_winds_aloft_lower_the_apogee_and_carry_the_landing_downwind() {
    let calm = {
        let mut i = solver_input(0.0);
        i.weather.wind_mps = 0.0;
        i.weather.gust_mps = 0.0;
        i.min_fill_kg = 6.0;
        i
    };
    let fly = |i: &solver::Input| solver::solve(i);
    let still = fly(&calm);
    let mut west = calm.clone();
    west.weather.wind_mps = 9.0;
    west.weather.wind_from_deg = 270.0;
    let windy = fly(&west);
    // Weathercocking: a wind from where the rail leans turns the rocket further over.
    let mut head = calm.clone();
    head.weather.wind_mps = 9.0;
    head.weather.wind_from_deg = calm.cfg.launch.azimuth_deg;
    let headwind = fly(&head);
    assert!(
        headwind.apogee_m < still.apogee_m - 20.0,
        "weathercocking: {} vs {}",
        headwind.apogee_m,
        still.apogee_m
    );
    assert!(windy.landing_en_m[0] > 300.0, "{:?}", windy.landing_en_m);
    assert!(windy.landing_en_m[0] > still.landing_en_m[0]);
    // A stronger wind aloft (forecast levels) carries it further still.
    let mut aloft = west.clone();
    aloft.weather.levels = vec![
        weather::Level {
            h_agl_m: 1000.0,
            speed_mps: 20.0,
            from_deg: 270.0,
            temp_c: None,
        },
        weather::Level {
            h_agl_m: 3000.0,
            speed_mps: 30.0,
            from_deg: 270.0,
            temp_c: None,
        },
    ];
    let jet = fly(&aloft);
    assert!(
        jet.drift_m > windy.drift_m * 1.2,
        "{} vs {}",
        jet.drift_m,
        windy.drift_m
    );
    // The profile interpolates by components between levels.
    let env = aloft.weather.environment(0.14, 1.4);
    let (e1, _) = env.wind.at(1000.0);
    let (e2, _) = env.wind.at(2000.0);
    let (e3, _) = env.wind.at(3000.0);
    assert!((e1 - 20.0).abs() < 1e-6 && (e2 - 25.0).abs() < 1e-6 && (e3 - 30.0).abs() < 1e-6);
}

// ------------------------------------------------------------ weather fetch

pub(crate) struct Forecast {
    pub(crate) hits: AtomicUsize,
    pub(crate) fail: AtomicBool,
    pub(crate) query: Mutex<String>,
}

/// Tests that point the forecast at a local server take this first: the
/// server address is process-wide.
pub(crate) static FORECAST_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn forecast_server() -> (Arc<Forecast>, String) {
    use axum::extract::RawQuery;
    let f = Arc::new(Forecast {
        hits: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        query: Mutex::new(String::new()),
    });
    let shared = f.clone();
    let app = axum::Router::new().route(
        "/v1/forecast",
        axum::routing::get(move |RawQuery(q): RawQuery| {
            let f = shared.clone();
            async move {
                f.hits.fetch_add(1, Ordering::SeqCst);
                *f.query.lock().unwrap() = q.unwrap_or_default();
                if f.fail.load(Ordering::SeqCst) {
                    (StatusCode::SERVICE_UNAVAILABLE, "down".to_string())
                } else {
                    (
                        StatusCode::OK,
                        include_str!("fixtures/open_meteo_20261122.json").to_string(),
                    )
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (f, format!("http://{addr}/v1/forecast"))
}

#[tokio::test]
async fn the_forecast_is_fetched_once_cached_rate_limited_and_falls_back_offline() {
    let _serial = FORECAST_TEST_LOCK.lock().await;
    let r = rig(Mode::Normal).await;
    let (server, base) = forecast_server().await;
    *weather::TEST_BASE_URL.lock().unwrap() = Some(base);
    let mut s = settings_snapshot(&r.state);
    s.weather_source = "auto".into();
    s.online_weather_enabled = true;
    s.launch_time_ms = Some(super::tests::NOON_UTC_MS);
    update_settings(&r.state, &principal(true, true), s).unwrap();
    // Offline before anything was fetched: the manual entry.
    let plan = compute(&r.state, None).unwrap();
    assert_eq!(plan.weather.provider, "manual");
    // One request; the query is the rounded site and the variables only.
    let snap = fetch_weather(&r.state, Some(super::tests::NOON_UTC_MS), true)
        .await
        .unwrap();
    assert_eq!(snap.provider, "open_meteo");
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    let q = server.query.lock().unwrap().clone();
    assert!(
        q.starts_with("latitude=") && q.contains("relative_humidity_2m"),
        "{q}"
    );
    assert!(!q.contains("admin") && !q.contains("key") && !q.contains("user"));
    // A second press within the interval returns the cache without a request.
    let again = fetch_weather(&r.state, None, true).await.unwrap();
    assert_eq!(again.fetched_ms, snap.fetched_ms);
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    // The automatic refresh waits its own (longer) interval.
    assert_eq!(
        fetch_weather(&r.state, None, false).await.unwrap_err().0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    let plan = compute(&r.state, None).unwrap();
    assert_eq!(plan.weather.provider, "open_meteo");
    // The service fails: the error is kept, the cache is flown and said so.
    server.fail.store(true, Ordering::SeqCst);
    rt(&r.state).inner.lock().unwrap().last_fetch_attempt_ms = None;
    let err = fetch_weather(&r.state, None, true).await.unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_GATEWAY);
    let plan = compute(&r.state, None).unwrap();
    assert_eq!(plan.weather.provider, "open_meteo");
    assert!(
        plan.solution
            .warnings
            .iter()
            .any(|w| w.contains("last forecast fetch failed"))
    );
    assert!(view(&r.state)["weather_fetch"]["last_error"].is_string());
    // A forecast too old for `auto`: the manual entry.
    rt(&r.state)
        .inner
        .lock()
        .unwrap()
        .weather_cache
        .as_mut()
        .unwrap()
        .fetched_ms -= weather::AUTO_MAX_AGE_MS + 60_000;
    let plan = compute(&r.state, None).unwrap();
    assert_eq!(plan.weather.provider, "manual");
    assert!(plan.solution.warnings.iter().any(|w| w.contains("h old")));
    // The cache survives a restart (the station keeps it on disk).
    let dir = data_dir_of(&r.state).unwrap();
    assert!(dir.join(DIR).join(WEATHER_FILE).exists());
    *weather::TEST_BASE_URL.lock().unwrap() = None;
}

#[tokio::test]
async fn the_fc_barometer_on_the_pad_sets_the_surface_pressure() {
    let r = rig(Mode::Normal).await;
    let now = now_ms();
    r.state
        .recent_telemetry_cache
        .lock()
        .unwrap()
        .push_back(crate::types::TelemetryRow {
            timestamp_ms: now - 3_000,
            data_type: "BAROMETER_DATA".into(),
            sender_id: "FC".into(),
            values: vec![Some(0.0), Some(90_500.0), Some(31.0)],
            over_range: 0,
            over_range_low: 0,
        });
    let plan = compute(&r.state, None).unwrap();
    assert_eq!(plan.weather.surface_pressure_pa, Some(90_500.0));
    assert!(
        plan.weather
            .pressure_source
            .as_deref()
            .is_some_and(|s| s.contains("FC barometer"))
    );
    assert!(
        (view(&r.state)["station_pressure"]["pressure_pa"]
            .as_f64()
            .unwrap()
            - 90_500.0)
            .abs()
            < 1e-6
    );
    // The FC's temperature (inside the AV bay) is never the air temperature.
    assert!((plan.weather.surface_temp_c - 15.0).abs() < 1e-9);
    // An explicit manual pressure wins; so does turning it off.
    let mut s = settings_snapshot(&r.state);
    s.manual_weather.surface_pressure_hpa = Some(910.0);
    update_settings(&r.state, &principal(true, true), s.clone()).unwrap();
    assert_eq!(
        compute(&r.state, None).unwrap().weather.surface_pressure_pa,
        Some(91_000.0)
    );
    s.manual_weather.surface_pressure_hpa = None;
    s.use_station_pressure = false;
    update_settings(&r.state, &principal(true, true), s).unwrap();
    assert!(
        compute(&r.state, None)
            .unwrap()
            .weather
            .pressure_source
            .is_none()
    );
    // In flight the barometer is not the pad's.
    r.state.set_local_flight_state(FlightState::Ascent);
    assert!(station_pressure(&r.state, now).is_none());
}

// ------------------------------------------------------------ fires

fn fire(id: &str, fill: f64, impulse: f64) -> crate::fire_archive::FitInput {
    crate::fire_archive::FitInput {
        id: id.into(),
        label: id.into(),
        fill_kg: fill,
        tank_psi_at_ignition: Some(700.0),
        supercharge_psi: Some(750.0),
        ambient_c: Some(15.0),
        impulse_ns: impulse,
        impulse_sigma_ns: 0.05 * impulse,
        ..Default::default()
    }
}

#[test]
fn the_fire_selection_narrows_the_fit_and_names_what_it_cannot_use() {
    let mut all = vec![fire("a", 6.0, 9_000.0), fire("b", 6.0, 12_000.0)];
    all[0].fire_ms = Some(2_000);
    all[1].fire_ms = Some(1_000);
    // No selection: the most recent valid fire only.
    let (chosen, warnings) = selected_fires(all.clone(), None);
    assert_eq!(
        chosen.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
        ["a"]
    );
    assert!(warnings.is_empty());
    let (chosen, warnings) = selected_fires(all.clone(), Some(&["b".into(), "gone".into()]));
    assert_eq!(
        chosen.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
        ["b"]
    );
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("gone"));
    // The selection moves the fit: the stronger fire alone gives more N·s per kg.
    let fit_all = motor::MotorFit::fit(&fit_points_from(all.clone()));
    let fit_b = motor::MotorFit::fit(&fit_points_from(chosen));
    assert!(fit_b.c_ref_ns_per_kg > fit_all.c_ref_ns_per_kg);
    let empty = Settings {
        fit_fire_ids: Some(Vec::new()),
        ..Default::default()
    };
    assert!(empty.validate().is_err());
}

// ------------------------------------------------------------ OpenRocket

#[test]
fn the_ork_recovery_sets_the_descent() {
    let imported = ork::import(SWEET_V6, &flight::Config::reference().vehicle).unwrap();
    let rec = imported.recovery.unwrap();
    assert_eq!(rec.devices.len(), 2);
    let cfg = rec.config.unwrap();
    // vehicle.json: 24.6 m/s at 1500 m AGL under the reefed canopy, 6.8 m/s under both.
    assert!(
        (cfg.drogue_descent_mps - 24.6).abs() < 0.5,
        "{}",
        cfg.drogue_descent_mps
    );
    assert!(
        (cfg.main_descent_mps - 6.8).abs() < 0.2,
        "{}",
        cfg.main_descent_mps
    );
    assert!((cfg.main_deploy_alt_agl_m - 457.2).abs() < 1e-6);
    assert!(cfg.drogue_delay_after_apogee_s >= 0.5);
}

#[test]
fn the_ork_stored_simulations_agree_with_the_station_model() {
    let root = ork::parse_xml(&ork::rocket_xml(SWEET_V6).unwrap()).unwrap();
    let rows = ork_sims::compare(&root, &flight::Config::reference());
    assert_eq!(rows.len(), 6);
    for r in &rows {
        assert!(
            r.apogee_error_pct.abs() < 3.0,
            "{}: OpenRocket {:.0} m, station {:.0} m",
            r.name,
            r.openrocket.apogee_m,
            r.station.apogee_m
        );
        assert!(
            (r.station.max_velocity_mps / r.openrocket.max_velocity_mps - 1.0).abs() < 0.02,
            "{}",
            r.name
        );
    }
    let irec = rows
        .iter()
        .find(|r| r.name == "IREC_STANDARDREPORT")
        .unwrap();
    assert!((irec.dry_mass_kg - 40.84).abs() < 0.05);
    for r in &rows {
        println!(
            "{:24} OR {:7.1} m  station {:7.1} m  {:+.2} %",
            r.name, r.openrocket.apogee_m, r.station.apogee_m, r.apogee_error_pct
        );
    }
}

#[tokio::test]
async fn the_view_serves_the_ork_check_recovery_limits_and_fires() {
    let r = rig(Mode::Normal).await;
    let v = view(&r.state);
    assert_eq!(v["openrocket_check"].as_array().unwrap().len(), 6);
    assert_eq!(v["recovery"]["source"], "vehicle.json");
    assert_eq!(
        v["station_limits"]["regulators"]["n2_psi"].as_f64(),
        Some(default_of(crate::station_parameters::N2_REGULATOR_SET_PSI))
    );
    assert_eq!(
        v["station_limits"]["regulators"]["n2o_psi"].as_f64(),
        Some(default_of(crate::station_parameters::N2O_REGULATOR_SET_PSI))
    );
    assert_eq!(
        v["station_limits"]["regulators"]["source"],
        "station parameters"
    );
    assert!(v["available_fires"].is_array());
    import_ork(
        &r.state,
        &principal(true, true),
        SWEET_V6,
        Some("SWEET_V6.ork".into()),
    )
    .unwrap();
    let v = view(&r.state);
    assert_eq!(v["recovery"]["source"], "ork");
    assert_eq!(v["openrocket_check"].as_array().unwrap().len(), 6);
    // The plan flies the imported recovery.
    let p = prepare(&r.state).unwrap();
    assert!((p.input.cfg.recovery.main_descent_mps - 6.8).abs() < 0.2);
}

// ------------------------------------------------------------ Set as fill targets

#[tokio::test]
async fn a_regulator_parameter_change_moves_the_cap_and_stales_the_plan() {
    use crate::station_parameters::{N2_REGULATOR_SET_PSI, N2O_REGULATOR_SET_PSI};
    crate::station_parameters::reset_for_test();
    let r = rig(Mode::Normal).await;
    set_turbocharge(&r.state, true);
    let plan = compute(&r.state, Some(&principal(false, true))).unwrap();
    assert_eq!(plan.solution.limits.regulators.supercharge, Some(true));
    assert_eq!(plan.solution.status, "ok");
    assert_eq!(
        plan.solution.limits.regulators.n2_psi,
        Some(default_of(N2_REGULATOR_SET_PSI))
    );
    // The N2 regulator turned down: the plan's cap follows it.
    set_parameters(&r.state, json!({N2_REGULATOR_SET_PSI: 600.0}));
    let lower = compute(&r.state, None).unwrap();
    assert_eq!(lower.solution.limits.regulators.n2_psi, Some(600.0));
    assert!(lower.solution.limits.max_supercharge_psi <= 600.0 + 1e-9);
    assert!(lower.solution.supercharge_psi <= 600.0 + 1e-9);
    assert!(
        lower
            .solution
            .limits
            .limit_sources
            .iter()
            .any(|s| s.contains("N2 regulator set pressure 600 psi (station parameters)")),
        "{:?}",
        lower.solution.limits.limit_sources
    );
    assert_ne!(lower.inputs_hash, plan.inputs_hash);
    // A regulator change that leaves the supercharge reachable still stales
    // the plan: applying it is refused with the reason, nothing is written.
    let before = r.state.fill_targets.lock().unwrap().clone();
    set_parameters(&r.state, json!({N2O_REGULATOR_SET_PSI: 700.0}));
    let err = apply(&r.state, &principal(false, true), &lower.id).unwrap_err();
    assert_eq!(err.0, StatusCode::CONFLICT);
    assert!(
        err.1.contains("regulator set pressures changed"),
        "{}",
        err.1
    );
    assert!(err.1.contains("N2O 750 psi -> 700 psi"), "{}", err.1);
    let preview = apply_preview(&r.state);
    assert_eq!(preview["allowed"], false);
    assert_eq!(preview["refusal"], err.1.as_str());
    assert_eq!(*r.state.fill_targets.lock().unwrap(), before);
    // Computed again, the plan applies.
    let fresh = compute(&r.state, Some(&principal(false, true))).unwrap();
    assert_eq!(fresh.solution.limits.regulators.n2o_psi, Some(700.0));
    apply(&r.state, &principal(false, true), &fresh.id).unwrap();
    crate::station_parameters::reset_for_test();
}

#[tokio::test]
async fn without_turbocharge_the_n2o_regulator_caps_the_plan_and_switching_stales_it() {
    use crate::station_parameters::{N2_REGULATOR_SET_PSI, N2O_REGULATOR_SET_PSI};
    crate::station_parameters::reset_for_test();
    let r = rig(Mode::Normal).await;
    set_turbocharge(&r.state, false);
    let plan = compute(&r.state, Some(&principal(false, true))).unwrap();
    assert_eq!(plan.solution.limits.regulators.supercharge, Some(false));
    let n2o = default_of(N2O_REGULATOR_SET_PSI);
    assert!(plan.solution.limits.max_supercharge_psi <= n2o + 1e-9);
    assert!(plan.solution.supercharge_psi <= n2o + 1e-9);
    // The N2O regulator turned down below the plan: refused, with the
    // station's wording and rule.
    let lowered = (plan.solution.supercharge_psi - 50.0).round();
    set_parameters(&r.state, json!({N2O_REGULATOR_SET_PSI: lowered}));
    let before = r.state.fill_targets.lock().unwrap().clone();
    let err = apply(&r.state, &principal(false, true), &plan.id).unwrap_err();
    assert_eq!(err.0, StatusCode::CONFLICT);
    assert!(
        err.1.contains("is above the N2O regulator set pressure")
            && err.1.contains("Supercharge is off"),
        "{}",
        err.1
    );
    assert_eq!(*r.state.fill_targets.lock().unwrap(), before);
    // The N2 regulator below the plan does not matter without supercharge.
    set_parameters(
        &r.state,
        json!({N2O_REGULATOR_SET_PSI: null, N2_REGULATOR_SET_PSI: 400.0}),
    );
    let plan = compute(&r.state, Some(&principal(false, true))).unwrap();
    assert!(plan.solution.supercharge_psi > 400.0);
    assert_eq!(apply_preview(&r.state)["allowed"], true);
    // Turbocharge switched on after computing: the plan is stale.
    set_turbocharge(&r.state, true);
    let err = apply(&r.state, &principal(false, true), &plan.id).unwrap_err();
    assert!(
        err.1.contains("tank pressure target") || err.1.contains("Supercharge was switched"),
        "{}",
        err.1
    );
    assert_eq!(*r.state.fill_targets.lock().unwrap(), before);
    crate::station_parameters::reset_for_test();
}

#[test]
fn the_preview_words_supply_warnings_as_the_station_does() {
    use crate::station_parameters::{N2_REGULATOR_SET_PSI, N2O_REGULATOR_SET_PSI, supply_warnings};
    crate::station_parameters::reset_for_test();
    for (supercharge, regulator, above) in [
        (Some(false), N2O_REGULATOR_SET_PSI, 800.0),
        (Some(true), N2_REGULATOR_SET_PSI, 1100.0),
        (None, N2_REGULATOR_SET_PSI, 1100.0),
    ] {
        let preview = supply_warnings_if_applied(above, supercharge);
        let station = supply_warnings::warnings(
            &crate::station_parameters::current(),
            &supply_warnings::Targets {
                n2o_fill_psi: Some(above),
                supercharge,
                ..Default::default()
            },
        );
        assert_eq!(station.len(), 1);
        assert_eq!(station[0].regulator, regulator);
        assert_eq!(preview, vec![station[0].message.clone()]);
    }
    // Default regulators: N2O 750, N2 1000 psi.
    assert!(supply_warnings_if_applied(740.0, Some(false)).is_empty());
    assert!(supply_warnings_if_applied(800.0, Some(true)).is_empty());
}

#[tokio::test]
async fn set_as_fill_targets_refuses_above_the_regulator_and_outside_the_window() {
    let r = rig(Mode::Normal).await;
    set_turbocharge(&r.state, true);
    let plan = compute(&r.state, Some(&principal(false, true))).unwrap();
    assert_eq!(plan.solution.status, "ok");
    let preview = apply_preview(&r.state);
    assert_eq!(preview["allowed"], true, "{preview}");
    assert_eq!(preview["plan_id"], plan.id);
    assert!(preview["basis"].as_str().unwrap().contains(&plan.id));
    assert!(
        (preview["to"]["nitrous_target_mass_kg"].as_f64().unwrap() - plan.solution.fill_mass_kg)
            .abs()
            < 1e-9
    );
    // The regulator turned down below the plan's supercharge: refused with the reason.
    let lowered = (plan.solution.supercharge_psi - 50.0).round();
    set_parameters(
        &r.state,
        json!({crate::station_parameters::N2_REGULATOR_SET_PSI: lowered}),
    );
    let before = r.state.fill_targets.lock().unwrap().clone();
    let err = apply(&r.state, &principal(false, true), &plan.id).unwrap_err();
    assert_eq!(err.0, StatusCode::CONFLICT);
    assert!(err.1.contains("N2 regulator"), "{}", err.1);
    assert_eq!(apply_preview(&r.state)["allowed"], false);
    assert_eq!(
        *r.state.fill_targets.lock().unwrap(),
        before,
        "nothing written"
    );
    // Recomputed at the lower regulator, the plan stays at or below it.
    let again = compute(&r.state, None).unwrap();
    assert!(again.solution.supercharge_psi <= lowered + 1e-9);
    set_parameters(
        &r.state,
        json!({crate::station_parameters::N2_REGULATOR_SET_PSI: null}),
    );
    // The window narrowed below the plan's fill: refused.
    let plan = compute(&r.state, None).unwrap();
    {
        let mut gse = r.state.gse.lock().unwrap();
        gse.engine.config.launch_mass_max_kg = (plan.solution.fill_mass_kg - 0.5) as f32;
        gse.engine.config.launch_mass_min_kg = 1.0;
    }
    let err = apply(&r.state, &principal(false, true), &plan.id).unwrap_err();
    assert!(err.1.contains("Launch mass window"), "{}", err.1);
    // Without permission: refused before anything else.
    assert_eq!(
        apply(&r.state, &principal(false, false), &plan.id)
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(*r.state.fill_targets.lock().unwrap(), before);
}

#[tokio::test]
async fn a_flight_calibration_flies_the_plans_own_motor() {
    let Some(_) = hybrid::loaded_or_skip() else {
        return;
    };
    let r = rig(Mode::Normal).await;
    let plan = compute(&r.state, Some(&principal(false, true))).unwrap();
    assert_eq!(plan.motor_model, "physics");
    apply(&r.state, &principal(false, true), &plan.id).unwrap();
    // The applied plan's landing zone: a stored flight plan, its landing on the watch.
    let zone = plan.landing_zone.as_ref().expect("landing zone");
    let id = zone["flight_plan_id"].as_str().unwrap();
    assert!(crate::flight_plan::load(&crate::flight_plan::directory(&r.state), id).is_some());
    assert!(zone["landing_ellipse"]["semi_major_m"].as_f64().unwrap() > 0.0);
    let (lat, lon, _, _) = predicted_landing(&r.state).expect("planned landing");
    let site = launch_site(&r.state);
    assert!((lat - site.lat_deg).abs() < 0.1 && (lon - site.lon_deg).abs() < 0.1);
    // The loss-of-signal estimate seeds a boost from this plan's ascent.
    let ascent = planned_ascent(&r.state).expect("planned ascent");
    assert!(ascent.iter().any(|p| p.2) && ascent.last().unwrap().1[2] > 1000.0);
    // The flight reached exactly the prediction: the drag scale stays about 1.
    let k = solve_cd_scale(&r.state, &plan, plan.solution.apogee_m).unwrap();
    assert!((k - 1.0).abs() < 0.05, "{k}");
}
