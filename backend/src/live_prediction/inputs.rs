//! One input snapshot from the station's live data: what the predictor flies
//! and what the Simulator page shows are the same values, each with its source
//! and age ("not available" when the station has none).
use crate::apogee_planner as planner;
use flight_predictor::predict::{InputSource, Inputs, Model, Recovery, Stage};
use std::collections::BTreeMap;

pub(crate) const NOT_AVAILABLE: &str = "not available";

fn src(source: impl Into<String>, age_s: Option<f64>, note: Option<&str>) -> InputSource {
    InputSource {
        source: source.into(),
        age_s: age_s.map(|a| (a.max(0.0) * 10.0).round() / 10.0),
        note: note.map(str::to_owned),
    }
}

/// The live values the adapter collects besides the planner's.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Live {
    /// The station's calibrated fill mass (kg).
    pub fill_kg: Option<f64>,
    /// OX_TANK_PRESSURE (psig) and its receipt time (ms).
    pub tank_psi: Option<(f64, i64)>,
}

/// The model the station flies now (its vehicle, motor fit and tank).
pub(crate) fn station_model(prepared: &planner::Prepared) -> Model {
    let i = &prepared.input;
    Model {
        source: format!("GroundStation26 live ({})", prepared.vehicle_source),
        vehicle: i.cfg.clone(),
        motor_fit: i.fit.clone(),
        tank_volume_l: i.tank_volume_l,
        max_fill_kg: i
            .launch_mass_window_kg
            .map(|w| w[1])
            .unwrap_or(Model::default().max_fill_kg),
        dt_s: i.dt,
        ..Model::default()
    }
}

/// The inputs for `stage` from the planner's prepared inputs and the live values.
pub(crate) fn collect(
    stage: Stage,
    prepared: &planner::Prepared,
    weather_basis: &str,
    live: &Live,
    now_ms: i64,
    recovery: Recovery,
) -> Inputs {
    let i = &prepared.input;
    let settings = planner::settings_snapshot_of(prepared);
    let w = &i.weather;
    let weather_age = ((now_ms - w.fetched_ms).max(0) as f64 / 1000.0).into();
    let weather_source = match w.provider.as_str() {
        "manual" => "manual entry (apogee planner settings)".to_string(),
        "open_meteo" => format!("forecast (Open-Meteo), {weather_basis}"),
        other => format!("{other}, {weather_basis}"),
    };
    let weather_age = (w.provider != "manual").then_some(weather_age).flatten();
    let mut sources = BTreeMap::new();
    sources.insert("weather".into(), src(&weather_source, weather_age, None));
    sources.insert(
        "winds_aloft".into(),
        if w.levels.is_empty() {
            src(
                NOT_AVAILABLE,
                None,
                Some("the surface wind is extrapolated aloft with the power-law shear profile"),
            )
        } else {
            src(&weather_source, weather_age, None)
        },
    );
    sources.insert(
        "surface_pressure".into(),
        match (w.surface_pressure_pa, &w.pressure_source) {
            (Some(_), Some(p)) => src(p.clone(), weather_age, None),
            (Some(_), None) => src(&weather_source, weather_age, None),
            (None, _) => src(
                NOT_AVAILABLE,
                None,
                Some("standard atmosphere for the site altitude"),
            ),
        },
    );
    sources.insert(
        "humidity".into(),
        match w.relative_humidity_pct {
            Some(_) => src(&weather_source, weather_age, None),
            None => src(NOT_AVAILABLE, None, Some("dry air")),
        },
    );
    sources.insert(
        "tank_temp_c".into(),
        match settings.tank_temp_c {
            Some(_) => src("apogee planner setting (tank temperature)", None, None),
            None => src(
                "surface temperature (weather)",
                weather_age,
                Some("no tank temperature sensor: the N₂O is taken at the surface temperature"),
            ),
        },
    );
    sources.insert(
        "vehicle".into(),
        src(prepared.vehicle_source.clone(), None, None),
    );
    sources.insert(
        "motor".into(),
        src(
            format!(
                "{} motor model, fitted to the fire archive",
                settings.motor_model
            ),
            None,
            None,
        ),
    );
    let (fill_kg, supercharge_psi) = match stage {
        Stage::PostFillEstimate => {
            sources.insert(
                "fill_kg".into(),
                match live.fill_kg {
                    Some(_) => src("loadcell (the station's calibrated fill mass)", None, None),
                    None => src(NOT_AVAILABLE, None, None),
                },
            );
            let psi = match live.tank_psi {
                Some((p, at)) => {
                    sources.insert(
                        "supercharge_psi".into(),
                        src(
                            "tank pressure telemetry (OX_TANK_PRESSURE)",
                            Some((now_ms - at) as f64 / 1000.0),
                            None,
                        ),
                    );
                    p
                }
                None => {
                    sources.insert(
                        "supercharge_psi".into(),
                        src(
                            "planner nominal supercharge (no tank pressure telemetry)",
                            None,
                            None,
                        ),
                    );
                    i.nominal_supercharge_psi
                }
            };
            (live.fill_kg, psi)
        }
        _ => {
            sources.insert(
                "supercharge_psi".into(),
                src(
                    "planner nominal supercharge (the pressure target)",
                    None,
                    None,
                ),
            );
            sources.insert(
                "target_apogee_m".into(),
                src("apogee planner setting (target apogee)", None, None),
            );
            (None, i.nominal_supercharge_psi)
        }
    };
    Inputs {
        stage,
        now_ms,
        site: w.site,
        weather: w.clone(),
        tank_temp_c: i.tank_c,
        fill_kg,
        supercharge_psi,
        target_apogee_m: Some(i.target_m),
        samples: 40,
        seed: 1,
        recovery,
        sources,
        weather_detail: None,
    }
}
