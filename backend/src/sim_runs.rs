//! Simulator runs: a flight or ground-test simulation started from the
//! Simulator page, kept with its results (docs/simulator-runs.md).
//!
//! A run flies the station's existing engines through one API and never a
//! second copy of the physics:
//!
//! - **flight**: the apogee planner's flight model as a flight plan flies it
//!   (`flight_plan::compute`: the vehicle, the chosen motor model, the
//!   weather, the rail, the drogue/main descent and the landing dispersion),
//!   with the downlink modelled at the chosen radio loss and cut; a cut hands
//!   over to the station's loss-of-signal estimate (`los_predict::predict`),
//!   compared with the simulated landing;
//! - **ground_test**: the motor model's burn on the stand (a burn plan) and
//!   the integrated ground test's thrust stream to the FC over the modelled
//!   radio (`igt::thrust_stream::link`, the station's own frame builder):
//!   which batches the FC fills from the predicted curve and whether it falls
//!   back to it.
//!
//! The FirmwareSimulator end-to-end runs (the boards' real firmware) need a
//! development machine: the catalog lists them as unavailable with the reason.
//!
//! Safety: a run is computation only. It sends no command, writes no setting
//! and touches no recording; it is refused unless the station's data is
//! simulated (firmware simulation, the internal flight sim or the FlightSim
//! runtime), and starting, stopping and editing runs need the same
//! permission as other operator data (send commands); deleting one needs the
//! station's delete permission (an administrator, `data_delete`). Everything it serves is
//! labelled `SIMULATION` (`label`, `simulated: true`). Retention removes only
//! unpinned runs in its own directory, never a recording.
use crate::auth::AuthPrincipal;
use crate::flight_plan as fp;
use crate::state::AppState;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod engine;
mod routes;
pub(crate) mod store;
#[cfg(test)]
pub(crate) use routes::fixture_run;
pub(crate) use routes::routes;

pub(crate) const FORMAT: &str = "gs26.sim_run";
pub(crate) const VERSION: u32 = 1;
/// What every run, export and view says it is.
pub(crate) const LABEL: &str = "SIMULATION";
/// The radio loss choices the page offers (percent, each way).
pub(crate) const RADIO_LOSS_CHOICES: [f64; 4] = [0.0, 10.0, 30.0, 50.0];

type Refusal = (StatusCode, String);

fn bad(text: impl Into<String>) -> Refusal {
    (StatusCode::BAD_REQUEST, text.into())
}

/// Why a run is refused on this station now (None: allowed). Only a station
/// whose data is simulated runs one.
pub(crate) fn refusal() -> Option<String> {
    refusal_for(
        crate::firmware_sim_mode::data_simulated(),
        crate::runtime_mode::current(),
    )
}

pub(crate) fn refusal_for(simulated: bool, mode: crate::station_mode::Mode) -> Option<String> {
    (!simulated).then(|| {
        format!(
            "Simulations run only on a testing or simulation station. This station flies real hardware ({} mode), so Run is off here: nothing simulated may mix with a real operation.",
            crate::runtime_mode::label(mode)
        )
    })
}

/// Who may start, stop, edit and delete runs: an operator or administrator
/// (send commands), as for flight plans and other operator data.
pub(crate) fn may_edit(p: &AuthPrincipal) -> bool {
    !p.anonymous && p.permissions.send_commands
}

/// The surface wind a run flies (manual weather), else the planner's weather.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct Wind {
    pub speed_mps: f64,
    pub from_deg: f64,
    pub gust_mps: Option<f64>,
}

/// What the page asks for. Every field is optional: the defaults are the
/// apogee planner's settings, the station's launch site and vehicle.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct SimRequest {
    pub name: Option<String>,
    /// `flight` (default) or `ground_test`.
    pub kind: Option<String>,
    /// One of the catalog's `motor_models` ids.
    pub motor_model: Option<String>,
    pub thrust_curve_csv: Option<String>,
    pub fill_kg: Option<f64>,
    pub target_apogee_m: Option<f64>,
    pub supercharge_psi: Option<f64>,
    pub tank_temp_c: Option<f64>,
    pub wind: Option<Wind>,
    pub launch: Option<fp::LaunchRequest>,
    /// Radio loss each way, percent (0..90).
    pub radio_loss_pct: Option<f64>,
    /// The radio is cut this long after ignition (s), for good.
    pub radio_cut_s: Option<f64>,
    pub dispersion_samples: Option<u32>,
    pub seed: Option<u64>,
    /// The preset it started from (shown with the run).
    pub preset: Option<String>,
}

impl SimRequest {
    pub(crate) fn kind(&self) -> &str {
        self.kind.as_deref().unwrap_or("flight")
    }

    pub(crate) fn validate(&self) -> Result<(), Refusal> {
        if !matches!(self.kind(), "flight" | "ground_test") {
            return Err(bad("kind must be flight or ground_test."));
        }
        if self.name.as_ref().is_some_and(|n| n.chars().count() > 80) {
            return Err(bad("The name is limited to 80 characters."));
        }
        let range = |name: &str, v: Option<f64>, lo: f64, hi: f64, unit: &str| match v {
            Some(x) if !x.is_finite() || x < lo || x > hi => {
                Err(bad(format!("{name} must be within {lo}..{hi} {unit}.")))
            }
            _ => Ok(()),
        };
        range("Radio loss", self.radio_loss_pct, 0.0, 90.0, "%")?;
        range("Radio cut", self.radio_cut_s, 0.0, 600.0, "s")?;
        if let Some(w) = &self.wind {
            range("Wind", Some(w.speed_mps), 0.0, 40.0, "m/s")?;
            range("Wind direction", Some(w.from_deg), 0.0, 360.0, "°")?;
            range("Gust", w.gust_mps, 0.0, 40.0, "m/s")?;
        }
        if self.preset.as_ref().is_some_and(|p| p.chars().count() > 80) {
            return Err(bad("The preset name is limited to 80 characters."));
        }
        self.plan_request(&crate::apogee_planner::weather::ManualWeather::default())
            .validate()
    }

    /// The flight plan this run flies (`manual`: the weather the wind goes
    /// into, the planner's manual entry).
    pub(crate) fn plan_request(
        &self,
        manual: &crate::apogee_planner::weather::ManualWeather,
    ) -> fp::Request {
        fp::Request {
            kind: Some(
                if self.kind() == "ground_test" {
                    "burn"
                } else {
                    "flight"
                }
                .into(),
            ),
            label: Some(format!(
                "{LABEL}: {}",
                self.name
                    .clone()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| "run".into())
            )),
            fill_kg: self.fill_kg,
            target_apogee_m: self.target_apogee_m,
            supercharge_psi: self.supercharge_psi,
            tank_temp_c: self.tank_temp_c,
            motor_model: self.motor_model.clone(),
            thrust_curve_csv: self.thrust_curve_csv.clone(),
            weather: self.wind.as_ref().map(|w| fp::WeatherRequest {
                source: Some("manual".into()),
                manual: Some(crate::apogee_planner::weather::ManualWeather {
                    wind_mps: w.speed_mps,
                    wind_from_deg: w.from_deg,
                    gust_mps: w.gust_mps.unwrap_or(manual.gust_mps),
                    ..manual.clone()
                }),
            }),
            launch: self.launch.clone(),
            site: None,
            dispersion: Some(fp::DispersionRequest {
                samples: Some(self.dispersion_samples.unwrap_or(50)),
                seed: Some(self.seed.unwrap_or(1)),
            }),
        }
    }

    /// One line: kind, motor, fill, wind, rail, radio.
    pub(crate) fn summary(&self, plan: &Value) -> String {
        let mut parts = vec![if self.kind() == "ground_test" {
            "Ground test".to_string()
        } else {
            "Flight".to_string()
        }];
        let made = &plan["motor_provider"];
        parts.push(if made["provider"] == crate::motor_provider::FLIGHTFORGE {
            let what: Vec<&str> = [made["motor_file"]["name"].as_str(), made["grain"].as_str()]
                .into_iter()
                .flatten()
                .collect();
            format!(
                "{} motor{}",
                made["label"].as_str().unwrap_or("FlightForge"),
                if what.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", what.join(", "))
                }
            )
        } else {
            format!(
                "{} motor",
                plan["motor_model"].as_str().unwrap_or("planner")
            )
        });
        if let Some(f) = plan["inputs"]["fill_kg"].as_f64() {
            parts.push(format!(
                "{f:.2} kg at {:.0} psi",
                plan["inputs"]["supercharge_psi"].as_f64().unwrap_or(0.0)
            ));
        }
        let w = &plan["inputs"]["weather"];
        if let (Some(s), Some(d)) = (w["wind_mps"].as_f64(), w["wind_from_deg"].as_f64()) {
            parts.push(format!("wind {s:.1} m/s from {d:.0}°"));
        }
        if self.kind() == "flight" {
            let l = &plan["inputs"]["launch"];
            parts.push(format!(
                "rail {:.1}° to {:.0}°",
                l["tilt_deg"].as_f64().unwrap_or(0.0),
                l["azimuth_deg"].as_f64().unwrap_or(0.0)
            ));
        }
        parts.push(format!(
            "{:.0} % radio loss",
            self.radio_loss_pct.unwrap_or(0.0)
        ));
        if let Some(c) = self.radio_cut_s {
            parts.push(format!("radio cut at {c:.0} s"));
        }
        parts.join(" · ")
    }
}

/// The page's choices, as the station offers them (`GET /api/sim/catalog`).
/// The station's mode now: (the refusal, the mode's label, the data's
/// provenance). Read on the request's own thread (the mode is per thread in
/// tests), then handed to [`catalog`].
pub(crate) fn gate() -> (Option<String>, &'static str, &'static str) {
    (
        refusal(),
        crate::runtime_mode::label(crate::runtime_mode::current()),
        crate::firmware_sim_mode::provenance(),
    )
}

pub(crate) fn catalog(
    state: &AppState,
    gate: (Option<String>, &'static str, &'static str),
) -> Value {
    catalog_with(state, gate, &crate::motor_provider::status())
}

/// The motor models a run can fly for the station's motor provider
/// (`offer`), with the page's default: FlightForge's model when it is the
/// provider and can burn (its motor file and grain resolve), else the
/// planner's model. Also the model the page runs (`model`, with the reason
/// once when it is the built-in model).
pub(crate) fn motor_choice(
    state: &AppState,
    offer: &crate::motor_provider::Offer,
) -> (Vec<Value>, Option<String>, Value) {
    let mut models = fp::motor_models(state, offer);
    let mut model = crate::motor_provider::simulator_model(offer);
    let provider = models
        .iter()
        .find(|m| m["id"] == fp::FLIGHTFORGE_MODEL)
        .cloned();
    let default = match provider {
        Some(m) if m["unavailable"] != true => {
            for x in &mut models {
                x["default"] = json!(x["id"] == fp::FLIGHTFORGE_MODEL);
            }
            Some(fp::FLIGHTFORGE_MODEL.to_owned())
        }
        Some(m) => {
            model["reason"] = json!(format!(
                "{} The Simulator runs the built-in model until it can.",
                m["description"]
                    .as_str()
                    .unwrap_or("FlightForge cannot burn the motor.")
            ));
            None
        }
        None => None,
    };
    (models, default, model)
}

/// [`catalog`] for the motor provider `offer`.
pub(crate) fn catalog_with(
    state: &AppState,
    gate: (Option<String>, &'static str, &'static str),
    offer: &crate::motor_provider::Offer,
) -> Value {
    let (refusal, mode, provenance) = gate;
    let settings = store::settings(&store::directory(state));
    let defaults = fp::defaults(state);
    let firmware = firmware_engine();
    let (motor_models, provider_default, model) = motor_choice(state, offer);
    // The planning targets (Simulator › Targets), when set, start each run's fill.
    let planning = crate::sim_planning::planning_targets(state);
    json!({
        "format": "gs26.sim_catalog",
        "label": LABEL,
        "run": {
            "allowed": refusal.is_none(),
            "reason": refusal,
            "station_mode": mode,
            "data_source": provenance,
            "permission": "send_commands",
        },
        "engines": [
            {"id": "flight", "label": "Flight", "engine": "flight_predictor", "available": true,
             "description": "The apogee planner's flight model: the motor model's thrust, the vehicle, the weather and the rail; drogue and main descent; a landing dispersion. The radio loss and cut thin the simulated downlink; a cut hands over to the station's loss-of-signal estimate."},
            {"id": "ground_test", "label": "Ground-test thrust", "engine": "flight_predictor + thrust stream", "available": true,
             "description": "The motor model's burn on the stand, streamed to the FC as the integrated ground test does, over the modelled radio: which thrust batches the FC fills from the predicted curve and whether it falls back to it."},
            firmware,
        ],
        "motor_models": motor_models,
        "model": model,
        "radio_loss_pct": RADIO_LOSS_CHOICES,
        "defaults": {
            "kind": "flight",
            "motor_model": provider_default.or(defaults.motor_model),
            "target_apogee_m": defaults.target_apogee_m,
            "supercharge_psi": planning.as_ref().map(|t| t.pressure_psi).or(defaults.supercharge_psi),
            "fill_kg": planning.as_ref().map(|t| t.fill_mass_kg),
            "planning_targets": planning,
            "tank_temp_c": defaults.tank_temp_c,
            "wind": defaults.weather.as_ref().and_then(|w| w.manual.as_ref()).map(|m| json!({"speed_mps": m.wind_mps, "from_deg": m.wind_from_deg, "gust_mps": m.gust_mps})),
            "launch": defaults.launch,
            "radio_loss_pct": 0.0,
            "dispersion_samples": 50,
        },
        "limits": {
            "fill_kg": [0.1, 50.0], "target_apogee_m": [30.0, 30000.0], "supercharge_psi": [0.0, 2000.0],
            "tank_temp_c": [-40.0, 35.0], "wind_mps": [0.0, 40.0], "tilt_deg": [0.0, 20.0],
            "radio_loss_pct": [0.0, 90.0], "radio_cut_s": [0.0, 600.0], "dispersion_samples": [0, fp::MAX_SAMPLES],
        },
        "presets": store::presets(&store::directory(state)),
        "settings": settings,
        "storage": store::storage(&store::directory(state)),
        "running": store::running_id(),
    })
}

/// The FirmwareSimulator engine: listed, never run from here.
fn firmware_engine() -> Value {
    let reason = if crate::firmware_sim_mode::enabled() {
        "This station is itself running the boards' firmware in FirmwareSimulator: fly it with the normal sequence (Actions) and open its recording in replay. Its radio loss and plant faults are the firmware simulation's controls.".to_string()
    } else {
        crate::firmware_sim_mode::unavailable_reason(crate::rrls::is_rrls())
            .map(|r| format!("Runs the boards' real firmware on a development machine (docs/firmware-sim.md). {r}"))
            .unwrap_or_else(|| "Runs the boards' real firmware: start the station in firmware simulation mode (Settings › Ground Station › Mode) and fly the normal sequence; it is not started from this page.".to_string())
    };
    json!({"id": "firmware_e2e", "label": "Board firmware (FirmwareSimulator)", "engine": "FirmwareSimulator",
           "available": false, "reason": reason,
           "description": "The boards' own firmware with a simulated plant and radio, end to end."})
}

#[cfg(test)]
#[path = "sim_runs/provider_tests.rs"]
mod provider_tests;
#[cfg(test)]
#[path = "sim_runs/tests.rs"]
mod tests;
