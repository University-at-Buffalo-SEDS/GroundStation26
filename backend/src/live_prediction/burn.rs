//! Mid-burn refinement and "how much the prediction moved, and why"
//! (docs/live-prediction.md, "Burn refinement" and "Moved and why").
//!
//! - [`BurnWatch`]: the burnout measured from the accelerometer. The thrust
//!   factor (flight_predictor::boost) scales the motor's thrust but keeps its
//!   burn time; once the axial specific force has stayed below zero (drag
//!   only: no thrust) for [`BURNOUT_SAMPLES`] samples past half the model's
//!   burn, the burn is over and the path coasts from then, even when the
//!   motor model still burns.
//! - [`Mover`]: each live apogee against the one before and against the
//!   pre-flight estimate, split by cause: the measured thrust (the apogee is
//!   flown again with the factor before, so its share is computed, not
//!   guessed), the motor changed, the burnout measured, the weather
//!   re-resolved, the basis (boost, coast, measured) and the rest, the
//!   measured state (altitude and climb rate).
//!
//! Advisory only, like the module: these change predictions, nothing else.
use flight_predictor::boost::BoostStatus;
use flight_predictor::inflight::{Boost, LiveApogee, Predictor, Sample, StateSigma};
use serde_json::{Value, json};

/// Samples in a row with no thrust that end the burn.
pub(crate) const BURNOUT_SAMPLES: u32 = 3;
/// The burnout is looked for past this share of the model's burn.
const BURNOUT_FROM_SHARE: f64 = 0.5;
/// A thrust factor change this large is explained by flying the apogee again.
const FACTOR_STEP: f64 = 0.005;
/// Changes smaller than this (m) are not listed as a cause.
const SHARE_MIN_M: f64 = 0.5;

/// The burnout measured from the accelerometer.
#[derive(Clone, Debug, Default)]
pub(crate) struct BurnWatch {
    below: u32,
    /// (sample time ms, motor time s) of the measured burnout.
    burnout: Option<(i64, f64)>,
}

impl BurnWatch {
    /// Feeds accelerometer samples (time order) with the tracker's axis and
    /// liftoff, and the predictor for the motor's time base.
    pub(crate) fn feed(
        &mut self,
        samples: &[(i64, [f64; 3])],
        status: &BoostStatus,
        p: &Predictor,
    ) {
        let (Some((axis, sign)), Some(liftoff)) = (status.axis, status.liftoff_ms) else {
            return;
        };
        if self.burnout.is_some() {
            return;
        }
        let burn_s = p.burn_s();
        for (t, a) in samples {
            if *t <= liftoff {
                continue;
            }
            let tb = p.liftoff_motor_time_s() + (*t - liftoff) as f64 / 1000.0;
            if tb < burn_s * BURNOUT_FROM_SHARE {
                continue;
            }
            if a[axis] * sign < 0.0 {
                self.below += 1;
                if self.below >= BURNOUT_SAMPLES {
                    self.burnout = Some((*t, tb));
                    return;
                }
            } else {
                self.below = 0;
            }
        }
    }

    /// The burnout's motor time (s), once measured.
    pub(crate) fn burnout_s(&self) -> Option<f64> {
        self.burnout.map(|b| b.1)
    }

    /// The burn for the path: none once the burnout is measured.
    pub(crate) fn gate(&self, burn: Option<Boost>) -> Option<Boost> {
        burn.filter(|_| self.burnout.is_none())
    }

    pub(crate) fn status(&self, p: &Predictor) -> Value {
        json!({"burnout_measured_s": self.burnout_s().map(|s| (s * 100.0).round() / 100.0),
            "model_burn_s": (p.burn_s() * 100.0).round() / 100.0,
            "source": self.burnout.map(|_| "accelerometer (no thrust for 3 samples)")})
    }
}

/// What one update stood on, for the next one's comparison.
#[derive(Clone, Debug, Default, PartialEq)]
struct Snap {
    apogee_m: f64,
    factor: f64,
    motor: String,
    weather_rev: u64,
    basis: String,
    burnout: bool,
}

/// The live apogee's moves, by cause, this flight.
#[derive(Clone, Debug, Default)]
pub(crate) struct Mover {
    last: Option<Snap>,
    /// Sum of each cause's share since the first update (m).
    totals: [f64; 6],
    first_m: Option<f64>,
}

const CAUSES: [(&str, &str); 6] = [
    ("thrust", "The measured thrust (accelerometer)"),
    ("motor", "A new motor for the burn"),
    ("burnout", "The burnout measured"),
    (
        "weather",
        "The weather re-resolved (flight-track winds, rocket barometer)",
    ),
    ("basis", "The climb ended: the highest altitude measured"),
    ("state", "The measured state (altitude and climb rate)"),
];

/// What the explanation needs of one update.
pub(crate) struct Update<'a> {
    pub predictor: &'a Predictor,
    pub sample: &'a Sample,
    pub burn: Option<&'a Boost>,
    pub sigma: &'a StateSigma,
    pub highest: Option<f64>,
    pub apogee: &'a LiveApogee,
    pub weather_rev: u64,
    pub burnout: bool,
    /// The pre-flight estimate's apogee (m AGL), when there was one.
    pub preflight_m: Option<f64>,
}

fn r1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

impl Mover {
    /// This update against the one before and the pre-flight estimate, by cause.
    pub(crate) fn explain(&mut self, u: Update) -> Value {
        let (_, motor) = u.predictor.motor();
        let now = Snap {
            apogee_m: u.apogee.apogee_m_agl,
            factor: u.burn.map_or(1.0, |b| b.thrust_factor),
            motor: motor.to_owned(),
            weather_rev: u.weather_rev,
            basis: u.apogee.basis.clone(),
            burnout: u.burnout,
        };
        let mut shares = [0.0; 6];
        let mut reasons = Vec::new();
        let step = match &self.last {
            None => 0.0,
            Some(last) => {
                let delta = now.apogee_m - last.apogee_m;
                let mut left = delta;
                if let Some(b) = u.burn
                    && (b.thrust_factor - last.factor).abs() >= FACTOR_STEP
                {
                    let mut before = *b;
                    before.thrust_factor = last.factor;
                    let again = u
                        .predictor
                        .apogee(u.sample, Some(&before), u.sigma, u.highest);
                    shares[0] = now.apogee_m - again.apogee_m_agl;
                    left -= shares[0];
                    reasons.push(format!(
                        "Thrust factor {:.3} → {:.3}",
                        last.factor, b.thrust_factor
                    ));
                }
                let mut other = |i: usize, why: String| {
                    shares[i] = left;
                    left = 0.0;
                    reasons.push(why);
                };
                if now.motor != last.motor {
                    other(1, format!("Motor: {}", now.motor));
                } else if now.burnout && !last.burnout {
                    other(2, "Burnout measured: the path coasts from now".into());
                } else if now.basis != last.basis && now.basis == "measured" {
                    other(4, "The climb ended".into());
                } else if now.weather_rev != last.weather_rev {
                    other(3, "Weather re-resolved".into());
                }
                shares[5] = left;
                delta
            }
        };
        if self.first_m.is_none() {
            self.first_m = Some(now.apogee_m);
        }
        for (t, s) in self.totals.iter_mut().zip(shares) {
            *t += s;
        }
        self.last = Some(now.clone());
        let causes: Vec<Value> = CAUSES
            .iter()
            .zip(self.totals)
            .filter(|(_, m)| m.abs() >= SHARE_MIN_M)
            .map(|((id, label), m)| json!({"id": id, "label": label, "moved_m": r1(m)}))
            .collect();
        json!({
            "step_m": r1(step), "step_reasons": reasons,
            "since_first_m": self.first_m.map(|f| r1(now.apogee_m - f)),
            "since_preflight_m": u.preflight_m.map(|p| r1(now.apogee_m - p)), "preflight_m": u.preflight_m.map(r1),
            "causes": causes,
            "note": "Each cause's share since the first in-flight prediction; the thrust's is computed by flying the apogee again with the factor before.",
        })
    }
}

/// What the in-flight predictor flies now, for the live FlightForge flight
/// in flight and after landing (flightforge_worker::live): its motor, the
/// measured thrust factor and burnout, the winds measured along the track,
/// the weather revision, and its own apogee and landing for the comparison.
#[derive(Clone, Debug)]
pub(crate) struct Measured {
    pub motor: flight_predictor::flight::Motor,
    pub motor_label: String,
    pub thrust_factor: f64,
    pub burnout_s: Option<f64>,
    pub winds: Vec<flight_predictor::winds::WindLayer>,
    pub weather_rev: u64,
    pub builtin_apogee_m: Option<f64>,
    pub builtin_landing: Option<(f64, f64)>,
}

/// [`Measured`] while the predictor has a flight (None before liftoff's predictor).
pub(crate) fn measured() -> Option<Measured> {
    let inner = super::rt().lock().unwrap();
    let p = inner.predictor.as_ref()?;
    let (motor, label) = p.motor();
    let path = inner.path.as_ref();
    let landing = path.and_then(|v| {
        v["prediction"]["events"]
            .as_array()?
            .iter()
            .rfind(|e| e["kind"] == "landing")
            .and_then(|e| Some((e["lat_deg"].as_f64()?, e["lon_deg"].as_f64()?)))
    });
    Some(Measured {
        motor: motor.clone(),
        motor_label: label.to_owned(),
        thrust_factor: inner.boost.status().thrust_factor.unwrap_or(1.0),
        burnout_s: inner.burn_watch.burnout_s(),
        winds: inner.flight_winds.layers(),
        weather_rev: inner.weather_rev,
        builtin_apogee_m: path.and_then(|v| v["apogee"]["apogee_m_agl"].as_f64()),
        builtin_landing: landing,
    })
}

/// Drops the refined motor when its label starts with `prefix` (the live
/// FlightForge flight no longer fits the measured values): the burn flies
/// the station's own motor again from the next predictor.
pub(crate) fn clear_refined_motor(prefix: &str) {
    let mut inner = super::rt().lock().unwrap();
    if inner
        .refined_motor
        .as_ref()
        .is_some_and(|(_, l)| l.starts_with(prefix))
    {
        inner.refined_motor = None;
    }
}

/// The contract fixture's burnout (invented values).
#[cfg(test)]
pub(crate) fn example_burnout() -> Value {
    json!({"burnout_measured_s": null, "model_burn_s": 6.4, "source": null})
}

/// The contract fixture's moves (invented values).
#[cfg(test)]
pub(crate) fn example_moved() -> Value {
    json!({"step_m": 3.2, "step_reasons": ["Thrust factor 1.018 → 1.024"], "since_first_m": 41.5,
        "since_preflight_m": -62.0, "preflight_m": 3110.0,
        "causes": [{"id": "thrust", "label": CAUSES[0].1, "moved_m": 48.3}, {"id": "state", "label": CAUSES[5].1, "moved_m": -6.8}],
        "note": "Each cause's share since the first in-flight prediction; the thrust's is computed by flying the apogee again with the factor before."})
}

#[cfg(test)]
#[path = "burn_tests.rs"]
mod tests;
