//! Network flight-state decoding, the SEDS node table and board status messages.

use super::*;

/// A received FLIGHT_STATE byte under the state-split contract. A retired
/// value from old firmware (3-5, 8-12, 14) maps to the nearest network value
/// and is logged once per value as a contract violation; unknown values are
/// None.
pub fn network_flight_state_from_wire(value: u8, sender: &str) -> Option<NetworkFlightState> {
    if let Some(state) = NetworkFlightState::from_u8(value) {
        return Some(state);
    }
    let mapped = match value {
        3..=5 => NetworkFlightState::Fill,
        8..=12 => NetworkFlightState::InFlight,
        14 => NetworkFlightState::Landed,
        _ => return None,
    };
    note_retired_flight_state(value, sender, mapped);
    Some(mapped)
}
pub(super) static RETIRED_FLIGHT_STATES_SEEN: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);
/// Logs one contract violation per retired value; returns whether this call
/// was the first for `value`.
pub(super) fn note_retired_flight_state(
    value: u8,
    sender: &str,
    mapped: NetworkFlightState,
) -> bool {
    let bit = 1u32 << value.min(31);
    let first =
        RETIRED_FLIGHT_STATES_SEEN.fetch_or(bit, std::sync::atomic::Ordering::Relaxed) & bit == 0;
    if first {
        log::warn!(
            "FLIGHT_STATE contract violation: {sender} sent retired value {value}; treated as {} ({}). Update that board's firmware.",
            mapped as u8,
            mapped.label()
        );
    }
    first
}
#[cfg(test)]
pub(crate) fn retired_flight_states_seen_for_test() -> u32 {
    RETIRED_FLIGHT_STATES_SEEN.load(std::sync::atomic::Ordering::Relaxed)
}
/// SEDSnet compact-bundle node table. Every SEDS build (GS, RRLS and all
/// boards) must list the same names in the same order; append only.
pub const SEDS_NODE_TABLE: [&str; 9] = ["GS", "RRLS", "RF", "FC", "PB", "AB", "VB", "GB", "DAQ"];
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Board {
    GroundStation,
    FlightComputer,
    RFBoard,
    PowerBoard,
    ValveBoard,
    GatewayBoard,
    ActuatorBoard,
    DaqBoard,
}
impl Board {
    pub const ALL: &'static [Board] = &[
        Board::GroundStation,
        Board::FlightComputer,
        Board::RFBoard,
        Board::PowerBoard,
        Board::ValveBoard,
        Board::GatewayBoard,
        Board::ActuatorBoard,
        Board::DaqBoard,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Board::GroundStation => "Ground Station",
            Board::FlightComputer => "Flight Computer",
            Board::RFBoard => "RF Board",
            Board::PowerBoard => "Power Board",
            Board::ValveBoard => "Valve Board",
            Board::GatewayBoard => "Gateway Board",
            Board::ActuatorBoard => "Actuator Board",
            Board::DaqBoard => "DAQ Board",
        }
    }

    pub fn sender_id(&self) -> &'static str {
        match self {
            Board::GroundStation => "GS",
            Board::FlightComputer => "FC",
            Board::RFBoard => "RF",
            Board::PowerBoard => "PB",
            Board::ValveBoard => "VB",
            Board::GatewayBoard => "GB",
            Board::ActuatorBoard => "AB",
            Board::DaqBoard => "DAQ",
        }
    }

    pub fn from_sender_id(sender: &str) -> Option<Board> {
        match sender {
            "GS" => Some(Board::GroundStation),
            "FC" => Some(Board::FlightComputer),
            "RF" => Some(Board::RFBoard),
            "PB" => Some(Board::PowerBoard),
            "VB" => Some(Board::ValveBoard),
            "GW" | "GB" => Some(Board::GatewayBoard),
            "AB" => Some(Board::ActuatorBoard),
            "DAQ" | "DAQB" => Some(Board::DaqBoard),
            _ => None,
        }
    }
}
pub fn canonical_sender_id(sender: &str) -> &str {
    match sender {
        "GW" => Board::GatewayBoard.sender_id(),
        "DAQB" => Board::DaqBoard.sender_id(),
        _ => sender,
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardStatusEntry {
    pub board: Board,
    #[serde(default)]
    pub board_label: String,
    pub sender_id: String,
    pub seen: bool,
    #[serde(default)]
    pub packet_count: u64,
    pub last_seen_ms: Option<u64>,
    pub age_ms: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardStatusMsg {
    pub boards: Vec<BoardStatusEntry>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum NetworkTopologyNodeKind {
    Router,
    Endpoint,
    Side,
    Board,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum NetworkTopologyStatus {
    Online,
    Offline,
    Simulated,
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct NetworkTopologyNode {
    pub id: String,
    pub label: String,
    pub kind: NetworkTopologyNodeKind,
    pub status: NetworkTopologyStatus,
    pub group: String,
    pub sender_id: Option<String>,
    /// Last evidence from this sender, not a cached topology refresh.
    #[serde(default)]
    pub last_seen_ms: Option<u64>,
    /// Monotonic age at snapshot time; independent of wall-clock corrections.
    #[serde(default)]
    pub age_ms: Option<u64>,
    #[serde(default)]
    pub endpoints: Vec<String>,
    #[serde(default = "default_true")]
    pub show_in_details: bool,
    pub detail: Option<String>,
    #[serde(default)]
    pub stats: Option<NetworkTopologyStats>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct NetworkTopologyStats {
    #[serde(default)]
    pub packets_sent: u64,
    #[serde(default)]
    pub packets_received: u64,
    #[serde(default)]
    pub bytes_sent: u64,
    #[serde(default)]
    pub bytes_received: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct NetworkTopologyLink {
    pub source: String,
    pub target: String,
    pub label: Option<String>,
    pub status: NetworkTopologyStatus,
}
/// Application-level DAQ SD journal acknowledgement, independently aged.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct DaqLaunchLogStatus {
    pub session: u64,
    pub deadline_utc_ms: u64,
    pub revision: u64,
    pub flags: u32,
    pub received_age_ms: u64,
    pub matches_expected: Option<bool>,
    pub expected_session: Option<u64>,
    pub expected_deadline_utc_ms: Option<u64>,
    pub expected_revision: Option<u64>,
}
/// DAQ_SD_WRITE_STATS v1 (DAQ-Board `Core/Inc/sd_write_stats.h`). Counters
/// are since DAQ boot. `raw_*` are ADC records (load cells, chamber PT,
/// supply) lost before the card; their sum is BOARD_HEALTH word 18. Latency
/// buckets are milliseconds: <10, 10-25, 25-50, 50-100, 100-250, >=250.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct DaqSdWriteStats {
    pub received_age_ms: u64,
    pub raw_not_ready: u32,
    pub raw_pool_full: u32,
    pub raw_queue_full: u32,
    pub raw_optional_shed: u32,
    pub raw_unformattable: u32,
    pub rows_required_dropped: u32,
    pub rows_optional_dropped: u32,
    /// VB pressure records the DAQ refused while its queue was full; the VB
    /// resends them, so this is back-pressure, not loss.
    pub pressure_refused: u32,
    pub write_errors: u32,
    pub dma_errors: u32,
    pub dma_timeouts: u32,
    pub dma_recoveries: u32,
    pub raw_backlog_peak: u32,
    pub raw_blocks_peak: u32,
    pub raw_blocks_total: u32,
    pub syncs: u32,
    pub syncs_deferred: u32,
    pub write_max_ms: u32,
    pub sync_max_ms: u32,
    pub open_max_ms: u32,
    pub write_latency_hist: [u32; 6],
    pub sync_latency_hist: [u32; 6],
    /// Last successful card initialization and mount, ms.
    pub mount_ms: u32,
    /// DAQ uptime when logging first became ready; `None` until then.
    pub ready_uptime_ms: Option<u32>,
    /// Part of `raw_pool_full` + `raw_queue_full` lost while no card was
    /// mounted (boot or card re-initialization).
    pub raw_lost_unmounted: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct BoardDiagnostics {
    /// Internal MCU die temperature, not ambient. Absent on older firmware.
    #[serde(default)]
    pub die_temperature_centi_c: Option<i32>,
    #[serde(default)]
    pub die_temperature_sample_age_ms: u32,
    pub version: u32,
    pub received_age_ms: u64,
    pub uptime_ticks: u64,
    pub uptime_frequency_hz: u32,
    pub reset_flags: u32,
    pub watchdog_missing_mask: u32,
    /// Optional router services that failed to start and are being retried
    /// (BOARD_HEALTH word 6 bits 16..23: RF/PB services, and bit 20 the safety
    /// types not registered as urgent on GB/DAQ/AB/VB/PB/RF/FC); empty when all started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_faults: Vec<String>,
    pub heap_live_bytes: Option<u32>,
    pub heap_peak_bytes: Option<u32>,
    pub heap_region_bytes: Option<u32>,
    pub allocation_failures: Option<u32>,
    pub admission_refusals: u32,
    pub can_rx_drops: Option<u32>,
    pub can_tx_rejected: Option<u32>,
    pub uart_rx_drops: Option<u32>,
    pub tx_queue_high_water: Option<u32>,
    pub sd_accepted_records: Option<u32>,
    pub sd_processed_records: Option<u32>,
    pub sd_rejected_records: Option<u32>,
    pub sd_flushed_records: Option<u32>,
    pub sd_write_errors: Option<u32>,
    pub sd_max_write_ms: Option<u32>,
    pub adc_overruns: Option<u32>,
    pub diagnostic_send_failures: u32,
    /// DAQ-only SD companion report. Missing on older firmware/other boards.
    #[serde(default)]
    pub sd_status_received_age_ms: Option<u64>,
    #[serde(default)]
    pub sd_flags: Option<u32>,
    #[serde(default)]
    pub sd_last_write_age_ms: Option<u32>,
    #[serde(default)]
    pub sd_last_flush_age_ms: Option<u32>,
    #[serde(default)]
    pub sd_init_stage: Option<u32>,
    #[serde(default)]
    pub sd_retry_count: Option<u32>,
    #[serde(default)]
    pub sd_retry_requested_token: Option<u32>,
    #[serde(default)]
    pub sd_retry_completed_token: Option<u32>,
    #[serde(default)]
    pub sd_init_failures: Option<u32>,
    #[serde(default)]
    pub launch_log: Option<DaqLaunchLogStatus>,
    /// DAQ SD loss by cause and write/sync latency (DAQ_SD_WRITE_STATS).
    /// Missing on older DAQ firmware and other boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sd_write_stats: Option<DaqSdWriteStats>,
    /// DAQ live input faults (DAQ_INPUT_HEALTH). Missing on older firmware/other boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daq_input: Option<DaqInputHealthStatus>,
    /// DAQ DAC signal generator: any output driven, from DAQ_DAC_STATUS.
    #[serde(default)]
    pub dac_active: Option<bool>,
    #[serde(default)]
    pub dac_status_received_age_ms: Option<u64>,
    /// RF radio TX queue timing block. Missing on older RF firmware/other boards.
    #[serde(default)]
    pub rf_tx_timing: Option<RfTxTiming>,
    /// GB/PB LTC2990 power monitors (word 16 tag "LTC1"). Missing on older
    /// GB/PB firmware and other boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_monitors: Option<PowerMonitorHealth>,
    /// AB Hall current-sense trust (words 19..20, tag "CSN1"). Missing on
    /// older AB firmware and other boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_sense: Option<CurrentSenseStatus>,
    /// Board's own network-time quality (SEDSnet 4.4). Missing on older firmware.
    #[serde(default)]
    pub time_sync: Option<BoardTimeSync>,
}
/// DAQ input-health block: each monitored input fault and the readings behind
/// it. Voltages are millivolts; `None` means no reading in the last interval.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct DaqInputHealthStatus {
    pub received_age_ms: u64,
    pub faults: Vec<DaqInputFaultStatus>,
    /// The selected KG50 input is the P6 differential (leg checks apply).
    pub kg50_p6: bool,
    /// The DAQ scans P5 as the 1000 kg input (word 0 bit 10).
    #[serde(default)]
    pub kg1000_p5: bool,
    /// Station setting: a chamber pressure transducer is connected. When false
    /// the chamber check is not listed and the chamber reads "not installed".
    pub chamber_pt_installed: bool,
    pub vmain_mv: Option<u16>,
    /// Lowest VMAIN since the DAQ's previous report (about 1 s).
    pub vmain_min_mv: Option<u16>,
    pub chamber_mv: Option<u16>,
    pub chamber_min_mv: Option<u16>,
    pub p6_imbalance_max_mv: Option<u16>,
    pub p6_common_mv: Option<u16>,
    /// The DAQ's configured supply undervoltage and chamber no-signal levels.
    pub supply_low_mv: u16,
    pub chamber_floor_mv: u16,
    /// DAQ_INPUT_HEALTH v2: per-channel noise (1 s) and drift (60 s); load
    /// cells in ADC-pin uV (P6 input uV), chamber/excitation in connector uV.
    #[serde(default)]
    pub kg1000_noise: Option<crate::daq_input_health::ChannelNoise>,
    #[serde(default)]
    pub kg50_noise: Option<crate::daq_input_health::ChannelNoise>,
    #[serde(default)]
    pub chamber_noise: Option<crate::daq_input_health::ChannelNoise>,
    #[serde(default)]
    pub excitation_noise: Option<crate::daq_input_health::ChannelNoise>,
    /// Load-cell excitation monitor (HVAIN2), when wired.
    #[serde(default)]
    pub excitation_mv: Option<u16>,
    #[serde(default)]
    pub excitation_min_mv: Option<u16>,
    /// MCP3564R frame engine counters since boot and timing (us in the 1 ms frame).
    #[serde(default)]
    pub adc_frames_skipped: Option<u16>,
    #[serde(default)]
    pub adc_slots_skipped: Option<u16>,
    #[serde(default)]
    pub adc_scans_restarted: Option<u16>,
    #[serde(default)]
    pub adc_device_recoveries: Option<u16>,
    #[serde(default)]
    pub adc_fast_scan_end_us: Option<u16>,
    #[serde(default)]
    pub adc_slot_end_us: Option<u16>,
    /// DAQ_INPUT_HEALTH v3: ADC channels over range now or within the last
    /// 10 minutes (empty when none).
    #[serde(default)]
    pub adc_channels: Vec<DaqAdcChannelStatus>,
    /// STM32 VDDA (+3V3A) measured from VREFINT, now and the maximum since
    /// the DAQ's previous report.
    #[serde(default)]
    pub vdda_v: Option<Volts>,
    #[serde(default)]
    pub vdda_max_v: Option<Volts>,
    /// Applied MCP3564R reference reported by the DAQ (v3 word 27) and where
    /// it came from: "station" | "flash" | "default".
    #[serde(default)]
    pub mcp_vref_v: Option<Volts>,
    #[serde(default)]
    pub mcp_vref_source: Option<String>,
}
/// An f32 reading that serializes as a plain JSON number; Eq/Hash compare
/// its bits so status structs keep their derives.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(transparent)]
pub struct Volts(pub f32);
impl Eq for Volts {}
impl std::hash::Hash for Volts {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}
/// One MCP3564R input (or its die temperature / the P6 x16 scan) that is
/// over range now or was within the last 10 minutes.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct DaqAdcChannelStatus {
    /// "kg1000", "kg50_amp2", "p6_plus", "p6_minus", "ch4", "ch5",
    /// "chamber", "ch7", "temperature", "kg50_p6".
    pub key: String,
    pub label: String,
    /// Bit in the DAQ_INPUT_HEALTH v3 over-range masks.
    pub bit: u8,
    /// The channel's most recent conversion was over range.
    pub over_range_now: bool,
    /// Below -full scale (direction of the latest over-range conversion).
    pub low: bool,
    /// Over range at some point since the DAQ's previous report.
    pub latched: bool,
    /// Over-range conversions counted by the station since it first saw
    /// this DAQ boot.
    pub count_total: u64,
    /// Over-range conversions in the last 60 s.
    pub count_recent: u64,
    /// Start of the current episode (None when back in range).
    pub first_over_range_ms: Option<i64>,
    pub last_over_range_ms: Option<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct DaqInputFaultStatus {
    pub key: String,
    pub label: String,
    /// Debounced and present now.
    pub active: bool,
    /// Seen, even briefly, since the DAQ's previous report.
    pub latched: bool,
    /// Episodes since the DAQ booted (saturates at 65535).
    pub episodes: u16,
    pub advice: String,
}
/// A board's network-time quality from its BOARD_HEALTH sync byte: "synced
/// +-X ms" or "unsynced".
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct BoardTimeSync {
    /// Locked (or holding over within its bound): its timestamps may be trusted.
    pub synced: bool,
    /// Error bound of the board's network time, microseconds; `None` when unknown.
    pub error_bound_us: Option<u64>,
    /// Where its time comes from: stratum 1 = the GS itself, 2 = RF
    /// re-serving the GS over CAN; `None` when the board does not report it.
    #[serde(default)]
    pub stratum: Option<u8>,
}
/// GB (words 16..21) and PB (words 16..19) BOARD_HEALTH "LTC1" block: which
/// LTC2990 power monitors answer and the I2C retry backoff. Counters are
/// cumulative since boot. PB has no bus-clear counters (`None`).
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct PowerMonitorHealth {
    /// The voltage LTC2990 answers (absent readings are not trusted).
    pub voltage_present: bool,
    /// The current LTC2990 answers.
    pub current_present: bool,
    /// Current (PB: longest) retry delay, ms; 0 when both answer.
    pub retry_delay_ms: u32,
    pub retries: u32,
    #[serde(default)]
    pub bus_clears: Option<u32>,
    #[serde(default)]
    pub failed_bus_clears: Option<u32>,
}
/// AB BOARD_HEALTH words 19..20 ("CSN1" tag): Hall current-sense trust.
/// Channel names are "N2O", "N2", "Igniter" and "H-bridge".
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default, Hash)]
pub struct CurrentSenseStatus {
    /// Channels whose readings are not trusted (never acted on).
    pub untrusted: Vec<String>,
    /// The Hall mismatch abort is compiled into this firmware.
    pub mismatch_abort_enabled: bool,
    /// Channels that showed a current mismatch since boot (diagnostic only
    /// while untrusted).
    pub mismatch_latched: Vec<String>,
}
