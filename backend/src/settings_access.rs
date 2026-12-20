//! Which Settings > Ground Station controls an account may change
//! (docs/backend/settings-access.md).
//!
//! `GET /api/station/settings/access` (ViewData) serves every station setting
//! the UI shows (its id, the Settings section that holds it, a label, and the
//! permission each write handler enforces) with `editable` for the calling
//! account. The UI shows only the settings marked editable and hides a
//! section left with none: an account never sees a read-only, disabled or
//! "needs permission" copy of a setting it may not change. Administrators may
//! change everything.
//!
//! This list only describes; it grants nothing. Every write handler keeps its
//! own check and still refuses an unauthorised write.
use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use std::sync::Arc;

pub const PATH: &str = "/api/station/settings/access";

/// One permission a write handler checks, in the station's own terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// A signed-in (not anonymous) account.
    SignedIn,
    /// The `send_commands` permission.
    SendCommands,
    /// `send_commands` and the named command in the account's command list.
    Command(&'static str),
    /// Calibration access: view.
    CalibrationView,
    /// Calibration access: edit.
    CalibrationEdit,
    /// The `set_system_time` permission.
    SetSystemTime,
    /// An application administrator.
    Admin,
    /// Simulator settings: the `simulator_settings` permission, or command
    /// permission (which implies it); signed in.
    SimulatorSettings,
}

impl Need {
    /// The served name: `send_commands`, `command:StationMode`, ….
    pub fn name(self) -> String {
        match self {
            Self::SignedIn => "signed_in".into(),
            Self::SendCommands => "send_commands".into(),
            Self::Command(command) => format!("command:{command}"),
            Self::CalibrationView => "calibration_view".into(),
            Self::CalibrationEdit => "calibration_edit".into(),
            Self::SetSystemTime => "set_system_time".into(),
            Self::Admin => "admin".into(),
            Self::SimulatorSettings => "simulator_settings".into(),
        }
    }

    pub fn holds(self, principal: &AuthPrincipal) -> bool {
        match self {
            Self::SignedIn => !principal.anonymous,
            Self::SendCommands => principal.permissions.allows(Permission::SendCommands),
            Self::Command(command) => {
                principal.permissions.allows(Permission::SendCommands)
                    && principal.command_access.allows(command)
            }
            Self::CalibrationView => principal.calibration_access.view,
            Self::CalibrationEdit => principal.calibration_access.edit,
            Self::SetSystemTime => principal.permissions.allows(Permission::SetSystemTime),
            Self::Admin => principal.is_admin(),
            Self::SimulatorSettings => {
                !principal.anonymous && principal.permissions.allows(Permission::SimulatorSettings)
            }
        }
    }
}

/// Whether the UI asks the user to confirm a change before saving it. Every
/// setting declares one (a missing level does not compile). `Required`: the
/// change alters data, calibration, recordings, predictions or anything
/// other users or devices see; the dialog names the setting, the old and new
/// value and `affects`. `None`: a harmless per-device preference, applied at
/// once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confirm {
    Required,
    // No station setting is a per-device preference yet; app-local ones
    // carry their level in the UI's own table.
    #[allow(dead_code)]
    None,
}

/// One setting: any one of `requires` (each a list of needs that must all
/// hold) lets the account change it.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub id: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub requires: &'static [&'static [Need]],
    pub confirm: Confirm,
    /// What a change affects and who sees it (the confirmation dialog's text).
    pub affects: &'static str,
}

use Confirm::Required;
use Need::*;

/// Every station setting the UI shows outside the station parameters (which
/// are added from their own definitions), in display order. Each `requires`
/// mirrors the check of the handler that writes it.
pub const ENTRIES: &[Entry] = &[
    // POST /api/fill_targets.
    Entry {
        id: "fill_targets",
        section: "mission",
        label: "Fill targets",
        requires: &[&[SendCommands]],
        confirm: Required,
        affects: "The mass and pressure targets the station's fill sequence stops at, for every operator.",
    },
    // POST /api/auto_zero: command permission and calibration edit.
    Entry {
        id: "auto_zero",
        section: "loadcells",
        label: "Loadcell zero",
        requires: &[&[SendCommands, CalibrationEdit]],
        confirm: Required,
        affects: "Whether the station zeroes the loadcells before fill and Launch, for every operator.",
    },
    // POST /api/calibration/kg50_input.
    Entry {
        id: "kg50_input",
        section: "loadcells",
        label: "50 kg input",
        requires: &[&[CalibrationEdit]],
        confirm: Required,
        affects: "Which DAQ input the 50 kg loadcell reads; every user's mass readings and the recordings change.",
    },
    // POST /api/calibration/kg1000_input.
    Entry {
        id: "kg1000_input",
        section: "loadcells",
        label: "1000 kg input",
        requires: &[&[CalibrationEdit]],
        confirm: Required,
        affects: "Which DAQ input the 1000 kg loadcell reads; every user's thrust and mass readings and the recordings change.",
    },
    // POST /api/fill_targets (`fill_source`).
    Entry {
        id: "fill_source",
        section: "loadcells",
        label: "Fill cutoff loadcell",
        requires: &[&[SendCommands]],
        confirm: Required,
        affects: "Which loadcell the station's fill cutoff reads, for every operator.",
    },
    // POST /api/calibration/mcp_vref.
    Entry {
        id: "mcp_vref",
        section: "loadcells",
        label: "DAQ ADC reference",
        requires: &[&[CalibrationEdit]],
        confirm: Required,
        affects: "The DAQ ADC reference; every load-cell reading is rescaled and the stored calibrations are converted.",
    },
    // The Calibration page (capture, fits, save); viewing it needs view access.
    Entry {
        id: "sensor_calibration",
        section: "loadcells",
        label: "Sensor calibration",
        requires: &[&[CalibrationView]],
        confirm: Required,
        affects: "Sensor calibrations; every user's readings, the fill cutoff and the recordings use them.",
    },
    // GET/POST /api/gse/config (gse/routes.rs).
    Entry {
        id: "gse_config",
        section: "sequences",
        label: "GSE sequences and limits",
        requires: &[&[SendCommands]],
        confirm: Required,
        affects: "The GSE sequence steps and limits the station uses for the next fill, for every operator.",
    },
    // POST /api/actuator/plumbing/settings.
    Entry {
        id: "plumbing_drive",
        section: "sequences",
        label: "Plumbing drive",
        requires: &[&[Command("RetractPlumbing")]],
        confirm: Required,
        affects: "How the Actuator Board drives the plumbing retraction, for every operator.",
    },
    // PUT /api/apogee_planner/settings, .ork import, rehearsal.
    Entry {
        id: "apogee_planner_settings",
        section: "flight",
        label: "Apogee planner settings",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "The apogee planner's inputs; every user's predictions change.",
    },
    // Fetch forecast, compute, apply, calibrate from flights.
    Entry {
        id: "apogee_planner_run",
        section: "flight",
        label: "Apogee planner",
        requires: &[&[SignedIn, SendCommands]],
        confirm: Required,
        affects: "The planner's forecast and plan, shared with every user.",
    },
    // POST /api/flight_plans/run, DELETE /api/flight_plans/{id}.
    Entry {
        id: "flight_sim",
        section: "flight",
        label: "Flight simulations",
        requires: &[&[SignedIn, SendCommands]],
        confirm: Required,
        affects: "The station's stored flight simulations, shared with every user.",
    },
    // PUT /api/los_prediction/settings.
    Entry {
        id: "los_prediction",
        section: "flight",
        label: "Signal loss prediction",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "The signal loss prediction every user sees.",
    },
    // POST /api/fire_archive/{id}/review, PATCH /api/fire_archive/{id}.
    Entry {
        id: "fire_review",
        section: "flight",
        label: "Fire archive review",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Whether a fire is accepted into the archive that predictions and every user read.",
    },
    // PUT /api/flight_review/recording/{id}/oscillation/settings and
    // .../oscillation/runs (PUT, DELETE): the load-cell FFT analysis' window,
    // filter and saved custom FFT runs for one recording.
    Entry {
        id: "loadcell_oscillation",
        section: "flight",
        label: "Load-cell FFT filter and runs",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "The saved window, filter and custom FFT runs of a recording's load-cell FFT analysis, which every user sees and its exports carry. The recorded samples are never changed.",
    },
    // POST /api/data/delete (and its preview): captures, recordings,
    // simulator runs, fire archive records. No Actions unlock, no command.
    Entry {
        id: "delete_saved_data",
        section: "flight",
        label: "Delete saved data",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Deletes saved captures, recordings, simulator runs or fire archive records for every user; they cannot be restored.",
    },
    // POST /api/mission-settings/resolve: per key, positions need an
    // administrator, calibration keys calibration edit, the rest commands.
    Entry {
        id: "paired_settings",
        section: "network",
        label: "Paired settings",
        requires: &[&[Admin], &[CalibrationEdit], &[SendCommands]],
        confirm: Required,
        affects: "Which value the paired stations keep; both stations and their users change.",
    },
    // PUT /api/simulator/settings (sim_weather): the weather sources.
    Entry {
        id: "simulator_weather_sources",
        section: "weather",
        label: "Simulator weather sources",
        requires: &[&[SimulatorSettings]],
        confirm: Required,
        affects: "Where the station's simulator takes its weather; every user's predictions change.",
    },
    // PUT /api/simulator/manual_weather.
    Entry {
        id: "simulator_manual_weather",
        section: "weather",
        label: "Manual weather entry",
        requires: &[&[SimulatorSettings]],
        confirm: Required,
        affects: "The manual weather the station's simulator uses; every user's predictions change.",
    },
    // POST /api/network_time, POST /api/system/time.
    Entry {
        id: "station_clocks",
        section: "network",
        label: "Station clocks",
        requires: &[&[SetSystemTime]],
        confirm: Required,
        affects: "The station's clocks; every timestamp, recording and countdown follows them.",
    },
    // This device's participation (POST /api/proximity/report).
    Entry {
        id: "proximity_participation",
        section: "safety",
        label: "Proximity lock on this device",
        requires: &[&[SignedIn]],
        confirm: Required,
        affects: "Whether this device takes part in the station's proximity safety lock.",
    },
    // PUT /api/proximity/settings.
    Entry {
        id: "proximity_settings",
        section: "safety",
        label: "Proximity lock settings",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "The station's proximity safety lock for every device.",
    },
    // POST /api/station-modes/prepare and /confirm.
    Entry {
        id: "station_mode",
        section: "mode",
        label: "Operating mode",
        requires: &[&[SignedIn, Command("StationMode")]],
        confirm: Required,
        affects: "The station's operating mode for every user; the station may restart.",
    },
    // POST /api/firmware-sim/control.
    Entry {
        id: "firmware_sim",
        section: "mode",
        label: "Firmware simulation",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Whether the station runs against simulated boards, for every user.",
    },
    // The administration categories, each its own Settings section.
    // /api/admin/users*: accounts, roles, permissions, command lists,
    // calibration access, sign-in, passwords.
    Entry {
        id: "users_and_permissions",
        section: "users",
        label: "Users and permissions",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Accounts and what each user may see and change.",
    },
    // /api/station/pairing/*: show (primary) or enter (RRLS) the one-time
    // code, cancel, unpair.
    Entry {
        id: "station_pairing",
        section: "pairing",
        label: "Station pairing",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Which stations are paired and share settings.",
    },
    // /api/pairing/device-codes*: pair extra hardware (the HTFP UI and later
    // kinds) with a code shown here and entered on the device.
    Entry {
        id: "device_pairing",
        section: "pairing",
        label: "Pair extra hardware",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Which extra hardware may send data to the station.",
    },
    // POST /api/station_positions: stations, pad, FC launch site, rocket.
    Entry {
        id: "station_locations",
        section: "locations",
        label: "Station locations",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Station, pad and rocket positions every user's map, antenna and predictions use.",
    },
    // /api/admin/sequence-access.
    Entry {
        id: "sequence_access",
        section: "sequence_access",
        label: "Sequence access",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Who may run each sequence.",
    },
    // /api/admin/physical-panel (and its press test).
    Entry {
        id: "physical_panel",
        section: "physical_panel",
        label: "Physical panel",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "The physical panel's buttons and what they do.",
    },
    // PUT /api/station/motor-prediction (motor_provider/settings.rs).
    Entry {
        id: "motor_grain",
        section: "mission",
        label: "Motor grain",
        requires: &[&[SendCommands]],
        confirm: Required,
        affects: "The motor grain the station's predictions use, for every user.",
    },
    Entry {
        id: "flightforge_motor",
        section: "mission",
        label: "FlightForge motor",
        requires: &[&[SendCommands]],
        confirm: Required,
        affects: "The FlightForge motor the station's predictions use, for every user.",
    },
    // POST /api/system/power: reboot, power off.
    Entry {
        id: "station_power",
        section: "power",
        label: "Station power",
        requires: &[&[Admin]],
        confirm: Required,
        affects: "Reboots or powers off the station for every user.",
    },
];

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SettingView {
    pub id: String,
    pub section: String,
    pub label: String,
    /// Any one inner list, all of its needs together.
    pub requires: Vec<Vec<String>>,
    /// Whether this account may change it.
    pub editable: bool,
    /// `required` or `none`: whether the UI confirms a change first.
    pub confirm: Confirm,
    /// What a change affects (shown in the confirmation dialog).
    pub affects: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccessView {
    pub version: u32,
    pub settings: Vec<SettingView>,
    /// The app-local settings (`app:<id>`) whose confirmed change the
    /// station audits: [`APP_SETTINGS`].
    pub app_settings: Vec<String>,
}

/// The app-local settings (kept on the device) that ask first; the UI's
/// own table declares them `required`. A confirmation for any other
/// `app:` id is refused (400).
pub const APP_SETTINGS: &[&str] = &[
    "app:account.device_name",
    "app:alerts.shared_dismiss_opt_out",
];

fn allows(requires: &[&[Need]], principal: &AuthPrincipal) -> bool {
    principal.is_admin()
        || requires
            .iter()
            .any(|all| all.iter().all(|need| need.holds(principal)))
}

/// The whole list for one account: the entries above, then each station
/// parameter (`parameter:<id>`) under its own section and edit rule.
pub fn view(principal: &AuthPrincipal) -> AccessView {
    let mut settings: Vec<SettingView> = ENTRIES
        .iter()
        .map(|entry| SettingView {
            id: entry.id.into(),
            section: entry.section.into(),
            label: entry.label.into(),
            requires: entry
                .requires
                .iter()
                .map(|all| all.iter().map(|need| need.name()).collect())
                .collect(),
            editable: allows(entry.requires, principal),
            confirm: entry.confirm,
            affects: entry.affects.into(),
        })
        .collect();
    for definition in crate::station_parameters::DEFINITIONS {
        let needs = definition.edit.needs();
        settings.push(SettingView {
            id: format!("parameter:{}", definition.id),
            section: definition.section.into(),
            label: definition.label.into(),
            requires: vec![needs.iter().map(|need| need.name()).collect()],
            editable: allows(&[needs], principal),
            confirm: definition.confirm,
            affects: definition.affects.into(),
        });
    }
    AccessView {
        version: 2,
        settings,
        app_settings: APP_SETTINGS.iter().map(|id| (*id).to_owned()).collect(),
    }
}

async fn get_access(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(view(&principal)),
        )
            .into_response(),
        Err(response) => response,
    }
}

/// `POST` a confirmed setting change here after the confirmation dialog:
/// the station writes one audit row (user, device, old and new value).
pub const CONFIRMATIONS_PATH: &str = "/api/station/settings/confirmations";
const MAX_SETTING_LEN: usize = 100;
const MAX_VALUE_LEN: usize = 200;

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct ConfirmationRequest {
    pub setting: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub device: String,
}

/// The audit text for a confirmed change, or why it is refused. Audit only:
/// it grants nothing and refuses nothing but this row. A station setting
/// needs the account's permission to change it; an app-local setting
/// (`app:<id>`) any signed-in account.
pub fn confirmation_text(
    principal: &AuthPrincipal,
    request: &ConfirmationRequest,
) -> Result<String, (axum::http::StatusCode, &'static str)> {
    use axum::http::StatusCode;
    if principal.anonymous {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Sign in to confirm a setting change.",
        ));
    }
    // One line each: control characters (newlines included) become spaces.
    let [setting, from, to, device] = [
        &request.setting,
        &request.from,
        &request.to,
        &request.device,
    ]
    .map(|v| one_line(v));
    let [setting, from, to, device] = [&setting, &from, &to, &device].map(|v| v.as_str());
    if setting.is_empty()
        || setting.chars().count() > MAX_SETTING_LEN
        || [from, to, device]
            .iter()
            .any(|v| v.chars().count() > MAX_VALUE_LEN)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Setting or value is empty or too long.",
        ));
    }
    let label = if setting.starts_with("app:") {
        if !APP_SETTINGS.contains(&setting) {
            return Err((StatusCode::BAD_REQUEST, "Unknown setting."));
        }
        setting.to_string()
    } else {
        let row = view(principal)
            .settings
            .into_iter()
            .find(|row| row.id == setting)
            .ok_or((StatusCode::BAD_REQUEST, "Unknown setting."))?;
        if !row.editable {
            return Err((
                StatusCode::FORBIDDEN,
                "This account may not change this setting.",
            ));
        }
        row.label
    };
    let user = principal
        .username
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "unknown user".into());
    let device = if device.is_empty() {
        "an unnamed device"
    } else {
        device
    };
    Ok(format!(
        "Setting change confirmed: {label} {from} -> {to} by {user} on {device}."
    ))
}

fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Accepted confirmations per user per minute; more are refused (429).
const CONFIRMATIONS_PER_MINUTE: usize = 10;

/// Each user's accepted confirmation times in the last minute.
static RECENT: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>,
    >,
> = std::sync::LazyLock::new(Default::default);

/// Whether `user` may log one more confirmation at `now` (and counts it).
pub(crate) fn throttle_allows(
    recent: &mut std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>,
    user: &str,
    now: std::time::Instant,
) -> bool {
    let minute = std::time::Duration::from_secs(60);
    recent.retain(|_, times| {
        while times
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= minute)
        {
            times.pop_front();
        }
        !times.is_empty()
    });
    let times = recent.entry(user.to_owned()).or_default();
    if times.len() >= CONFIRMATIONS_PER_MINUTE {
        return false;
    }
    times.push_back(now);
    true
}

/// Whether the shared DB queue has room for an audit row: audit rows use
/// at most half of it, so flight state, calibration and other writes are
/// never crowded out by them.
pub(crate) fn audit_queue_has_room<T>(tx: &tokio::sync::mpsc::Sender<T>) -> bool {
    tx.capacity() * 2 > tx.max_capacity()
}

async fn post_confirmation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<ConfirmationRequest>,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    record_confirmation(&state, &principal, &request)
}

pub(crate) fn record_confirmation(
    state: &AppState,
    principal: &AuthPrincipal,
    request: &ConfirmationRequest,
) -> Response {
    use axum::http::StatusCode;
    let text = match confirmation_text(principal, request) {
        Ok(text) => text,
        Err((status, text)) => return (status, text).into_response(),
    };
    let user = principal.username.clone().unwrap_or_default();
    let allowed = throttle_allows(
        &mut RECENT.lock().unwrap_or_else(|e| e.into_inner()),
        &user,
        std::time::Instant::now(),
    );
    if !allowed {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many setting confirmations; try again in a minute.",
        )
            .into_response();
    }
    log::info!("{text}");
    if !audit_queue_has_room(&state.db_queue_tx) {
        // The audit row gives way; the log line above stays.
        log::warn!("audit row not stored: the database queue is busy");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "The station is busy; the confirmation was logged but not stored.",
        )
            .into_response();
    }
    crate::web::persist_message_db_only(state, text);
    StatusCode::NO_CONTENT.into_response()
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(PATH, get(get_access))
        .route(CONFIRMATIONS_PATH, axum::routing::post(post_confirmation))
}

#[cfg(test)]
mod tests;
