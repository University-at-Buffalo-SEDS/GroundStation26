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
    sd_write_stats: Option<(crate::types::DaqSdWriteStats, Instant)>,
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
    /// Header stamp and uptime (ms) of the last BOARD_HEALTH that drove the
    /// safety-declaration condition (`admit_safety_fault_report`).
    safety_fault_order: Option<(crate::network_stamp::Stamp, u64)>,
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
/// Service fault bit 4 (BOARD_HEALTH word 6 bit 20), `TELEMETRY_SERVICE_SAFETY`
/// 0x10 in GW, DAQ, AB, VB, PB, RF and FC firmware: the board's SEDSnet router
/// refused to declare its safety types (ABORT and the commands, through
/// seds-corelib SAFETY) urgent. The board keeps running and retries every 5 s.
pub(crate) const SERVICE_FAULT_SAFETY_NOT_URGENT: u32 = 1 << 4;
pub(crate) const SAFETY_NOT_URGENT_LABEL: &str =
    "Safety message types not registered as urgent (retrying)";

/// Uptime drop that marks a reboot for [`Tracker::admit_safety_fault_report`]:
/// longer than any late delivery, so a late report of the same boot never
/// passes for a new boot.
pub(crate) const SAFETY_FAULT_REBOOT_MS: u64 = 10_000;

/// Whether a BOARD_HEALTH word 6 reports [`SERVICE_FAULT_SAFETY_NOT_URGENT`].
pub(crate) fn safety_types_not_urgent(word6: u32) -> bool {
    (word6 >> 16) & SERVICE_FAULT_SAFETY_NOT_URGENT != 0
}

/// Optional router services that failed to start (telemetry.c
/// TELEMETRY_SERVICE_*; bits 0..3 on RF/PB, bit 4 on GW/DAQ/AB/VB/PB/RF/FC). The
/// board keeps routing and retries them every 5 s; the operator sees which
/// feature is unavailable.
pub(crate) fn service_fault_labels(mask: u32) -> Vec<String> {
    const LABELS: [&str; 5] = [
        "Time sync setup failed",
        "OTA storage unavailable",
        "AV-bay underglow unavailable",
        "Flight-state cache unavailable",
        SAFETY_NOT_URGENT_LABEL,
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
                    sd_write_stats: None,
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
                    safety_fault_order: None,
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
    /// Whether an accepted BOARD_HEALTH from `sender` may drive its
    /// safety-declaration condition: its header stamp is not older than the
    /// last report that did, so a late "set" cannot reopen a cleared row. A
    /// reboot (uptime more than [`SAFETY_FAULT_REBOOT_MS`] below the last one,
    /// whatever its boot clock says) starts the order again.
    pub(crate) fn admit_safety_fault_report(
        &mut self,
        sender: &str,
        stamp: crate::network_stamp::Stamp,
        words: &[u32],
    ) -> bool {
        let Some(record) = self.boards.get_mut(canonical_sender_id(sender.trim())) else {
            return false;
        };
        if words.len() != 24 || words[4] == 0 {
            return false;
        }
        let ticks = u128::from(words[2]) | (u128::from(words[3]) << 32);
        let uptime_ms = (ticks * 1000 / u128::from(words[4])).min(u128::from(u64::MAX)) as u64;
        let admit = record.safety_fault_order.is_none_or(|(last, last_uptime)| {
            stamp >= last || uptime_ms.saturating_add(SAFETY_FAULT_REBOOT_MS) < last_uptime
        });
        if admit {
            record.safety_fault_order = Some((stamp, uptime_ms));
        }
        admit
    }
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

    /// DAQ_SD_WRITE_STATS from the canonical DAQ only.
    pub fn observe_sd_write_stats(
        &mut self,
        sender: &str,
        words: &[u32],
        now: Instant,
        wall_ms: u64,
    ) -> bool {
        if canonical_sender_id(sender.trim()) != "DAQ" {
            return false;
        }
        let Some(stats) = crate::daq_sd::decode_write_stats(words) else {
            return false;
        };
        self.record("DAQ", now, wall_ms).sd_write_stats = Some((stats, now));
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
                            || r.sd_write_stats.is_some()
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
                    if let Some((stats, received)) = &r.sd_write_stats {
                        let mut stats = stats.clone();
                        stats.received_age_ms = elapsed(now, *received);
                        report.sd_write_stats = Some(stats);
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
mod tests;

#[cfg(test)]
mod diagnostic_tests;
