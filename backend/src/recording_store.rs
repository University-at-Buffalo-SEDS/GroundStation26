//! Always-on rolling recording and protected event captures.
//!
//! The DB actor (`telemetry_task::recording_owner`) always writes into a ring
//! of fixed-size SQLite segments under `data/recordings/rolling/`. When the
//! ring exceeds its byte budget the oldest closed segment is deleted. Each
//! segment is a complete recording (same schema as the legacy session files),
//! so a crash loses at most the unflushed batch and every tool that reads a
//! recording reads a segment.
//!
//! Event captures (launch, each sequence run, abort, manual snapshots, ...) are
//! copied out of the ring into `data/recordings/events/<type>/<folder>/` as a
//! self-contained `recording.db` plus `manifest.json`. Captures are outside the
//! ring budget and are never deleted automatically; segments a pending capture
//! still needs are pinned so rollover cannot remove its pre-roll.
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[path = "recording_store/api.rs"]
pub(crate) mod api;
#[path = "recording_store/board_sd.rs"]
pub(crate) mod board_sd;
#[cfg(test)]
#[path = "recording_store/tests.rs"]
mod tests;

mod captures;
mod listing;
mod segments;
pub use captures::*;
pub use listing::*;
pub use segments::*;

pub(crate) const STORE_DIR: &str = "recordings";
pub(crate) const ROLLING_DIR: &str = "rolling";
pub(crate) const EVENTS_DIR: &str = "events";
pub(crate) const SEGMENT_PREFIX: &str = "segment_";
pub(crate) const CAPTURE_FILE: &str = "recording.db";
pub(crate) const MANIFEST_FILE: &str = "manifest.json";
pub(crate) const PARTIAL_FILE: &str = "recording.partial.db";
const PENDING_FILE: &str = "pending-captures.json";
const SETTINGS_FILE: &str = "settings.json";
const MIB: u64 = 1024 * 1024;
/// Rows reach the segment within one DB batch; captures wait this long past
/// their post-roll before copying so the final rows are committed.
const FLUSH_GRACE_MS: i64 = 2_000;
/// A segment's file stamp is when it was opened; rows queued just before the
/// rotation can carry slightly earlier timestamps.
const SEGMENT_SLACK_MS: i64 = 60_000;

pub(crate) fn store_dir(root: &Path) -> PathBuf {
    root.join(STORE_DIR)
}
pub(crate) fn rolling_dir(root: &Path) -> PathBuf {
    store_dir(root).join(ROLLING_DIR)
}
pub(crate) fn events_dir(root: &Path) -> PathBuf {
    store_dir(root).join(EVENTS_DIR)
}

// ---------------------------------------------------------------------------
// Event kinds and settings
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Launch,
    Hitl,
    Abort,
    Fill,
    NitrogenTest,
    ValveSelfTest,
    Turbocharge,
    ColdFlow,
    Igniter,
    GroundTest,
    DaqDac,
    Manual,
    /// The full fill and dump test (gse::fill_dump).
    FillDumpTest,
    /// A recording imported from a replay bundle (`recording_import`); never captured here.
    Imported,
}

impl EventKind {
    /// Every kind a capture folder can have.
    pub const ALL: [EventKind; 14] = [
        Self::Launch,
        Self::Hitl,
        Self::Abort,
        Self::Fill,
        Self::NitrogenTest,
        Self::ValveSelfTest,
        Self::Turbocharge,
        Self::ColdFlow,
        Self::Igniter,
        Self::GroundTest,
        Self::DaqDac,
        Self::Manual,
        Self::FillDumpTest,
        Self::Imported,
    ];
    /// The kinds this station captures, each with a capture policy in [`Settings`].
    pub const CAPTURED: [EventKind; 13] = [
        Self::Launch,
        Self::Hitl,
        Self::Abort,
        Self::Fill,
        Self::NitrogenTest,
        Self::ValveSelfTest,
        Self::Turbocharge,
        Self::ColdFlow,
        Self::Igniter,
        Self::GroundTest,
        Self::DaqDac,
        Self::Manual,
        Self::FillDumpTest,
    ];
    pub fn id(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Hitl => "hitl",
            Self::Abort => "abort",
            Self::Fill => "fill",
            Self::NitrogenTest => "nitrogen_test",
            Self::ValveSelfTest => "valve_self_test",
            Self::Turbocharge => "turbocharge",
            Self::ColdFlow => "cold_flow",
            Self::Igniter => "igniter",
            Self::GroundTest => "ground_test",
            Self::DaqDac => "daq_dac",
            Self::Manual => "manual",
            Self::FillDumpTest => "fill_dump_test",
            Self::Imported => "imported",
        }
    }
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.id() == id)
    }
    pub fn title(self) -> &'static str {
        match self {
            Self::Launch => "Launch",
            Self::Hitl => "HITL run",
            Self::Abort => "Abort",
            Self::Fill => "Fill",
            Self::NitrogenTest => "Nitrogen pressure test",
            Self::ValveSelfTest => "Valve self-test",
            Self::Turbocharge => "Supercharge",
            Self::ColdFlow => "Cold flow",
            Self::Igniter => "Igniter sequence",
            Self::GroundTest => "Integrated ground test",
            Self::DaqDac => "DAQ DAC validation",
            Self::Manual => "Manual snapshot",
            Self::FillDumpTest => "Fill and dump test",
            Self::Imported => "Imported replay bundle",
        }
    }
    fn default_policy(self) -> EventPolicy {
        let (pre, post, max) = match self {
            // Ten minutes covers arming and the final fill top-off.
            Self::Launch => (600, 300, 2 * 3600),
            Self::Hitl => (300, 120, 2 * 3600),
            Self::Abort => (300, 300, 3600),
            Self::Fill => (120, 120, 6 * 3600),
            Self::NitrogenTest => (120, 120, 2 * 3600),
            Self::ValveSelfTest => (60, 60, 3600),
            Self::Turbocharge => (120, 120, 2 * 3600),
            Self::ColdFlow => (120, 180, 2 * 3600),
            Self::Igniter => (120, 120, 3600),
            Self::GroundTest => (120, 120, 8 * 3600),
            Self::DaqDac => (30, 30, 2 * 3600),
            Self::Manual => (120, 0, 3600),
            Self::FillDumpTest => (120, 120, 6 * 3600),
            Self::Imported => (0, 0, 24 * 3600),
        };
        EventPolicy {
            auto: true,
            pre_roll_s: pre,
            post_roll_s: post,
            max_duration_s: max,
        }
    }
    /// Sequence progress kinds map onto capture folders.
    pub fn from_sequence(kind: crate::sequence_progress::Kind) -> Self {
        use crate::sequence_progress::Kind;
        match kind {
            Kind::ValveSelfTest => Self::ValveSelfTest,
            Kind::NitrogenTest => Self::NitrogenTest,
            Kind::Fill | Kind::ContinueFillSequence => Self::Fill,
            Kind::Turbocharge => Self::Turbocharge,
            Kind::ColdFlow => Self::ColdFlow,
            Kind::IgniterSequence => Self::Igniter,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPolicy {
    pub auto: bool,
    pub pre_roll_s: u32,
    pub post_roll_s: u32,
    pub max_duration_s: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Rolling ring budget ceiling. Event captures are not counted. The ring
    /// also never grows into `reserve_free_mb` (see [`effective_budget`]).
    pub ring_budget_mb: u64,
    /// A segment is closed and a new one opened past this size.
    pub segment_mb: u64,
    /// Warn operators below this much free disk.
    pub warn_free_mb: u64,
    /// Below this the ring shrinks (oldest segments first) to restore it.
    pub critical_free_mb: u64,
    /// Free space the ring always leaves for event captures, board SD
    /// attachments and the OS: it stops growing (oldest segments go) here.
    pub reserve_free_mb: u64,
    pub events: BTreeMap<EventKind, EventPolicy>,
    /// Collect the Flight Computer's SD launch file automatically after it
    /// lands (`sd_download::fc`). Missing in older files: on.
    pub fc_sd_auto_collect: bool,
    /// Also fetch the FC's 60 s lead-up window from its ordinary file.
    pub fc_sd_leadup: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            // 50 GB, or until the disk is nearly full, whichever comes first.
            ring_budget_mb: 50 * 1024,
            segment_mb: 64,
            warn_free_mb: 2048,
            critical_free_mb: 512,
            reserve_free_mb: 8 * 1024,
            events: EventKind::CAPTURED
                .into_iter()
                .map(|kind| (kind, kind.default_policy()))
                .collect(),
            fc_sd_auto_collect: true,
            fc_sd_leadup: true,
        }
    }
}

impl Settings {
    /// Clamp into safe ranges; fill in any missing event type.
    pub fn normalized(mut self) -> Self {
        self.ring_budget_mb = self.ring_budget_mb.clamp(256, 1024 * 1024);
        self.segment_mb = self.segment_mb.clamp(8, 1024).min(self.ring_budget_mb / 4);
        self.critical_free_mb = self.critical_free_mb.clamp(64, 1024 * 1024);
        self.warn_free_mb = self
            .warn_free_mb
            .clamp(self.critical_free_mb, 4 * 1024 * 1024);
        // The ring stops before captures could push the disk into a warning.
        self.reserve_free_mb = self
            .reserve_free_mb
            .clamp(self.warn_free_mb, 4 * 1024 * 1024);
        self.events
            .retain(|kind, _| EventKind::CAPTURED.contains(kind));
        for kind in EventKind::CAPTURED {
            let policy = self
                .events
                .entry(kind)
                .or_insert_with(|| kind.default_policy());
            policy.pre_roll_s = policy.pre_roll_s.min(4 * 3600);
            policy.post_roll_s = policy.post_roll_s.min(4 * 3600);
            policy.max_duration_s = policy.max_duration_s.clamp(60, 24 * 3600);
        }
        self
    }
    pub fn policy(&self, kind: EventKind) -> EventPolicy {
        self.events
            .get(&kind)
            .copied()
            .unwrap_or_else(|| kind.default_policy())
    }
    pub fn ring_budget_bytes(&self) -> u64 {
        self.ring_budget_mb.saturating_mul(MIB)
    }
    pub fn segment_bytes(&self) -> u64 {
        self.segment_mb.saturating_mul(MIB)
    }
}

/// The ring's budget now: the configured ceiling, but never more than the
/// ring plus the free space above the reserve (so the ring fills the disk
/// only up to the reserve kept for captures and the OS).
pub(crate) fn effective_budget(settings: &Settings, ring_bytes: u64, free: Option<u64>) -> u64 {
    let ceiling = settings.ring_budget_bytes();
    match free {
        Some(free) => ceiling.min(
            ring_bytes
                .saturating_add(free)
                .saturating_sub(settings.reserve_free_mb.saturating_mul(MIB)),
        ),
        None => ceiling,
    }
}

pub(crate) fn load_settings(root: &Path) -> Settings {
    std::fs::read(store_dir(root).join(SETTINGS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Settings>(&bytes).ok())
        .unwrap_or_default()
        .normalized()
}

pub(crate) fn save_settings(root: &Path, settings: &Settings) -> std::io::Result<()> {
    write_atomic(
        &store_dir(root).join(SETTINGS_FILE),
        &serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?,
    )
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(tmp, path)
}

// ---------------------------------------------------------------------------
// Recording identifiers
// ---------------------------------------------------------------------------

/// Where an id lives. Ids stay flat (one URL segment) so every existing
/// `/api/recordings/{id}/...` route keeps working.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecordingId {
    /// `groundstation_recording_<stamp>.db` in the data directory.
    Legacy(String),
    /// `rolling.segment_<stamp>.db`.
    Segment(String),
    /// `event.<type>.<folder>.db` (the capture) or
    /// `event.<type>.<folder>.<file>.db` (an attachment in that folder, such
    /// as a board SD import resolved against the capture).
    Event {
        kind: EventKind,
        folder: String,
        file: Option<String>,
    },
}

fn stamp_chars(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_digit() || b == b'-' || b == b'_')
}
fn name_chars(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl RecordingId {
    pub(crate) fn parse(id: &str) -> Option<Self> {
        if let Some(stamp) = id
            .strip_prefix("groundstation_recording_")
            .and_then(|s| s.strip_suffix(".db"))
        {
            return stamp_chars(stamp).then(|| Self::Legacy(id.to_owned()));
        }
        let body = id.strip_suffix(".db")?;
        let parts: Vec<&str> = body.split('.').collect();
        match parts.as_slice() {
            ["rolling", file] => file
                .strip_prefix(SEGMENT_PREFIX)
                .is_some_and(stamp_chars)
                .then(|| Self::Segment((*file).to_owned())),
            ["event", kind, folder] => Some(Self::Event {
                kind: EventKind::from_id(kind)?,
                folder: name_chars(folder, 120).then(|| (*folder).to_owned())?,
                file: None,
            }),
            ["event", kind, folder, file] => {
                let file = name_chars(file, 120).then(|| (*file).to_owned())?;
                if file == "recording" || file.starts_with("recording_partial") {
                    return None;
                }
                Some(Self::Event {
                    kind: EventKind::from_id(kind)?,
                    folder: name_chars(folder, 120).then(|| (*folder).to_owned())?,
                    file: Some(file),
                })
            }
            _ => None,
        }
    }
    /// Path relative to the data directory.
    pub(crate) fn relative_path(&self) -> PathBuf {
        match self {
            Self::Legacy(name) => PathBuf::from(name),
            Self::Segment(file) => Path::new(STORE_DIR)
                .join(ROLLING_DIR)
                .join(format!("{file}.db")),
            Self::Event { kind, folder, file } => Path::new(STORE_DIR)
                .join(EVENTS_DIR)
                .join(kind.id())
                .join(folder)
                .join(match file {
                    Some(file) => format!("{file}.db"),
                    None => CAPTURE_FILE.to_owned(),
                }),
        }
    }
    /// The containing directory relative to the data directory; the
    /// canonical file must resolve exactly there (no symlink escapes).
    pub(crate) fn relative_dir(&self) -> PathBuf {
        self.relative_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }
    pub(crate) fn segment_id(file_stem: &str) -> String {
        format!("rolling.{file_stem}.db")
    }
    pub(crate) fn event_id(kind: EventKind, folder: &str) -> String {
        format!("event.{}.{folder}.db", kind.id())
    }
    /// The id of a file placed beside `self` (an SD import output).
    pub(crate) fn sibling(&self, file_name: &str) -> Option<String> {
        let stem = file_name.strip_suffix(".db")?;
        match self {
            Self::Legacy(_) => Some(file_name.to_owned()),
            Self::Event { kind, folder, .. } => {
                Some(format!("event.{}.{folder}.{stem}.db", kind.id()))
            }
            Self::Segment(_) => None,
        }
    }
}

/// Oldest-first deletions that bring the ring under `budget` and restore
/// `critical_free` disk headroom. Never the active segment, never a segment a
/// pending capture may still read (its successor starts after `pin_ms`), and
/// always a contiguous oldest run so the ring has no holes.
pub(crate) fn plan_deletions(
    segments: &[SegmentFile],
    active: Option<&Path>,
    pin_ms: Option<i64>,
    budget: u64,
    free: Option<u64>,
    critical_free: u64,
) -> Vec<PathBuf> {
    let total: u64 = segments.iter().map(|s| s.bytes).sum();
    let over_budget = total.saturating_sub(budget);
    let disk_deficit = free.map(|f| critical_free.saturating_sub(f)).unwrap_or(0);
    let need = over_budget.max(disk_deficit);
    let mut freed = 0u64;
    let mut out = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if freed >= need {
            break;
        }
        if active.is_some_and(|a| a == segment.path) {
            break;
        }
        let next_start = segments
            .get(index + 1)
            .map(|s| s.start_ms)
            .unwrap_or(i64::MAX);
        if pin_ms.is_some_and(|pin| next_start.saturating_add(SEGMENT_SLACK_MS) > pin) {
            break;
        }
        freed += segment.bytes;
        out.push(segment.path.clone());
    }
    out
}

/// Every sequence-progress publication (all station sequences).
pub(crate) fn observe_sequence(state: &AppState, snapshot: &crate::sequence_progress::Snapshot) {
    if !state.recording_store.rolling_enabled() {
        return;
    }
    let kind = EventKind::from_sequence(snapshot.kind);
    let key = snapshot.key.run_id.as_str();
    if snapshot.outcome.terminal() {
        let result = format!("{:?}: {}", snapshot.outcome, snapshot.message);
        if !state.recording_store.is_open(kind, key) {
            // A run accepted and finished between observations still gets one.
            begin(
                state,
                BeginRequest {
                    kind,
                    key,
                    label: &snapshot.title,
                    operator: snapshot.origin_client.as_deref(),
                    details: serde_json::json!({"sequence": snapshot.kind, "run_id": key}),
                },
            );
        }
        end(state, kind, key, &result);
    } else if !state.recording_store.is_open(kind, key) {
        begin(
            state,
            BeginRequest {
                kind,
                key,
                label: &snapshot.title,
                operator: snapshot.origin_client.as_deref(),
                details: serde_json::json!({"sequence": snapshot.kind, "run_id": key}),
            },
        );
    }
}

/// Every FLIGHT_STATE row the DB actor writes.
pub(crate) fn observe_flight_state(state: &AppState, code: i64) {
    use crate::types::FlightState as F;
    if let Ok(code) = u8::try_from(code) {
        crate::flight_review::note(
            crate::telemetry_task::get_current_timestamp_ms() as i64,
            crate::flight_review::LiveEntry::Station(code),
        );
    }
    if !state.recording_store.rolling_enabled() {
        return;
    }
    let flight_kind = if crate::runtime_mode::is_hitl() {
        EventKind::Hitl
    } else {
        EventKind::Launch
    };
    let in_flight = [
        F::Launch,
        F::Ascent,
        F::Coast,
        F::Apogee,
        F::Descent,
        F::Reefing,
        F::InFlight,
    ]
    .iter()
    .any(|s| *s as i64 == code);
    let flight_open = open_flight_capture(state);
    if in_flight && flight_open.is_none() {
        begin(
            state,
            BeginRequest {
                kind: flight_kind,
                key: FLIGHT_KEY,
                label: flight_kind.title(),
                operator: None,
                details: serde_json::json!({
                    "trigger_flight_state": code,
                    "apogee_plan": crate::apogee_planner::capture_details(state),
                }),
            },
        );
    } else if let Some(kind) = flight_open {
        let result = if code == F::Landed as i64 {
            Some("Landed")
        } else if code == F::Recovery as i64 {
            Some("Recovery")
        } else if code == F::Aborted as i64 {
            Some("Aborted")
        } else if (code == F::Idle as i64 || code == F::Startup as i64)
            && !opened_by_station(state, kind)
        {
            // A capture the launch clock or the HITL Launch press opened has no
            // flight state to return to idle: it ends when the clock is reset
            // (`observe_launch_clock`, `resume_launch_clock_capture`).
            Some("Station returned to idle")
        } else {
            None
        };
        if let Some(result) = result {
            end(state, kind, FLIGHT_KEY, result);
        }
    }
    level(
        state,
        EventKind::Abort,
        "abort",
        code == F::Aborted as i64,
        EventKind::Abort.title(),
        "Left the aborted state",
    );
}

/// `details.trigger` of a launch capture the station's launch clock opened.
pub(crate) const LAUNCH_CLOCK_TRIGGER: &str = "launch_clock";
/// `details.trigger` of a HITL run capture the accepted Launch press opened.
pub(crate) const LAUNCH_PRESS_TRIGGER: &str = "launch_press";

/// The launch (or HITL run) capture still recording, if any.
fn open_flight_capture(state: &AppState) -> Option<EventKind> {
    [EventKind::Launch, EventKind::Hitl]
        .into_iter()
        .find(|k| state.recording_store.is_open(*k, FLIGHT_KEY))
}

/// The open flight capture was opened by the station (its launch clock or,
/// in HITL, the Launch press), not by a flight state: Idle and Startup rows
/// do not end it, the launch clock does.
fn opened_by_station(state: &AppState, kind: EventKind) -> bool {
    matches!(
        state
            .recording_store
            .open_trigger(kind, FLIGHT_KEY)
            .as_deref(),
        Some(LAUNCH_CLOCK_TRIGGER | LAUNCH_PRESS_TRIGGER)
    )
}

/// The station accepted Launch (its packets were taken; called after the send,
/// never before it). Recording only: it opens a capture and changes nothing
/// else, sends nothing.
///
/// HITL only: a HITL run publishes no station FLIGHT_STATE Launch, and its
/// launch clock starts only when the Valve Board reports its sequence (at once
/// only with no Valve Board), so without this a run could miss the press and
/// the seconds after it, or have no capture at all when the Valve Board never
/// starts. The press opens the HITL capture at once with the usual kind, key,
/// pre-roll, post-roll and maximum, unless one is already open. The later
/// countdown, T+ and any FC flight state find it open and join it; it then
/// ends as a countdown-opened capture does (`observe_launch_clock`,
/// `resume_launch_clock_capture`). Every other mode is unchanged.
pub(crate) fn observe_launch_press(state: &AppState) {
    if !crate::runtime_mode::is_hitl()
        || !state.recording_store.rolling_enabled()
        || open_flight_capture(state).is_some()
    {
        return;
    }
    let kind = EventKind::Hitl;
    begin(
        state,
        BeginRequest {
            kind,
            key: FLIGHT_KEY,
            label: kind.title(),
            operator: None,
            details: serde_json::json!({
                "trigger": LAUNCH_PRESS_TRIGGER,
                "launch_pressed_ms": crate::telemetry_task::get_current_timestamp_ms() as i64,
                "apogee_plan": crate::apogee_planner::capture_details(state),
            }),
        },
    );
}

/// The station already follows a flight state for this launch: its own
/// FLIGHT_STATE Launch (every mode but HITL publishes one when Launch is
/// accepted) or the FC's, both of which move the local state and write the
/// FLIGHT_STATE row that opens the capture. Never waits: a busy state lock
/// counts as no source (the capture then opens here and the row joins it).
fn station_follows_flight_state(state: &AppState) -> bool {
    use crate::types::FlightState as F;
    state.state.try_lock().is_ok_and(|s| {
        matches!(
            *s,
            F::Launch
                | F::Ascent
                | F::Coast
                | F::Apogee
                | F::Descent
                | F::Reefing
                | F::InFlight
                | F::Landed
                | F::Recovery
                | F::Aborted
        )
    })
}

/// The Flight Computer was heard within the board-seen timeout (the board
/// status table every dashboard shows). Never waits: busy counts as not heard.
fn flight_computer_heard(state: &AppState) -> bool {
    state.board_status.try_lock().is_ok_and(|map| {
        map.get(&crate::types::Board::FlightComputer)
            .and_then(|s| s.last_seen_instant)
            .is_some_and(|at| {
                at.elapsed().as_millis() <= u128::from(crate::state::BOARD_SEEN_TIMEOUT_MS)
            })
    })
}

/// Every committed change of the station's launch clock. Recording only:
/// it opens or ends a capture and changes nothing else.
///
/// A launch with no flight-state source (a test fire or HITL run with no
/// Flight Computer, where the station publishes no FLIGHT_STATE Launch) would
/// otherwise have no launch capture. The countdown starting (T-, the station's
/// Launch accepted) opens it then, with the same kind, key, pre-roll, post-roll
/// and maximum as a flight-state one, unless:
/// * a launch capture is already open (the flight state or, in HITL, the
///   Launch press opened it: the countdown joins it), or
/// * the station already follows a flight state (`station_follows_flight_state`), or
/// * before T0, the FC is on the network: it reports Launch itself. By T+
///   (ignition) an FC that still has not is no flight-state source either.
///
/// A capture opened here ends when the clock returns to idle (a cancelled
/// countdown or a T-clock reset, also part of Reset all boards); it is saved,
/// never discarded, like an aborted launch's. Landed, Recovery and Aborted
/// rows, and the maximum duration, end it as they end any launch capture.
pub(crate) fn observe_launch_clock(
    state: &AppState,
    previous: &crate::telemetry_db::LaunchClockMsg,
    next: &crate::telemetry_db::LaunchClockMsg,
) {
    use crate::telemetry_db::LaunchClockKind as K;
    if !state.recording_store.rolling_enabled() || previous.kind == next.kind {
        return;
    }
    let open = open_flight_capture(state);
    if next.kind == K::Idle {
        if let Some(kind) = open.filter(|k| opened_by_station(state, *k)) {
            // A countdown left at T- past T0 (no Valve Board pilot report to
            // move it to T+) was a launch, not a cancelled one.
            let before_t0 = previous.kind == K::TMinus
                && crate::telemetry_task::launch_clock_t0_ms(previous)
                    .is_some_and(|t0| crate::telemetry_task::procedure_clock::timestamp_ms() < t0);
            let result = if before_t0 {
                "Countdown cancelled before T0"
            } else {
                "Launch clock reset"
            };
            end(state, kind, FLIGHT_KEY, result);
        }
        return;
    }
    if let Some(kind) = open.filter(|k| {
        state
            .recording_store
            .open_trigger(*k, FLIGHT_KEY)
            .as_deref()
            == Some(LAUNCH_PRESS_TRIGGER)
    }) {
        // The countdown joins the capture the HITL Launch press opened; its
        // first clock and T0 are kept with it, as a countdown-opened one has.
        state.recording_store.add_open_details(
            kind,
            FLIGHT_KEY,
            serde_json::json!({
                "launch_clock": next,
                "launch_clock_t0_ms": crate::telemetry_task::launch_clock_t0_ms(next),
            }),
        );
        return;
    }
    if open.is_some()
        || station_follows_flight_state(state)
        || (next.kind == K::TMinus && flight_computer_heard(state))
    {
        return;
    }
    let kind = if crate::runtime_mode::is_hitl() {
        EventKind::Hitl
    } else {
        EventKind::Launch
    };
    begin(
        state,
        BeginRequest {
            kind,
            key: FLIGHT_KEY,
            label: kind.title(),
            operator: None,
            details: serde_json::json!({
                "trigger": LAUNCH_CLOCK_TRIGGER,
                "launch_clock": next,
                "launch_clock_t0_ms": crate::telemetry_task::launch_clock_t0_ms(next),
                "apogee_plan": crate::apogee_planner::capture_details(state),
            }),
        },
    );
}

/// How long after T0 a capture the launch clock opened keeps recording the
/// event when nothing ends it sooner (its post-roll follows). The clock can
/// stay at T- past T0 until a T-clock reset: with no Valve Board pilot report
/// it never moves to T+.
pub(crate) const LAUNCH_CLOCK_CAPTURE_AFTER_T0_MS: i64 = 5 * 60_000;

/// Once per second from the capture task, and after a restart: a capture the
/// launch clock opened ends when the clock is idle (a reset while the station
/// was down) or `LAUNCH_CLOCK_CAPTURE_AFTER_T0_MS` after the clock's T0,
/// whether it shows T- or T+. One the HITL Launch press opened follows the
/// same rules once its countdown runs; while the clock is still idle (the
/// Valve Board has not started its sequence) it ends when the Launch is reset
/// (the launch latch cleared, as Reset all boards does) or, if no countdown
/// ever follows, `LAUNCH_COUNTDOWN_DURATION_MS + LAUNCH_CLOCK_CAPTURE_AFTER_T0_MS`
/// after the press.
pub(crate) fn resume_launch_clock_capture(state: &AppState) {
    let Some(kind) = open_flight_capture(state).filter(|k| opened_by_station(state, *k)) else {
        return;
    };
    let clock = state.launch_clock_snapshot();
    match crate::telemetry_task::launch_clock_t0_ms(&clock) {
        None => match pressed_awaiting_countdown(state, kind) {
            Some(_) if !state.launch_indicator_latched() => end(
                state,
                kind,
                FLIGHT_KEY,
                "Launch reset before the countdown started",
            ),
            Some(pressed_ms)
                if crate::telemetry_task::get_current_timestamp_ms() as i64
                    >= pressed_ms.saturating_add(
                        crate::state::LAUNCH_COUNTDOWN_DURATION_MS
                            + LAUNCH_CLOCK_CAPTURE_AFTER_T0_MS,
                    ) =>
            {
                end(
                    state,
                    kind,
                    FLIGHT_KEY,
                    "No countdown followed the Launch press",
                )
            }
            Some(_) => {}
            None => end(state, kind, FLIGHT_KEY, "Launch clock reset"),
        },
        Some(t0)
            if crate::telemetry_task::procedure_clock::timestamp_ms()
                >= t0.saturating_add(LAUNCH_CLOCK_CAPTURE_AFTER_T0_MS) =>
        {
            end(
                state,
                kind,
                FLIGHT_KEY,
                "5 minutes after T0 (no flight state to end it)",
            )
        }
        Some(_) => {}
    }
}

/// The start of an open capture the HITL Launch press opened whose launch
/// clock never left idle (no `details.launch_clock` yet), if it is one.
fn pressed_awaiting_countdown(state: &AppState, kind: EventKind) -> Option<i64> {
    state
        .recording_store
        .captures()
        .into_iter()
        .find(|c| c.kind == kind && c.key == FLIGHT_KEY && c.event_end_ms.is_none())
        .filter(|c| {
            c.details.get("trigger").and_then(|t| t.as_str()) == Some(LAUNCH_PRESS_TRIGGER)
                && c.details.get("launch_clock").is_none()
        })
        .map(|c| c.event_start_ms)
}

/// Copies the capture window out of the ring into its own folder. Segments
/// are read through ATTACH on a separate connection; SQLite WAL readers see
/// only committed rows and never block the actor's writer, so copying while
/// the ring keeps writing is safe.
pub(crate) async fn materialize(
    root: &Path,
    capture: &Capture,
    now: i64,
) -> anyhow::Result<CaptureSaved> {
    let event_end = capture.event_end_ms.unwrap_or(now);
    let window_start = capture.window_start_ms;
    let window_end = event_end
        .saturating_add(capture.post_roll_ms)
        .min(now.max(event_end));
    let kind_dir = events_dir(root).join(capture.kind.id());
    std::fs::create_dir_all(&kind_dir)?;
    let base = format!("{}_{}", stamp(capture.event_start_ms), slug(&capture.label));
    let (folder_name, folder) = unique_folder(&kind_dir, &base);
    std::fs::create_dir_all(&folder)?;
    let partial = folder.join(PARTIAL_FILE);
    let (db, _) = crate::telemetry_db::open_telemetry_db(&partial).await?;
    // The ring covers the pre-roll if its oldest needed segment began by then.
    let covered_from =
        segments_for_window(&scan_segments(&rolling_dir(root)), window_start, window_end)
            .first()
            .map(|s| s.start_ms);
    let copied = copy_window(&db, &rolling_dir(root), window_start, window_end).await;
    let (rows, data_from, data_to, sources) = match copied {
        Ok(v) => v,
        Err(error) => {
            db.close().await;
            remove_sqlite_files(&partial);
            let _ = std::fs::remove_dir(&folder);
            return Err(error);
        }
    };
    crate::telemetry_db::close_and_finalize_sqlite(db, &partial.to_string_lossy()).await;
    std::fs::rename(&partial, folder.join(CAPTURE_FILE))?;
    let id = RecordingId::event_id(capture.kind, &folder_name);
    let manifest = Manifest {
        format: "seds-gs-event-capture".into(),
        version: 1,
        id: id.clone(),
        event_type: capture.kind,
        title: capture.kind.title().into(),
        label: capture.label.clone(),
        event_start_ms: capture.event_start_ms,
        event_end_ms: event_end,
        window_start_ms: window_start,
        window_end_ms: window_end,
        pre_roll_s: (capture.event_start_ms - window_start) / 1000,
        post_roll_s: (window_end - event_end) / 1000,
        station_mode: capture.station_mode.clone(),
        provenance: capture.provenance.clone(),
        simulated: capture
            .provenance
            .as_deref()
            .is_some_and(|p| p != "hardware"),
        versions: if capture.provenance.as_deref() == Some("firmware_sim") {
            serde_json::json!({"groundstation_backend": env!("CARGO_PKG_VERSION"),
                               "simulated_firmware": crate::firmware_sim_mode::manifest(),
                               "simulated_conditions": crate::firmware_sim_mode::current_control()})
        } else {
            serde_json::json!({"groundstation_backend": env!("CARGO_PKG_VERSION")})
        },
        operator: capture.operator.clone(),
        result: capture.result.clone(),
        pre_roll_truncated: covered_from.is_none_or(|from| from > window_start),
        data_from_ms: data_from,
        data_to_ms: data_to,
        rows,
        source_segments: sources,
        saved_at_ms: now,
        details: capture.details.clone(),
        board_sd: Vec::new(),
    };
    let telemetry_rows = manifest.rows.get("telemetry").copied().unwrap_or(0);
    write_atomic(
        &folder.join(MANIFEST_FILE),
        &serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(CaptureSaved {
        folder,
        id,
        telemetry_rows,
    })
}

// ---------------------------------------------------------------------------
// Ring maintenance (called by the DB actor)
// ---------------------------------------------------------------------------

/// Applies the budget and low-disk policy and refreshes the ring status.
/// Returns the deleted segment paths.
pub(crate) fn maintain_ring(
    state: &AppState,
    root: &Path,
    active: Option<&Path>,
    free: Option<u64>,
) -> Vec<PathBuf> {
    let settings = state.recording_store.settings();
    let dir = rolling_dir(root);
    let segments = scan_segments(&dir);
    let pin = state.recording_store.pin_ms();
    let critical = settings.critical_free_mb.saturating_mul(MIB);
    let ring_bytes: u64 = segments.iter().map(|s| s.bytes).sum();
    let budget = effective_budget(&settings, ring_bytes, free);
    let deletions = plan_deletions(&segments, active, pin, budget, free, critical);
    for path in &deletions {
        log::info!(
            "rolling recording: deleting oldest segment {}",
            path.display()
        );
        remove_sqlite_files(path);
    }
    let remaining: Vec<&SegmentFile> = segments
        .iter()
        .filter(|s| !deletions.contains(&s.path))
        .collect();
    let freed: u64 = segments
        .iter()
        .filter(|s| deletions.contains(&s.path))
        .map(|s| s.bytes)
        .sum();
    let free_after = free.map(|f| f.saturating_add(freed));
    let warn = settings.warn_free_mb.saturating_mul(MIB);
    let disk = match free_after {
        None => DiskState::Unknown,
        Some(f) if f < critical => DiskState::Critical,
        Some(f) if f < warn => DiskState::Low,
        Some(_) => DiskState::Ok,
    };
    let warning = match disk {
        DiskState::Critical => Some(format!(
            "Station disk is critically full ({} MB free). The rolling recording has shrunk to {} MB; event captures are never deleted automatically. Download and delete old captures or legacy recordings.",
            free_after.unwrap_or(0) / MIB,
            remaining.iter().map(|s| s.bytes).sum::<u64>() / MIB
        )),
        DiskState::Low => Some(format!(
            "Station disk is low ({} MB free). Below {} MB the rolling recording shrinks; event captures are kept.",
            free_after.unwrap_or(0) / MIB,
            settings.critical_free_mb
        )),
        _ => None,
    };
    let previous = state.recording_store.ring_status();
    state.recording_store.set_ring_status(RingStatus {
        enabled: true,
        segments: remaining.len(),
        bytes: remaining.iter().map(|s| s.bytes).sum(),
        budget_bytes: settings.ring_budget_bytes(),
        effective_budget_bytes: budget,
        segment_bytes: settings.segment_bytes(),
        oldest_ms: remaining.first().map(|s| s.start_ms),
        newest_ms: Some(now_ms()),
        active_segment: active
            .and_then(|p| p.file_stem())
            .map(|s| RecordingId::segment_id(&s.to_string_lossy())),
        free_bytes: free_after,
        disk,
        deleted_segments: previous.deleted_segments + deletions.len() as u64,
        pinned_from_ms: pin,
        warning,
    });
    deletions
}
