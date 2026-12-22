//! The live FlightForge flight in flight and after landing
//! (docs/flightforge-worker.md, "Live flight"): FlightForge flies the flight
//! again with what the station has measured so far, beside the built-in
//! in-flight predictor, labelled as FlightForge's.
//!
//! FlightForge's API cannot start a flight from a state in the air (no
//! position and velocity input: an API gap, listed in the docs), so the
//! flight is flown again from the pad with the measured inputs the built-in
//! predictor flies: its motor (FlightForge's own pad burn when the live flight
//! on the pad gave it, `set_refined_motor`), the measured thrust factor, the
//! burnout measured from the accelerometer, and the winds measured along the
//! track over the forecast. It reruns whenever one of them moves (newest
//! values, one at a time, no queue), so after landing the final winds give
//! one more landing estimate.
use flight_predictor::geo::round;
use flight_predictor::winds::speed_from;
use serde_json::{Value, json};

/// A new flight once the factor moves this much (or the burnout, motor,
/// winds or weather change).
const FACTOR_STEP: f64 = 0.01;
/// Wind layers' speed change (m/s) that starts a new flight.
const WIND_STEP_M_S: f64 = 1.0;

/// What a flight in flight flies (compared with the newest to decide on a new one).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Key {
    pub motor_label: String,
    pub factor: f64,
    pub burnout_s: Option<f64>,
    /// (height above the pad m, speed m/s, from °) per measured layer.
    pub winds: Vec<(f64, f64, f64)>,
    pub weather_rev: u64,
}

impl Key {
    pub(crate) fn of(m: &crate::live_prediction::Measured) -> Key {
        Key {
            motor_label: m.motor_label.clone(),
            factor: round(m.thrust_factor, 3),
            burnout_s: m.burnout_s.map(|b| round(b, 2)),
            winds: m
                .winds
                .iter()
                .map(|l| {
                    let (s, from) = speed_from(l.e_mps, l.n_mps);
                    (round(l.h_agl_m, 0), round(s, 1), round(from, 0))
                })
                .collect(),
            weather_rev: m.weather_rev,
        }
    }

    pub(crate) fn moved(&self, o: &Key) -> bool {
        let winds = self.winds.len() != o.winds.len()
            || self
                .winds
                .iter()
                .zip(&o.winds)
                .any(|(a, b)| (a.0 - b.0).abs() > 1.0 || (a.1 - b.1).abs() >= WIND_STEP_M_S);
        self.motor_label != o.motor_label
            || (self.factor - o.factor).abs() >= FACTOR_STEP
            || self.burnout_s.is_some() != o.burnout_s.is_some()
            || self.weather_rev != o.weather_rev
            || winds
    }
}

/// The motor as FlightForge flies it: (time, thrust × factor) up to the
/// measured burnout, then zero (CSV `time_s,thrust_n`). None without thrust.
pub(crate) fn motor_csv(m: &crate::live_prediction::Measured) -> Option<String> {
    let mut out = String::from("time_s,thrust_n\n");
    let mut n = 0;
    for (t, f) in m.motor.t.iter().zip(&m.motor.f) {
        if m.burnout_s.is_some_and(|b| *t > b) {
            out.push_str(&format!("{:.4},0\n", m.burnout_s.unwrap_or(*t)));
            n += 1;
            break;
        }
        out.push_str(&format!("{t:.4},{:.3}\n", f * m.thrust_factor));
        n += 1;
    }
    (n >= 2 && m.motor.impulse > 0.0).then_some(out)
}

/// The wind profile: each measured layer as FlightForge's level, then the
/// forecast's levels above the highest one measured.
pub(crate) fn wind_profile(key: &Key, forecast: &[Value]) -> Vec<Value> {
    let top = key
        .winds
        .iter()
        .map(|w| w.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut out: Vec<Value> = key
        .winds
        .iter()
        .map(|(h, s, from)| json!({"altitude_agl_m": h, "speed_m_s": s, "from_deg": from, "source": "measured along the track"}))
        .collect();
    out.extend(
        forecast
            .iter()
            .filter(|l| l["altitude_agl_m"].as_f64().is_some_and(|h| h > top))
            .cloned(),
    );
    out.sort_by(|a, b| {
        a["altitude_agl_m"]
            .as_f64()
            .partial_cmp(&b["altitude_agl_m"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// FlightForge's apogee and landing beside the built-in predictor's.
pub(crate) fn comparison(summary: &Value, m: &crate::live_prediction::Measured) -> Value {
    let ff_landing = (
        summary["landing"]["lat_deg"].as_f64(),
        summary["landing"]["lon_deg"].as_f64(),
    );
    let apart = match (ff_landing, m.builtin_landing) {
        ((Some(a), Some(b)), Some((c, d))) => {
            let (dist, brg) = crate::flight_plan::distance_bearing(c, d, a, b);
            json!({"distance_m": round(dist, 0), "bearing_deg": round(brg, 1)})
        }
        _ => Value::Null,
    };
    json!({
        "flightforge": {"label": "FlightForge (flown again with the measured inputs)", "apogee_m": summary["apogee_m"],
            "landing": summary["landing"]},
        "builtin": {"label": "Built-in in-flight predictor", "apogee_m": m.builtin_apogee_m.map(|a| round(a, 1)),
            "landing": m.builtin_landing.map(|(a, b)| json!({"lat_deg": a, "lon_deg": b}))},
        "apogee_difference_m": match (summary["apogee_m"].as_f64(), m.builtin_apogee_m) { (Some(a), Some(b)) => json!(round(a - b, 1)), _ => Value::Null },
        "landing_apart": apart,
    })
}

#[cfg(test)]
#[path = "live_measured_tests.rs"]
mod tests;
