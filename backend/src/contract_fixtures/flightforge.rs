//! FlightForge from the station (docs/flightforge-worker.md, "New flight"):
//! the New flight form for an invented run whose motor is a FlightForge
//! package, on a worker without targets, and a finished flight record built
//! from an invented FlightForge result through the station's own summary.
//! Synthetic names and values only; FlightForge is never run.
use super::*;
use crate::flightforge_worker::{coupled, flight_form};

fn ff_run() -> Value {
    json!({"id": "sim-ff-1", "name": "Flight 7.50 kg", "kind": "flight", "status": "done",
           "motor_provider": {"provider": "flightforge", "motor_file": {"name": "example-motor"}},
           "plan": {"inputs": {"fill_kg": 7.5, "supercharge_psi": 650.0}},
           "request": {"tank_temp_c": 16.0}})
}

/// An invented coupled flight result, shaped as FlightForge's.
fn ff_result() -> Value {
    let t: Vec<f64> = (0..=8).map(|i| f64::from(i) * 5.0).collect();
    let up = [
        0.0, 900.0, 1800.0, 2300.0, 2000.0, 1500.0, 1000.0, 400.0, 0.0,
    ];
    json!({
        "flight": {
            "pad": {"lat": 31.758, "lon": -102.046, "altitude_m": 890.0, "source": "launch_site", "time": "2027-01-16T15:00:00Z"},
            "figures": [
                {"key": "apogee", "label": "Apogee", "value": 2300.0, "unit": "m", "low": null, "high": null},
                {"key": "max_speed", "label": "Max speed", "value": 260.0, "unit": "m/s", "low": null, "high": null},
                {"key": "landing_distance", "label": "Landing distance", "value": 640.0, "unit": "m", "low": null, "high": null}],
            "events": [{"name": "apogee", "label": "Apogee", "time_s": 15.0, "at": {"east_m": 80.0, "north_m": 40.0, "up_m": 2300.0}}],
            "phases": [{"name": "powered", "label": "Powered", "from_s": 0.0, "to_s": 4.0},
                       {"name": "coast", "label": "Coast", "from_s": 4.0, "to_s": 15.0},
                       {"name": "drogue_descent", "label": "Under drogue", "from_s": 15.0, "to_s": 40.0}],
            "track": {"time_s": t, "east_m": [0.0, 20.0, 50.0, 80.0, 200.0, 320.0, 420.0, 500.0, 520.0],
                      "north_m": [0.0, 10.0, 25.0, 40.0, 100.0, 200.0, 300.0, 360.0, 380.0], "altitude_agl_m": up},
            "landing": {"predicted": {"east_m": 520.0, "north_m": 380.0, "up_m": 0.0}, "nearest": null, "farthest": null, "ellipse": null},
            "model": {"id": "simple", "label": "Simple model", "simulated": true},
            "weather": {"wind_model": "profile", "surface_wind_m_s": 4.0, "wind_from_deg": 230.0, "temperature_c": 12.0,
                        "pressure_pa": 91000.0, "sources": {"wind": "station", "temperature": "station", "pressure": "station"}}},
        "model": "simple", "warnings": ["Example warning."], "notes": ["The wind profile was flown: 6 levels."],
        "coupled": {"passes": 3, "converged": true, "model": "simple", "last_change_m": 0.3, "tolerance_m": 0.5, "nozzle_flow": "attached",
                    "tries": [{"pass": 1, "apogee_agl_m": 2280.0, "impulse_ns": 9000.0, "peak_thrust_n": 2400.0, "max_velocity_m_s": 255.0}]},
        "impulse_ns": 9080.0, "pad_impulse_ns": 9000.0, "impulse_gain_ns": 80.0, "impulse_gain_percent": 0.9,
        "peak_thrust_n": 2420.0, "pad_peak_thrust_n": 2400.0,
        "curves": {"time_s": [0.0, 2.0, 4.0], "flight_thrust_n": [0.0, 2420.0, 0.0], "pad_thrust_n": [0.0, 2400.0, 0.0]}
    })
}

pub(super) fn flightforge(state: &Arc<AppState>, out: &mut Fixtures) {
    let off = |why: &str| Err::<(), String>(why.to_owned());
    let form = flight_form::describe(
        state,
        flight_form::Offer {
            run: ff_run(),
            can_couple: Ok(()),
            targets: off("FlightForge API 1.9 is older than 1.10, which this feature needs."),
            vary_more: off("FlightForge API 1.9 is older than 1.14, which this feature needs."),
        },
        T0,
    );
    out.add("sim/ff-new-flight-form", form);
    let basis = coupled::Basis::Coupled {
        motor: "example-motor".into(),
        inputs: json!({"oxidizer_mass_kg": 7.5, "nitrogen_to_psig": 650.0, "tank_temperature_c": 16.0}),
    };
    let mut checked = flight_form::Checked {
        coupled: true,
        goal: flight_form::Goal::Fly,
        vehicle: json!({"dry_mass_kg": 21.0, "diameter_m": 0.157, "cd_scale": 1.0, "drogue_descent_m_s": 25.0,
            "main_descent_m_s": 6.0, "main_deploy_agl_m": 300.0, "drogue_delay_s": 1.0}),
        rail: json!({"length_m": 9.1, "angle_deg": 3.0, "azimuth_deg": 230.0}),
        conditions: None,
        wind_profile: Vec::new(),
        weather: "station".into(),
        weather_label: "The station's weather now (manual)".into(),
        nozzle_flow: Some("attached".into()),
        notes: Vec::new(),
    };
    checked.conditions = Some(
        json!({"wind_m_s": {"value": 4.0, "source": "station", "time": "2027-01-16T15:00:00Z"}}),
    );
    let req = flight_form::Request {
        run_id: "sim-ff-1".into(),
        ..Default::default()
    };
    out.add(
        "sim/ff-new-flight",
        json!({"format": "gs26.flightforge_flight", "id": "ffflight-1767225600000", "label": "Flight 7.50 kg in FlightForge",
            "simulated": true, "created_ms": T0, "by": "operator", "run_id": "sim-ff-1", "run_name": "Flight 7.50 kg",
            "basis": "coupled", "basis_reason": null, "nozzle_flow": "attached",
            "request": flight_form::request_doc(&checked, &req),
            "program": {"api": "1.10", "program": "0.0.0-example", "commit": "000000000000"},
            "state": "finished", "error": null, "ended_ms": T0 + 20_000, "result": coupled::summary(&ff_result(), &basis)}),
    );
}
