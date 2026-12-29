//! Calibration file migration, paths, loading and KG50 input selection.

use super::*;

/// kg = f(raw) becomes kg = f(volts / k) for every fit type. A polynomial's
/// x^n coefficient is divided by k^n; x0 is an input value and scales by k.
pub(super) fn migrate_fit(linear: &mut ChannelLinear, fit: &mut Option<FitMeta>, k: f64) {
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
pub(super) fn migrate_channel(channel: &mut GenericCalibrationChannel, k: f64) {
    migrate_fit(&mut channel.linear, &mut channel.fit, k);
    scale_x(&mut channel.zero_raw, k);
    for point in &mut channel.points {
        point.raw = (point.raw as f64 * k) as f32;
        scale_x(&mut point.zero_raw_ref, k);
    }
}
pub(super) fn migrate_sensor_extras(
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
    /// The raw data type the tab captures from (volts or raw units).
    pub data_type: String,
    /// The channel key in the store's document (`extra_channels`).
    pub channel: String,
    pub fit_color: String,
    /// Unit of the raw reading (`V`: volts).
    pub raw_label: String,
    /// Unit of the calibrated value (`kg`, `psi`).
    pub expected_label: String,
    pub fit_modes: Vec<String>,
    #[serde(default)]
    pub formatter: Option<ValueFormatter>,
    /// The board whose rows the calibration tab reads for this sensor
    /// (captures and Live Raw take only fresh rows from it). Omitted: the
    /// UI reads any sender, except a load cell, which it reads from `DAQ`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    /// Where this sensor's calibration is stored. Omitted: the station's
    /// load-cell calibration (`/api/calibration`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<CalibrationStoreSpec>,
    /// Shown only while hardware of this pairing kind
    /// (`device_pairing::KINDS`, e.g. `HTFP`) is paired with this station;
    /// hidden (not disabled) otherwise. Its stored calibration is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_paired: Option<String>,
    /// The label while that device's PT has this `pressure_role`
    /// (`ox_tank`, `chamber`, `off`); `label` otherwise.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pressure_role_labels: BTreeMap<String, String>,
    /// The tab offers Re-zero: `POST {store endpoint}/rezero` (the load-cell
    /// store: `/api/calibration/rezero`) sets a new zero from the live stream
    /// and keeps the fit (`calibration_rezero`). Omitted: false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rezero: bool,
    /// The tab keeps every capture, also several at the same known value
    /// (loading up and down). Omitted: a known value has one point, and
    /// capturing it again replaces it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repeat_points: bool,
    /// What the tab checks a capture against. The station fills it for the
    /// DAQ load cells from their selected input (`selected_input`). Omitted:
    /// no limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_limits: Option<CaptureLimits>,
    /// The DAQ load cell's selected input, served by the station from the
    /// current calibration file; never read from a config file.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub input: Option<SensorInputSpec>,
    /// The re-zero offset (what the fit reads at the current zero, in
    /// `expected_label` units) above which the tab suggests recalibrating:
    /// the station parameter `recalibrate_offset_kg` for the kg sensors,
    /// served from the current value; never read from a config file.
    /// Omitted: no suggestion.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub recalibrate_offset: Option<f64>,
}
/// Limits of one capture, in the sensor's stored units (volts). A sample at
/// a rail refuses the capture. Spread, settling and outliers warn, or refuse
/// with `refuse_unsteady` (the DAQ load cells).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct CaptureLimits {
    /// At or below this value a sample is clipped. Omitted: no lower rail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_low: Option<f64>,
    /// At or above this value a sample is clipped. Omitted: no upper rail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_high: Option<f64>,
    /// Largest median absolute deviation of the samples.
    pub max_spread: f64,
    /// Largest change from the first to the last third of the capture.
    pub max_settle: f64,
    /// Smallest band around the median inside which a sample is never an
    /// outlier. Omitted: 1e-6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outlier_floor: Option<f64>,
    /// A noisy, moving or jumping capture is refused instead of kept with a
    /// warning. Omitted: false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refuse_unsteady: bool,
}
/// HTFP AD7193 pins: 98 % of +/-3.3 V / 128. Spread and settling are the HTFP
/// app's own capture limits (about 2.4 kg and 0.6 kg on the 1000 kg cell).
const HTFP_CELL_LIMITS: CaptureLimits = CaptureLimits {
    rail_low: Some(-0.025266),
    rail_high: Some(0.025266),
    max_spread: 0.000016,
    max_settle: 0.000004,
    outlier_floor: None,
    refuse_unsteady: false,
};
/// HTFP PT connector volts (12-bit, full scale 5.376 V; 0 V is a valid 0 psi
/// of a 0-5 V sensor). Spread 8 counts, settling 4 counts.
const HTFP_PT_LIMITS: CaptureLimits = CaptureLimits {
    rail_low: Some(-0.1),
    rail_high: Some(5.37),
    max_spread: 0.0105,
    max_settle: 0.00525,
    outlier_floor: None,
    refuse_unsteady: false,
};
/// Fits offered for the HTFP load cells: straight lines only, the free line
/// first (the tab's default). They are read far above their calibration
/// weights, where a curve fitted to the low end can be wrong by any amount.
const HTFP_CELL_FIT_MODES: [&str; 2] = ["linear", "linear_zero"];
/// A calibration document the tab edits: `GET endpoint` returns it in the
/// shape of `/api/calibration` (`revision`, `extra_channels`) and
/// `POST endpoint` takes a one-channel save in that endpoint's shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CalibrationStoreSpec {
    /// Stable id (the UI keys its caches and drafts by it).
    pub id: String,
    pub endpoint: String,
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
/// The tab layout as this station serves it now: sensors whose
/// `requires_paired` kind is not in `paired` are left out, and a sensor
/// with `pressure_role_labels` is labelled for `pressure_role`.
pub fn calibration_tab_layout_for(
    mut layout: CalibrationTabLayout,
    paired: &std::collections::BTreeSet<String>,
    pressure_role: &str,
) -> CalibrationTabLayout {
    layout.sensors.retain(|sensor| {
        sensor
            .requires_paired
            .as_ref()
            .is_none_or(|kind| paired.contains(kind))
    });
    for sensor in &mut layout.sensors {
        if let Some(label) = sensor.pressure_role_labels.get(pressure_role) {
            sensor.label = label.clone();
        }
    }
    layout
}
/// The tab layout when no `calibration_config.json` is readable.
pub(super) fn built_in_calibration_tab_layout() -> CalibrationTabLayout {
    let fit_modes: Vec<String> = ALL_CALIBRATION_FIT_MODES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let htfp = || {
        Some(CalibrationStoreSpec {
            id: "htfp".into(),
            endpoint: crate::htfp_live::calibration::EDITOR_ROUTE.into(),
        })
    };
    let sensor = |id: &str,
                  label: &str,
                  data_type: &str,
                  channel: &str,
                  color: &str,
                  units: (&str, &str),
                  sender: Option<&str>,
                  store: Option<CalibrationStoreSpec>| CalibrationSensorSpec {
        id: id.into(),
        label: label.into(),
        data_type: data_type.into(),
        channel: channel.into(),
        fit_color: color.into(),
        raw_label: units.0.into(),
        expected_label: units.1.into(),
        fit_modes: if data_type.starts_with("HTFP_KG") {
            HTFP_CELL_FIT_MODES.map(Into::into).to_vec()
        } else {
            fit_modes.clone()
        },
        formatter: Some(ValueFormatter {
            kind: None,
            precision: Some(7),
            prefix: None,
            suffix: None,
        }),
        sender_id: sender.map(Into::into),
        requires_paired: store.as_ref().map(|_| "HTFP".to_string()),
        store,
        pressure_role_labels: BTreeMap::new(),
        rezero: true,
        repeat_points: data_type.starts_with("HTFP_"),
        capture_limits: match data_type {
            "HTFP_KG1000_V" | "HTFP_KG50_V" => Some(HTFP_CELL_LIMITS),
            "HTFP_PT_V" => Some(HTFP_PT_LIMITS),
            _ => None,
        },
        input: None,
        recalibrate_offset: None,
    };
    let volts_kg = ("V", "kg");
    // The HTFP's AD7193 pins swing tens of mV: shown in mV, stored in V.
    let millivolts_kg = ("mV", "kg");
    let volts_psi = ("V", "psi");
    let sensors = vec![
        sensor(
            "KG1000",
            "1000kg",
            "KG1000",
            "ch1",
            "#22d3ee",
            volts_kg,
            Some("DAQ"),
            None,
        ),
        sensor(
            "KG50",
            "50kg",
            "KG50",
            "kg50",
            "#f59e0b",
            volts_kg,
            Some("DAQ"),
            None,
        ),
        sensor(
            "IADC",
            "Ox Tank Pressure",
            "OX_TANK_PRESSURE",
            "iadc",
            "#a78bfa",
            ("Raw", "psi"),
            None,
            None,
        ),
        sensor(
            "CHAMBER_PT",
            "Chamber Pressure",
            "COMBUSTION_CHAMBER_VOLTAGE",
            "chamber",
            "#f472b6",
            volts_psi,
            Some("DAQ"),
            None,
        ),
        sensor(
            "htfp_kg1000",
            "HTFP 1000kg",
            "HTFP_KG1000_V",
            "htfp_kg1000",
            "#34d399",
            millivolts_kg,
            Some("HTFP"),
            htfp(),
        ),
        sensor(
            "htfp_kg50",
            "HTFP 50kg",
            "HTFP_KG50_V",
            "htfp_kg50",
            "#fb923c",
            millivolts_kg,
            Some("HTFP"),
            htfp(),
        ),
        CalibrationSensorSpec {
            pressure_role_labels: [
                ("ox_tank", "HTFP Tank PT"),
                ("chamber", "HTFP Chamber PT"),
                ("off", "HTFP PT (off)"),
            ]
            .into_iter()
            .map(|(role, label)| (role.to_string(), label.to_string()))
            .collect(),
            ..sensor(
                "htfp_pt",
                "HTFP PT",
                "HTFP_PT_V",
                "htfp_pt",
                "#60a5fa",
                volts_psi,
                Some("HTFP"),
                htfp(),
            )
        },
    ];
    CalibrationTabLayout {
        capture_target_samples: CALIBRATION_CAPTURE_TARGET_SAMPLES,
        fit_modes,
        sensors,
    }
}
pub(super) fn calibration_config_path() -> PathBuf {
    if let Ok(path) = std::env::var("GS_CALIBRATION_CONFIG_PATH") {
        return PathBuf::from(path);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("config")
        .join("calibration_config.json")
}
pub(super) fn load_calibration_tab_layout_from_file() -> Option<CalibrationTabLayout> {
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
pub(super) struct OldSensorCalibration {
    pub(super) sensor_id: String,
    pub(super) slope: f32,
    pub(super) intercept: f32,
    pub(super) zero_raw: Option<f32>,
    pub(super) span_raw: Option<f32>,
    pub(super) span_known_kg: Option<f32>,
    pub(super) enabled: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct OldCalibrationFile {
    pub(super) version: u32,
    pub(super) full_mass_kg: f32,
    pub(super) sensors: Vec<OldSensorCalibration>,
}
// RUNTIME-MODE-BOOT: the path follows the current mode, but main loads the
// calibration once into `AppState::loadcell_calibration`; a mode switch must
// reload it from the new mode's file before anything saves it.
pub(super) fn calibration_path() -> PathBuf {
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
pub(crate) fn test_calibration_copy(
    manifest_dir: &std::path::Path,
    path: &std::path::Path,
) -> PathBuf {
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
        let root = temp.join(format!("{PREFIX}{}", std::process::id()));
        crate::test_tmp::remove_at_exit(root.clone());
        root
    })
    .clone()
}
#[cfg(test)]
pub(crate) fn calibration_file_for_test() -> PathBuf {
    calibration_path()
}
pub(super) fn from_old_format(old: OldCalibrationFile) -> LoadcellCalibrationFile {
    // The pre-versioned format stored legacy raw; load_or_default migrates it.
    let mut cfg = LoadcellCalibrationFile {
        version: default_calibration_version(),
        full_mass_kg: Some(old.full_mass_kg.max(0.001)),
        // Written under the AMP2/AMP1 defaults; `migrate_input_defaults` decides.
        kg50_input: Kg50Input::Amp2,
        kg1000_input: Kg1000Input::Amp1,
        input_defaults_revision: 0,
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
pub(super) fn loadcell_input_is_simulated() -> bool {
    crate::flight_sim_runtime::enabled()
        || (crate::runtime_mode::is_testing() && crate::flight_sim::sim_mode_enabled())
}
pub(super) fn load_or_default_at(
    path: &std::path::Path,
    simulated_input: bool,
) -> LoadcellCalibrationFile {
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
    migrate_input_defaults(&mut cfg);
    if cfg.kg50_input_stamp_ms == 0 {
        cfg.kg50_input_stamp_ms = crate::telemetry_task::get_current_timestamp_ms();
    }
    let _ = save_at(&cfg, path);
    cfg
}
/// Before a legacy raw-scale file is replaced by its volts migration, keep the
/// original next to it (`<file>.v1-raw`), once. Nothing to keep for a default.
pub(super) fn keep_legacy_raw_copy(path: &std::path::Path) {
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
pub(super) fn sync_legacy_channels_into_extra(cfg: &mut LoadcellCalibrationFile) {
    let ch1 = cfg.extra_channels.entry("ch1".to_string()).or_default();
    if ch1.points.is_empty() && !cfg.points_ch1.is_empty() {
        ch1.points = cfg
            .points_ch1
            .iter()
            .map(|point| CalibrationPoint {
                expected: point.kg,
                raw: point.ch1_raw,
                ..Default::default()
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
                ..Default::default()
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
pub(super) fn sync_extra_channels_into_legacy(cfg: &mut LoadcellCalibrationFile) {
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
/// Switch the KG1000 calibration with the physical input, retaining both
/// profiles. An input with no saved profile starts uncalibrated: an AMP1
/// calibration never applies to P5 or the other way round.
pub fn switch_kg1000_input(cfg: &mut LoadcellCalibrationFile, input: Kg1000Input) {
    if input == cfg.kg1000_input {
        return;
    }
    sync_legacy_channels_into_extra(cfg);
    let previous = Kg50InputProfile {
        channel: cfg.extra_channels.remove("ch1"),
        thermal: cfg.thermal.remove("KG1000"),
        noise: cfg.noise.remove("KG1000"),
        captures: cfg
            .temperature_captures
            .remove("KG1000")
            .unwrap_or_default(),
    };
    cfg.kg1000_profiles
        .insert(cfg.kg1000_input.key().into(), previous);
    let next = cfg.kg1000_profiles.remove(input.key()).unwrap_or_default();
    // Clear the legacy copy so it cannot refill the new input's channel.
    cfg.ch1 = ChannelLinear::default();
    cfg.ch1_zero_raw = None;
    cfg.ch1_fit = None;
    cfg.points_ch1.clear();
    let channel = next.channel.unwrap_or_else(|| GenericCalibrationChannel {
        fit: Some(FitMeta {
            fit_type: Some("linear".to_string()),
            ..FitMeta::default()
        }),
        ..Default::default()
    });
    cfg.extra_channels.insert("ch1".into(), channel);
    if let Some(v) = next.thermal {
        cfg.thermal.insert("KG1000".into(), v);
    }
    if let Some(v) = next.noise {
        cfg.noise.insert("KG1000".into(), v);
    }
    cfg.temperature_captures
        .insert("KG1000".into(), next.captures);
    cfg.kg1000_input = input;
    sync_extra_channels_into_legacy(cfg);
    normalize_calibration(cfg);
}
/// The selected KG1000 input has no calibration yet (just switched to it).
pub fn kg1000_needs_calibration(cfg: &LoadcellCalibrationFile) -> bool {
    match cfg.extra_channels.get("ch1") {
        Some(ch1) => ch1.linear.m.is_none() && ch1.points.is_empty(),
        None => cfg.ch1.m.is_none() && cfg.points_ch1.is_empty(),
    }
}
/// The DAQ's on-board calibration packets apply only to the amplified inputs'
/// SD records (AMP1 KG1000, AMP2 KG50). P5 and P6 SD records keep
/// differential volts; their mass calibration is station-owned.
pub fn daq_board_calibration(cfg: &LoadcellCalibrationFile) -> LoadcellCalibrationFile {
    let mut result = cfg.clone();
    switch_kg50_input(&mut result, Kg50Input::Amp2);
    switch_kg1000_input(&mut result, Kg1000Input::Amp1);
    result
}
/// The KG1000 input a DAQ report proves the board was scanning:
/// `DAQ_LOADCELL_CHAMBER` for AMP1, tagged `DAQ_KG1000_SELECTED` for P5.
pub fn reported_kg1000_input(data_type: &str, values: &[Option<f32>]) -> Option<Kg1000Input> {
    match data_type {
        "DAQ_LOADCELL_CHAMBER" => Some(Kg1000Input::Amp1),
        "DAQ_KG1000_SELECTED" if values.first() == Some(&Some(1.0)) => {
            Some(Kg1000Input::P5Differential)
        }
        _ => None,
    }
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
