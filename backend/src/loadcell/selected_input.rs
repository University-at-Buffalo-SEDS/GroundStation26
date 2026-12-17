//! What the calibration tab needs about each DAQ load cell's selected input:
//! its name and connector, the unit its readings arrive in, its capture
//! limits and whether it still needs a calibration. Every value here is the
//! station's; the UI keeps no per-sensor constants.

use super::*;

/// One DAQ load-cell input as the calibration tab shows it
/// (`/api/calibration_config` `sensors[].input`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SensorInputSpec {
    /// The setting value (`amp1`, `p5_differential`, `amp2`, `p6_differential`).
    pub id: String,
    pub label: String,
    pub connector: String,
    /// The selected input has no calibration yet: capture a zero and a span.
    pub needs_calibration: bool,
}

/// AMP1 and AMP2 carry the same physical outlier band as the legacy raw
/// scale (1e-6 legacy raw = 1e-6 * k volts).
const AMPLIFIED_OUTLIER_FLOOR_V: f64 = 1.0e-6 * LEGACY_RAW_TO_VOLTS as f64;
/// Differential inputs: 1e-6 V (P6: about 0.02 kg; P5: about 0.2 kg).
const DIFFERENTIAL_OUTLIER_FLOOR_V: f64 = 1.0e-6;
/// AMP1 KG1000 spread limit: legacy raw 2.5e-4 (about 2.4 kg), 4.343 mV.
/// A quiet AMP1 zero has MAD near legacy raw 2e-5 (about 0.2 kg).
const AMP1_MAX_SPREAD_V: f64 = 2.5e-4 * LEGACY_RAW_TO_VOLTS as f64;
/// AMP1: 1 mV of first-to-last-third change is about 0.55 kg.
const AMP1_MAX_SETTLE_V: f64 = 1.0e-3;
/// P5 reads about 4.56 uV per kg (4.56 mV at 1000 kg). The MCP3564R at gain
/// 4 has 2-3 uV of noise; 10 uV of spread (about 2.2 kg, the AMP1 limit in
/// kg) leaves 4x headroom.
const P5_MAX_SPREAD_V: f64 = 1.0e-5;
/// P5: 5 uV (about 1.1 kg) of first-to-last-third change. A third of a 200
/// sample capture averages noise to about 0.3 uV, so this is far above noise.
const P5_MAX_SETTLE_V: f64 = 5.0e-6;
/// P5 rails sit 2 % inside the x4 full scale (+/-VREF/4): codes at the very
/// edge are already clipped. There is no amplifier floor: a P5 bridge reads
/// near 0 V without load.
const P5_RAIL_FRACTION: f64 = 0.98;
/// P6 noise was about 4e-6 V (0.09 kg); 2e-5 V is about 0.45 kg.
const P6_MAX_SPREAD_V: f64 = 2.0e-5;
/// P6: 1e-5 V is about 0.23 kg on the field KG50 calibration (~22.8 kg/mV).
const P6_MAX_SETTLE_V: f64 = 1.0e-5;
/// AMP2: no measured scale yet, 0.1 % of the nominal 2.4 V full scale.
const AMP2_MAX_SPREAD_V: f64 = 2.4e-3;
const AMP2_MAX_SETTLE_V: f64 = 2.4e-3;

fn channel_empty(cfg: &LoadcellCalibrationFile, channel: &str) -> bool {
    cfg.extra_channels
        .get(channel)
        .is_none_or(|c| c.linear.m.is_none() && c.points.is_empty())
}

/// The selected input, unit and capture limits of DAQ load cell `data_type`
/// under `cfg`; `None` for other sensors. `rails` false (the station's own
/// flight model publishes kg, not volts) leaves the rails out.
pub fn selected_input_for(
    cfg: &LoadcellCalibrationFile,
    data_type: &str,
    rails: bool,
) -> Option<(SensorInputSpec, &'static str, CaptureLimits)> {
    let vref = cfg.mcp_vref_v as f64;
    let (id, label, connector, unit, low, high, spread, settle, floor, needs) = match data_type {
        "KG1000" => match cfg.kg1000_input {
            Kg1000Input::Amp1 => (
                "amp1",
                "AMP1 amplifier",
                "P7",
                "V",
                KG1000_LOW_RAIL_V as f64,
                mcp_reference::unity_full_scale_v(cfg.mcp_vref_v) as f64,
                AMP1_MAX_SPREAD_V,
                AMP1_MAX_SETTLE_V,
                AMPLIFIED_OUTLIER_FLOOR_V,
                kg1000_needs_calibration(cfg),
            ),
            Kg1000Input::P5Differential => {
                let rail = vref / 4.0 * P5_RAIL_FRACTION;
                (
                    "p5_differential",
                    "P5 differential (x4)",
                    "P5 pins 3/4",
                    "mV",
                    -rail,
                    rail,
                    P5_MAX_SPREAD_V,
                    P5_MAX_SETTLE_V,
                    DIFFERENTIAL_OUTLIER_FLOOR_V,
                    kg1000_needs_calibration(cfg),
                )
            }
        },
        "KG50" => match cfg.kg50_input {
            Kg50Input::Amp2 => {
                let fs = mcp_reference::unity_full_scale_v(cfg.mcp_vref_v) as f64;
                (
                    "amp2",
                    "AMP2 amplifier",
                    "P8",
                    "V",
                    -fs,
                    fs,
                    AMP2_MAX_SPREAD_V,
                    AMP2_MAX_SETTLE_V,
                    AMPLIFIED_OUTLIER_FLOOR_V,
                    channel_empty(cfg, "kg50"),
                )
            }
            Kg50Input::P6Differential => {
                let fs = mcp_reference::p6_full_scale_v(cfg.mcp_vref_v) as f64;
                (
                    "p6_differential",
                    "P6 differential (x16)",
                    "P6 pins 3/4",
                    "mV",
                    -fs,
                    fs,
                    P6_MAX_SPREAD_V,
                    P6_MAX_SETTLE_V,
                    DIFFERENTIAL_OUTLIER_FLOOR_V,
                    channel_empty(cfg, "kg50"),
                )
            }
        },
        _ => return None,
    };
    Some((
        SensorInputSpec {
            id: id.into(),
            label: label.into(),
            connector: connector.into(),
            needs_calibration: needs,
        },
        unit,
        CaptureLimits {
            rail_low: rails.then_some(low),
            rail_high: rails.then_some(high),
            max_spread: spread,
            max_settle: settle,
            outlier_floor: Some(floor),
            refuse_unsteady: true,
        },
    ))
}

/// Fill each station-store DAQ load cell of `layout` with its selected input,
/// reading unit and capture limits. Limits a calibration config file sets
/// itself are kept.
/// Serve the recalibration suggestion threshold (station parameter
/// `recalibrate_offset_kg`) on every kg sensor.
pub fn apply_recalibrate_offset(layout: &mut CalibrationTabLayout, offset_kg: f64) {
    for sensor in &mut layout.sensors {
        sensor.recalibrate_offset =
            (sensor.expected_label == "kg" && offset_kg.is_finite()).then_some(offset_kg);
    }
}
pub fn apply_selected_inputs(layout: &mut CalibrationTabLayout, cfg: &LoadcellCalibrationFile) {
    let rails = daq_rails_apply();
    for sensor in layout.sensors.iter_mut().filter(|s| s.store.is_none()) {
        let Some((input, unit, limits)) = selected_input_for(cfg, &sensor.data_type, rails) else {
            continue;
        };
        sensor.input = Some(input);
        sensor.raw_label = unit.into();
        sensor.capture_limits.get_or_insert(limits);
    }
}

#[cfg(test)]
#[path = "selected_input_tests.rs"]
mod selected_input_tests;
