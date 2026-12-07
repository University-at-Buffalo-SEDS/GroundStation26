//! Data tab, display filters and battery layout configuration.

use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataSummaryItem {
    pub label: String,
    pub data_type: String,
    pub index: usize,
    pub sender_id: Option<String>,
    pub formatter: Option<ValueFormatter>,
    pub boolean_labels: Option<BooleanLabels>,
    pub show_min_max: Option<bool>,
    #[serde(default)]
    pub display_filter: Option<DataDisplayFilter>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataDisplayFilter {
    #[serde(default = "default_data_display_filter_enabled")]
    pub enabled: bool,
    pub kind: DataDisplayFilterKind,
    #[serde(default)]
    pub window_ms: Option<u64>,
    #[serde(default)]
    pub cutoff_hz: Option<f32>,
    #[serde(default)]
    pub alpha: Option<f32>,
    #[serde(default)]
    pub deadband: Option<f32>,
    #[serde(default)]
    pub max_rate_per_sec: Option<f32>,
}
pub(super) fn default_data_display_filter_enabled() -> bool {
    true
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataDisplayFilterKind {
    Raw,
    TimeAverage,
    LowPass,
    HighPass,
    ExponentialAverage,
    Median,
    MinMax,
    Deadband,
    RateLimit,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BatteryLayoutConfig {
    #[serde(default)]
    pub estimator: BatteryEstimatorConfig,
    #[serde(default)]
    pub sources: Vec<BatterySourceConfig>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatteryEstimatorConfig {
    #[serde(default = "default_battery_window_seconds")]
    pub window_seconds: u64,
    #[serde(default = "default_battery_min_drop_rate_v_per_min")]
    pub min_drop_rate_v_per_min: f32,
}
impl Default for BatteryEstimatorConfig {
    fn default() -> Self {
        Self {
            window_seconds: default_battery_window_seconds(),
            min_drop_rate_v_per_min: default_battery_min_drop_rate_v_per_min(),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatterySourceConfig {
    pub id: String,
    pub label: String,
    pub sender_id: String,
    #[serde(default = "default_battery_input_data_type")]
    pub input_data_type: String,
    pub percent_data_type: String,
    pub drop_rate_data_type: String,
    pub remaining_minutes_data_type: String,
    pub empty_voltage: f32,
    pub full_voltage: f32,
    #[serde(default = "default_battery_curve_exponent")]
    pub curve_exponent: f32,
}
pub(super) fn default_battery_window_seconds() -> u64 {
    300
}
pub(super) fn default_battery_min_drop_rate_v_per_min() -> f32 {
    0.000001
}
pub(super) fn default_battery_input_data_type() -> String {
    "BATTERY_VOLTAGE".to_string()
}
pub(super) fn default_battery_curve_exponent() -> f32 {
    1.0
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataTabChart {
    pub enabled: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionsTabLayout {
    #[serde(default)]
    pub disable_actions_by_default: bool,
    #[serde(default = "default_show_flight_setup")]
    pub show_flight_setup: bool,
    #[serde(default = "default_show_fill_targets")]
    pub show_fill_targets: bool,
    #[serde(default = "default_fill_targets_require_actions_enabled")]
    pub fill_targets_require_actions_enabled: bool,
    pub actions: Vec<ActionSpec>,
    /// Display names of controls that are not buttons in `actions` (the
    /// HITL interlock toggles), by command name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controls: Vec<ControlLabel>,
    /// The fluids of `/api/fill_targets` the fill-target editors show, in
    /// order, with their names. Omitted: the UI's built-in list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fill_target_fluids: Vec<FillTargetFluid>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FillTargetFluid {
    /// The fluid's key in the fill-targets document (`nitrogen`, `nitrous`).
    pub id: String,
    pub label: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlLabel {
    pub cmd: String,
    pub label: String,
}
pub(super) fn default_show_flight_setup() -> bool {
    true
}
pub(super) fn default_show_fill_targets() -> bool {
    true
}
pub(super) fn default_fill_targets_require_actions_enabled() -> bool {
    true
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionSpec {
    #[serde(default)]
    pub group: String,
    pub label: String,
    pub cmd: String,
    pub border: String,
    pub bg: String,
    pub fg: String,
    #[serde(default)]
    pub illuminated: bool,
    #[serde(default)]
    pub spacer_before: bool,
    #[serde(default)]
    pub spacer_after: bool,
    #[serde(default)]
    pub new_row_before: bool,
    #[serde(default)]
    pub new_row_after: bool,
    #[serde(default)]
    pub spacer_row_before: bool,
    #[serde(default)]
    pub spacer_row_after: bool,
    /// Actions-tab section, assigned at load from
    /// [`crate::sequences::control_section`]; a layout file cannot override it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<crate::sequences::ControlSection>,
    /// The section's operator label ([`crate::sequences::ControlSection::label`]),
    /// assigned with `section`; a layout file cannot override it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_label: Option<String>,
    /// The button's colour role ([`crate::sequences::control_role`]), assigned
    /// with `section`; a layout file cannot override it. Clients colour the
    /// button from their shared role table; `bg`/`border`/`fg` stay for
    /// older clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The confirmation the client shows before sending this command,
    /// assigned at load (for example [`crate::fc_kalman::confirmation`]); a
    /// layout file cannot override it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ActionConfirm>,
}
/// A command's confirmation dialog: title, message and confirm button.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionConfirm {
    pub title: String,
    pub message: String,
    pub button: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateTabLayout {
    pub states: Vec<StateLayout>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateLayout {
    pub states: Vec<String>,
    pub sections: Vec<StateSection>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSection {
    pub title: Option<String>,
    pub widgets: Vec<StateWidget>,
    pub style: Option<StateSectionStyle>,
    #[serde(default)]
    pub value_layout: StateSectionValueLayout,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StateSectionValueLayout {
    #[default]
    Auto,
    Vertical,
    Horizontal,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateWidget {
    pub kind: StateWidgetKind,
    pub data_type: Option<String>,
    pub chart_series: Option<Vec<ChartSeriesSpec>>,
    pub items: Option<Vec<SummaryItem>>,
    pub chart_title: Option<String>,
    pub width: Option<f64>,
    pub height: Option<f64>,
    #[serde(default)]
    pub full_width: bool,
    #[serde(default)]
    pub width_fraction: Option<f64>,
    pub actions: Option<Vec<String>>,
    pub valves: Option<Vec<SummaryItem>>,
    pub valve_colors: Option<ValveColorSet>,
    pub boolean_labels: Option<BooleanLabels>,
    pub valve_labels: Option<Vec<BooleanLabels>>,
    pub summary_style: Option<SummaryCardStyle>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChartSeriesSpec {
    pub data_type: String,
    pub index: usize,
    pub sender_id: Option<String>,
    pub label: Option<String>,
    #[serde(default)]
    pub display_filter: Option<DataDisplayFilter>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BooleanLabels {
    pub true_label: String,
    pub false_label: String,
    pub unknown_label: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValveColor {
    pub bg: String,
    pub border: String,
    pub fg: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValveColorSet {
    pub open: Option<ValveColor>,
    pub closed: Option<ValveColor>,
    pub unknown: Option<ValveColor>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryItem {
    pub label: String,
    pub index: usize,
    pub formatter: Option<ValueFormatter>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSectionStyle {
    pub background: Option<String>,
    pub border: Option<String>,
    pub title_color: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryCardStyle {
    pub background: Option<String>,
    pub border: Option<String>,
    pub label_color: Option<String>,
    pub value_color: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValueFormatter {
    pub kind: Option<ValueFormatKind>,
    pub precision: Option<usize>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ValueFormatKind {
    #[default]
    Number,
    Integer,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateWidgetKind {
    BoardStatus,
    Summary,
    Chart,
    ValveState,
    Map,
    Actions,
}
pub fn layout_path() -> PathBuf {
    if let Ok(path) = std::env::var("GS_LAYOUT_PATH") {
        return PathBuf::from(path);
    }

    default_layout_path(presentation_mode())
}
// A recovery station displays the primary's current/last-known mode. This
// never changes local execution capabilities or the RRLS read-only command gate.
pub(super) fn presentation_mode() -> crate::station_mode::Mode {
    if crate::rrls::is_rrls() {
        crate::station_mode::snapshot()
            .effective_mode
            .unwrap_or(crate::station_mode::Mode::Normal)
    } else {
        crate::station_mode::local_mode()
    }
}
pub(crate) fn default_layout_path(mode: crate::station_mode::Mode) -> PathBuf {
    let relative = match mode {
        crate::station_mode::Mode::Hitl => DEFAULT_HITL_LAYOUT_PATH,
        crate::station_mode::Mode::TestFire => DEFAULT_TEST_FIRE_LAYOUT_PATH,
        _ => DEFAULT_LAYOUT_PATH,
    };
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
}
pub fn load_layout() -> Result<LayoutConfig, String> {
    load_layout_file(&layout_path(), presentation_mode())
}
/// The layout a station in `mode` presents, for a saved-data replay of a
/// recording made in that mode. The station's own (possibly custom) layout is
/// used when `mode` is the mode it presents now; otherwise the shipped
/// default for `mode`. Never changes the station mode or its live layout.
pub(crate) fn load_layout_for_mode(
    mode: crate::station_mode::Mode,
) -> Result<LayoutConfig, String> {
    if mode == presentation_mode() {
        return load_layout();
    }
    load_layout_file(&default_layout_path(mode), mode)
}
pub(super) fn load_layout_file(
    path: &std::path::Path,
    mode: crate::station_mode::Mode,
) -> Result<LayoutConfig, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read layout file {path:?}: {e}"))?;
    let mut value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid layout JSON: {e}"))?;
    canonicalize_legacy_type_names(&mut value);
    let mut layout: LayoutConfig =
        serde_json::from_value(value).map_err(|e| format!("Invalid layout JSON: {e}"))?;
    normalize_flight_phases(&mut layout)?;
    normalize_live_summary(&mut layout.live_summary);
    apply_runtime_layout_overrides(&mut layout, mode);
    assign_control_sections(&mut layout);
    Ok(layout)
}
/// Keeps the live-status readings a phone can show: a label and at least one
/// named channel each, at most [`MAX_LIVE_SUMMARY_ITEMS`], up to 6 decimals.
pub(super) fn normalize_live_summary(items: &mut Vec<LiveSummaryItem>) {
    for item in items.iter_mut() {
        item.label = item.label.trim().to_string();
        item.unit = item.unit.trim().to_string();
        item.decimals = item.decimals.min(6);
        item.channels.retain(|c| !c.data_type.trim().is_empty());
    }
    items.retain(|item| !item.label.is_empty() && !item.channels.is_empty());
    items.truncate(MAX_LIVE_SUMMARY_ITEMS);
}
/// Renames legacy telemetry type names (and the matching human label) in a
/// layout, diagram or saved view: a custom layout, SD import manifest or
/// portable replay saved before the ox tank PT rename names
/// FUEL_TANK_PRESSURE, which the station now publishes as OX_TANK_PRESSURE.
/// Only whole strings are replaced. Returns whether anything changed.
pub(crate) fn canonicalize_legacy_type_names(value: &mut serde_json::Value) -> bool {
    fn renamed(text: &str) -> Option<&'static str> {
        match text {
            crate::telemetry_schema::LEGACY_FUEL_TANK_PRESSURE => {
                Some(crate::telemetry_schema::OX_TANK_PRESSURE)
            }
            "Fuel Tank Pressure" => Some("Ox Tank Pressure"),
            "Fuel tank pressure" => Some("Ox tank pressure"),
            "FUEL TANK PRESSURE" => Some("OX TANK PRESSURE"),
            _ => None,
        }
    }
    fn walk(v: &mut serde_json::Value, changed: &mut bool) {
        match v {
            serde_json::Value::String(text) => {
                if let Some(new) = renamed(text) {
                    *text = new.to_string();
                    *changed = true;
                }
            }
            serde_json::Value::Object(map) => {
                // Keys too: maps keyed by data type (e.g. per-type settings).
                let legacy: Vec<String> = map
                    .keys()
                    .filter(|k| renamed(k).is_some())
                    .cloned()
                    .collect();
                for key in legacy {
                    let new = renamed(&key).unwrap().to_string();
                    if let Some(item) = map.remove(&key) {
                        map.entry(new).or_insert(item);
                        *changed = true;
                    }
                }
                map.values_mut().for_each(|v| walk(v, changed));
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| walk(v, changed)),
            _ => {}
        }
    }
    let mut changed = false;
    walk(value, &mut changed);
    changed
}
