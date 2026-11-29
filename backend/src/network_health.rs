//! Diagnostic liveness history. Silence is not evidence of a reboot or a CPU fault.
use crate::types::{
    BoardDiagnostics, CurrentSenseStatus, NetworkBoardHealthEntry, PowerMonitorHealth, RfTxTiming,
    canonical_sender_id,
};
use std::{collections::HashMap, time::Instant};
pub const TIMEOUT_MS: u64 = 12_000;
/// Silence that marks a board offline, by its link. Umbilical (CAN) boards report at 1-250 Hz (frame age
/// p99 under 1 s in the fullnet); radio boards need margin for loss (30% loss: RF 4.3 s, PB 2.8 s, FC 1.3 s
/// longest gaps). A board whose link is not known yet keeps TIMEOUT_MS.
pub const WIRED_TIMEOUT_MS: u64 = gse_sequence::FILL_BOARD_RECENT_MS;
pub const RADIO_TIMEOUT_MS: u64 = 6_000;
/// Window for the board clock estimate (see `observe_clock`).
const CLOCK_WINDOW_MS: u64 = 10_000;
#[derive(Default)]
pub struct Tracker {
    boards: HashMap<String, Record>,
    pub(crate) sd_retry_gate: crate::daq_sd::RetryGate,
    /// Station setting (LoadcellCalibrationFile::chamber_pt_installed), negated
    /// so the default is installed.
    chamber_pt_not_installed: bool,
}
struct Record {
    diagnostics: Option<(BoardDiagnostics, Instant)>,
    diagnostic_header_utc: Option<u64>,
    sd_status: Option<(crate::daq_sd::SdStatus, Instant)>,
    input_health: Option<(crate::daq_input_health::Report, Instant)>,
    dac_status: Option<(crate::daq_dac::Status, Instant)>,
    launch_log: Option<(crate::daq_launch_log::Observation, Instant, u64)>,
    first: Instant,
    last: Instant,
    /// Start of the current connected spell: first contact or last reconnect.
    connected_since: Instant,
    healthy: bool,
    last_seen_ms: u64,
    disconnects: u64,
    reconnects: u64,
    observations: u64,
    offline_ms: u64,
    longest_ms: u64,
    rocket: bool,
    fill: bool,
    announcements: HashMap<String, u64>,
    clock: Option<(i64, Instant)>,
}
fn elapsed(now: Instant, then: Instant) -> u64 {
    now.saturating_duration_since(then)
        .as_millis()
        .min(u64::MAX as u128) as u64
}
impl Record {
    fn timeout_ms(&self) -> u64 {
        if self.rocket {
            RADIO_TIMEOUT_MS
        } else if self.fill {
            WIRED_TIMEOUT_MS
        } else {
            TIMEOUT_MS
        }
    }
    fn advance(&mut self, now: Instant) {
        if self.healthy && elapsed(now, self.last) > self.timeout_ms() {
            self.healthy = false;
            self.disconnects = self.disconnects.saturating_add(1);
        }
    }
    fn observe(&mut self, now: Instant, wall_ms: u64, packet: bool) {
        if packet {
            self.observations = self.observations.saturating_add(1);
        }
        if now <= self.last {
            return;
        }
        self.advance(now);
        if !self.healthy {
            let outage = elapsed(now, self.last).saturating_sub(self.timeout_ms());
            self.offline_ms = self.offline_ms.saturating_add(outage);
            self.longest_ms = self.longest_ms.max(outage);
            self.reconnects = self.reconnects.saturating_add(1);
            self.connected_since = now;
        }
        self.healthy = true;
        self.last = now;
        self.last_seen_ms = wall_ms;
    }
    fn visible(&self, sender: &str, test_fire: bool) -> bool {
        if !test_fire {
            return true;
        }
        match sender {
            "FC" | "RF" | "PB" | "RRLS" => false,
            "VB" | "AB" | "GB" | "DAQ" => true,
            _ => !self.rocket || self.fill,
        }
    }
}
// Integer wire fields retain exact counter values; do not round through f32 telemetry rows.
pub(crate) fn decode_diagnostics(w: &[u32]) -> Option<BoardDiagnostics> {
    if w.len() != 24 || w[0] != 1 || w[4] == 0 || w[4] > 1_000_000_000 {
        return None;
    }
    let value = |index: usize, mask: u32| {
        if w[1] & mask != 0 {
            Some(w[index])
        } else {
            None
        }
    };
    Some(BoardDiagnostics {
        die_temperature_centi_c: if w[1] & 0x100 != 0 && ((w[1] >> 9) & 0x7f) <= 60 {
            let centi = i32::from((w[1] >> 16) as i16);
            (-4000..=15000).contains(&centi).then_some(centi)
        } else {
            None
        },
        die_temperature_sample_age_ms: ((w[1] >> 9) & 0x7f) * 100,
        version: w[0],
        received_age_ms: 0,
        uptime_ticks: u64::from(w[2]) | (u64::from(w[3]) << 32),
        uptime_frequency_hz: w[4],
        reset_flags: w[5],
        watchdog_missing_mask: w[6] & 0xFFFF,
        service_faults: service_fault_labels((w[6] >> 16) & 0xFF),
        heap_live_bytes: value(7, 1),
        heap_peak_bytes: value(8, 1),
        heap_region_bytes: value(9, 1),
        allocation_failures: value(10, 1),
        admission_refusals: w[11],
        can_rx_drops: value(12, 2),
        can_tx_rejected: value(13, 4),
        uart_rx_drops: value(14, 8),
        tx_queue_high_water: value(15, 64),
        sd_accepted_records: value(16, 16),
        sd_processed_records: value(17, 16),
        sd_rejected_records: value(18, 16),
        sd_flushed_records: value(19, 16),
        sd_write_errors: value(20, 16),
        sd_max_write_ms: value(21, 128),
        adc_overruns: value(22, 32),
        diagnostic_send_failures: w[23],
        // Tagged words owned by SD/ADC fields on other boards; never both.
        rf_tx_timing: (w[1] & (16 | 32 | 128) == 0 && w[16] == RF_TX_TIMING_TAG).then(|| {
            RfTxTiming {
                ack_frames: w[17],
                ack_mean_ms: w[18],
                ack_max_ms: w[19],
                queue_high_water: w[20],
                stale_drops: w[21],
            }
        }),
        // GB/PB: the same words, tagged "LTC1", when no SD/ADC block owns
        // them. PB stops at word 19 (see observe_diagnostics).
        power_monitors: (w[1] & (16 | 32 | 128) == 0 && w[16] == POWER_MONITOR_TAG).then(|| {
            PowerMonitorHealth {
                voltage_present: w[17] & 1 != 0,
                current_present: w[17] & 2 != 0,
                retry_delay_ms: w[18],
                retries: w[19],
                bus_clears: Some(w[20]),
                failed_bus_clears: Some(w[21]),
            }
        }),
        // AB: words 19..20, tagged "CSN1" (words 16..18 carry its last refusal).
        current_sense: (w[1] & (16 | 128) == 0 && w[19] == CURRENT_SENSE_TAG)
            .then(|| decode_current_sense(w[20])),
        ..Default::default()
    })
}

/// "LTC1" little-endian in BOARD_HEALTH word 16 (GB power monitors).
const POWER_MONITOR_TAG: u32 = 0x3143_544C;
/// "CSN1" little-endian in BOARD_HEALTH word 19 (AB current sense).
const CURRENT_SENSE_TAG: u32 = 0x314E_5343;

/// AB current-sense status word: bits 0..3 untrusted (N2O, N2, igniter,
/// H-bridge), bit 8 mismatch abort compiled in, bits 16..18 mismatch latched
/// since boot (N2O, N2, igniter). ActuatorBoard26 `current_sense_trust.h`.
fn decode_current_sense(word: u32) -> CurrentSenseStatus {
    const CHANNELS: [&str; 4] = ["N2O", "N2", "Igniter", "H-bridge"];
    let named = |mask: u32, count: usize| {
        CHANNELS[..count]
            .iter()
            .enumerate()
            .filter(|(bit, _)| mask & (1 << bit) != 0)
            .map(|(_, name)| name.to_string())
            .collect()
    };
    CurrentSenseStatus {
        untrusted: named(word & 0xF, 4),
        mismatch_abort_enabled: word & (1 << 8) != 0,
        mismatch_latched: named((word >> 16) & 7, 3),
    }
}
/// Optional router services that failed to start on RF/PB firmware
/// (telemetry.c TELEMETRY_SERVICE_*). The board keeps routing and retries
/// them every 5 s; the operator sees which feature is unavailable.
pub(crate) fn service_fault_labels(mask: u32) -> Vec<String> {
    const LABELS: [&str; 4] = [
        "Time sync setup failed",
        "OTA storage unavailable",
        "AV-bay underglow unavailable",
        "Flight-state cache unavailable",
    ];
    (0..8)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| {
            LABELS.get(bit as usize).map_or_else(
                || format!("Service {bit} unavailable"),
                |label| label.to_string(),
            )
        })
        .collect()
}

/// "SY" tag in the high half of FC BOARD_HEALTH word 22: the low byte is the
/// FC's time sync byte (FC's word 6 bits 24..31 already carry its recovery gate).
const FC_TIME_SYNC_TAG: u32 = 0x5359;

/// Decodes a board's SEDSnet time sync byte (`TimeSyncStatus::health_byte`):
/// RF and PB put it in word 6 bits 24..31; FC in word 22 tagged "SY". `None` when the board does not report it (older firmware).
pub(crate) fn decode_time_sync(sender: &str, w: &[u32]) -> Option<crate::types::BoardTimeSync> {
    if w.len() != 24 {
        return None;
    }
    let byte = match sender {
        "FC" => (w[22] >> 16 == FC_TIME_SYNC_TAG).then_some((w[22] & 0xFF) as u8)?,
        // Boards whose word 6 bits 24..31 are otherwise unused.
        "RF" | "PB" => (w[6] >> 24) as u8,
        _ => return None,
    };
    let (synced, bound_ns) = sedsnet::timesync::decode_health_byte(byte)?;
    // Word 22 "SY" (FC, PB): the stratum in bits 8..15.
    let stratum = (matches!(sender, "FC" | "PB") && w[22] >> 16 == FC_TIME_SYNC_TAG)
        .then_some(((w[22] >> 8) & 0xFF) as u8)
        .filter(|s| *s > 0);
    Some(crate::types::BoardTimeSync {
        synced,
        error_bound_us: (bound_ns != u64::MAX).then_some(bound_ns / 1_000),
        stratum,
    })
}

#[cfg(test)]
mod time_sync_source_tests {
    /// FC and PB report their stratum: 2 means RF re-serves the GS to them
    /// over CAN; RF itself reports none.
    #[test]
    fn stratum_shows_which_source_a_board_follows() {
        let mut w = [0u32; 24];
        w[22] = (0x5359 << 16) | (2 << 8) | 0x85;
        w[6] = 0x85 << 24;
        let fc = super::decode_time_sync("FC", &w).unwrap();
        assert!(fc.synced);
        assert_eq!(fc.stratum, Some(2));
        assert_eq!(super::decode_time_sync("PB", &w).unwrap().stratum, Some(2));
        assert_eq!(super::decode_time_sync("RF", &w).unwrap().stratum, None);
        w[22] = (0x5359 << 16) | 0x85;
        assert_eq!(
            super::decode_time_sync("FC", &w).unwrap().stratum,
            None,
            "an older FC reports none"
        );
    }
}

/// Monotonic ms until which some board reported itself time-synced (absolute
/// time may then only be slewed outside Startup/Idle).
static BOARD_TIME_LOCKED_UNTIL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Some board reported a synced clock within the last 15 s (three health periods).
pub(crate) fn any_board_time_locked() -> bool {
    BOARD_TIME_LOCKED_UNTIL_MS.load(std::sync::atomic::Ordering::Relaxed) > monotonic_ms()
}

/// "RFT1" little-endian in BOARD_HEALTH word 16.
const RF_TX_TIMING_TAG: u32 = 0x3154_4652;

impl Tracker {
    fn record(&mut self, sender: &str, now: Instant, wall_ms: u64) -> &mut Record {
        // Allocate sender storage only on first observation, not on every sample.
        if !self.boards.contains_key(sender) {
            self.boards.insert(
                sender.to_owned(),
                Record {
                    diagnostics: None,
                    diagnostic_header_utc: None,
                    sd_status: None,
                    input_health: None,
                    dac_status: None,
                    launch_log: None,
                    first: now,
                    last: now,
                    connected_since: now,
                    healthy: true,
                    last_seen_ms: wall_ms,
                    disconnects: 0,
                    reconnects: 0,
                    observations: 0,
                    offline_ms: 0,
                    longest_ms: 0,
                    rocket: false,
                    fill: false,
                    announcements: HashMap::new(),
                    clock: None,
                },
            );
        }
        self.boards.get_mut(sender).unwrap()
    }
    pub fn observe_diagnostics(
        &mut self,
        sender: &str,
        words: &[u32],
        now: Instant,
        wall_ms: u64,
    ) -> bool {
        let Some(report) = decode_diagnostics(words) else {
            return false;
        };
        let sender = canonical_sender_id(sender.trim());
        if sender.is_empty() || sender == "GS" || sender.starts_with('@') {
            return false;
        }
        let mut report = report;
        if sender == "PB"
            && let Some(power) = report.power_monitors.as_mut()
        {
            // PB's LTC1 block is words 16..19; it has no bus-clear counters.
            power.bus_clears = None;
            power.failed_bus_clears = None;
        }
        report.time_sync = decode_time_sync(sender, words);
        if report.time_sync.is_some_and(|t| t.synced) {
            BOARD_TIME_LOCKED_UNTIL_MS.store(
                monotonic_ms() + 15_000,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        let record = self.record(sender, now, wall_ms);
        record.diagnostics = Some((report, now));
        record.diagnostic_header_utc = None;
        true
    }
    /// Recording-only source metadata; actual acceptance stays in the unchanged
    /// shared decoder/admission path, including old callers with unknown clocks.
    pub(crate) fn observe_diagnostics_with_source(
        &mut self,
        sender: &str,
        words: &[u32],
        now: Instant,
        wall_ms: u64,
        header_utc: Option<u64>,
    ) -> bool {
        if !self.observe_diagnostics(sender, words, now, wall_ms) {
            return false;
        }
        self.boards
            .get_mut(canonical_sender_id(sender.trim()))
            .unwrap()
            .diagnostic_header_utc = header_utc;
        true
    }
    pub fn observe_sd_status(
        &mut self,
        sender: &str,
        words: &[u32],
        now: Instant,
        wall_ms: u64,
    ) -> bool {
        if canonical_sender_id(sender.trim()) != "DAQ" {
            return false;
        }
        let Some(status) = crate::daq_sd::SdStatus::decode(words) else {
            return false;
        };
        self.record("DAQ", now, wall_ms).sd_status = Some((status, now));
        true
    }

    /// Whether a chamber pressure transducer is connected (station setting).
    pub fn set_chamber_pt_installed(&mut self, installed: bool) {
        self.chamber_pt_not_installed = !installed;
    }

    /// DAQ_INPUT_HEALTH; returns the decoded report for alerting.
    pub fn observe_input_health(
        &mut self,
        sender: &str,
        words: &[u32],
        now: Instant,
        wall_ms: u64,
    ) -> Option<crate::daq_input_health::Report> {
        if canonical_sender_id(sender.trim()) != "DAQ" {
            return None;
        }
        let report = crate::daq_input_health::Report::decode(words)?;
        self.record("DAQ", now, wall_ms).input_health = Some((report.clone(), now));
        Some(report)
    }

    pub fn observe_dac_status(
        &mut self,
        sender: &str,
        bytes: &[u8],
        now: Instant,
        wall_ms: u64,
    ) -> bool {
        if canonical_sender_id(sender.trim()) != "DAQ" {
            return false;
        }
        let Some(status) = crate::daq_dac::Status::decode(bytes) else {
            return false;
        };
        self.record("DAQ", now, wall_ms).dac_status = Some((status, now));
        true
    }

    pub(crate) fn daq_dac_status(&self, now: Instant) -> Option<(crate::daq_dac::Status, u64)> {
        self.boards
            .get("DAQ")?
            .dac_status
            .as_ref()
            .map(|(status, received)| (*status, elapsed(now, *received)))
    }

    pub fn observe_launch_log_status(
        &mut self,
        sender: &str,
        words: &[u32],
        now: Instant,
        wall_ms: u64,
        source_ms: u64,
        network_now_ms: u64,
    ) -> bool {
        if canonical_sender_id(sender.trim()) != "DAQ" {
            return false;
        }
        let Some(status) = crate::daq_launch_log::Observation::decode(words) else {
            return false;
        };
        let Some(initial_age) = crate::daq_launch_log::source_age_ms(source_ms, network_now_ms)
        else {
            return false;
        };
        self.record("DAQ", now, wall_ms).launch_log = Some((status, now, initial_age));
        true
    }

    pub(crate) fn daq_sd_status(&self, now: Instant) -> Option<(crate::daq_sd::SdStatus, u64)> {
        self.boards
            .get("DAQ")?
            .sd_status
            .as_ref()
            .map(|(status, received)| (status.clone(), elapsed(now, *received)))
    }

    pub fn observe(&mut self, sender: &str, now: Instant, wall_ms: u64) {
        let sender = canonical_sender_id(sender.trim());
        if sender.is_empty() || sender == "GS" || sender.starts_with('@') {
            return;
        }
        self.record(sender, now, wall_ms)
            .observe(now, wall_ms, true);
    }
    /// Board packet timestamp against station receive time, for clock sync display.
    /// Transport delay only ever makes a packet look older, so the least
    /// negative offset seen in the last CLOCK_WINDOW_MS is the clock estimate;
    /// the last sample alone reads a queued radio packet as a slow clock.
    pub fn observe_clock(&mut self, sender: &str, source_ms: u64, wall_ms: u64, now: Instant) {
        let sender = canonical_sender_id(sender.trim());
        if sender.is_empty() || sender == "GS" || sender.starts_with('@') || source_ms == 0 {
            return;
        }
        let offset =
            (source_ms as i128 - wall_ms as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        let record = self.record(sender, now, wall_ms);
        let keep = record
            .clock
            .is_some_and(|(best, at)| best > offset && elapsed(now, at) <= CLOCK_WINDOW_MS);
        if !keep {
            record.clock = Some((offset, now));
        }
    }
    /// How long `sender` has been continuously connected, or `None` while it
    /// is offline or has never been seen.
    pub fn connected_for(&self, sender: &str, now: Instant) -> Option<std::time::Duration> {
        let r = self.boards.get(canonical_sender_id(sender.trim()))?;
        (r.healthy && elapsed(now, r.last) <= r.timeout_ms())
            .then(|| now.saturating_duration_since(r.connected_since))
    }
    /// Which station sides a board was heard on: (AV-bay radio, umbilical).
    pub(crate) fn sides(&self, sender: &str) -> Option<(bool, bool)> {
        self.boards
            .get(canonical_sender_id(sender.trim()))
            .map(|r| (r.rocket, r.fill))
    }
    pub fn membership(&mut self, sender: &str, side: &str) {
        if let Some(r) = self.boards.get_mut(canonical_sender_id(sender)) {
            r.rocket |= side == "rocket_comms";
            r.fill |= side == "umbilical_comms";
        }
    }
    pub fn announcement(
        &mut self,
        sender: &str,
        side: &str,
        stamp: u64,
        age: u64,
        now: Instant,
        wall_ms: u64,
    ) {
        let sender = canonical_sender_id(sender);
        if age > TIMEOUT_MS || sender == "GS" || sender.is_empty() || sender.starts_with('@') {
            return;
        }
        let Some(observed) = now.checked_sub(std::time::Duration::from_millis(age)) else {
            return;
        };
        let r = self.record(sender, observed, wall_ms.saturating_sub(age));
        if r.announcements.get(side) != Some(&stamp) {
            r.announcements.insert(side.to_owned(), stamp);
            r.observe(observed, wall_ms.saturating_sub(age), false);
        }
        self.membership(sender, side);
    }
    pub fn clear(&mut self) {
        self.boards.clear();
    }
    /// Recording observes all actual sources without a nested journal-store lookup.
    /// Expected launch-log matching is unknown here; raw journal reports are saved.
    pub(crate) fn recording_source_stamps(&self) -> Vec<(String, Option<u64>)> {
        self.boards
            .iter()
            .filter(|(_, r)| r.diagnostics.is_some())
            .map(|(sender, r)| (sender.clone(), r.diagnostic_header_utc))
            .collect()
    }
    pub(crate) fn recording_snapshot(&mut self, now: Instant) -> Vec<NetworkBoardHealthEntry> {
        self.snapshot_with_launch_expected(now, false, None, false)
    }
    pub fn snapshot(&mut self, now: Instant, test_fire: bool) -> Vec<NetworkBoardHealthEntry> {
        let expected = self
            .boards
            .get("DAQ")
            .and_then(|r| r.launch_log.as_ref())
            .and_then(|_| crate::network_variables::persisted_daq_log_clock_with_revision());
        self.snapshot_with_launch_expected(now, test_fire, expected, true)
    }
    /// `status_without_health`: the DAQ SD and launch-log reports are separate
    /// packets from BOARD_HEALTH. Live views show them even before (or without)
    /// a board health report, as a version 0 report with only those fields.
    fn snapshot_with_launch_expected(
        &mut self,
        now: Instant,
        test_fire: bool,
        expected: Option<([u64; 2], u64)>,
        status_without_health: bool,
    ) -> Vec<NetworkBoardHealthEntry> {
        let mut rows = Vec::new();
        let chamber_pt_installed = !self.chamber_pt_not_installed;
        for (sender, r) in &mut self.boards {
            r.advance(now);
            if !r.visible(sender, test_fire) {
                continue;
            }
            let age = elapsed(now, r.last);
            let outage = if r.healthy {
                0
            } else {
                age.saturating_sub(r.timeout_ms())
            };
            rows.push(NetworkBoardHealthEntry {
                cpu_temperature_centi_c: None,
                cpu_temperature_age_ms: 0,
                diagnostics: match &r.diagnostics {
                    Some((report, received)) => {
                        let mut report = report.clone();
                        report.received_age_ms = elapsed(now, *received);
                        Some(report)
                    }
                    None if status_without_health
                        && (r.sd_status.is_some()
                            || r.dac_status.is_some()
                            || r.launch_log.is_some()
                            || r.input_health.is_some()) =>
                    {
                        Some(BoardDiagnostics::default())
                    }
                    None => None,
                }
                .map(|mut report| {
                    if let Some((status, received)) = &r.sd_status {
                        status.overlay(&mut report, elapsed(now, *received));
                    }
                    if let Some((input, received)) = &r.input_health {
                        let mut status =
                            input.status(elapsed(now, *received), chamber_pt_installed);
                        status.adc_channels = crate::daq_input_health::adc_channels(
                            sender,
                            crate::telemetry_task::get_current_timestamp_ms() as i64,
                        );
                        report.daq_input = Some(status);
                    }
                    if let Some((status, received)) = &r.dac_status {
                        status.overlay(&mut report, elapsed(now, *received));
                    }
                    if let Some((status, received, initial_age)) = &r.launch_log {
                        report.launch_log = Some(status.project(
                            initial_age.saturating_add(elapsed(now, *received)),
                            expected,
                        ));
                    }
                    report
                }),
                sender_id: sender.clone(),
                healthy: r.healthy,
                age_ms: age,
                last_seen_ms: r.last_seen_ms,
                disconnects: r.disconnects,
                reconnects: r.reconnects,
                rx_observations: r.observations,
                observed_ms: elapsed(now, r.first),
                offline_ms: r.offline_ms.saturating_add(outage),
                longest_outage_ms: r.longest_ms.max(outage),
                current_outage_ms: outage,
                clock_offset_ms: r
                    .clock
                    .filter(|(_, at)| elapsed(now, *at) <= TIMEOUT_MS)
                    .map(|(offset, _)| offset),
                health_lines: Vec::new(),
            });
        }
        rows.sort_by(|a, b| a.sender_id.cmp(&b.sender_id));
        rows
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn at(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }
    /// A silent board is shown offline after a timeout set by its link, not a flat 12 s (fullnet: a hung FC
    /// read healthy for 12 s). Umbilical (CAN) boards: 3 s; radio boards: 6 s, above the longest frame gap seen
    /// at 30% radio loss (RF 4.3 s, PB 2.8 s, FC 1.3 s); a board whose link is not known yet keeps 12 s.
    #[test]
    fn chamber_check_is_listed_only_while_a_chamber_pt_is_installed() {
        let t = Instant::now();
        // Chamber no-signal active, CH6 at 0.012 V (the 2026-11-16 fire, no PT on P4).
        let words: [u32; 10] = [
            1 | 0x200,
            0x80 | (0x80 << 16),
            0,
            0,
            0,
            1 << 16,
            14_180 | (14_200 << 16),
            8 | (12 << 16),
            0xFFFF_FFFF,
            12_500 | (50 << 16),
        ];
        let mut tracker = Tracker::default();
        assert!(
            tracker
                .observe_input_health("DAQ", &words, t, 100_000)
                .is_some()
        );
        let input = |tracker: &mut Tracker| {
            tracker
                .snapshot(t, false)
                .into_iter()
                .find(|row| row.sender_id == "DAQ")
                .unwrap()
                .diagnostics
                .unwrap()
                .daq_input
                .unwrap()
        };
        let installed = input(&mut tracker);
        assert!(installed.chamber_pt_installed, "installed by default");
        assert!(
            installed
                .faults
                .iter()
                .any(|f| f.key == "chamber_no_signal" && f.active)
        );
        tracker.set_chamber_pt_installed(false);
        let absent = input(&mut tracker);
        assert!(!absent.chamber_pt_installed);
        assert!(absent.faults.iter().all(|f| f.key != "chamber_no_signal"));
        assert_eq!(absent.chamber_mv, Some(12));
    }
    #[test]
    fn a_silent_board_goes_offline_after_its_link_timeout() {
        let t = Instant::now();
        let mut tracker = Tracker::default();
        for b in ["VB", "FC", "XX"] {
            tracker.observe(b, t, 100_000);
        }
        tracker.membership("VB", "umbilical_comms");
        tracker.membership("FC", "rocket_comms");
        let healthy = |tracker: &mut Tracker, b: &str, ms| {
            tracker
                .snapshot(at(t, ms), false)
                .into_iter()
                .find(|row| row.sender_id == b)
                .map(|row| row.healthy)
                .unwrap()
        };
        assert!(tracker.connected_for("FC", at(t, 5_900)).is_some());
        assert!(healthy(&mut tracker, "VB", 4_900));
        assert!(!healthy(&mut tracker, "VB", 5_100));
        assert!(healthy(&mut tracker, "FC", 5_900));
        assert!(!healthy(&mut tracker, "FC", 6_100));
        assert!(healthy(&mut tracker, "XX", 11_900));
        assert!(!healthy(&mut tracker, "XX", 12_100));
        assert!(tracker.connected_for("VB", at(t, 5_100)).is_none());
    }
    #[test]
    fn clock_offset_ignores_transport_delay_within_its_window() {
        let t = Instant::now();
        let mut tracker = Tracker::default();
        let offset = |tracker: &mut Tracker, now| {
            tracker
                .snapshot(now, false)
                .into_iter()
                .find(|row| row.sender_id == "RF")
                .and_then(|row| row.clock_offset_ms)
        };
        // A packet that arrives promptly shows the real 20 ms offset; one that
        // sat 30 s in a radio queue does not replace it.
        tracker.observe("RF", t, 100_000);
        tracker.observe_clock("RF", 100_020, 100_000, t);
        tracker.observe("RF", at(t, 2_000), 102_000);
        tracker.observe_clock("RF", 102_000 - 30_000, 102_000, at(t, 2_000));
        assert_eq!(offset(&mut tracker, at(t, 2_000)), Some(20));
        // Once the prompt sample ages out, the newest sample is the estimate,
        // so a clock that really is behind still shows.
        tracker.observe("RF", at(t, 11_000), 111_000);
        tracker.observe_clock("RF", 111_000 - 30_000, 111_000, at(t, 11_000));
        assert_eq!(offset(&mut tracker, at(t, 11_000)), Some(-30_000));
    }
    #[test]
    fn rf_tx_timing_block_is_tagged_and_never_shadows_sd_or_adc_words() {
        let mut words = [0_u32; 24];
        words[0] = 1;
        words[4] = 1000;
        words[1] = 1 | 2 | 8;
        assert_eq!(decode_diagnostics(&words).unwrap().rf_tx_timing, None); // older RF
        words[16..22].copy_from_slice(&[0x3154_4652, 7, 90, 2400, 11, 3]);
        let decoded = decode_diagnostics(&words).unwrap();
        assert_eq!(
            decoded.rf_tx_timing,
            Some(RfTxTiming {
                ack_frames: 7,
                ack_mean_ms: 90,
                ack_max_ms: 2400,
                queue_high_water: 11,
                stale_drops: 3,
            })
        );
        assert_eq!(decoded.sd_accepted_records, None);
        assert_eq!(decoded.sd_max_write_ms, None);
        assert_eq!(decoded.adc_overruns, None);
        for flag in [16, 32, 128] {
            words[1] = 1 | flag;
            assert_eq!(decode_diagnostics(&words).unwrap().rf_tx_timing, None);
        }
        words[1] = 1;
        words[16] = 0x3154_4653;
        assert_eq!(decode_diagnostics(&words).unwrap().rf_tx_timing, None);
    }
    #[test]
    fn gb_power_monitor_block_is_tagged_and_never_shadows_sd_words() {
        let mut words = [0_u32; 24];
        words[0] = 1;
        words[4] = 1000;
        words[1] = 1 | 4 | 8 | 64;
        assert_eq!(decode_diagnostics(&words).unwrap().power_monitors, None); // older GB
        words[16..22].copy_from_slice(&[0x3143_544C, 1, 4000, 9, 2, 1]);
        let decoded = decode_diagnostics(&words).unwrap();
        assert_eq!(
            decoded.power_monitors,
            Some(PowerMonitorHealth {
                voltage_present: true,
                current_present: false,
                retry_delay_ms: 4000,
                retries: 9,
                bus_clears: Some(2),
                failed_bus_clears: Some(1),
            })
        );
        assert_eq!(decoded.rf_tx_timing, None);
        assert_eq!(decoded.current_sense, None);
        for flag in [16, 32, 128] {
            words[1] = 1 | flag;
            assert_eq!(decode_diagnostics(&words).unwrap().power_monitors, None);
        }
        let json = serde_json::to_value(
            decode_diagnostics(&[
                1, 0, 0, 0, 1000, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ])
            .unwrap(),
        )
        .unwrap();
        assert!(json.get("power_monitors").is_none() && json.get("current_sense").is_none());
    }
    #[test]
    fn pb_power_monitor_block_has_no_bus_clear_counters() {
        let mut words = [0_u32; 24];
        words[0] = 1;
        words[4] = 1000;
        words[1] = 1;
        words[16..20].copy_from_slice(&[0x3143_544C, 2, 8000, 5]);
        let mut tracker = Tracker::default();
        let now = Instant::now();
        assert!(tracker.observe_diagnostics("PB", &words, now, 1));
        assert!(tracker.observe_diagnostics("GB", &words, now, 1));
        let power = |sender: &str| {
            tracker.boards[sender]
                .diagnostics
                .as_ref()
                .unwrap()
                .0
                .power_monitors
                .clone()
                .unwrap()
        };
        assert_eq!(
            power("PB"),
            PowerMonitorHealth {
                voltage_present: false,
                current_present: true,
                retry_delay_ms: 8000,
                retries: 5,
                bus_clears: None,
                failed_bus_clears: None,
            }
        );
        assert_eq!(power("GB").bus_clears, Some(0));
    }
    #[test]
    fn ab_current_sense_status_names_channels_and_flags() {
        let mut words = [0_u32; 24];
        words[0] = 1;
        words[4] = 1000;
        words[1] = 1 | 4 | 64;
        words[16] = 0x3146_4552; // AB refusal block in 16..18 is not ours
        assert_eq!(decode_diagnostics(&words).unwrap().current_sense, None); // older AB
        words[19] = 0x314E_5343;
        words[20] = 0xF | (1 << 8) | (0b101 << 16);
        let status = decode_diagnostics(&words).unwrap().current_sense.unwrap();
        assert_eq!(status.untrusted, ["N2O", "N2", "Igniter", "H-bridge"]);
        assert!(status.mismatch_abort_enabled);
        assert_eq!(status.mismatch_latched, ["N2O", "Igniter"]);
        words[20] = 0b0100;
        let status = decode_diagnostics(&words).unwrap().current_sense.unwrap();
        assert_eq!(status.untrusted, ["Igniter"]);
        assert!(!status.mismatch_abort_enabled && status.mismatch_latched.is_empty());
        words[1] = 1 | 16; // SD counters own word 19 on other boards
        assert_eq!(decode_diagnostics(&words).unwrap().current_sense, None);
    }
    #[test]
    fn service_faults_share_word_six_without_changing_the_watchdog_mask() {
        let mut words = [0u32; 24];
        words[0] = 1;
        words[4] = 1000;
        words[6] = 5;
        let d = decode_diagnostics(&words).unwrap();
        assert_eq!(d.watchdog_missing_mask, 5);
        assert!(d.service_faults.is_empty());
        words[6] = 5 | (0x0a << 16);
        let d = decode_diagnostics(&words).unwrap();
        assert_eq!(d.watchdog_missing_mask, 5);
        assert_eq!(
            d.service_faults,
            ["OTA storage unavailable", "Flight-state cache unavailable"]
        );
        words[6] = 0x80 << 16;
        assert_eq!(
            decode_diagnostics(&words).unwrap().service_faults,
            ["Service 7 unavailable"]
        );
        let json = serde_json::to_value(
            decode_diagnostics(&[
                1, 0, 0, 0, 1000, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ])
            .unwrap(),
        )
        .unwrap();
        assert!(
            json.get("service_faults").is_none(),
            "omitted when every service started"
        );
    }

    #[test]
    fn signed_temperature_extension_preserves_legacy_diagnostics() {
        let mut words = [0_u32; 24];
        words[0] = 1;
        words[4] = 1000;
        words[1] = 0xff;
        words[7] = 12345;
        words[23] = 42;
        let old = decode_diagnostics(&words).unwrap();
        assert_eq!(old.die_temperature_centi_c, None);
        words[1] |= (u32::from((-1234_i16) as u16) << 16) | 0x100 | (2 << 9);
        let mut extended = decode_diagnostics(&words).unwrap();
        assert_eq!(extended.die_temperature_centi_c, Some(-1234));
        assert_eq!(extended.die_temperature_sample_age_ms, 200);
        extended.die_temperature_centi_c = None;
        extended.die_temperature_sample_age_ms = 0;
        assert_eq!(old, extended); // every prior counter survives bit-for-bit
        words[1] = (u32::from(30000_u16) << 16) | 0x100;
        assert_eq!(
            decode_diagnostics(&words).unwrap().die_temperature_centi_c,
            None
        );
    }
    #[test]
    fn dynamic_rows_count_outages_once_and_survive_snapshot_reload() {
        let mut h = Tracker::default();
        let t = Instant::now();
        assert!(h.snapshot(t, false).is_empty());
        h.observe("NEW_BOARD", t, 100);
        assert_eq!(h.snapshot(t, false)[0].reconnects, 0);
        let row = h.snapshot(at(t, 15_000), false).remove(0);
        assert!(!row.healthy);
        assert_eq!(row.disconnects, 1);
        assert_eq!(row.current_outage_ms, 3000);
        assert_eq!(h.snapshot(at(t, 16_000), false)[0].disconnects, 1);
        h.observe("NEW_BOARD", at(t, 17_000), 1); // UTC can move backwards.
        h.observe("NEW_BOARD", at(t, 18_000), 2);
        let row = h.snapshot(at(t, 18_000), false).remove(0);
        assert!(row.healthy);
        assert_eq!(row.reconnects, 1);
        assert_eq!(row.offline_ms, 5000);
    }
    #[test]
    fn gap_is_detected_even_without_an_open_dashboard() {
        let mut h = Tracker::default();
        let t = Instant::now();
        h.observe("GW", t, 0);
        h.observe("GB", at(t, 20_000), 20_000);
        let rows = h.snapshot(at(t, 20_000), false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].disconnects, 1);
        assert_eq!(rows[0].reconnects, 1);
    }
    #[test]
    fn cached_discovery_does_not_fake_liveness_or_reconnection() {
        let mut h = Tracker::default();
        let t = Instant::now();
        h.announcement("RF", "rocket_comms", 1, 0, t, 100);
        h.announcement("RF", "rocket_comms", 1, 0, at(t, 20_000), 20_100);
        assert!(!h.snapshot(at(t, 20_000), false)[0].healthy);
        h.announcement("RF", "rocket_comms", 2, 0, at(t, 21_000), 21_100);
        assert_eq!(h.snapshot(at(t, 21_000), false)[0].reconnects, 1);
        h.announcement("GHOST", "rocket_comms", 1, 13_000, t, 100);
        assert_eq!(h.snapshot(at(t, 21_000), false).len(), 1);
    }
    #[test]
    fn test_fire_filters_av_bay_and_dynamic_rocket_only_senders() {
        let mut h = Tracker::default();
        let t = Instant::now();
        for name in ["FC", "RF", "PB", "RRLS", "DAQB", "VB", "EXTRA", "SHARED"] {
            h.observe(name, t, 0);
        }
        h.membership("EXTRA", "rocket_comms");
        h.membership("SHARED", "rocket_comms");
        h.membership("SHARED", "umbilical_comms");
        let names: Vec<_> = h
            .snapshot(t, true)
            .into_iter()
            .map(|r| r.sender_id)
            .collect();
        assert_eq!(names, ["DAQ", "SHARED", "VB"]);
        assert_eq!(h.snapshot(t, false).len(), 8);
        h.clear();
        assert!(h.snapshot(t, false).is_empty());
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;
    fn at(t: Instant, ms: u64) -> Instant {
        t + std::time::Duration::from_millis(ms)
    }
    #[test]
    fn exact_uptime_optional_capabilities_and_invalid_versions() {
        let mut words = [0; 24];
        words[0] = 1;
        words[2] = u32::MAX;
        words[3] = 7;
        words[4] = 1000;
        words[7] = 123;
        let report = decode_diagnostics(&words).unwrap();
        assert_eq!(report.uptime_ticks, (7u64 << 32) | u64::from(u32::MAX));
        assert_eq!(report.heap_live_bytes, None);
        assert_eq!(report.can_rx_drops, None);
        words[1] = 1 | 2 | 16;
        let report = decode_diagnostics(&words).unwrap();
        assert_eq!(report.heap_live_bytes, Some(123));
        assert_eq!(report.can_rx_drops, Some(0));
        assert_eq!(report.sd_flushed_records, Some(0));
        words[0] = 2;
        assert!(decode_diagnostics(&words).is_none());
        words[0] = 1;
        words[4] = 0;
        assert!(decode_diagnostics(&words).is_none());
        assert!(decode_diagnostics(&[]).is_none());
    }
    #[test]
    fn diagnostics_age_separately_and_do_not_fake_traffic_or_hide_modes() {
        let mut tracker = Tracker::default();
        let at = Instant::now();
        tracker.observe("FC", at, 1000);
        let mut words = [0; 24];
        words[0] = 1;
        words[2] = 1234;
        words[4] = 1000;
        assert!(tracker.observe_diagnostics("FC", &words, at, 1000));
        let rows = tracker.snapshot(at + std::time::Duration::from_secs(16), false);
        assert!(!rows[0].healthy);
        assert_eq!(rows[0].diagnostics.as_ref().unwrap().received_age_ms, 16000);
        assert!(tracker.snapshot(at, true).is_empty());
    }
    #[test]
    fn launch_log_companion_requires_daq_and_ages_independently_of_all_other_health() {
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let mut base = [0; 24];
        base[0] = 1;
        base[4] = 1000;
        let launch = [42, 0, 20_000, 0, 10, 0, 7];
        let expected = Some(([42, 20_000], 10));
        assert!(!tracker.observe_launch_log_status("FC", &launch, now, 1000, 0, 0));
        assert!(!tracker.observe_launch_log_status("@123", &launch, now, 1000, 0, 0));
        assert!(tracker.observe_diagnostics("DAQ", &base, now, 1000));
        assert!(tracker.observe_launch_log_status("DAQB", &launch, at(now, 100), 1100, 0, 0));
        let projected = |tracker: &mut Tracker, time, expected| {
            tracker
                .snapshot_with_launch_expected(time, false, expected, true)
                .remove(0)
                .diagnostics
                .unwrap()
                .launch_log
                .unwrap()
        };
        let initial = projected(&mut tracker, at(now, 500), expected);
        assert_eq!(initial.received_age_ms, 400);
        assert_eq!(initial.matches_expected, Some(true));
        assert_eq!(
            initial.flags & (16 | 32),
            0,
            "matching clock is not evidence of open files"
        );
        assert!(tracker.observe_diagnostics("DAQ", &base, at(now, 1000), 2000));
        assert!(tracker.observe_sd_status("DAQ", &[3, 0, 0, 0, 0, 0, 0, 0], at(now, 1200), 2200));
        let stale = projected(&mut tracker, at(now, 13_000), expected);
        assert_eq!(stale.received_age_ms, 12_900);
        assert_eq!(stale.session, 42);
        assert!(!tracker.observe_launch_log_status("DAQ", &[0; 6], at(now, 14_000), 15_000, 0, 0));
        assert_eq!(
            projected(&mut tracker, at(now, 14_000), Some(([0, 0], 11))).matches_expected,
            Some(false)
        );
        let reset = [0, 0, 0, 0, 11, 0, 1];
        assert!(tracker.observe_launch_log_status("DAQ", &reset, at(now, 15_000), 16_000, 0, 0));
        let accepted_reset = projected(&mut tracker, at(now, 15_100), Some(([0, 0], 11)));
        assert_eq!(accepted_reset.received_age_ms, 100);
        assert_eq!(accepted_reset.matches_expected, Some(true));
        assert_eq!(accepted_reset.session, 0);
        let utc = 1_798_000_000_000;
        assert!(tracker.observe_launch_log_status(
            "DAQ",
            &reset,
            at(now, 16_000),
            17_000,
            utc - 30_000,
            utc
        ));
        let delayed = projected(&mut tracker, at(now, 16_500), Some(([0, 0], 11)));
        assert_eq!(delayed.received_age_ms, 30_500);
        assert_eq!(
            delayed.matches_expected,
            Some(true),
            "exact match never hides transport age"
        );
        assert!(!tracker.observe_launch_log_status(
            "DAQ",
            &launch,
            at(now, 17_000),
            18_000,
            utc + 101,
            utc
        ));
        assert_eq!(
            projected(&mut tracker, at(now, 17_000), Some(([0, 0], 11))).received_age_ms,
            31_000
        );
        tracker.clear();
        assert!(
            tracker
                .snapshot_with_launch_expected(at(now, 16_000), false, expected, true)
                .is_empty()
        );
    }
    #[test]
    fn sd_companion_has_independent_freshness_and_cannot_replace_base_health() {
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let mut base = [0; 24];
        base[0] = 1;
        base[4] = 1000;
        base[2] = 123;
        assert!(tracker.observe_diagnostics("DAQ", &base, now, 1000));
        let sd = [3, u32::MAX, 10, 5, 2, 42, 41, 1];
        assert!(!tracker.observe_sd_status("FC", &sd, now, 1000));
        assert!(tracker.observe_sd_status("DAQ", &sd, at(now, 100), 1100));
        let row = tracker.snapshot(at(now, 500), false).remove(0);
        let report = row.diagnostics.unwrap();
        assert_eq!(report.version, 1);
        assert_eq!(report.uptime_ticks, 123);
        assert_eq!(report.received_age_ms, 500);
        assert_eq!(report.sd_status_received_age_ms, Some(400));
        assert_eq!(report.sd_last_write_age_ms, None);
        assert_eq!(report.sd_last_flush_age_ms, Some(10));
        assert_eq!(
            row.rx_observations, 0,
            "diagnostics do not fabricate ordinary traffic"
        );
        base[2] = 456;
        assert!(tracker.observe_diagnostics("DAQ", &base, at(now, 900), 1900));
        let report = tracker
            .snapshot(at(now, 1000), false)
            .remove(0)
            .diagnostics
            .unwrap();
        assert_eq!(report.uptime_ticks, 456);
        assert_eq!(report.received_age_ms, 100);
        assert_eq!(report.sd_status_received_age_ms, Some(900));
        assert_eq!(report.sd_retry_requested_token, Some(42));
        assert!(!tracker.observe_sd_status("DAQ", &[0; 7], at(now, 1100), 2100));
        assert_eq!(tracker.daq_sd_status(at(now, 13_000)).unwrap().1, 12_900);
        assert!(
            decode_diagnostics(&[0; 32]).is_none(),
            "BOARD_HEALTH remains exactly24 words/version1"
        );
    }

    #[test]
    fn daq_recording_status_is_published_before_and_without_a_board_health_report() {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        tracker.observe("DAQ", now, 1000);
        assert!(tracker.observe_sd_status("DAQ", &[7, 0, 0, 0, 0, 0, 0, 0], at(now, 100), 1100));
        let rows = tracker.snapshot(at(now, 200), false);
        let report = rows[0]
            .diagnostics
            .as_ref()
            .expect("SD status reaches the operator without BOARD_HEALTH");
        assert_eq!(
            report.version, 0,
            "version 0 marks a report without board health"
        );
        assert_eq!(report.sd_flags, Some(7));
        assert_eq!(report.sd_status_received_age_ms, Some(100));
        assert!(
            tracker.recording_snapshot(at(now, 200))[0]
                .diagnostics
                .is_none(),
            "recordings never store a board health report the board did not send"
        );
        let mut base = [0_u32; 24];
        base[0] = 1;
        base[4] = 1000;
        assert!(tracker.observe_diagnostics("DAQ", &base, at(now, 300), 1300));
        let report = tracker.snapshot(at(now, 400), false)[0]
            .diagnostics
            .clone()
            .unwrap();
        assert_eq!(report.version, 1);
        assert_eq!(report.sd_flags, Some(7));
    }
}
