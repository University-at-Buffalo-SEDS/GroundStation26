//! Network health, time and topology messages, and flight-phase helpers.

use super::*;

/// RF BOARD_HEALTH words 16..21 ("RFT1" tag). Timing and high-water cover the
/// interval since the previous report; stale drops are cumulative.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct RfTxTiming {
    /// Canonical ACK frames whose UART DMA completed in the interval.
    pub ack_frames: u32,
    /// Mean ACK enqueue-to-DMA-complete time, ms (0 without samples).
    pub ack_mean_ms: u32,
    /// Maximum ACK enqueue-to-DMA-complete time, ms.
    pub ack_max_ms: u32,
    /// Highest owned radio TX queue depth, descriptors.
    pub queue_high_water: u32,
    /// Ordinary frames dropped for exceeding the queue age limit since boot.
    pub stale_drops: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct NetworkBoardHealthEntry {
    /// Host CPU/package sensor; unsupported platforms report unavailable.
    #[serde(default)]
    pub cpu_temperature_centi_c: Option<i32>,
    #[serde(default)]
    pub cpu_temperature_age_ms: u64,
    #[serde(default)]
    pub diagnostics: Option<BoardDiagnostics>,
    pub sender_id: String,
    pub healthy: bool,
    pub age_ms: u64,
    pub last_seen_ms: u64,
    pub disconnects: u64,
    pub reconnects: u64,
    pub rx_observations: u64,
    pub observed_ms: u64,
    pub offline_ms: u64,
    pub longest_outage_ms: u64,
    pub current_outage_ms: u64,
    /// Latest packet's board network time minus station receive time. A large
    /// value means the board's clock is not synced to the station.
    #[serde(default)]
    pub clock_offset_ms: Option<i64>,
    /// Further health lines the station describes for this board (the FC's
    /// SD card and Kalman filter), rendered generically by the client.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_lines: Vec<BackendHealthLine>,
}
/// One "name · badge · value" health line the client renders as given.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default, Hash)]
pub struct BackendHealthLine {
    /// Stable key ("sd", "kalman").
    pub key: String,
    /// Short name ("Kalman").
    pub name: String,
    /// Badge text ("Running", "Armed", "Disabled", "Unknown").
    pub badge: String,
    /// healthy, warning, unhealthy, neutral or stale.
    pub tone: String,
    pub value: String,
}
/// The station's own time: network-time quality (it normally leads, so this
/// is "reference"; an RRLS following the GS reports its sync) and the
/// absolute-UTC source ("UTC via GPS +-X ms", "via NTP", "unsynced").
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct StationTimeStatus {
    /// 0 unsynced, 1 acquiring, 2 locked, 3 holdover.
    pub sync_state: u8,
    pub is_reference: bool,
    pub stratum: u8,
    /// Network-time error bound, microseconds (`None` unknown).
    pub error_bound_us: Option<u64>,
    /// "gps", "ntp", "held" or "unsynced".
    pub utc_source: String,
    /// Absolute UTC error bound, microseconds (`None` unknown).
    pub utc_bound_us: Option<u64>,
    /// GPS reporting delay in use, microseconds, and whether it was learned
    /// against NTP (else the default).
    #[serde(default)]
    pub gps_delay_us: i64,
    #[serde(default)]
    pub gps_delay_learned: bool,
    /// Time-base epoch, step policy and the last step (SEDSnet 6).
    #[serde(default)]
    pub time_base: NetworkTimeBase,
}
/// The station's network time base: SEDSnet starts a new epoch on every step
/// of the network clock (an operator or host UTC correction over 1 s while
/// steps are allowed) and followers adopt it within an exchange.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct NetworkTimeBase {
    /// Epoch of the station's network clock.
    pub epoch: u16,
    /// Newest epoch heard on the network; above `epoch` the station is
    /// re-anchoring to it.
    pub newest_seen_epoch: u16,
    /// The station holds its clock until its source adopts its epoch.
    pub holding: bool,
    /// A local time source may step the network clock now (Startup/Idle or
    /// no board locked); otherwise every correction slews at 20 ppm.
    pub steps_allowed: bool,
    /// Steps and epoch changes since the station started.
    pub steps: u32,
    /// The most recent step or epoch change.
    pub last_step: Option<NetworkTimeStep>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct NetworkTimeStep {
    /// New reading minus old reading, ms (0 for an epoch rename).
    pub delta_ms: i64,
    /// "local_source", "explicit", "utc_anchor", "source_epoch", "resync",
    /// "diverged", "renamed", "joined" or "raised".
    pub reason: String,
    pub from_epoch: u16,
    pub to_epoch: u16,
    /// Age of the step, ms.
    pub age_ms: u64,
}
impl NetworkTimeBase {
    pub fn from_status(status: &sedsnet::timesync::TimeSyncStatus) -> Self {
        Self {
            epoch: status.epoch,
            newest_seen_epoch: status.newest_seen_epoch,
            holding: status.holding,
            steps_allowed: status.steps_allowed,
            steps: status.steps,
            last_step: status.last_step.map(|step| NetworkTimeStep {
                delta_ms: step.delta_ns / 1_000_000,
                reason: step.reason.name().to_string(),
                from_epoch: step.from_epoch,
                to_epoch: step.to_epoch,
                age_ms: step.age_ms,
            }),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct NetworkTopologyMsg {
    /// Station time quality; missing from older backends.
    #[serde(default)]
    pub station_time: Option<StationTimeStatus>,
    #[serde(default)]
    pub health: Vec<NetworkBoardHealthEntry>,
    pub generated_ms: u64,
    #[serde(default)]
    pub simulated: bool,
    #[serde(default)]
    pub nodes: Vec<NetworkTopologyNode>,
    #[serde(default)]
    pub links: Vec<NetworkTopologyLink>,
    #[serde(default)]
    pub traffic: Option<NetworkTrafficSnapshot>,
    /// The station's links to the systems it depends on (the fill system,
    /// the AV bay, the RRLS), judged from what it already tracks
    /// (`link_health.rs`). Missing from older backends.
    #[serde(default)]
    pub link_health: Vec<NetworkLinkHealth>,
}
/// How the station currently hears one link.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LinkHealthState {
    /// Heard within `stale_after_ms`.
    Fresh,
    /// Last heard between `stale_after_ms` and `lost_after_ms` ago.
    Stale,
    /// Not heard for `lost_after_ms`, or never heard.
    Lost,
    /// Reachable but not carrying traffic now (an RRLS relay on standby).
    Idle,
    /// The station cannot tell (no recovery radio on this station).
    Unknown,
}
/// One link the station depends on, as the live diagrams show it.
///
/// `state` is the judgement at `generated_ms`. A client that keeps showing
/// the entry ages it itself: `age_ms` plus the time since the message
/// arrived, against `stale_after_ms` and `lost_after_ms` (when both are
/// given), so a link turns stale even while no new message arrives.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct NetworkLinkHealth {
    /// Stable id a diagram binds to (`{"status": "link:<id>"}`).
    pub id: String,
    pub label: String,
    pub state: LinkHealthState,
    /// Age of the newest evidence on this link at `generated_ms`.
    #[serde(default)]
    pub age_ms: Option<u64>,
    #[serde(default)]
    pub stale_after_ms: Option<u64>,
    #[serde(default)]
    pub lost_after_ms: Option<u64>,
    /// Short text shown beside the state ("3 of 4 boards · DAQ silent").
    pub summary: String,
    /// Longer explanation for tooltips and details.
    #[serde(default)]
    pub detail: Option<String>,
}
pub(super) fn default_true() -> bool {
    true
}
pub fn u8_to_flight_state(value: u8) -> Option<FlightState> {
    match value {
        0 => Some(FlightState::Startup),
        1 => Some(FlightState::Idle),
        2 => Some(FlightState::PreFill),
        3 => Some(FlightState::FillTest),
        4 => Some(FlightState::NitrogenFill),
        5 => Some(FlightState::NitrousFill),
        6 => Some(FlightState::Armed),
        7 => Some(FlightState::Launch),
        8 => Some(FlightState::Ascent),
        9 => Some(FlightState::Coast),
        10 => Some(FlightState::Apogee),
        11 => Some(FlightState::Descent),
        12 => Some(FlightState::Reefing),
        13 => Some(FlightState::Landed),
        14 => Some(FlightState::Recovery),
        15 => Some(FlightState::Aborted),
        16 => Some(FlightState::InFlight),
        _ => None,
    }
}
/// Application phase names corresponding to the FC's global-state wire bytes.
pub(crate) const FLIGHT_PHASE_VERSION: u8 = 1;
pub(crate) fn canonical_phase_key(phase: &str, version: u8) -> &str {
    if phase.eq_ignore_ascii_case("ParachuteDeploy") {
        "Descent"
    } else if version == 0 && phase.eq_ignore_ascii_case("Descent") {
        "Reefing"
    } else {
        phase
    }
}
/// Preserve the wire meaning of phase-indexed settings written by older GS
/// builds. Validate the complete replacement before changing the caller's map.
pub(crate) fn normalize_phase_map<T: Clone>(
    phases: &mut std::collections::BTreeMap<String, T>,
    version: u8,
) -> Result<(), &'static str> {
    if version > FLIGHT_PHASE_VERSION {
        return Err("Unsupported flight phase version");
    }
    let mut next = std::collections::BTreeMap::new();
    for (phase, value) in phases.iter() {
        if next
            .insert(
                canonical_phase_key(phase, version).to_owned(),
                value.clone(),
            )
            .is_some()
        {
            return Err("Conflicting legacy and current flight phase names");
        }
    }
    *phases = next;
    Ok(())
}
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TelemetryRow {
    pub timestamp_ms: i64,
    pub data_type: String,
    #[serde(default)]
    pub sender_id: String,
    pub values: Vec<Option<f32>>,
    /// Bit i set: values[i] is over range (ADC beyond full scale) and is
    /// None in `values` (docs/data-pipeline.md "Over-range values").
    #[serde(default)]
    pub over_range: u32,
    /// Bit i set: that over-range value was below -full scale.
    #[serde(default)]
    pub over_range_low: u32,
}
impl TelemetryRow {
    /// A row from marked values (`Some(±Inf)` = over range): the markers
    /// become None plus the over-range bits.
    pub fn marked(
        timestamp_ms: i64,
        data_type: String,
        sender_id: String,
        mut values: Vec<Option<f32>>,
    ) -> Self {
        let (over_range, over_range_low) = crate::over_range::split(&mut values);
        Self {
            timestamp_ms,
            data_type,
            sender_id,
            values,
            over_range,
            over_range_low,
        }
    }

    /// The values with over-range positions as `Some(±Inf)` again.
    pub fn marked_values(&self) -> Vec<Option<f32>> {
        let mut values = self.values.clone();
        crate::over_range::mark(&mut values, self.over_range, self.over_range_low);
        values
    }

    /// values[i] is over range.
    pub fn is_over_range(&self, i: usize) -> bool {
        i < 32 && self.over_range & (1 << i) != 0
    }
}
impl Serialize for TelemetryRow {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let source = crate::telemetry_provenance::source(self);
        let fields = 4
            + usize::from(source.is_some())
            + usize::from(self.over_range != 0)
            + usize::from(self.over_range != 0 && self.over_range_low != 0);
        let mut row = serializer.serialize_struct("TelemetryRow", fields)?;
        row.serialize_field("timestamp_ms", &self.timestamp_ms)?;
        row.serialize_field("data_type", &self.data_type)?;
        row.serialize_field("sender_id", &self.sender_id)?;
        row.serialize_field("values", &self.values)?;
        if let Some(source) = source {
            row.serialize_field("source_timestamp_ms", &source)?;
        }
        // Omitted when 0 (serde `skip_serializing_if = "is_zero"`).
        if self.over_range != 0 {
            row.serialize_field("over_range", &self.over_range)?;
            if self.over_range_low != 0 {
                row.serialize_field("over_range_low", &self.over_range_low)?;
            }
        }
        row.end()
    }
}
/// Ground Station router counters, sampled before WebSocket batching.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct NetworkTrafficSnapshot {
    pub interval_ms: u64,
    pub sides: Vec<NetworkTrafficSide>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct NetworkTrafficSide {
    pub side_id: usize,
    pub name: String,
    pub ingress_enabled: bool,
    pub egress_enabled: bool,
    pub totals: NetworkTopologyStats,
    /// Absent until two samples exist, or if the side/counters reset.
    pub delta: Option<NetworkTopologyStats>,
}
impl TelemetryCommand {
    pub(crate) fn automatic_generation(&self) -> Option<u64> {
        match self {
            Self::AutomaticAbort { generation }
            | Self::AutomaticNitrogenClose { generation }
            | Self::AutomaticNitrousClose { generation } => Some(*generation),
            _ => None,
        }
    }
}
