//! Comparing and applying a plan, the save budget, the operator gate and the global run state.

use super::*;

/// The register the modem itself names as `e`, else the documented number.
pub(super) fn resolve(e: &Expect, snap: &Snapshot) -> (u8, Option<String>, Option<i64>) {
    if let Some((n, name, value)) = snap
        .named
        .iter()
        .find(|(_, name, _)| names_match(name, e.names))
    {
        return (*n, Some(name.clone()), Some(*value));
    }
    snap.values
        .iter()
        .find(|(n, _, _)| *n == e.number)
        .cloned()
        .unwrap_or((e.number, None, None))
}
pub(super) fn compare(plan: &Plan, snap: &Snapshot, source: MapSource) -> Vec<RegisterRow> {
    plan.regs
        .iter()
        .map(|e| {
            let (number, name, observed) = resolve(e, snap);
            let name_ok = match (&name, source) {
                (Some(name), _) => names_match(name, e.names),
                (None, MapSource::Fingerprint) => true,
                (None, _) => false,
            };
            let status = if e.policy == Policy::Info {
                "info"
            } else if observed.is_none() {
                "unread"
            } else if name.is_some() && !name_ok {
                "name_mismatch"
            } else if observed == e.value {
                "match"
            } else {
                "differs"
            };
            RegisterRow {
                number,
                name,
                observed,
                expected: e.value,
                policy: e.policy,
                status,
            }
        })
        .collect()
}
pub(crate) type Gate<'a> = &'a dyn Fn() -> Result<(), String>;
/// Runs one bounded check. `gate` is consulted before command mode is
/// entered, before the first write and again before `AT&W`. `allow_save`
/// is false once this process has used its EEPROM write budget.
pub(crate) fn run(
    io: &mut dyn ModemIo,
    plan: &Plan,
    trigger: Trigger,
    mode: Mode,
    timing: Timing,
    gate: Gate<'_>,
    allow_save: bool,
) -> Report {
    let started = io.now();
    let mut report = Report::new(trigger, mode);
    if mode == Mode::Skip {
        return Report::skipped(trigger, mode, "modem check disabled by operator override");
    }
    if let Err(reason) = gate() {
        return Report::skipped(trigger, mode, format!("not checked: {reason}"));
    }
    let mut d = Driver {
        deadline: started + timing.overall,
        io,
        t: timing,
        rx: Vec::with_capacity(1024),
        saw_plus_ok: false,
        plus_sent: false,
        cancel: None,
    };
    let result = run_inner(&mut d, plan, mode, gate, allow_save, &mut report);
    if let Err(abort) = result {
        let what = match abort {
            Abort::Io(e) => format!("serial error: {e}"),
            Abort::Deadline => "check exceeded its time bound".into(),
            Abort::Cancelled => "check cancelled".into(),
        };
        report.outcome = if report.eeprom_saved {
            Outcome::VerifyFailed
        } else {
            Outcome::Failed
        };
        report.summary = what.clone();
        report.warnings.push(what);
        if report.data_mode == DataMode::Untouched {
            report.data_mode = DataMode::Unknown;
        }
    }
    report.duration_ms = d.io.now().saturating_sub(started).as_millis() as u64;
    report.finished_unix_ms = unix_ms();
    report
}
/// Operator "Reset radio": enter command mode and reboot the modem with ATZ
/// (settings are reloaded from EEPROM; nothing is written). The caller closes
/// the serial port before and reopens it after, so even when the modem does
/// not answer, the host side of the link restarts.
pub(crate) fn run_reset(io: &mut dyn ModemIo, timing: Timing, gate: Gate<'_>) -> Report {
    let started = io.now();
    let trigger = Trigger::Operator;
    if let Err(reason) = gate() {
        return Report::skipped(trigger, Mode::Reset, format!("not reset: {reason}"));
    }
    let mut report = Report::new(trigger, Mode::Reset);
    let mut d = Driver {
        deadline: started + timing.overall,
        io,
        t: timing,
        rx: Vec::with_capacity(256),
        saw_plus_ok: false,
        plus_sent: false,
        cancel: None,
    };
    let result = (|| -> Result<(), Abort> {
        if !d.enter_command_mode()? {
            report.outcome = Outcome::NoResponse;
            report.summary =
                "modem did not enter command mode; the serial port was closed and reopened".into();
            if d.saw_plus_ok {
                d.exit_command_mode(&mut report);
            }
            return Ok(());
        }
        report.data_mode = DataMode::Unknown;
        if let Err(reason) = gate() {
            report.outcome = Outcome::Skipped;
            report.summary = format!("not reset: {reason}");
            d.exit_command_mode(&mut report);
            return Ok(());
        }
        d.reboot()?;
        report.rebooted = true;
        report.data_mode = DataMode::Rebooted;
        report.outcome = Outcome::Reset;
        report.summary =
            "modem rebooted with ATZ (settings reloaded from EEPROM) and the serial port reopened"
                .into();
        Ok(())
    })();
    if let Err(abort) = result {
        let what = match abort {
            Abort::Io(e) => format!("serial error: {e}"),
            Abort::Deadline => "reset exceeded its time bound".into(),
            Abort::Cancelled => "reset cancelled".into(),
        };
        report.outcome = Outcome::Failed;
        report.summary = what.clone();
        report.warnings.push(what);
    }
    report.duration_ms = d.io.now().saturating_sub(started).as_millis() as u64;
    report.finished_unix_ms = unix_ms();
    report
}
pub(super) fn run_inner(
    d: &mut Driver<'_>,
    plan: &Plan,
    mode: Mode,
    gate: Gate<'_>,
    allow_save: bool,
    report: &mut Report,
) -> Result<(), Abort> {
    if !d.enter_command_mode()? {
        report.outcome = Outcome::NoResponse;
        report.summary = "modem did not enter command mode; running on its current settings".into();
        if d.saw_plus_ok {
            // It answered +++ but not AT: it may sit in command mode.
            d.exit_command_mode(report);
            report.data_mode = DataMode::Unknown;
            report
                .warnings
                .push("modem answered +++ but not AT; check that it passes data".into());
        }
        return Ok(());
    }
    report.data_mode = DataMode::Unknown;
    let identity = d.command("ATI", d.t.command)?;
    report.identity = identity.lines.first().cloned();
    let snap = read_snapshot(d, plan)?;
    let forwarding = d.command("AT+F?", d.t.command)?;
    report.forwarding = (!forwarding.lines.is_empty()).then(|| forwarding.lines.join(" | "));
    if forwarding_has_entries(&forwarding.lines) {
        report.warnings.push(
            "modem forwarding table has entries: modem-level relaying duplicates traffic beside the software RRLS relay"
                .into(),
        );
    }
    let source = map_source(report.identity.as_deref(), &snap, plan);
    report.map_source = source;
    report.registers = compare(plan, &snap, source);
    for row in &report.registers {
        match (row.status, row.policy) {
            ("differs", Policy::ReportOnly) => report.warnings.push(format!(
                "S{} is {:?}, profile expects {:?}; it must match on every node and is written only for a profile marked as rolled out to all nodes",
                row.number, row.observed, row.expected
            )),
            ("name_mismatch", _) => report.warnings.push(format!(
                "S{} is named {:?}, not as documented; it is not written",
                row.number,
                row.name.as_deref().unwrap_or("")
            )),
            ("unread", Policy::Fix | Policy::ReportOnly) => {
                report.warnings.push(format!("S{} could not be read", row.number))
            }
            _ => {}
        }
    }
    let pending: Vec<(u8, Option<i64>, i64)> = report
        .registers
        .iter()
        .filter(|r| r.policy == Policy::Fix && r.status == "differs")
        .filter_map(|r| Some((r.number, r.observed, r.expected?)))
        .collect();
    let report_only_differs = report.registers.iter().any(|r| {
        r.policy != Policy::Info && matches!(r.status, "differs" | "name_mismatch" | "unread")
    });
    if pending.is_empty() {
        report.outcome = if report_only_differs {
            Outcome::Mismatch
        } else {
            Outcome::Matched
        };
        report.summary = if report_only_differs {
            "settings read; some differ from the profile and need a matched change on every node"
                .into()
        } else {
            "modem settings match the profile; nothing written".into()
        };
        d.exit_command_mode(report);
        return Ok(());
    }
    let blocked = if mode != Mode::Fix {
        Some("verify-only mode".to_string())
    } else if source == MapSource::Unconfirmed {
        Some("the register map could not be confirmed".to_string())
    } else if !allow_save {
        Some("EEPROM write budget for this run is used up".to_string())
    } else {
        gate().err()
    };
    if let Some(reason) = blocked {
        report.outcome = Outcome::Mismatch;
        report.summary = format!("{} setting(s) differ; not written: {reason}", pending.len());
        d.exit_command_mode(report);
        return Ok(());
    }
    for &(number, from, to) in &pending {
        let answer = d.command(&format!("ATS{number}={to}"), d.t.command)?;
        report.writes.push(WriteRow {
            number,
            from,
            to,
            accepted: answer.ok,
        });
        if !answer.ok {
            // Discard every RAM change: ATZ without AT&W reloads EEPROM.
            report.outcome = Outcome::ApplyFailed;
            report.summary = format!("modem refused S{number}={to}; changes discarded");
            d.reboot()?;
            report.rebooted = true;
            report.data_mode = DataMode::Rebooted;
            return Ok(());
        }
    }
    if let Err(reason) = gate() {
        report.outcome = Outcome::Mismatch;
        report.summary = format!("not saved: {reason}; changes discarded");
        d.reboot()?;
        report.rebooted = true;
        report.data_mode = DataMode::Rebooted;
        return Ok(());
    }
    report.save_attempted = true;
    let save = d.command("AT&W", d.t.save)?;
    if !save.ok {
        report.outcome = Outcome::ApplyFailed;
        report.summary = "AT&W was not acknowledged; changes discarded".into();
        d.reboot()?;
        report.rebooted = true;
        report.data_mode = DataMode::Rebooted;
        return Ok(());
    }
    report.eeprom_saved = true;
    d.reboot()?;
    report.rebooted = true;
    report.data_mode = DataMode::Rebooted;
    if !d.enter_command_mode()? {
        report.outcome = Outcome::VerifyFailed;
        report.summary =
            "saved and rebooted, but the modem did not re-enter command mode to verify".into();
        return Ok(());
    }
    report.data_mode = DataMode::Unknown;
    let after = read_snapshot(d, plan)?;
    let rows = compare(plan, &after, source);
    let still: Vec<u8> = pending
        .iter()
        .filter(|(n, _, to)| {
            rows.iter()
                .find(|r| r.number == *n)
                .is_none_or(|r| r.observed != Some(*to))
        })
        .map(|(n, _, _)| *n)
        .collect();
    report.registers = rows;
    let unwritten = report.registers.iter().any(|r| {
        r.policy == Policy::ReportOnly && matches!(r.status, "differs" | "name_mismatch" | "unread")
    });
    if still.is_empty() && unwritten {
        report.outcome = Outcome::Mismatch;
        report.summary = format!(
            "{} local setting(s) written and verified; link-wide differences remain and were not written",
            pending.len()
        );
    } else if still.is_empty() {
        report.outcome = Outcome::Applied;
        report.summary = format!(
            "{} setting(s) written, saved and verified after reboot",
            pending.len()
        );
    } else {
        report.outcome = Outcome::VerifyFailed;
        report.summary = format!(
            "after reboot S{} still differ; not retried",
            still
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(", S")
        );
    }
    d.exit_command_mode(report);
    Ok(())
}
pub(super) fn forwarding_has_entries(lines: &[String]) -> bool {
    // ASYNC 4.03 prints "slot:src->dst" entries separated by commas, e.g.
    // "0:0->0,1:0->0,...| FwdBuff=13320". An entry exists when src or dst != 0.
    let arrow = lines.iter().any(|line| line.contains("->"));
    if arrow {
        return lines.iter().any(|line| {
            line.split(',')
                .filter_map(|entry| {
                    let (_, pair) = entry.split_once(':')?;
                    let (src, dst) = pair.split_once("->")?;
                    let digits = |s: &str| {
                        s.trim()
                            .chars()
                            .take_while(char::is_ascii_digit)
                            .collect::<String>()
                    };
                    Some((
                        digits(src).parse::<u32>().ok()?,
                        digits(dst).parse::<u32>().ok()?,
                    ))
                })
                .any(|(src, dst)| src != 0 || dst != 0)
        });
    }
    // Manual: "AT+Fx=Src,Dst". Any pair other than 0,0 is an entry.
    lines.iter().any(|line| {
        line.split(|c: char| !(c.is_ascii_digit() || c == ','))
            .filter_map(|tok| tok.split_once(','))
            .any(|(a, b)| {
                let (a, b) = (a.parse::<u32>(), b.parse::<u32>());
                matches!((a, b), (Ok(a), Ok(b)) if a != 0 || b != 0)
            })
    })
}
// --- EEPROM budget -----------------------------------------------------------

/// RFDesign does not publish EEPROM endurance. Bound saves per process run.
pub(super) const MAX_SAVES_PER_RUN: u64 = 3;
pub(super) static SAVES: AtomicU64 = AtomicU64::new(0);
pub(super) fn budget_allows_save() -> bool {
    SAVES.load(Ordering::Acquire) < MAX_SAVES_PER_RUN
}
pub(super) fn note_save() {
    SAVES.fetch_add(1, Ordering::AcqRel);
}
// --- Station gate ------------------------------------------------------------

/// `None` until the station state is known: unknown blocks everything.
pub(super) static GATE: Mutex<Option<Option<String>>> = Mutex::new(None);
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
/// The modem may enter command mode only before fill and launch: in
/// Startup, Idle, PreFill or FillTest, with no launch or sequence running.
/// Launch through Landed (and Recovery/Aborted, where the radio carries
/// recovery data) always block.
pub(crate) fn flight_state_block(state: crate::types::FlightState) -> Option<String> {
    use crate::types::FlightState as F;
    (!matches!(state, F::Startup | F::Idle | F::PreFill | F::FillTest))
        .then(|| format!("station is in flight state {state:?}"))
}
pub(crate) fn station_block_reason(state: &crate::state::AppState) -> Option<String> {
    let flight = *state.state.lock().unwrap_or_else(|e| e.into_inner());
    if flight == crate::types::FlightState::Aborted {
        // Aborted at rest may apply the profile: one modem reboot and a few
        // seconds of radio loss beat a link left at S5=10 for good (a GS
        // restarted while Aborted otherwise never checked its modem).
        if let Some(reason) = aborted_rest_block(state) {
            return Some(reason);
        }
    } else if let Some(reason) = flight_state_block(flight) {
        return Some(reason);
    }
    if state.operator_queue.fill_launch_active() {
        return Some("the launch sequence is active".into());
    }
    let running = state
        .sequence_progress
        .lock()
        .map(|service| service.has_active_run())
        .unwrap_or(true);
    running.then(|| "a sequence is running".into())
}
/// Why an Aborted station is not at rest: a Launch command or countdown, a
/// GSE sequence, turbocharge or cold flow, or an ABORT still being processed
/// or delivered.
pub(super) fn aborted_rest_block(state: &crate::state::AppState) -> Option<String> {
    use std::sync::atomic::Ordering;
    if state.launch_sequence_command_pending.load(Ordering::SeqCst) {
        return Some("Aborted: a Launch command is pending".into());
    }
    if state.launch_clock_snapshot().kind == crate::telemetry_db::LaunchClockKind::TMinus {
        return Some("Aborted: the launch countdown is running".into());
    }
    if crate::gse::turbocharge_active_nowait(state) {
        return Some("Aborted: turbocharge is running or its state is busy".into());
    }
    if let Some(reason) = crate::gse::mode_switch_block_reason(state) {
        return Some(format!("Aborted: {reason}"));
    }
    if state.deferred_abort.manual_pending() {
        return Some("Aborted: an operator abort is still being processed".into());
    }
    if let Some(router) = state.topology_router.get() {
        let abort = crate::telemetry_schema::data_type("ABORT");
        match crate::abort_retirement::try_has_pending_reliable_tx_type(router, abort) {
            Ok(false) => {}
            Ok(true) => return Some("Aborted: an abort is still being delivered".into()),
            Err(_) => return Some("Aborted: abort delivery state is busy".into()),
        }
    }
    None
}
// --- Orchestration -----------------------------------------------------------

#[derive(Default)]
pub(super) struct Global {
    pub(super) report: Option<Report>,
    pub(super) startup_done: bool,
    /// The startup check met a closed station gate; it runs once the gate
    /// opens (for example once an Aborted station is at rest).
    pub(super) startup_deferred: bool,
}
pub(super) static GLOBAL: Mutex<Global> = Mutex::new(Global {
    report: None,
    startup_done: false,
    startup_deferred: false,
});
pub(super) static RUNNING: AtomicBool = AtomicBool::new(false);
pub(super) static AV_BAY: std::sync::OnceLock<CommsLinkConfig> = std::sync::OnceLock::new();
/// Records the AV-bay link for the status API and operator checks.
pub(crate) fn remember_av_bay(link: &CommsLinkConfig) {
    let _ = AV_BAY.set(link.clone());
}
/// While set, the AV-bay radio stays closed so a check can own the port.
pub(super) static HOLD: AtomicBool = AtomicBool::new(false);
pub(super) static RELEASES: AtomicU64 = AtomicU64::new(0);
pub(super) fn store(report: Report) {
    if report.needs_attention() {
        log::warn!(
            "RFD modem check ({:?}): {:?}: {}; warnings: {:?}",
            report.trigger,
            report.outcome,
            report.summary,
            report.warnings
        );
    } else {
        log::info!(
            "RFD modem check ({:?}): {:?}: {}",
            report.trigger,
            report.outcome,
            report.summary
        );
    }
    let passed = matches!(
        report.outcome,
        Outcome::Matched | Outcome::Applied | Outcome::Reset
    );
    if !matches!(report.outcome, Outcome::Skipped) {
        let line = if report.mode == Mode::Reset {
            format!(
                "Radio reset {}: {}",
                if passed {
                    "succeeded"
                } else {
                    "needs attention"
                },
                report.summary
            )
        } else {
            format!(
                "Radio modem check {}: {}",
                if passed { "passed" } else { "needs attention" },
                report.summary
            )
        };
        *NOTICE.lock().unwrap_or_else(|e| e.into_inner()) = Some(line);
    }
    GLOBAL.lock().unwrap_or_else(|e| e.into_inner()).report = Some(report);
}
/// One operator notification per finished check (pass or fail), taken by the
/// station loop that owns AppState.
pub(super) static NOTICE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
pub(crate) fn take_notice() -> Option<String> {
    NOTICE.lock().unwrap_or_else(|e| e.into_inner()).take()
}
pub(crate) fn configured_mode() -> Mode {
    if let Some(mode) = std::env::var("GS_RFD_MODEM_CHECK")
        .ok()
        .and_then(|v| Mode::parse(&v))
    {
        return mode;
    }
    default_mode(
        crate::runtime_mode::is_testing(),
        cfg!(feature = "firmware_sim"),
        simulated_modem(),
    )
}
/// Follows the station mode in force. The startup check still runs once per
/// process, with the mode at that moment. HITL runs the real AV-bay radio
/// (the bench deploy), so it applies the profile like normal. A simulator
/// build checks only a simulated modem that answers the command mode, so its
/// readback proves the registers the same way the bench's does.
pub(super) fn default_mode(testing: bool, firmware_sim: bool, simulated_modem: bool) -> Mode {
    if testing || (firmware_sim && !simulated_modem) {
        Mode::Skip
    } else {
        Mode::Fix
    }
}
pub(super) fn raw_radio(link: &CommsLinkConfig) -> Option<&SerialLinkConfig> {
    match link {
        CommsLinkConfig::Serial { serial }
        | CommsLinkConfig::CustomSerial { serial }
        | CommsLinkConfig::RaspberryPiGpioUart { serial }
            if serial.protocol == SerialProtocol::RawUart =>
        {
            Some(serial)
        }
        _ => None,
    }
}
