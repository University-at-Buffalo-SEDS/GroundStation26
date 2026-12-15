//! Watch companion direct link (Seds-Ground-Station-Frontend
//! docs/watch-companion.md). While the phone app is suspended the watch reads
//! a compact status here and sends its opted-in page actions with a scoped
//! watch token issued to the signed-in phone:
//!
//! * `GET  /api/watch/status`  compact, read-only status for the watch (the
//!   same item/target content the phone publishes to it);
//! * `GET  /api/watch/actions` the commands the signed-in account may put on
//!   the watch (watch-eligible and permitted), in Actions-tab order with
//!   their confirmation text, and the default watch dashboard;
//! * `POST /api/auth/watch-token` and `/api/auth/watch-token/revoke` issue and
//!   revoke the watch token (phone session only).
//!
//! Commands from a watch use the ordinary `POST /api/command` with the watch
//! token, so they pass exactly the same authorization, action policy and
//! admission as the phone. Besides those, a watch token may only read map
//! tiles (`GET /tiles/{z}/{x}/{y}.jpg`, the compass map background), send a
//! proximity-lock flag (`POST /api/proximity/report`, no coordinates) and log
//! itself out; it reaches no other endpoint.
use crate::auth::{AuthFailure, Permission, WatchTokenGrant};
use crate::state::AppState;
use crate::web::{authorize_headers, bearer_token_from_headers};
use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const STATUS_PATH: &str = "/api/watch/status";
pub const ACTIONS_PATH: &str = "/api/watch/actions";
const PROTOCOL_VERSION: u32 = 1;
const LINK_TIMEOUT_S: u64 = 15;
/// Action buttons one watch page may carry.
pub const MAX_ACTIONS_PER_PAGE: usize = 2;

/// Launch- and pyro-class commands that are nevertheless offered on the
/// watch. Empty: nothing that can fire a pyro channel or start a launch may
/// be put on a watch page. Adding a name here is the explicit "watch-safe"
/// mark; the action policy and admission still apply to every press.
pub const WATCH_SAFE_OVERRIDES: &[&str] = &[];

/// Why a command is never offered on the watch, or None when it may be.
pub fn excluded_reason(cmd: &str) -> Option<&'static str> {
    use crate::sequences::{ControlSection, control_section};
    match cmd {
        "Launch"
        | "GroundStationLaunch"
        | "ResetLaunchLatch"
        | "TogglePhysicalLaunchMode"
        | "ToggleLaunchInterlock" => {
            return Some("Launch-class actions are not offered on the watch.");
        }
        "Igniter" | "IgniterSequence" | "DeployParachute" | "ExpandParachute" => {
            return Some("Pyro actions are not offered on the watch.");
        }
        // An HTTP action with its own confirmation flow, not /api/command.
        "RecoverStation" => return Some("Recover station needs the full app."),
        // Ticketed, typed confirmation in the full app (POST /api/igt/...).
        "IgtEnter" | "IgtThrust" => {
            return Some("Ground-test entry (its pyros live) needs the full app.");
        }
        "RadioRejectTest" => return Some("The radio test needs the full app."),
        "StartFillDumpTest" | "OpenDumpForTest" | "EndFillDumpTest" => {
            return Some("The fill and dump test runs from the full app's Sequences tab.");
        }
        _ => {}
    }
    match control_section(cmd) {
        None => Some("Not an Actions-tab command."),
        Some(ControlSection::Testing) => Some("HITL bench controls stay in the full app."),
        Some(_) => None,
    }
}

/// May this command be put on a watch page and sent with a watch token?
pub fn command_watch_eligible(cmd: &str) -> bool {
    WATCH_SAFE_OVERRIDES.contains(&cmd) || excluded_reason(cmd).is_none()
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(STATUS_PATH, get(get_status))
        .route(ACTIONS_PATH, get(get_actions))
        .route("/api/auth/watch-token", post(issue_token))
        .route("/api/auth/watch-token/revoke", post(revoke_tokens))
}

/// Voice chat for a watch token granted voice (`voice` in the token request).
/// The socket authenticates in its first message; `voice.rs` refuses a watch
/// token without the voice grant.
pub const VOICE_WS_PATH: &str = "/api/voice/ws";
pub const VOICE_STATUS_PATH: &str = "/api/voice/status";

/// Endpoints a watch token may reach. Everything else answers 403, whatever
/// permission the endpoint itself asks for (including the WebSocket, which
/// takes its token from the query string).
fn watch_token_allowed(method: &Method, path: &str) -> bool {
    matches!(
        (method.as_str(), path),
        ("GET", STATUS_PATH)
            | ("GET", VOICE_WS_PATH)
            | ("GET", VOICE_STATUS_PATH)
            | ("POST", "/api/command")
            | ("POST", "/api/auth/logout")
            | ("POST", "/api/proximity/report")
    ) || (method == Method::GET && is_tile_path(path))
}

/// `/tiles/{z}/{x}/{y}` or `/tiles/{z}/{x}/{y}.jpg` with decimal indices:
/// the read-only map tiles the watch compass draws under its arrow.
fn is_tile_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/tiles/") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    let digits = |s: &str| (1..=9).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    parts.len() == 3
        && digits(parts[0])
        && digits(parts[1])
        && digits(parts[2].strip_suffix(".jpg").unwrap_or(parts[2]))
}

fn query_token(query: Option<&str>) -> Option<String> {
    query?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "token")
        .map(|(_, value)| value.replace("%2E", ".").replace("%2e", "."))
}

/// Router layer: confines watch tokens to [`watch_token_allowed`].
pub async fn scope_watch_tokens(request: Request, next: Next) -> Response {
    let header_token =
        bearer_token_from_headers(request.headers()).is_some_and(crate::auth::is_watch_token);
    let query_watch = query_token(request.uri().query())
        .as_deref()
        .is_some_and(crate::auth::is_watch_token);
    if (header_token || query_watch)
        && (query_watch || !watch_token_allowed(request.method(), request.uri().path()))
    {
        return (
            StatusCode::FORBIDDEN,
            "A watch token can only read the watch status and map tiles, join voice chat and send its page actions.",
        )
            .into_response();
    }
    next.run(request).await
}

fn auth_failure(err: AuthFailure) -> Response {
    match err {
        AuthFailure::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg).into_response(),
        AuthFailure::Forbidden(msg) => (StatusCode::FORBIDDEN, msg).into_response(),
        AuthFailure::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Tokens

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueRequest {
    device_id: String,
    #[serde(default)]
    commands: Vec<String>,
    /// Ask for voice chat; granted only with the voice transmit permission.
    #[serde(default)]
    voice: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RevokeRequest {
    #[serde(default)]
    device_id: Option<String>,
}

#[derive(Serialize)]
struct Revoked {
    revoked: u64,
}

/// A signed-in phone session (never a watch token) issues the watch token.
async fn issue_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<IssueRequest>,
) -> Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let Some(parent) = bearer_token_from_headers(&headers) else {
        return (StatusCode::UNAUTHORIZED, "authentication required").into_response();
    };
    match state
        .auth
        .issue_watch_token(
            &state.auth_db,
            parent,
            &principal,
            &request.device_id,
            &request.commands,
            request.voice,
            command_watch_eligible,
        )
        .await
    {
        Ok(grant) => {
            log::info!(
                "Watch token issued to {} for device {} ({} commands, voice {})",
                principal.username.as_deref().unwrap_or("?"),
                grant.device_id,
                grant.commands.len(),
                grant.voice
            );
            Json::<WatchTokenGrant>(grant).into_response()
        }
        Err(err) => auth_failure(err),
    }
}

async fn revoke_tokens(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Option<Json<RevokeRequest>>,
) -> Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let Some(username) = principal
        .username
        .as_deref()
        .filter(|_| !principal.anonymous)
    else {
        return (StatusCode::FORBIDDEN, "sign in to manage watch tokens").into_response();
    };
    let request = body.map(|Json(r)| r).unwrap_or_default();
    match state
        .auth
        .revoke_watch_tokens(&state.auth_db, username, request.device_id.as_deref())
        .await
    {
        Ok(revoked) => Json(Revoked { revoked }).into_response(),
        Err(err) => auth_failure(err),
    }
}

// ---------------------------------------------------------------------------
// Action catalog

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogAction {
    pub cmd: String,
    pub label: String,
    pub section: Option<crate::sequences::ControlSection>,
    /// The section's operator label (the watch's Actions header).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section_label: Option<&'static str>,
    /// The button's colour role ([`crate::sequences::control_role`]), so a
    /// watch reading this list directly tints its tiles like the phone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// Never needs the hold-to-confirm gesture; always admitted.
    pub abort: bool,
    /// Explicitly marked watch-safe in [`WATCH_SAFE_OVERRIDES`] although its
    /// class (Launch, pyro, bench) is normally excluded. The phone refuses a
    /// Launch/pyro action without this mark.
    pub watch_safe: bool,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The layout's confirmation for this command (`actions_tab.actions[].confirm`),
    /// shown by the watch in its confirm step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm: Option<crate::layout::ActionConfirm>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ExcludedAction {
    pub cmd: String,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ActionCatalog {
    pub actions: Vec<CatalogAction>,
    pub excluded: Vec<ExcludedAction>,
    pub max_per_page: usize,
    /// The watch dashboard a user gets until they arrange their own.
    pub dashboard: DashboardDefault,
}

/// Default highlights of the watch dashboard: watch item ids (the registry
/// below) and commands from `actions`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DashboardDefault {
    pub items: Vec<&'static str>,
    pub actions: Vec<String>,
}

/// Dashboard data highlighted by default: propulsion for a test fire (no
/// flight), flight and propulsion otherwise.
pub fn dashboard_items(test_fire: bool) -> Vec<&'static str> {
    if test_fire {
        vec![
            "tank_pressure",
            "chamber_pressure",
            "loadcell_mass",
            "fill_percent",
        ]
    } else {
        vec!["altitude", "velocity", "tank_pressure", "loadcell_mass"]
    }
}

/// Dashboard actions highlighted by default (when the account may send them).
pub const DASHBOARD_ACTIONS: &[&str] = &["Abort"];

/// Operator labels of watch-eligible commands the served layout does not
/// list (the layout labels the rest). A button never shows a raw command
/// name: anything not here falls back to [`readable_command`].
pub const UNLISTED_LABELS: &[(&str, &str)] = &[
    ("ContinueFillSequence", "Continue fill"),
    ("NitrogenClose", "Close nitrogen"),
    ("NitrousClose", "Close nitrous"),
    ("AutoColdFlow", "Auto cold flow"),
];

/// The catalog label of a command the layout does not label.
pub fn catalog_label(cmd: &str) -> String {
    UNLISTED_LABELS
        .iter()
        .find(|(c, _)| *c == cmd)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| readable_command(cmd))
}

/// The button label of `cmd`: the layout's (`layout_label`) unless it is
/// missing, blank or the command name itself, else [`catalog_label`].
pub fn watch_label(cmd: &str, layout_label: Option<&str>) -> String {
    layout_label
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != cmd)
        .map(str::to_string)
        .unwrap_or_else(|| catalog_label(cmd))
}

/// `ReinitIMU` -> `Reinit IMU`: words split at case changes (an acronym
/// stays one word), `_` and `-`; the first word capitalised, later ones
/// lower case unless all capitals; a trailing "Sequence" dropped when two or
/// more words remain. The phone and watch apps apply the same rule to a
/// label that is missing (their `action_label` vectors).
pub fn readable_command(cmd: &str) -> String {
    let cmd = cmd.trim();
    if cmd.contains(char::is_whitespace) {
        return cmd.to_string();
    }
    let chars: Vec<char> = cmd.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '_' || ch == '-' {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let prev = cur.chars().last().filter(|_| ch.is_uppercase());
        let next_lower = chars.get(i + 1).is_some_and(|c| c.is_lowercase());
        if prev.is_some_and(|p| {
            p.is_lowercase() || p.is_ascii_digit() || (p.is_uppercase() && next_lower)
        }) {
            words.push(std::mem::take(&mut cur));
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    if words.len() >= 3
        && words
            .last()
            .is_some_and(|w| w.eq_ignore_ascii_case("sequence"))
    {
        words.pop();
    }
    let text = words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let acronym = w.chars().any(char::is_alphabetic) && !w.chars().any(char::is_lowercase);
            if i == 0 {
                let mut c = w.chars();
                c.next()
                    .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                    .unwrap_or_default()
            } else if acronym {
                w.clone()
            } else {
                w.to_lowercase()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        cmd.to_string()
    } else {
        text
    }
}

/// One Actions-tab entry of the served layout: command, label, confirmation.
pub type LayoutAction = (String, String, Option<crate::layout::ActionConfirm>);

/// The commands of this station mode that may go on the watch for an
/// account allowed to send `allowed`, with the current policy state, in the
/// layout's Actions-tab order (commands the layout does not list follow in
/// catalog order) with the layout's labels and confirmations.
pub fn action_catalog(
    commands: &[&str],
    allowed: impl Fn(&str) -> bool,
    policy: &crate::sequences::ActionPolicyMsg,
    layout: &[LayoutAction],
    dashboard_items: Vec<&'static str>,
) -> ActionCatalog {
    let position = |cmd: &str| {
        layout
            .iter()
            .position(|(c, _, _)| c == cmd)
            .unwrap_or(usize::MAX)
    };
    let mut ordered: Vec<&str> = commands.to_vec();
    // Stable: same-position (unlisted) commands keep catalog order.
    ordered.sort_by_key(|cmd| position(cmd));
    let mut actions = Vec::new();
    let mut excluded = Vec::new();
    for cmd in ordered {
        if !command_watch_eligible(cmd) {
            if let Some(reason) = excluded_reason(cmd) {
                excluded.push(ExcludedAction {
                    cmd: cmd.to_string(),
                    reason,
                });
            }
            continue;
        }
        if !allowed(cmd) {
            continue;
        }
        let state = action_state(cmd, policy);
        let entry = layout.iter().find(|(c, _, _)| c == cmd);
        actions.push(CatalogAction {
            cmd: cmd.to_string(),
            label: watch_label(cmd, entry.map(|(_, label, _)| label.as_str())),
            section: crate::sequences::control_section(cmd),
            section_label: crate::sequences::control_section(cmd).map(|s| s.label()),
            role: crate::sequences::control_role(cmd),
            abort: cmd == "Abort",
            watch_safe: WATCH_SAFE_OVERRIDES.contains(&cmd),
            enabled: state.enabled,
            reason: state.reason,
            confirm: entry.and_then(|(_, _, confirm)| confirm.clone()),
        });
    }
    let dashboard = DashboardDefault {
        items: dashboard_items,
        actions: DASHBOARD_ACTIONS
            .iter()
            .filter(|cmd| actions.iter().any(|a| a.cmd == **cmd))
            .map(|cmd| cmd.to_string())
            .collect(),
    };
    ActionCatalog {
        actions,
        excluded,
        max_per_page: MAX_ACTIONS_PER_PAGE,
        dashboard,
    }
}

/// The commands the watch catalog considers: every button of the served
/// Actions tab that `POST /api/command` accepts in this mode (`accepted`),
/// then the station's own command catalog (`station`). The Actions tab also
/// carries the GSE sequence buttons (Start fill, Valve self-test, ...),
/// which are not in the umbilical command catalog; leaving them out made
/// the phone show them as "Not permitted for your account" to an admin.
pub fn catalog_commands(
    layout: &[LayoutAction],
    station: &[&str],
    accepted: &[&str],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let listed = layout
        .iter()
        .map(|(cmd, _, _)| cmd.as_str())
        .filter(|cmd| accepted.contains(cmd));
    for cmd in listed.chain(station.iter().copied()) {
        if !out.iter().any(|c| c == cmd) {
            out.push(cmd.to_string());
        }
    }
    out
}

async fn get_actions(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    crate::sequences::refresh_action_policy_now(&state);
    let policy = state.action_policy_snapshot();
    let layout: Vec<LayoutAction> = crate::layout::load_layout()
        .map(|layout| {
            layout
                .actions_tab
                .actions
                .into_iter()
                .map(|a| (a.cmd, a.label, a.confirm))
                .collect()
        })
        .unwrap_or_default();
    let commands = catalog_commands(
        &layout,
        &crate::sequences::all_command_names(),
        crate::types::client_command_names(crate::runtime_mode::current()),
    );
    let commands: Vec<&str> = commands.iter().map(String::as_str).collect();
    Json(action_catalog(
        &commands,
        |cmd| principal.allows_command_name(cmd),
        &policy,
        &layout,
        dashboard_items(crate::runtime_mode::is_test_fire()),
    ))
    .into_response()
}

// ---------------------------------------------------------------------------
// Status

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ActionState {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The control's output is confirmed on/open (`actuated`), so a watch
    /// on the direct link lights the button like the phone does. Absent
    /// when not.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub active: bool,
}

/// The GS's own enable state for one control. Abort is always pressable:
/// the GS admits a manual Abort under every policy.
pub fn action_state(cmd: &str, policy: &crate::sequences::ActionPolicyMsg) -> ActionState {
    if cmd == "Abort" {
        return ActionState {
            enabled: true,
            ..ActionState::default()
        };
    }
    let control = policy.controls.iter().find(|c| c.cmd == cmd);
    let active = control.is_some_and(|c| c.actuated == Some(true));
    let enabled = policy.software_buttons_enabled && control.is_some_and(|c| c.enabled);
    let reason = if enabled {
        None
    } else {
        Some(
            control
                .and_then(|c| c.disabled_reason.clone())
                .unwrap_or_else(|| {
                    if control.is_none() {
                        "Not available in this station mode.".to_string()
                    } else {
                        "Software controls are disabled by GroundStation.".to_string()
                    }
                }),
        )
    };
    ActionState {
        enabled,
        reason,
        active,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Quantity {
    Length,
    Speed,
    Pressure(&'static str),
    Mass,
    Percent,
    Voltage,
    Count,
}

impl Quantity {
    fn display(self, value: f64, metric: bool) -> (f64, &'static str) {
        match self {
            Quantity::Length if metric => (value, "m"),
            Quantity::Length => (value / 0.3048, "ft"),
            Quantity::Speed if metric => (value, "m/s"),
            Quantity::Speed => (value / 0.3048, "ft/s"),
            Quantity::Pressure(unit) => (value, unit),
            Quantity::Mass => (value, "kg"),
            Quantity::Percent => (value, "%"),
            Quantity::Voltage => (value, "V"),
            Quantity::Count => (value, ""),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Source {
    FlightState,
    LaunchClock,
    StationLink,
    Boards,
    RocketFixAge,
    Telemetry {
        channels: &'static [(&'static str, Option<&'static str>, usize)],
        quantity: Quantity,
        precision: usize,
        stale_after_ms: i64,
    },
}

struct ItemDef {
    id: &'static str,
    label: &'static str,
    source: Source,
}

const FAST: i64 = 10_000;

/// Mirror of the phone registry
/// (Seds-Ground-Station-Frontend src/telemetry_dashboard/watch_companion/registry.rs):
/// same ids, labels, channels, units, precision and staleness, so a page
/// renders the same whether the watch reads the phone or this endpoint.
const ITEMS: &[ItemDef] = &[
    ItemDef {
        id: "flight_state",
        label: "State",
        source: Source::FlightState,
    },
    ItemDef {
        id: "t_clock",
        label: "T-clock",
        source: Source::LaunchClock,
    },
    ItemDef {
        id: "altitude",
        label: "Altitude",
        source: Source::Telemetry {
            channels: &[
                ("ASCENT_STATE", None, 4),
                ("DESCENT_STATE", None, 2),
                (
                    "BAROMETER_DATA",
                    None,
                    crate::telemetry_schema::baro::ALTITUDE_M,
                ),
            ],
            quantity: Quantity::Length,
            precision: 0,
            stale_after_ms: FAST,
        },
    },
    ItemDef {
        id: "velocity",
        label: "Velocity",
        source: Source::Telemetry {
            channels: &[("ASCENT_STATE", None, 5), ("DESCENT_STATE", None, 3)],
            quantity: Quantity::Speed,
            precision: 1,
            stale_after_ms: FAST,
        },
    },
    ItemDef {
        id: "gps_altitude",
        label: "GPS altitude",
        source: Source::Telemetry {
            channels: &[
                ("GPS_NAV", None, 2),
                ("GPS_DATA", None, 2),
                ("GPS", None, 2),
                ("ROCKET_GPS", None, 2),
            ],
            quantity: Quantity::Length,
            precision: 0,
            stale_after_ms: 30_000,
        },
    },
    ItemDef {
        id: "gps_sats",
        label: "GPS satellites",
        source: Source::Telemetry {
            channels: &[("GPS_SATELLITE_NUMBER", None, 0)],
            quantity: Quantity::Count,
            precision: 0,
            stale_after_ms: 30_000,
        },
    },
    ItemDef {
        id: "rocket_fix_age",
        label: "Rocket fix age",
        source: Source::RocketFixAge,
    },
    ItemDef {
        id: "tank_pressure",
        label: "Ox tank pressure",
        source: Source::Telemetry {
            channels: &[("OX_TANK_PRESSURE", None, 0)],
            quantity: Quantity::Pressure("psi"),
            precision: 0,
            stale_after_ms: FAST,
        },
    },
    ItemDef {
        id: "chamber_pressure",
        label: "Chamber pressure",
        source: Source::Telemetry {
            channels: &[("COMBUSTION_CHAMBER_PRESSURE", None, 0)],
            quantity: Quantity::Pressure("psig"),
            precision: 0,
            stale_after_ms: FAST,
        },
    },
    ItemDef {
        id: "loadcell_mass",
        label: "Load cell mass",
        source: Source::Telemetry {
            channels: &[("LOADCELL_WEIGHT_KG", None, 0)],
            quantity: Quantity::Mass,
            precision: 1,
            stale_after_ms: FAST,
        },
    },
    ItemDef {
        id: "fill_percent",
        label: "Fill level",
        source: Source::Telemetry {
            channels: &[("LOADCELL_FILL_PERCENT", None, 0)],
            quantity: Quantity::Percent,
            precision: 0,
            stale_after_ms: FAST,
        },
    },
    ItemDef {
        id: "station_link",
        label: "Station link",
        source: Source::StationLink,
    },
    ItemDef {
        id: "boards",
        label: "Boards seen",
        source: Source::Boards,
    },
    ItemDef {
        id: "av_battery",
        label: "AV battery",
        source: Source::Telemetry {
            channels: &[("BATTERY_VOLTAGE", Some("PB"), 0)],
            quantity: Quantity::Voltage,
            precision: 2,
            stale_after_ms: 30_000,
        },
    },
];

/// Compass targets in the phone's order.
const TARGETS: &[(&str, &str)] = &[
    ("rocket", "Rocket"),
    ("ground_station", "Ground station"),
    ("rrls", "RRLS"),
];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Station {
    pub name: &'static str,
    pub role: &'static str,
    pub link: &'static str,
    pub address: String,
    pub telemetry_age_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Clock {
    pub kind: &'static str,
    pub ms: i64,
}

/// A telemetry item's text past its stale limit (the UI's sensor rule,
/// `sensor_freshness::NO_DATA_TEXT`).
pub const NO_DATA_TEXT: &str = "No data";

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ItemValue {
    pub label: &'static str,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    pub unit: &'static str,
    pub age_ms: Option<i64>,
    pub stale: bool,
    pub level: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<Clock>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Target {
    pub id: &'static str,
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub alt_m: Option<f64>,
    pub age_ms: i64,
    pub stale: bool,
    pub source: String,
    pub fallback: bool,
    /// A prediction (the loss-of-signal drift), not a fix.
    pub predicted: bool,
    /// The rocket's heading (compass degrees) for its arrow: the FC's
    /// attitude (crate::vehicle_attitude), else a GPS course; absent
    /// without either (the watch draws a plain dot).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading_deg: Option<f64>,
    /// Where the heading comes from: `attitude` or `gps_course`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading_source: Option<&'static str>,
}

/// Same keys as the phone's snapshot; the watch takes pages, settings and
/// the catalog from the phone's last snapshot.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Status {
    pub v: u32,
    /// Server time (ms) of this status; the watch orders direct statuses by it.
    pub seq: i64,
    pub mode: &'static str,
    pub source: &'static str,
    pub station: Station,
    pub items: BTreeMap<&'static str, ItemValue>,
    pub targets: Vec<Target>,
    pub actions: BTreeMap<String, ActionState>,
    pub link_timeout_s: u64,
    /// The motor prediction's numbers (`motor_prediction` summary: required
    /// impulse and margin, liquid and vapour burn times); absent until the
    /// station has a prediction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub motor: Option<serde_json::Value>,
}

/// One antenna fix as the builder needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct Fix {
    pub lat: f64,
    pub lon: f64,
    pub alt_m: Option<f64>,
    pub age_ms: i64,
    pub stale: bool,
    pub manual: bool,
    pub source: String,
}

/// Everything the status builder reads, gathered from AppState so the
/// builder itself is pure and tested.
pub struct Inputs<'a> {
    pub now_ms: i64,
    pub rrls: bool,
    pub flight_state: String,
    pub clock: Option<Clock>,
    pub boards: Option<(usize, usize)>,
    /// Newest `(value, timestamp_ms)` for `(data_type, sender, index)`.
    pub telemetry: &'a dyn Fn(&str, Option<&str>, usize) -> Option<(f64, i64)>,
    pub fixes: [Option<Fix>; 3],
    /// The rocket's heading and its source (crate::vehicle_attitude::rocket_heading).
    pub rocket_heading: Option<(f64, &'static str)>,
    pub metric: bool,
    pub stale_after_s: i64,
    pub actions: BTreeMap<String, ActionState>,
    /// The layout's `watch_items`: an item listed there reads those channels
    /// instead of its built-in ones.
    pub bindings: &'a [crate::layout::WatchItemBinding],
}

/// One telemetry channel: `(data_type, sender, index)`.
type Channel = (String, Option<String>, usize);

/// A telemetry item's channels: the layout's binding for its id, else the
/// built-in ones. `None` for an item that is not telemetry.
fn item_channels(
    def: &ItemDef,
    bindings: &[crate::layout::WatchItemBinding],
) -> Option<Vec<Channel>> {
    let Source::Telemetry { channels, .. } = def.source else {
        return None;
    };
    Some(match bindings.iter().find(|binding| binding.id == def.id) {
        Some(binding) => binding
            .channels
            .iter()
            .map(|c| (c.data_type.clone(), c.sender_id.clone(), c.index))
            .collect(),
        None => channels
            .iter()
            .map(|(dt, sender, index)| (dt.to_string(), sender.map(str::to_string), *index))
            .collect(),
    })
}

/// Every channel any item reads.
fn wanted_channels(bindings: &[crate::layout::WatchItemBinding]) -> Vec<Channel> {
    let mut wanted: Vec<Channel> = ITEMS
        .iter()
        .filter_map(|item| item_channels(item, bindings))
        .flatten()
        .collect();
    wanted.sort();
    wanted.dedup();
    wanted
}

pub use flight_predictor::geo::format_age;

fn fmt_number(value: f64, precision: usize) -> String {
    let text = format!("{value:.precision$}");
    if text
        .trim_start_matches('-')
        .chars()
        .all(|c| c == '0' || c == '.')
    {
        text.trim_start_matches('-').to_string()
    } else {
        text
    }
}

/// The launch clock with no clock received (and an idle clock without a
/// countdown length): dashes, as the phone's header shows them.
pub const CLOCK_UNKNOWN_TEXT: &str = "T- --:--";

/// The T-clock item's text: `T- 00:10` idle (the countdown length a Launch
/// starts), `T- mm:ss` counting down, `T+ mm:ss` from T-0, in whole seconds
/// like the phone's header (`launch_clock_display`).
fn clock_text(clock: &Clock) -> String {
    let magnitude = clock.ms.max(0).unsigned_abs();
    match clock.kind {
        "tminus" => crate::tclock::format_tclock(true, magnitude, 0),
        "tplus" => crate::tclock::format_tclock(false, magnitude, 0),
        _ if clock.ms > 0 => crate::tclock::format_tclock(true, magnitude, 0),
        _ => CLOCK_UNKNOWN_TEXT.into(),
    }
}

fn unknown(label: &'static str) -> ItemValue {
    ItemValue {
        label,
        text: "--".into(),
        value: None,
        unit: "",
        age_ms: None,
        stale: false,
        level: "unknown",
        clock: None,
    }
}

fn targets(input: &Inputs<'_>) -> Vec<Target> {
    let stale_after_ms = input.stale_after_s.max(1) * 1000;
    TARGETS
        .iter()
        .zip(input.fixes.iter())
        .filter_map(|((id, label), fix)| {
            let fix = fix.as_ref()?;
            if !crate::geo_valid::valid_lat_lon(fix.lat, fix.lon) {
                return None;
            }
            let age_ms = if fix.manual { 0 } else { fix.age_ms.max(0) };
            Some(Target {
                id,
                label: if fix.manual {
                    format!("{label} (saved)")
                } else {
                    label.to_string()
                },
                lat: fix.lat,
                lon: fix.lon,
                alt_m: fix.alt_m.filter(|a| a.is_finite()),
                age_ms,
                stale: !fix.manual && (fix.stale || age_ms > stale_after_ms),
                source: if fix.source.is_empty() {
                    label.to_string()
                } else {
                    fix.source.clone()
                },
                fallback: fix.manual,
                predicted: false,
                // A live rocket only: a saved position has no attitude.
                heading_deg: input
                    .rocket_heading
                    .filter(|_| *id == "rocket" && !fix.manual)
                    .map(|(deg, _)| deg),
                heading_source: input
                    .rocket_heading
                    .filter(|_| *id == "rocket" && !fix.manual)
                    .map(|(_, source)| source),
            })
        })
        .collect()
}

fn newest_telemetry_ms(input: &Inputs<'_>) -> Option<i64> {
    wanted_channels(input.bindings)
        .iter()
        .filter_map(|(dt, sender, index)| {
            (input.telemetry)(dt, sender.as_deref(), *index).map(|(_, t)| t)
        })
        .max()
}

fn item_value(
    def: &ItemDef,
    input: &Inputs<'_>,
    telemetry_age: Option<i64>,
    rocket: Option<&Target>,
) -> ItemValue {
    match def.source {
        // A GPS altitude without a live rocket fix (a no-fix receiver sends
        // zeros) is no altitude.
        Source::Telemetry { .. }
            if def.id == "gps_altitude" && !rocket.is_some_and(|t| !t.fallback) =>
        {
            ItemValue {
                text: crate::geo_valid::NO_FIX_TEXT.into(),
                ..unknown(def.label)
            }
        }
        Source::FlightState if input.flight_state.is_empty() => unknown(def.label),
        Source::FlightState => ItemValue {
            text: input.flight_state.clone(),
            level: "normal",
            age_ms: Some(0),
            ..unknown(def.label)
        },
        Source::LaunchClock => match &input.clock {
            Some(clock) => ItemValue {
                text: clock_text(clock),
                level: "normal",
                age_ms: Some(0),
                clock: Some(clock.clone()),
                ..unknown(def.label)
            },
            None => ItemValue {
                text: CLOCK_UNKNOWN_TEXT.into(),
                ..unknown(def.label)
            },
        },
        // The watch reached the station itself, so the link is up.
        Source::StationLink => ItemValue {
            text: match telemetry_age {
                Some(age) => format!("OK · {}", format_age(age)),
                None => "OK".into(),
            },
            level: "normal",
            age_ms: Some(0),
            ..unknown(def.label)
        },
        Source::Boards => match input.boards {
            Some((seen, total)) if total > 0 => ItemValue {
                text: format!("{seen}/{total}"),
                value: Some(seen as f64),
                level: if seen == total { "normal" } else { "warn" },
                age_ms: Some(0),
                ..unknown(def.label)
            },
            _ => unknown(def.label),
        },
        Source::RocketFixAge => match rocket {
            Some(t) => ItemValue {
                text: format_age(t.age_ms),
                value: Some(t.age_ms as f64 / 1000.0),
                unit: "s",
                age_ms: Some(t.age_ms),
                stale: t.stale,
                level: if t.stale { "warn" } else { "normal" },
                ..unknown(def.label)
            },
            None => unknown(def.label),
        },
        Source::Telemetry {
            quantity,
            precision,
            stale_after_ms,
            ..
        } => {
            let channels = item_channels(def, input.bindings).unwrap_or_default();
            let newest = channels
                .iter()
                .filter_map(|(dt, sender, index)| (input.telemetry)(dt, sender.as_deref(), *index))
                .filter(|(v, _)| v.is_finite())
                .max_by_key(|(_, at)| *at);
            let Some((raw, at)) = newest else {
                return unknown(def.label);
            };
            let (value, unit) = quantity.display(raw, input.metric);
            let age = input.now_ms.saturating_sub(at).max(0);
            let stale = age > stale_after_ms;
            if stale {
                // The shared sensor rule: past its stale limit a reading is
                // no data, never a number; its age stays.
                return ItemValue {
                    label: def.label,
                    text: NO_DATA_TEXT.into(),
                    value: None,
                    unit: "",
                    age_ms: Some(age),
                    stale,
                    level: "warn",
                    clock: None,
                };
            }
            ItemValue {
                label: def.label,
                text: fmt_number(
                    value,
                    if quantity == Quantity::Count {
                        0
                    } else {
                        precision
                    },
                ),
                value: Some(value),
                unit,
                age_ms: Some(age),
                stale,
                level: if stale { "warn" } else { "normal" },
                clock: None,
            }
        }
    }
}

pub fn build_status(input: &Inputs<'_>) -> Status {
    let targets = targets(input);
    let telemetry_age = newest_telemetry_ms(input).map(|t| input.now_ms.saturating_sub(t).max(0));
    let rocket = targets.iter().find(|t| t.id == "rocket");
    let items = ITEMS
        .iter()
        .map(|def| (def.id, item_value(def, input, telemetry_age, rocket)))
        .collect();
    Status {
        v: PROTOCOL_VERSION,
        seq: input.now_ms,
        mode: "live",
        source: "direct",
        station: Station {
            name: if input.rrls { "RRLS" } else { "GroundStation" },
            role: if input.rrls { "rrls" } else { "primary" },
            link: "connected",
            address: String::new(),
            telemetry_age_ms: telemetry_age,
        },
        items,
        targets,
        actions: input.actions.clone(),
        link_timeout_s: LINK_TIMEOUT_S,
        motor: None,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StatusQuery {
    /// `metric` (default) or `imperial`.
    units: Option<String>,
    /// Comma-separated commands on the watch's pages.
    actions: Option<String>,
    /// Compass staleness threshold the watch uses (5–600 s).
    stale_after_s: Option<i64>,
}

fn launch_clock(msg: &crate::telemetry_db::LaunchClockMsg, now_ms: i64) -> Option<Clock> {
    use crate::telemetry_db::LaunchClockKind;
    Some(match msg.kind {
        // Idle: `ms` is the countdown length the next Launch runs, so the
        // watch shows `T- 00:10` while the station waits (as the UI header).
        LaunchClockKind::Idle => Clock {
            kind: "idle",
            ms: msg
                .duration_ms
                .filter(|ms| *ms > 0)
                .unwrap_or(crate::state::LAUNCH_COUNTDOWN_DURATION_MS),
        },
        LaunchClockKind::TMinus => {
            let remaining = match (msg.anchor_timestamp_ms, msg.duration_ms) {
                (Some(anchor), Some(duration)) => {
                    duration.saturating_sub(now_ms.saturating_sub(anchor))
                }
                (Some(anchor), None) => anchor.saturating_sub(now_ms),
                (None, Some(duration)) => duration,
                (None, None) => return None,
            };
            Clock {
                kind: "tminus",
                ms: remaining.max(0),
            }
        }
        LaunchClockKind::TPlus => {
            let elapsed = match (msg.anchor_timestamp_ms, msg.duration_ms) {
                (None, Some(elapsed)) => elapsed.max(0),
                (Some(anchor), _) if anchor <= now_ms.saturating_add(1_000) => {
                    now_ms.saturating_sub(anchor).max(0)
                }
                _ => 0,
            };
            Clock {
                kind: "tplus",
                ms: elapsed,
            }
        }
    })
}

/// Newest value of each requested channel from the live telemetry cache
/// (newest rows last), in one reverse pass.
fn latest_values(
    rows: &std::collections::VecDeque<crate::types::TelemetryRow>,
    bindings: &[crate::layout::WatchItemBinding],
) -> BTreeMap<Channel, (f64, i64)> {
    let wanted = wanted_channels(bindings);
    let mut found = BTreeMap::new();
    for row in rows.iter().rev() {
        for key in &wanted {
            let (dt, sender, index) = key;
            if row.data_type != *dt || sender.as_ref().is_some_and(|s| *s != row.sender_id) {
                continue;
            }
            if found.contains_key(key) {
                continue;
            }
            if let Some(Some(value)) = row.values.get(*index) {
                found.insert(key.clone(), (*value as f64, row.timestamp_ms));
            }
        }
        if found.len() == wanted.len() {
            break;
        }
    }
    found
}

fn fix(f: &crate::antenna::Fix) -> Fix {
    Fix {
        lat: f.latitude,
        lon: f.longitude,
        alt_m: f.altitude_m,
        age_ms: f.age_ms as i64,
        stale: f.stale,
        manual: f.manual,
        source: f.source.clone(),
    }
}

async fn get_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<StatusQuery>,
) -> Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let now_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let phase = crate::mission_phase::refresh(&state);
    let flight_state = match phase.detail.as_deref().filter(|d| !d.is_empty()) {
        Some(detail) => format!("{} · {detail}", phase.label),
        None => phase.label.clone(),
    };
    let clock = launch_clock(&state.launch_clock_presentation_snapshot(), now_ms);
    let boards = {
        let list = state.board_status_snapshot(now_ms.max(0) as u64).boards;
        (!list.is_empty()).then(|| (list.iter().filter(|b| b.seen).count(), list.len()))
    };
    let bindings = crate::layout::load_layout()
        .map(|layout| layout.watch_items)
        .unwrap_or_default();
    let values = latest_values(&state.recent_telemetry_cache.lock().unwrap(), &bindings);
    let telemetry = move |dt: &str, sender: Option<&str>, index: usize| {
        values
            .get(&(dt.to_string(), sender.map(str::to_string), index))
            .copied()
    };
    let antenna = crate::antenna::snapshot();
    crate::sequences::refresh_action_policy_now(&state);
    let policy = state.action_policy_snapshot();
    // Only commands this token may send are reported.
    let actions = query
        .actions
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|cmd| {
            !cmd.is_empty() && command_watch_eligible(cmd) && principal.allows_command_name(cmd)
        })
        .take(crate::auth::MAX_WATCH_COMMANDS)
        .map(|cmd| (cmd.to_string(), action_state(cmd, &policy)))
        .collect();
    let input = Inputs {
        now_ms,
        rrls: crate::rrls::is_rrls(),
        flight_state,
        clock,
        boards,
        telemetry: &telemetry,
        fixes: [
            antenna.rocket.as_ref().map(fix),
            antenna.ground_station.as_ref().map(fix),
            antenna.rrls.as_ref().map(fix),
        ],
        rocket_heading: crate::vehicle_attitude::rocket_heading(now_ms),
        metric: query.units.as_deref() != Some("imperial"),
        stale_after_s: query.stale_after_s.unwrap_or(30).clamp(5, 600),
        actions,
        bindings: &bindings,
    };
    let mut status = build_status(&input);
    status.motor = crate::motor_prediction::watch_summary();
    if let Some((lat, lon, alt, age_ms)) = crate::los_predict::watch_target()
        .filter(|(lat, lon, _, _)| crate::geo_valid::valid_lat_lon(*lat, *lon))
    {
        status.targets.push(Target {
            id: "rocket_predicted",
            label: crate::los_predict::LABEL.to_string(),
            lat,
            lon,
            alt_m: Some(alt),
            age_ms,
            stale: false,
            source: "Prediction".into(),
            fallback: false,
            predicted: true,
            heading_deg: None,
            heading_source: None,
        });
    } else if !matches!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Landed | crate::types::FlightState::Recovery
    ) && let Some((lat, lon, alt, applied_ms)) =
        crate::apogee_planner::predicted_landing(&state)
            .filter(|(lat, lon, _, _)| crate::geo_valid::valid_lat_lon(*lat, *lon))
    {
        // Before and during a flight with signal: the applied plan's predicted landing.
        status.targets.push(Target {
            id: "landing_planned",
            label: "Planned landing (prediction)".to_string(),
            lat,
            lon,
            alt_m: Some(alt),
            age_ms: (now_ms - applied_ms).max(0),
            stale: false,
            source: "Apogee plan".into(),
            fallback: false,
            predicted: true,
            heading_deg: None,
            heading_source: None,
        });
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(status),
    )
        .into_response()
}

#[cfg(test)]
mod tests;
