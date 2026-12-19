pub mod mcp_reference;
pub mod mission;
use crate::fill_targets::FillTargetsConfig;
use crate::layout::ValueFormatter;
use crate::types::FlightState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

mod fit;
mod input_defaults;
mod input_settings;
mod migration;
mod point_reference;
mod selected_input;
mod thermal;
mod update;
pub use fit::*;
pub use input_defaults::*;
pub use input_settings::*;
pub use migration::*;
pub use point_reference::*;
pub use selected_input::*;
pub use thermal::*;
pub use update::*;

pub const DEFAULT_FULL_MASS_KG: f32 = 10.0;
pub const CALIBRATION_CAPTURE_TARGET_SAMPLES: usize = 200;
pub const RAW_LOADCELL_DATA_TYPE_1000KG: &str = "KG1000";
pub const RAW_LOADCELL_DATA_TYPE_50KG: &str = "KG50";
pub const DERIVED_WEIGHT_50_DATA_TYPE: &str = "LOADCELL_50_WEIGHT_KG";
pub const RAW_PRESSURE_TRANSDUCER_DATA_TYPE: &str = "IADC";
pub const DERIVED_WEIGHT_DATA_TYPE: &str = "LOADCELL_WEIGHT_KG";
pub const DERIVED_FILL_PERCENT_DATA_TYPE: &str = "LOADCELL_FILL_PERCENT";
pub const DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE: &str = "PRESSURE_TRANSDUCER_CALIBRATED";
/// The combustion chamber PT's calibration channel (`extra_channels`) and
/// tab sensor: psi = f(DAQ chamber connector volts,
/// `COMBUSTION_CHAMBER_VOLTAGE`), published as
/// `COMBUSTION_CHAMBER_PRESSURE_CALIBRATED`. Display and record only.
pub const CHAMBER_CHANNEL: &str = "chamber";
pub const CHAMBER_SENSOR: &str = "CHAMBER_PT";
pub const CHAMBER_VOLTAGE_DATA_TYPE: &str = "COMBUSTION_CHAMBER_VOLTAGE";
pub const DERIVED_CHAMBER_CALIBRATED_DATA_TYPE: &str = "COMBUSTION_CHAMBER_PRESSURE_CALIBRATED";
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
    /// Sensors with `repeat_points`: whether the load was going `up` or
    /// `down` when the point was captured. Information only, never in a fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// When the point was captured (the capturing client's wall clock, ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
    /// The channel's `zero_raw` when the point was captured: the zero its
    /// `raw` is relative to (`point_reference`). A refit and the calibration
    /// page use the point at `raw + (zero_raw - zero_raw_ref)`, so a re-zero
    /// or an automatic zero that moves only `zero_raw` keeps the points in
    /// step. Missing (points from before it existed): where the stored fit
    /// reads 0 (`fit_root`). Never in a reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_raw_ref: Option<f32>,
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
    /// Station wall-clock ms of the last re-zero or re-zero undo
    /// (`calibration_rezero`), so the calibration page can date the offset
    /// between the fit and the current zero. `None`: the zero was not changed
    /// by a re-zero since it was captured. Information only, never in a fit
    /// or a reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_changed_ms: Option<i64>,
}

/// The DAQ's 50 kg input, sent as DAQ_KG50_INPUT. P6 is the default, as in
/// the DAQ firmware (`DAQ_KG50_INPUT_DEFAULT`). A calibration file without the
/// field predates that and reads as AMP2 (`input_defaults`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kg50Input {
    Amp2,
    #[default]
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

/// The DAQ's 1000 kg (thrust) input, sent as DAQ_KG1000_INPUT. AMP1 reads
/// CH0 through the amplifier; P5 reads connector P5 pins 3/4 as the MCP3564R
/// differential channel CH4-CH5 at gain 4. Each input keeps its own
/// calibration (`kg1000_profiles`). P5 is the default, as in the DAQ firmware
/// (`DAQ_KG1000_INPUT_DEFAULT`; AMP1 is defective). A calibration file without
/// the field predates that and reads as AMP1 (`input_defaults`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kg1000Input {
    Amp1,
    #[default]
    P5Differential,
}
impl Kg1000Input {
    pub fn wire(self) -> u8 {
        if self == Self::P5Differential { 1 } else { 0 }
    }
    pub(crate) fn key(self) -> &'static str {
        if self == Self::P5Differential {
            "p5_differential"
        } else {
            "amp1"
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

// Routine snapshots clone the calibration file. Share the immutable private
// archive so a large note cannot turn each snapshot into a large allocation.
#[derive(Clone, Deserialize)]
#[serde(from = "Box<serde_json::value::RawValue>")]
pub(crate) struct LocalSourceArchive(std::sync::Arc<serde_json::value::RawValue>);

impl From<Box<serde_json::value::RawValue>> for LocalSourceArchive {
    fn from(raw: Box<serde_json::value::RawValue>) -> Self {
        Self(raw.into())
    }
}

impl std::fmt::Debug for LocalSourceArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalSourceArchive")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadcellCalibrationFile {
    /// Missing in a file: AMP2, the default when the file was written.
    #[serde(default = "input_defaults::legacy_kg50_input")]
    pub kg50_input: Kg50Input,
    /// Revision of `kg50_input`; never moves backwards. See `kg50_input_packet`.
    #[serde(default)]
    pub kg50_input_stamp_ms: u64,
    #[serde(default)]
    pub kg50_input_profiles: BTreeMap<String, Kg50InputProfile>,
    /// The 1000 kg input the DAQ scans. The active KG1000 calibration (`ch1`)
    /// belongs to it; the other input's calibration waits in `kg1000_profiles`.
    /// Missing in a file: AMP1, the default when the file was written.
    #[serde(default = "input_defaults::legacy_kg1000_input")]
    pub kg1000_input: Kg1000Input,
    /// Revision of `kg1000_input`; never moves backwards (as `kg50_input_stamp_ms`).
    #[serde(default)]
    pub kg1000_input_stamp_ms: u64,
    /// Saved KG1000 calibration of the input not selected, keyed `amp1` or
    /// `p5_differential`. Same shape as `kg50_input_profiles`.
    #[serde(default)]
    pub kg1000_profiles: BTreeMap<String, Kg50InputProfile>,
    /// Inactive, source-tagged records saved with this file. Preserve unfamiliar
    /// profiles verbatim when rewriting the file without interpreting a fit or
    /// letting a client replace it during a channel-scoped edit.
    // HTTP, WebSocket and recording serializers all use this shared type.
    // Only the local calibration writer may serialize the original archive.
    #[serde(default, skip_serializing)]
    pub(crate) kg1000_input_profiles: Option<LocalSourceArchive>,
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
    /// Which input defaults this file was written under
    /// (`input_defaults::INPUT_DEFAULTS_REVISION`). 0, or missing: before the
    /// P6/P5 defaults; loading moves an untouched file to them once.
    #[serde(default)]
    pub input_defaults_revision: u32,
}

impl LoadcellCalibrationFile {
    pub(crate) fn has_local_kg1000_archive(&self) -> bool {
        self.kg1000_input_profiles.is_some()
    }
    /// A new file on the amplified inputs (KG50 on AMP2, KG1000 on AMP1),
    /// the defaults before P6/P5: for tests of those inputs.
    #[cfg(test)]
    pub(crate) fn amp_inputs_for_test() -> Self {
        Self {
            kg50_input: Kg50Input::Amp2,
            kg1000_input: Kg1000Input::Amp1,
            ..Self::default()
        }
    }
}

impl Default for LoadcellCalibrationFile {
    fn default() -> Self {
        Self {
            kg50_input: Kg50Input::default(),
            kg50_input_stamp_ms: 0,
            kg50_input_profiles: BTreeMap::new(),
            kg1000_input: Kg1000Input::default(),
            kg1000_input_stamp_ms: 0,
            kg1000_profiles: BTreeMap::new(),
            kg1000_input_profiles: None,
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
            input_defaults_revision: INPUT_DEFAULTS_REVISION,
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

#[cfg(test)]
mod point_reference_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod thermal_tests {
    use super::*;
    #[test]
    fn inconclusive_points_preserve_existing_correction_and_small_span_can_fit() {
        let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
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
        let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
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
        let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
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
        let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
        normalize_calibration(&mut cfg);
        cfg.extra_channels.get_mut("kg50").unwrap().linear.m = Some(123.0);
        switch_kg50_input(&mut cfg, Kg50Input::P6Differential);
        assert_eq!(calibrated_weight_kg(&cfg, "KG50", 0.01), None);
        normalize_calibration(&mut cfg);
        assert_eq!(calibrated_weight_kg(&cfg, "KG50", 0.01), None);
        assert_eq!(
            daq_board_calibration(&cfg).extra_channels["kg50"].linear.m,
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
mod channel_save_tests;
#[cfg(test)]
mod kg1000_input_tests;

#[cfg(test)]
mod revision_tests;

// Display-only replay. Recorded calibrated values remain unchanged in SQLite.
// Always start from raw samples: polynomial/thermal fits need not be invertible.
pub struct HistoryCalibration {
    cfg: LoadcellCalibrationFile,
    temperatures: BTreeMap<String, (i64, f32)>,
    processing: crate::loadcell_zero::Service,
    fill_source: crate::fill_targets::FillSource,
    target_kg: f32,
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
            ..LoadcellCalibrationFile::amp_inputs_for_test()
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
            ..LoadcellCalibrationFile::amp_inputs_for_test()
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
mod guarded_save_tests;

#[cfg(test)]
mod rail_tests;

#[cfg(test)]
mod volts_migration_tests;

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
            ("CHAMBER_PT".to_string(), Some("DAQ".to_string())),
            ("htfp_kg1000".to_string(), Some("HTFP".to_string())),
            ("htfp_kg50".to_string(), Some("HTFP".to_string())),
            ("htfp_pt".to_string(), Some("HTFP".to_string())),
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
        // The load-cell store's sensors name no store; the HTFP's name theirs.
        for layout in [&shipped, &built_in] {
            for sensor in &layout.sensors {
                let htfp = sensor.id.starts_with("htfp_");
                assert_eq!(
                    sensor.store.as_ref().map(|s| s.endpoint.as_str()),
                    htfp.then_some(crate::htfp_live::calibration::EDITOR_ROUTE),
                    "{}",
                    sensor.id
                );
            }
        }
        let by_id = |id: &str| {
            json["sensors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"] == id)
                .cloned()
                .unwrap()
        };
        assert_eq!(by_id("htfp_kg1000")["store"]["id"], "htfp");
        assert_eq!(by_id("htfp_pt")["requires_paired"], "HTFP");
        assert!(by_id("KG1000").get("store").is_none());
        assert!(by_id("KG1000").get("requires_paired").is_none());
        // The HTFP load cells: straight lines only, the free line first (the
        // tab's default); every capture kept and checked. DAQ: unchanged.
        for layout in [&shipped, &built_in] {
            for sensor in &layout.sensors {
                let htfp = sensor.id.starts_with("htfp_");
                assert_eq!(sensor.repeat_points, htfp, "{}", sensor.id);
                assert_eq!(sensor.capture_limits.is_some(), htfp, "{}", sensor.id);
                let cell = sensor.id.starts_with("htfp_kg");
                assert_eq!(
                    sensor.fit_modes == ["linear", "linear_zero"],
                    cell,
                    "{}",
                    sensor.id
                );
            }
        }
        for (shipped, built_in) in shipped.sensors.iter().zip(&built_in.sensors) {
            assert_eq!(
                shipped.capture_limits, built_in.capture_limits,
                "{}",
                shipped.id
            );
        }
    }
}
