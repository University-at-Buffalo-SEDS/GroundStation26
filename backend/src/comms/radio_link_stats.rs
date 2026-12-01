//! RFD900x link statistics: the modem's own counters (`ATI7`) beside the
//! station's host-side counters, so damaged packets can be told from lost
//! ones. See `docs/backend/radio-link-stats.md`.
//!
//! Two sources:
//! * **Host counters, always on, never touch the modem.** Every 10 s the
//!   station records the raw-UART frames it took and rejected by CRC
//!   (`link_quality`) and the SEDSnet radio side's received, sent and
//!   retried packets, as deltas.
//! * **Modem counters, `ATI7`, only on request.** The RFD900x ASYNC firmware
//!   has no in-band statistics the station can use: RT (remote) commands are
//!   unsupported, and the only documented in-band report is MAVLink
//!   RADIO_STATUS, which needs MAVLink framing and host heartbeats on a link
//!   that carries raw SEDSnet. `ATI7` needs command mode, which holds the
//!   radio for about 3 s. It runs only on an explicit operator request, or
//!   on an opt-in idle poll (`GS_RADIO_LINK_STATS_POLL_S`), and only while
//!   the station is in Startup or Idle with nothing running (`block_reason`).
//!   Any Abort request cancels a read at once and gives the radio back.
//!
//! The `ATI7` line format of ASYNC 4.03 is unpublished. The parser reads the
//! SiK report format (`tdm_show_rssi`), keeps every other `key=value` number
//! it finds, and always keeps the raw lines.
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Host counters are sampled this often.
pub(crate) const HOST_PERIOD_MS: u64 = 10_000;
/// Host intervals kept for the API (one hour at 10 s).
const HOST_HISTORY: usize = 360;
/// Modem samples kept for the API.
const MODEM_HISTORY: usize = 50;
/// Shortest allowed idle-poll period: each read holds the radio about 3 s.
pub(crate) const MIN_POLL_S: u64 = 60;

/// Counters from one `ATI7` report. Every field is optional: the ASYNC 4.03
/// format is unpublished, so only what the modem printed is filled in.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub(crate) struct ModemCounters {
    /// Averaged RSSI of received packets (radio units; SiK: about
    /// 1.9 per dB, dBm ≈ raw / 1.9 − 127).
    pub local_rssi: Option<u32>,
    /// The remote end's RSSI as the peer reported it (point-to-point SiK;
    /// meaningless on a broadcast mesh).
    pub remote_rssi: Option<u32>,
    pub local_noise: Option<u32>,
    pub remote_noise: Option<u32>,
    /// Packets received since the previous report: SiK clears this count
    /// every time it prints the report.
    pub packets_since_report: Option<u64>,
    /// Transmit failures (`txe`), cumulative since the modem booted.
    pub tx_errors: Option<u64>,
    /// Received packets that failed the radio's own check and were dropped
    /// (`rxe`), cumulative.
    pub rx_errors: Option<u64>,
    /// Serial overflows, transmit and receive side (`stx`, `srx`).
    pub serial_tx_overflow: Option<u64>,
    pub serial_rx_overflow: Option<u64>,
    /// ECC: corrected bit errors and corrected packets (`ecc=a/b`). ASYNC has
    /// no ECC setting, so these stay zero or absent there.
    pub corrected_errors: Option<u64>,
    pub corrected_packets: Option<u64>,
    /// Decryption CRC failures (`crce`, SiK builds with AES).
    pub crc_errors: Option<u64>,
    pub temperature_c: Option<i64>,
    pub duty_cycle_offset: Option<u64>,
    /// Any other `key=value` number the modem printed.
    pub other: BTreeMap<String, i64>,
}

fn find_ci(text: &str, label: &str) -> Option<usize> {
    text.to_ascii_lowercase().find(&label.to_ascii_lowercase())
}

fn leading_number(s: &str) -> Option<i64> {
    let s = s.trim_start();
    let end = s
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && c == '-')))
        .map_or(s.len(), |(i, _)| i);
    s[..end].parse().ok()
}

/// `a/b` after `label`, e.g. "L/R RSSI: 200/190".
fn pair_after(text: &str, label: &str) -> (Option<u32>, Option<u32>) {
    let Some(at) = find_ci(text, label) else {
        return (None, None);
    };
    let rest = &text[at + label.len()..];
    let first = leading_number(rest).and_then(|v| u32::try_from(v).ok());
    let second = rest
        .trim_start()
        .split_once('/')
        .filter(|(a, _)| a.chars().all(|c| c.is_ascii_digit()))
        .and_then(|(_, b)| leading_number(b))
        .and_then(|v| u32::try_from(v).ok());
    (first, second)
}

/// Parses an `ATI7` answer. Returns `None` when it holds no number at all
/// (an `ERROR`, an echo, or nothing).
pub(crate) fn parse_ati7(lines: &[String]) -> Option<ModemCounters> {
    let text = lines.join(" ");
    let mut c = ModemCounters::default();
    (c.local_rssi, c.remote_rssi) = pair_after(&text, "L/R RSSI:");
    (c.local_noise, c.remote_noise) = pair_after(&text, "L/R noise:");
    if c.local_rssi.is_none()
        && let Some(at) = find_ci(&text, "RSSI:")
    {
        c.local_rssi = leading_number(&text[at + 5..]).and_then(|v| u32::try_from(v).ok());
    }
    if c.local_noise.is_none()
        && let Some(at) = find_ci(&text, "noise:")
    {
        c.local_noise = leading_number(&text[at + 6..]).and_then(|v| u32::try_from(v).ok());
    }
    if let Some(at) = find_ci(&text, "pkts:") {
        c.packets_since_report =
            leading_number(&text[at + 5..]).and_then(|v| u64::try_from(v).ok());
    }
    for token in text.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty()
            || key.len() > 24
            || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        let first = leading_number(value);
        let unsigned = first.and_then(|v| u64::try_from(v).ok());
        match key.as_str() {
            "txe" => c.tx_errors = unsigned,
            "rxe" => c.rx_errors = unsigned,
            "stx" => c.serial_tx_overflow = unsigned,
            "srx" => c.serial_rx_overflow = unsigned,
            "crce" => c.crc_errors = unsigned,
            "temp" => c.temperature_c = first,
            "dco" => c.duty_cycle_offset = unsigned,
            "ecc" => {
                c.corrected_errors = unsigned;
                c.corrected_packets = value
                    .split_once('/')
                    .and_then(|(_, b)| leading_number(b))
                    .and_then(|v| u64::try_from(v).ok());
            }
            _ => {
                if let Some(v) = first
                    && c.other.len() < 32
                {
                    c.other.insert(key, v);
                }
            }
        }
    }
    (c != ModemCounters::default()).then_some(c)
}

/// Signal quality from one report.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
pub(crate) struct Signal {
    /// RSSI minus noise floor, in radio units (SiK: about 1.9 per dB).
    pub margin: Option<i64>,
    pub remote_margin: Option<i64>,
    /// The margin in dB on the SiK scale (units / 1.9). Unverified on ASYNC.
    pub margin_db_sik_scale: Option<f64>,
    /// RSSI in dBm on the SiK scale (raw / 1.9 − 127). Unverified on ASYNC.
    pub rssi_dbm_sik_scale: Option<f64>,
}

pub(crate) fn signal(c: &ModemCounters) -> Signal {
    let margin = |rssi: Option<u32>, noise: Option<u32>| Some(i64::from(rssi?) - i64::from(noise?));
    let local = margin(c.local_rssi, c.local_noise);
    Signal {
        margin: local,
        remote_margin: margin(c.remote_rssi, c.remote_noise),
        margin_db_sik_scale: local.map(|m| round1(m as f64 / 1.9)),
        rssi_dbm_sik_scale: c.local_rssi.map(|r| round1(f64::from(r) / 1.9 - 127.0)),
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn percent(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| round1(part as f64 * 100.0 / whole as f64))
}

/// Station-side counters at one moment (monotonic totals).
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
pub(crate) struct HostTotals {
    pub good_frames: u64,
    pub crc_failures: u64,
    /// The SEDSnet radio side (`rocket_comms`), when the router has one.
    pub radio_rx_packets: Option<u64>,
    pub radio_tx_packets: Option<u64>,
    pub radio_tx_retries: Option<u64>,
}

/// Station-side counters over one interval.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
pub(crate) struct HostDelta {
    pub span_ms: u64,
    /// Raw-UART frames taken (CRC good) and rejected by CRC: damaged
    /// frames that reached this station.
    pub good_frames: u64,
    pub crc_failures: u64,
    pub crc_failure_percent: Option<f64>,
    /// SEDSnet packets received and sent on the radio side, and reliable
    /// retransmissions (an unacknowledged send: lost one way or the other).
    pub radio_rx_packets: Option<u64>,
    pub radio_tx_packets: Option<u64>,
    pub radio_tx_retries: Option<u64>,
    pub retry_percent: Option<f64>,
}

fn delta(now: u64, then: u64) -> u64 {
    now.saturating_sub(then)
}

pub(crate) fn host_delta(then: &HostTotals, now: &HostTotals, span_ms: u64) -> HostDelta {
    let good = delta(now.good_frames, then.good_frames);
    let crc = delta(now.crc_failures, then.crc_failures);
    let opt = |a: Option<u64>, b: Option<u64>| Some(delta(a?, b?));
    let tx = opt(now.radio_tx_packets, then.radio_tx_packets);
    let retries = opt(now.radio_tx_retries, then.radio_tx_retries);
    HostDelta {
        span_ms,
        good_frames: good,
        crc_failures: crc,
        crc_failure_percent: percent(crc, good + crc),
        radio_rx_packets: opt(now.radio_rx_packets, then.radio_rx_packets),
        radio_tx_packets: tx,
        radio_tx_retries: retries,
        retry_percent: tx.zip(retries).and_then(|(tx, r)| percent(r, tx)),
    }
}

/// The modem's counters between two `ATI7` reads.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
pub(crate) struct ModemDelta {
    pub span_ms: u64,
    /// A cumulative counter went backwards: the modem rebooted (for example
    /// a modem check's ATZ) and the deltas count from that reboot.
    pub counters_reset: bool,
    /// Packets the modem received intact (its `pkts` count, which it clears
    /// at every report).
    pub packets: Option<u64>,
    /// Packets the modem received damaged and dropped (`rxe`): they never
    /// reach the station, so the station sees them as lost.
    pub rx_errors: Option<u64>,
    /// Damaged packets repaired by ECC (`ecc` second field).
    pub corrected_packets: Option<u64>,
    pub tx_errors: Option<u64>,
    pub serial_rx_overflow: Option<u64>,
    pub serial_tx_overflow: Option<u64>,
    /// rx_errors / (packets + rx_errors).
    pub damaged_percent: Option<f64>,
    /// corrected_packets / packets.
    pub corrected_percent: Option<f64>,
}

pub(crate) fn modem_delta(then: &ModemCounters, now: &ModemCounters, span_ms: u64) -> ModemDelta {
    let mut reset = false;
    let mut cumulative = |a: Option<u64>, b: Option<u64>| -> Option<u64> {
        let (now, then) = (a?, b?);
        if now < then {
            reset = true;
            Some(now)
        } else {
            Some(now - then)
        }
    };
    let rx_errors = cumulative(now.rx_errors, then.rx_errors);
    let corrected = cumulative(now.corrected_packets, then.corrected_packets);
    let tx_errors = cumulative(now.tx_errors, then.tx_errors);
    let srx = cumulative(now.serial_rx_overflow, then.serial_rx_overflow);
    let stx = cumulative(now.serial_tx_overflow, then.serial_tx_overflow);
    let packets = now.packets_since_report;
    ModemDelta {
        span_ms,
        counters_reset: reset,
        packets,
        rx_errors,
        corrected_packets: corrected,
        tx_errors,
        serial_rx_overflow: srx,
        serial_tx_overflow: stx,
        damaged_percent: packets.zip(rx_errors).and_then(|(p, e)| percent(e, p + e)),
        corrected_percent: packets.zip(corrected).and_then(|(p, c)| percent(c, p)),
    }
}

/// What a read concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReadOutcome {
    /// `ATI7` answered with counters.
    Read,
    /// The modem answered `ATI7` with nothing this parser understands; the
    /// raw lines are kept.
    Unparsed,
    NoResponse,
    /// An Abort, or the station leaving Startup/Idle, ended the read; the
    /// radio was given back at once.
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReadTrigger {
    Operator,
    IdlePoll,
}

/// One modem statistics read.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ModemSample {
    pub unix_ms: u64,
    pub trigger: ReadTrigger,
    pub outcome: ReadOutcome,
    pub summary: String,
    pub identity: Option<String>,
    pub counters: Option<ModemCounters>,
    pub signal: Option<Signal>,
    /// Since the previous successful read (none for the first one).
    pub modem_interval: Option<ModemDelta>,
    /// Station counters over the same span as `modem_interval`.
    pub host_interval: Option<HostDelta>,
    pub damaged_vs_lost: Option<DamagedVsLost>,
    pub raw: Vec<String>,
    /// How long the radio was held for this read.
    pub radio_hold_ms: u64,
    /// "resumed" (ATO), "rebooted" (ATZ fallback), "untouched" or "unknown".
    pub data_mode: &'static str,
    #[serde(skip)]
    pub host_totals: Option<HostTotals>,
}

/// The ECC question for one interval. ASYNC has no ECC, so a damaged air
/// packet is dropped by the modem (counted in `air_damaged_dropped`), and a
/// packet cut short or interleaved on the way to the UART fails the station's
/// CRC (`host_damaged`). Lost packets show up only as reliable retries and as
/// missing traffic.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
pub(crate) struct DamagedVsLost {
    pub air_received: Option<u64>,
    pub air_damaged_dropped: Option<u64>,
    pub air_corrected: Option<u64>,
    pub host_frames_good: u64,
    pub host_damaged: u64,
    pub reliable_retries: Option<u64>,
    /// Damaged (dropped by the modem or failed at the station) out of all
    /// packets and frames that reached either.
    pub damaged_percent: Option<f64>,
    /// ECC-repaired packets out of all received air packets.
    pub corrected_percent: Option<f64>,
}

pub(crate) fn damaged_vs_lost(modem: &ModemDelta, host: Option<&HostDelta>) -> DamagedVsLost {
    let host_good = host.map_or(0, |h| h.good_frames);
    let host_bad = host.map_or(0, |h| h.crc_failures);
    let air_bad = modem.rx_errors.unwrap_or(0);
    let seen = modem.packets.unwrap_or(0) + air_bad + host_good + host_bad;
    DamagedVsLost {
        air_received: modem.packets,
        air_damaged_dropped: modem.rx_errors,
        air_corrected: modem.corrected_packets,
        host_frames_good: host_good,
        host_damaged: host_bad,
        reliable_retries: host.and_then(|h| h.radio_tx_retries),
        damaged_percent: percent(air_bad + host_bad, seen),
        corrected_percent: modem.corrected_percent,
    }
}

/// One host interval, as kept and recorded.
#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct HostInterval {
    pub end_unix_ms: u64,
    #[serde(flatten)]
    pub delta: HostDelta,
    /// A modem read held the radio during this interval.
    pub modem_hold: bool,
}

#[derive(Default)]
struct Store {
    modem: VecDeque<ModemSample>,
    host: VecDeque<HostInterval>,
    last_host: Option<(u64, HostTotals)>,
    /// Latest host totals, for a modem read to stamp itself with.
    latest_totals: Option<HostTotals>,
    /// Modem samples not yet written to the recording.
    unrecorded: Vec<ModemSample>,
    hold_seen: bool,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Store) -> T) -> T {
    let mut guard = STORE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(Store::default))
}

pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Records a host sample; returns the finished interval, if any.
pub(crate) fn record_host(now_ms: u64, totals: HostTotals, holding: bool) -> Option<HostInterval> {
    with(|s| {
        s.latest_totals = Some(totals);
        s.hold_seen |= holding;
        let previous = s.last_host.replace((now_ms, totals));
        let (then_ms, then) = previous?;
        let interval = HostInterval {
            end_unix_ms: now_ms,
            delta: host_delta(&then, &totals, now_ms.saturating_sub(then_ms)),
            modem_hold: std::mem::take(&mut s.hold_seen),
        };
        if s.host.len() >= HOST_HISTORY {
            s.host.pop_front();
        }
        s.host.push_back(interval);
        Some(interval)
    })
}

/// Marks that a modem read holds the radio (the next host interval says so).
pub(crate) fn note_hold() {
    with(|s| s.hold_seen = true);
}

/// Completes a finished read with its intervals and stores it.
pub(crate) fn record_modem(mut sample: ModemSample) -> ModemSample {
    with(|s| {
        sample.host_totals = s.latest_totals;
        if let Some(counters) = &sample.counters {
            sample.signal = Some(signal(counters));
            let previous = s
                .modem
                .iter()
                .rev()
                .find(|p| p.counters.is_some() && p.identity == sample.identity);
            if let Some(previous) = previous {
                let span = sample.unix_ms.saturating_sub(previous.unix_ms);
                let modem = modem_delta(
                    previous.counters.as_ref().unwrap_or(counters),
                    counters,
                    span,
                );
                let host = previous
                    .host_totals
                    .zip(sample.host_totals)
                    .map(|(then, now)| host_delta(&then, &now, span));
                sample.damaged_vs_lost = Some(damaged_vs_lost(&modem, host.as_ref()));
                sample.modem_interval = Some(modem);
                sample.host_interval = host;
            }
        }
        if s.modem.len() >= MODEM_HISTORY {
            s.modem.pop_front();
        }
        s.modem.push_back(sample.clone());
        if s.unrecorded.len() < MODEM_HISTORY {
            s.unrecorded.push(sample.clone());
        }
        sample
    })
}

pub(crate) fn take_unrecorded() -> Vec<ModemSample> {
    with(|s| std::mem::take(&mut s.unrecorded))
}

/// When the last read finished (any outcome), for the idle poll.
pub(crate) fn last_read_ms() -> Option<u64> {
    with(|s| s.modem.back().map(|m| m.unix_ms))
}

// --- Abort and station gate --------------------------------------------------

/// Bumped by every Abort request (`manual_abort_intent`), before the Abort
/// is published. A read in progress sees the change at its next poll and
/// gives the radio back.
static ABORT_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn note_abort_requested() {
    ABORT_EPOCH.fetch_add(1, Ordering::AcqRel);
}

pub(crate) fn abort_epoch() -> u64 {
    ABORT_EPOCH.load(Ordering::Acquire)
}

/// `None` until the station state is known: unknown blocks.
static GATE: Mutex<Option<Option<String>>> = Mutex::new(None);

pub(crate) fn set_gate(block_reason: Option<String>) {
    *GATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(block_reason);
}

pub(crate) fn gate() -> Result<(), String> {
    match &*GATE.lock().unwrap_or_else(|e| e.into_inner()) {
        None => Err("station state is not known yet".into()),
        Some(Some(reason)) => Err(reason.clone()),
        Some(None) => Ok(()),
    }
}

/// Command mode for statistics is allowed only in Startup or Idle: not in
/// PreFill or FillTest (the modem check allows those), never while Aborted,
/// filling, armed or in flight.
pub(crate) fn flight_state_block(state: crate::types::FlightState) -> Option<String> {
    use crate::types::FlightState as F;
    (!matches!(state, F::Startup | F::Idle)).then(|| {
        format!("station is in flight state {state:?}; statistics are read only in Startup or Idle")
    })
}

/// Why the radio may not be put in command mode for statistics now.
pub(crate) fn block_reason(state: &crate::state::AppState) -> Option<String> {
    let flight = *state.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(reason) = flight_state_block(flight) {
        return Some(reason);
    }
    if state.manual_abort_intent.pending_epoch().is_some()
        || state.deferred_abort.manual_pending()
        || state.abort_indicator_latched()
    {
        return Some("an Abort is pending or latched (Reset all clears it)".into());
    }
    super::rfd_modem::station_block_reason(state)
}

/// May a read start now: the station gate, and the radio not carrying the
/// RRLS relay or takeover. The relay is checked only at the start: a read's
/// own 3 s pause can make the primary ask for the relay, which must not
/// cancel the read (an Abort or a station change does).
pub(crate) fn start_allowed() -> Result<(), String> {
    gate()?;
    relay_block().map_or(Ok(()), Err)
}

/// The radio carries the RRLS relay or takeover: it must not pause.
pub(crate) fn relay_block() -> Option<String> {
    if crate::rrls::takeover_active() || crate::rrls::handback_waiting() {
        return Some("the RRLS holds the AV bay (takeover)".into());
    }
    if crate::rrls::primary_relaying() {
        return Some("the AV bay is reached through the RRLS relay".into());
    }
    if crate::rrls::relay_engaged() {
        return Some("the RRLS relay is engaged".into());
    }
    None
}

/// `GS_RADIO_LINK_STATS_POLL_S`: idle-poll period in seconds, off when unset
/// or 0, at least `MIN_POLL_S`.
pub(crate) fn poll_period_s() -> Option<u64> {
    parse_poll(std::env::var("GS_RADIO_LINK_STATS_POLL_S").ok().as_deref())
}

pub(crate) fn parse_poll(value: Option<&str>) -> Option<u64> {
    let seconds = value?.trim().parse::<u64>().ok()?;
    (seconds > 0).then(|| seconds.max(MIN_POLL_S))
}

/// The poll is due: configured, period elapsed since the last read.
pub(crate) fn poll_due(period_s: Option<u64>, last_read_ms: Option<u64>, now_ms: u64) -> bool {
    let Some(period) = period_s else {
        return false;
    };
    last_read_ms.is_none_or(|last| now_ms.saturating_sub(last) >= period * 1000)
}

// --- API ---------------------------------------------------------------------

#[derive(Serialize)]
pub(crate) struct Status {
    /// The AV-bay link is a raw-UART serial radio this station can read.
    pub available: bool,
    pub read_allowed: bool,
    pub blocked_reason: Option<String>,
    /// A read or a modem check holds the radio now.
    pub running: bool,
    pub poll_period_s: Option<u64>,
    pub host_period_ms: u64,
    pub last_read: Option<ModemSample>,
    /// The newest reads first.
    pub reads: Vec<ModemSample>,
    /// The newest host intervals first (the last 5 minutes).
    pub host_recent: Vec<HostInterval>,
    /// Sums over `host_recent`.
    pub host_last_5_min: Option<HostDelta>,
    /// The MAC's view: the turn plan, whether an RRLS is heard, and RF's
    /// link metric from its beacons (docs/backend/radio-slot-grid.md).
    pub mesh: super::slot_grid::MeshStatus,
}

pub(crate) fn status() -> Status {
    let gate = start_allowed();
    let (reads, host_recent) = with(|s| {
        (
            s.modem.iter().rev().take(20).cloned().collect::<Vec<_>>(),
            s.host.iter().rev().take(30).copied().collect::<Vec<_>>(),
        )
    });
    let host_last_5_min = sum_host(&host_recent);
    Status {
        available: super::rfd_modem::av_bay_is_raw_radio(),
        read_allowed: gate.is_ok() && !super::rfd_modem::busy(),
        blocked_reason: gate.err(),
        running: super::rfd_modem::busy(),
        poll_period_s: poll_period_s(),
        host_period_ms: HOST_PERIOD_MS,
        last_read: reads.first().cloned(),
        reads,
        host_recent,
        host_last_5_min,
        mesh: super::slot_grid::mesh_status(),
    }
}

pub(crate) fn sum_host(intervals: &[HostInterval]) -> Option<HostDelta> {
    if intervals.is_empty() {
        return None;
    }
    let sum_opt = |f: fn(&HostDelta) -> Option<u64>| {
        intervals.iter().map(|i| f(&i.delta)).sum::<Option<u64>>()
    };
    let good: u64 = intervals.iter().map(|i| i.delta.good_frames).sum();
    let crc: u64 = intervals.iter().map(|i| i.delta.crc_failures).sum();
    let tx = sum_opt(|d| d.radio_tx_packets);
    let retries = sum_opt(|d| d.radio_tx_retries);
    Some(HostDelta {
        span_ms: intervals.iter().map(|i| i.delta.span_ms).sum(),
        good_frames: good,
        crc_failures: crc,
        crc_failure_percent: percent(crc, good + crc),
        radio_rx_packets: sum_opt(|d| d.radio_rx_packets),
        radio_tx_packets: tx,
        radio_tx_retries: retries,
        retry_percent: tx.zip(retries).and_then(|(t, r)| percent(r, t)),
    })
}

// --- Recording ---------------------------------------------------------------

pub(crate) const HOST_DATA_TYPE: &str = "GS_RADIO_LINK_HOST";
pub(crate) const MODEM_DATA_TYPE: &str = "GS_RADIO_MODEM_STATS";

fn sender() -> String {
    if crate::rrls::is_rrls() { "RRLS" } else { "GS" }.into()
}

pub(crate) fn host_row(interval: &HostInterval) -> crate::telemetry_db::DbWrite {
    crate::telemetry_db::DbWrite::Telemetry {
        timestamp_ms: interval.end_unix_ms as i64,
        source_timestamp_ms: None,
        data_type: HOST_DATA_TYPE.into(),
        sender_id: sender(),
        values_json: None,
        payload_json: serde_json::to_string(interval).unwrap_or_default(),
    }
}

pub(crate) fn modem_row(sample: &ModemSample) -> crate::telemetry_db::DbWrite {
    crate::telemetry_db::DbWrite::Telemetry {
        timestamp_ms: sample.unix_ms as i64,
        source_timestamp_ms: None,
        data_type: MODEM_DATA_TYPE.into(),
        sender_id: sender(),
        values_json: None,
        payload_json: serde_json::to_string(sample).unwrap_or_default(),
    }
}

/// The SEDSnet radio side's counters.
fn radio_side_totals(state: &crate::state::AppState) -> (Option<u64>, Option<u64>, Option<u64>) {
    let Some(router) = state.topology_router.get() else {
        return (None, None, None);
    };
    let stats = router.export_runtime_stats();
    stats
        .sides
        .iter()
        .find(|side| side.side_name == "rocket_comms")
        .map_or((None, None, None), |side| {
            (
                Some(side.rx_packets),
                Some(side.tx_packets),
                Some(side.tx_retries),
            )
        })
}

pub(crate) fn host_totals(state: &crate::state::AppState) -> HostTotals {
    let quality = super::link_quality::snapshot();
    let (rx, tx, retries) = radio_side_totals(state);
    HostTotals {
        good_frames: quality.good_frames_total,
        crc_failures: quality.crc_failures_total,
        radio_rx_packets: rx,
        radio_tx_packets: tx,
        radio_tx_retries: retries,
    }
}

/// Keeps the gate current (250 ms), samples host counters every
/// `HOST_PERIOD_MS`, records finished reads, and runs the opt-in idle poll.
pub(crate) fn spawn(state: std::sync::Arc<crate::state::AppState>) {
    tokio::spawn(async move {
        let mut last_host = std::time::Instant::now();
        let mut first = true;
        // The first poll waits one period: the startup modem check runs then.
        let started_ms = unix_ms();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            set_gate(block_reason(&state));
            let holding = super::rfd_modem::busy();
            if holding {
                note_hold();
            }
            if first || last_host.elapsed().as_millis() as u64 >= HOST_PERIOD_MS {
                first = false;
                last_host = std::time::Instant::now();
                let recorded = super::rfd_modem::av_bay_is_raw_radio();
                if let Some(interval) = record_host(unix_ms(), host_totals(&state), holding)
                    && recorded
                {
                    let _ = state
                        .db_queue_tx
                        .try_send(crate::telemetry_db::DbQueueItem::Write(host_row(&interval)));
                }
            }
            for sample in take_unrecorded() {
                let _ = state
                    .db_queue_tx
                    .try_send(crate::telemetry_db::DbQueueItem::Write(modem_row(&sample)));
            }
            if poll_due(
                poll_period_s(),
                last_read_ms().or(Some(started_ms)),
                unix_ms(),
            ) && start_allowed().is_ok()
                && !super::rfd_modem::busy()
                && super::rfd_modem::av_bay_is_raw_radio()
                && let Err(reason) =
                    super::rfd_modem::request_link_stats_read(ReadTrigger::IdlePoll)
            {
                log::debug!("radio link statistics poll not started: {reason}");
            }
        }
    });
}

#[cfg(test)]
#[path = "radio_link_stats_tests.rs"]
mod tests;
