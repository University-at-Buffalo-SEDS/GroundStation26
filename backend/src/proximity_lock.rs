//! Personnel proximity lockout (docs/proximity-lock.md).
//!
//! An administrator may opt the station in. Each signed-in device that
//! participates works out on the device whether it is within the lockout
//! radius of the rocket and reports only a flag:
//! `{participating, in_range, accuracy class, reference kind, heartbeat}`.
//! No latitude, longitude, distance or bearing is accepted (unknown fields
//! are rejected), stored or logged here.
//!
//! While the feature is on and a participating device with a fresh report is
//! in range, the station refuses NEW arming, pressurizing and launch
//! commands (409) and disables those controls with the reason. Safing
//! (Abort, Stop, vent/dump, supply close, pause/cancel, Reset/Recover) is
//! never refused. Nothing is actuated automatically: someone entering range
//! during a fill raises a warning, the fill continues under the operator's
//! control. A participating device that stops reporting is "unknown"; the
//! stale policy decides whether unknown devices block or only warn. An
//! administrator may override the lock for a limited time.
//!
//! State is in memory only (device flags, the override); the settings are
//! persisted in the data directory. Every change is an audit event (station
//! messages and `GET /api/proximity/audit`), with device names, never places.
use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use crate::types::{FlightState, TelemetryCommand};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[cfg(test)]
mod tests;

mod model;
mod routes;
mod tracker;
pub use model::*;
pub(crate) use routes::*;
pub(crate) use tracker::*;

const FILE: &str = "proximity_lock.json";
/// Devices report this often, and at once on a change.
pub const HEARTBEAT_INTERVAL_S: u32 = 15;
pub const RADIUS_RANGE_M: std::ops::RangeInclusive<u32> = 25..=2000;
pub const EXIT_MARGIN_RANGE_M: std::ops::RangeInclusive<u32> = 5..=500;
pub const HEARTBEAT_TIMEOUT_RANGE_S: std::ops::RangeInclusive<u32> = 30..=600;
pub const OVERRIDE_RANGE_MIN: std::ops::RangeInclusive<u32> = 1..=30;
/// Rate limit per device: at most this many reports in the window.
const RATE_WINDOW: Duration = Duration::from_secs(30);
const RATE_MAX: usize = 12;
const MAX_DEVICES: usize = 256;
const MAX_DEVICES_PER_USER: usize = 8;
/// A device silent this long is forgotten (an unknown one stops counting).
const FORGET_AFTER: Duration = Duration::from_secs(12 * 3600);
const AUDIT_CAP: usize = 200;
const NAME_MAX: usize = 48;

// ---------------------------------------------------------------------------
// Settings

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StalePolicy {
    /// A participating device with no fresh report is listed and warned
    /// about, but does not block (the default).
    #[default]
    Warn,
    /// A participating device with no fresh report blocks like one in range.
    Block,
}

/// Which command classes the lock refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blocks {
    /// Postinit, operator Advance (Fill to Armed), automatic Armed, LIVE PYRO.
    pub arming: bool,
    /// Fill sequences: Start fill/continue, Nitrogen test, Turbocharge.
    pub fill: bool,
    /// Launch sequences: Launch, GroundStationLaunch, igniter on/sequence.
    pub launch: bool,
    /// Single manual valve opens (Nitrogen, Nitrous, PILOT). Off by default:
    /// pad crew work valves by hand next to the vehicle. Valve self-test is
    /// never refused.
    #[serde(default)]
    pub manual_valves: bool,
}

impl Default for Blocks {
    fn default() -> Self {
        Self {
            arming: true,
            fill: true,
            launch: true,
            manual_valves: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    pub enabled: bool,
    pub radius_m: u32,
    /// Hysteresis: a device in range leaves only beyond radius + this margin
    /// (or its location accuracy, whichever is larger).
    pub exit_margin_m: u32,
    pub blocks: Blocks,
    pub stale_policy: StalePolicy,
    /// A participating device with no report for this long is unknown.
    pub heartbeat_timeout_s: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            radius_m: 150,
            exit_margin_m: 30,
            blocks: Blocks::default(),
            stale_policy: StalePolicy::Warn,
            heartbeat_timeout_s: 60,
        }
    }
}

impl Settings {
    fn validate(&self) -> Result<(), String> {
        if !RADIUS_RANGE_M.contains(&self.radius_m) {
            return Err(format!(
                "The radius must be {}–{} m.",
                RADIUS_RANGE_M.start(),
                RADIUS_RANGE_M.end()
            ));
        }
        if !EXIT_MARGIN_RANGE_M.contains(&self.exit_margin_m) {
            return Err(format!(
                "The exit margin must be {}–{} m.",
                EXIT_MARGIN_RANGE_M.start(),
                EXIT_MARGIN_RANGE_M.end()
            ));
        }
        if !HEARTBEAT_TIMEOUT_RANGE_S.contains(&self.heartbeat_timeout_s) {
            return Err(format!(
                "The heartbeat timeout must be {}–{} s.",
                HEARTBEAT_TIMEOUT_RANGE_S.start(),
                HEARTBEAT_TIMEOUT_RANGE_S.end()
            ));
        }
        if self.enabled
            && !(self.blocks.arming
                || self.blocks.fill
                || self.blocks.launch
                || self.blocks.manual_valves)
        {
            return Err("Choose at least one blocked action class, or turn the lock off.".into());
        }
        Ok(())
    }

    fn blocks(&self, class: ActionClass) -> bool {
        match class {
            ActionClass::Arming => self.blocks.arming,
            ActionClass::Fill => self.blocks.fill,
            ActionClass::Launch => self.blocks.launch,
            ActionClass::ManualValves => self.blocks.manual_valves,
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(u64::from(self.heartbeat_timeout_s))
    }

    /// One line per changed field, for the audit log.
    fn diff(&self, next: &Settings) -> Vec<String> {
        let mut out = Vec::new();
        let on_off = |b: bool| if b { "on" } else { "off" };
        if self.enabled != next.enabled {
            out.push(format!("lock {}", on_off(next.enabled)));
        }
        if self.radius_m != next.radius_m {
            out.push(format!("radius {} m -> {} m", self.radius_m, next.radius_m));
        }
        if self.exit_margin_m != next.exit_margin_m {
            out.push(format!(
                "exit margin {} m -> {} m",
                self.exit_margin_m, next.exit_margin_m
            ));
        }
        for (name, before, after) in [
            ("arming", self.blocks.arming, next.blocks.arming),
            ("fill/pressurizing", self.blocks.fill, next.blocks.fill),
            ("launch/ignition", self.blocks.launch, next.blocks.launch),
            (
                "manual valve opens",
                self.blocks.manual_valves,
                next.blocks.manual_valves,
            ),
        ] {
            if before != after {
                out.push(format!("block {name} {}", on_off(after)));
            }
        }
        if self.stale_policy != next.stale_policy {
            out.push(format!(
                "unknown devices {}",
                stale_label(next.stale_policy)
            ));
        }
        if self.heartbeat_timeout_s != next.heartbeat_timeout_s {
            out.push(format!(
                "heartbeat timeout {} s -> {} s",
                self.heartbeat_timeout_s, next.heartbeat_timeout_s
            ));
        }
        out
    }
}

/// The class of a command the lock may refuse, or None (never refused).
/// `opens(name)` says whether a toggle would open its valve / turn its
/// output on now; a toggle that would close or turn off is safing and never
/// refused. Valve self-test (run on the pad with crew nearby), explicit closes, vent, dump, pause, cancel, Abort, Rewind,
/// Reset, Recover and every flight-computer evaluation/abort command are
/// not listed and so never refused.
pub fn classify(name: &str, opens: impl Fn(&str) -> bool) -> Option<ActionClass> {
    match name {
        // Kalman: start starts flight evaluation like Launch does on the FC.
        "Postinit" | "AdvanceFlightState" | "IgtLivePyro" | "KalmanStart" => {
            Some(ActionClass::Arming)
        }
        "StartFill" | "ContinueFillSequence" | "NitrogenTest" | "Turbocharge" => {
            Some(ActionClass::Fill)
        }
        "Nitrogen" | "Nitrous" | "Pilot" => opens(name).then_some(ActionClass::ManualValves),
        "Launch" | "GroundStationLaunch" | "IgniterSequence" => Some(ActionClass::Launch),
        "Igniter" => opens(name).then_some(ActionClass::Launch),
        _ => None,
    }
}

/// `POST /api/proximity/report`. Exactly these fields: anything else
/// (a latitude, a distance) is refused.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// Wire version, 1.
    pub v: u8,
    pub device_id: String,
    pub device_name: String,
    pub platform: Platform,
    pub participating: bool,
    /// Participating: true / false, or null while the device cannot tell
    /// (no location fix, or no reference). Ignored when not participating.
    #[serde(default)]
    pub in_range: Option<bool>,
    #[serde(default)]
    pub accuracy: Option<Accuracy>,
    #[serde(default)]
    pub reference: Option<Reference>,
    /// The device keeps reporting while its app is in the background.
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub opt_out: Option<OptOut>,
    /// Participating with `in_range` null: why the device cannot tell.
    #[serde(default)]
    pub cannot_tell: Option<CannotTell>,
    /// Increments with every report from this device (heartbeat counter).
    pub seq: u64,
    /// The device's clock when it sent the report (informational: freshness
    /// is judged by the station's receive time).
    pub sent_ms: i64,
}

/// The admission refusal for `cmd` as a 409 message, with an audit event
/// and a notification. None when admitted.
pub(crate) fn admission_refusal(
    state: &AppState,
    cmd: &TelemetryCommand,
    actor: Option<&str>,
) -> Option<String> {
    let reason = refusal(state, cmd)?;
    refuse(state, admission_name(cmd)?, actor, reason)
}

/// On an RRLS: refuses a forwarded command by name, judging toggles by the
/// primary's mirrored control state (an unknown position counts as opening;
/// the explicit closes are never refused).
pub(crate) fn rrls_forward_refusal(
    state: &AppState,
    name: &str,
    actor: Option<&str>,
) -> Option<String> {
    state.proximity.blocking(Instant::now())?;
    let policy = state.action_policy_snapshot();
    let opens = |cmd: &str| {
        policy
            .controls
            .iter()
            .find(|c| c.cmd == cmd)
            .and_then(|c| c.actuated)
            != Some(true)
    };
    let reason = refusal_for_name(state, name, opens, Instant::now())?;
    refuse(state, name, actor, reason)
}

/// The automatic Fill -> Armed publication waits while the lock is active
/// (it asks the FC to arm). Nothing else is held or actuated.
pub(crate) fn holds_automatic_arming(state: &AppState) -> bool {
    let Some(blocking) = state.proximity.blocking(Instant::now()) else {
        state.proximity.inner.lock().unwrap().arming_hold_announced = false;
        return false;
    };
    if !blocking.settings.blocks.arming {
        return false;
    }
    let announce = {
        let mut inner = state.proximity.inner.lock().unwrap();
        !std::mem::replace(&mut inner.arming_hold_announced, true)
    };
    if announce {
        crate::web::emit_notification_warning(
            state,
            format!(
                "Automatic Armed is held. {}. It continues when the lock clears.",
                blocking.reason
            ),
        );
    }
    true
}

/// Disables the blocked controls in the action policy with the reason. A
/// control already disabled for another reason keeps that reason, with the
/// lock added. `opens` reads each toggle's direction from the policy itself.
pub(crate) fn project_policy(state: &AppState, policy: &mut crate::sequences::ActionPolicyMsg) {
    let Some(blocking) = state.proximity.blocking(Instant::now()) else {
        return;
    };
    for control in &mut policy.controls {
        let actuated = control.actuated;
        let Some(class) = classify(&control.cmd, |_| actuated != Some(true)) else {
            continue;
        };
        if !blocking.settings.blocks(class) {
            continue;
        }
        if control.enabled {
            control.enabled = false;
            control.blink = crate::sequences::BlinkMode::None;
            control.disabled_reason = Some(format!("{}.", blocking.reason));
        } else {
            let existing = control.disabled_reason.take().unwrap_or_default();
            control.disabled_reason = Some(if existing.is_empty() {
                format!("{}.", blocking.reason)
            } else {
                format!("{existing} Also: {}.", blocking.reason)
            });
        }
    }
}

pub(crate) fn refresh_at(state: &AppState, now: Instant) {
    let mut notices: Vec<(bool, String)> = Vec::new();
    let mut audit_texts: Vec<AuditEvent> = Vec::new();
    let pad = configured_pad(state);
    let pressurized = pressurized_phase(state);
    let (status, active_changed) = {
        let mut inner = state.proximity.inner.lock().unwrap();
        let settings = inner.settings;
        let timeout = settings.timeout();
        // Forget long-silent devices.
        let before = inner.devices.len();
        inner
            .devices
            .retain(|_, d| now.saturating_duration_since(d.last_seen) <= FORGET_AFTER);
        if inner.devices.len() != before {
            log::info!(
                "Proximity lock: forgot {} silent device(s).",
                before - inner.devices.len()
            );
        }
        // Override expiry.
        if inner.override_.as_ref().is_some_and(|o| o.until <= now) {
            let o = inner.override_.take().unwrap();
            let text = format!("Proximity lock override by {} expired.", o.by);
            audit_texts.push(Tracker::record(
                &mut inner,
                AuditKind::OverrideEnded,
                text.clone(),
            ));
            notices.push((false, text));
        }
        let radius = settings.radius_m;
        let mut transitions = Vec::new();
        for device in inner.devices.values_mut() {
            let current = device.state(now, timeout);
            if device.announced == Some(current) {
                continue;
            }
            let previous = device.announced.replace(current);
            let detail = device.unknown_detail(now, timeout);
            transitions.push((
                device.name.clone(),
                device.username.clone(),
                previous,
                current,
                device.opt_out,
                detail,
            ));
        }
        for (name, user, previous, current, opt_out, detail) in transitions {
            let (kind, text) = match current {
                DeviceState::InRange => (
                    AuditKind::EnteredRange,
                    format!("{name} ({user}) entered the {radius} m lockout radius"),
                ),
                DeviceState::OutOfRange if previous.is_none() => (
                    AuditKind::LeftRange,
                    format!("{name} ({user}) is participating, outside {radius} m"),
                ),
                DeviceState::OutOfRange => (
                    AuditKind::LeftRange,
                    format!("{name} ({user}) left the {radius} m lockout radius"),
                ),
                DeviceState::Unknown => (
                    AuditKind::Unknown,
                    format!(
                        "{name} ({user}) position unknown ({})",
                        detail.unwrap_or_else(|| format!(
                            "no report for {} s, or it cannot tell",
                            settings.heartbeat_timeout_s
                        ))
                    ),
                ),
                DeviceState::OptedOut => (
                    AuditKind::OptedOut,
                    format!(
                        "{name} ({user}) is not participating: {}",
                        opt_out.unwrap_or(OptOut::User).label()
                    ),
                ),
            };
            let kind =
                if previous == Some(DeviceState::OptedOut) && current != DeviceState::OptedOut {
                    AuditKind::OptedIn
                } else {
                    kind
                };
            audit_texts.push(Tracker::record(&mut inner, kind, text.clone()));
            if !settings.enabled {
                continue;
            }
            match current {
                DeviceState::InRange => {
                    let loud = pressurized.is_some();
                    let tail = match pressurized {
                        Some(phase) => format!(
                            " while the vehicle may be pressurized ({phase:?}). New arming and pressurizing commands are refused; nothing is actuated automatically, the operation in progress continues under operator control."
                        ),
                        None => ". New arming and pressurizing commands are refused.".into(),
                    };
                    notices.push((loud, format!("Proximity lock: {text}{tail}")));
                }
                DeviceState::Unknown if previous.is_some() => notices.push((
                    pressurized.is_some() && settings.stale_policy == StalePolicy::Block,
                    format!(
                        "Proximity lock: {text}. Unknown devices {}.",
                        match settings.stale_policy {
                            StalePolicy::Warn => "only warn",
                            StalePolicy::Block => "block",
                        }
                    ),
                )),
                _ => {}
            }
        }
        let status = status_of(&inner, now, pad);
        let changed = std::mem::replace(&mut inner.was_active, status.active) != status.active;
        (status, changed)
    };
    for event in &audit_texts {
        log::info!("{}", event.text);
        crate::web::persist_message_db_only(state, event.text.clone());
    }
    for (loud, text) in notices {
        if loud {
            crate::web::emit_warning(state, text.clone());
        }
        crate::web::emit_notification_warning(state, text);
    }
    publish(state, status, active_changed);
}

/// Accepts one device report. `now` is the station's receive time.
pub(crate) fn accept_report(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
    now: Instant,
) -> Result<Status, (StatusCode, String)> {
    let username = principal
        .username
        .clone()
        .filter(|u| !principal.anonymous && !u.is_empty())
        .ok_or_else(|| refusal_body(StatusCode::FORBIDDEN, "Sign in to report proximity."))?;
    let report: Report = serde_json::from_slice(body).map_err(|e| {
        refusal_body(
            StatusCode::BAD_REQUEST,
            format!("Invalid proximity report ({e}). Only the in-range flag is accepted: never coordinates or distances."),
        )
    })?;
    if report.v != 1 {
        return Err(refusal_body(
            StatusCode::BAD_REQUEST,
            "Unsupported proximity report version.",
        ));
    }
    if !valid_device_id(&report.device_id) {
        return Err(refusal_body(
            StatusCode::BAD_REQUEST,
            "device_id must be 1–64 letters, digits, '-' or '_'.",
        ));
    }
    let name =
        clean_name(&report.device_name).map_err(|e| refusal_body(StatusCode::BAD_REQUEST, e))?;
    let key = format!("{}:{}", username.to_lowercase(), report.device_id);
    {
        let mut inner = state.proximity.inner.lock().unwrap();
        if !inner.settings.enabled {
            // Nothing is kept while the station has the lock off.
            inner.devices.clear();
        } else {
            if !inner.devices.contains_key(&key) {
                let lower = username.to_lowercase();
                let mine = inner
                    .devices
                    .values()
                    .filter(|d| d.username.to_lowercase() == lower)
                    .count();
                if mine >= MAX_DEVICES_PER_USER || inner.devices.len() >= MAX_DEVICES {
                    return Err(refusal_body(
                        StatusCode::TOO_MANY_REQUESTS,
                        "Too many proximity devices are registered.",
                    ));
                }
            }
            let device = inner.devices.entry(key).or_insert_with(|| Device {
                username: username.clone(),
                name: name.clone(),
                platform: report.platform,
                participating: false,
                in_range: None,
                accuracy: None,
                reference: None,
                background: false,
                opt_out: None,
                cannot_tell: None,
                last_seen: now,
                last_seen_ms: now_ms(),
                recent: VecDeque::new(),
                announced: None,
            });
            while device
                .recent
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) > RATE_WINDOW)
            {
                device.recent.pop_front();
            }
            if device.recent.len() >= RATE_MAX {
                return Err(refusal_body(
                    StatusCode::TOO_MANY_REQUESTS,
                    format!(
                        "At most {RATE_MAX} proximity reports per {} s per device.",
                        RATE_WINDOW.as_secs()
                    ),
                ));
            }
            device.recent.push_back(now);
            device.name = name;
            device.username = username;
            device.platform = report.platform;
            device.participating = report.participating;
            device.in_range = report.in_range.filter(|_| report.participating);
            device.accuracy = report.accuracy.filter(|_| report.participating);
            device.reference = report.reference.filter(|_| report.participating);
            device.background = report.background;
            device.opt_out = if report.participating {
                None
            } else {
                Some(report.opt_out.unwrap_or(OptOut::User))
            };
            device.cannot_tell = report
                .cannot_tell
                .filter(|_| report.participating && report.in_range.is_none());
            device.last_seen = now;
            device.last_seen_ms = now_ms();
        }
    }
    refresh_at(state, now);
    Ok(state.proximity.status_at(now, configured_pad(state)))
}

pub(crate) fn start_override(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
    now: Instant,
) -> Result<Status, (StatusCode, String)> {
    if principal.anonymous || !principal.is_admin() {
        return Err(refusal_body(
            StatusCode::FORBIDDEN,
            "Only an administrator may override the proximity lock.",
        ));
    }
    let request: OverrideRequest = serde_json::from_slice(body).map_err(|_| {
        refusal_body(
            StatusCode::BAD_REQUEST,
            "Expected {minutes: 1–30, reason: text, confirm: true}.",
        )
    })?;
    if !request.confirm {
        return Err(refusal_body(
            StatusCode::BAD_REQUEST,
            "Confirm the override.",
        ));
    }
    if !OVERRIDE_RANGE_MIN.contains(&request.minutes) {
        return Err(refusal_body(
            StatusCode::BAD_REQUEST,
            "An override lasts 1–30 minutes.",
        ));
    }
    let reason = request.reason.trim().to_owned();
    if reason.chars().count() < 3
        || reason.chars().count() > 200
        || reason.chars().any(char::is_control)
    {
        return Err(refusal_body(
            StatusCode::BAD_REQUEST,
            "Give a reason (3–200 characters).",
        ));
    }
    let actor = principal.username.clone().unwrap_or_default();
    let text = {
        let mut inner = state.proximity.inner.lock().unwrap();
        if !inner.settings.enabled {
            return Err(refusal_body(
                StatusCode::CONFLICT,
                "The proximity lock is off.",
            ));
        }
        let duration = Duration::from_secs(u64::from(request.minutes) * 60);
        inner.override_ = Some(Override {
            by: actor.clone(),
            reason: reason.clone(),
            until: now + duration,
            until_ms: now_ms() + duration.as_millis() as i64,
        });
        let text = format!(
            "Proximity lock OVERRIDDEN by {actor} for {} min: {reason}. Arming and pressurizing are allowed with people in range until it expires or is ended.",
            request.minutes
        );
        Tracker::record(&mut inner, AuditKind::Override, text.clone());
        text
    };
    log::warn!("{text}");
    crate::web::persist_message_db_only(state, text.clone());
    crate::web::emit_warning(state, text.clone());
    crate::web::emit_notification_warning(state, text);
    refresh_at(state, now);
    Ok(state.proximity.status_at(now, configured_pad(state)))
}

/// Ending the override early restores the lock: anyone who may send
/// commands may do it.
pub(crate) fn end_override(
    state: &AppState,
    principal: &AuthPrincipal,
) -> Result<Status, (StatusCode, String)> {
    if principal.anonymous || !principal.permissions.send_commands {
        return Err(refusal_body(
            StatusCode::FORBIDDEN,
            "Command permission is required to end the override.",
        ));
    }
    let actor = principal.username.clone().unwrap_or_default();
    let ended = {
        let mut inner = state.proximity.inner.lock().unwrap();
        inner.override_.take().map(|o| {
            let text = format!("Proximity lock override by {} ended by {actor}.", o.by);
            Tracker::record(&mut inner, AuditKind::OverrideEnded, text.clone());
            text
        })
    };
    if let Some(text) = ended {
        log::info!("{text}");
        crate::web::persist_message_db_only(state, text.clone());
        crate::web::emit_notification_warning(state, text);
    }
    refresh(state);
    Ok(status(state))
}

/// An administrator removes a device (an unknown phone that left).
pub(crate) fn dismiss(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
) -> Result<Status, (StatusCode, String)> {
    if principal.anonymous || !principal.is_admin() {
        return Err(refusal_body(
            StatusCode::FORBIDDEN,
            "Only an administrator may remove a device.",
        ));
    }
    let request: DismissRequest = serde_json::from_slice(body)
        .map_err(|_| refusal_body(StatusCode::BAD_REQUEST, "Expected {id}."))?;
    let actor = principal.username.clone().unwrap_or_default();
    let text = {
        let mut inner = state.proximity.inner.lock().unwrap();
        let key = inner
            .devices
            .keys()
            .find(|key| public_id(key) == request.id)
            .cloned();
        let Some(key) = key else {
            return Err(refusal_body(StatusCode::NOT_FOUND, "No such device."));
        };
        let device = inner.devices.remove(&key).unwrap();
        let text = format!(
            "{} ({}) removed from the proximity lock by {actor}.",
            device.name, device.username
        );
        Tracker::record(&mut inner, AuditKind::Dismissed, text.clone());
        text
    };
    log::info!("{text}");
    crate::web::persist_message_db_only(state, text.clone());
    crate::web::emit_notification_warning(state, text);
    refresh(state);
    Ok(status(state))
}
