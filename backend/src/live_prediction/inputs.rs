//! One input snapshot from the station's live data: what the predictor flies
//! and what the Simulator page shows are the same values, each with its source
//! and age ("not available" when the station has none).
use crate::apogee_planner as planner;
use flight_predictor::predict::{InputSource, Inputs, Model, Recovery, Stage};
use flight_predictor::sources::{Resolved, SurfaceValue};
use flight_predictor::winds;
use serde_json::{Value, json};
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

/// The model the station flies now (its vehicle, motor fit and tank, and
/// the physics motor when the planner flies it).
pub(crate) fn station_model(prepared: &planner::Prepared) -> Model {
    let i = &prepared.input;
    let physics = i
        .physics
        .as_ref()
        .zip(prepared.physics_fit.as_ref())
        .map(|(pm, pf)| flight_predictor::predict::PhysicsSpec {
            values: pf.values.clone(),
            grain: None,
            impulse_sigma_rel: pm.sigma_rel,
        });
    Model {
        physics,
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

/// The input source of one resolved weather value.
fn from_surface(v: Option<&SurfaceValue>) -> InputSource {
    match v {
        Some(v) if v.source == winds::ASSUMED => src(NOT_AVAILABLE, None, v.note.as_deref()),
        Some(v) => src(v.label.clone(), v.age_s, v.note.as_deref()),
        None => src(NOT_AVAILABLE, None, None),
    }
}

/// The winds aloft's source in one line: the one label, else the mix.
fn aloft_source(resolved: &Resolved) -> InputSource {
    let layers = &resolved.detail.layers;
    if layers.is_empty() {
        return src(
            NOT_AVAILABLE,
            None,
            Some(resolved.detail.layers_note.as_deref().unwrap_or(
                "the surface wind is extrapolated aloft with the power-law shear profile",
            )),
        );
    }
    let mut labels: Vec<&str> = Vec::new();
    for l in layers {
        let label = if l.source == winds::ESTIMATED {
            winds::FLIGHT_TRACK_LABEL
        } else {
            l.label.as_str()
        };
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    let newest = layers.iter().filter_map(|l| l.age_s).reduce(f64::min);
    src(labels.join(" + "), newest, None)
}

/// The vehicle as people read it: its name ("SWEET V6") as the source, the
/// file or import it comes from as the note (the page's (i)).
pub(crate) fn vehicle_source(raw: &str) -> InputSource {
    let name = raw
        .strip_prefix("OpenRocket import: ")
        .or_else(|| {
            let open = raw.rfind('(')?;
            raw[open + 1..].strip_suffix(')')
        })
        .map(|n| n.trim_end_matches(".ork").replace('_', " "))
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| raw.to_owned());
    src(name, None, Some(raw))
}

/// The motor model as people read it, its setting behind the (i).
pub(crate) fn motor_source(model: &str) -> InputSource {
    let text = match model {
        "physics" => "Physics model, fitted to the static-fire archive".to_owned(),
        "scaling" => {
            "Impulse scaling of the measured thrust curve, fitted to the static-fire archive"
                .to_owned()
        }
        other => format!("{other} motor model"),
    };
    src(
        text,
        None,
        Some(&format!("Apogee planner motor model: {model}")),
    )
}

/// The motor the predictor flies: the planner's (the physics motor with its
/// learned residual when the planner flies it, else the impulse-scaling fit).
pub(crate) fn station_motor(
    prepared: &planner::Prepared,
) -> &dyn flight_predictor::motor::MotorModel {
    match &prepared.input.physics {
        Some(pm) => pm,
        None => &prepared.input.fit,
    }
}

/// The inputs for `stage` from the planner's prepared inputs, the station's
/// weather by source (`resolved`) and the live values.
pub(crate) fn collect(
    stage: Stage,
    prepared: &planner::Prepared,
    resolved: &Resolved,
    live: &Live,
    now_ms: i64,
    recovery: Recovery,
) -> Inputs {
    let i = &prepared.input;
    let settings = planner::settings_snapshot_of(prepared);
    let w = &resolved.snapshot;
    let surface = &resolved.detail.surface;
    let mut sources = BTreeMap::new();
    sources.insert("weather".into(), from_surface(surface.get("surface_wind")));
    sources.insert("winds_aloft".into(), aloft_source(resolved));
    sources.insert(
        "surface_pressure".into(),
        from_surface(surface.get("surface_pressure_pa")),
    );
    sources.insert(
        "surface_temperature".into(),
        from_surface(surface.get("surface_temp_c")),
    );
    sources.insert("gust".into(), from_surface(surface.get("gust")));
    sources.insert(
        "humidity".into(),
        from_surface(surface.get("relative_humidity_pct")),
    );
    let weather_age = surface.get("surface_temp_c").and_then(|v| v.age_s);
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
    sources.insert("vehicle".into(), vehicle_source(&prepared.vehicle_source));
    sources.insert("motor".into(), motor_source(&settings.motor_model));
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
        tank_temp_c: settings.tank_temp_c.unwrap_or(w.surface_temp_c),
        fill_kg,
        supercharge_psi,
        target_apogee_m: Some(i.target_m),
        samples: 40,
        seed: 1,
        recovery,
        sources,
        weather_detail: Some(resolved.detail.clone()),
        band: flight_predictor::band::Basis {
            fill_measured: stage == Stage::PostFillEstimate && live.fill_kg.is_some(),
            tank_pressure_measured: stage == Stage::PostFillEstimate && live.tank_psi.is_some(),
            // The weather the predictor flies is the resolved one (live
            // observations first): its age is the lead time.
            weather_manual: matches!(w.provider.as_str(), "manual" | "assumed"),
            weather_lead_h: weather_age.unwrap_or(0.0).max(0.0) / 3600.0,
            pressure_measured: w.pressure_source.is_some()
                || surface
                    .get("surface_pressure_pa")
                    .is_some_and(|v| v.label.to_lowercase().contains("barometer")),
            gust_mps: w.gust_mps,
            ..i.band_basis.clone()
        },
    }
}

/// The collected values a run used, for the Simulator page: the fill, the
/// tank, the rocket's mass dry and wet, the motor and vehicle profile and the
/// model version.
pub(crate) fn collected(
    prepared: &planner::Prepared,
    model: &Model,
    inputs: &Inputs,
    live: &Live,
    now_ms: i64,
) -> Value {
    let dry = model.vehicle.vehicle.dry_mass_kg;
    let settings = planner::settings_snapshot_of(prepared);
    json!({
        "fill_kg": live.fill_kg,
        "fill_source": live.fill_kg.map(|_| "loadcell (the station's calibrated fill mass)"),
        "tank_pressure_psi": live.tank_psi.map(|p| p.0),
        "tank_pressure_age_s": live.tank_psi.map(|p| ((now_ms - p.1).max(0) as f64 / 100.0).round() / 10.0),
        "tank_temp_c": inputs.tank_temp_c,
        "tank_temp_source": inputs.sources.get("tank_temp_c").map(|s| s.source.clone()),
        "dry_mass_kg": dry,
        "wet_mass_kg": inputs.fill_kg.map(|f| dry + f),
        "motor_model": settings.motor_model,
        "vehicle": prepared.vehicle_source,
        "model_version": model.version,
        "model_source": model.source,
    })
}
