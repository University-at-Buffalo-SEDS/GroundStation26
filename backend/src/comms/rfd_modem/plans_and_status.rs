//! Plans per profile, simulated modems, deferred startup checks, holds and RF status decoding.

use super::*;

pub(super) fn plan_for(serial: &SerialLinkConfig) -> Option<Plan> {
    let profile = super::super::rfd_profile::active()?;
    Some(plan_for_profile_with_flow(
        profile,
        serial.hardware_flow_control,
    ))
}
#[cfg(test)]
pub(crate) fn plan_for_profile(profile: &super::super::rfd_profile::Profile) -> Plan {
    plan_for_profile_with_flow(profile, false)
}
pub(super) fn plan_for_profile_with_flow(
    profile: &super::super::rfd_profile::Profile,
    hardware_flow_control: bool,
) -> Plan {
    Plan::new(profile.modem_values(hardware_flow_control, rolled_out(profile)))
}
/// The embedded default profile is the deployed configuration of all three
/// modems (GS, RRLS and the RF board's default build apply it automatically),
/// so its link-wide registers are written with no flag. An opt-in profile is
/// marked rolled out only by `GS_RFD_PROFILE_ROLLED_OUT` naming it exactly.
pub(super) fn rolled_out(profile: &super::super::rfd_profile::Profile) -> bool {
    profile.is_embedded_default()
        || std::env::var("GS_RFD_PROFILE_ROLLED_OUT").is_ok_and(|v| v.trim() == profile.name())
}
/// The simulator models the RFD900x command mode on this station's radio
/// (FirmwareSimulator FIRMWARE_SIM_RFD_MODEM for the station's index) and
/// says so with GS_SIMULATED_RFD_MODEM=1. AT commands then reach that model.
pub(super) fn simulated_modem() -> bool {
    std::env::var("GS_SIMULATED_RFD_MODEM").as_deref() == Ok("1")
}
/// A simulated serial link with no modem model: AT commands would go on the
/// air as data, so the check never runs there.
pub(super) fn simulated_link() -> bool {
    std::env::var("GS_SIMULATED_SERIAL_PTY").as_deref() == Ok("1") && !simulated_modem()
}
/// Called by the AV-bay opener before the radio port is opened for data.
/// Runs the startup check once per process; later opens do nothing.
pub(crate) fn before_av_bay_open(link: &CommsLinkConfig) {
    let Some(serial) = raw_radio(link) else {
        return;
    };
    {
        let mut global = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        if global.startup_done {
            return;
        }
        global.startup_done = true;
    }
    // RUNTIME-MODE-BOOT: the startup check runs once, under the boot mode. A
    // later switch into normal or test fire does not rerun it; the manual
    // check stays available.
    let mode = configured_mode();
    let report = match plan_for(serial) {
        None => Report::skipped(Trigger::Startup, mode, "no RFD profile is selected"),
        Some(_) if mode == Mode::Skip => Report::skipped(
            Trigger::Startup,
            mode,
            "modem check off: skipped by default in testing mode and in simulator builds without a simulated modem (set GS_RFD_MODEM_CHECK=verify or fix to run it)",
        ),
        Some(_) if simulated_link() => {
            Report::skipped(Trigger::Startup, mode, "simulated serial link")
        }
        Some(_) if gate().is_err() => {
            GLOBAL
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .startup_deferred = true;
            Report::skipped(
                Trigger::Startup,
                mode,
                format!(
                    "not checked yet: {}; it runs once the station allows it",
                    gate().err().unwrap_or_default()
                ),
            )
        }
        Some(plan) => run_on_port(serial, &plan, Trigger::Startup, mode),
    };
    store(report);
}
/// Called with every station gate refresh: runs a startup check that met a
/// closed gate, once, as soon as the gate opens.
pub(crate) fn run_deferred_startup_check() {
    if gate().is_err() {
        return;
    }
    {
        let mut global = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        if !global.startup_deferred {
            return;
        }
        global.startup_deferred = false;
    }
    if let Err(reason) = request_check(configured_mode(), Trigger::Startup) {
        log::warn!("deferred RFD modem check not started: {reason}");
    }
}
pub(super) fn run_on_port(
    serial: &SerialLinkConfig,
    plan: &Plan,
    trigger: Trigger,
    mode: Mode,
) -> Report {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return Report::skipped(trigger, mode, "another modem check is running");
    }
    let report = match open_port(serial) {
        Ok(mut io) if mode == Mode::Reset => run_reset(&mut io, TIMING, &gate),
        Ok(mut io) => {
            let report = run(
                &mut io,
                plan,
                trigger,
                mode,
                TIMING,
                &gate,
                budget_allows_save(),
            );
            if report.save_attempted {
                note_save();
            }
            report
        }
        Err(error) => Report::failed(
            trigger,
            mode,
            format!(
                "could not open {} for the modem check: {error}",
                serial.port
            ),
        ),
    };
    RUNNING.store(false, Ordering::Release);
    report
}
pub(super) fn open_port(serial: &SerialLinkConfig) -> io::Result<SerialModemIo> {
    // A just-released data handle may close a moment later.
    let mut last = None;
    for _ in 0..10 {
        match SerialModemIo::open(serial) {
            Ok(io) => return Ok(io),
            Err(error) => last = Some(error),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(last.unwrap_or_else(|| io::Error::other("serial open failed")))
}
/// For the AV-bay `RecoveryRadio`: true while a check owns the port.
pub(crate) fn hold_requested() -> bool {
    HOLD.load(Ordering::Acquire)
}
pub(crate) fn acknowledge_release() {
    RELEASES.fetch_add(1, Ordering::AcqRel);
}
#[cfg(test)]
pub(crate) fn test_set_hold(on: bool) {
    HOLD.store(on, Ordering::Release);
}
#[cfg(test)]
pub(crate) fn test_releases() -> u64 {
    RELEASES.load(Ordering::Acquire)
}
/// Operator request. Refused in a flight state, during a launch or a
/// sequence, while another check runs, or without an RFD radio.
/// `Mode::Reset` reboots the modem ("Reset radio") and needs no profile.
pub(crate) fn request_operator_check(mode: Mode) -> Result<(), String> {
    request_check(mode, Trigger::Operator)
}
pub(super) fn request_check(mode: Mode, trigger: Trigger) -> Result<(), String> {
    let link = AV_BAY
        .get()
        .ok_or_else(|| "the AV-bay link is not configured".to_string())?;
    let serial = raw_radio(link)
        .ok_or_else(|| "the AV-bay link is not a raw-UART RFD radio".to_string())?
        .clone();
    let plan = match plan_for(&serial) {
        Some(plan) => plan,
        None if mode == Mode::Reset => Plan { regs: Vec::new() },
        None => return Err("no RFD profile is selected".to_string()),
    };
    if mode == Mode::Skip {
        return Err("choose verify, fix or reset".into());
    }
    if simulated_link() {
        return Err("the AV-bay link is simulated".into());
    }
    gate()?;
    if RUNNING.load(Ordering::Acquire) || HOLD.swap(true, Ordering::AcqRel) {
        return Err("a modem check is already running".into());
    }
    let releases = RELEASES.load(Ordering::Acquire);
    std::thread::Builder::new()
        .name("rfd-modem-check".into())
        .spawn(move || {
            // Wait for the radio worker to drop its handles.
            let until = Instant::now() + Duration::from_secs(3);
            while RELEASES.load(Ordering::Acquire) == releases && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            let report = if RELEASES.load(Ordering::Acquire) == releases {
                Report::failed(
                    trigger,
                    mode,
                    "the radio link did not release the port; not checked",
                )
            } else {
                run_on_port(&serial, &plan, trigger, mode)
            };
            store(report);
            HOLD.store(false, Ordering::Release);
        })
        .map_err(|e| {
            HOLD.store(false, Ordering::Release);
            format!("could not start the modem check: {e}")
        })?;
    Ok(())
}
// --- RF board modem check (BOARD_HEALTH words 13, 15, 22) --------------------

/// The RF board's own startup modem check, reported in its BOARD_HEALTH
/// (RFBoard26 `rfd_status_words`). Older RF firmware leaves these words zero.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct RfModemStatus {
    pub outcome: Outcome,
    pub map_source: MapSource,
    pub mode: Mode,
    pub rolled_out_all_nodes: bool,
    pub eeprom_saved: bool,
    pub rebooted: bool,
    pub resumed_with_ato: bool,
    pub forwarding_entries: bool,
    pub skipped_by_flight_gate: bool,
    /// Not yet run this boot, or running (the RF radio is held). Current RF
    /// firmware checks only at boot, before it joins the network.
    pub pending: bool,
    /// Not checked this boot because this firmware image verified the
    /// profile on an earlier boot (no register readback this boot).
    pub verified_on_earlier_boot: bool,
    pub needs_attention: bool,
    pub air_speed: Option<u16>,
    pub max_data: Option<u16>,
    pub max_retries: Option<u16>,
    pub global_retries: Option<u16>,
    pub serial_break_ms: Option<u16>,
    pub dest_id: Option<u16>,
    pub rtscts: Option<u16>,
    pub summary: String,
    pub received_unix_ms: u64,
}
pub(super) const RF_FLAG_SAVED: u32 = 0x01;
pub(super) const RF_FLAG_REBOOTED: u32 = 0x02;
pub(super) const RF_FLAG_RESUMED: u32 = 0x04;
pub(super) const RF_FLAG_FORWARDING: u32 = 0x08;
pub(super) const RF_FLAG_GATE: u32 = 0x10;
pub(super) const RF_FLAG_PENDING: u32 = 0x20;
pub(super) const RF_FLAG_ATTENTION: u32 = 0x40;
/// The check did not run this boot: a flash marker says this RF firmware
/// image already matched, or applied and verified, this modem profile on an
/// earlier boot. The radio was never held and the register fields are unread.
pub(super) const RF_FLAG_VERIFIED: u32 = 0x80;
/// Decodes the RF block. BOARD_HEALTH flags 4, 32 and 64 own these words on
/// other boards, so the block exists only when they are clear.
pub(crate) fn decode_rf_status(words: &[u32]) -> Option<RfModemStatus> {
    if words.len() != 24 || words[1] & (4 | 32 | 64) != 0 || words[13] & 0xF != 1 {
        return None;
    }
    let (a, b, c) = (words[13], words[15], words[22]);
    let outcome = match (a >> 4) & 0xF {
        0 => Outcome::Skipped,
        1 => Outcome::Matched,
        2 => Outcome::Applied,
        3 => Outcome::Mismatch,
        4 => Outcome::ApplyFailed,
        5 => Outcome::VerifyFailed,
        6 => Outcome::NoResponse,
        7 => Outcome::Failed,
        _ => return None,
    };
    let map_source = match (a >> 8) & 3 {
        0 => MapSource::Ati5Names,
        1 => MapSource::Fingerprint,
        _ => MapSource::Unconfirmed,
    };
    let mode = match (a >> 10) & 3 {
        0 => Mode::Skip,
        1 => Mode::Verify,
        _ => Mode::Fix,
    };
    let flags = (a >> 16) & 0xFF;
    let u16f = |v: u32| (v & 0xFFFF != 0xFFFF).then_some((v & 0xFFFF) as u16);
    let u8f = |v: u32| (v & 0xFF != 0xFF).then_some((v & 0xFF) as u16);
    let rtscts = match (a >> 13) & 3 {
        3 => None,
        v => Some(v as u16),
    };
    let pending = flags & RF_FLAG_PENDING != 0;
    let gate = flags & RF_FLAG_GATE != 0;
    let saved = flags & RF_FLAG_SAVED != 0;
    // A verified boot that hears no radio frame within 60 s erases its
    // marker and turns pending on the same boot; pending wins.
    let verified =
        !pending && !gate && flags & RF_FLAG_VERIFIED != 0 && outcome == Outcome::Skipped;
    let summary = if pending {
        "RF modem check pending: RF checks its modem at boot, before it joins the network (older RF firmware waits for Startup or Idle)".to_string()
    } else {
        match outcome {
            Outcome::Skipped if verified => {
                "RF modem not checked this boot: this firmware image already verified the profile on an earlier boot".into()
            }
            Outcome::Skipped if gate => {
                "RF modem not checked this boot: RF's flight state was past Idle (nothing reached the modem)".into()
            }
            Outcome::Skipped if mode == Mode::Skip => "RF modem check off in this RF build".into(),
            Outcome::Skipped => "RF modem not checked".into(),
            Outcome::Matched => "RF modem settings match the profile; nothing written".into(),
            Outcome::Applied => "RF modem settings written, saved and verified after reboot".into(),
            Outcome::Mismatch if gate => {
                "RF modem settings differ; the check was stopped by a flight-state change before saving and any unsaved write was discarded".into()
            }
            Outcome::Mismatch => "RF modem settings differ from the profile and were left in place (verify-only, link-wide or unconfirmed register map)".into(),
            Outcome::ApplyFailed => "RF modem refused a setting or the save; changes discarded".into(),
            Outcome::VerifyFailed if gate && saved => {
                "RF modem check stopped by a flight-state change after saving; not verified".into()
            }
            Outcome::VerifyFailed => "RF modem settings did not verify after the save; not retried".into(),
            Outcome::NoResponse => "RF modem did not enter command mode; RF runs on its current settings".into(),
            Outcome::Failed => "RF modem check failed (serial error or its time bound)".into(),
            Outcome::Reset => "RF modem reset".into(),
        }
    };
    Some(RfModemStatus {
        outcome,
        map_source,
        mode,
        rolled_out_all_nodes: (a >> 12) & 1 != 0,
        eeprom_saved: flags & RF_FLAG_SAVED != 0,
        rebooted: flags & RF_FLAG_REBOOTED != 0,
        resumed_with_ato: flags & RF_FLAG_RESUMED != 0,
        forwarding_entries: flags & RF_FLAG_FORWARDING != 0,
        skipped_by_flight_gate: gate,
        pending,
        verified_on_earlier_boot: verified,
        needs_attention: flags & RF_FLAG_ATTENTION != 0
            || !matches!(
                outcome,
                Outcome::Matched | Outcome::Applied | Outcome::Skipped
            ),
        air_speed: u8f(c >> 16),
        max_data: u16f(b),
        max_retries: u8f(c >> 24),
        global_retries: u8f(a >> 24),
        serial_break_ms: u16f(b >> 16),
        dest_id: u16f(c),
        rtscts,
        summary,
        received_unix_ms: 0,
    })
}
/// GLOBAL_RETRIES (S5) the modems on this link actually use, as far as
/// this station knows: the larger of the RF board's reported readback (RF
/// BOARD_HEALTH, at most 2 minutes old) and this station's own last check.
/// Every broadcast packet holds the air for 1 + S5 copies, so pacing for the
/// profile's S5=1 while the modems still use 10 overruns them about 5.5x.
pub(crate) fn link_global_retries() -> Option<u16> {
    let rf = RF_BOARD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|seen| {
            (unix_ms().saturating_sub(seen.status.received_unix_ms) <= 120_000)
                .then_some(seen.status.global_retries)
                .flatten()
        });
    let own = GLOBAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .report
        .as_ref()
        .and_then(|report| {
            let written = report
                .writes
                .iter()
                .find(|w| w.number == 5)
                .filter(|_| report.outcome == Outcome::Applied)
                .map(|w| w.to);
            written
                .or_else(|| {
                    report
                        .registers
                        .iter()
                        .find(|r| r.number == 5)
                        .and_then(|r| r.observed)
                })
                .and_then(|v| u16::try_from(v).ok())
        });
    rf.into_iter().chain(own).max()
}
/// GLOBAL_RETRIES assumed until a readback proves the modems' value: the
/// deployed modems read S5=10 on 10-28, and a station that cannot check
/// (startup gate closed, simulated link) or an RF board that does not report
/// must not pace for S5=1 on a link that still sends eleven copies.
pub(crate) const UNPROVEN_GLOBAL_RETRIES: u16 = 10;
/// What this station paces for: the proven value, or the deployed one.
pub(crate) fn pacing_global_retries() -> u16 {
    link_global_retries().unwrap_or(UNPROVEN_GLOBAL_RETRIES)
}
/// The host share (percent of `usable_air_bps`) that keeps this host under
/// what the air carries with `global_retries` copies, or None when the
/// profile's pacing already fits. 94% of the modem rate leaves room for the
/// modem's own framing.
pub(crate) fn link_share_cap_percent(
    modem_air_bps: u64,
    usable_air_bps: u64,
    global_retries: u16,
) -> Option<u8> {
    let carried = modem_air_bps * 94 / 100 / (1 + u64::from(global_retries));
    (carried < usable_air_bps).then(|| (carried * 100 / usable_air_bps.max(1)).clamp(1, 100) as u8)
}
pub(super) struct RfSeen {
    pub(super) status: RfModemStatus,
    pub(super) uptime_ticks: u64,
    pub(super) notified: bool,
}
pub(super) static RF_BOARD: Mutex<Option<RfSeen>> = Mutex::new(None);
/// Records the RF block from an RF BOARD_HEALTH report. Returns one operator
/// notice per finished RF check (pass or needs attention), as for GS checks:
/// again after an RF reboot, or when the result changes.
pub(crate) fn observe_rf_board_health(words: &[u32]) -> Option<String> {
    let mut status = decode_rf_status(words)?;
    status.received_unix_ms = unix_ms();
    let uptime = u64::from(words[2]) | (u64::from(words[3]) << 32);
    let mut seen = RF_BOARD.lock().unwrap_or_else(|e| e.into_inner());
    let same_run = seen.as_ref().is_some_and(|s| {
        uptime >= s.uptime_ticks && {
            let mut a = s.status.clone();
            a.received_unix_ms = status.received_unix_ms;
            a == status
        }
    });
    let notified = same_run && seen.as_ref().is_some_and(|s| s.notified);
    let notify = !notified && !status.pending && status.outcome != Outcome::Skipped;
    let notice = notify.then(|| {
        let passed = matches!(status.outcome, Outcome::Matched | Outcome::Applied)
            && !status.needs_attention;
        format!(
            "RF radio modem check {}: {}",
            if passed { "passed" } else { "needs attention" },
            status.summary
        )
    });
    *seen = Some(RfSeen {
        status,
        uptime_ticks: uptime,
        notified: notified || notify,
    });
    notice
}
pub(super) fn rf_board_status() -> Option<RfModemStatus> {
    RF_BOARD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.status.clone())
}
#[derive(Serialize)]
pub(crate) struct Status {
    pub available: bool,
    pub profile_name: Option<String>,
    /// The selected profile is not the embedded deployed-settings profile.
    pub opt_in_profile: bool,
    pub rolled_out_all_nodes: bool,
    pub configured_mode: Mode,
    pub running: bool,
    pub reconfiguration_allowed: bool,
    pub blocked_reason: Option<String>,
    pub needs_attention: bool,
    pub report: Option<Report>,
    /// The RF board's own check, once its BOARD_HEALTH carries it.
    pub rf_board: Option<RfModemStatus>,
    /// Raw-UART radio receive quality (good and CRC-rejected frames).
    pub receive_quality: super::super::link_quality::Snapshot,
}
pub(crate) fn status() -> Status {
    let report = GLOBAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .report
        .clone();
    let gate = gate();
    let profile = super::super::rfd_profile::active();
    Status {
        profile_name: profile.map(|p| p.name().to_string()),
        opt_in_profile: profile.is_some_and(|p| !p.is_embedded_default()),
        rolled_out_all_nodes: profile.is_some_and(rolled_out),
        available: AV_BAY
            .get()
            .and_then(raw_radio)
            .and_then(plan_for)
            .is_some(),
        configured_mode: configured_mode(),
        running: RUNNING.load(Ordering::Acquire) || HOLD.load(Ordering::Acquire),
        reconfiguration_allowed: gate.is_ok(),
        blocked_reason: gate.err(),
        needs_attention: report.as_ref().is_some_and(Report::needs_attention),
        report,
        rf_board: rf_board_status(),
        receive_quality: super::super::link_quality::snapshot(),
    }
}
// --- Real serial port ----------------------------------------------------------

pub(crate) struct SerialModemIo {
    #[cfg(target_os = "linux")]
    pub(super) port: serialport::TTYPort,
    #[cfg(not(target_os = "linux"))]
    pub(super) port: Box<dyn serialport::SerialPort>,
    pub(super) epoch: Instant,
}
impl SerialModemIo {
    pub(super) fn open(serial: &SerialLinkConfig) -> io::Result<Self> {
        let builder = serialport::new(&serial.port, serial.baud_rate as u32)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(if serial.hardware_flow_control {
                serialport::FlowControl::Hardware
            } else {
                serialport::FlowControl::None
            })
            .timeout(Duration::from_millis(20));
        #[cfg(target_os = "linux")]
        let port = builder.open_native().map_err(io::Error::other)?;
        #[cfg(not(target_os = "linux"))]
        let port = builder.open().map_err(io::Error::other)?;
        Ok(Self {
            port,
            epoch: Instant::now(),
        })
    }
}
impl ModemIo for SerialModemIo {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        use std::io::Write;
        let n = self.port.write(bytes)?;
        self.port.flush()?;
        Ok(n)
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::io::Read;
        match self.port.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(0),
            other => other,
        }
    }
    fn now(&self) -> Duration {
        self.epoch.elapsed()
    }
    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}
