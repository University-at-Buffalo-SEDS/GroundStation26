//! Action classes, device reports, overrides, audit events and status types.

use super::*;

pub(super) fn stale_label(policy: StalePolicy) -> &'static str {
    match policy {
        StalePolicy::Warn => "warn",
        StalePolicy::Block => "block",
    }
}
/// `PUT /api/proximity/settings`: partial, admin only.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct SettingsUpdate {
    pub(super) enabled: Option<bool>,
    pub(super) radius_m: Option<u32>,
    pub(super) exit_margin_m: Option<u32>,
    pub(super) blocks: Option<Blocks>,
    pub(super) stale_policy: Option<StalePolicy>,
    pub(super) heartbeat_timeout_s: Option<u32>,
    pub(super) exempt_commands: Option<Vec<String>>,
    pub(super) auto_pause_fill: Option<bool>,
}
impl SettingsUpdate {
    pub(super) fn apply(self, current: Settings) -> Settings {
        Settings {
            enabled: self.enabled.unwrap_or(current.enabled),
            radius_m: self.radius_m.unwrap_or(current.radius_m),
            exit_margin_m: self.exit_margin_m.unwrap_or(current.exit_margin_m),
            blocks: self.blocks.unwrap_or(current.blocks),
            stale_policy: self.stale_policy.unwrap_or(current.stale_policy),
            heartbeat_timeout_s: self
                .heartbeat_timeout_s
                .unwrap_or(current.heartbeat_timeout_s),
            exempt_commands: self.exempt_commands.unwrap_or(current.exempt_commands),
            auto_pause_fill: self.auto_pause_fill.unwrap_or(current.auto_pause_fill),
        }
    }
}
// ---------------------------------------------------------------------------
// Command classes

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionClass {
    Arming,
    Fill,
    Launch,
}
/// Every command name the lock can gate (toggles in their opening direction),
/// before the exemptions.
pub const CLASSIFIED: &[&str] = &[
    "Postinit",
    "AdvanceFlightState",
    "IgtEnter",
    "IgtThrust",
    "KalmanStart",
    "StartFill",
    "StartFillDumpTest",
    "ContinueFillSequence",
    "NitrogenTest",
    "ValveSelfTest",
    "Turbocharge",
    "Launch",
    "GroundStationLaunch",
    "IgniterSequence",
    "Igniter",
];
/// The output key behind a toggle, as the station tracks it.
pub(super) fn toggle_key(name: &str) -> Option<u8> {
    use crate::rocket_commands::{ActuatorBoardCommands as Ab, ValveBoardCommands as Vb};
    Some(match name {
        "Nitrogen" => Ab::NitrogenOpen as u8,
        "Nitrous" => Ab::NitrousOpen as u8,
        "Igniter" => Ab::IgniterOn as u8,
        "Pilot" => Vb::PilotOpen as u8,
        _ => return None,
    })
}
/// On the primary: a toggle opens unless the station holds it open
/// (requested or confirmed). An unknown position counts as opening.
pub(super) fn primary_opens(state: &AppState, name: &str) -> bool {
    let Some(key) = toggle_key(name) else {
        return true;
    };
    let open = state
        .get_pending_umbilical_valve_state(key)
        .or_else(|| state.get_umbilical_valve_state(key));
    open != Some(true)
}
// ---------------------------------------------------------------------------
// Device reports

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Ios,
    Android,
    Web,
    Desktop,
    Watch,
}
/// The device's location-accuracy class (the radius of its fix's accuracy
/// circle): high <= 20 m, medium <= 100 m, low beyond.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accuracy {
    High,
    Medium,
    Low,
}
/// What the device measured against: always the pad (the station's
/// configured launch site). The live rocket position is never the centre.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reference {
    Pad,
}
/// Why a device does not participate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptOut {
    /// The user turned participation off on this device.
    User,
    /// The operating system's location permission is denied.
    PermissionDenied,
    /// This device cannot provide a location.
    Unsupported,
}
impl OptOut {
    pub(super) fn label(self) -> &'static str {
        match self {
            OptOut::User => "opted out",
            OptOut::PermissionDenied => "location permission denied",
            OptOut::Unsupported => "no location on this device",
        }
    }
}
/// Why a participating device cannot tell whether it is in range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CannotTell {
    /// No recent location fix on the device.
    NoFix,
    /// Nothing to measure against: the station has no pad location set.
    NoReference,
    /// The location permission prompt is not answered yet.
    AwaitingPermission,
}
impl CannotTell {
    pub(super) fn label(self) -> &'static str {
        match self {
            CannotTell::NoFix => "no recent location fix on the device",
            CannotTell::NoReference => "no pad location set at the station",
            CannotTell::AwaitingPermission => "location permission not answered on the device",
        }
    }
}
pub(super) fn valid_device_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
pub(super) fn clean_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > NAME_MAX || name.chars().any(char::is_control) {
        return Err(format!(
            "device_name must be 1–{NAME_MAX} printable characters."
        ));
    }
    Ok(name.to_owned())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    InRange,
    OutOfRange,
    /// Participating, but no fresh report or it cannot tell.
    Unknown,
    OptedOut,
}
#[derive(Clone, Debug)]
pub(super) struct Device {
    pub(super) username: String,
    pub(super) name: String,
    pub(super) platform: Platform,
    pub(super) participating: bool,
    pub(super) in_range: Option<bool>,
    pub(super) accuracy: Option<Accuracy>,
    pub(super) reference: Option<Reference>,
    /// The station's pad when the device last reported. An in-range verdict
    /// holds only while the pad is unchanged; see [`drop_stale_verdicts`].
    pub(super) judged_pad: Option<Pad>,
    pub(super) background: bool,
    pub(super) opt_out: Option<OptOut>,
    pub(super) cannot_tell: Option<CannotTell>,
    pub(super) last_seen: Instant,
    pub(super) last_seen_ms: i64,
    pub(super) recent: VecDeque<Instant>,
    /// The state last written to the audit log.
    pub(super) announced: Option<DeviceState>,
}
impl Device {
    pub(super) fn state(&self, now: Instant, timeout: Duration) -> DeviceState {
        if !self.participating {
            return DeviceState::OptedOut;
        }
        if now.saturating_duration_since(self.last_seen) > timeout {
            return DeviceState::Unknown;
        }
        match self.in_range {
            Some(true) => DeviceState::InRange,
            Some(false) => DeviceState::OutOfRange,
            None => DeviceState::Unknown,
        }
    }

    /// Why the device is unknown, for the operator: silent, or what the
    /// device said it lacks. None unless the state is unknown.
    pub(super) fn unknown_detail(&self, now: Instant, timeout: Duration) -> Option<String> {
        if self.state(now, timeout) != DeviceState::Unknown {
            return None;
        }
        if now.saturating_duration_since(self.last_seen) > timeout {
            return Some(format!("no report for over {} s", timeout.as_secs()));
        }
        Some(match self.cannot_tell {
            Some(reason) => format!("cannot tell: {}", reason.label()),
            None => "cannot tell".to_owned(),
        })
    }

    /// The fresh report's reason, shown only while the device is unknown and
    /// still reporting.
    pub(super) fn cannot_tell_now(&self, now: Instant, timeout: Duration) -> Option<CannotTell> {
        let fresh = now.saturating_duration_since(self.last_seen) <= timeout;
        (fresh && self.state(now, timeout) == DeviceState::Unknown)
            .then_some(self.cannot_tell)
            .flatten()
    }
}
/// A public device id: a short hash of the account and the device id.
pub(super) fn public_id(key: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, key.as_bytes())
        .as_ref()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect()
}
// ---------------------------------------------------------------------------
// Override and audit

#[derive(Clone, Debug)]
pub(super) struct Override {
    pub(super) by: String,
    pub(super) reason: String,
    pub(super) until: Instant,
    pub(super) until_ms: i64,
}
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OverrideView {
    pub by: String,
    pub reason: String,
    pub expires_ms: i64,
    pub remaining_s: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    Settings,
    EnteredRange,
    LeftRange,
    Unknown,
    OptedOut,
    OptedIn,
    Dismissed,
    Override,
    OverrideEnded,
    /// One device is ignored for a while (stuck or crashed), or no longer.
    Ignored,
    IgnoreEnded,
    /// A running fill or turbocharge was paused because someone is in range.
    AutoPaused,
    Refused,
}
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuditEvent {
    pub at_ms: i64,
    pub kind: AuditKind,
    pub text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OverrideRequest {
    pub(super) minutes: u32,
    pub(super) reason: String,
    /// The operator confirmed the dialog.
    pub(super) confirm: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DismissRequest {
    pub(super) id: String,
}
/// `POST /api/proximity/ignore`: one device stops counting for a while.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IgnoreRequest {
    pub(super) id: String,
    pub(super) minutes: u32,
    pub(super) reason: String,
    /// The operator confirmed the dialog.
    pub(super) confirm: bool,
}
// ---------------------------------------------------------------------------
// Evaluation and status

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub user: String,
    pub platform: Platform,
    pub state: DeviceState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuracy: Option<Accuracy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<Reference>,
    pub background: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opt_out: Option<OptOut>,
    /// Unknown but still reporting: why the device cannot tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cannot_tell: Option<CannotTell>,
    /// Unknown: the reason in words ("no report for over 60 s", "cannot
    /// tell: no recent location fix on the device").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<String>,
    /// Ignored by an operator until it expires: the device does not block
    /// or warn whatever it reports (a stuck or crashed device).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored: Option<OverrideView>,
    pub last_report_ms: i64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    /// Participating devices with a fresh, definite report.
    pub reporting: usize,
    pub in_range: usize,
    pub unknown: usize,
    pub opted_out: usize,
    /// Devices an operator is ignoring for now (not in the counts above).
    pub ignored: usize,
}
/// `GET /api/proximity` and the websocket frame `ProximityLock`. Device
/// names and states only: no positions.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
    pub settings: Settings,
    pub heartbeat_interval_s: u32,
    /// The lock refuses the blocked classes now.
    pub active: bool,
    /// Someone is in range (or unknown under "block"), overridden or not.
    pub condition: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Unknown devices under "warn", or someone in range while overridden.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub summary: String,
    pub counts: Counts,
    pub devices: Vec<DeviceView>,
    #[serde(rename = "override", skip_serializing_if = "Option::is_none")]
    pub override_view: Option<OverrideView>,
    /// The pad: the saved pad station position, the geofence centre the
    /// devices measure against (the vehicle's place, never a person's).
    /// Absent while none is set: with the lock on, that refuses the gated
    /// commands (`reason`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pad: Option<Pad>,
    /// The commands refused while active: the classified commands of the
    /// blocked classes, minus `settings.exempt_commands`. Clients decide
    /// which actions are gated from this list only.
    pub blocked_commands: Vec<&'static str>,
    /// The commands that run whatever the lock says: the never-gated safing
    /// commands and the exemptions, in that order. Empty while off.
    pub allowed_commands: Vec<String>,
    /// Every command the lock can gate (what `exempt_commands` may exempt),
    /// so an administrator's client can offer them without its own list.
    pub gateable_commands: &'static [&'static str],
}
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Pad {
    pub lat_deg: f64,
    pub lon_deg: f64,
}
/// Forgets in-range verdicts made against a different pad: clearing or moving
/// the pad makes every device unknown until its next report, so an old
/// "someone is near the pad" never outlives the pad it was measured from.
pub(super) fn drop_stale_verdicts(inner: &mut Inner, pad: Option<Pad>) {
    for device in inner.devices.values_mut() {
        if device.in_range.is_some() && device.judged_pad != pad {
            device.in_range = None;
            device.cannot_tell = pad.is_none().then_some(CannotTell::NoReference);
        }
    }
}
pub(super) fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}
/// The device's name, with a disambiguating account when two devices share it.
pub(super) fn names(list: &[&Device]) -> String {
    list.iter()
        .map(|d| d.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}
/// Unknown devices with the reason for each: "Bo's Pixel: no report for
/// over 60 s; Cy's phone: cannot tell: no recent location fix on the device".
pub(super) fn unknown_names(list: &[&Device], now: Instant, timeout: Duration) -> String {
    list.iter()
        .map(|d| match d.unknown_detail(now, timeout) {
            Some(detail) => format!("{}: {detail}", d.name),
            None => d.name.clone(),
        })
        .collect::<Vec<_>>()
        .join("; ")
}
#[derive(Default)]
pub(super) struct Inner {
    pub(super) settings: Settings,
    pub(super) data_dir: Option<PathBuf>,
    pub(super) devices: HashMap<String, Device>,
    pub(super) override_: Option<Override>,
    /// Devices ignored until a time, by device key.
    pub(super) ignored: HashMap<String, Override>,
    pub(super) audit: VecDeque<AuditEvent>,
    /// The automatic Armed hold was announced.
    pub(super) arming_hold_announced: bool,
    /// Last published lock condition, for transition notices.
    pub(super) was_active: bool,
}
pub struct Tracker {
    pub(super) inner: Mutex<Inner>,
    pub(super) tx: watch::Sender<Status>,
}
impl Default for Tracker {
    fn default() -> Self {
        let inner = Inner::default();
        let status = status_of(&inner, Instant::now(), None);
        Self {
            inner: Mutex::new(inner),
            tx: watch::channel(status).0,
        }
    }
}
pub(super) struct Blocking {
    pub(super) reason: String,
    /// The one short line shown where a refused command was attempted:
    /// "Refused: proximity lock (rylan's browser within 150 m)".
    pub(super) short: String,
    pub(super) settings: Settings,
}
pub(super) fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}
