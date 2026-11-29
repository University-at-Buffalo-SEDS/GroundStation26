//! Thermal calibration and capture temperatures.

use super::*;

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
pub(super) fn thermal_key(sensor: &str) -> &str {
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
