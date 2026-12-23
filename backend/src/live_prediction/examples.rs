//! The live prediction's contract fixtures (crate::contract_fixtures): fixed,
//! invented inputs only. Test builds only.
use super::*;

/// Contract fixtures (crate::contract_fixtures): the status with every stage
/// filled from fixed inputs, and one stored record.
pub(crate) fn contract_examples(t0: i64, motor_prediction: Value) -> (Value, Value) {
    use flight_predictor::weather::{Level, Site, Snapshot};
    let model = predict::Model::default();
    let site = Site {
        lat_deg: 31.758,
        lon_deg: -102.046,
        alt_msl_m: 890.0,
    };
    let mut weather = Snapshot::calm(site);
    weather.provider = "open_meteo".into();
    weather.fetched_ms = t0 - 600_000;
    weather.valid_time_ms = t0;
    weather.wind_mps = 4.0;
    weather.wind_from_deg = 300.0;
    weather.levels = vec![Level {
        h_agl_m: 1000.0,
        speed_mps: 8.0,
        from_deg: 290.0,
        temp_c: Some(14.0),
    }];
    let mut sources = std::collections::BTreeMap::new();
    sources.insert(
        "weather".to_string(),
        predict::InputSource {
            source: "forecast (Open-Meteo), cached forecast".into(),
            age_s: Some(600.0),
            note: None,
        },
    );
    sources.insert(
        "humidity".to_string(),
        predict::InputSource {
            source: inputs::NOT_AVAILABLE.into(),
            age_s: None,
            note: Some("dry air".into()),
        },
    );
    let plain = |s: &str| predict::InputSource {
        source: s.into(),
        age_s: None,
        note: None,
    };
    for (k, v) in [
        (
            "winds_aloft",
            predict::InputSource {
                source: "forecast (Open-Meteo), cached forecast".into(),
                age_s: Some(600.0),
                note: None,
            },
        ),
        (
            "surface_pressure",
            predict::InputSource {
                source: inputs::NOT_AVAILABLE.into(),
                age_s: None,
                note: Some("standard atmosphere for the site altitude".into()),
            },
        ),
        (
            "tank_temp_c",
            plain("apogee planner setting (tank temperature)"),
        ),
        (
            "supercharge_psi",
            plain("planner nominal supercharge (the pressure target)"),
        ),
        (
            "target_apogee_m",
            plain("apogee planner setting (target apogee)"),
        ),
        (
            "vehicle",
            inputs::vehicle_source("tools/flight_profile/vehicle.json (SWEET_V6.ork)"),
        ),
        ("motor", inputs::motor_source("physics")),
    ] {
        sources.insert(k.to_string(), v);
    }
    // The weather detail the sources give (forecast, manual entry older than
    // it, the provider's observation for the surface, no ground barometer).
    use flight_predictor::sources as src;
    let detail = src::resolve(&src::SourceInputs {
        site,
        now_ms: t0,
        enabled: src::Enabled {
            system: true,
            weather_provider: true,
            manual: true,
        },
        forecast: Some(weather.clone()),
        forecast_label: "forecast (Open-Meteo)".into(),
        observation: None,
        observation_label: "observation (Open-Meteo current conditions)".into(),
        manual: Some(src::ManualEntry {
            entered_ms: t0 - 3_600_000,
            entered_by: "operator".into(),
            surface: src::ManualSurface {
                wind_mps: 6.0,
                wind_from_deg: 220.0,
                gust_mps: 2.0,
                temp_c: 12.0,
                pressure_hpa: None,
                relative_humidity_pct: None,
            },
            levels: Vec::new(),
        }),
        ground_baro: None,
        ground_baro_max_age_s: 120.0,
        rocket_pressure: None,
        flight_winds: Vec::new(),
        system_note: Some(crate::sim_weather::NO_BARO_CHANNEL.into()),
        provider_note: None,
    })
    .detail;
    let base = predict::Inputs {
        now_ms: t0,
        site,
        weather,
        target_apogee_m: Some(3048.0),
        samples: 12,
        sources,
        weather_detail: Some(detail),
        ..Default::default()
    };
    let mut inner = Inner::default();
    let targets_in = predict::Inputs {
        stage: Stage::PreFillTargets,
        ..base.clone()
    };
    let targets = record(
        Stage::PreFillTargets,
        None,
        t0,
        Some("groundstation_recording.db".into()),
        &model,
        json!(targets_in),
        json!({"dry_mass_kg": model.vehicle.vehicle.dry_mass_kg, "wet_mass_kg": null, "fill_kg": null,
            "tank_temp_c": targets_in.tank_temp_c, "motor_model": "physics", "model_version": model.version, "model_source": model.source}),
        json!(predict::run(&model, &targets_in).unwrap()),
    );
    let mut estimate_in = predict::Inputs {
        stage: Stage::PostFillEstimate,
        now_ms: t0 + 60_000,
        fill_kg: Some(8.2),
        supercharge_psi: 720.0,
        ..base.clone()
    };
    estimate_in.sources.insert(
        "fill_kg".into(),
        plain("loadcell (the station's calibrated fill mass)"),
    );
    estimate_in.sources.insert(
        "supercharge_psi".into(),
        predict::InputSource {
            source: "tank pressure telemetry (OX_TANK_PRESSURE)".into(),
            age_s: Some(1.0),
            note: None,
        },
    );
    let estimate = record(
        Stage::PostFillEstimate,
        None,
        t0 + 60_000,
        Some("groundstation_recording.db".into()),
        &model,
        json!(estimate_in),
        json!({"dry_mass_kg": model.vehicle.vehicle.dry_mass_kg, "wet_mass_kg": model.vehicle.vehicle.dry_mass_kg + 8.2, "fill_kg": 8.2,
            "fill_source": "loadcell (the station's calibrated fill mass)", "tank_pressure_psi": 720.0, "tank_pressure_age_s": 1.0,
            "tank_temp_c": estimate_in.tank_temp_c, "motor_model": "physics", "model_version": model.version, "model_source": model.source}),
        json!(predict::run(&model, &estimate_in).unwrap()),
    );
    let mut p = Predictor::new(&model, site, &base.weather);
    let sample = inflight::Sample {
        t_ms: t0 + 120_000,
        lat_deg: 31.759,
        lon_deg: -102.045,
        alt_msl_m: 2400.0,
        ve_mps: 4.0,
        vn_mps: 1.0,
        vu_mps: 90.0,
        phase: inflight::Phase::Ascent,
    };
    let prediction = p.update(&sample);
    let sigma = inflight::StateSigma {
        alt_m: 4.0,
        vu_mps: 3.0,
        source: "barometer and GPS (fused)",
    };
    let apogee = p.apogee(&sample, None, &sigma, Some(2400.0 - 890.0));
    for (i, (dt, a, lo, hi, basis)) in [
        (-9_000, 3105.0, 2810.0, 3420.0, "boost"),
        (-6_000, 3010.0, 2905.0, 3120.0, "coast"),
        (-3_000, 2985.0, 2930.0, 3044.0, "coast"),
        (
            0,
            apogee.apogee_m_agl,
            apogee.band.low_m,
            apogee.band.high_m,
            "coast",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        inner.apogee_trace.push_back(
            json!({"seq": i + 1, "created_ms": t0 + 120_000 + dt, "from_t_ms": t0 + 119_950 + dt,
            "apogee_m_agl": a, "low_m": lo, "high_m": hi, "basis": basis}),
        );
    }
    inner.path = Some({
        // The fusion's view and the flight's weather: GPS and barometer
        // 6 m apart, flight-track winds blended over the forecast.
        let altitude = flight_predictor::fusion::Altitude {
            t_ms: t0 + 120_000,
            fused_msl_m: Some(2400.0),
            vu_mps: Some(90.0),
            gps_msl_m: Some(2403.0),
            gps_age_s: Some(0.2),
            baro_msl_m: Some(2397.0),
            baro_age_s: Some(0.1),
            bias_m: 4.0,
            mach: Some(0.28),
            baro_rejected: None,
            disagree: false,
            gps_altitude_dropout: false,
        };
        let (e, n) = flight_predictor::flight::wind_vector(9.0, 285.0);
        let flight = src::resolve(&src::SourceInputs {
            site,
            now_ms: t0 + 120_000,
            enabled: src::Enabled {
                system: true,
                weather_provider: true,
                manual: true,
            },
            forecast: Some(base.weather.clone()),
            forecast_label: "forecast (Open-Meteo)".into(),
            observation: None,
            observation_label: String::new(),
            manual: None,
            ground_baro: None,
            ground_baro_max_age_s: 120.0,
            rocket_pressure: None,
            flight_winds: vec![flight_predictor::winds::WindLayer {
                h_agl_m: 1425.0,
                e_mps: e,
                n_mps: n,
                weight: 2.0,
                samples: 4,
                newest_ms: t0 + 119_000,
            }],
            system_note: Some(crate::sim_weather::NO_BARO_CHANNEL.into()),
            provider_note: None,
        });
        let barometer = json!({"used": false, "label": src::ROCKET_BARO_LABEL, "reason": flight_predictor::fusion::BaroReject::Burn.text()});
        let boost = flight_predictor::boost::BoostStatus {
            liftoff_ms: Some(t0 + 100_150),
            liftoff_source: Some(flight_predictor::boost::LiftoffSource::Accelerometer),
            accel_samples: 2_400,
            accel_last_ms: Some(t0 + 119_990),
            axis: Some((2, 1.0)),
            thrust_factor: Some(1.024),
            thrust_updates: 61,
        };
        let inputs = json!({"sample": sample, "altitude": altitude, "rocket_barometer": barometer,
                "weather": flight.snapshot, "weather_detail": flight.detail, "state_sigma": sigma, "boost": boost, "burnout": burn::example_burnout()});
        json!({"stage": Stage::InFlight, "seq": 4, "created_ms": t0 + 120_000, "compute_us": 0, "from": sample, "prediction": prediction,
                "apogee": apogee, "moved": burn::example_moved(), "actual_apogee_m_agl": null, "altitude": altitude, "inputs": inputs, "predicted": true})
    });
    let landing_in = predict::Inputs {
        stage: Stage::PostLanding,
        now_ms: t0 + 900_000,
        recovery: Recovery {
            last_fix: Some(flight_predictor::drift::Fix {
                t_ms: t0 + 660_000,
                lat_deg: 31.79,
                lon_deg: -102.02,
                alt_msl_m: 891.0,
                source: "RF GPS".into(),
            }),
            stale_after_ms: 5_000,
            predicted_landing: None,
        },
        ..base
    };
    let landing_out = predict::run(&model, &landing_in).unwrap();
    inner.landing = Some(
        json!({"stage": Stage::PostLanding, "created_ms": t0 + 900_000, "area": landing_out.landing_area, "inputs": landing_in, "predicted": true}),
    );
    for r in [&targets, &estimate] {
        inner.history.push_back(summary(r));
    }
    inner.targets = Some(targets.clone());
    inner.estimate = Some(estimate);
    (
        view_of(
            &inner,
            FlightState::Landed,
            motor_prediction,
            "ft",
            t0 + 121_000,
        ),
        targets,
    )
}
