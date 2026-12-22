//! The simulator's weather sources (docs/live-prediction.md, "Weather
//! sources"): which sources the live predictor may use, the fill-system
//! barometer channel, the manual weather entry, and the weather provider's
//! automatic refresh. The precedence itself is the flight predictor's
//! (`flight_predictor::sources::resolve`); this module collects the inputs.
//!
//! Settings › Ground Station › Weather renders the settings as one generic
//! list (`GET /api/simulator/settings`), like the station parameters, with
//! booleans, selects and numbers. Editing needs `simulator_settings` (or
//! command permission, which implies it) and grants nothing else.
//!
//! Advisory only: these inputs feed predictions and nothing else. No fill,
//! vent, dump, abort, sequence or Launch decision reads them, and a failed or
//! slow fetch never touches telemetry or a command path.
use crate::apogee_planner as planner;
use crate::auth::AuthPrincipal;
use crate::state::AppState;
use flight_predictor::sources::{
    self, Enabled, GroundBaro, ManualEntry, RocketPressure, SourceInputs, SurfaceObs,
};
use flight_predictor::winds::WindLayer;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) mod provider;
mod routes;
#[cfg(test)]
mod tests;
pub(crate) use routes::routes;

pub const PATH: &str = "/api/simulator/settings";
pub const MANUAL_PATH: &str = "/api/simulator/manual_weather";
const DIR: &str = "sim_weather";
const SETTINGS_FILE: &str = "settings.json";
const FILE_VERSION: u32 = 1;
pub const SECTION: &str = "weather";

pub const SOURCE_SYSTEM: &str = "source_system";
pub const SOURCE_PROVIDER: &str = "source_weather_provider";
pub const SOURCE_MANUAL: &str = "source_manual";
pub const SURFACE_REFRESH_MIN: &str = "provider_surface_refresh_min";
pub const ALOFT_MAX_AGE_MIN: &str = "provider_aloft_max_age_min";
pub const BARO_P_TYPE: &str = "ground_baro_pressure_type";
pub const BARO_P_INDEX: &str = "ground_baro_pressure_index";
pub const BARO_P_UNIT: &str = "ground_baro_pressure_unit";
pub const BARO_T_TYPE: &str = "ground_baro_temperature_type";
pub const BARO_T_INDEX: &str = "ground_baro_temperature_index";
pub const BARO_MAX_AGE_S: &str = "ground_baro_max_age_s";
/// What the Simulator puts first (`motor_prediction`): display only.
pub const RUN_KIND: &str = "run_kind";
/// The live FlightForge flight (flightforge_worker::live): advisory only.
pub const LIVE_FLIGHTFORGE: &str = "live_flightforge";

const SOURCES_GROUP: &str = "Weather sources";
const PROVIDER_GROUP: &str = "Weather provider refresh";
const BARO_GROUP: &str = "Fill-system barometer (upcoming hardware)";
const RUN_GROUP: &str = "Simulator run";

/// The value types of a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Bool,
    Integer,
    Select,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DefaultValue {
    Bool(bool),
    Number(f64),
    Text(&'static str),
    /// The apogee planner's "online weather" setting (until set here).
    PlannerOnlineWeather,
}

/// One setting's definition.
#[derive(Clone, Copy, Debug)]
pub struct Definition {
    pub id: &'static str,
    pub label: &'static str,
    pub group: &'static str,
    pub kind: Kind,
    pub unit: &'static str,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub default: DefaultValue,
    pub help: &'static str,
}

const fn toggle(
    id: &'static str,
    label: &'static str,
    default: DefaultValue,
    help: &'static str,
) -> Definition {
    Definition {
        id,
        label,
        group: SOURCES_GROUP,
        kind: Kind::Bool,
        unit: "",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default,
        help,
    }
}

/// Every setting, in display order.
pub const DEFINITIONS: &[Definition] = &[
    toggle(
        SOURCE_SYSTEM,
        "Station-collected weather",
        DefaultValue::Bool(true),
        "Weather the station measures itself: the fill system's ground barometer (surface pressure and temperature, when its channel is configured below), the rocket's barometer when it passes the gate (subsonic, not burning, away from a deployment, agreeing with GPS altitude) and the winds estimated from the rocket's GPS track (mostly under the parachute). Off: none of these is used.",
    ),
    toggle(
        SOURCE_PROVIDER,
        "Weather provider (internet)",
        DefaultValue::PlannerOnlineWeather,
        "The internet forecast and current observation (Open-Meteo): the surface every few minutes, the winds aloft once per new model run. Requests carry only the launch site rounded to 0.01°, its altitude and a generic client name. Off: the station stops fetching (the apogee planner's Fetch too) and the cached copy is not used. Until set here it follows the apogee planner's online weather setting.",
    ),
    toggle(
        SOURCE_MANUAL,
        "Manual weather entry",
        DefaultValue::Bool(true),
        "The manual entry (surface values and a winds-aloft table) for offline sites. It wins over the provider only when it was entered after the provider's newest fetch.",
    ),
    Definition {
        id: SURFACE_REFRESH_MIN,
        label: "Surface refresh interval",
        group: PROVIDER_GROUP,
        kind: Kind::Integer,
        unit: "min",
        min: 2.0,
        max: 60.0,
        step: 1.0,
        default: DefaultValue::Number(5.0),
        help: "How often the provider's current surface conditions are fetched while the provider source is on. A failed fetch backs off (doubling, at most 30 min) and the last good copy stays in use.",
    },
    Definition {
        id: ALOFT_MAX_AGE_MIN,
        label: "Winds-aloft refresh at the latest",
        group: PROVIDER_GROUP,
        kind: Kind::Integer,
        unit: "min",
        min: 30.0,
        max: 360.0,
        step: 5.0,
        default: DefaultValue::Number(60.0),
        help: "The winds aloft are fetched when the provider publishes a new model run (its update metadata), and at the latest when the cached forecast is this old.",
    },
    Definition {
        id: BARO_P_TYPE,
        label: "Pressure telemetry type",
        group: BARO_GROUP,
        kind: Kind::Select,
        unit: "",
        min: 0.0,
        max: 0.0,
        step: 0.0,
        default: DefaultValue::Text(""),
        help: "The telemetry type that carries the fill system's ground barometer pressure. For the upcoming fill-system barometer (new hardware). Not configured: no ground barometer is used and the surface comes from the provider's observation or the manual entry.",
    },
    Definition {
        id: BARO_P_INDEX,
        label: "Pressure value index",
        group: BARO_GROUP,
        kind: Kind::Integer,
        unit: "",
        min: 0.0,
        max: 31.0,
        step: 1.0,
        default: DefaultValue::Number(0.0),
        help: "Which value of that telemetry type is the pressure (0 is the first).",
    },
    Definition {
        id: BARO_P_UNIT,
        label: "Pressure unit",
        group: BARO_GROUP,
        kind: Kind::Select,
        unit: "",
        min: 0.0,
        max: 0.0,
        step: 0.0,
        default: DefaultValue::Text("pa"),
        help: "The unit the pressure value is sent in.",
    },
    Definition {
        id: BARO_T_TYPE,
        label: "Temperature telemetry type",
        group: BARO_GROUP,
        kind: Kind::Select,
        unit: "",
        min: 0.0,
        max: 0.0,
        step: 0.0,
        default: DefaultValue::Text(""),
        help: "The telemetry type that carries the ground barometer's air temperature (°C). Not configured: the surface temperature comes from the other sources.",
    },
    Definition {
        id: BARO_T_INDEX,
        label: "Temperature value index",
        group: BARO_GROUP,
        kind: Kind::Integer,
        unit: "",
        min: 0.0,
        max: 31.0,
        step: 1.0,
        default: DefaultValue::Number(0.0),
        help: "Which value of that telemetry type is the temperature (0 is the first).",
    },
    Definition {
        id: BARO_MAX_AGE_S,
        label: "Fresh for",
        group: BARO_GROUP,
        kind: Kind::Integer,
        unit: "s",
        min: 5.0,
        max: 600.0,
        step: 5.0,
        default: DefaultValue::Number(120.0),
        help: "The ground barometer's values count while they are at most this old.",
    },
    Definition {
        id: RUN_KIND,
        label: "Run kind",
        group: RUN_GROUP,
        kind: Kind::Select,
        unit: "",
        min: 0.0,
        max: 0.0,
        step: 0.0,
        default: DefaultValue::Text(crate::motor_prediction::RUN_AUTO),
        help: "What the Simulator, Mission Live and the Actions tab put first. Automatic: a test fire while the 1000 kg thrust cell sends live values (the DAQ's, or the HTFP's standing in for it) or the station is in Test Fire mode, otherwise a flight. A test fire leads with the motor and overlays the prediction on the live thrust, fill and chamber channels, and labels the flight numbers \"apogee if flown\". Display only: every motor and flight output is computed in every mode and run kind, and nothing else changes.",
    },
    Definition {
        id: LIVE_FLIGHTFORGE,
        label: "Live FlightForge flight",
        group: RUN_GROUP,
        kind: Kind::Bool,
        unit: "",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default: DefaultValue::Bool(false),
        help: "FlightForge flies the rocket again whenever what the station measures moves (newest values, one flight at a time, no queue). On the pad (Startup, Idle, the fill, Armed): the motor burnt in flight for the measured fill, tank pressure and N2O temperature with the launch-site weather; its burn then gives the live in-flight prediction its motor. In flight and after landing: flown again with the measured thrust, burnout and winds, beside the built-in prediction. Paused during Launch and after an abort. FlightForge runs at the lowest priority on one processor core, so the station always comes first. Advisory only: nothing it computes changes a fill target, a setting or a command. Off: FlightForge computes nothing during the fill or the flight.",
    },
];

pub fn definition(id: &str) -> Option<&'static Definition> {
    DEFINITIONS.iter().find(|d| d.id == id)
}

/// Pressure units: (value, label, Pa per unit).
pub const PRESSURE_UNITS: [(&str, &str, f64); 4] = [
    ("pa", "Pa", 1.0),
    ("hpa", "hPa (mbar)", 100.0),
    ("kpa", "kPa", 1000.0),
    ("psi", "psi (absolute)", 6894.757),
];

/// One select option as served; `disabled_reason` set when it may not be picked.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Opt {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
}

/// The telemetry types with numeric values (the schema's float types).
fn telemetry_types() -> &'static [String] {
    static TYPES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    TYPES.get_or_init(|| {
        let schema: Value = serde_json::from_str(include_str!("../config/telemetry_config.json"))
            .unwrap_or_default();
        schema["types"]
            .as_array()
            .map(|types| {
                types
                    .iter()
                    .filter(|t| {
                        matches!(
                            t["element"]["data_type"].as_str(),
                            Some("Float32" | "Float64")
                        ) && t["endpoints"]
                            .as_array()
                            .is_some_and(|e| e.iter().any(|x| x == "GROUND_STATION"))
                    })
                    .filter_map(|t| t["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn options(d: &Definition) -> Vec<Opt> {
    let opt = |value: &str, label: &str| Opt {
        value: value.into(),
        label: label.into(),
        disabled_reason: None,
    };
    match d.id {
        BARO_P_TYPE | BARO_T_TYPE => std::iter::once(opt("", "Not configured"))
            .chain(telemetry_types().iter().map(|t| {
                let mut o = opt(t, t);
                if t == "BAROMETER_DATA" {
                    o.disabled_reason = Some(
                        "the rocket's barometer, not the fill system's (used under Station-collected weather, gated)"
                            .into(),
                    );
                }
                o
            }))
            .collect(),
        BARO_P_UNIT => PRESSURE_UNITS.iter().map(|u| opt(u.0, u.1)).collect(),
        RUN_KIND => vec![
            opt("auto", "Automatic (test fire while the thrust cell is live)"),
            opt("flight", "Flight"),
            opt("test_fire", "Test fire"),
        ],
        _ => Vec::new(),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Saved {
    pub value: Value,
    pub updated_at_ms: i64,
    pub updated_by: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub(crate) struct File {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub values: BTreeMap<String, Saved>,
    #[serde(default)]
    pub manual: Option<ManualEntry>,
}

#[derive(Default)]
pub(crate) struct Inner {
    pub file: File,
    pub dir: Option<PathBuf>,
    pub provider: provider::Cache,
}

/// Per station (crate::igt::Tracker).
#[derive(Default)]
pub struct Runtime {
    pub(crate) inner: Mutex<Inner>,
}

fn rt(state: &AppState) -> &Runtime {
    &state.igt.sim_weather
}

pub(crate) fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

/// Checks a value against its definition; returns it normalised.
pub(crate) fn validate(d: &Definition, value: &Value) -> Result<Value, String> {
    match d.kind {
        Kind::Bool => value
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| format!("{} must be on or off.", d.label)),
        Kind::Integer => {
            let x = value
                .as_f64()
                .filter(|x| x.is_finite())
                .ok_or_else(|| format!("{} must be a number.", d.label))?;
            if x.fract() != 0.0 {
                return Err(format!("{} must be a whole number.", d.label));
            }
            if x < d.min || x > d.max {
                let unit = if d.unit.is_empty() {
                    String::new()
                } else {
                    format!(" {}", d.unit)
                };
                return Err(format!(
                    "{} must be between {} and {}{unit}.",
                    d.label, d.min, d.max
                ));
            }
            Ok(json!(x))
        }
        Kind::Select => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("{} must be one of its options.", d.label))?;
            match options(d).into_iter().find(|o| o.value == s) {
                Some(Opt {
                    disabled_reason: Some(why),
                    ..
                }) => Err(format!("{}: {s} can't be chosen ({why}).", d.label)),
                Some(_) => Ok(Value::String(s.into())),
                None => Err(format!("{}: {s} is not one of its options.", d.label)),
            }
        }
    }
}

fn default_value(state: &AppState, d: &Definition) -> Value {
    match d.default {
        DefaultValue::Bool(b) => Value::Bool(b),
        DefaultValue::Number(x) => json!(x),
        DefaultValue::Text(t) => Value::String(t.into()),
        DefaultValue::PlannerOnlineWeather => Value::Bool(planner::online_weather_enabled(state)),
    }
}

fn value_of(state: &AppState, file: &File, id: &str) -> Value {
    let Some(d) = definition(id) else {
        return Value::Null;
    };
    file.values
        .get(id)
        .map(|s| s.value.clone())
        .unwrap_or_else(|| default_value(state, d))
}

/// The fill-system barometer channel mapping (None: not configured).
#[derive(Clone, Debug, PartialEq)]
pub struct BaroMapping {
    pub pressure: Option<(String, usize, f64)>,
    pub temperature: Option<(String, usize)>,
    pub max_age_s: f64,
}

/// The settings in effect.
#[derive(Clone, Debug, PartialEq)]
pub struct Effective {
    pub enabled: Enabled,
    pub surface_refresh_ms: i64,
    pub aloft_max_age_ms: i64,
    pub baro: Option<BaroMapping>,
}

pub(crate) fn effective_of(state: &AppState, file: &File) -> Effective {
    let b = |id| value_of(state, file, id).as_bool().unwrap_or(false);
    let n = |id| value_of(state, file, id).as_f64().unwrap_or(0.0);
    let s = |id| value_of(state, file, id).as_str().unwrap_or("").to_string();
    let p_type = s(BARO_P_TYPE);
    let t_type = s(BARO_T_TYPE);
    let unit = s(BARO_P_UNIT);
    let scale = PRESSURE_UNITS
        .iter()
        .find(|u| u.0 == unit)
        .map(|u| u.2)
        .unwrap_or(1.0);
    let pressure = (!p_type.is_empty()).then(|| (p_type, n(BARO_P_INDEX) as usize, scale));
    let temperature = (!t_type.is_empty()).then(|| (t_type, n(BARO_T_INDEX) as usize));
    Effective {
        enabled: Enabled {
            system: b(SOURCE_SYSTEM),
            weather_provider: b(SOURCE_PROVIDER),
            manual: b(SOURCE_MANUAL),
        },
        surface_refresh_ms: (n(SURFACE_REFRESH_MIN) * 60_000.0) as i64,
        aloft_max_age_ms: (n(ALOFT_MAX_AGE_MIN) * 60_000.0) as i64,
        baro: (pressure.is_some() || temperature.is_some()).then(|| BaroMapping {
            pressure,
            temperature,
            max_age_s: n(BARO_MAX_AGE_S),
        }),
    }
}

/// The settings in effect now.
pub(crate) fn effective(state: &AppState) -> Effective {
    let file = rt(state).inner.lock().unwrap().file.clone();
    effective_of(state, &file)
}

/// The run kind setting (`auto`, `flight` or `test_fire`).
pub(crate) fn run_kind_setting(state: &AppState) -> String {
    let file = rt(state).inner.lock().unwrap().file.clone();
    value_of(state, &file, RUN_KIND)
        .as_str()
        .unwrap_or(crate::motor_prediction::RUN_AUTO)
        .to_string()
}

/// Whether the live FlightForge flight is on (off by default).
pub(crate) fn live_flightforge(state: &AppState) -> bool {
    let file = rt(state).inner.lock().unwrap().file.clone();
    value_of(state, &file, LIVE_FLIGHTFORGE)
        .as_bool()
        .unwrap_or(false)
}

/// Whether the weather provider may be asked (the apogee planner's fetches
/// and the automatic refresh): its source is on.
pub(crate) fn provider_enabled(state: &AppState) -> bool {
    effective(state).enabled.weather_provider
}

/// Reads the saved settings and the provider's last good copy (startup).
pub(crate) fn load(state: &AppState, dir: PathBuf) {
    let folder = dir.join(DIR);
    let mut file: File = std::fs::read(folder.join(SETTINGS_FILE))
        .ok()
        .and_then(|b| {
            serde_json::from_slice(&b)
                .map_err(|e| log::warn!("Ignoring unreadable simulator weather settings: {e}"))
                .ok()
        })
        .unwrap_or_default();
    file.version = FILE_VERSION;
    file.values.retain(|id, saved| match definition(id) {
        Some(d) => validate(d, &saved.value)
            .map_err(|e| log::warn!("Ignoring the saved simulator setting {id}: {e}"))
            .is_ok(),
        None => false,
    });
    if let Some(m) = &file.manual
        && let Err(e) = m.validate()
    {
        log::warn!("Ignoring the saved manual weather entry: {e}");
        file.manual = None;
    }
    let cache = provider::Cache::load(&folder);
    let mut inner = rt(state).inner.lock().unwrap();
    inner.file = file;
    inner.provider = cache;
    inner.dir = Some(dir.clone());
    drop(inner);
    // The launch plan's weather lives beside these settings.
    crate::launch_weather::load(state, dir);
}

/// The newest model run the provider announced (ms), when known.
pub(crate) fn model_run_init_ms(state: &AppState) -> Option<i64> {
    rt(state).inner.lock().unwrap().provider.model_run_init_ms
}

pub(crate) fn write_json<T: Serialize>(dir: &Path, name: &str, value: &T) -> std::io::Result<()> {
    use std::io::Write;
    let folder = dir.join(DIR);
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(name);
    let tmp = path.with_extension("pending");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(value).unwrap_or_default())?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

fn may_edit(p: &AuthPrincipal) -> bool {
    crate::settings_access::Need::SimulatorSettings.holds(p)
}

/// One setting as served (the station parameters' shape plus `options` and
/// typed values).
#[derive(Debug, Serialize)]
pub struct SettingView {
    pub id: &'static str,
    pub label: &'static str,
    pub section: &'static str,
    pub group: &'static str,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub unit: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<Opt>,
    pub default: Value,
    pub value: Value,
    pub configured: bool,
    pub help: &'static str,
    pub edit_permission: &'static str,
    pub editable: bool,
    pub updated_at_ms: Option<i64>,
    pub updated_by: Option<String>,
}

/// `GET /api/simulator/settings`.
pub(crate) fn view(state: &AppState, principal: Option<&AuthPrincipal>) -> Value {
    let (file, cache) = {
        let inner = rt(state).inner.lock().unwrap();
        (inner.file.clone(), inner.provider.clone())
    };
    let editable = principal.is_some_and(may_edit);
    let settings: Vec<SettingView> = DEFINITIONS
        .iter()
        .map(|d| {
            let saved = file.values.get(d.id);
            let numeric = d.kind == Kind::Integer;
            SettingView {
                id: d.id,
                label: d.label,
                section: SECTION,
                group: d.group,
                kind: d.kind,
                unit: d.unit,
                min: numeric.then_some(d.min),
                max: numeric.then_some(d.max),
                step: numeric.then_some(d.step),
                options: options(d),
                default: default_value(state, d),
                value: value_of(state, &file, d.id),
                configured: saved.is_some(),
                help: d.help,
                edit_permission: "simulator_settings",
                editable,
                updated_at_ms: saved.map(|s| s.updated_at_ms),
                updated_by: saved.map(|s| s.updated_by.clone()),
            }
        })
        .collect();
    let eff = effective_of(state, &file);
    json!({
        "version": FILE_VERSION,
        "revision": file.revision,
        "section": SECTION,
        "settings": settings,
        "manual": file.manual,
        "manual_limits": {
            "max_levels": sources::MAX_MANUAL_LEVELS,
            "wind_mps": [0.0, 60.0], "direction_deg": [0.0, 360.0], "temp_c": [-40.0, 60.0],
            "pressure_hpa": [500.0, 1100.0], "relative_humidity_pct": [0.0, 100.0],
            "level_h_agl_m": [10.0, 30000.0], "level_temp_c": [-90.0, 60.0],
        },
        "provider": provider::status_view(&cache, &eff, now_ms(), planner::launch_site(state)),
        "ground_baro": ground_baro_view(state, &eff),
        "precedence": PRECEDENCE,
        "can_edit": editable,
    })
}

/// The precedence in words (the Simulator page and Settings show it).
pub const PRECEDENCE: [&str; 4] = [
    "Measured or estimated from the flight (station-collected): flight-track winds in their layers, the gated rocket barometer.",
    "For the surface: the fill-system barometer while fresh, then the rocket barometer on the pad.",
    "The newer of the weather provider and the manual entry (the manual entry only when entered after the provider's newest fetch).",
    "The model's assumption, stated: calm, standard atmosphere, dry air, the surface wind extrapolated aloft.",
];

fn ground_baro_view(state: &AppState, eff: &Effective) -> Value {
    match &eff.baro {
        None => json!({"configured": false, "note": NO_BARO_CHANNEL}),
        Some(m) => {
            let g = ground_baro(state, m, now_ms());
            json!({"configured": true, "latest": g, "max_age_s": m.max_age_s})
        }
    }
}

pub const NO_BARO_CHANNEL: &str = "fill system barometer: not configured";

/// The newest values of the mapped ground-barometer channels within the
/// freshness window, read from the recent telemetry cache (newest first,
/// stopping at the window: never a scan of the whole cache).
pub(crate) fn ground_baro(state: &AppState, m: &BaroMapping, now: i64) -> Option<GroundBaro> {
    let oldest = now - (m.max_age_s * 1000.0) as i64;
    let mut pressure: Option<(f64, i64)> = None;
    let mut temp: Option<(f64, i64)> = None;
    let cache = state.recent_telemetry_cache.lock().unwrap();
    for row in cache.iter().rev() {
        if row.timestamp_ms < oldest {
            break;
        }
        let value = |i: usize| {
            row.values
                .get(i)
                .copied()
                .flatten()
                .map(f64::from)
                .filter(|x| x.is_finite())
        };
        if pressure.is_none()
            && let Some((ty, i, scale)) = &m.pressure
            && &row.data_type == ty
            && let Some(v) = value(*i)
        {
            let pa = v * scale;
            if (30_000.0..=120_000.0).contains(&pa) {
                pressure = Some((pa, row.timestamp_ms));
            }
        }
        if temp.is_none()
            && let Some((ty, i)) = &m.temperature
            && &row.data_type == ty
            && let Some(v) = value(*i).filter(|t| (-50.0..=70.0).contains(t))
        {
            temp = Some((v, row.timestamp_ms));
        }
        if (pressure.is_some() || m.pressure.is_none())
            && (temp.is_some() || m.temperature.is_none())
        {
            break;
        }
    }
    drop(cache);
    let t_ms = pressure
        .map(|p| p.1)
        .into_iter()
        .chain(temp.map(|t| t.1))
        .min()?;
    Some(GroundBaro {
        t_ms,
        pressure_pa: pressure.map(|p| p.0),
        temp_c: temp.map(|t| t.0),
    })
}

/// What the live predictor adds from the flight.
#[derive(Clone, Debug, Default)]
pub(crate) struct FlightExtras {
    pub rocket_pressure: Option<RocketPressure>,
    pub flight_winds: Vec<WindLayer>,
}

/// The station's weather now, by source and precedence (the live predictor's).
pub(crate) fn resolve(state: &AppState, extras: &FlightExtras) -> sources::Resolved {
    let now = now_ms();
    let (file, cache) = {
        let inner = rt(state).inner.lock().unwrap();
        (inner.file.clone(), inner.provider.clone())
    };
    let eff = effective_of(state, &file);
    let site = planner::launch_site(state);
    let ground = eff.baro.as_ref().and_then(|m| ground_baro(state, m, now));
    let system_note = match (&eff.baro, &ground) {
        (None, _) => Some(NO_BARO_CHANNEL.to_string()),
        (Some(_), None) => Some("fill system barometer: no fresh value".to_string()),
        _ => None,
    };
    let mut forecast = planner::cached_forecast(state);
    if let Some(f) = forecast.as_mut() {
        f.site.alt_msl_m = site.alt_msl_m;
    }
    let mut forecast_label = "forecast (Open-Meteo)".to_string();
    // On launch day at the launch site, the launch plan's weather (its
    // hour's forecast) stands in for the site's own forecast.
    if let Some((snap, label)) = crate::launch_weather::prediction_snapshot(state, site) {
        forecast = Some(snap);
        forecast_label = label;
    }
    let provider_note = cache.last_error.clone().map(|e| {
        format!(
            "last fetch failed ({e}); {}",
            if forecast.is_some() || cache.observation.is_some() {
                "flying the last good copy"
            } else {
                "nothing cached"
            }
        )
    });
    sources::resolve(&SourceInputs {
        site,
        now_ms: now,
        enabled: eff.enabled,
        forecast,
        forecast_label,
        observation: cache.observation.clone(),
        observation_label: "observation (Open-Meteo current conditions)".into(),
        manual: file.manual.clone(),
        ground_baro: ground,
        ground_baro_max_age_s: eff.baro.as_ref().map(|m| m.max_age_s).unwrap_or(0.0),
        rocket_pressure: extras.rocket_pressure,
        flight_winds: extras.flight_winds.clone(),
        system_note,
        provider_note,
    })
}
