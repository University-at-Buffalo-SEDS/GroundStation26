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

/// One setting: any one of `requires` (each a list of needs that must all
/// hold) lets the account change it.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub id: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub requires: &'static [&'static [Need]],
}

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
    },
    // POST /api/auto_zero: command permission and calibration edit.
    Entry {
        id: "auto_zero",
        section: "loadcells",
        label: "Loadcell zero",
        requires: &[&[SendCommands, CalibrationEdit]],
    },
    // POST /api/calibration/kg50_input.
    Entry {
        id: "kg50_input",
        section: "loadcells",
        label: "50 kg input",
        requires: &[&[CalibrationEdit]],
    },
    // POST /api/calibration/kg1000_input.
    Entry {
        id: "kg1000_input",
        section: "loadcells",
        label: "1000 kg input",
        requires: &[&[CalibrationEdit]],
    },
    // POST /api/fill_targets (`fill_source`).
    Entry {
        id: "fill_source",
        section: "loadcells",
        label: "Fill cutoff loadcell",
        requires: &[&[SendCommands]],
    },
    // POST /api/calibration/mcp_vref.
    Entry {
        id: "mcp_vref",
        section: "loadcells",
        label: "DAQ ADC reference",
        requires: &[&[CalibrationEdit]],
    },
    // The Calibration page (capture, fits, save); viewing it needs view access.
    Entry {
        id: "sensor_calibration",
        section: "loadcells",
        label: "Sensor calibration",
        requires: &[&[CalibrationView]],
    },
    // GET/POST /api/gse/config (gse/routes.rs).
    Entry {
        id: "gse_config",
        section: "sequences",
        label: "GSE sequences and limits",
        requires: &[&[SendCommands]],
    },
    // POST /api/actuator/plumbing/settings.
    Entry {
        id: "plumbing_drive",
        section: "sequences",
        label: "Plumbing drive",
        requires: &[&[Command("RetractPlumbing")]],
    },
    // PUT /api/apogee_planner/settings, .ork import, rehearsal.
    Entry {
        id: "apogee_planner_settings",
        section: "flight",
        label: "Apogee planner settings",
        requires: &[&[Admin]],
    },
    // Fetch forecast, compute, apply, calibrate from flights.
    Entry {
        id: "apogee_planner_run",
        section: "flight",
        label: "Apogee planner",
        requires: &[&[SignedIn, SendCommands]],
    },
    // POST /api/flight_plans/run, DELETE /api/flight_plans/{id}.
    Entry {
        id: "flight_sim",
        section: "flight",
        label: "Flight simulations",
        requires: &[&[SignedIn, SendCommands]],
    },
    // PUT /api/los_prediction/settings.
    Entry {
        id: "los_prediction",
        section: "flight",
        label: "Signal loss prediction",
        requires: &[&[Admin]],
    },
    // POST /api/fire_archive/{id}/review, PATCH /api/fire_archive/{id}.
    Entry {
        id: "fire_review",
        section: "flight",
        label: "Fire archive review",
        requires: &[&[Admin]],
    },
    // POST /api/data/delete (and its preview): captures, recordings,
    // simulator runs, fire archive records. No Actions unlock, no command.
    Entry {
        id: "delete_saved_data",
        section: "flight",
        label: "Delete saved data",
        requires: &[&[Admin]],
    },
    // POST /api/mission-settings/resolve: per key, positions need an
    // administrator, calibration keys calibration edit, the rest commands.
    Entry {
        id: "paired_settings",
        section: "network",
        label: "Paired settings",
        requires: &[&[Admin], &[CalibrationEdit], &[SendCommands]],
    },
    // PUT /api/simulator/settings (sim_weather): the weather sources.
    Entry {
        id: "simulator_weather_sources",
        section: "weather",
        label: "Simulator weather sources",
        requires: &[&[SimulatorSettings]],
    },
    // PUT /api/simulator/manual_weather.
    Entry {
        id: "simulator_manual_weather",
        section: "weather",
        label: "Manual weather entry",
        requires: &[&[SimulatorSettings]],
    },
    // POST /api/network_time, POST /api/system/time.
    Entry {
        id: "station_clocks",
        section: "network",
        label: "Station clocks",
        requires: &[&[SetSystemTime]],
    },
    // This device's participation (POST /api/proximity/report).
    Entry {
        id: "proximity_participation",
        section: "safety",
        label: "Proximity lock on this device",
        requires: &[&[SignedIn]],
    },
    // PUT /api/proximity/settings.
    Entry {
        id: "proximity_settings",
        section: "safety",
        label: "Proximity lock settings",
        requires: &[&[Admin]],
    },
    // POST /api/station-modes/prepare and /confirm.
    Entry {
        id: "station_mode",
        section: "mode",
        label: "Operating mode",
        requires: &[&[SignedIn, Command("StationMode")]],
    },
    // POST /api/firmware-sim/control.
    Entry {
        id: "firmware_sim",
        section: "mode",
        label: "Firmware simulation",
        requires: &[&[Admin]],
    },
    // The administration categories, each its own Settings section.
    // /api/admin/users*: accounts, roles, permissions, command lists,
    // calibration access, sign-in, passwords.
    Entry {
        id: "users_and_permissions",
        section: "users",
        label: "Users and permissions",
        requires: &[&[Admin]],
    },
    // /api/station/pairing/*: show (primary) or enter (RRLS) the one-time
    // code, cancel, unpair.
    Entry {
        id: "station_pairing",
        section: "pairing",
        label: "Station pairing",
        requires: &[&[Admin]],
    },
    // /api/pairing/device-codes*: pair extra hardware (the HTFP UI and later
    // kinds) with a code shown here and entered on the device.
    Entry {
        id: "device_pairing",
        section: "pairing",
        label: "Pair extra hardware",
        requires: &[&[Admin]],
    },
    // POST /api/station_positions: stations, pad, FC launch site, rocket.
    Entry {
        id: "station_locations",
        section: "locations",
        label: "Station locations",
        requires: &[&[Admin]],
    },
    // /api/admin/sequence-access.
    Entry {
        id: "sequence_access",
        section: "sequence_access",
        label: "Sequence access",
        requires: &[&[Admin]],
    },
    // /api/admin/physical-panel (and its press test).
    Entry {
        id: "physical_panel",
        section: "physical_panel",
        label: "Physical panel",
        requires: &[&[Admin]],
    },
    // PUT /api/station/motor-prediction (motor_provider/settings.rs).
    Entry {
        id: "motor_grain",
        section: "mission",
        label: "Motor grain",
        requires: &[&[SendCommands]],
    },
    Entry {
        id: "flightforge_motor",
        section: "mission",
        label: "FlightForge motor",
        requires: &[&[SendCommands]],
    },
    // POST /api/system/power: reboot, power off.
    Entry {
        id: "station_power",
        section: "power",
        label: "Station power",
        requires: &[&[Admin]],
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
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccessView {
    pub version: u32,
    pub settings: Vec<SettingView>,
}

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
        });
    }
    AccessView {
        version: 1,
        settings,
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

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(PATH, get(get_access))
}

#[cfg(test)]
mod tests;
