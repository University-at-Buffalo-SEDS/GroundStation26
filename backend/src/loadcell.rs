pub mod mcp_reference;
pub mod mission;
use crate::fill_targets::FillTargetsConfig;
use crate::layout::ValueFormatter;
use crate::types::FlightState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const DEFAULT_FULL_MASS_KG: f32 = 10.0;
pub const CALIBRATION_CAPTURE_TARGET_SAMPLES: usize = 200;
pub const RAW_LOADCELL_DATA_TYPE_1000KG: &str = "KG1000";
pub const RAW_LOADCELL_DATA_TYPE_50KG: &str = "KG50";
pub const DERIVED_WEIGHT_50_DATA_TYPE: &str = "LOADCELL_50_WEIGHT_KG";
pub const RAW_PRESSURE_TRANSDUCER_DATA_TYPE: &str = "IADC";
pub const DERIVED_WEIGHT_DATA_TYPE: &str = "LOADCELL_WEIGHT_KG";
pub const DERIVED_FILL_PERCENT_DATA_TYPE: &str = "LOADCELL_FILL_PERCENT";
pub const DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE: &str = "PRESSURE_TRANSDUCER_CALIBRATED";
fn default_loadcell_calibration_filename() -> &'static str {
    calibration_filename_for(crate::runtime_mode::current())
}

/// The calibration file a station mode uses. The integrated ground test
/// fires on the test stand's load cell, so it shares test fire's file.
pub(crate) fn calibration_filename_for(mode: crate::station_mode::Mode) -> &'static str {
    use crate::station_mode::Mode;
    match mode {
        Mode::Testing => "loadcell_calibration_testing.json",
        Mode::TestFire | Mode::IntegratedGroundTest => "loadcell_calibration_test_fire.json",
        Mode::Normal | Mode::Hitl => "loadcell_calibration.json",
    }
}

const ALL_CALIBRATION_FIT_MODES: [&str; 9] = [
    "best",
    "linear",
    "linear_zero",
    "parabolic",
    "parabolic_zero",
    "cubic",
    "cubic_zero",
    "quartic",
    "quartic_zero",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalibrationChannel {
    Custom(String),
}

impl CalibrationChannel {
    pub fn from_str(s: &str) -> Self {
        let trimmed = s.trim();
        Self::Custom(if trimmed.is_empty() {
            "unknown".to_string()
        } else {
            trimmed.to_string()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitMode {
    Best,
    Linear,
    LinearZero,
    Poly2,
    Poly2Zero,
    Poly3,
    Poly3Zero,
    Poly4,
    Poly4Zero,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChannelLinear {
    pub m: Option<f32>,
    pub b: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FitMeta {
    #[serde(rename = "type")]
    pub fit_type: Option<String>,
    pub a: Option<f32>,
    pub b: Option<f32>,
    pub c: Option<f32>,
    pub d: Option<f32>,
    pub e: Option<f32>,
    pub x0: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointCh1 {
    pub kg: f32,
    pub ch1_raw: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointIadc {
    pub expected: f32,
    pub iadc_raw: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CalibrationPoint {
    pub expected: f32,
    pub raw: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GenericCalibrationChannel {
    #[serde(default)]
    pub linear: ChannelLinear,
    #[serde(default)]
    pub zero_raw: Option<f32>,
    #[serde(default)]
    pub points: Vec<CalibrationPoint>,
    #[serde(default)]
    pub fit: Option<FitMeta>,
    /// MCP3564R reference (V) this KG1000/KG50 calibration is expressed in
    /// (`mcp_reference`). Missing in a file: fitted under the nominal 2.4 V.
    /// `None` in memory: made under the station's current reference. Other
    /// channels do not carry it.
    #[serde(
        default = "mcp_reference::legacy_fitted",
        skip_serializing_if = "Option::is_none"
    )]
    pub fitted_mcp_vref_v: Option<f32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kg50Input {
    #[default]
    Amp2,
    P6Differential,
}
impl Kg50Input {
    pub fn wire(self) -> u8 {
        if self == Self::P6Differential { 1 } else { 0 }
    }
    fn key(self) -> &'static str {
        if self == Self::P6Differential {
            "p6_differential"
        } else {
            "amp2"
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Kg50InputProfile {
    channel: Option<GenericCalibrationChannel>,
    thermal: Option<ThermalCalibration>,
    noise: Option<NoiseCalibration>,
    captures: Vec<TemperatureCapture>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadcellCalibrationFile {
    #[serde(default)]
    pub kg50_input: Kg50Input,
    /// Revision of `kg50_input`; never moves backwards. See `kg50_input_packet`.
    #[serde(default)]
    pub kg50_input_stamp_ms: u64,
    #[serde(default)]
    pub kg50_input_profiles: BTreeMap<String, Kg50InputProfile>,
    #[serde(default)]
    pub noise: BTreeMap<String, NoiseCalibration>,
    /// Captured ADC temperature and original raw value, retained with each cal point.
    #[serde(default)]
    pub temperature_captures: BTreeMap<String, Vec<TemperatureCapture>>,
    #[serde(default)]
    pub thermal: BTreeMap<String, ThermalCalibration>,
    #[serde(default = "default_calibration_version")]
    pub version: u32,
    #[serde(default)]
    pub full_mass_kg: Option<f32>,
    #[serde(default)]
    pub ch1: ChannelLinear,
    #[serde(default)]
    pub iadc: ChannelLinear,
    #[serde(default)]
    pub ch1_zero_raw: Option<f32>,
    #[serde(default)]
    pub iadc_zero_raw: Option<f32>,
    #[serde(default)]
    pub points_ch1: Vec<PointCh1>,
    #[serde(default)]
    pub points_iadc: Vec<PointIadc>,
    #[serde(default)]
    pub ch1_fit: Option<FitMeta>,
    #[serde(default)]
    pub iadc_fit: Option<FitMeta>,
    #[serde(default)]
    pub weights_kg: Vec<f32>,
    #[serde(default)]
    pub extra_channels: BTreeMap<String, GenericCalibrationChannel>,
    /// A chamber pressure transducer is connected to the DAQ (P4). Off: the
    /// chamber reads "not installed" instead of 0 psig and its no-signal
    /// input fault is not raised. Station-side only; missing means installed.
    #[serde(default = "default_chamber_pt_installed")]
    pub chamber_pt_installed: bool,
    /// The DAQ's MCP3564R reference in volts, sent as DAQ_MCP_REFERENCE. Every
    /// MCP3564R volt the DAQ publishes is code x this / 2^23; changing it
    /// converts the load-cell calibrations (`mcp_reference`). Nominal 2.4.
    #[serde(default = "mcp_reference::nominal")]
    pub mcp_vref_v: f32,
    /// Operator note shown with the reference (e.g. how it was measured);
    /// empty for none.
    #[serde(default)]
    pub mcp_vref_note: String,
    /// Station wall-clock ms when `mcp_vref_v` last changed; 0 when it has not
    /// changed since this field existed. A capture whose samples start before
    /// it was read under the previous reference and is refused.
    #[serde(default)]
    pub mcp_vref_changed_ms: u64,
    /// Revision of this document. Every write of the calibration file through
    /// `save`/`save_guarded` adds one, so a writer that edits what it loaded
    /// (the calibration editor, API captures) sends the revision it loaded and
    /// is refused when the station's has moved on (`merge_channel_update`,
    /// `check_base`). A file saved before revisions existed loads as 0.
    #[serde(default)]
    pub revision: u64,
}

impl Default for LoadcellCalibrationFile {
    fn default() -> Self {
        Self {
            kg50_input: Kg50Input::default(),
            kg50_input_stamp_ms: 0,
            kg50_input_profiles: BTreeMap::new(),
            noise: BTreeMap::new(),
            temperature_captures: BTreeMap::new(),
            thermal: BTreeMap::new(),
            version: CALIBRATION_VERSION,
            full_mass_kg: Some(DEFAULT_FULL_MASS_KG),
            ch1: ChannelLinear {
                m: Some(1.0),
                b: Some(0.0),
            },
            iadc: ChannelLinear {
                m: Some(1.0),
                b: Some(0.0),
            },
            ch1_zero_raw: None,
            iadc_zero_raw: None,
            points_ch1: Vec::new(),
            points_iadc: Vec::new(),
            ch1_fit: Some(FitMeta {
                fit_type: Some("linear".to_string()),
                ..FitMeta::default()
            }),
            iadc_fit: Some(FitMeta {
                fit_type: Some("linear".to_string()),
                ..FitMeta::default()
            }),
            weights_kg: Vec::new(),
            extra_channels: BTreeMap::new(),
            chamber_pt_installed: true,
            mcp_vref_v: mcp_reference::NOMINAL_MCP_VREF_V,
            mcp_vref_note: String::new(),
            mcp_vref_changed_ms: 0,
            revision: 0,
        }
    }
}

/// Version 2: KG1000 (`ch1`) and AMP2 KG50 (`kg50`) values are ADC-pin volts
/// and fits are kg = f(volts). Version 1 stored the DAQ's legacy raw scale.
pub const CALIBRATION_VERSION: u32 = 2;

/// A file without a version field predates versioning: legacy raw scale.
fn default_calibration_version() -> u32 {
    1
}

fn default_chamber_pt_installed() -> bool {
    true
}

/// Exact legacy-raw to ADC-pin-volts factor for the DAQ amplified inputs.
/// DAQ `mcp3564r_code_to_voltage(code) = code * 2.4 / 2^23` (internal 2.4 V
/// reference, unity gain) and the historical `mcp3564r_code_to_raw_value(code)
/// = code * 2.2104 / 2^24 * 2 / 16 = code * 2.2104 / 2^27`, so
/// volts / raw = (2.4 / 2^23) / (2.2104 / 2^27) = 38.4 / 2.2104 = 16000 / 921.
pub const LEGACY_RAW_TO_VOLTS: f64 = 16000.0 / 921.0;

/// Volts for a value recorded on the legacy raw scale.
pub fn legacy_raw_to_volts(raw: f32) -> f32 {
    (raw as f64 * LEGACY_RAW_TO_VOLTS) as f32
}

fn scale_x(value: &mut Option<f32>, k: f64) {
    if let Some(v) = value {
        *v = (*v as f64 * k) as f32;
    }
}

fn divide(value: &mut Option<f32>, divisor: f64) {
    if let Some(v) = value {
        *v = (*v as f64 / divisor) as f32;
    }
}

/// kg = f(raw) becomes kg = f(volts / k) for every fit type. A polynomial's
/// x^n coefficient is divided by k^n; x0 is an input value and scales by k.
fn migrate_fit(linear: &mut ChannelLinear, fit: &mut Option<FitMeta>, k: f64) {
    divide(&mut linear.m, k);
    let Some(meta) = fit else { return };
    scale_x(&mut meta.x0, k);
    let degree = match meta.fit_type.as_deref() {
        Some("poly4") => 4,
        Some("poly3") => 3,
        Some("poly2") => 2,
        _ => return,
    };
    // Highest power first: a is x^degree, the constant term is untouched.
    let terms = [
        &mut meta.a,
        &mut meta.b,
        &mut meta.c,
        &mut meta.d,
        &mut meta.e,
    ];
    for (i, term) in terms.into_iter().enumerate().take(degree) {
        divide(term, k.powi((degree - i) as i32));
    }
}

fn migrate_channel(channel: &mut GenericCalibrationChannel, k: f64) {
    migrate_fit(&mut channel.linear, &mut channel.fit, k);
    scale_x(&mut channel.zero_raw, k);
    for point in &mut channel.points {
        point.raw = (point.raw as f64 * k) as f32;
    }
}

fn migrate_sensor_extras(
    thermal: Option<&mut ThermalCalibration>,
    noise: Option<&mut NoiseCalibration>,
    captures: &mut [TemperatureCapture],
    k: f64,
) {
    if let Some(t) = thermal {
        t.raw_per_c = (t.raw_per_c as f64 * k) as f32;
        for p in &mut t.points {
            p[1] = (p[1] as f64 * k) as f32;
        }
    }
    if let Some(n) = noise {
        n.sigma_raw = (n.sigma_raw as f64 * k) as f32;
        n.residual_sigma_raw = (n.residual_sigma_raw as f64 * k) as f32;
    }
    for c in captures {
        c.raw = (c.raw as f64 * k) as f32;
    }
}

/// Convert a version-1 (legacy raw) file to version 2 (volts). Exactly: raw
/// zero, points and captures are multiplied by k, slopes divided by k (x^n
/// terms by k^n), intercepts unchanged, so kg for any ADC code is unchanged.
/// Only the amplified inputs change: KG1000 and the AMP2 KG50 profile. The P6
/// KG50 profile was already in volts and IADC is not a DAQ load cell.
pub fn migrate_calibration(cfg: &mut LoadcellCalibrationFile) {
    if cfg.version >= CALIBRATION_VERSION {
        return;
    }
    let k = LEGACY_RAW_TO_VOLTS;
    // KG1000: the generic entry and its legacy mirror.
    if let Some(ch1) = cfg.extra_channels.get_mut("ch1") {
        migrate_channel(ch1, k);
    }
    migrate_fit(&mut cfg.ch1, &mut cfg.ch1_fit, k);
    scale_x(&mut cfg.ch1_zero_raw, k);
    for point in &mut cfg.points_ch1 {
        point.ch1_raw = (point.ch1_raw as f64 * k) as f32;
    }
    migrate_sensor_extras(
        cfg.thermal.get_mut("KG1000"),
        cfg.noise.get_mut("KG1000"),
        cfg.temperature_captures
            .get_mut("KG1000")
            .map(|v| v.as_mut_slice())
            .unwrap_or_default(),
        k,
    );
    // KG50: the active top-level entries belong to the selected input.
    if cfg.kg50_input == Kg50Input::Amp2 {
        if let Some(kg50) = cfg.extra_channels.get_mut("kg50") {
            migrate_channel(kg50, k);
        }
        migrate_sensor_extras(
            cfg.thermal.get_mut("KG50"),
            cfg.noise.get_mut("KG50"),
            cfg.temperature_captures
                .get_mut("KG50")
                .map(|v| v.as_mut_slice())
                .unwrap_or_default(),
            k,
        );
    } else if let Some(profile) = cfg.kg50_input_profiles.get_mut(Kg50Input::Amp2.key()) {
        if let Some(channel) = profile.channel.as_mut() {
            migrate_channel(channel, k);
        }
        migrate_sensor_extras(
            profile.thermal.as_mut(),
            profile.noise.as_mut(),
            &mut profile.captures,
            k,
        );
    }
    cfg.version = CALIBRATION_VERSION;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationSensorSpec {
    pub id: String,
    pub label: String,
    pub data_type: String,
    pub channel: String,
    pub fit_color: String,
    pub raw_label: String,
    pub expected_label: String,
    pub fit_modes: Vec<String>,
    #[serde(default)]
    pub formatter: Option<ValueFormatter>,
    /// The board whose rows the calibration tab reads for this sensor
    /// (captures and Live Raw take only fresh rows from it). Omitted: the
    /// UI reads any sender, except a load cell, which it reads from `DAQ`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationTabLayout {
    pub capture_target_samples: usize,
    pub fit_modes: Vec<String>,
    pub sensors: Vec<CalibrationSensorSpec>,
}

pub fn calibration_tab_layout() -> CalibrationTabLayout {
    load_calibration_tab_layout_from_file().unwrap_or_else(built_in_calibration_tab_layout)
}

/// The tab layout when no `calibration_config.json` is readable.
fn built_in_calibration_tab_layout() -> CalibrationTabLayout {
    let fit_modes: Vec<String> = ALL_CALIBRATION_FIT_MODES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    CalibrationTabLayout {
        capture_target_samples: CALIBRATION_CAPTURE_TARGET_SAMPLES,
        fit_modes: fit_modes.clone(),
        sensors: vec![
            CalibrationSensorSpec {
                id: "KG1000".to_string(),
                label: "1000kg".to_string(),
                data_type: "KG1000".to_string(),
                channel: "ch1".to_string(),
                fit_color: "#22d3ee".to_string(),
                raw_label: "V".to_string(),
                expected_label: "kg".to_string(),
                fit_modes: fit_modes.clone(),
                formatter: Some(ValueFormatter {
                    kind: None,
                    precision: Some(7),
                    prefix: None,
                    suffix: None,
                }),
                sender_id: Some("DAQ".to_string()),
            },
            CalibrationSensorSpec {
                id: "KG50".to_string(),
                label: "50kg".to_string(),
                data_type: "KG50".to_string(),
                channel: "kg50".to_string(),
                fit_color: "#f59e0b".to_string(),
                raw_label: "V".to_string(),
                expected_label: "kg".to_string(),
                fit_modes: fit_modes.clone(),
                formatter: Some(ValueFormatter {
                    kind: None,
                    precision: Some(7),
                    prefix: None,
                    suffix: None,
                }),
                sender_id: Some("DAQ".to_string()),
            },
            CalibrationSensorSpec {
                id: "IADC".to_string(),
                label: "Ox Tank Pressure".to_string(),
                data_type: "OX_TANK_PRESSURE".to_string(),
                channel: "iadc".to_string(),
                fit_color: "#a78bfa".to_string(),
                raw_label: "Raw".to_string(),
                expected_label: "psi".to_string(),
                fit_modes,
                formatter: Some(ValueFormatter {
                    kind: None,
                    precision: Some(7),
                    prefix: None,
                    suffix: None,
                }),
                sender_id: None,
            },
        ],
    }
}

fn calibration_config_path() -> PathBuf {
    if let Ok(path) = std::env::var("GS_CALIBRATION_CONFIG_PATH") {
        return PathBuf::from(path);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("config")
        .join("calibration_config.json")
}

fn load_calibration_tab_layout_from_file() -> Option<CalibrationTabLayout> {
    let path = calibration_config_path();
    let raw = std::fs::read_to_string(path).ok()?;
    let mut layout = serde_json::from_str::<CalibrationTabLayout>(&raw).ok()?;
    // A config written before the ox tank PT rename names its legacy type.
    for sensor in &mut layout.sensors {
        sensor.data_type =
            crate::telemetry_schema::canonical_type_name(&sensor.data_type).to_string();
    }
    Some(layout)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OldSensorCalibration {
    sensor_id: String,
    slope: f32,
    intercept: f32,
    zero_raw: Option<f32>,
    span_raw: Option<f32>,
    span_known_kg: Option<f32>,
    enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OldCalibrationFile {
    version: u32,
    full_mass_kg: f32,
    sensors: Vec<OldSensorCalibration>,
}

// RUNTIME-MODE-BOOT: the path follows the current mode, but main loads the
// calibration once into `AppState::loadcell_calibration`; a mode switch must
// reload it from the new mode's file before anything saves it.
fn calibration_path() -> PathBuf {
    if let Ok(path) = std::env::var("GS_LOADCELL_CALIBRATION_PATH") {
        return PathBuf::from(path);
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = if crate::runtime_mode::is_testing() {
        manifest_dir
            .join("calibration")
            .join(default_loadcell_calibration_filename())
    } else {
        manifest_dir
            .join("data")
            .join(default_loadcell_calibration_filename())
    };
    #[cfg(test)]
    let path = test_calibration_copy(&manifest_dir, &path);
    path
}

/// Unit tests never write the checkout's calibration (tracked fixtures under
/// `calibration/`, the operator's file under `data/`). Each test process works
/// on its own copy: tracked files are copied in once, so reads match the
/// fixture; `data/` starts empty, as in a fresh checkout. Copies left by
/// earlier test processes that have exited are removed.
#[cfg(test)]
fn test_calibration_copy(manifest_dir: &std::path::Path, path: &std::path::Path) -> PathBuf {
    // One thread copies a fixture in while the others wait for it whole.
    static COPYING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _copying = COPYING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let relative = path.strip_prefix(manifest_dir).unwrap_or(path);
    let copy = test_scratch_root().join(relative);
    if !copy.exists() {
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        if relative.starts_with("calibration") && path.exists() {
            std::fs::copy(path, &copy).unwrap();
        }
    }
    copy
}

/// This test process's private stand-in for `backend/` station files
/// (calibration, zero captures). Roots left by exited test processes are
/// removed when the first one is made.
#[cfg(test)]
pub(crate) fn test_scratch_root() -> PathBuf {
    use std::sync::OnceLock;
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    const PREFIX: &str = "gs-test-calibration-";
    ROOT.get_or_init(|| {
        let temp = std::env::temp_dir();
        if let Ok(entries) = std::fs::read_dir(&temp) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(pid) = name.strip_prefix(PREFIX)
                    && std::path::Path::new("/proc/self").exists()
                    && !std::path::Path::new("/proc").join(pid).exists()
                {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        temp.join(format!("{PREFIX}{}", std::process::id()))
    })
    .clone()
}

#[cfg(test)]
pub(crate) fn calibration_file_for_test() -> PathBuf {
    calibration_path()
}

fn from_old_format(old: OldCalibrationFile) -> LoadcellCalibrationFile {
    // The pre-versioned format stored legacy raw; load_or_default migrates it.
    let mut cfg = LoadcellCalibrationFile {
        version: default_calibration_version(),
        full_mass_kg: Some(old.full_mass_kg.max(0.001)),
        ..LoadcellCalibrationFile::default()
    };
    for s in old.sensors {
        if s.sensor_id.as_str() == "KG1000" {
            cfg.ch1.m = Some(s.slope);
            cfg.ch1.b = Some(s.intercept);
            cfg.ch1_zero_raw = s.zero_raw;
            if let (Some(raw), Some(kg)) = (s.span_raw, s.span_known_kg) {
                cfg.points_ch1.push(PointCh1 { kg, ch1_raw: raw });
            }
        }
    }
    cfg
}

pub fn load_or_default() -> LoadcellCalibrationFile {
    load_or_default_at(&calibration_path(), loadcell_input_is_simulated())
}

/// FlightSim, and the testing station's in-process simulator, publish the
/// load-cell input directly in kg (their calibration is an identity), not
/// DAQ ADC values, so a legacy file of theirs has nothing to convert.
fn loadcell_input_is_simulated() -> bool {
    crate::flight_sim_runtime::enabled()
        || (crate::runtime_mode::is_testing() && crate::flight_sim::sim_mode_enabled())
}

fn load_or_default_at(path: &std::path::Path, simulated_input: bool) -> LoadcellCalibrationFile {
    let mut cfg = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<LoadcellCalibrationFile>(&raw).ok())
        .or_else(|| {
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<OldCalibrationFile>(&raw).ok())
                .map(from_old_format)
        })
        .unwrap_or_default();
    if cfg.version < CALIBRATION_VERSION && simulated_input {
        cfg.version = CALIBRATION_VERSION;
    } else if cfg.version < CALIBRATION_VERSION {
        keep_legacy_raw_copy(path);
    }
    migrate_calibration(&mut cfg);
    normalize_calibration(&mut cfg);
    if cfg.kg50_input_stamp_ms == 0 {
        cfg.kg50_input_stamp_ms = crate::telemetry_task::get_current_timestamp_ms();
    }
    let _ = save_at(&cfg, path);
    cfg
}

/// Before a legacy raw-scale file is replaced by its volts migration, keep the
/// original next to it (`<file>.v1-raw`), once. Nothing to keep for a default.
fn keep_legacy_raw_copy(path: &std::path::Path) {
    let mut name = path.as_os_str().to_owned();
    name.push(".v1-raw");
    let copy = PathBuf::from(name);
    if path.is_file() && !copy.exists() {
        if let Err(error) = std::fs::copy(path, &copy) {
            log::warn!(
                "could not keep the legacy calibration at {}: {error}",
                copy.display()
            );
        }
    }
}

fn sync_legacy_channels_into_extra(cfg: &mut LoadcellCalibrationFile) {
    let ch1 = cfg.extra_channels.entry("ch1".to_string()).or_default();
    if ch1.points.is_empty() && !cfg.points_ch1.is_empty() {
        ch1.points = cfg
            .points_ch1
            .iter()
            .map(|point| CalibrationPoint {
                expected: point.kg,
                raw: point.ch1_raw,
            })
            .collect();
    }
    if ch1.linear.m.is_none() && ch1.linear.b.is_none() {
        ch1.linear = cfg.ch1.clone();
    }
    if ch1.zero_raw.is_none() {
        ch1.zero_raw = cfg.ch1_zero_raw;
    }
    if ch1.fit.is_none() {
        ch1.fit = cfg.ch1_fit.clone();
    }

    let iadc = cfg.extra_channels.entry("iadc".to_string()).or_default();
    if iadc.points.is_empty() && !cfg.points_iadc.is_empty() {
        iadc.points = cfg
            .points_iadc
            .iter()
            .map(|point| CalibrationPoint {
                expected: point.expected,
                raw: point.iadc_raw,
            })
            .collect();
    }
    if iadc.linear.m.is_none() && iadc.linear.b.is_none() {
        iadc.linear = cfg.iadc.clone();
    }
    if iadc.zero_raw.is_none() {
        iadc.zero_raw = cfg.iadc_zero_raw;
    }
    if iadc.fit.is_none() {
        iadc.fit = cfg.iadc_fit.clone();
    }
}

fn sync_extra_channels_into_legacy(cfg: &mut LoadcellCalibrationFile) {
    if let Some(ch1) = cfg.extra_channels.get("ch1") {
        cfg.ch1 = ch1.linear.clone();
        cfg.ch1_zero_raw = ch1.zero_raw;
        cfg.ch1_fit = ch1.fit.clone();
        cfg.points_ch1 = ch1
            .points
            .iter()
            .map(|point| PointCh1 {
                kg: point.expected,
                ch1_raw: point.raw,
            })
            .collect();
    }

    if let Some(iadc) = cfg.extra_channels.get("iadc") {
        cfg.iadc = iadc.linear.clone();
        cfg.iadc_zero_raw = iadc.zero_raw;
        cfg.iadc_fit = iadc.fit.clone();
        cfg.points_iadc = iadc
            .points
            .iter()
            .map(|point| PointIadc {
                expected: point.expected,
                iadc_raw: point.raw,
            })
            .collect();
    }
}

pub fn normalize_calibration(cfg: &mut LoadcellCalibrationFile) {
    if cfg.kg50_input == Kg50Input::Amp2 {
        cfg.extra_channels
            .entry("kg50".into())
            .or_insert_with(|| GenericCalibrationChannel {
                linear: ChannelLinear {
                    m: Some(1.0),
                    b: Some(0.0),
                },
                ..Default::default()
            });
    }
    sync_legacy_channels_into_extra(cfg);
    mcp_reference::rereference(cfg);
    sync_extra_channels_into_legacy(cfg);
    update_weights_kg(cfg);
}

/// Switch calibration coordinates with the physical input, retaining both profiles.
pub fn switch_kg50_input(cfg: &mut LoadcellCalibrationFile, input: Kg50Input) {
    if input == cfg.kg50_input {
        return;
    }
    let previous = Kg50InputProfile {
        channel: cfg.extra_channels.remove("kg50"),
        thermal: cfg.thermal.remove("KG50"),
        noise: cfg.noise.remove("KG50"),
        captures: cfg.temperature_captures.remove("KG50").unwrap_or_default(),
    };
    cfg.kg50_input_profiles
        .insert(cfg.kg50_input.key().into(), previous);
    let next = cfg
        .kg50_input_profiles
        .remove(input.key())
        .unwrap_or_default();
    if let Some(v) = next.channel {
        cfg.extra_channels.insert("kg50".into(), v);
    }
    if let Some(v) = next.thermal {
        cfg.thermal.insert("KG50".into(), v);
    }
    if let Some(v) = next.noise {
        cfg.noise.insert("KG50".into(), v);
    }
    cfg.temperature_captures
        .insert("KG50".into(), next.captures);
    cfg.kg50_input = input;
    normalize_calibration(cfg);
}

/// DAQ's legacy calibration packets apply only to physical AMP2 SD records.
/// P6 SD records keep differential volts; its mass calibration is backend-owned.
pub fn amp2_calibration(cfg: &LoadcellCalibrationFile) -> LoadcellCalibrationFile {
    let mut result = cfg.clone();
    switch_kg50_input(&mut result, Kg50Input::Amp2);
    result
}

/// The input a DAQ loadcell report proves the board was scanning.
pub fn reported_kg50_input(data_type: &str, values: &[Option<f32>]) -> Option<Kg50Input> {
    match data_type {
        "KG50" => Some(Kg50Input::Amp2),
        "DAQ_KG50_SELECTED" if values.first() == Some(&Some(1.0)) => {
            Some(Kg50Input::P6Differential)
        }
        _ => None,
    }
}

pub fn selected_kg50_value(
    input: Kg50Input,
    data_type: &str,
    values: &[Option<f32>],
) -> Option<f32> {
    match (input, data_type) {
        (Kg50Input::Amp2, "KG50") => values.first().copied().flatten(),
        (Kg50Input::P6Differential, "DAQ_KG50_SELECTED") if values.first() == Some(&Some(1.0)) => {
            values.get(1).copied().flatten()
        }
        _ => None,
    }
    // NaN is no data; ±Inf is the DAQ's over-range marker and is kept.
    .filter(|v| !v.is_nan())
}

/// Convert a recorded row written on the DAQ legacy raw scale to volts. Only
/// the amplified inputs used that scale: KG1000 (also the first element of
/// DAQ_LOADCELL_CHAMBER) and AMP2 KG50. A P6 KG50 selection was always volts;
/// the station records it as `KG50` with its tagged 8-byte [source, volts]
/// payload, which distinguishes it from a 4-byte AMP2 sample.
pub fn legacy_loadcell_row_to_volts(
    data_type: &str,
    payload_json: Option<&str>,
    values: &mut [Option<f32>],
) {
    let legacy = match data_type {
        RAW_LOADCELL_DATA_TYPE_1000KG | "DAQ_LOADCELL_CHAMBER" => true,
        RAW_LOADCELL_DATA_TYPE_50KG => !payload_json.is_some_and(|payload| {
            serde_json::from_str::<Vec<u8>>(payload).is_ok_and(|bytes| bytes.len() == 8)
        }),
        _ => false,
    };
    if let (true, Some(Some(value))) = (legacy, values.first_mut()) {
        *value = legacy_raw_to_volts(*value);
    }
}

/// MCP3564R full scale at unity gain: +/-2^23 codes is +/-VREF, so the
/// amplified KG1000/AMP2 KG50 inputs clip at the station's MCP3564R reference
/// (`LoadcellCalibrationFile::mcp_vref_v`, nominal 2.4 V), and the P6
/// differential input (PGA 16) at VREF / 16.
/// In the 2026-11-16 test fire the KG1000 input sat at code 0xB40000
/// (3.375 V nominal, legacy raw 0.19427338, published as 1726 kg), past this.
/// KG1000 amplifier output floor. This analog limit cannot be derived from the
/// ADC: the test fire showed the amplifier stuck at legacy raw 0.0012-0.0021
/// (zero load is about raw 0.0120), which converted to -95 to -105 kg. The
/// floor was set at legacy raw 0.0025; in ADC-pin volts that is 0.0025 * k
/// (k = 16000/921), about 0.0434 V.
const KG1000_LOW_RAIL_V: f32 = (0.0025 * LEGACY_RAW_TO_VOLTS) as f32;

/// ADC-pin volt limits outside of which a DAQ load-cell input is clipped, for
/// the sensor, the MCP3564R reference `vref` and (for KG50) the selected
/// input. `None` for other sensors.
pub fn loadcell_rail_limits_at(
    vref: f32,
    kg50_input: Kg50Input,
    sensor: &str,
) -> Option<(f32, f32)> {
    let unity = mcp_reference::unity_full_scale_v(vref);
    let p6 = mcp_reference::p6_full_scale_v(vref);
    match (sensor, kg50_input) {
        ("KG1000" | "ch1", _) => Some((KG1000_LOW_RAIL_V, unity)),
        ("KG50" | "kg50", Kg50Input::P6Differential) => Some((-p6, p6)),
        ("KG50" | "kg50", Kg50Input::Amp2) => Some((-unity, unity)),
        _ => None,
    }
}

/// Rail limits under `cfg`'s reference and selected 50 kg input.
pub fn loadcell_rail_limits_for(cfg: &LoadcellCalibrationFile, sensor: &str) -> Option<(f32, f32)> {
    loadcell_rail_limits_at(cfg.mcp_vref_v, cfg.kg50_input, sensor)
}

/// Rail limits at the nominal 2.4 V reference. Prefer `loadcell_rail_limits_for`.
#[cfg(test)]
pub fn loadcell_rail_limits(kg50_input: Kg50Input, sensor: &str) -> Option<(f32, f32)> {
    loadcell_rail_limits_at(mcp_reference::NOMINAL_MCP_VREF_V, kg50_input, sensor)
}

fn volts_outside(limits: Option<(f32, f32)>, volts: f32) -> bool {
    limits.is_some_and(|(low, high)| !volts.is_finite() || volts <= low || volts >= high)
}

/// True when `volts` from a DAQ load cell is at an ADC or amplifier rail under
/// `cfg`'s reference and input, so a converted weight would be meaningless.
pub fn loadcell_volts_at_rail_for(cfg: &LoadcellCalibrationFile, sensor: &str, volts: f32) -> bool {
    volts_outside(loadcell_rail_limits_for(cfg, sensor), volts)
}

/// `loadcell_volts_at_rail_for` at the nominal 2.4 V reference.
#[cfg(test)]
pub fn loadcell_volts_at_rail(kg50_input: Kg50Input, sensor: &str, volts: f32) -> bool {
    volts_outside(loadcell_rail_limits(kg50_input, sensor), volts)
}

/// DAQ rails describe the real ADC scale. FlightSim publishes the load-cell
/// input directly in kg, so rail checks do not apply to it.
pub fn daq_rails_apply() -> bool {
    !crate::flight_sim_runtime::enabled()
}

/// Reject a calibration whose points or zero were captured on a clipped input.
fn reject_railed_points(
    cfg: &LoadcellCalibrationFile,
    channel: &str,
    sensor: &str,
) -> Result<(), String> {
    let Some(entry) = cfg
        .extra_channels
        .get(channel)
        .filter(|_| daq_rails_apply())
    else {
        return Ok(());
    };
    let railed = |volts: f32| loadcell_volts_at_rail_for(cfg, sensor, volts);
    if let Some(zero) = entry.zero_raw.filter(|volts| railed(*volts)) {
        return Err(format!(
            "{sensor} zero {zero} V is at the ADC/amplifier rail; recapture it with the input in range"
        ));
    }
    if let Some(point) = entry.points.iter().find(|point| railed(point.raw)) {
        return Err(format!(
            "{sensor} point {} kg has {} V at the ADC/amplifier rail; recapture it with the input in range",
            point.expected, point.raw
        ));
    }
    Ok(())
}

/// Keep only temperature captures that still belong to a saved point or zero.
fn retain_matching_captures(
    captures: &mut Vec<TemperatureCapture>,
    channel: Option<&GenericCalibrationChannel>,
) {
    let Some(channel) = channel else {
        captures.clear();
        return;
    };
    captures.retain(|capture| {
        (capture.expected.abs() <= 1e-6 && channel.zero_raw.is_some())
            || channel
                .points
                .iter()
                .any(|point| (point.expected - capture.expected).abs() < 1e-6)
    });
}

/// A UI save is explicitly scoped to one calibration channel. Everything else
/// comes from the authoritative current file, never the client's cached copy.
#[derive(Debug, Deserialize)]
pub struct CalibrationUpdate {
    pub channel: String,
    pub calibration: LoadcellCalibrationFile,
    /// `LoadcellCalibrationFile::revision` of the document the editor loaded
    /// and edited. Required: a save without it is refused (428), a save whose
    /// revision is not the station's current one is refused as stale (409).
    #[serde(default)]
    pub revision: Option<u64>,
    /// MCP3564R reference (V) the saved KG1000/KG50 points, zero, fit and
    /// thermal correction were captured and fitted at: the `mcp_vref_v` of the
    /// document the editor loaded. Required for `ch1` and `kg50` (422 when
    /// missing); a value that is not the station's current reference is
    /// refused (409), never converted or restamped. Per-channel
    /// `fitted_mcp_vref_v` inside `calibration` is ignored: a missing one
    /// deserializes as the legacy nominal and cannot be told from a real one.
    #[serde(default)]
    pub fitted_mcp_vref_v: Option<f32>,
}

#[cfg(test)]
impl CalibrationUpdate {
    /// An editor save of `channel` made against `base` as loaded.
    pub(crate) fn based_on(
        base: &LoadcellCalibrationFile,
        channel: &str,
        calibration: LoadcellCalibrationFile,
    ) -> Self {
        Self {
            channel: channel.into(),
            calibration,
            revision: Some(base.revision),
            fitted_mcp_vref_v: Some(base.mcp_vref_v),
        }
    }
}

/// Why a calibration write was refused; the web layer maps each to a status.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateRefusal {
    /// 428: the write does not say which revision it was based on.
    RevisionRequired(String),
    /// 409: the station's calibration (revision, 50 kg input or reference)
    /// changed since the client loaded it.
    Stale(String),
    /// 422: the write does not say which MCP3564R reference its volts are in.
    ReferenceRequired(String),
    /// 409: the update itself is not acceptable (unknown channel, legacy
    /// scale, railed points, invalid thermal or noise values).
    Rejected(String),
}

impl UpdateRefusal {
    pub fn message(&self) -> &str {
        match self {
            Self::RevisionRequired(m)
            | Self::Stale(m)
            | Self::ReferenceRequired(m)
            | Self::Rejected(m) => m,
        }
    }
}

impl std::fmt::Display for UpdateRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// Load-cell inputs whose volts are scaled by the MCP3564R reference.
pub fn uses_mcp_reference(sensor_or_channel: &str) -> bool {
    matches!(sensor_or_channel, "ch1" | "kg50" | "KG1000" | "KG50")
}

/// Check that a write was made against the station's current calibration.
/// `revision` is the revision the client loaded; `vref` the reference its
/// readings were taken under, required when `needs_reference`. Messages tell
/// the operator what changed and to reload.
pub fn check_base(
    current: &LoadcellCalibrationFile,
    revision: Option<u64>,
    vref: Option<f32>,
    needs_reference: bool,
) -> Result<(), UpdateRefusal> {
    let Some(revision) = revision else {
        return Err(UpdateRefusal::RevisionRequired(
            "This client did not say which calibration revision it edited. Reload the calibration (update the UI if this repeats) and re-apply your changes.".into(),
        ));
    };
    if revision != current.revision {
        return Err(UpdateRefusal::Stale(format!(
            "Calibration changed on the station since it was loaded (loaded revision {revision}, station revision {}). Nothing was saved: reload the calibration and re-apply your changes.",
            current.revision
        )));
    }
    if needs_reference {
        let Some(vref) = vref else {
            return Err(UpdateRefusal::ReferenceRequired(
                "This save does not say which DAQ MCP3564R reference its readings were taken at, so it cannot be stored. Reload the calibration and re-apply your changes.".into(),
            ));
        };
        if vref != current.mcp_vref_v {
            return Err(UpdateRefusal::Stale(format!(
                "These readings were taken at DAQ MCP3564R reference {vref} V but the station reference is now {} V. Nothing was saved: reload the calibration and capture the points again.",
                current.mcp_vref_v
            )));
        }
    }
    Ok(())
}

pub fn merge_channel_update(
    current: &LoadcellCalibrationFile,
    update: &CalibrationUpdate,
) -> Result<LoadcellCalibrationFile, UpdateRefusal> {
    let channel = update.channel.as_str();
    let sensor = match channel {
        "ch1" => "KG1000",
        "kg50" => "KG50",
        "iadc" => "IADC",
        _ => {
            return Err(UpdateRefusal::Rejected(
                "Unknown calibration channel".into(),
            ));
        }
    };
    if update.calibration.version < CALIBRATION_VERSION {
        return Err(UpdateRefusal::Rejected(format!(
            "Calibration version {} uses the legacy raw scale; reload calibration (version {CALIBRATION_VERSION}, volts) before saving",
            update.calibration.version
        )));
    }
    check_base(
        current,
        update.revision,
        update.fitted_mcp_vref_v,
        uses_mcp_reference(channel),
    )?;
    if channel == "kg50" && update.calibration.kg50_input != current.kg50_input {
        return Err(UpdateRefusal::Stale(
            "50 kg input changed; reload calibration before saving".into(),
        ));
    }
    // Provenance: the reference the client says it fitted at (checked equal
    // to the station's above), never a value filled in here. Other channels
    // do not carry one.
    let fitted = if uses_mcp_reference(channel) {
        update.fitted_mcp_vref_v
    } else {
        None
    };
    let incoming = &update.calibration;
    let mut result = current.clone();
    // An omitted selected channel means an explicit reset. Keep an empty entry
    // so normalization cannot resurrect its old legacy slope, zero or points.
    result.extra_channels.insert(
        channel.into(),
        incoming
            .extra_channels
            .get(channel)
            .cloned()
            .unwrap_or_default(),
    );
    if let Some(entry) = result.extra_channels.get_mut(channel) {
        entry.fitted_mcp_vref_v = fitted;
    }
    result.thermal.remove(sensor);
    if let Some(value) = incoming.thermal.get(sensor) {
        let mut value = value.clone();
        value.fitted_mcp_vref_v = fitted;
        result.thermal.insert(sensor.into(), value);
    }
    result.noise.remove(sensor);
    if let Some(value) = incoming.noise.get(sensor) {
        result.noise.insert(sensor.into(), value.clone());
    }
    result.temperature_captures.remove(sensor);
    if let Some(value) = incoming.temperature_captures.get(sensor) {
        let mut captures = value.clone();
        retain_matching_captures(&mut captures, result.extra_channels.get(channel));
        if !captures.is_empty() {
            result.temperature_captures.insert(sensor.into(), captures);
        }
    }
    reject_railed_points(&result, channel, sensor).map_err(UpdateRefusal::Rejected)?;
    // Make the selected authoritative generic channel agree with legacy fields
    // before migration normalization (including explicit zero/fit removal).
    sync_extra_channels_into_legacy(&mut result);
    normalize_calibration(&mut result);
    validate_thermal(&result).map_err(UpdateRefusal::Rejected)?;
    Ok(result)
}

/// Persist a change to the station's calibration as a new revision: `cfg`
/// leaves with its revision advanced past the one it was built from (and
/// unchanged when the write fails). Every runtime writer goes through this or
/// `save_guarded`, so every write moves the revision clients edit against.
pub fn save(cfg: &mut LoadcellCalibrationFile) -> Result<(), String> {
    let previous = next_revision(cfg);
    save_at(cfg, &calibration_path()).inspect_err(|_| cfg.revision = previous)
}

/// Advance `cfg.revision`, returning the previous one.
fn next_revision(cfg: &mut LoadcellCalibrationFile) -> u64 {
    let previous = cfg.revision;
    cfg.revision = previous.wrapping_add(1);
    previous
}

#[derive(Debug)]
pub(crate) enum GuardedSaveOutcome {
    Durable,
    /// Rename completed; a failed directory sync makes crash durability unknown.
    PublishedUncertain(String),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveBoundary {
    Prepare,
    Unchanged,
    Replace,
}

pub(crate) fn save_at(cfg: &LoadcellCalibrationFile, path: &std::path::Path) -> Result<(), String> {
    match save_at_checked(cfg, path, false, |_| Ok(()))? {
        GuardedSaveOutcome::Durable => Ok(()),
        GuardedSaveOutcome::PublishedUncertain(error) => Err(error),
    }
}
/// Calibration format/backups remain identical. Only this guarded path owns
/// a unique create_new temporary, so a refusal cannot remove another writer's
/// historical fixed json.tmp file. No SDK/DISPATCH/Stop/GSE guard is involved.
/// Like `save`, a new revision; a published but uncertain write keeps it.
pub(crate) fn save_guarded(
    cfg: &mut LoadcellCalibrationFile,
    guard: impl FnMut(SaveBoundary) -> Result<(), String>,
) -> Result<GuardedSaveOutcome, String> {
    let previous = next_revision(cfg);
    save_at_checked(cfg, &calibration_path(), true, guard).inspect_err(|_| cfg.revision = previous)
}
#[cfg(test)]
type GuardedReplaceTestHook = (std::path::PathBuf, Box<dyn FnOnce() + Send>);
#[cfg(test)]
static GUARDED_REPLACE_TEST_HOOK: std::sync::Mutex<Option<GuardedReplaceTestHook>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
pub(crate) fn set_guarded_replace_test_hook(
    path: std::path::PathBuf,
    hook: impl FnOnce() + Send + 'static,
) {
    *GUARDED_REPLACE_TEST_HOOK.lock().unwrap() = Some((path, Box::new(hook)));
}
#[cfg(test)]
fn guarded_replace_test_hook(path: &std::path::Path) {
    let mut slot = GUARDED_REPLACE_TEST_HOOK.lock().unwrap();
    let hook = if slot.as_ref().is_some_and(|(owner, _)| owner == path) {
        slot.take().map(|(_, hook)| hook)
    } else {
        None
    };
    drop(slot);
    if let Some(hook) = hook {
        hook();
    }
}

struct OwnedCalibrationTemporary {
    path: std::path::PathBuf,
    remove_on_drop: bool,
}
impl Drop for OwnedCalibrationTemporary {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
fn save_at_checked(
    cfg: &LoadcellCalibrationFile,
    path: &std::path::Path,
    unique_temporary: bool,
    mut guard: impl FnMut(SaveBoundary) -> Result<(), String>,
) -> Result<GuardedSaveOutcome, String> {
    use std::io::Write;
    guard(SaveBoundary::Prepare)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all({parent:?}): {e}"))?;
    let raw =
        serde_json::to_string_pretty(cfg).map_err(|e| format!("serialize calibration: {e}"))?;
    if let Ok(previous) = std::fs::read(path) {
        if previous == raw.as_bytes() {
            guard(SaveBoundary::Unchanged)?;
            if unique_temporary {
                // A previous replaced-but-uncertain write is not made durable
                // merely by reading identical bytes on this attempt.
                confirm_existing_calibration_durability(path, parent, raw.as_bytes())?;
                guard(SaveBoundary::Unchanged)?;
            }
            return Ok(GuardedSaveOutcome::Durable);
        }
        let backups = path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("calibration_backups");
        std::fs::create_dir_all(&backups)
            .map_err(|e| format!("create calibration backups: {e}"))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let backup = backups.join(format!(
            "{}-{stamp}.json",
            path.file_stem().unwrap_or_default().to_string_lossy()
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
            .map_err(|e| format!("create calibration backup: {e}"))?;
        file.write_all(&previous)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("save calibration backup: {e}"))?;
        #[cfg(unix)]
        std::fs::File::open(&backups)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| format!("sync calibration backups: {e}"))?;
    }
    let temporary_path = if unique_temporary {
        path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            rand::random::<u128>()
        ))
    } else {
        path.with_extension("json.tmp")
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if unique_temporary {
        options.create_new(true);
    } else {
        options.create(true).truncate(true);
    }
    let mut file = options
        .open(&temporary_path)
        .map_err(|e| format!("open calibration temporary file: {e}"))?;
    let mut temporary = OwnedCalibrationTemporary {
        path: temporary_path,
        remove_on_drop: unique_temporary,
    };
    let written = file
        .write_all(raw.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("write calibration {path:?}: {e}"));
    drop(file);
    written?;
    // The only publication boundary. An expired original guard drops only
    // this successfully create_new-owned temporary; prior tare stays intact.
    #[cfg(test)]
    guarded_replace_test_hook(path);
    guard(SaveBoundary::Replace)?;
    std::fs::rename(&temporary.path, path)
        .map_err(|e| format!("replace calibration {path:?}: {e}"))?;
    temporary.remove_on_drop = false;
    #[cfg(unix)]
    if let Err(error) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        return Ok(GuardedSaveOutcome::PublishedUncertain(format!(
            "calibration file replaced but directory sync failed; persistence is uncertain: {error}"
        )));
    }
    Ok(GuardedSaveOutcome::Durable)
}

fn confirm_existing_calibration_durability(
    path: &std::path::Path,
    parent: &std::path::Path,
    expected: &[u8],
) -> Result<(), String> {
    use std::io::Read;
    let uncertain = |error| format!("matching calibration durability remains uncertain: {error}");
    let mut file = std::fs::File::open(path).map_err(uncertain)?;
    let mut observed = Vec::new();
    file.read_to_end(&mut observed).map_err(uncertain)?;
    if observed != expected {
        return Err("calibration contents changed during durability verification".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let identity = file.metadata().map_err(uncertain)?;
        let same_path = |current: &std::fs::Metadata| {
            current.dev() == identity.dev() && current.ino() == identity.ino()
        };
        if !same_path(&std::fs::metadata(path).map_err(uncertain)?) {
            return Err("calibration owner changed during durability verification".into());
        }
        file.sync_all().map_err(uncertain)?;
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(uncertain)?;
        if !same_path(&std::fs::metadata(path).map_err(uncertain)?) {
            return Err("calibration owner changed after durability verification".into());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
        Err("matching calibration durability remains uncertain: file/path identity verification is unavailable".into())
    }
}

fn points_for_channel(
    cfg: &LoadcellCalibrationFile,
    channel: &CalibrationChannel,
) -> Vec<(f64, f64)> {
    match channel {
        CalibrationChannel::Custom(key) => cfg
            .extra_channels
            .get(key)
            .map(|channel| {
                let mut points: Vec<(f64, f64)> = channel
                    .points
                    .iter()
                    .map(|p| (p.raw as f64, p.expected as f64))
                    .collect();
                if let Some(zero_raw) = channel.zero_raw {
                    points.push((zero_raw as f64, 0.0));
                }
                points
            })
            .unwrap_or_default(),
    }
}

fn channel_linear_mut<'a>(
    cfg: &'a mut LoadcellCalibrationFile,
    channel: &CalibrationChannel,
) -> &'a mut ChannelLinear {
    match channel {
        CalibrationChannel::Custom(key) => {
            &mut cfg.extra_channels.entry(key.clone()).or_default().linear
        }
    }
}

fn zero_raw_mut<'a>(
    cfg: &'a mut LoadcellCalibrationFile,
    channel: &CalibrationChannel,
) -> &'a mut Option<f32> {
    match channel {
        CalibrationChannel::Custom(key) => {
            &mut cfg.extra_channels.entry(key.clone()).or_default().zero_raw
        }
    }
}

fn fit_meta_mut<'a>(
    cfg: &'a mut LoadcellCalibrationFile,
    channel: &CalibrationChannel,
) -> &'a mut Option<FitMeta> {
    match channel {
        CalibrationChannel::Custom(key) => {
            &mut cfg.extra_channels.entry(key.clone()).or_default().fit
        }
    }
}

fn update_weights_kg(cfg: &mut LoadcellCalibrationFile) {
    let mut values: Vec<f32> = cfg
        .points_ch1
        .iter()
        .map(|p| p.kg)
        .chain(cfg.points_iadc.iter().map(|p| p.expected))
        .chain(
            cfg.extra_channels
                .values()
                .flat_map(|channel| channel.points.iter().map(|p| p.expected)),
        )
        .filter(|v| v.is_finite())
        .collect();
    values.sort_by(f32::total_cmp);
    values.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    cfg.weights_kg = values;
}

pub fn upsert_point(
    cfg: &mut LoadcellCalibrationFile,
    channel: CalibrationChannel,
    expected: f32,
    raw: f32,
) {
    match &channel {
        CalibrationChannel::Custom(key) => {
            let channel = cfg.extra_channels.entry(key.clone()).or_default();
            if let Some(p) = channel
                .points
                .iter_mut()
                .find(|p| (p.expected - expected).abs() < 1e-6)
            {
                p.raw = raw;
            } else {
                channel.points.push(CalibrationPoint { expected, raw });
            }
        }
    }
    sync_extra_channels_into_legacy(cfg);
    update_weights_kg(cfg);
}

pub fn capture_zero(cfg: &mut LoadcellCalibrationFile, sensor_id: &str, raw: f32) {
    let channel = CalibrationChannel::from_str(sensor_id);
    *zero_raw_mut(cfg, &channel) = Some(raw);
    sync_extra_channels_into_legacy(cfg);
}

pub fn capture_span(cfg: &mut LoadcellCalibrationFile, sensor_id: &str, raw: f32, known_kg: f32) {
    let channel = CalibrationChannel::from_str(sensor_id);
    upsert_point(cfg, channel.clone(), known_kg, raw);
    let mode = if zero_raw(&channel, cfg).is_some() {
        FitMode::LinearZero
    } else {
        FitMode::Linear
    };
    let _ = refit_channel(cfg, channel, mode);
}

fn zero_raw(channel: &CalibrationChannel, cfg: &LoadcellCalibrationFile) -> Option<f32> {
    match channel {
        CalibrationChannel::Custom(key) => cfg.extra_channels.get(key).and_then(|c| c.zero_raw),
    }
}

fn fit_line(xs: &[f64], ys: &[f64]) -> Result<(f64, f64), String> {
    let n = xs.len() as f64;
    let sx: f64 = xs.iter().sum();
    let sy: f64 = ys.iter().sum();
    let sxx: f64 = xs.iter().map(|x| x * x).sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let denom = n * sxx - sx * sx;
    if denom.abs() < 1e-18 {
        return Err("degenerate points for linear fit".to_string());
    }
    let m = (n * sxy - sx * sy) / denom;
    let b = (sy - m * sx) / n;
    Ok((m, b))
}

fn fit_line_through_zero(xs: &[f64], ys: &[f64]) -> Result<f64, String> {
    let denom: f64 = xs.iter().map(|x| x * x).sum();
    if denom.abs() < 1e-18 {
        return Err("degenerate points for linear-zero fit".to_string());
    }
    Ok(xs.iter().zip(ys).map(|(x, y)| x * y).sum::<f64>() / denom)
}

fn fit_poly2(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64), String> {
    let n = xs.len() as f64;
    let sx: f64 = xs.iter().sum();
    let sx2: f64 = xs.iter().map(|x| x * x).sum();
    let sx3: f64 = xs.iter().map(|x| x * x * x).sum();
    let sx4: f64 = xs.iter().map(|x| x * x * x * x).sum();
    let sy: f64 = ys.iter().sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let sx2y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * y).sum();

    let a11 = sx4;
    let a12 = sx3;
    let a13 = sx2;
    let a21 = sx3;
    let mut a22 = sx2;
    let mut a23 = sx;
    let a31 = sx2;
    let mut a32 = sx;
    let mut a33 = n;
    let b1 = sx2y;
    let mut b2 = sxy;
    let mut b3 = sy;

    if a11.abs() < 1e-18 {
        return Err("degenerate points for poly2 fit".to_string());
    }
    let f21 = a21 / a11;
    let f31 = a31 / a11;
    a22 -= f21 * a12;
    a23 -= f21 * a13;
    b2 -= f21 * b1;
    a32 -= f31 * a12;
    a33 -= f31 * a13;
    b3 -= f31 * b1;

    if a22.abs() < 1e-18 {
        return Err("degenerate points for poly2 fit".to_string());
    }
    let f32 = a32 / a22;
    a33 -= f32 * a23;
    b3 -= f32 * b2;
    if a33.abs() < 1e-18 {
        return Err("degenerate points for poly2 fit".to_string());
    }

    let c = b3 / a33;
    let b = (b2 - a23 * c) / a22;
    let a = (b1 - a12 * b - a13 * c) / a11;
    Ok((a, b, c))
}

fn fit_poly2_through_zero(xs: &[f64], ys: &[f64]) -> Result<(f64, f64), String> {
    let sx2: f64 = xs.iter().map(|x| x * x).sum();
    let sx3: f64 = xs.iter().map(|x| x * x * x).sum();
    let sx4: f64 = xs.iter().map(|x| x * x * x * x).sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let sx2y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * y).sum();
    let det = sx4 * sx2 - sx3 * sx3;
    if det.abs() < 1e-18 {
        return Err("degenerate points for poly2-zero fit".to_string());
    }
    let a = (sx2y * sx2 - sxy * sx3) / det;
    let b = (sx4 * sxy - sx3 * sx2y) / det;
    Ok((a, b))
}

fn solve_linear_system(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> Result<Vec<f64>, String> {
    let n = a.len();
    if n == 0 || b.len() != n || a.iter().any(|row| row.len() != n) {
        return Err("invalid linear system dimensions".to_string());
    }
    for i in 0..n {
        let mut pivot = i;
        let mut max_abs = a[i][i].abs();
        for (r, row) in a.iter().enumerate().skip(i + 1) {
            let v = row[i].abs();
            if v > max_abs {
                max_abs = v;
                pivot = r;
            }
        }
        if max_abs < 1e-18 {
            return Err("degenerate system".to_string());
        }
        if pivot != i {
            a.swap(i, pivot);
            b.swap(i, pivot);
        }
        let pivot_val = a[i][i];
        for item in a[i].iter_mut().skip(i) {
            *item /= pivot_val;
        }
        b[i] /= pivot_val;
        for r in 0..n {
            if r == i {
                continue;
            }
            let factor = a[r][i];
            if factor.abs() < 1e-18 {
                continue;
            }
            let pivot_tail = a[i][i..].to_vec();
            for (dest, pivot_entry) in a[r].iter_mut().skip(i).zip(pivot_tail.iter()) {
                *dest -= factor * *pivot_entry;
            }
            b[r] -= factor * b[i];
        }
    }
    Ok(b)
}

fn fit_poly3(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64, f64), String> {
    let sx: f64 = xs.iter().sum();
    let sx2: f64 = xs.iter().map(|x| x * x).sum();
    let sx3: f64 = xs.iter().map(|x| x * x * x).sum();
    let sx4: f64 = xs.iter().map(|x| x * x * x * x).sum();
    let sx5: f64 = xs.iter().map(|x| x * x * x * x * x).sum();
    let sx6: f64 = xs.iter().map(|x| x * x * x * x * x * x).sum();
    let sy: f64 = ys.iter().sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let sx2y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * y).sum();
    let sx3y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * x * y).sum();

    let a = vec![
        vec![sx6, sx5, sx4, sx3],
        vec![sx5, sx4, sx3, sx2],
        vec![sx4, sx3, sx2, sx],
        vec![sx3, sx2, sx, xs.len() as f64],
    ];
    let b = vec![sx3y, sx2y, sxy, sy];
    let sol = solve_linear_system(a, b)?;
    Ok((sol[0], sol[1], sol[2], sol[3]))
}

fn fit_poly3_through_zero(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64), String> {
    let sx2: f64 = xs.iter().map(|x| x * x).sum();
    let sx3: f64 = xs.iter().map(|x| x * x * x).sum();
    let sx4: f64 = xs.iter().map(|x| x * x * x * x).sum();
    let sx5: f64 = xs.iter().map(|x| x * x * x * x * x).sum();
    let sx6: f64 = xs.iter().map(|x| x * x * x * x * x * x).sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let sx2y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * y).sum();
    let sx3y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * x * y).sum();

    let a = vec![
        vec![sx6, sx5, sx4],
        vec![sx5, sx4, sx3],
        vec![sx4, sx3, sx2],
    ];
    let b = vec![sx3y, sx2y, sxy];
    let sol = solve_linear_system(a, b)?;
    Ok((sol[0], sol[1], sol[2]))
}

fn fit_poly_degree(xs: &[f64], ys: &[f64], degree: usize) -> Result<Vec<f64>, String> {
    if xs.len() <= degree {
        return Err(format!(
            "need at least {} points for poly{degree} fit",
            degree + 1
        ));
    }
    let n = degree + 1;
    let mut a = vec![vec![0.0; n]; n];
    let mut b = vec![0.0; n];
    for (row, row_values) in a.iter_mut().enumerate().take(n) {
        for (col, slot) in row_values.iter_mut().enumerate().take(n) {
            let power = (2 * degree).saturating_sub(row + col) as i32;
            *slot = xs.iter().map(|x| x.powi(power)).sum();
        }
        let power = degree.saturating_sub(row) as i32;
        b[row] = xs.iter().zip(ys).map(|(x, y)| x.powi(power) * y).sum();
    }
    solve_linear_system(a, b)
}

fn fit_poly4(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64, f64, f64), String> {
    let sol = fit_poly_degree(xs, ys, 4)?;
    Ok((sol[0], sol[1], sol[2], sol[3], sol[4]))
}

fn fit_poly4_through_zero(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64, f64), String> {
    if xs.len() < 4 {
        return Err("need at least 4 points for poly4-zero fit".to_string());
    }
    let a = vec![
        vec![
            xs.iter().map(|x| x.powi(8)).sum(),
            xs.iter().map(|x| x.powi(7)).sum(),
            xs.iter().map(|x| x.powi(6)).sum(),
            xs.iter().map(|x| x.powi(5)).sum(),
        ],
        vec![
            xs.iter().map(|x| x.powi(7)).sum(),
            xs.iter().map(|x| x.powi(6)).sum(),
            xs.iter().map(|x| x.powi(5)).sum(),
            xs.iter().map(|x| x.powi(4)).sum(),
        ],
        vec![
            xs.iter().map(|x| x.powi(6)).sum(),
            xs.iter().map(|x| x.powi(5)).sum(),
            xs.iter().map(|x| x.powi(4)).sum(),
            xs.iter().map(|x| x.powi(3)).sum(),
        ],
        vec![
            xs.iter().map(|x| x.powi(5)).sum(),
            xs.iter().map(|x| x.powi(4)).sum(),
            xs.iter().map(|x| x.powi(3)).sum(),
            xs.iter().map(|x| x.powi(2)).sum(),
        ],
    ];
    let b = vec![
        xs.iter().zip(ys).map(|(x, y)| x.powi(4) * y).sum(),
        xs.iter().zip(ys).map(|(x, y)| x.powi(3) * y).sum(),
        xs.iter().zip(ys).map(|(x, y)| x.powi(2) * y).sum(),
        xs.iter().zip(ys).map(|(x, y)| x * y).sum(),
    ];
    let sol = solve_linear_system(a, b)?;
    Ok((sol[0], sol[1], sol[2], sol[3]))
}

fn sse_line(xs: &[f64], ys: &[f64], m: f64, b: f64) -> f64 {
    xs.iter()
        .zip(ys)
        .map(|(x, y)| {
            let e = y - (m * x + b);
            e * e
        })
        .sum()
}

fn sse_poly2(xs: &[f64], ys: &[f64], a: f64, b: f64, c: f64) -> f64 {
    xs.iter()
        .zip(ys)
        .map(|(x, y)| {
            let e = y - (a * x * x + b * x + c);
            e * e
        })
        .sum()
}

fn sse_poly3(xs: &[f64], ys: &[f64], a: f64, b: f64, c: f64, d: f64) -> f64 {
    xs.iter()
        .zip(ys)
        .map(|(x, y)| {
            let e = y - (a * x * x * x + b * x * x + c * x + d);
            e * e
        })
        .sum()
}

fn sse_poly4(xs: &[f64], ys: &[f64], a: f64, b: f64, c: f64, d: f64, e0: f64) -> f64 {
    xs.iter()
        .zip(ys)
        .map(|(x, y)| {
            let e = y - (a * x.powi(4) + b * x.powi(3) + c * x * x + d * x + e0);
            e * e
        })
        .sum()
}

fn aic(sse: f64, n: usize, k: usize) -> f64 {
    if n == 0 {
        return f64::INFINITY;
    }
    let s = sse.max(1e-18);
    (n as f64) * (s / n as f64).ln() + 2.0 * (k as f64)
}

pub fn refit_channel(
    cfg: &mut LoadcellCalibrationFile,
    channel: CalibrationChannel,
    mode: FitMode,
) -> Result<(), String> {
    let pts = points_for_channel(cfg, &channel);
    if pts.len() < 2 {
        return Err("need at least 2 points".to_string());
    }

    let xs: Vec<f64> = pts.iter().map(|(x, _)| *x).collect();
    let ys: Vec<f64> = pts.iter().map(|(_, y)| *y).collect();
    let zero_hint = zero_raw(&channel, cfg)
        .map(|v| v as f64)
        .or_else(|| pts.iter().find(|(_, y)| y.abs() < 1e-9).map(|(x, _)| *x));

    let mut candidates: Vec<(FitMode, f64)> = Vec::new();

    let (lin_m, lin_b) = fit_line(&xs, &ys)?;
    candidates.push((
        FitMode::Linear,
        aic(sse_line(&xs, &ys, lin_m, lin_b), xs.len(), 2),
    ));

    let mut lin0_m = None;
    if let Some(x0) = zero_hint {
        let xs_shift: Vec<f64> = xs.iter().map(|x| x - x0).collect();
        let m = fit_line_through_zero(&xs_shift, &ys)?;
        lin0_m = Some((m, x0));
        candidates.push((
            FitMode::LinearZero,
            aic(sse_line(&xs_shift, &ys, m, 0.0), xs_shift.len(), 1),
        ));
    }

    let mut poly2 = None;
    if xs.len() >= 3 {
        let (a, b, c) = fit_poly2(&xs, &ys)?;
        poly2 = Some((a, b, c));
        candidates.push((
            FitMode::Poly2,
            aic(sse_poly2(&xs, &ys, a, b, c), xs.len(), 3),
        ));
    }

    let mut poly2_zero = None;
    if let Some(x0) = zero_hint
        && xs.len() >= 2
    {
        let xs_shift: Vec<f64> = xs.iter().map(|x| x - x0).collect();
        let (a, b) = fit_poly2_through_zero(&xs_shift, &ys)?;
        poly2_zero = Some((a, b, x0));
        candidates.push((
            FitMode::Poly2Zero,
            aic(sse_poly2(&xs_shift, &ys, a, b, 0.0), xs_shift.len(), 2),
        ));
    }

    let mut poly3 = None;
    if xs.len() >= 4 {
        let (a, b, c, d) = fit_poly3(&xs, &ys)?;
        poly3 = Some((a, b, c, d));
        candidates.push((
            FitMode::Poly3,
            aic(sse_poly3(&xs, &ys, a, b, c, d), xs.len(), 4),
        ));
    }

    let mut poly3_zero = None;
    if let Some(x0) = zero_hint
        && xs.len() >= 3
    {
        let xs_shift: Vec<f64> = xs.iter().map(|x| x - x0).collect();
        let (a, b, c) = fit_poly3_through_zero(&xs_shift, &ys)?;
        poly3_zero = Some((a, b, c, x0));
        candidates.push((
            FitMode::Poly3Zero,
            aic(sse_poly3(&xs_shift, &ys, a, b, c, 0.0), xs_shift.len(), 3),
        ));
    }

    let mut poly4 = None;
    if xs.len() >= 5 {
        let (a, b, c, d, e) = fit_poly4(&xs, &ys)?;
        poly4 = Some((a, b, c, d, e));
        candidates.push((
            FitMode::Poly4,
            aic(sse_poly4(&xs, &ys, a, b, c, d, e), xs.len(), 5),
        ));
    }

    let mut poly4_zero = None;
    if let Some(x0) = zero_hint
        && xs.len() >= 4
    {
        let xs_shift: Vec<f64> = xs.iter().map(|x| x - x0).collect();
        let (a, b, c, d) = fit_poly4_through_zero(&xs_shift, &ys)?;
        poly4_zero = Some((a, b, c, d, x0));
        candidates.push((
            FitMode::Poly4Zero,
            aic(
                sse_poly4(&xs_shift, &ys, a, b, c, d, 0.0),
                xs_shift.len(),
                4,
            ),
        ));
    }

    let chosen = if mode == FitMode::Best {
        candidates
            .iter()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(m, _)| *m)
            .ok_or_else(|| "no fit candidates".to_string())?
    } else {
        mode
    };

    match chosen {
        FitMode::Best => unreachable!(),
        FitMode::Linear => {
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(lin_m as f32);
            lin_slot.b = Some(lin_b as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("linear".to_string()),
                x0: None,
                ..FitMeta::default()
            });
        }
        FitMode::LinearZero => {
            let (m, x0) = lin0_m.ok_or_else(|| "linear_zero fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(m as f32);
            lin_slot.b = Some((-m * x0) as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("linear".to_string()),
                x0: Some(x0 as f32),
                ..FitMeta::default()
            });
        }
        FitMode::Poly2 => {
            let (a, b, c) = poly2.ok_or_else(|| "poly2 fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(b as f32);
            lin_slot.b = Some(c as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly2".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: None,
                x0: None,
                ..FitMeta::default()
            });
        }
        FitMode::Poly2Zero => {
            let (a, b, x0) = poly2_zero.ok_or_else(|| "poly2_zero fit unavailable".to_string())?;
            let m_lin = a + b;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(m_lin as f32);
            lin_slot.b = Some((-m_lin * x0) as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly2".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(0.0),
                d: Some(0.0),
                x0: Some(x0 as f32),
                ..FitMeta::default()
            });
        }
        FitMode::Poly3 => {
            let (a, b, c, d) = poly3.ok_or_else(|| "poly3 fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(c as f32);
            lin_slot.b = Some(d as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly3".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: Some(d as f32),
                x0: None,
                ..FitMeta::default()
            });
        }
        FitMode::Poly3Zero => {
            let (a, b, c, x0) =
                poly3_zero.ok_or_else(|| "poly3_zero fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(c as f32);
            lin_slot.b = Some((-c * x0) as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly3".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: Some(0.0),
                x0: Some(x0 as f32),
                ..FitMeta::default()
            });
        }
        FitMode::Poly4 => {
            let (a, b, c, d, e) = poly4.ok_or_else(|| "poly4 fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(d as f32);
            lin_slot.b = Some(e as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly4".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: Some(d as f32),
                e: Some(e as f32),
                x0: None,
            });
        }
        FitMode::Poly4Zero => {
            let (a, b, c, d, x0) =
                poly4_zero.ok_or_else(|| "poly4_zero fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(d as f32);
            lin_slot.b = Some((-d * x0) as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly4".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: Some(d as f32),
                e: Some(0.0),
                x0: Some(x0 as f32),
            });
        }
    }
    sync_extra_channels_into_legacy(cfg);
    Ok(())
}

fn eval_channel_base(linear: &ChannelLinear, fit: Option<&FitMeta>, raw: f32) -> Option<f32> {
    let fit_type = fit.and_then(|f| f.fit_type.as_deref());
    if let Some(meta) = fit {
        let x = raw - meta.x0.unwrap_or(0.0);
        if fit_type == Some("poly4") {
            let a = meta.a?;
            let b = meta.b?;
            let c = meta.c.unwrap_or(0.0);
            let d = meta.d.unwrap_or(0.0);
            let e = meta.e.unwrap_or(0.0);
            return Some(a * x.powi(4) + b * x.powi(3) + c * x * x + d * x + e);
        }
        if fit_type == Some("poly3") {
            let a = meta.a?;
            let b = meta.b?;
            let c = meta.c.unwrap_or(0.0);
            let d = meta.d.unwrap_or(0.0);
            return Some(a * x * x * x + b * x * x + c * x + d);
        }
        if fit_type == Some("poly2") {
            let a = meta.a?;
            let b = meta.b?;
            let c = meta.c.unwrap_or(0.0);
            return Some(a * x * x + b * x + c);
        }
    }
    let m = linear.m?;
    let b = linear.b.unwrap_or(0.0);
    Some(m * raw + b)
}

fn eval_channel_with_zero(
    linear: &ChannelLinear,
    fit: Option<&FitMeta>,
    zero_raw: Option<f32>,
    raw: f32,
) -> Option<f32> {
    let base = eval_channel_base(linear, fit, raw)?;
    let zero_offset = zero_raw
        .and_then(|zero| eval_channel_base(linear, fit, zero))
        .unwrap_or(0.0);
    Some(base - zero_offset)
}

fn calibrated_channel_value(
    cfg: &LoadcellCalibrationFile,
    channel_key: &str,
    raw: f32,
) -> Option<f32> {
    match channel_key {
        "ch1" => eval_channel_with_zero(&cfg.ch1, cfg.ch1_fit.as_ref(), cfg.ch1_zero_raw, raw),
        "iadc" => eval_channel_with_zero(&cfg.iadc, cfg.iadc_fit.as_ref(), cfg.iadc_zero_raw, raw),
        _ => cfg.extra_channels.get(channel_key).and_then(|channel| {
            eval_channel_with_zero(&channel.linear, channel.fit.as_ref(), channel.zero_raw, raw)
        }),
    }
}

pub fn calibrated_weight_kg(
    cfg: &LoadcellCalibrationFile,
    sensor_id: &str,
    raw: f32,
) -> Option<f32> {
    match sensor_id {
        "KG1000" => calibrated_channel_value(cfg, "ch1", raw),
        "KG50" => calibrated_channel_value(cfg, "kg50", raw).or_else(|| {
            (cfg.kg50_input == Kg50Input::Amp2 && !cfg.extra_channels.contains_key("kg50"))
                .then_some(raw)
        }),
        _ => None,
    }
}

pub fn calibrated_sensor_value(
    cfg: &LoadcellCalibrationFile,
    sensor_id: &str,
    raw: f32,
) -> Option<f32> {
    match sensor_id {
        RAW_LOADCELL_DATA_TYPE_1000KG | RAW_LOADCELL_DATA_TYPE_50KG => {
            calibrated_weight_kg(cfg, sensor_id, raw)
        }
        RAW_PRESSURE_TRANSDUCER_DATA_TYPE => calibrated_channel_value(cfg, "iadc", raw),
        _ => None,
    }
}

/// Polynomial coefficients shared with DAQ SD logging: c0..c4, x0, tare.
pub fn kg50_daq_coefficients(cfg: &LoadcellCalibrationFile) -> Result<[f32; 7], String> {
    let Some(channel) = cfg.extra_channels.get("kg50") else {
        return Ok([0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    };
    let mut c = [0.0; 7];
    let fit = channel.fit.as_ref();
    let degree = match fit.and_then(|f| f.fit_type.as_deref()) {
        Some("poly4") => 4,
        Some("poly3") => 3,
        Some("poly2") => 2,
        _ => 1,
    };
    if degree == 1 {
        c[0] = channel.linear.b.unwrap_or(0.0);
        c[1] = channel.linear.m.unwrap_or(1.0);
    } else if let Some(fit) = fit {
        let terms = [fit.a, fit.b, fit.c, fit.d, fit.e];
        if terms[0].is_none() || terms[1].is_none() {
            return Err("50 kg polynomial calibration is incomplete".into());
        }
        for i in 0..=degree {
            c[degree - i] = terms[i].unwrap_or(0.0);
        }
        c[5] = fit.x0.unwrap_or(0.0);
    }
    if let Some(zero) = channel.zero_raw {
        c[6] = eval_channel_base(&channel.linear, channel.fit.as_ref(), zero)
            .ok_or("50 kg tare calibration is incomplete")?;
    }
    if !c.iter().all(|v| v.is_finite()) {
        return Err("50 kg calibration contains a non-finite coefficient".into());
    }
    Ok(c)
}

pub fn active_fill_target_mass_kg(cfg: &FillTargetsConfig, flight_state: FlightState) -> f32 {
    let target_mass_kg = if matches!(
        flight_state,
        FlightState::PreFill | FlightState::FillTest | FlightState::NitrogenFill
    ) {
        cfg.nitrogen.target_mass_kg
    } else {
        cfg.nitrous.target_mass_kg
    };
    normalized_mass_target(target_mass_kg)
}

pub fn fill_percent(target_mass_kg: f32, weight_kg: f32) -> f32 {
    ((weight_kg / normalized_mass_target(target_mass_kg)) * 100.0).clamp(0.0, 100.0)
}

fn normalized_mass_target(target_mass_kg: f32) -> f32 {
    if target_mass_kg.abs() < 0.0001 {
        if target_mass_kg.is_sign_negative() {
            -0.0001
        } else {
            0.0001
        }
    } else {
        target_mass_kg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kg50_calibration_is_independent_and_matches_daq_polynomial_with_tare() {
        let mut cfg = LoadcellCalibrationFile::default();
        assert_eq!(calibrated_weight_kg(&cfg, "KG50", 2.0), Some(2.0));
        cfg.extra_channels.insert(
            "kg50".into(),
            GenericCalibrationChannel {
                linear: ChannelLinear {
                    m: Some(3.0),
                    b: Some(4.0),
                },
                zero_raw: Some(2.0),
                ..Default::default()
            },
        );
        assert_eq!(calibrated_weight_kg(&cfg, "KG50", 5.0), Some(9.0));
        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 5.0), Some(5.0));
        for degree in 1..=4 {
            cfg.extra_channels.get_mut("kg50").unwrap().fit = Some(FitMeta {
                fit_type: Some(if degree == 1 {
                    "linear".into()
                } else {
                    format!("poly{degree}")
                }),
                a: Some(0.5),
                b: Some(-2.0),
                c: Some(3.0),
                d: Some(4.0),
                e: Some(1.0),
                x0: Some(1.0),
            });
            let c = kg50_daq_coefficients(&cfg).unwrap();
            for raw in [-3.0, 0.0, 2.0, 5.0] {
                let x = raw - c[5];
                let sd = ((((c[4] * x + c[3]) * x + c[2]) * x + c[1]) * x + c[0]) - c[6];
                assert_eq!(Some(sd), calibrated_weight_kg(&cfg, "KG50", raw));
            }
        }
        let saved = serde_json::to_string(&cfg).unwrap();
        let restored = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            kg50_daq_coefficients(&cfg),
            kg50_daq_coefficients(&restored)
        );
    }

    #[test]
    fn captured_zero_shifts_linear_output_without_refit() {
        let mut cfg = LoadcellCalibrationFile::default();
        cfg.extra_channels.insert(
            "ch1".to_string(),
            GenericCalibrationChannel {
                linear: ChannelLinear {
                    m: Some(2.0),
                    b: Some(1.0),
                },
                ..GenericCalibrationChannel::default()
            },
        );
        sync_extra_channels_into_legacy(&mut cfg);

        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 10.0), Some(21.0));

        capture_zero(&mut cfg, "ch1", 10.0);

        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 10.0), Some(0.0));
        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 9.0), Some(-2.0));
        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 12.0), Some(4.0));
    }

    #[test]
    fn reversed_load_readings_are_not_clipped_at_132_kg() {
        // Coefficients reconstructed from the recording; mass must remain
        // linear outside its observed -132.95 kg minimum. Only fill percentage
        // is intentionally restricted to 0..100, never the measured mass.
        let cfg = LoadcellCalibrationFile {
            ch1: ChannelLinear {
                m: Some(9977.795),
                b: Some(-147.32314),
            },
            ..LoadcellCalibrationFile::default()
        };
        let floor = calibrated_weight_kg(&cfg, "KG1000", 0.0014401439).unwrap();
        assert!((floor + 132.95367).abs() < 0.001);
        assert!(calibrated_weight_kg(&cfg, "KG1000", 0.0).unwrap() < -147.0);
        assert!(calibrated_weight_kg(&cfg, "KG1000", -0.01).unwrap() < -247.0);
        assert!(calibrated_weight_kg(&cfg, "KG1000", 0.04).unwrap() > 251.0);
    }

    #[test]
    fn captured_zero_shifts_polynomial_output_without_refit() {
        let mut cfg = LoadcellCalibrationFile::default();
        cfg.extra_channels.insert(
            "ch1".to_string(),
            GenericCalibrationChannel {
                fit: Some(FitMeta {
                    fit_type: Some("poly2".to_string()),
                    a: Some(1.0),
                    b: Some(0.0),
                    c: Some(5.0),
                    ..FitMeta::default()
                }),
                ..GenericCalibrationChannel::default()
            },
        );
        sync_extra_channels_into_legacy(&mut cfg);

        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 3.0), Some(14.0));

        capture_zero(&mut cfg, "ch1", 3.0);

        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 3.0), Some(0.0));
        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 2.0), Some(-5.0));
        assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 4.0), Some(7.0));
    }
}

/// ADC die temperature is a proxy. Fit only unloaded, thermally settled samples.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ThermalCalibration {
    pub reference_c: f32,
    pub raw_per_c: f32,
    #[serde(default)]
    pub points: Vec<[f32; 2]>, // [temperature C, unloaded raw]
    /// MCP3564R reference (V) `raw_per_c` and `points` are expressed in; see
    /// `GenericCalibrationChannel::fitted_mcp_vref_v`.
    #[serde(
        default = "mcp_reference::legacy_fitted",
        skip_serializing_if = "Option::is_none"
    )]
    pub fitted_mcp_vref_v: Option<f32>,
}

fn thermal_key(sensor: &str) -> &str {
    match sensor {
        "ch1" | "KG1000" => "KG1000",
        "kg50" => "KG50",
        _ => sensor,
    }
}

pub fn temperature_corrected_raw(
    cfg: &LoadcellCalibrationFile,
    sensor: &str,
    raw: f32,
    temperature: Option<f32>,
) -> Option<f32> {
    if !raw.is_finite() {
        return None;
    }
    let Some(t) = cfg.thermal.get(thermal_key(sensor)) else {
        return Some(raw);
    };
    if t.raw_per_c == 0.0 {
        return Some(raw);
    }
    let temperature = temperature.filter(|t| t.is_finite() && (-40.0..=125.0).contains(t))?;
    let value = raw - t.raw_per_c * (temperature - t.reference_c);
    value.is_finite().then_some(value)
}

pub fn validate_thermal(cfg: &LoadcellCalibrationFile) -> Result<(), String> {
    for (sensor, n) in &cfg.noise {
        if !matches!(sensor.as_str(), "KG1000" | "KG50")
            || !n.tau_ms.is_finite()
            || !(0.0..=2000.0).contains(&n.tau_ms)
            || !n.sigma_raw.is_finite()
            || n.sigma_raw < 0.
            || !n.residual_sigma_raw.is_finite()
            || n.residual_sigma_raw < 0.
        {
            return Err("Invalid load-cell noise/filter calibration".into());
        }
    }
    for (sensor, t) in &cfg.thermal {
        if !matches!(sensor.as_str(), "KG1000" | "KG50")
            || !t.reference_c.is_finite()
            || !(-40.0..=125.0).contains(&t.reference_c)
            || !t.raw_per_c.is_finite()
            || t.points.len() > 64
            || t.points
                .iter()
                .any(|p| !p[0].is_finite() || !(-40.0..=125.0).contains(&p[0]) || !p[1].is_finite())
        {
            return Err("Invalid load-cell thermal calibration".into());
        }
    }
    Ok(())
}

pub fn capture_thermal_zero(
    cfg: &mut LoadcellCalibrationFile,
    sensor: &str,
    raw: f32,
    temperature: f32,
) -> Result<(), String> {
    let sensor = thermal_key(sensor);
    if !matches!(sensor, "KG1000" | "KG50")
        || !raw.is_finite()
        || !temperature.is_finite()
        || !(-40.0..=125.0).contains(&temperature)
    {
        return Err("Invalid thermal zero sample".into());
    }
    let mut t = cfg.thermal.get(sensor).cloned().unwrap_or_default();
    if t.points.len() >= 64 {
        return Err("At most 64 thermal points are supported".into());
    }
    t.points.push([temperature, raw]);
    // The caller checked the sample was taken under the station's reference
    // (web::capture_thermal_zero); the points are in it.
    t.fitted_mcp_vref_v = Some(cfg.mcp_vref_v);
    // Keep the saved correction/reference while accumulating an inconclusive fit.
    if !cfg.thermal.contains_key(sensor) {
        t.reference_c = temperature;
    }
    let points: Vec<_> = t
        .points
        .iter()
        .map(|p| [p[0] as f64, p[1] as f64])
        .collect();
    let quality = crate::thermal_fit::assess(&points);
    if quality.ready {
        t.raw_per_c = quality.slope as f32;
        if !t.raw_per_c.is_finite() {
            return Err("Thermal fit overflow".into());
        }
    }
    cfg.thermal.insert(sensor.into(), t);
    Ok(())
}

pub fn recent_adc_temperature<'a>(
    rows: impl DoubleEndedIterator<Item = &'a crate::types::TelemetryRow>,
    sender: &str,
    now_ms: i64,
) -> Option<f32> {
    rows.rev()
        .find(|row| {
            row.data_type == "DAQ_ADC_TEMPERATURE"
                && row.sender_id == sender
                && row.timestamp_ms <= now_ms
                && now_ms.saturating_sub(row.timestamp_ms) <= 2000
        })
        .and_then(|row| row.values.first().copied().flatten())
        .filter(|v| v.is_finite() && (-40.0..=125.0).contains(v))
}

#[cfg(test)]
mod thermal_tests {
    use super::*;
    #[test]
    fn inconclusive_points_preserve_existing_correction_and_small_span_can_fit() {
        let mut cfg = LoadcellCalibrationFile::default();
        cfg.thermal.insert(
            "KG1000".into(),
            ThermalCalibration {
                reference_c: 20.,
                raw_per_c: 0.02,
                points: vec![],
                fitted_mcp_vref_v: None,
            },
        );
        for i in 0..5 {
            capture_thermal_zero(
                &mut cfg,
                "KG1000",
                0.2 + i as f32 * 0.001,
                30. + i as f32 * 0.1,
            )
            .unwrap();
            assert_eq!(cfg.thermal["KG1000"].reference_c, 20.);
            assert_eq!(cfg.thermal["KG1000"].raw_per_c, 0.02);
        }
        capture_thermal_zero(&mut cfg, "KG1000", 0.205, 30.5).unwrap();
        assert_eq!(cfg.thermal["KG1000"].points.len(), 6);
        assert!((cfg.thermal["KG1000"].raw_per_c - 0.01).abs() < 1e-6);
        assert_eq!(cfg.thermal["KG1000"].reference_c, 20.);
    }
    #[test]
    fn fit_corrects_both_directions_and_requires_temperature() {
        let mut cfg = LoadcellCalibrationFile::default();
        assert_eq!(
            temperature_corrected_raw(&cfg, "KG1000", 12.0, None),
            Some(12.0)
        );
        capture_thermal_zero(&mut cfg, "KG1000", 10.0, 20.0).unwrap();
        for i in 1..=5 {
            capture_thermal_zero(
                &mut cfg,
                "KG1000",
                10.0 + i as f32 * 0.4,
                20.0 + i as f32 * 2.,
            )
            .unwrap();
        }
        assert_eq!(
            temperature_corrected_raw(&cfg, "ch1", 12.0, Some(30.0)),
            Some(10.0)
        );
        assert_eq!(
            temperature_corrected_raw(&cfg, "KG1000", 8.0, Some(10.0)),
            Some(10.0)
        );
        assert_eq!(temperature_corrected_raw(&cfg, "KG1000", 12.0, None), None);
        assert_eq!(
            temperature_corrected_raw(&cfg, "KG50", 12.0, None),
            Some(12.0)
        );
        assert!(capture_thermal_zero(&mut cfg, "KG50", f32::NAN, 20.0).is_err());
        let restored: LoadcellCalibrationFile =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!((restored.thermal["KG1000"].raw_per_c - 0.2).abs() < 1e-6);
    }
    #[test]
    fn freshness_and_sender_are_required() {
        let rows = [crate::types::TelemetryRow {
            timestamp_ms: 1000,
            data_type: "DAQ_ADC_TEMPERATURE".into(),
            sender_id: "SD_CARD".into(),
            values: vec![Some(25.0)],
            over_range: 0,
            over_range_low: 0,
        }];
        assert_eq!(
            recent_adc_temperature(rows.iter(), "SD_CARD", 2000),
            Some(25.0)
        );
        assert_eq!(recent_adc_temperature(rows.iter(), "OTHER", 2000), None);
        assert_eq!(recent_adc_temperature(rows.iter(), "SD_CARD", 3001), None);
        assert_eq!(recent_adc_temperature(rows.iter(), "SD_CARD", 999), None);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemperatureCapture {
    pub expected: f32,
    pub raw: f32,
    pub temperature_c: Option<f32>,
}

pub fn record_capture_temperature(
    cfg: &mut LoadcellCalibrationFile,
    sensor: &str,
    expected: f32,
    raw: f32,
    temperature_c: Option<f32>,
) {
    let points = cfg
        .temperature_captures
        .entry(thermal_key(sensor).into())
        .or_default();
    points.retain(|p| (p.expected - expected).abs() >= 1e-6);
    points.push(TemperatureCapture {
        expected,
        raw,
        temperature_c,
    });
}

#[cfg(test)]
mod temperature_capture_tests {
    use super::*;
    #[test]
    fn only_a_daq_report_stream_proves_the_scanned_input() {
        assert_eq!(
            reported_kg50_input("KG50", &[Some(0.1)]),
            Some(Kg50Input::Amp2)
        );
        assert_eq!(
            reported_kg50_input("DAQ_KG50_SELECTED", &[Some(1.0), Some(0.1)]),
            Some(Kg50Input::P6Differential)
        );
        assert_eq!(
            reported_kg50_input("DAQ_KG50_SELECTED", &[Some(2.0), Some(0.1)]),
            None
        );
        assert_eq!(reported_kg50_input("KG1000", &[Some(0.1)]), None);
    }
    #[test]
    fn calibration_keeps_temperature_and_legacy_json_loads() {
        let mut cfg = LoadcellCalibrationFile::default();
        record_capture_temperature(&mut cfg, "ch1", 0., 0.01, Some(24.));
        record_capture_temperature(&mut cfg, "ch1", 10., 0.04, Some(25.));
        let saved: LoadcellCalibrationFile =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(
            saved.temperature_captures["KG1000"][0].temperature_c,
            Some(24.)
        );
        assert_eq!(saved.temperature_captures["KG1000"][1].raw, 0.04);
        let old: LoadcellCalibrationFile = serde_json::from_str("{}").unwrap();
        assert!(old.thermal.is_empty() && old.temperature_captures.is_empty());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NoiseCalibration {
    pub sigma_raw: f32,
    pub residual_sigma_raw: f32,
    pub tau_ms: f32,
    pub session_id: String,
}

#[cfg(test)]
mod kg50_input_tests {
    use super::*;
    #[test]
    fn source_switch_preserves_calibration_and_requires_new_p6_fit() {
        let mut cfg = LoadcellCalibrationFile::default();
        normalize_calibration(&mut cfg);
        cfg.extra_channels.get_mut("kg50").unwrap().linear.m = Some(123.0);
        switch_kg50_input(&mut cfg, Kg50Input::P6Differential);
        assert_eq!(calibrated_weight_kg(&cfg, "KG50", 0.01), None);
        normalize_calibration(&mut cfg);
        assert_eq!(calibrated_weight_kg(&cfg, "KG50", 0.01), None);
        assert_eq!(
            amp2_calibration(&cfg).extra_channels["kg50"].linear.m,
            Some(123.0)
        );
        cfg.extra_channels.insert(
            "kg50".into(),
            GenericCalibrationChannel {
                linear: ChannelLinear {
                    m: Some(1000.0),
                    b: Some(0.0),
                },
                ..Default::default()
            },
        );
        switch_kg50_input(&mut cfg, Kg50Input::Amp2);
        assert_eq!(cfg.extra_channels["kg50"].linear.m, Some(123.0));
        switch_kg50_input(&mut cfg, Kg50Input::P6Differential);
        assert_eq!(calibrated_weight_kg(&cfg, "KG50", 0.01), Some(10.0));
        let restored: LoadcellCalibrationFile =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(restored.kg50_input, Kg50Input::P6Differential);
    }
    #[test]
    fn late_packets_from_other_input_are_not_relabelled() {
        assert_eq!(
            selected_kg50_value(Kg50Input::Amp2, "KG50", &[Some(2.0)]),
            Some(2.0)
        );
        assert_eq!(
            selected_kg50_value(Kg50Input::P6Differential, "KG50", &[Some(2.0)]),
            None
        );
        assert_eq!(
            selected_kg50_value(
                Kg50Input::Amp2,
                "DAQ_KG50_SELECTED",
                &[Some(1.0), Some(2.0)]
            ),
            None
        );
        assert_eq!(
            selected_kg50_value(
                Kg50Input::P6Differential,
                "DAQ_KG50_SELECTED",
                &[Some(1.0), Some(0.02)]
            ),
            Some(0.02)
        );
        assert_eq!(
            selected_kg50_value(
                Kg50Input::P6Differential,
                "DAQ_KG50_SELECTED",
                &[Some(0.0), Some(0.02)]
            ),
            None
        );
    }
}

#[cfg(test)]
mod channel_save_tests {
    use super::*;
    fn json(cfg: &LoadcellCalibrationFile) -> serde_json::Value {
        serde_json::to_value(cfg).unwrap()
    }
    #[test]
    fn stale_save_and_reset_preserve_the_other_loadcell_in_both_directions() {
        let mut current = LoadcellCalibrationFile::default();
        normalize_calibration(&mut current);
        current.extra_channels.get_mut("ch1").unwrap().linear.m = Some(1234.0);
        current.extra_channels.get_mut("ch1").unwrap().zero_raw = Some(0.03);
        current
            .extra_channels
            .get_mut("ch1")
            .unwrap()
            .points
            .push(CalibrationPoint {
                expected: 8.0,
                raw: 0.04,
            });
        current
            .thermal
            .insert("KG1000".into(), ThermalCalibration::default());
        // Also stamps each load cell with its MCP3564R reference.
        normalize_calibration(&mut current);
        let original = json(&current);
        let mut stale = LoadcellCalibrationFile::default();
        normalize_calibration(&mut stale);
        stale.extra_channels.get_mut("kg50").unwrap().linear.m = Some(5678.0);
        let saved = merge_channel_update(
            &current,
            &CalibrationUpdate::based_on(&current, "kg50", stale),
        )
        .unwrap();
        assert_eq!(
            json(&saved)["extra_channels"]["ch1"],
            original["extra_channels"]["ch1"]
        );
        assert_eq!(
            json(&saved)["thermal"]["KG1000"],
            original["thermal"]["KG1000"]
        );
        assert_eq!(saved.ch1.m, Some(1234.0));
        assert_eq!(saved.extra_channels["kg50"].linear.m, Some(5678.0));
        let reset = merge_channel_update(
            &saved,
            &CalibrationUpdate::based_on(&saved, "ch1", LoadcellCalibrationFile::default()),
        )
        .unwrap();
        assert_eq!(
            json(&reset)["extra_channels"]["kg50"],
            json(&saved)["extra_channels"]["kg50"]
        );
        assert!(
            reset.ch1.m.is_none() && reset.ch1_zero_raw.is_none() && reset.points_ch1.is_empty()
        );
    }
    #[test]
    fn saving_backs_up_the_previous_file_and_unchanged_saves_do_not_add_backups() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "gs-calibration-backup-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("calibration.json");
        let mut cfg = LoadcellCalibrationFile::default();
        save_at(&cfg, &path).unwrap();
        let previous = std::fs::read(&path).unwrap();
        cfg.ch1.m = Some(100.0);
        save_at(&cfg, &path).unwrap();
        let backups: Vec<_> = std::fs::read_dir(dir.join("calibration_backups"))
            .unwrap()
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            std::fs::read(backups[0].as_ref().unwrap().path()).unwrap(),
            previous
        );
        save_at(&cfg, &path).unwrap();
        assert_eq!(
            std::fs::read_dir(dir.join("calibration_backups"))
                .unwrap()
                .count(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn unscoped_save_is_rejected_and_source_guard_applies_only_to_kg50() {
        assert!(
            serde_json::from_value::<CalibrationUpdate>(json(&LoadcellCalibrationFile::default()))
                .is_err()
        );
        let mut current = LoadcellCalibrationFile::default();
        switch_kg50_input(&mut current, Kg50Input::P6Differential);
        let stale = LoadcellCalibrationFile::default();
        assert!(
            merge_channel_update(
                &current,
                &CalibrationUpdate::based_on(&current, "kg50", stale.clone())
            )
            .is_err()
        );
        let saved = merge_channel_update(
            &current,
            &CalibrationUpdate::based_on(&current, "ch1", stale),
        )
        .unwrap();
        assert_eq!(saved.kg50_input, Kg50Input::P6Differential);
        assert_eq!(
            json(&saved)["kg50_input_profiles"],
            json(&current)["kg50_input_profiles"]
        );
    }
}

#[cfg(test)]
mod revision_tests {
    use super::*;

    fn loaded() -> LoadcellCalibrationFile {
        let mut cfg = LoadcellCalibrationFile::default();
        normalize_calibration(&mut cfg);
        cfg.revision = 7;
        cfg
    }

    fn edit(base: &LoadcellCalibrationFile, m: f32) -> LoadcellCalibrationFile {
        let mut cfg = base.clone();
        let ch1 = cfg.extra_channels.entry("ch1".into()).or_default();
        ch1.linear = ChannelLinear {
            m: Some(m),
            b: Some(0.0),
        };
        ch1.fit = None;
        cfg
    }

    #[test]
    fn a_file_saved_before_revisions_loads_as_revision_zero_and_loading_does_not_bump_it() {
        let dir = std::env::temp_dir().join(format!(
            "gs-calibration-revision-{}-{}",
            std::process::id(),
            time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("calibration.json");
        let mut legacy = serde_json::to_value(LoadcellCalibrationFile::default()).unwrap();
        let object = legacy.as_object_mut().unwrap();
        object.remove("revision");
        object.remove("mcp_vref_changed_ms");
        object.insert("kg50_input_stamp_ms".into(), 5.into());
        std::fs::write(&path, legacy.to_string()).unwrap();
        let cfg = load_or_default_at(&path, false);
        assert_eq!((cfg.revision, cfg.mcp_vref_changed_ms), (0, 0));
        assert_eq!(
            load_or_default_at(&path, false).revision,
            0,
            "a restart is not a write"
        );
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["revision"], 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_moves_the_revision_and_a_failed_save_does_not() {
        // Its own process: other tests save the same scratch calibration.
        if crate::operator_queue::isolated_case(
            module_path!(),
            "save_moves_the_revision_and_a_failed_save_does_not",
        ) {
            return;
        }
        let mut cfg = load_or_default();
        let before = cfg.revision;
        save(&mut cfg).unwrap();
        assert_eq!(cfg.revision, before + 1);
        assert_eq!(load_or_default().revision, before + 1, "persisted");
        let mut guarded = cfg.clone();
        let outcome = save_guarded(&mut guarded, |_| Err("refused".into()));
        assert!(outcome.is_err());
        assert_eq!(
            guarded.revision,
            before + 1,
            "a refused write keeps the revision"
        );
        save_guarded(&mut guarded, |_| Ok(())).unwrap();
        assert_eq!(guarded.revision, before + 2);
    }

    #[test]
    fn an_editor_save_must_be_based_on_the_current_revision() {
        let current = loaded();
        let saved = merge_channel_update(
            &current,
            &CalibrationUpdate::based_on(&current, "ch1", edit(&current, 900.0)),
        )
        .unwrap();
        assert_eq!(saved.extra_channels["ch1"].linear.m, Some(900.0));
        assert_eq!(
            saved.revision, current.revision,
            "merge does not bump; save does"
        );

        let mut older = current.clone();
        older.revision = 6;
        let refusal = merge_channel_update(
            &current,
            &CalibrationUpdate::based_on(&older, "ch1", edit(&current, 900.0)),
        )
        .unwrap_err();
        assert!(matches!(refusal, UpdateRefusal::Stale(_)), "{refusal:?}");
        let text = refusal.to_string();
        assert!(
            text.contains("changed on the station since it was loaded") && text.contains("reload"),
            "{text}"
        );
        assert!(
            text.contains("revision 6") && text.contains("revision 7"),
            "{text}"
        );

        let mut missing = CalibrationUpdate::based_on(&current, "ch1", edit(&current, 900.0));
        missing.revision = None;
        assert!(matches!(
            merge_channel_update(&current, &missing),
            Err(UpdateRefusal::RevisionRequired(_))
        ));
        // A body from a client that predates revisions.
        let old_client: CalibrationUpdate = serde_json::from_value(serde_json::json!({
            "channel": "iadc",
            "calibration": serde_json::to_value(&current).unwrap(),
        }))
        .unwrap();
        assert!(matches!(
            merge_channel_update(&current, &old_client),
            Err(UpdateRefusal::RevisionRequired(_))
        ));
    }

    #[test]
    fn a_fit_is_stamped_with_the_reference_it_was_made_at_never_the_current_setting() {
        // The editor loaded at the nominal reference; the station then moved
        // to 2.2 V (converting its own copy). The old fit is refused, not
        // stamped 2.2 V, even if it names the current revision.
        let loaded_at_nominal = loaded();
        let mut current = loaded_at_nominal.clone();
        mcp_reference::set_reference(&mut current, 2.2).unwrap();
        let mut update =
            CalibrationUpdate::based_on(&current, "ch1", edit(&loaded_at_nominal, 900.0));
        update.fitted_mcp_vref_v = Some(2.4);
        let refusal = merge_channel_update(&current, &update).unwrap_err();
        assert!(matches!(refusal, UpdateRefusal::Stale(_)), "{refusal:?}");
        let text = refusal.to_string();
        assert!(
            text.contains("2.4 V") && text.contains("2.2 V") && text.contains("reload"),
            "{text}"
        );

        update.fitted_mcp_vref_v = None;
        assert!(matches!(
            merge_channel_update(&current, &update),
            Err(UpdateRefusal::ReferenceRequired(_))
        ));

        // A nested per-channel stamp cannot stand in for the explicit one.
        let mut nested = edit(&current, 900.0);
        nested
            .extra_channels
            .get_mut("ch1")
            .unwrap()
            .fitted_mcp_vref_v = Some(2.2);
        let mut update = CalibrationUpdate::based_on(&current, "ch1", nested);
        update.fitted_mcp_vref_v = None;
        assert!(matches!(
            merge_channel_update(&current, &update),
            Err(UpdateRefusal::ReferenceRequired(_))
        ));

        let mut thermal = edit(&current, 900.0);
        thermal.thermal.insert(
            "KG1000".into(),
            ThermalCalibration {
                reference_c: 20.0,
                raw_per_c: 1e-4,
                points: vec![],
                fitted_mcp_vref_v: None,
            },
        );
        let saved = merge_channel_update(
            &current,
            &CalibrationUpdate::based_on(&current, "ch1", thermal),
        )
        .unwrap();
        assert_eq!(saved.extra_channels["ch1"].fitted_mcp_vref_v, Some(2.2));
        assert_eq!(saved.thermal["KG1000"].fitted_mcp_vref_v, Some(2.2));
        assert_eq!(
            saved.extra_channels["ch1"].linear.m,
            Some(900.0),
            "not converted"
        );

        // IADC is not an MCP3564R input: no reference needed or stamped.
        let mut iadc = CalibrationUpdate::based_on(&current, "iadc", current.clone());
        iadc.fitted_mcp_vref_v = None;
        let saved = merge_channel_update(&current, &iadc).unwrap();
        assert_eq!(saved.extra_channels["iadc"].fitted_mcp_vref_v, None);
    }

    #[test]
    fn capture_checks_share_the_revision_and_reference_rules() {
        let current = loaded();
        assert!(check_base(&current, Some(7), Some(2.4), true).is_ok());
        assert!(matches!(
            check_base(&current, None, Some(2.4), true),
            Err(UpdateRefusal::RevisionRequired(_))
        ));
        assert!(matches!(
            check_base(&current, Some(8), Some(2.4), true),
            Err(UpdateRefusal::Stale(_))
        ));
        assert!(matches!(
            check_base(&current, Some(7), None, true),
            Err(UpdateRefusal::ReferenceRequired(_))
        ));
        assert!(matches!(
            check_base(&current, Some(7), Some(2.2), true),
            Err(UpdateRefusal::Stale(_))
        ));
        assert!(check_base(&current, Some(7), None, false).is_ok());
        assert!(
            uses_mcp_reference("KG1000")
                && uses_mcp_reference("kg50")
                && !uses_mcp_reference("iadc")
        );
    }

    #[test]
    fn a_thermal_point_is_stamped_with_the_reference_it_was_taken_under() {
        let mut cfg = loaded();
        mcp_reference::set_reference(&mut cfg, 2.2).unwrap();
        capture_thermal_zero(&mut cfg, "KG1000", 0.2, 21.0).unwrap();
        assert_eq!(cfg.thermal["KG1000"].fitted_mcp_vref_v, Some(2.2));
    }
}

// Display-only replay. Recorded calibrated values remain unchanged in SQLite.
// Always start from raw samples: polynomial/thermal fits need not be invertible.
pub struct HistoryCalibration {
    cfg: LoadcellCalibrationFile,
    temperatures: BTreeMap<String, (i64, f32)>,
    processing: crate::loadcell_zero::Service,
    fill_source: crate::fill_targets::FillSource,
    target_kg: f32,
}
impl HistoryCalibration {
    pub fn new(
        cfg: LoadcellCalibrationFile,
        targets: &FillTargetsConfig,
        flight: FlightState,
    ) -> Self {
        Self {
            cfg,
            temperatures: BTreeMap::new(),
            processing: Default::default(),
            fill_source: targets.fill_source,
            target_kg: active_fill_target_mass_kg(targets, flight),
        }
    }
    pub fn project(&mut self, row: crate::types::TelemetryRow) -> Vec<crate::types::TelemetryRow> {
        let source = crate::telemetry_provenance::source(&row);
        let rows = self.project_inner(row);
        for row in &rows {
            crate::telemetry_provenance::note(row, source);
        }
        rows
    }
    fn project_inner(
        &mut self,
        row: crate::types::TelemetryRow,
    ) -> Vec<crate::types::TelemetryRow> {
        if matches!(
            row.data_type.as_str(),
            DERIVED_WEIGHT_DATA_TYPE
                | DERIVED_WEIGHT_50_DATA_TYPE
                | DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE
                | DERIVED_FILL_PERCENT_DATA_TYPE
        ) {
            return Vec::new();
        }
        if row.data_type == "DAQ_ADC_TEMPERATURE" {
            if let Some(value) = row
                .values
                .first()
                .copied()
                .flatten()
                .filter(|v| v.is_finite() && (-40.0..=125.0).contains(v))
            {
                self.temperatures
                    .insert(row.sender_id.clone(), (row.timestamp_ms, value));
            } else {
                self.temperatures.remove(&row.sender_id);
            }
        }
        let sensor = match row.data_type.as_str() {
            "KG1000" => "KG1000",
            "KG50" => "KG50",
            "IADC"
            | crate::telemetry_schema::OX_TANK_PRESSURE
            | crate::telemetry_schema::LEGACY_FUEL_TANK_PRESSURE => "IADC",
            _ => return vec![row],
        };
        let kind = match sensor {
            "KG1000" => DERIVED_WEIGHT_DATA_TYPE,
            "KG50" => DERIVED_WEIGHT_50_DATA_TYPE,
            _ => DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE,
        };
        let temp = self
            .temperatures
            .get(&row.sender_id)
            .and_then(|(ts, value)| {
                (row.timestamp_ms >= *ts && row.timestamp_ms - ts <= 2000).then_some(*value)
            });
        let value = row
            .values
            .first()
            .copied()
            .flatten()
            .filter(|volts| {
                !(daq_rails_apply() && loadcell_volts_at_rail_for(&self.cfg, sensor, *volts))
            })
            .and_then(|raw| temperature_corrected_raw(&self.cfg, sensor, raw, temp))
            .map(|raw| {
                self.processing
                    .filter(&self.cfg, &row.sender_id, sensor, row.timestamp_ms, raw)
            })
            .and_then(|raw| calibrated_sensor_value(&self.cfg, sensor, raw))
            .filter(|v| v.is_finite());
        if value.is_none() {
            self.processing.filter(
                &self.cfg,
                &row.sender_id,
                sensor,
                row.timestamp_ms,
                f32::NAN,
            );
        }
        let mut derived = row.clone();
        derived.data_type = kind.into();
        derived.values = vec![value];
        let mut result = vec![row, derived];
        if sensor == self.fill_source.sensor() {
            let mut fill = result[1].clone();
            fill.data_type = DERIVED_FILL_PERCENT_DATA_TYPE.into();
            let mass = if sensor == "KG50" && !self.cfg.extra_channels.contains_key("kg50") {
                None
            } else {
                value.map(|v| self.fill_source.mass(v))
            };
            fill.values = vec![mass.map(|mass| fill_percent(self.target_kg, mass))];
            result.push(fill);
        }
        result
    }
}

#[cfg(test)]
mod history_calibration_tests {
    use super::*;
    use crate::types::TelemetryRow;
    #[test]
    fn history_calibration_uses_current_thermal_fit_and_expires_stale_temperature() {
        let mut cfg = LoadcellCalibrationFile {
            ch1: ChannelLinear {
                m: Some(128.),
                b: Some(2.),
            },
            ..LoadcellCalibrationFile::default()
        };
        // Volts stay inside the DAQ ADC range (exact binary fractions).
        cfg.thermal.insert(
            "KG1000".into(),
            ThermalCalibration {
                reference_c: 20.,
                raw_per_c: 0.00390625,
                points: vec![],
                fitted_mcp_vref_v: None,
            },
        );
        let mut replay =
            HistoryCalibration::new(cfg, &FillTargetsConfig::default(), FlightState::Startup);
        let row = |timestamp_ms, kind: &str, value| TelemetryRow {
            timestamp_ms,
            data_type: kind.into(),
            sender_id: "DAQ".into(),
            values: vec![value],
            over_range: 0,
            over_range_low: 0,
        };
        replay.project(row(100, "DAQ_ADC_TEMPERATURE", Some(22.)));
        assert_eq!(
            replay.project(row(101, "KG1000", Some(0.25)))[1].values,
            vec![Some(33.)]
        );
        assert_eq!(
            replay.project(row(2101, "KG1000", Some(0.25)))[1].values,
            vec![None]
        );
        assert_eq!(
            replay.project(row(2102, "KG1000", None))[1].values,
            vec![None]
        );
    }
    #[test]
    fn history_calibration_replaces_old_weights_from_raw_without_touching_raw() {
        let cfg = LoadcellCalibrationFile {
            ch1: ChannelLinear {
                m: Some(192.),
                b: Some(1.),
            },
            ..LoadcellCalibrationFile::default()
        };
        let mut replay =
            HistoryCalibration::new(cfg, &FillTargetsConfig::default(), FlightState::Startup);
        let raw = TelemetryRow {
            timestamp_ms: 100,
            data_type: "KG1000".into(),
            sender_id: "DAQ".into(),
            values: vec![Some(0.25)],
            over_range: 0,
            over_range_low: 0,
        };
        let output = replay.project(raw.clone());
        assert_eq!(output[0].values, raw.values);
        assert_eq!(output[1].values, vec![Some(49.)]);
        let mut old = raw;
        old.data_type = DERIVED_WEIGHT_DATA_TYPE.into();
        old.values = vec![Some(9000.)];
        assert!(replay.project(old).is_empty());
    }
}

#[cfg(test)]
mod guarded_save_tests {
    use super::*;
    struct Directory(std::path::PathBuf);
    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("gs-guarded-calibration-{}", rand::random::<u128>()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn owned_temporary_count(directory: &std::path::Path) -> usize {
        std::fs::read_dir(directory)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("loadcell.json.tmp.")
            })
            .count()
    }
    #[test]
    fn late_replace_guard_preserves_previous_tare_and_never_removes_unowned_fixed_temporary() {
        let directory = Directory::new();
        let path = directory.0.join("loadcell.json");
        let original = LoadcellCalibrationFile::default();
        save_at(&original, &path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let fixed = path.with_extension("json.tmp");
        std::fs::write(&fixed, b"another writer owns this").unwrap();
        let mut changed = original.clone();
        changed.ch1_zero_raw = Some(0.123);
        let mut boundaries = Vec::new();
        let result = save_at_checked(&changed, &path, true, |boundary| {
            boundaries.push(boundary);
            if boundary == SaveBoundary::Replace {
                Err("original capture expired".into())
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(boundaries, [SaveBoundary::Prepare, SaveBoundary::Replace]);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read(&fixed).unwrap(), b"another writer owns this");
        assert_eq!(owned_temporary_count(&directory.0), 0);
    }
    #[test]
    fn identical_data_shortcut_still_requires_original_current_guard() {
        let directory = Directory::new();
        let path = directory.0.join("loadcell.json");
        let original = LoadcellCalibrationFile::default();
        save_at(&original, &path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let result = save_at_checked(&original, &path, true, |boundary| {
            if boundary == SaveBoundary::Unchanged {
                Err("original capture expired".into())
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(owned_temporary_count(&directory.0), 0);
    }
    #[test]
    fn matching_bytes_do_not_claim_durable_when_the_owned_path_disappears_after_read() {
        let directory = Directory::new();
        let path = directory.0.join("loadcell.json");
        let original = LoadcellCalibrationFile::default();
        save_at(&original, &path).unwrap();
        let mut removed = false;
        let result = save_at_checked(&original, &path, true, |boundary| {
            if boundary == SaveBoundary::Unchanged && !removed {
                std::fs::remove_file(&path).unwrap();
                removed = true;
            }
            Ok(())
        });
        assert!(
            result.is_err(),
            "a previous matching read is not current file/directory durability proof"
        );
        assert!(removed && !path.exists());
        assert_eq!(owned_temporary_count(&directory.0), 0);
    }
    #[test]
    fn guarded_success_keeps_normal_json_and_backup_format_without_consuming_fixed_temporary() {
        let directory = Directory::new();
        let path = directory.0.join("loadcell.json");
        let original = LoadcellCalibrationFile::default();
        save_at(&original, &path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let fixed = path.with_extension("json.tmp");
        std::fs::write(&fixed, b"keep").unwrap();
        let mut changed = original.clone();
        changed.ch1_zero_raw = Some(0.123);
        assert!(matches!(
            save_at_checked(&changed, &path, true, |_| Ok(())).unwrap(),
            GuardedSaveOutcome::Durable
        ));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            serde_json::to_string_pretty(&changed).unwrap().as_bytes()
        );
        assert_eq!(std::fs::read(&fixed).unwrap(), b"keep");
        let backups = std::fs::read_dir(directory.0.join("calibration_backups"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), before);
        assert_eq!(owned_temporary_count(&directory.0), 0);
    }
}

#[cfg(test)]
mod rail_tests {
    use super::*;

    const K: f32 = LEGACY_RAW_TO_VOLTS as f32;
    // DAQ code 0xB40000 at 2.4 V / 2^23, test fire 2026-11-16 (legacy raw 0.19427338).
    const CLIP_V: f32 = 0xB4_0000 as f32 * 2.4 / 8_388_608.0;
    const ZERO_V: f32 = 0.01205 * K;
    const LOAD_V: f32 = 0.0226 * K;

    fn kg1000_update(
        points: &[(f32, f32)],
        zero_raw: Option<f32>,
        captures: &[f32],
    ) -> CalibrationUpdate {
        let mut calibration = LoadcellCalibrationFile::default();
        calibration.extra_channels.insert(
            "ch1".into(),
            GenericCalibrationChannel {
                linear: ChannelLinear {
                    m: Some(9481.619 / K),
                    b: Some(0.0),
                },
                zero_raw,
                points: points
                    .iter()
                    .map(|(expected, raw)| CalibrationPoint {
                        expected: *expected,
                        raw: *raw,
                    })
                    .collect(),
                fit: None,
                fitted_mcp_vref_v: None,
            },
        );
        calibration.temperature_captures.insert(
            "KG1000".into(),
            captures
                .iter()
                .map(|expected| TemperatureCapture {
                    expected: *expected,
                    raw: 0.013 * K,
                    temperature_c: Some(21.0),
                })
                .collect(),
        );
        CalibrationUpdate::based_on(&LoadcellCalibrationFile::default(), "ch1", calibration)
    }

    #[test]
    fn rails_are_volts_and_cover_the_test_fire_clip_and_low_rail_but_not_real_loads() {
        let amp2 = Kg50Input::Amp2;
        let (low, high) = loadcell_rail_limits(amp2, "KG1000").unwrap();
        assert_eq!(high, 2.4, "2^23 codes at the 2.4 V reference");
        assert!(
            (low - 0.0025 * K).abs() < 1e-7 && (low - 0.043431).abs() < 1e-5,
            "{low}"
        );
        assert_eq!(loadcell_rail_limits(amp2, "KG50"), Some((-2.4, 2.4)));
        assert_eq!(
            loadcell_rail_limits(Kg50Input::P6Differential, "kg50"),
            Some((-0.15, 0.15))
        );
        assert_eq!(loadcell_rail_limits(amp2, "IADC"), None);
        assert!(loadcell_volts_at_rail(amp2, "KG1000", CLIP_V));
        assert!(loadcell_volts_at_rail(amp2, "KG1000", 2.4));
        // The amplifier floor seen in the test fire (legacy raw 0.0012-0.0021).
        assert!(loadcell_volts_at_rail(amp2, "KG1000", 0.0012 * K));
        assert!(loadcell_volts_at_rail(amp2, "KG1000", 0.0021 * K));
        assert!(loadcell_volts_at_rail(amp2, "KG1000", f32::NAN));
        // Zero (~0.209 V), and the ~450 kgf thrust spikes, are in range.
        assert!(!loadcell_volts_at_rail(amp2, "KG1000", ZERO_V));
        assert!(!loadcell_volts_at_rail(amp2, "KG1000", 0.0595 * K));
        assert!(!loadcell_volts_at_rail(amp2, "KG1000", 2.39));
        let p6 = Kg50Input::P6Differential;
        assert!(!loadcell_volts_at_rail(p6, "KG50", 0.0042533));
        assert!(!loadcell_volts_at_rail(p6, "KG50", -0.0128));
        assert!(loadcell_volts_at_rail(p6, "KG50", 0.2109375));
        assert!(loadcell_volts_at_rail(p6, "KG50", -0.2109375));
        assert!(loadcell_volts_at_rail(amp2, "KG50", CLIP_V));
        assert!(!loadcell_volts_at_rail(amp2, "KG50", 1.0));
        assert!(!loadcell_volts_at_rail(amp2, "IADC", 1000.0));
    }

    #[test]
    fn rails_match_the_former_raw_limits_through_k() {
        // Former limits: high 2^23 codes on the raw scale, KG1000 low raw 0.0025.
        let old_high = (8_388_608.0 * 2.2104 / 16_777_216.0 * 2.0 / 16.0) as f32;
        let (low, high) = loadcell_rail_limits(Kg50Input::Amp2, "KG1000").unwrap();
        assert!((old_high * K - high).abs() < 1e-5, "{old_high} {high}");
        assert!((0.0025 * K - low).abs() < 1e-7);
    }

    #[test]
    fn save_rejects_points_or_zero_captured_at_a_rail() {
        let current = LoadcellCalibrationFile::default();
        let err = merge_channel_update(
            &current,
            &kg1000_update(&[(100.0, CLIP_V)], Some(ZERO_V), &[]),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("rail") && err.contains("100") && err.contains(" V "),
            "{err}"
        );
        let err = merge_channel_update(
            &current,
            &kg1000_update(&[(100.0, LOAD_V)], Some(0.001935 * K), &[]),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("zero") && err.contains("rail"), "{err}");
        let ok = merge_channel_update(
            &current,
            &kg1000_update(&[(100.0, LOAD_V)], Some(ZERO_V), &[]),
        )
        .unwrap();
        assert_eq!(ok.extra_channels["ch1"].points.len(), 1);
        // The P6 differential KG50 scale is not mistaken for a clip.
        let mut p6 = LoadcellCalibrationFile::default();
        switch_kg50_input(&mut p6, Kg50Input::P6Differential);
        let mut update = p6.clone();
        update.extra_channels.insert(
            "kg50".into(),
            GenericCalibrationChannel {
                zero_raw: Some(0.0040061),
                points: vec![CalibrationPoint {
                    expected: 5.0,
                    raw: 0.0042256,
                }],
                ..Default::default()
            },
        );
        assert!(
            merge_channel_update(&p6, &CalibrationUpdate::based_on(&p6, "kg50", update)).is_ok()
        );
    }

    #[test]
    fn save_refuses_a_legacy_raw_scale_calibration() {
        let current = LoadcellCalibrationFile::default();
        let mut update = kg1000_update(&[(100.0, LOAD_V)], Some(ZERO_V), &[]);
        update.calibration.version = 1;
        let err = merge_channel_update(&current, &update)
            .unwrap_err()
            .to_string();
        assert!(err.contains("reload"), "{err}");
        // A save without a version field is a legacy client.
        let legacy: CalibrationUpdate =
            serde_json::from_str(r#"{"channel":"ch1","calibration":{}}"#).unwrap();
        assert!(merge_channel_update(&current, &legacy).is_err());
    }

    #[test]
    fn save_drops_temperature_captures_without_a_matching_point() {
        let current = LoadcellCalibrationFile::default();
        let saved = merge_channel_update(
            &current,
            &kg1000_update(&[(100.0, LOAD_V)], Some(ZERO_V), &[0.0, 50.0, 100.0]),
        )
        .unwrap();
        let kept: Vec<f32> = saved.temperature_captures["KG1000"]
            .iter()
            .map(|c| c.expected)
            .collect();
        assert_eq!(kept, vec![0.0, 100.0]);
        let saved = merge_channel_update(
            &current,
            &kg1000_update(&[(100.0, LOAD_V)], None, &[0.0, 50.0]),
        )
        .unwrap();
        assert!(!saved.temperature_captures.contains_key("KG1000"));
    }

    #[test]
    fn history_replay_withholds_weight_for_railed_volts_and_keeps_volts() {
        let cfg = LoadcellCalibrationFile {
            ch1: ChannelLinear {
                m: Some(9481.619 / K),
                b: Some(-114.0),
            },
            ..LoadcellCalibrationFile::default()
        };
        let mut replay =
            HistoryCalibration::new(cfg, &FillTargetsConfig::default(), FlightState::Startup);
        let row = |timestamp_ms, value| crate::types::TelemetryRow {
            timestamp_ms,
            data_type: "KG1000".into(),
            sender_id: "DAQ".into(),
            values: vec![Some(value)],
            over_range: 0,
            over_range_low: 0,
        };
        let out = replay.project(row(100, CLIP_V));
        assert_eq!(out[0].values, vec![Some(CLIP_V)]);
        assert_eq!(out[1].data_type, DERIVED_WEIGHT_DATA_TYPE);
        assert_eq!(out[1].values, vec![None]);
        let out = replay.project(row(200, 0.0122373 * K));
        assert!(out[1].values[0].is_some());
    }
}

#[cfg(test)]
mod volts_migration_tests {
    use super::*;

    const K: f64 = LEGACY_RAW_TO_VOLTS;

    /// DAQ formulas, as firmware computes them (binary32).
    fn legacy_raw(code: i32) -> f32 {
        (((code as f32) * 2.2104_f32) / 16_777_216.0) * 2.0 / 16.0
    }
    fn volts(code: i32) -> f32 {
        (code as f32 * 2.4_f32) / 8_388_608.0
    }

    fn fit(kind: &str, terms: [f32; 5], x0: f32) -> Option<FitMeta> {
        Some(FitMeta {
            fit_type: Some(kind.into()),
            a: Some(terms[0]),
            b: Some(terms[1]),
            c: Some(terms[2]),
            d: Some(terms[3]),
            e: Some(terms[4]),
            x0: Some(x0),
        })
    }

    fn legacy_file(kg50_input: Kg50Input, kg50_fit: Option<FitMeta>) -> LoadcellCalibrationFile {
        // The 2026-11-16/17 test-fire KG1000 fit (kg/raw) and a KG50 fit.
        let kg1000 = GenericCalibrationChannel {
            linear: ChannelLinear {
                m: Some(9481.619),
                b: Some(-115.9939),
            },
            zero_raw: Some(0.0122373),
            points: vec![
                CalibrationPoint {
                    expected: 20.4,
                    raw: 0.01437773,
                },
                CalibrationPoint {
                    expected: 102.0,
                    raw: 0.022947349,
                },
            ],
            fit: fit("linear", [0.0; 5], 0.0),
            fitted_mcp_vref_v: None,
        };
        let kg50 = GenericCalibrationChannel {
            linear: ChannelLinear {
                m: Some(22799.14),
                b: Some(-89.81956),
            },
            zero_raw: Some(0.0040061),
            points: vec![CalibrationPoint {
                expected: 20.0,
                raw: 0.004845549,
            }],
            fit: kg50_fit,
            fitted_mcp_vref_v: None,
        };
        let mut cfg = LoadcellCalibrationFile {
            version: 1,
            kg50_input,
            ch1: kg1000.linear.clone(),
            ch1_fit: kg1000.fit.clone(),
            ch1_zero_raw: kg1000.zero_raw,
            points_ch1: vec![PointCh1 {
                kg: 20.4,
                ch1_raw: 0.01437773,
            }],
            ..LoadcellCalibrationFile::default()
        };
        cfg.extra_channels.insert("ch1".into(), kg1000);
        cfg.thermal.insert(
            "KG1000".into(),
            ThermalCalibration {
                reference_c: 25.0,
                raw_per_c: 1.5e-6,
                points: vec![[20.0, 0.0122]],
                fitted_mcp_vref_v: None,
            },
        );
        cfg.noise.insert(
            "KG1000".into(),
            NoiseCalibration {
                sigma_raw: 2e-5,
                residual_sigma_raw: 1e-5,
                tau_ms: 50.0,
                session_id: "s".into(),
            },
        );
        cfg.temperature_captures.insert(
            "KG1000".into(),
            vec![TemperatureCapture {
                expected: 0.0,
                raw: 0.0122373,
                temperature_c: Some(30.3),
            }],
        );
        match kg50_input {
            Kg50Input::Amp2 => {
                cfg.extra_channels.insert("kg50".into(), kg50);
            }
            Kg50Input::P6Differential => {
                // P6 is the active (volts) KG50; AMP2 waits in its profile.
                let mut p6 = kg50.clone();
                p6.zero_raw = Some(0.0042);
                cfg.extra_channels.insert("kg50".into(), p6);
                cfg.kg50_input_profiles.insert(
                    Kg50Input::Amp2.key().into(),
                    Kg50InputProfile {
                        channel: Some(kg50),
                        thermal: None,
                        noise: None,
                        captures: vec![],
                    },
                );
            }
        }
        cfg
    }

    fn assert_same_kg(before: Option<f32>, after: Option<f32>, what: &str) {
        let (before, after) = (before.unwrap(), after.unwrap());
        // binary32 coefficients and inputs: a few ulps of the result.
        assert!(
            (before - after).abs() <= 1e-3 + before.abs() * 1e-5,
            "{what}: {before} kg on the raw scale, {after} kg in volts"
        );
    }

    #[test]
    fn factor_is_exact() {
        assert_eq!(LEGACY_RAW_TO_VOLTS, 16000.0 / 921.0);
        assert!((K - (2.4 / 8_388_608.0) / (2.2104 / 134_217_728.0)).abs() < 1e-12);
        for code in [1, -1, 790_001, 2_097_152, 0xB4_0000, 8_388_607, -8_388_608] {
            let converted = legacy_raw_to_volts(legacy_raw(code));
            assert!(
                (converted - volts(code)).abs() <= volts(code).abs() * 4.8e-7,
                "{code}"
            );
        }
    }

    #[test]
    fn migration_round_trip_gives_the_same_kg_for_the_same_adc_code() {
        let poly = |kind| fit(kind, [-3.0e7, 4.0e6, -1.5e5, 8.0e3, -2.0], 0.004);
        for (kg50_input, kg50_fit) in [
            (Kg50Input::Amp2, fit("linear", [0.0; 5], 0.0)),
            (Kg50Input::Amp2, poly("poly2")),
            (Kg50Input::Amp2, poly("poly3")),
            (Kg50Input::Amp2, poly("poly4")),
            (Kg50Input::P6Differential, poly("poly3")),
        ] {
            let old = legacy_file(kg50_input, kg50_fit);
            let mut new = old.clone();
            migrate_calibration(&mut new);
            assert_eq!(new.version, CALIBRATION_VERSION);
            // Intercepts unchanged, slopes / k, inputs * k.
            assert_eq!(new.ch1.b, old.ch1.b);
            assert_eq!(new.ch1.m, old.ch1.m.map(|m| (m as f64 / K) as f32));
            assert_eq!(new.ch1_zero_raw, old.ch1_zero_raw.map(legacy_raw_to_volts));
            assert_eq!(
                new.points_ch1[0].ch1_raw,
                legacy_raw_to_volts(old.points_ch1[0].ch1_raw)
            );
            assert_eq!(
                new.extra_channels["ch1"].points[1].raw,
                legacy_raw_to_volts(0.022947349)
            );
            assert_eq!(new.thermal["KG1000"].reference_c, 25.0);
            assert_eq!(new.thermal["KG1000"].points[0][0], 20.0);
            assert_eq!(
                new.thermal["KG1000"].points[0][1],
                legacy_raw_to_volts(0.0122)
            );
            assert_eq!(new.noise["KG1000"].tau_ms, 50.0);
            assert_eq!(
                new.temperature_captures["KG1000"][0].raw,
                legacy_raw_to_volts(0.0122373)
            );
            for code in [600_000, 700_005, 790_001, 1_000_000, 1_300_000, 1_500_000] {
                let (raw, v) = (legacy_raw(code), volts(code));
                assert_same_kg(
                    calibrated_weight_kg(&old, "KG1000", raw),
                    calibrated_weight_kg(&new, "KG1000", v),
                    &format!("KG1000 code {code}"),
                );
                let generic_old = calibrated_channel_value(&old, "ch1", raw);
                let generic_new = calibrated_channel_value(&new, "ch1", v);
                assert_same_kg(generic_old, generic_new, "ch1 generic");
                if kg50_input == Kg50Input::Amp2 {
                    let code = code / 4;
                    assert_same_kg(
                        calibrated_weight_kg(&old, "KG50", legacy_raw(code)),
                        calibrated_weight_kg(&new, "KG50", volts(code)),
                        &format!("AMP2 KG50 code {code}"),
                    );
                }
            }
            if kg50_input == Kg50Input::P6Differential {
                // The active P6 calibration was volts already: untouched.
                let (old_p6, new_p6) = (&old.extra_channels["kg50"], &new.extra_channels["kg50"]);
                assert_eq!(
                    serde_json::to_value(old_p6).unwrap(),
                    serde_json::to_value(new_p6).unwrap()
                );
                // The stored AMP2 profile is converted for when it is selected again.
                let old_amp2 = old.kg50_input_profiles["amp2"].channel.as_ref().unwrap();
                let new_amp2 = new.kg50_input_profiles["amp2"].channel.as_ref().unwrap();
                for code in [200_000, 260_000, 300_000] {
                    assert_same_kg(
                        eval_channel_with_zero(
                            &old_amp2.linear,
                            old_amp2.fit.as_ref(),
                            old_amp2.zero_raw,
                            legacy_raw(code),
                        ),
                        eval_channel_with_zero(
                            &new_amp2.linear,
                            new_amp2.fit.as_ref(),
                            new_amp2.zero_raw,
                            volts(code),
                        ),
                        "AMP2 profile",
                    );
                }
            }
            // The DAQ polynomial the station publishes keeps the on-board kg too.
            if kg50_input == Kg50Input::Amp2 {
                let (c_old, c_new) = (
                    kg50_daq_coefficients(&old).unwrap(),
                    kg50_daq_coefficients(&new).unwrap(),
                );
                let daq = |c: [f32; 7], x: f32| {
                    let x = x - c[5];
                    c[0] + c[1] * x + c[2] * x * x + c[3] * x * x * x + c[4] * x * x * x * x - c[6]
                };
                for code in [150_000, 197_500, 250_000] {
                    let (before, after) = (daq(c_old, legacy_raw(code)), daq(c_new, volts(code)));
                    assert!(
                        (before - after).abs() <= 1e-3 + before.abs() * 1e-5,
                        "{before} {after}"
                    );
                }
            }
            // A migrated file is not converted again.
            let mut again = new.clone();
            migrate_calibration(&mut again);
            assert_eq!(
                serde_json::to_value(&again).unwrap(),
                serde_json::to_value(&new).unwrap()
            );
        }
    }

    #[test]
    fn files_without_a_version_are_legacy_and_new_files_are_volts() {
        let legacy: LoadcellCalibrationFile =
            serde_json::from_str(r#"{"ch1":{"m":9481.619,"b":-115.9939}}"#).unwrap();
        assert_eq!(legacy.version, 1);
        assert_eq!(
            LoadcellCalibrationFile::default().version,
            CALIBRATION_VERSION
        );
        let saved = serde_json::to_value(LoadcellCalibrationFile::default()).unwrap();
        assert_eq!(saved["version"], 2);
    }

    #[test]
    fn loading_a_legacy_file_migrates_it_and_keeps_the_original() {
        let dir = std::env::temp_dir().join(format!("gs-volts-migration-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("loadcell_calibration.json");
        let old = legacy_file(Kg50Input::Amp2, fit("linear", [0.0; 5], 0.0));
        std::fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        let loaded = load_or_default_at(&path, false);
        let reloaded = load_or_default_at(&path, false);
        assert_eq!(loaded.version, CALIBRATION_VERSION);
        assert_eq!(loaded.ch1.m, Some((9481.619_f64 / K) as f32));
        let on_disk: LoadcellCalibrationFile =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk.version, CALIBRATION_VERSION);
        assert_eq!(on_disk.ch1.m, loaded.ch1.m, "saved once, in volts");
        assert_eq!(reloaded.ch1.m, loaded.ch1.m, "not converted twice");
        let kept: LoadcellCalibrationFile = serde_json::from_str(
            &std::fs::read_to_string(dir.join("loadcell_calibration.json.v1-raw")).unwrap(),
        )
        .unwrap();
        assert_eq!((kept.version, kept.ch1.m), (1, Some(9481.619)));
        // A simulator's identity calibration (input already in kg) is only
        // relabelled.
        let sim = dir.join("sim.json");
        std::fs::write(&sim, r#"{"ch1":{"m":1.0,"b":0.0}}"#).unwrap();
        let loaded = load_or_default_at(&sim, true);
        assert_eq!(
            (loaded.version, loaded.ch1.m),
            (CALIBRATION_VERSION, Some(1.0))
        );
        assert!(!dir.join("sim.json.v1-raw").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod calibration_sender_tests {
    use super::*;

    fn senders(layout: &CalibrationTabLayout) -> Vec<(String, Option<String>)> {
        layout
            .sensors
            .iter()
            .map(|s| (s.id.clone(), s.sender_id.clone()))
            .collect()
    }

    /// The calibration tab reads each sensor from the board the station names:
    /// the SEDS load cells from DAQ, the ox tank PT from any sender.
    #[test]
    fn shipped_calibration_config_names_the_load_cell_board() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/calibration_config.json");
        let raw = std::fs::read_to_string(path).unwrap();
        let shipped: CalibrationTabLayout = serde_json::from_str(&raw).unwrap();
        let expected = vec![
            ("KG1000".to_string(), Some("DAQ".to_string())),
            ("KG50".to_string(), Some("DAQ".to_string())),
            ("IADC".to_string(), None),
        ];
        assert_eq!(senders(&shipped), expected);
        // The built-in fallback (no config file) says the same.
        let built_in = built_in_calibration_tab_layout();
        assert_eq!(senders(&built_in), expected);
        let json = serde_json::to_value(&built_in).unwrap();
        assert_eq!(json["sensors"][0]["sender_id"], "DAQ");
        assert!(
            json["sensors"][2].get("sender_id").is_none(),
            "an unnamed sender is omitted"
        );
    }
}
