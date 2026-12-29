use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

mod data_config;
mod normalize;
pub use data_config::*;
pub(crate) use normalize::*;

const DEFAULT_LAYOUT_PATH: &str = "layout/layout.json";
const DEFAULT_HITL_LAYOUT_PATH: &str = "layout/layout_hitl.json";
const DEFAULT_TEST_FIRE_LAYOUT_PATH: &str = "layout/layout_test_fire.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutConfig {
    #[serde(default)]
    pub flight_phase_version: u8,
    #[serde(default)]
    pub test_fire_mode: bool,
    /// How long after the launch-clock anchor the dashboard keeps its launch
    /// capture, in ms: set for the served mode
    /// ([`launch_capture_window_ms`]). Display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_capture_window_ms: Option<u32>,
    /// Integrated ground test (served layout only; omitted when false).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub igt_mode: bool,
    /// Live-diagram view per station mode (`normal`, `hitl`, `test_fire`,
    /// `testing`, `integrated_ground_test`): a topology id from
    /// `backend/layout/diagrams/`. A mode not listed gets
    /// [`crate::diagrams::default_view`]. docs/live-diagrams.md.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub live_diagrams: std::collections::BTreeMap<String, String>,
    /// The view for the mode this layout is served in (resolved from
    /// `live_diagrams`); the dashboard's Live diagrams tab opens it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_diagram: Option<String>,
    pub version: u32,
    #[serde(default)]
    pub branding: BrandingConfig,
    #[serde(default)]
    pub theme: ThemeConfig,
    #[serde(default = "default_main_tabs")]
    pub main_tabs: Vec<String>,
    pub connection_tab: ConnectionTabLayout,
    #[serde(default)]
    pub network_tab: NetworkTabLayout,
    pub actions_tab: ActionsTabLayout,
    pub data_tab: DataTabLayout,
    pub state_tab: StateTabLayout,
    #[serde(default)]
    pub battery: BatteryLayoutConfig,
    /// Which telemetry rows are GPS fixes and where latitude, longitude and
    /// altitude sit in them (map tracking, vehicle view, replay track).
    /// Omitted: the UI's built-in GPS types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gps: Option<GpsLayout>,
    /// Telemetry bindings of the watch companion's items, by item id
    /// (`docs/backend/watch-direct.md`); an item not listed keeps its built-in
    /// channels. The watch status (`/api/watch/status`) reads the same list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_items: Vec<WatchItemBinding>,
    /// The few readings the phone app shows on its lock-screen live status
    /// (iOS Live Activity, Android ongoing notification), in order, at most
    /// [`MAX_LIVE_SUMMARY_ITEMS`]. The station chooses them, with their labels
    /// and units, so the app names no vehicle channel itself. Omitted: the
    /// live status shows state, T-clock and abort only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live_summary: Vec<LiveSummaryItem>,
    /// Channels another board also measures: while `channel` has no fresh
    /// finite value, the UI shows `source`'s instead, labelled with the
    /// source's sender (e.g. the DAQ load cells and chamber PT from the HTFP
    /// live stream when the DAQ is off). Display only; nothing is recorded
    /// under the stood-in channel. Omitted: no stand-ins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stand_ins: Vec<StandIn>,
    /// Status channels that replace a reading with a label (e.g. "No
    /// sensor"): wherever the UI shows the reading (dashboard cards, Data
    /// readouts, the watch), a fresh status row whose value has a label shows
    /// that label instead of the number (docs/data-pipeline.md "Channel
    /// status"). Display only; the recorded values are unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channel_statuses: Vec<ChannelStatusBinding>,
}

/// One stand-in: `source` is shown for `channel` while `channel` has had no
/// finite value for `after_ms` (default 2000).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StandIn {
    pub channel: WatchChannel,
    pub source: WatchChannel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_ms: Option<u64>,
}

/// A reading (`data_type`, `sender_id`, `index`) and the status channel that
/// can stand in for it. `labels` maps a status value, as an integer in text
/// (`"1"`), to the text shown; a value not listed shows the reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelStatusBinding {
    pub data_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    #[serde(default)]
    pub index: usize,
    pub status: WatchChannel,
    pub labels: std::collections::BTreeMap<String, String>,
}

/// Readings a lock-screen live status has room for.
pub const MAX_LIVE_SUMMARY_ITEMS: usize = 4;

/// One reading on the phone's lock-screen live status: the newest finite
/// value of `channels`, shown as `label` `value` `unit` with `decimals`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveSummaryItem {
    pub label: String,
    /// Display unit of the channel values as stored (no conversion).
    #[serde(default)]
    pub unit: String,
    #[serde(default = "default_live_summary_decimals")]
    pub decimals: u8,
    pub channels: Vec<WatchChannel>,
}

fn default_live_summary_decimals() -> u8 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpsLayout {
    /// Data types carrying a fix, in preference order.
    pub data_types: Vec<String>,
    #[serde(default)]
    pub lat_index: usize,
    #[serde(default = "default_gps_lon_index")]
    pub lon_index: usize,
    #[serde(default = "default_gps_alt_index")]
    pub alt_index: usize,
}

fn default_gps_lon_index() -> usize {
    1
}

fn default_gps_alt_index() -> usize {
    2
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchItemBinding {
    pub id: String,
    /// The newest finite value of these channels is shown.
    pub channels: Vec<WatchChannel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchChannel {
    pub data_type: String,
    /// Only rows from this board; omitted: any sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    #[serde(default)]
    pub index: usize,
}

fn default_main_tabs() -> Vec<String> {
    vec![
        "state".to_string(),
        "connection-status".to_string(),
        "map".to_string(),
        "mission".to_string(),
        "vehicle".to_string(),
        "actions".to_string(),
        "firmware-update".to_string(),
        "calibration".to_string(),
        "messages".to_string(),
        "notifications".to_string(),
        "warnings".to_string(),
        "errors".to_string(),
        "data".to_string(),
        "network-topology".to_string(),
        "detailed".to_string(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BrandingConfig {
    pub app_name: Option<String>,
    pub dashboard_title: Option<String>,
    #[serde(default)]
    pub tab_labels: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeConfig {
    #[serde(default = "default_app_background")]
    pub app_background: String,
    #[serde(default = "default_panel_background")]
    pub panel_background: String,
    #[serde(default = "default_panel_background_alt")]
    pub panel_background_alt: String,
    #[serde(default = "default_overlay_background")]
    pub overlay_background: String,
    #[serde(default = "default_border")]
    pub border: String,
    #[serde(default = "default_border_strong")]
    pub border_strong: String,
    #[serde(default = "default_border_soft")]
    pub border_soft: String,
    #[serde(default = "default_text_primary")]
    pub text_primary: String,
    #[serde(default = "default_text_secondary")]
    pub text_secondary: String,
    #[serde(default = "default_text_muted")]
    pub text_muted: String,
    #[serde(default = "default_text_soft")]
    pub text_soft: String,
    #[serde(default = "default_button_background")]
    pub button_background: String,
    #[serde(default = "default_button_border")]
    pub button_border: String,
    #[serde(default = "default_button_text")]
    pub button_text: String,
    #[serde(default = "default_tab_shell_background")]
    pub tab_shell_background: String,
    #[serde(default = "default_tab_shell_border")]
    pub tab_shell_border: String,
    #[serde(default = "default_info_accent")]
    pub info_accent: String,
    #[serde(default = "default_info_background")]
    pub info_background: String,
    #[serde(default = "default_info_text")]
    pub info_text: String,
    #[serde(default = "default_success_text")]
    pub success_text: String,
    #[serde(default = "default_warning_background")]
    pub warning_background: String,
    #[serde(default = "default_warning_border")]
    pub warning_border: String,
    #[serde(default = "default_warning_text")]
    pub warning_text: String,
    #[serde(default = "default_error_background")]
    pub error_background: String,
    #[serde(default = "default_error_border")]
    pub error_border: String,
    #[serde(default = "default_error_text")]
    pub error_text: String,
    #[serde(default = "default_notification_background")]
    pub notification_background: String,
    #[serde(default = "default_notification_border")]
    pub notification_border: String,
    #[serde(default = "default_notification_text")]
    pub notification_text: String,
    #[serde(default = "default_main_tab_accents")]
    pub main_tab_accents: HashMap<String, String>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            app_background: default_app_background(),
            panel_background: default_panel_background(),
            panel_background_alt: default_panel_background_alt(),
            overlay_background: default_overlay_background(),
            border: default_border(),
            border_strong: default_border_strong(),
            border_soft: default_border_soft(),
            text_primary: default_text_primary(),
            text_secondary: default_text_secondary(),
            text_muted: default_text_muted(),
            text_soft: default_text_soft(),
            button_background: default_button_background(),
            button_border: default_button_border(),
            button_text: default_button_text(),
            tab_shell_background: default_tab_shell_background(),
            tab_shell_border: default_tab_shell_border(),
            info_accent: default_info_accent(),
            info_background: default_info_background(),
            info_text: default_info_text(),
            success_text: default_success_text(),
            warning_background: default_warning_background(),
            warning_border: default_warning_border(),
            warning_text: default_warning_text(),
            error_background: default_error_background(),
            error_border: default_error_border(),
            error_text: default_error_text(),
            notification_background: default_notification_background(),
            notification_border: default_notification_border(),
            notification_text: default_notification_text(),
            main_tab_accents: default_main_tab_accents(),
        }
    }
}

fn default_app_background() -> String {
    "#020617".to_string()
}
fn default_panel_background() -> String {
    "#0b1220".to_string()
}
fn default_panel_background_alt() -> String {
    "#0f172a".to_string()
}
fn default_overlay_background() -> String {
    "#020617ee".to_string()
}
fn default_border() -> String {
    "#334155".to_string()
}
fn default_border_strong() -> String {
    "#4b5563".to_string()
}
fn default_border_soft() -> String {
    "#1f2937".to_string()
}
fn default_text_primary() -> String {
    "#e5e7eb".to_string()
}
fn default_text_secondary() -> String {
    "#cbd5e1".to_string()
}
fn default_text_muted() -> String {
    "#94a3b8".to_string()
}
fn default_text_soft() -> String {
    "#9ca3af".to_string()
}
fn default_button_background() -> String {
    "#111827".to_string()
}
fn default_button_border() -> String {
    "#334155".to_string()
}
fn default_button_text() -> String {
    "#e5e7eb".to_string()
}
fn default_tab_shell_background() -> String {
    "#020617ee".to_string()
}
fn default_tab_shell_border() -> String {
    "#4b5563".to_string()
}
fn default_info_accent() -> String {
    "#60a5fa".to_string()
}
fn default_info_background() -> String {
    "#0b1a33".to_string()
}
fn default_info_text() -> String {
    "#bfdbfe".to_string()
}
fn default_success_text() -> String {
    "#22c55e".to_string()
}
fn default_warning_background() -> String {
    "#451a03".to_string()
}
fn default_warning_border() -> String {
    "#f59e0b".to_string()
}
fn default_warning_text() -> String {
    "#fde68a".to_string()
}
fn default_error_background() -> String {
    "#450a0a".to_string()
}
fn default_error_border() -> String {
    "#ef4444".to_string()
}
fn default_error_text() -> String {
    "#fecaca".to_string()
}
fn default_notification_background() -> String {
    "#0b1f4d".to_string()
}
fn default_notification_border() -> String {
    "#2563eb".to_string()
}
fn default_notification_text() -> String {
    "#bfdbfe".to_string()
}
fn default_main_tab_accents() -> HashMap<String, String> {
    HashMap::from([
        ("state".to_string(), "#38bdf8".to_string()),
        ("connection-status".to_string(), "#06b6d4".to_string()),
        ("detailed".to_string(), "#0ea5e9".to_string()),
        ("map".to_string(), "#22c55e".to_string()),
        ("actions".to_string(), "#a78bfa".to_string()),
        ("firmware-update".to_string(), "#22d3ee".to_string()),
        ("calibration".to_string(), "#14b8a6".to_string()),
        ("messages".to_string(), "#64748b".to_string()),
        ("notifications".to_string(), "#3b82f6".to_string()),
        ("warnings".to_string(), "#facc15".to_string()),
        ("errors".to_string(), "#ef4444".to_string()),
        ("data".to_string(), "#f97316".to_string()),
        ("network-topology".to_string(), "#8b5cf6".to_string()),
    ])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionTabLayout {
    pub sections: Vec<ConnectionSection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionSection {
    pub kind: ConnectionSectionKind,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NetworkTabLayout {
    #[serde(default)]
    pub enabled: bool,
    pub title: Option<String>,
    #[serde(default)]
    pub expected_boards: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionSectionKind {
    BoardStatus,
    Latency,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataTabLayout {
    pub tabs: Vec<DataTabSpec>,
    #[serde(default)]
    pub sender_split_data_types: Vec<String>,
    #[serde(default)]
    pub default_display_filter: Option<DataDisplayFilter>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataTabSpec {
    pub id: String,
    pub label: String,
    pub channels: Vec<String>,
    pub chart: Option<DataTabChart>,
    pub chart_groups: Option<Vec<DataChartGroup>>,
    pub subtabs: Option<Vec<DataSubtabSpec>>,
    pub boolean_labels: Option<BooleanLabels>,
    pub channel_boolean_labels: Option<Vec<BooleanLabels>>,
    pub channel_formatters: Option<Vec<ValueFormatter>>,
    pub show_min_max: Option<bool>,
    #[serde(default)]
    pub display_filter: Option<DataDisplayFilter>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataSubtabSpec {
    pub id: String,
    pub label: String,
    pub data_type: Option<String>,
    pub sender_id: Option<String>,
    pub channels: Option<Vec<String>>,
    pub chart: Option<DataTabChart>,
    pub chart_groups: Option<Vec<DataChartGroup>>,
    pub summary_items: Option<Vec<DataSummaryItem>>,
    pub boolean_labels: Option<BooleanLabels>,
    pub channel_boolean_labels: Option<Vec<BooleanLabels>>,
    pub channel_formatters: Option<Vec<ValueFormatter>>,
    pub show_min_max: Option<bool>,
    #[serde(default)]
    pub display_filter: Option<DataDisplayFilter>,
    /// An external board's live ingest stream (`HTFP`): the UI shows that
    /// stream's status card (`GET /api/ingest/live/<board>`) on this subtab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_ingest_status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataChartGroup {
    pub title: Option<String>,
    pub data_type: Option<String>,
    pub sender_id: Option<String>,
    pub labels: Option<Vec<String>>,
    pub channels: Vec<usize>,
    pub chart_series: Option<Vec<ChartSeriesSpec>>,
    pub scale_mode: Option<DataChartScaleMode>,
    #[serde(default)]
    pub display_filter: Option<DataDisplayFilter>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataChartScaleMode {
    Shared,
    PerSeries,
}

#[cfg(test)]
mod observer_mode_layout_tests {
    use super::*;
    #[test]
    fn primary_mode_selects_actions_independently_of_observer_build() {
        use crate::station_mode::Mode;
        for (mode, file) in [
            (Mode::Hitl, DEFAULT_HITL_LAYOUT_PATH),
            (Mode::Normal, DEFAULT_LAYOUT_PATH),
            (Mode::TestFire, DEFAULT_TEST_FIRE_LAYOUT_PATH),
        ] {
            let path = default_layout_path(mode);
            assert!(path.ends_with(file));
            let layout: LayoutConfig =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert!(!layout.actions_tab.actions.is_empty());
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod vehicle_binding_tests;
