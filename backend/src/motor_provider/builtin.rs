//! The built-in model as a provider: the hybrid motor model with the private
//! motor data files (docs/motor-data.md, docs/hybrid-motor-model.md).
use super::{BUILT_IN, BurnQuery, MotorFile, Offer, OfferedMotor};
use crate::apogee_planner::hybrid;
use crate::burn_report::Predicted;

/// The motor file of the built-in model, as its data folder names it.
pub const MOTOR_FILE: &str = hybrid::SPEC_FILE;

/// The built-in offer, with the reason an installed FlightForge is not used
/// (None: FlightForge is not installed, which needs no reason).
pub fn offer(inactive_reason: Option<String>) -> Offer {
    let (motors, unavailable) = match hybrid::loaded() {
        Ok(model) => (vec![offered(model)], None),
        Err(why) => (Vec::new(), Some(why)),
    };
    Offer {
        provider: BUILT_IN,
        label: "Built-in model".into(),
        inactive_reason,
        program_version: None,
        program_commit: None,
        program_release: None,
        api_version: None,
        motors,
        motor_defaults: Default::default(),
        unavailable,
    }
}

/// The motor file's grains (`grains`, each with its plain `label` when it has
/// one) and its own default (`fire_grain_default`), without any fallback.
pub fn offered(model: &hybrid::Loaded) -> OfferedMotor {
    let grains = model.spec["grains"]
        .as_object()
        .map(|g| g.keys().cloned().collect())
        .unwrap_or_default();
    let grain_labels = grain_labels(&model.spec);
    OfferedMotor {
        file: MotorFile {
            name: MOTOR_FILE.into(),
            sha256: hybrid::DATA_FILES
                .iter()
                .find(|f| f.0 == MOTOR_FILE)
                .map(|f| f.1.to_owned()),
            derived_from: derived_from(&model.spec).map(Box::new),
        },
        purpose: "built-in model".into(),
        grains,
        grain_labels,
        grain_default: model.fire_grain().map(str::to_owned),
        problem: None,
    }
}

/// The motor file the spec's motor values were written from
/// (`motor_file`, tools/flight_profile/motor_spec.py), if it names one.
pub fn derived_from(spec: &serde_json::Value) -> Option<MotorFile> {
    let from = &spec["motor_file"];
    let name = from["name"].as_str().filter(|n| !n.is_empty())?;
    Some(MotorFile {
        name: name.to_owned(),
        sha256: from["identity_sha256"].as_str().map(str::to_owned),
        derived_from: None,
    })
}

/// The plain `label` of each grain of a spec that gives one, by grain id.
pub fn grain_labels(spec: &serde_json::Value) -> std::collections::BTreeMap<String, String> {
    spec["grains"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, g)| {
            let label = g["label"]
                .as_str()
                .map(str::trim)
                .filter(|l| !l.is_empty())?;
            Some((id.clone(), label.to_owned()))
        })
        .collect()
}

/// The calibrated model's burn with this grain.
pub fn predict(grain: &str, q: &BurnQuery) -> Result<Predicted, String> {
    let model = hybrid::loaded()?;
    let p = model.calibrated(Some(grain))?;
    let b = hybrid::simulate(
        &p,
        &model.data,
        q.fill_kg,
        q.tank_c,
        q.supercharge_psig,
        q.ambient_pa,
        0.01,
    );
    let pick = |f: &dyn Fn(&hybrid::Sample) -> f64| -> Vec<[f64; 2]> {
        b.samples
            .iter()
            .step_by(5)
            .map(|s| {
                [
                    (s.t * 1000.0).round() / 1000.0,
                    (f(s) * 10.0).round() / 10.0,
                ]
            })
            .collect()
    };
    let phases = crate::model_learning::burn_phases(&b);
    let r2 = |x: f64| (x * 100.0).round() / 100.0;
    let ambient = q.ambient_pa;
    Ok(Predicted {
        liquid_burn_s: phases.map(|p| r2(p.0)),
        vapor_burn_s: phases.map(|p| r2(p.1)),
        transition_s: phases.map(|p| r2(p.0)),
        model: "hybrid_motor (calibrated)".into(),
        grain: grain.into(),
        fill_kg: q.fill_kg,
        tank_c: q.tank_c,
        impulse_ns: b.summary.impulse_ns,
        burn_time_s: b.summary.burn_time_s,
        peak_thrust_n: b.summary.peak_thrust_n,
        curve: pick(&|s| s.thrust),
        tank_curve: pick(&|s| s.p_tank / hybrid::PSI - 14.696),
        chamber_curve: pick(&|s| (s.pc - ambient) / hybrid::PSI),
        ..Predicted::default()
    })
}
