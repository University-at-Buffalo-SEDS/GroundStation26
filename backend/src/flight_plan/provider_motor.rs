//! The motor provider's burn as a plan's motor (`motor_model: "flightforge"`):
//! FlightForge's `predict_burn` through the station's adapter
//! (crate::motor_provider), with the station's motor file and grain. The
//! Simulator page flies it by default when FlightForge is the provider
//! (docs/simulator-runs.md); every plan records the model that made it
//! (`motor_provider`).
use super::*;
use crate::burn_report::Predicted;
use crate::motor_provider::{self as mp, BurnQuery, Offer};

/// The plan motor model that flies the motor provider's (FlightForge's) burn.
pub(crate) const FLIGHTFORGE_MODEL: &str = "flightforge";

/// Who predicts a plan's burn and with what: the offer now, and its burn
/// for given conditions. The station's own (`Station`) reads the provider
/// and runs FlightForge; tests give their own.
pub(crate) trait BurnSource {
    fn offer(&self) -> Offer;
    fn burn(&self, offer: &Offer, q: &BurnQuery) -> Result<Predicted, String>;
}

/// The station's motor provider (may run FlightForge: off the executor).
pub(crate) struct Station;

impl BurnSource for Station {
    fn offer(&self) -> Offer {
        mp::status()
    }
    fn burn(&self, offer: &Offer, q: &BurnQuery) -> Result<Predicted, String> {
        mp::predict_with(
            &mp::Config::from_env(),
            offer,
            &mp::settings::chosen(),
            q,
            None,
        )
    }
}

/// The catalog entry of the provider's model for an offer, None when the
/// provider is not FlightForge (the built-in model is `physics`).
pub(crate) fn model_entry(offer: &Offer) -> Option<Value> {
    if offer.provider != mp::FLIGHTFORGE {
        return None;
    }
    let setup = mp::setup_for(offer, &mp::settings::chosen(), None);
    let what = match (&setup.motor, &setup.grain) {
        (Some(m), Some(g)) => format!(" ({}, {g})", m.name),
        (Some(m), None) => format!(" ({})", m.name),
        _ => String::new(),
    };
    let mut entry = json!({
        "id": FLIGHTFORGE_MODEL,
        "label": format!("Predicted curve: {}{what}", offer.label),
        "description": "FlightForge's motor model, as the station's motor provider: the motor file and grain of Settings › Ground Station › Motor prediction burned for this fill (thrust, tank and chamber pressure). The fill for a target apogee is chosen with the planner's motor model.",
        "needs_curve": false,
        "default": false,
        "provider": mp::FLIGHTFORGE,
    });
    if let Some(why) = setup.refusal {
        entry["label"] = format!("Predicted curve: {} (unavailable)", offer.label).into();
        entry["description"] = why.into();
        entry["unavailable"] = true.into();
    }
    Some(entry)
}

/// What made a plan's motor, recorded with it (`motor_provider`): the
/// provider, its version and commit, the motor file and grain for
/// FlightForge; the built-in model's id otherwise, with the reason the
/// provider's model was not flown when it was not chosen.
pub(crate) fn record(offer: &Offer, model: &str, burn: Option<&Predicted>) -> Value {
    match burn {
        Some(p) => json!({
            "provider": mp::FLIGHTFORGE,
            "label": offer.label,
            "model": model,
            "program_version": offer.program_version,
            "program_commit": offer.program_commit,
            "program_release": offer.program_release,
            "api_version": offer.api_version,
            "motor_file": p.motor_file,
            "grain": p.grain,
            "grain_source": p.grain_source,
        }),
        None => json!({
            "provider": mp::BUILT_IN,
            "label": "Built-in model",
            "model": model,
            "reason": mp::simulator_model(offer)["reason"],
        }),
    }
}

/// The provider's burn for a resolved plan at the site's ambient pressure.
pub(crate) fn burn_for(
    source: &dyn BurnSource,
    offer: &Offer,
    r: &Resolved,
    env: &flight::Environment,
) -> Result<Predicted, (StatusCode, String)> {
    if offer.provider != mp::FLIGHTFORGE {
        let why = mp::simulator_model(offer)["reason"]
            .as_str()
            .unwrap_or("FlightForge is not the station's motor provider.")
            .to_owned();
        return Err((StatusCode::CONFLICT, why));
    }
    let ambient_pa = flight::atmosphere(env.site_msl_m, env.temp_offset_k, env.p_sl_pa).1;
    let q = BurnQuery {
        fill_kg: r.fill_kg,
        tank_c: r.prepared.input.tank_c,
        supercharge_psig: r.supercharge_psi,
        ambient_pa,
        record_grain: None,
    };
    let p = source.burn(offer, &q).map_err(|why| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{} could not burn the motor: {why}", offer.label),
        )
    })?;
    if p.curve.len() < 2 {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{} answered without a thrust curve.", offer.label),
        ));
    }
    Ok(p)
}

/// The provider's burn as the motor the flight flies: its thrust curve as
/// given (no learned correction: that belongs to the built-in model), the
/// fill plus its fuel as propellant.
pub(crate) fn fill_motor(r: &Resolved, p: &Predicted) -> motor::FillMotor {
    let (t, f): (Vec<f64>, Vec<f64>) = p.curve.iter().map(|x| (x[0], x[1].max(0.0))).unzip();
    let mut m = flight::Motor::new(
        t,
        f,
        r.fill_kg * (1.0 + 1.0 / motor::OF_RATIO),
        r.prepared.input.cfg.motor.nozzle_exit_diameter_m,
        0.0,
        0.0,
    );
    m.prop_kg = m.prop_kg.max(1e-3);
    motor::FillMotor {
        impulse_ns: m.impulse,
        motor: m,
        // The dispersion's impulse spread: the fit's typical 5 %.
        sigma_rel: 0.05,
        mean_pressure_pa: 0.0,
    }
}

/// The burn curves of a provider's burn on its thrust times (thrust N, tank
/// and chamber psig), shaped as the built-in burn's (`burn_json`); what the
/// provider does not report (mass flows, N2O mass) is absent.
pub(crate) fn burn_json(p: &Predicted) -> Value {
    let t: Vec<f64> = p.curve.iter().map(|x| round(x[0], 3)).collect();
    let on = |curve: &[[f64; 2]]| -> Value {
        if curve.len() < 2 {
            return Value::Null;
        }
        let (xs, ys): (Vec<f64>, Vec<f64>) = curve.iter().map(|x| (x[0], x[1])).unzip();
        json!(
            t.iter()
                .map(|x| round(flight_predictor::hybrid::interp(&xs, &ys, *x), 1))
                .collect::<Vec<_>>()
        )
    };
    let phases = match (p.liquid_burn_s, p.vapor_burn_s) {
        (Some(l), Some(v)) => json!({
            "model_liquid_burn_s": round(l, 3), "model_vapor_burn_s": round(v, 3),
            "liquid_burn_s": round(l, 3), "vapor_burn_s": round(v, 3),
            "burn_s": round(l + v, 3), "learned": false,
        }),
        _ => Value::Null,
    };
    let peak_chamber = p
        .chamber_curve
        .iter()
        .map(|x| x[1])
        .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))));
    json!({
        "phases": phases,
        "t_s": t,
        "thrust_n": p.curve.iter().map(|x| round(x[1].max(0.0), 1)).collect::<Vec<_>>(),
        "chamber_psi": on(&p.chamber_curve),
        "tank_psi": on(&p.tank_curve),
        "thrust_factor": 1.0,
        "summary": {
            "impulse_ns": round(p.impulse_ns, 1), "peak_thrust_n": round(p.peak_thrust_n, 1),
            "burn_time_s": round(p.burn_time_s, 3),
            "peak_chamber_psi": peak_chamber.map(|v| round(v, 1)),
        },
    })
}
