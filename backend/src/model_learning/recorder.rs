//! The station's own record of each flight, kept for the learning
//! (docs/model-learning.md, "Flights the station records"): every rocket GPS
//! fix and FC barometer altitude from the first in-flight state to Landed, the
//! flight-state changes, the weather and the applied plan's predictions. At
//! touchdown (Landed, or two minutes out of flight) it is saved as a pending
//! flight record; an operator reviews it before it can enter a candidate.
//! Read-only: it only listens.
use super::flight_fit::{Events, FlightRecord, Predicted, PredictedEllipse, Sample};
use crate::flight_plan::Origin;
use crate::state::AppState;
use crate::types::{FlightState, TelemetryRow};
use std::sync::Mutex;

const MAX_SAMPLES: usize = 120_000;
/// Out of flight this long ends a recording that never saw Landed.
const END_AFTER_MS: i64 = 120_000;

struct Rec {
    start_ms: i64,
    origin: Origin,
    samples: Vec<Sample>,
    phases: Vec<(f64, FlightState)>,
    last_flying_ms: i64,
    simulated: bool,
}

static REC: Mutex<Option<Rec>> = Mutex::new(None);

/// A rocket row (FC/RF): GPS fixes and barometer altitudes while recording.
pub(crate) fn observe_row(row: &TelemetryRow) {
    let mut g = REC.lock().unwrap();
    let Some(rec) = g.as_mut() else {
        return;
    };
    if rec.samples.len() >= MAX_SAMPLES {
        return;
    }
    let v = |i: usize| {
        row.values
            .get(i)
            .copied()
            .flatten()
            .map(f64::from)
            .filter(|x| x.is_finite())
    };
    let t_s = (row.timestamp_ms - rec.start_ms) as f64 / 1000.0;
    match row.data_type.as_str() {
        "GPS_DATA" | "GPS_NAV" => {
            if let (Some(lat), Some(lon)) = (v(0), v(1))
                && (lat != 0.0 || lon != 0.0)
                && lat.abs() <= 90.0
                && lon.abs() <= 180.0
            {
                let (e, n) = rec.origin.en(lat, lon);
                rec.samples.push(Sample {
                    t_s,
                    e_m: Some(e),
                    n_m: Some(n),
                    gps_alt_m: v(2).map(|a| a - rec.origin.alt_msl_m),
                    ..Default::default()
                });
            }
        }
        "BAROMETER_DATA" if row.sender_id == "FC" => {
            if let Some(a) = v(crate::telemetry_schema::baro::ALTITUDE_M) {
                rec.samples.push(Sample {
                    t_s,
                    alt_agl_m: Some(a),
                    ..Default::default()
                });
            }
        }
        _ => {}
    }
}

/// Called every second with whether the rocket is in flight and its phase.
pub(crate) fn tick(state: &AppState, flying: bool, phase: FlightState, now: i64) {
    let mut g = REC.lock().unwrap();
    if flying && g.is_none() {
        let site = crate::apogee_planner::launch_site(state);
        *g = Some(Rec {
            start_ms: now,
            origin: Origin {
                lat_deg: site.lat_deg,
                lon_deg: site.lon_deg,
                alt_msl_m: site.alt_msl_m,
            },
            samples: Vec::new(),
            phases: Vec::new(),
            last_flying_ms: now,
            // A simulated source or the integrated ground test's replayed
            // flight; any mode on hardware (HITL included) records a real flight.
            simulated: crate::firmware_sim_mode::data_simulated() || crate::igt::igt_active(state),
        });
    }
    let Some(rec) = g.as_mut() else {
        return;
    };
    let t = (now - rec.start_ms) as f64 / 1000.0;
    if rec.phases.last().is_none_or(|p| p.1 != phase) {
        rec.phases.push((t, phase));
    }
    if flying {
        rec.last_flying_ms = now;
        return;
    }
    if phase != FlightState::Landed && now - rec.last_flying_ms < END_AFTER_MS {
        return;
    }
    let rec = g.take().unwrap();
    drop(g);
    if let Some(record) = finish(state, rec) {
        let data = super::data_dir(state);
        match super::save_flight(&data, &record) {
            Ok(()) => crate::web::persist_message_db_only(
                state,
                format!(
                    "Flight recorded for the model learning: {} ({} samples). Review it under Model learning before it is used.",
                    record.label,
                    record.samples.len()
                ),
            ),
            Err(e) => log::warn!("Model learning: the flight record was not saved: {e}"),
        }
    }
}

fn first(phases: &[(f64, FlightState)], s: FlightState) -> Option<f64> {
    phases.iter().find(|p| p.1 == s).map(|p| p.0)
}

/// The altitude at `t` from the barometer samples (nearest within 1 s).
fn alt_at(samples: &[Sample], t: f64) -> Option<f64> {
    samples
        .iter()
        .filter(|s| s.alt_agl_m.is_some() && (s.t_s - t).abs() <= 1.0)
        .min_by(|a, b| (a.t_s - t).abs().total_cmp(&(b.t_s - t).abs()))
        .and_then(|s| s.alt_agl_m)
}

/// The record of a finished flight (None: too little data to learn from).
fn finish(state: &AppState, mut rec: Rec) -> Option<FlightRecord> {
    rec.samples.sort_by(|a, b| a.t_s.total_cmp(&b.t_s));
    if rec.samples.len() < 20 {
        log::info!(
            "Model learning: the flight left {} samples; no record kept.",
            rec.samples.len()
        );
        return None;
    }
    let ph = &rec.phases;
    // The apogee: the highest 1 s mean of the barometer (else of the GPS altitude).
    let baro: Vec<(f64, f64)> = rec
        .samples
        .iter()
        .filter_map(|s| s.alt_agl_m.map(|a| (s.t_s, a)))
        .collect();
    let series: Vec<(f64, f64)> = if baro.len() >= 20 {
        baro
    } else {
        rec.samples
            .iter()
            .filter_map(|s| s.gps_alt_m.map(|a| (s.t_s, a)))
            .collect()
    };
    let mut apo: Option<(f64, f64)> = None;
    let mut lo = 0;
    let mut sum = 0.0;
    for hi in 0..series.len() {
        sum += series[hi].1;
        while series[hi].0 - series[lo].0 > 1.0 {
            sum -= series[lo].1;
            lo += 1;
        }
        let mean = sum / (hi - lo + 1) as f64;
        if apo.is_none_or(|a| mean > a.1) {
            apo = Some((0.5 * (series[lo].0 + series[hi].0), mean));
        }
    }
    let main_s = first(ph, FlightState::Reefing);
    let landing_s = first(ph, FlightState::Landed).or_else(|| {
        rec.samples
            .iter()
            .filter(|s| main_s.is_some_and(|m| s.t_s > m))
            .find(|s| s.alt_agl_m.is_some_and(|a| a < 3.0))
            .map(|s| s.t_s)
    });
    let fixes: Vec<[f64; 2]> = rec
        .samples
        .iter()
        .filter(|s| landing_s.is_some_and(|l| s.t_s >= l - 1.0))
        .filter_map(|s| Some([s.e_m?, s.n_m?]))
        .collect();
    let landing_en = (!fixes.is_empty()).then(|| {
        let e: Vec<f64> = fixes.iter().map(|f| f[0]).collect();
        let n: Vec<f64> = fixes.iter().map(|f| f[1]).collect();
        [super::stats::median(&e), super::stats::median(&n)]
    });
    let plan = crate::apogee_planner::applied_plan(state);
    let predicted = plan.as_ref().map(|p| {
        let lz = p.landing_zone.clone().unwrap_or_default();
        let el = &lz["landing_ellipse"];
        let point = el["center_e_m"]
            .as_f64()
            .zip(el["center_n_m"].as_f64())
            .or_else(|| {
                lz["landing"]["e_m"]
                    .as_f64()
                    .zip(lz["landing"]["n_m"].as_f64())
            })
            .map(|(e, n)| [e, n]);
        Predicted {
            plan_id: Some(p.id.clone()),
            apogee_m: Some(p.solution.apogee_m),
            landing_en_m: point,
            ellipse: el["semi_major_m"].as_f64().map(|a| PredictedEllipse {
                semi_major_m: a,
                semi_minor_m: el["semi_minor_m"].as_f64().unwrap_or(a),
                major_bearing_deg: el["major_bearing_deg"].as_f64().unwrap_or(0.0),
            }),
        }
    });
    let site = crate::apogee_planner::launch_site(state);
    Some(FlightRecord {
        id: format!("flight-{}", rec.start_ms),
        label: format!(
            "Flight {}{}",
            crate::apogee_planner::utc_text(rec.start_ms),
            if rec.simulated { " (simulated)" } else { "" }
        ),
        source: "live".into(),
        created_ms: rec.start_ms,
        simulated: rec.simulated,
        site: Some(site),
        weather: Some(crate::apogee_planner::current_weather(state)),
        descent_mass_kg: None,
        events: Events {
            ignition_s: first(ph, FlightState::Ascent).or(first(ph, FlightState::Launch)),
            burnout_s: first(ph, FlightState::Coast),
            apogee_s: apo.map(|a| a.0),
            apogee_agl_m: apo.map(|a| a.1),
            drogue_s: first(ph, FlightState::Descent),
            main_s,
            main_alt_agl_m: main_s.and_then(|m| alt_at(&rec.samples, m)),
            landing_s,
        },
        samples: rec.samples,
        landing_en_m: landing_en,
        predicted,
        review: crate::fire_archive::Review {
            status: "pending".into(),
            ..Default::default()
        },
    })
}
