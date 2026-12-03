//! Station mode switch.
//!
//! One backend binary holds every mode (normal, HITL, test fire, testing; see
//! `runtime_mode`). An authorised operator on an idle station selects a mode
//! and Simulation flag:
//!
//! - Same Simulation flag: the switch happens inside this process. Confirm
//!   saves the selection durably (the next start uses it), then
//!   `runtime_mode::switch_to` re-checks that the station is idle while every
//!   mode-dependent admission is held off, publishes the new mode with a new
//!   epoch, resets the mode-dependent state ([`apply_switch`]) and announces it
//!   on the websocket (`StationModeChanged`, then a fresh `ActionPolicy`).
//!   Requests admitted under the old mode carry the old epoch and are refused.
//! - Simulation changes: Simulation is a start-up property, so the backend
//!   shuts down through the normal SIGTERM path and exits with
//!   [`RESTART_EXIT_CODE`]; the supervisor (`station_modes.py`, used by
//!   `run_groundstation.py --switchable-modes` and the systemd units) restarts
//!   it into the saved selection.
//!
//! An RRLS switches only itself; the primary's mode is never changed from here.
//!
//! HTTP contract (UI `station_mode_contract.rs`, wire V2):
//! `GET /api/station-modes`, `POST /api/station-modes/prepare`,
//! `POST /api/station-modes/confirm`. Options use `transition_kind: "restart"`
//! (server-fenced: the backend checks and fences the switch itself) and carry
//! `in_process: true` when no restart is needed. `epoch_fencing_supported`
//! stays false: the client never needs the per-request epoch protocol.
use crate::{
    auth::{AuthPrincipal, Permission, StreamRole},
    state::AppState,
    station_mode::{Mode, local_mode},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

mod routes;
mod runtime;
pub(crate) use routes::*;
pub(crate) use runtime::*;

/// Exit status meaning "restart me into the saved selection".
pub const RESTART_EXIT_CODE: i32 = 75;
pub(crate) const SELECTION_FILE: &str = "selection.json";
const INSTANCE_FILE: &str = "instance-id";
const TICKET_TTL: Duration = Duration::from_millis(15_000);
/// How long a client may present a mode reading as current. A Pi under load
/// can take most of a 2 s poll to answer; 5 s lapsed between polls.
const VALID_FOR_MS: u64 = 10_000;
/// Gives the Confirm receipt time to reach the client before shutdown starts.
const RESTART_DELAY: Duration = Duration::from_millis(600);
/// Gives the Confirm receipt time to reach the client before the mode changes.
const SWITCH_DELAY: Duration = Duration::from_millis(200);
const ALL_MODES: [Mode; 5] = [
    Mode::Normal,
    Mode::Hitl,
    Mode::TestFire,
    Mode::Testing,
    Mode::IntegratedGroundTest,
];
/// Operators other than administrators need this command name allowed.
pub(crate) const COMMAND_NAME: &str = "StationMode";

pub(crate) fn mode_id(mode: Mode) -> &'static str {
    match mode {
        Mode::Normal => "normal",
        Mode::Hitl => "hitl",
        Mode::TestFire => "test_fire",
        Mode::Testing => "testing",
        Mode::IntegratedGroundTest => "integrated_ground_test",
    }
}
fn parse_mode(id: &str) -> Option<Mode> {
    ALL_MODES.into_iter().find(|mode| mode_id(*mode) == id)
}
fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Normal => "Normal",
        Mode::Hitl => "HITL",
        Mode::TestFire => "Test fire",
        Mode::Testing => "Testing",
        Mode::IntegratedGroundTest => "Integrated ground test",
    }
}

/// One selectable mode plus its simulation flag, or its firmware simulation (the real board firmware built for
/// this machine, `firmware_sim_mode`). Both are start-up properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub mode: Mode,
    pub simulation: bool,
    pub firmware: bool,
}
/// Firmware simulation is a sim backend for every mode: the selected mode's own logic runs against it.
const FIRMWARE_SIM_MODES: [Mode; 5] = ALL_MODES;
impl Target {
    pub(crate) fn id(self) -> String {
        if self.firmware {
            format!("{}-firmware-sim", mode_id(self.mode))
        } else if self.simulation {
            format!("{}-simulation", mode_id(self.mode))
        } else {
            mode_id(self.mode).to_owned()
        }
    }
    fn parse(id: &str) -> Option<Self> {
        if let Some(mode) = id.strip_suffix("-firmware-sim") {
            return Some(Self {
                mode: parse_mode(mode)?,
                simulation: false,
                firmware: true,
            });
        }
        let (mode, simulation) = match id.strip_suffix("-simulation") {
            Some(mode) => (mode, true),
            None => (id, false),
        };
        Some(Self {
            mode: parse_mode(mode)?,
            simulation,
            firmware: false,
        })
    }
    fn label(self, rrls: bool) -> String {
        let mode = mode_label(self.mode);
        if self.firmware {
            return format!(
                "{mode} · SIMULATED FIRMWARE (every board's real firmware, native SITL)"
            );
        }
        match (rrls, self.mode, self.simulation) {
            (true, _, false) => format!("RRLS {mode} · paired primary over radio"),
            (true, _, true) => format!("RRLS {mode} · SIMULATED paired primary"),
            (false, Mode::Testing, true) => "Testing · internal flight simulation".into(),
            (false, Mode::Testing, false) => "Testing · hardware links".into(),
            (false, _, _) => format!("{mode} · live outputs"),
        }
    }
    fn output_domain(self, rrls: bool) -> String {
        if self.firmware {
            return "Real board firmware compiled for this machine (FirmwareSimulator native SITL) with a simulated fill plant and flight; no physical links or outputs, isolated configuration and recordings".into();
        }
        match (rrls, self.simulation) {
            (true, false) => {
                "Radio link to the paired primary; live operations stay read-only on the RRLS"
                    .into()
            }
            (true, true) => {
                "Simulated paired primary on a local pseudo-terminal; no radio output".into()
            }
            (false, true) => {
                "Simulated rocket telemetry and actions from testing mode's internal flight model"
                    .into()
            }
            (false, false) => format!(
                "Physical station links and outputs as defined by {} mode",
                mode_label(self.mode)
            ),
        }
    }
}
/// The primary's simulation is testing mode's internal flight model
/// (GS_SIM_MODE, fixed at start). An RRLS can simulate its paired primary in
/// any mode.
pub(crate) fn simulation_supported(mode: Mode, rrls: bool) -> bool {
    rrls || mode == Mode::Testing
}

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub rrls: bool,
    pub supervised: bool,
    pub flight_sim: bool,
    pub dir: PathBuf,
    /// The Simulation flag this process started with. It never changes in
    /// process; the mode itself is `runtime_mode::current()`.
    pub simulation: bool,
    /// This process runs against simulated board firmware (fixed at start).
    pub firmware: bool,
    /// Why firmware simulation cannot be offered here (None: it can).
    pub firmware_unavailable: Option<String>,
    /// Testing mode's internal flight model is running (fixed at start).
    /// Several checks trust it alone, so leaving testing restarts.
    pub flight_model: bool,
    pub restart_delay: Duration,
    pub switch_delay: Duration,
    /// Station resets that touch files and the boards (GSE qualification
    /// restore, load-cell calibration reload and its DAQ publication). Route
    /// tests turn them off and keep the in-memory resets.
    pub station_resets: bool,
    /// DummyComms stand-ins alive now (`comms::dummy_links`).
    pub stand_in_links: fn() -> usize,
    /// Real boards talking to this station (refuses entering firmware simulation).
    pub hardware_connected: fn(&AppState) -> Option<String>,
}
impl Config {
    fn from_env() -> Self {
        let rrls = crate::rrls::is_rrls();
        let supervised = std::env::var("GS_STATION_MODE_SUPERVISOR").as_deref() == Ok("1");
        Self {
            rrls,
            supervised,
            flight_sim: crate::flight_sim_runtime::enabled(),
            dir: std::env::var_os("GS_STATION_MODE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("data").join("station-mode")),
            // sim_mode_enabled is true only in a process that started in
            // testing mode with the internal flight model.
            simulation: if rrls {
                crate::rrls_sim_primary::enabled()
            } else {
                crate::flight_sim::sim_mode_enabled()
            },
            flight_model: crate::flight_sim::sim_mode_enabled(),
            firmware: crate::firmware_sim_mode::enabled(),
            firmware_unavailable: crate::firmware_sim_mode::unavailable_reason(rrls),
            restart_delay: RESTART_DELAY,
            switch_delay: SWITCH_DELAY,
            station_resets: true,
            stand_in_links: crate::comms::dummy_links,
            hardware_connected: crate::firmware_sim_mode::hardware_connected,
        }
    }
    fn role(&self) -> &'static str {
        if self.rrls { "rrls" } else { "primary" }
    }
    fn current(&self) -> Target {
        Target {
            mode: local_mode(),
            simulation: self.simulation,
            firmware: self.firmware,
        }
    }
    fn targets(&self) -> Vec<Target> {
        let mut targets: Vec<Target> = ALL_MODES
            .into_iter()
            .flat_map(|mode| {
                [false, true]
                    .into_iter()
                    .filter(move |simulation| !simulation || simulation_supported(mode, self.rrls))
                    .map(move |simulation| Target {
                        mode,
                        simulation,
                        firmware: false,
                    })
            })
            .collect();
        if !self.rrls {
            targets.extend(FIRMWARE_SIM_MODES.into_iter().map(|mode| Target {
                mode,
                simulation: false,
                firmware: true,
            }));
        }
        targets
    }
    /// The switch keeps the Simulation and firmware simulation flags, so it happens in this process.
    fn in_process(&self, target: Target) -> bool {
        target.simulation == self.simulation
            && target.firmware == self.firmware
            && (!self.flight_model || target.mode == Mode::Testing)
    }
    /// Why no switch at all is possible here.
    fn change_supported(&self) -> Result<(), String> {
        if self.flight_sim {
            return Err(
                "This is an isolated FlightSim session; it cannot change station mode.".into(),
            );
        }
        Ok(())
    }
    /// Why this particular target cannot be selected, apart from busy checks.
    fn target_supported(&self, target: Target) -> Result<(), String> {
        self.change_supported()?;
        if target.firmware && !self.firmware {
            if let Some(reason) = &self.firmware_unavailable {
                return Err(reason.clone());
            }
        }
        if !self.in_process(target) && !self.supervised {
            return Err("Changing Simulation restarts the backend, and this backend was started directly, not by the station mode supervisor. Start it with run_groundstation.py --switchable-modes or the station-mode systemd unit.".into());
        }
        if self.in_process(target)
            && matches!(target.mode, Mode::Normal | Mode::IntegratedGroundTest)
            && !self.rrls
            && !self.firmware
        {
            normal_links_present(target.mode, (self.stand_in_links)())?;
        }
        Ok(())
    }
}

/// Normal and integrated ground test refuse to start without their configured
/// links (they never use stand-ins), so they are never entered while a link is
/// a DummyComms stand-in.
fn normal_links_present(mode: Mode, stand_ins: usize) -> Result<(), String> {
    if stand_ins == 0 {
        Ok(())
    } else {
        Err(format!(
            "{} mode needs every configured link, but {stand_ins} link(s) failed to open at start and use a stand-in. Fix the link and restart the station.",
            mode_label(mode)
        ))
    }
}

fn calibration_file_changes(from: Mode, to: Mode) -> bool {
    crate::loadcell::calibration_filename_for(from) != crate::loadcell::calibration_filename_for(to)
}

/// Bumped by every in-process switch so connected UIs refetch /api/layout.
static LAYOUT_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) fn layout_revision() -> u64 {
    LAYOUT_REVISION.load(Ordering::Acquire)
}
/// The websocket announcement of the last in-process switch.
#[cfg(not(test))]
static LAST_CHANGE: Mutex<Option<Value>> = Mutex::new(None);
#[cfg(test)]
thread_local! {
    // Tests switch on their own threads (see runtime_mode::test_support).
    static LAST_CHANGE: std::cell::RefCell<Option<Value>> = const { std::cell::RefCell::new(None) };
}
/// `{"mode","label","policy_epoch","layout_revision"}` of the last switch.
pub(crate) fn last_change() -> Option<Value> {
    #[cfg(not(test))]
    return LAST_CHANGE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    #[cfg(test)]
    return LAST_CHANGE.with(|change| change.borrow().clone());
}
fn set_last_change(change: Value) {
    #[cfg(not(test))]
    {
        *LAST_CHANGE.lock().unwrap_or_else(|e| e.into_inner()) = Some(change);
    }
    #[cfg(test)]
    LAST_CHANGE.with(|slot| *slot.borrow_mut() = Some(change));
}

/// Durable record read by the supervisor at start.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Selection {
    pub version: u8,
    pub role: String,
    pub mode: String,
    pub simulation: bool,
    /// Firmware simulation (absent in selections saved before it existed).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub firmware_sim: bool,
    pub target_id: String,
    pub transition_id: String,
    pub requested_by: String,
    pub requested_at_ms: u64,
}
fn write_durable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = path.with_extension("pending");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}
fn read_selection(dir: &Path) -> Option<Selection> {
    let bytes = std::fs::read(dir.join(SELECTION_FILE)).ok()?;
    serde_json::from_slice::<Selection>(&bytes)
        .ok()
        .filter(|s| s.version == 1)
}
/// Directory holding `selection.json`.
#[cfg(not(test))]
pub(crate) fn selection_dir() -> PathBuf {
    std::env::var_os("GS_STATION_MODE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data").join("station-mode"))
}
/// Mode saved by the last confirmed switch for this station's role.
#[cfg(not(test))]
pub(crate) fn saved_mode() -> Option<Mode> {
    let role = if crate::rrls::is_rrls() {
        "rrls"
    } else {
        "primary"
    };
    read_selection(&selection_dir())
        .filter(|selection| selection.role == role)
        .and_then(|selection| parse_mode(&selection.mode))
}
fn instance_id(dir: &Path) -> String {
    let path = dir.join(INSTANCE_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let text = text.trim();
        if (8..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return text.to_owned();
        }
    }
    let fresh = format!("{:032x}", rand::random::<u128>());
    if let Err(error) = write_durable(&path, fresh.as_bytes()) {
        log::warn!("Station mode instance id is not persistent: {error}");
    }
    fresh
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Transition {
    id: String,
    target_id: String,
    state: &'static str,
    phase: String,
    error: Option<String>,
}
impl Transition {
    fn json(&self) -> Value {
        json!({"id":self.id,"target_id":self.target_id,"state":self.state,"phase":self.phase,"error":self.error})
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    backend_instance: String,
    principal_context: String,
    authority_id: String,
    revision: String,
    policy_epoch: String,
    current_id: String,
    target_id: String,
}

/// Administrator, or a commanding operator explicitly allowed StationMode
/// (an empty command list allows every command, as elsewhere).
pub(crate) fn can_change(principal: &AuthPrincipal) -> bool {
    !principal.anonymous
        && principal.username.is_some()
        && (principal.roles.contains(&StreamRole::Admin)
            || principal.allows_command_name(COMMAND_NAME))
}

/// Why a mode change is refused right now, if anything. Only a launch in
/// progress (a pending Launch command or the T-minus countdown) and output
/// work the switch would orphan (a running GSE sequence, turbocharge or cold
/// flow) hold it. Flight state, board state, abort state and the manual-control
/// latch never do, and the switch reopens once the launch is past T-0.
/// The `GET /api/station-modes` body for `principal` (also pushed over `/ws`).
pub(crate) fn status_for(state: &AppState, principal: &AuthPrincipal) -> serde_json::Value {
    let switch = runtime::global();
    let busy = station_busy(state, switch.config.rrls);
    switch.snapshot(principal, busy)
}
pub(crate) fn station_busy(state: &AppState, _rrls: bool) -> Option<String> {
    if state.shutdown_requested.load(Ordering::SeqCst) {
        return Some("the backend is already shutting down".into());
    }
    // An admitted or sent Launch, checked before the clock: the countdown
    // starts before the sent Launch stops holding (launch_mode_gate).
    if let Some(reason) = state.launch_mode_gate.launch_hold() {
        return Some(reason.into());
    }
    // A Launch still waiting for its countdown. A countdown started from the
    // flight state leaves the flag set; past T-0 it no longer holds the switch.
    let pending = state.launch_sequence_command_pending.load(Ordering::SeqCst);
    match state.launch_clock_snapshot().kind {
        crate::telemetry_db::LaunchClockKind::TMinus => {
            return Some("the launch countdown is running".into());
        }
        crate::telemetry_db::LaunchClockKind::Idle if pending => {
            return Some(crate::launch_mode_gate::LAUNCH_PENDING.into());
        }
        _ => {}
    }
    // A GSE lock held by other work for a moment is waited out; one that
    // stays held is reported as such, never as turbocharge.
    match crate::gse::turbocharge_active_retrying(state) {
        Ok(true) => return Some("turbocharge is running".into()),
        Ok(false) => {}
        Err(crate::gse::GseBusy) => {
            return Some("the GSE state is busy with other work; try again in a moment".into());
        }
    }
    crate::gse::mode_switch_block_reason(state).map(Into::into)
}

#[cfg(test)]
#[path = "station_mode_switch_tests.rs"]
mod tests;
