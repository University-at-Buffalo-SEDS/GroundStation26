//! The motor prediction (docs/live-prediction.md, "Motor prediction"): the
//! live predictor's `motor_prediction` block. Always computed, in every
//! station mode and run kind, whenever the planner's inputs exist:
//!
//! - the predicted motor for the basis fill (the loaded fill, else the
//!   applied plan's, else the planner's fill for the target): its curves
//!   (thrust, chamber and tank pressure, mass flows, O/F, oxidiser left) with
//!   the liquid→vapour transition, the liquid and vapour burn times with the
//!   learned phase correction, its numbers and the flight it gives;
//! - the total impulse needed for the target apogee, the margin of the basis
//!   motor and the fill that would give it;
//! - the apogee's sensitivity to the fill, the N₂O temperature and the
//!   supercharge;
//! - the measured thrust (`measured`): the 1000 kg thrust cell while it is
//!   live, else derived from the rocket's trajectory and the weather, with
//!   predicted against measured;
//! - the run kind (`auto`/`flight`/`test_fire`, a simulator setting): what the
//!   UI puts first. It never changes what is computed.
//!
//! Advisory and display only, like the rest of the live predictor: it reads
//! telemetry and settings and never changes a command, an output, a fill gate
//! or a setting.
use crate::apogee_planner as planner;
use crate::apogee_planner::flight::{Config, Environment, Motor};
use crate::state::AppState;
use crate::types::{FlightState, TelemetryRow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

pub(crate) mod compute;
pub(crate) mod derived;
pub(crate) mod measured;
#[cfg(test)]
mod tests;

pub(crate) const SOURCE_LOAD_CELL: &str = "load_cell";
pub(crate) const SOURCE_DERIVED: &str = "trajectory_weather";
pub(crate) const SOURCE_NONE: &str = "none";
pub(crate) const LABEL_DERIVED: &str = "Derived from trajectory and weather";

pub(crate) const CURVE_THRUST: &str = "thrust";
pub(crate) const CURVE_CHAMBER: &str = "chamber_pressure";
pub(crate) const CURVE_TANK: &str = "tank_pressure";
pub(crate) const CURVE_OX_FLOW: &str = "ox_mass_flow";
pub(crate) const CURVE_FUEL_FLOW: &str = "fuel_mass_flow";
pub(crate) const CURVE_OF: &str = "of_ratio";
pub(crate) const CURVE_OX_LEFT: &str = "ox_remaining";

pub(crate) const STATUS_OK: &str = "ok";
pub(crate) const STATUS_UNREACHABLE_HIGH: &str = "unreachable_high";
pub(crate) const STATUS_UNREACHABLE_LOW: &str = "unreachable_low";
pub(crate) const STATUS_NO_TARGET: &str = "no_target";
pub(crate) const STATUS_NO_MOTOR: &str = "no_motor";
pub(crate) const STATUS_NO_FILL_RANGE: &str = "no_fill_range";

pub(crate) const RUN_AUTO: &str = "auto";
pub(crate) const RUN_FLIGHT: &str = "flight";
pub(crate) const RUN_TEST_FIRE: &str = "test_fire";

/// The thrust cell counts as live while its newest finite value is at most
/// this old (ms): the layout's stand-in timing (`StandIn::after_ms` default).
pub(crate) const CELL_LIVE_MS: i64 = 2_000;
/// Samples kept per channel: this long back from the channel's newest (ms),
/// and at most this many.
const BUFFER_MS: i64 = 120_000;
const BUFFER_MAX: usize = 60_000;
/// The prediction is re-run at most this often, at least this often.
const MIN_GAP_MS: i64 = 10_000;
const REFRESH_MS: i64 = 15 * 60_000;
/// The prediction stays as it was at ignition this long after it (ms).
const FREEZE_MS: i64 = 15 * 60_000;
/// A measured burn is shown this long (ms).
const MEASURED_KEEP_MS: i64 = 6 * 3_600_000;
/// A loaded fill this small is no fill (kg).
const MIN_FILL_KG: f64 = 0.2;
/// A tank pressure reading older than this is not used for the basis (ms).
const TANK_FRESH_MS: i64 = 60_000;

/// One telemetry channel: the layout's `{data_type, sender_id, index}`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Channel {
    pub data_type: String,
    pub sender_id: String,
    pub index: usize,
}

/// One channel the station reads a measurement from, with its board label.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Source {
    pub data_type: &'static str,
    pub sender: &'static str,
    pub index: usize,
    pub label: &'static str,
}

impl Source {
    fn matches(&self, row: &TelemetryRow) -> bool {
        row.data_type == self.data_type && row.sender_id == self.sender
    }
    fn channel(&self) -> Channel {
        Channel {
            data_type: self.data_type.into(),
            sender_id: self.sender.into(),
            index: self.index,
        }
    }
}

/// The 1000 kg thrust cell, in one place: the DAQ's KG1000
/// (`burn_report::merge::Channel::Kg1000`) and the HTFP live stream's KG1000
/// (`merge::HTFP_LIVE_INDEX`), which the layouts' `stand_ins` show for it.
/// The DAQ's is preferred while both are live (the stand-in rule).
pub(crate) const THRUST_CELL: [Source; 2] = [
    Source {
        data_type: "LOADCELL_WEIGHT_KG",
        sender: "DAQ",
        index: 0,
        label: "DAQ",
    },
    Source {
        data_type: "HTFP_LIVE",
        sender: "HTFP",
        index: 0,
        label: "HTFP",
    },
];
/// The fill (tank) load cell and the chamber PT, for the test-fire overlays.
pub(crate) const TANK_CELL: [Source; 2] = [
    Source {
        data_type: "LOADCELL_50_WEIGHT_KG",
        sender: "DAQ",
        index: 0,
        label: "DAQ",
    },
    Source {
        data_type: "HTFP_LIVE",
        sender: "HTFP",
        index: 1,
        label: "HTFP",
    },
];
pub(crate) const CHAMBER_PT: [Source; 2] = [
    Source {
        data_type: "COMBUSTION_CHAMBER_PRESSURE",
        sender: "DAQ",
        index: 0,
        label: "DAQ",
    },
    Source {
        data_type: "HTFP_LIVE",
        sender: "HTFP",
        index: 4,
        label: "HTFP",
    },
];
/// The rocket's accelerometer (specific force, m/s², x y z): one station
/// side list, like `live_prediction::ROCKET_GPS_TYPES`. IMU_DATA is split
/// into ACCEL_DATA by the station, so only ACCEL_DATA is read.
pub(crate) const ROCKET_ACCEL_TYPES: [&str; 1] = ["ACCEL_DATA"];
pub(crate) const ROCKET_SENDERS: [&str; 2] = ["FC", "RF"];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Basis {
    pub fill_kg: f64,
    pub fill_source: String,
    pub supercharge_psi: f64,
    pub supercharge_source: String,
    pub tank_temp_c: f64,
    pub tank_temp_source: String,
    pub target_apogee_m: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Curve {
    pub id: String,
    pub label: String,
    pub unit: String,
    /// (s from the motor's start, value).
    pub points: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Marker {
    pub t_s: f64,
    /// `ignition`, `transition`, `transition_predicted` or `burnout`.
    pub kind: String,
    pub label: String,
}

/// One number for display: a value with its unit, or a text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Scalar {
    pub id: String,
    pub label: String,
    pub value: Option<f64>,
    pub text: Option<String>,
    pub unit: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Phases {
    /// With the learned phase correction (when accepted).
    pub liquid_burn_s: f64,
    pub vapour_burn_s: f64,
    pub total_burn_s: f64,
    /// On the curves' time base (s from the motor's start).
    pub ignition_s: f64,
    pub transition_s: f64,
    pub burnout_s: f64,
    /// The physics model's own.
    pub model_liquid_burn_s: f64,
    pub model_vapour_burn_s: f64,
    pub model_transition_s: f64,
    pub learned_correction: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImpulseBudget {
    pub target_apogee_m: Option<f64>,
    pub required_ns: Option<f64>,
    /// `ok`, `unreachable_high`, `unreachable_low`, `no_target`, `no_motor`.
    pub required_status: String,
    pub available_ns: f64,
    pub sigma_ns: f64,
    pub margin_ns: Option<f64>,
    pub margin_pct: Option<f64>,
    pub fill_for_required_kg: Option<f64>,
    pub fill_for_required_status: String,
    pub apogee_at_fill_for_required_m: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sensitivity {
    pub id: String,
    pub label: String,
    /// "per kg", "per °C", "per 10 psi".
    pub per: String,
    pub step: f64,
    pub apogee_m: f64,
    pub impulse_ns: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Landing {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub drift_m: f64,
    pub drift_bearing_deg: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MotorPrediction {
    pub label: String,
    pub predicted: bool,
    pub created_ms: i64,
    pub compute_ms: u64,
    /// Held as it was at ignition (a burn is under way or just measured).
    pub frozen: bool,
    pub basis: Basis,
    /// `physics` or `impulse_scaling`.
    pub motor_model: String,
    pub impulse_correction: f64,
    pub impulse: ImpulseBudget,
    pub phases: Option<Phases>,
    pub curves: Vec<Curve>,
    pub markers: Vec<Marker>,
    pub motor: Vec<Scalar>,
    pub flight: Vec<Scalar>,
    pub landing: Option<Landing>,
    pub sensitivities: Vec<Sensitivity>,
    pub flights: u32,
    pub warnings: Vec<String>,
    /// What the model could not give, and why.
    pub unavailable: Vec<String>,
}

/// One measured burn (thrust from a load cell or derived).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeasuredBurn {
    /// `load_cell` or `trajectory_weather`.
    pub source: String,
    pub label: String,
    /// Derived: `imu` or `kinematic`.
    pub form: Option<String>,
    pub complete: bool,
    /// The thrust cell's data ended during the burn (`notes` says when,
    /// first): the impulse and the peak are lower bounds, there is no burn
    /// time, and the burn is never complete. Absent: false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub data_ended: bool,
    pub ignition_ms: Option<i64>,
    pub liftoff_ms: Option<i64>,
    pub tare_kg: Option<f64>,
    /// (s from ignition, N).
    pub curve: Vec<[f64; 2]>,
    pub total_impulse_ns: Option<f64>,
    pub impulse_band_ns: Option<[f64; 2]>,
    pub peak_thrust_n: Option<f64>,
    pub burn_time_s: Option<f64>,
    /// From ignition.
    pub transition_s: Option<f64>,
    pub liquid_burn_s: Option<f64>,
    pub vapour_burn_s: Option<f64>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComparisonRow {
    pub id: String,
    pub label: String,
    pub unit: String,
    pub predicted: Option<f64>,
    pub measured: Option<f64>,
    /// measured − predicted.
    pub error: Option<f64>,
    pub error_pct: Option<f64>,
}

#[derive(Default)]
struct Buffers {
    cell: [VecDeque<(i64, f64)>; 2],
    cell_seen_ms: [Option<i64>; 2],
    tank_cell: [VecDeque<(i64, f64)>; 2],
    chamber: [VecDeque<(i64, f64)>; 2],
    tank_psi: VecDeque<(i64, f64)>,
    accel: VecDeque<(i64, [f64; 3])>,
    vel: VecDeque<(i64, [f64; 3])>,
    alt: VecDeque<(i64, f64)>,
}

/// What the derived thrust needs from the prediction.
#[derive(Clone)]
struct DerivedCtx {
    cfg: Config,
    env: Environment,
    motor: Motor,
    liftoff_s: f64,
    ignition_s: f64,
    fill_pred_kg: f64,
}

#[derive(Default)]
struct Inner {
    prediction: Option<MotorPrediction>,
    key: Option<String>,
    computed_ms: i64,
    ctx: Option<DerivedCtx>,
    reason: Option<String>,
    buf: Buffers,
    load_cell: Option<MeasuredBurn>,
    derived: Option<MeasuredBurn>,
    fill_at_launch: Option<f64>,
}

fn rt() -> &'static Mutex<Inner> {
    static RT: OnceLock<Mutex<Inner>> = OnceLock::new();
    RT.get_or_init(|| Mutex::new(Inner::default()))
}

fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

fn push<T>(q: &mut VecDeque<(i64, T)>, t: i64, v: T) {
    q.push_back((t, v));
    while q.len() > BUFFER_MAX || q.front().is_some_and(|f| f.0 < t - BUFFER_MS) {
        q.pop_front();
    }
}

fn value(row: &TelemetryRow, i: usize) -> Option<f64> {
    row.values
        .get(i)
        .copied()
        .flatten()
        .map(f64::from)
        .filter(|v| v.is_finite())
}

/// Whether a row is one this module reads (cheap; checked before locking).
fn wanted(row: &TelemetryRow) -> bool {
    let t = row.data_type.as_str();
    THRUST_CELL
        .iter()
        .chain(&TANK_CELL)
        .chain(&CHAMBER_PT)
        .any(|s| s.data_type == t)
        || t == crate::telemetry_schema::OX_TANK_PRESSURE
        || ((ROCKET_ACCEL_TYPES.contains(&t) || t == "GPS_NAV" || t == "BAROMETER_DATA")
            && ROCKET_SENDERS.contains(&row.sender_id.as_str()))
}

/// Every received telemetry row (state::cache_recent_telemetry).
pub(crate) fn observe_row(row: &TelemetryRow) {
    if !wanted(row) {
        return;
    }
    observe_at(row, now_ms());
}

fn observe_at(row: &TelemetryRow, now: i64) {
    observe_into(&mut rt().lock().unwrap().buf, row, now);
}

fn observe_into(b: &mut Buffers, row: &TelemetryRow, now: i64) {
    let t = row.timestamp_ms;
    for (i, s) in THRUST_CELL.iter().enumerate() {
        if s.matches(row)
            && let Some(v) = value(row, s.index)
        {
            push(&mut b.cell[i], t, v);
            b.cell_seen_ms[i] = Some(now);
        }
    }
    for (i, s) in TANK_CELL.iter().enumerate() {
        if s.matches(row)
            && let Some(v) = value(row, s.index)
        {
            push(&mut b.tank_cell[i], t, v);
        }
    }
    for (i, s) in CHAMBER_PT.iter().enumerate() {
        if s.matches(row)
            && let Some(v) = value(row, s.index)
        {
            push(&mut b.chamber[i], t, v);
        }
    }
    let ty = row.data_type.as_str();
    if ty == crate::telemetry_schema::OX_TANK_PRESSURE {
        if let Some(v) = value(row, 0) {
            push(&mut b.tank_psi, t, v);
        }
    } else if ROCKET_ACCEL_TYPES.contains(&ty) {
        if let (Some(x), Some(y), Some(z)) = (value(row, 0), value(row, 1), value(row, 2)) {
            push(&mut b.accel, t, [x, y, z]);
        }
    } else if ty == "GPS_NAV" {
        // NED velocity, valid only with a known speed accuracy.
        if value(row, 8).is_some_and(|s| s >= 0.0)
            && let (Some(n), Some(e), Some(d)) = (value(row, 3), value(row, 4), value(row, 5))
        {
            push(&mut b.vel, t, [e, n, -d]);
        }
    } else if ty == "BAROMETER_DATA"
        && let Some(a) = value(row, crate::telemetry_schema::baro::ALTITUDE_M)
    {
        push(&mut b.alt, t, a);
    }
}

/// The live thrust cell: (index into [`THRUST_CELL`], age ms), the DAQ first.
fn live_cell(b: &Buffers, now: i64) -> Option<(usize, i64)> {
    (0..THRUST_CELL.len()).find_map(|i| {
        b.cell_seen_ms[i]
            .map(|s| (i, now - s))
            .filter(|(_, age)| *age <= CELL_LIVE_MS)
    })
}

pub(crate) fn cell_label(i: usize) -> String {
    format!("1000 kg thrust cell ({})", THRUST_CELL[i].label)
}

/// The run kind in effect and why (display only): the operator's choice, or
/// for `auto` a test fire while the thrust cell is live or the station is in
/// Test Fire mode, else a flight.
pub(crate) fn effective_run_kind(
    setting: &str,
    mode: crate::station_mode::Mode,
    live_cell: Option<usize>,
) -> (&'static str, String) {
    match setting {
        RUN_FLIGHT => (RUN_FLIGHT, "set to flight".into()),
        RUN_TEST_FIRE => (RUN_TEST_FIRE, "set to test fire".into()),
        _ => match live_cell {
            Some(i) => (RUN_TEST_FIRE, format!("{} live", cell_label(i))),
            None if mode == crate::station_mode::Mode::TestFire => {
                (RUN_TEST_FIRE, "station in Test Fire mode".into())
            }
            None => (RUN_FLIGHT, "no live thrust cell".into()),
        },
    }
}

fn round1(x: f64, step: f64) -> f64 {
    (x / step).round() * step
}

fn pre_launch(fs: FlightState) -> bool {
    !crate::los_predict::in_flight(fs) && !matches!(fs, FlightState::Landed | FlightState::Recovery)
}

/// A burn is under way or was just measured.
fn burning(inner: &Inner, now: i64) -> bool {
    [&inner.load_cell, &inner.derived].iter().any(|m| {
        m.as_ref()
            .and_then(|m| m.ignition_ms)
            .is_some_and(|t| now - t < FREEZE_MS)
    })
}

/// The basis and the prediction, re-run when its inputs change (blocking:
/// the live predictor's ground tick, off the runtime). `weather` is the
/// station's resolved weather; `fill_kg`/`tank_psi` the live values.
pub(crate) fn refresh(
    state: &AppState,
    prepared: &planner::Prepared,
    weather: &flight_predictor::weather::Snapshot,
    fill_kg: Option<f64>,
    tank_psi: Option<(f64, i64)>,
    now: i64,
) {
    let fs = state.local_flight_state_snapshot();
    {
        let mut inner = rt().lock().unwrap();
        // The fill loaded before the flight (the derived thrust's mass).
        if pre_launch(fs)
            && let Some(f) = fill_kg.filter(|f| *f > MIN_FILL_KG)
        {
            inner.fill_at_launch = Some(f);
        }
        if (burning(&inner, now) || crate::los_predict::in_flight(fs)) && inner.prediction.is_some()
        {
            if let Some(p) = inner.prediction.as_mut() {
                p.frozen = true;
            }
            return;
        }
    }
    let mut input = prepared.input.clone();
    input.weather = weather.clone();
    let settings = planner::settings_snapshot_of(prepared);
    let (tank_c, tank_c_source) = match settings.tank_temp_c {
        Some(t) => (t, "apogee planner setting (tank temperature)"),
        None => (
            weather.surface_temp_c,
            "surface temperature (weather): no tank temperature sensor",
        ),
    };
    input.tank_c = tank_c;
    let fresh_psi = tank_psi.filter(|p| now - p.1 <= TANK_FRESH_MS).map(|p| p.0);
    let basis = |fill: f64, fill_source: &str, psi: f64, psi_source: &str| Basis {
        fill_kg: compute::round(fill, 3),
        fill_source: fill_source.into(),
        supercharge_psi: compute::round(psi, 1),
        supercharge_source: psi_source.into(),
        tank_temp_c: compute::round(tank_c, 2),
        tank_temp_source: tank_c_source.into(),
        target_apogee_m: (input.target_m > 0.0).then_some(input.target_m),
    };
    let b = if let Some(f) = fill_kg.filter(|f| *f > MIN_FILL_KG && pre_launch(fs)) {
        match fresh_psi {
            Some(p) => basis(
                f,
                "loaded fill (the station's calibrated fill mass)",
                p,
                "tank pressure telemetry (OX_TANK_PRESSURE)",
            ),
            None => basis(
                f,
                "loaded fill (the station's calibrated fill mass)",
                input.nominal_supercharge_psi,
                "planner nominal supercharge (no fresh tank pressure)",
            ),
        }
    } else if let Some(plan) = planner::applied_plan(state) {
        basis(
            plan.solution.fill_mass_kg,
            "applied apogee plan",
            plan.solution.supercharge_psi,
            "applied apogee plan",
        )
    } else {
        // The planner's own fill for the target (cached with the key below).
        basis(
            f64::NAN,
            "planner fill for the target apogee",
            input.nominal_supercharge_psi,
            "planner nominal supercharge",
        )
    };
    let key = serde_json::to_string(&(
        round1(b.fill_kg, 0.05),
        &b.fill_source,
        round1(b.supercharge_psi, 5.0),
        round1(b.tank_temp_c, 0.1),
        b.target_apogee_m,
        &weather.provider,
        weather.fetched_ms,
        round1(weather.wind_mps, 0.5),
        round1(weather.surface_temp_c, 0.5),
        weather.surface_pressure_pa.map(|p| round1(p, 100.0)),
        weather.levels.len(),
        &prepared.vehicle_source,
        input.fit.c_ref_ns_per_kg,
        input.physics.is_some(),
        prepared.learned.as_ref().map(|l| l.0),
    ))
    .ok();
    {
        let inner = rt().lock().unwrap();
        let due = (inner.key != key && now - inner.computed_ms >= MIN_GAP_MS)
            || now - inner.computed_ms >= REFRESH_MS;
        if !due {
            return;
        }
    }
    let started = std::time::Instant::now();
    let mut b = b;
    if !b.fill_kg.is_finite() {
        let sol = planner::solver::solve(&input);
        b.fill_kg = compute::round(sol.fill_mass_kg, 3);
        b.supercharge_psi = compute::round(sol.supercharge_psi, 1);
        b.supercharge_source = "planner supercharge for the target apogee".into();
    }
    let (mut p, motor) = compute::compute(&input, &b);
    p.created_ms = now;
    p.compute_ms = started.elapsed().as_millis() as u64;
    let env = compute::environment(&input);
    // The provider's burn for the same conditions (FlightForge or the built-in model, with the motor file and
    // grain; docs/motor-provider.md), computed in its own thread so this never waits for FlightForge.
    crate::motor_provider::live::request(
        crate::motor_provider::BurnQuery {
            fill_kg: b.fill_kg,
            tank_c: b.tank_temp_c,
            supercharge_psig: b.supercharge_psi,
            ambient_pa: crate::apogee_planner::flight::atmosphere(
                env.site_msl_m,
                env.temp_offset_k,
                env.p_sl_pa,
            )
            .1,
            record_grain: None,
        },
        now,
    );
    let liftoff_s =
        crate::apogee_planner::flight::fly(&input.cfg, &env, &motor, input.dt).liftoff_s;
    let ignition_s = p
        .phases
        .as_ref()
        .map(|x| x.ignition_s)
        .or_else(|| p.markers.first().map(|m| m.t_s))
        .unwrap_or(0.0);
    let mut inner = rt().lock().unwrap();
    inner.ctx = Some(DerivedCtx {
        cfg: input.cfg.clone(),
        env,
        motor,
        liftoff_s,
        ignition_s,
        fill_pred_kg: b.fill_kg,
    });
    inner.prediction = Some(p);
    inner.key = key;
    inner.computed_ms = now;
    inner.reason = None;
}

/// In flight: the prediction stays as it was before the launch.
/// The predicted motor and the vehicle the integrated ground test's thrust
/// source uploads to the FC (igt::thrust_stream), when a prediction exists.
pub(crate) fn thrust_upload_basis() -> Option<(Motor, Config)> {
    let inner = rt().lock().unwrap();
    inner.ctx.as_ref().map(|c| (c.motor.clone(), c.cfg.clone()))
}

/// The basis of the newest prediction (the loaded fill, the tank pressure and
/// the N2O temperature, each with its source), for the live FlightForge flight.
pub(crate) fn current_basis() -> Option<Basis> {
    rt().lock()
        .unwrap()
        .prediction
        .as_ref()
        .map(|p| p.basis.clone())
}

pub(crate) fn mark_frozen() {
    if let Some(p) = rt().lock().unwrap().prediction.as_mut() {
        p.frozen = true;
    }
}

/// The planner's motor cannot fly (the motor model's data files are missing):
/// the block says why. A prediction of a motor selected before goes, unless a
/// burn is being compared with it.
pub(crate) fn unavailable(reason: &str) {
    let mut inner = rt().lock().unwrap();
    if inner.prediction.is_some() && burning(&inner, now_ms()) {
        return;
    }
    inner.prediction = None;
    inner.ctx = None;
    inner.key = None;
    inner.computed_ms = 0;
    inner.reason = Some(reason.into());
}

/// Why there is no prediction, while there is none.
pub(crate) fn unavailable_reason() -> Option<String> {
    let inner = rt().lock().unwrap();
    inner.reason.clone().filter(|_| inner.prediction.is_none())
}

/// The measured burns from the buffered samples (blocking; every second).
pub(crate) fn measured_tick() {
    measured_tick_at(now_ms());
}

fn measured_tick_at(now: i64) {
    // Copy the samples under the lock and measure without it: every
    // telemetry row takes this lock (observe_row), so the burn analysis must
    // never hold it.
    let snap = snapshot(&rt().lock().unwrap(), now);
    let (load_cell, derived) = analyse(&snap, now);
    apply(&mut rt().lock().unwrap(), load_cell, derived, now);
}

/// The samples and model one measurement reads, copied out of the buffers.
struct Snapshot {
    cell: Option<(usize, Vec<(i64, f64)>)>,
    tank: Vec<(i64, f64)>,
    accel: Vec<(i64, [f64; 3])>,
    vel: Vec<(i64, [f64; 3])>,
    alt: Vec<(i64, f64)>,
    ctx: Option<DerivedCtx>,
    fill_loaded_kg: Option<f64>,
}

fn snapshot(inner: &Inner, now: i64) -> Snapshot {
    let b = &inner.buf;
    // The live cell's buffer, else the newest one with data.
    let cell = live_cell(b, now).map(|c| c.0).or_else(|| {
        (0..THRUST_CELL.len())
            .filter(|i| !b.cell[*i].is_empty())
            .max_by_key(|i| b.cell[*i].back().map(|x| x.0))
    });
    let ctx = inner.ctx.clone();
    let rocket = ctx.is_some();
    Snapshot {
        cell: cell.map(|i| (i, b.cell[i].iter().copied().collect())),
        tank: b.tank_psi.iter().copied().collect(),
        accel: if rocket {
            b.accel.iter().copied().collect()
        } else {
            Vec::new()
        },
        vel: if rocket {
            b.vel.iter().copied().collect()
        } else {
            Vec::new()
        },
        alt: if rocket {
            b.alt.iter().copied().collect()
        } else {
            Vec::new()
        },
        ctx,
        fill_loaded_kg: inner.fill_at_launch,
    }
}

fn analyse(s: &Snapshot, now: i64) -> (Option<MeasuredBurn>, Option<MeasuredBurn>) {
    let load_cell = s.cell.as_ref().and_then(|(i, samples)| {
        measured::load_cell_burn(
            samples,
            &s.tank,
            &format!("Measured: {}", cell_label(*i)),
            now,
        )
    });
    let derived = s.ctx.as_ref().and_then(|ctx| {
        derived::derived_burn(
            &derived::RocketData {
                accel: &s.accel,
                vel: &s.vel,
                alt: &s.alt,
                tank: &s.tank,
            },
            &derived::Model {
                cfg: &ctx.cfg,
                env: &ctx.env,
                motor: &ctx.motor,
                liftoff_s: ctx.liftoff_s,
                ignition_s: ctx.ignition_s,
                fill_pred_kg: ctx.fill_pred_kg,
                fill_loaded_kg: s.fill_loaded_kg.unwrap_or(ctx.fill_pred_kg),
            },
        )
    });
    (load_cell, derived)
}

fn apply(
    inner: &mut Inner,
    load_cell: Option<MeasuredBurn>,
    derived: Option<MeasuredBurn>,
    now: i64,
) {
    if load_cell.is_some() {
        inner.load_cell = load_cell;
    }
    if derived.is_some() {
        inner.derived = derived;
    }
    for m in [&mut inner.load_cell, &mut inner.derived] {
        if m.as_ref()
            .and_then(|x| x.ignition_ms)
            .is_some_and(|t| now - t > MEASURED_KEEP_MS)
        {
            *m = None;
        }
    }
}

/// One measurement on locked state (the tests' entry point).
#[cfg(test)]
fn measure(inner: &mut Inner, now: i64) {
    let snap = snapshot(inner, now);
    let (load_cell, derived) = analyse(&snap, now);
    apply(inner, load_cell, derived, now);
}

/// The active measured source: the live thrust cell, else the derived
/// thrust, else a load-cell burn measured earlier.
fn active<'a>(
    live: bool,
    load_cell: Option<&'a MeasuredBurn>,
    derived: Option<&'a MeasuredBurn>,
) -> Option<&'a MeasuredBurn> {
    if live {
        load_cell
    } else {
        derived.or(load_cell)
    }
}

/// A predicted curve relative to the predicted ignition, scaled.
fn predicted_rel(p: &MotorPrediction, id: &str, f: &dyn Fn(f64) -> f64) -> Vec<[f64; 2]> {
    let ign = p.phases.as_ref().map(|x| x.ignition_s).unwrap_or(0.0);
    p.curves
        .iter()
        .find(|c| c.id == id)
        .map(|c| {
            c.points
                .iter()
                .map(|q| [compute::round(q[0] - ign, 3), compute::round(f(q[1]), 2)])
                .collect()
        })
        .unwrap_or_default()
}

fn overlays(
    p: &MotorPrediction,
    b: &Buffers,
    measured: Option<&MeasuredBurn>,
    cell: Option<usize>,
) -> Value {
    let ign = measured
        .filter(|m| m.source == SOURCE_LOAD_CELL)
        .and_then(|m| m.ignition_ms);
    let end = measured
        .and_then(|m| m.curve.last().map(|q| q[0]))
        .unwrap_or(0.0);
    let pick = |bufs: &[VecDeque<(i64, f64)>; 2], relative: bool| -> Vec<[f64; 2]> {
        let i = cell.unwrap_or(0);
        match ign {
            Some(t) => {
                let s: Vec<(i64, f64)> = bufs[i].iter().copied().collect();
                measured::series_from(&s, t, end, relative)
            }
            None => Vec::new(),
        }
    };
    let ox0 = p
        .curves
        .iter()
        .find(|c| c.id == CURVE_OX_LEFT)
        .and_then(|c| c.points.first().map(|q| q[1]));
    let transition = p.phases.as_ref().map(|x| x.transition_s - x.ignition_s);
    let measured_thrust: Vec<[f64; 2]> = measured
        .filter(|m| m.source == SOURCE_LOAD_CELL)
        .map(|m| {
            m.curve
                .iter()
                .map(|q| [q[0], compute::round(q[1] / measured::G0, 2)])
                .collect()
        })
        .unwrap_or_default();
    let mut out = vec![json!({
        "id": "thrust", "label": "Thrust (load cell, kg)", "unit": "kg",
        "channel": THRUST_CELL[0].channel(), "relative": false,
        "predicted": predicted_rel(p, CURVE_THRUST, &|x| x / measured::G0),
        "measured": measured_thrust, "transition_s": transition,
        "measured_label": measured.filter(|m| m.source == SOURCE_LOAD_CELL).map(|m| m.label.clone()),
    })];
    if let Some(ox0) = ox0 {
        out.push(json!({
            "id": "tank_weight", "label": "Tank weight change (fill load cell, kg)", "unit": "kg",
            "channel": TANK_CELL[0].channel(), "relative": true,
            "predicted": predicted_rel(p, CURVE_OX_LEFT, &|x| x - ox0),
            "measured": pick(&b.tank_cell, true), "transition_s": transition,
            "measured_label": format!("Measured: fill load cell ({})", TANK_CELL[cell.unwrap_or(0)].label),
            "note": "On the stand the fill cell also unloads as the thrust lifts the rocket.",
        }));
    }
    if p.curves.iter().any(|c| c.id == CURVE_CHAMBER) {
        out.push(json!({
            "id": "chamber_pressure", "label": "Chamber pressure", "unit": "psig",
            "channel": CHAMBER_PT[0].channel(), "relative": false,
            "predicted": predicted_rel(p, CURVE_CHAMBER, &|x| x),
            "measured": pick(&b.chamber, false), "transition_s": transition,
            "measured_label": format!("Measured: chamber PT ({})", CHAMBER_PT[cell.unwrap_or(0)].label),
        }));
    }
    Value::Array(out)
}

/// The compact numbers (the Actions tab's pre-fire line, the watch).
pub(crate) fn summary_of(p: &MotorPrediction) -> Value {
    json!({
        "required_impulse_ns": p.impulse.required_ns,
        "available_impulse_ns": p.impulse.available_ns,
        "margin_ns": p.impulse.margin_ns,
        "margin_pct": p.impulse.margin_pct,
        "liquid_burn_s": p.phases.as_ref().map(|x| x.liquid_burn_s),
        "vapour_burn_s": p.phases.as_ref().map(|x| x.vapour_burn_s),
        "label": "Prediction (model estimate)",
    })
}

/// The run kind setting (the simulator settings' `run_kind`).
fn run_setting(state: &AppState) -> String {
    crate::sim_weather::run_kind_setting(state)
}

/// The published block (`/api/live_prediction`'s `motor_prediction`).
pub(crate) fn view(state: &AppState) -> Value {
    view_at(
        &run_setting(state),
        crate::station_mode::local_mode(),
        now_ms(),
    )
}

fn view_at(setting: &str, mode: crate::station_mode::Mode, now: i64) -> Value {
    let inner = rt().lock().unwrap();
    block(&inner, setting, mode, now)
}

fn block(inner: &Inner, setting: &str, mode: crate::station_mode::Mode, now: i64) -> Value {
    let live = live_cell(&inner.buf, now);
    let (effective, reason) = effective_run_kind(setting, mode, live.map(|c| c.0));
    let test_fire = effective == RUN_TEST_FIRE;
    let lc = inner.load_cell.as_ref();
    let dv = inner.derived.as_ref();
    let act = active(live.is_some(), lc, dv);
    let source = act.map(|m| m.source.as_str()).unwrap_or(SOURCE_NONE);
    // The label is what every view shows, so it carries the ended data too.
    let label = act
        .map(|m| match m.data_ended {
            true => format!("{}: data ended during the burn", m.label),
            false => m.label.clone(),
        })
        .unwrap_or_else(|| "No measured thrust yet".into());
    let p = inner.prediction.as_ref();
    let comparison = match (p, act) {
        (Some(p), Some(m)) => measured::comparison(p, m),
        _ => Vec::new(),
    };
    let cell_index = live.map(|c| c.0).or_else(|| {
        lc.and_then(|m| {
            THRUST_CELL
                .iter()
                .position(|s| m.label.contains(&format!("({})", s.label)))
        })
    });
    json!({
        "available": p.is_some(),
        "reason": inner.reason,
        "prediction": p,
        "summary": p.map(summary_of),
        "run_kind": {
            "setting": setting, "effective": effective, "reason": reason,
            "setting_id": crate::sim_weather::RUN_KIND,
            "flight_heading": if test_fire { "Apogee if flown" } else { "Flight" },
            "emphasis": if test_fire { "motor" } else { "flight" },
            "thrust_cell": {
                "live": live.is_some(),
                "source": live.map(|c| THRUST_CELL[c.0].label),
                "label": live.map(|c| cell_label(c.0)),
                "age_ms": live.map(|c| c.1),
                "channel": THRUST_CELL[0].channel(),
            },
        },
        "measured": {
            "measured_thrust_source": source,
            "label": label,
            "load_cell": lc,
            "trajectory_weather": dv,
            "comparison": comparison,
        },
        "overlays": p.map(|p| overlays(p, &inner.buf, act, cell_index)).unwrap_or(Value::Array(Vec::new())),
        // The motor provider's burn for the basis conditions and the setup it uses (docs/motor-provider.md).
        "provider_burn": crate::motor_provider::live::latest(),
        "motor_setup": crate::motor_provider::last_status().map(|o| {
            crate::motor_provider::setup_for(&o, &crate::motor_provider::settings::chosen(), None)
        }),
    })
}

/// The watch's numbers: required impulse and margin, liquid and vapour burn.
pub(crate) fn watch_summary() -> Option<Value> {
    rt().lock().unwrap().prediction.as_ref().map(summary_of)
}

/// Contract fixtures: a block from fixed inputs (the reference vehicle and
/// motor, calm weather) with a measured load-cell burn and run kind auto.
/// Needs the motor data files.
#[cfg(test)]
pub(crate) fn contract_example(t0: i64) -> Value {
    let (inner, _) = tests::example_inner(t0);
    block(&inner, RUN_AUTO, crate::station_mode::Mode::Normal, t0)
}
