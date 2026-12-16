//! The motor prediction settings: the grain (and, with FlightForge, its
//! motor), served as a generic list of choices (docs/motor-provider.md).
//!
//! `GET /api/station/motor-prediction` (ViewData) and `PUT` with
//! `{expected_revision, values: {id: value|null}}` (SendCommands). A value
//! must be one of the choices offered now; `null` clears it. Nothing here
//! sends a command or changes anything but this file: a checklist only
//! shows the grain, it is set here.
use super::{FLIGHTFORGE, Offer, Setup};
use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const PATH: &str = "/api/station/motor-prediction";
pub const GRAIN: &str = "motor_grain";
pub const FLIGHTFORGE_MOTOR: &str = "flightforge_motor";
const FILE: &str = "motor_prediction_settings.json";
const MAX_BODY_BYTES: usize = 4 * 1024;
const AUDIT_LIMIT: usize = 100;
pub const SECTION: &str = "mission";
pub const GROUP: &str = "Motor prediction";

/// The saved choices (None: not set).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Chosen {
    #[serde(default)]
    pub grain: Option<String>,
    #[serde(default)]
    pub flightforge_motor: Option<String>,
}

impl Chosen {
    fn get(&self, id: &str) -> Option<&String> {
        match id {
            GRAIN => self.grain.as_ref(),
            _ => self.flightforge_motor.as_ref(),
        }
    }
    fn slot(&mut self, id: &str) -> &mut Option<String> {
        match id {
            GRAIN => &mut self.grain,
            _ => &mut self.flightforge_motor,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub at_ms: i64,
    pub by: String,
    pub id: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    chosen: Chosen,
    #[serde(default)]
    updated_at_ms: BTreeMap<String, i64>,
    #[serde(default)]
    updated_by: BTreeMap<String, String>,
    #[serde(default)]
    audit: Vec<AuditEntry>,
}

#[derive(Default)]
struct Inner {
    file: File,
    dir: Option<PathBuf>,
}

#[cfg(not(test))]
static STORE: Mutex<Option<Inner>> = Mutex::new(None);
#[cfg(test)]
thread_local! {
    static STORE: Mutex<Option<Inner>> = const { Mutex::new(None) };
}

fn with<T>(f: impl FnOnce(&mut Inner) -> T) -> T {
    #[cfg(not(test))]
    {
        let mut guard = STORE.lock().unwrap_or_else(|e| e.into_inner());
        f(guard.get_or_insert_with(Inner::default))
    }
    #[cfg(test)]
    STORE.with(|s| {
        let mut guard = s.lock().unwrap_or_else(|e| e.into_inner());
        f(guard.get_or_insert_with(Inner::default))
    })
}

/// The saved choices now.
pub fn chosen() -> Chosen {
    with(|i| i.file.chosen.clone())
}

/// Reads the saved file from the station's data directory (beside the
/// station database). An unreadable file is logged and ignored.
pub fn load(dir: PathBuf) {
    let path = dir.join(FILE);
    let file = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            log::warn!("Ignoring unreadable {} ({e}).", path.display());
            File::default()
        }),
        Err(_) => File::default(),
    };
    with(|i| {
        i.file = file;
        i.dir = Some(dir);
    });
}

fn save(inner: &Inner) -> std::io::Result<()> {
    use std::io::Write;
    let Some(dir) = &inner.dir else {
        return Ok(());
    };
    std::fs::create_dir_all(dir)?;
    let path = dir.join(FILE);
    let tmp = path.with_extension("pending");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(&inner.file).unwrap_or_default())?;
    f.sync_all()?;
    std::fs::rename(&tmp, &path)
}

/// One choice as served: `disabled` options carry the reason.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub disabled: bool,
    pub reason: Option<String>,
}

/// The choices of a setting for this offer and the saved values.
pub fn choices(offer: &Offer, chosen: &Chosen, id: &str) -> Vec<Choice> {
    if id == FLIGHTFORGE_MOTOR {
        return offer
            .motors
            .iter()
            .map(|m| Choice {
                value: m.file.name.clone(),
                label: if m.purpose.is_empty() {
                    m.file.name.clone()
                } else {
                    format!("{} ({})", m.file.name, m.purpose)
                },
                disabled: m.problem.is_some(),
                reason: m.problem.clone(),
            })
            .collect();
    }
    let Ok(motor) = super::resolve_motor(offer, chosen.flightforge_motor.as_deref()) else {
        return Vec::new();
    };
    motor
        .grains
        .iter()
        .map(|g| Choice {
            value: g.clone(),
            label: if motor.grain_default.as_deref() == Some(g) {
                format!("{g} (the motor file's default)")
            } else {
                g.clone()
            },
            disabled: false,
            reason: None,
        })
        .collect()
}

/// The ids served for an offer: the FlightForge motor only with FlightForge.
pub fn ids(offer: &Offer) -> Vec<&'static str> {
    if offer.provider == FLIGHTFORGE {
        vec![FLIGHTFORGE_MOTOR, GRAIN]
    } else {
        vec![GRAIN]
    }
}

fn label(id: &str) -> &'static str {
    match id {
        GRAIN => "Motor grain",
        _ => "FlightForge motor",
    }
}

fn help(id: &str) -> &'static str {
    match id {
        GRAIN => {
            "The grain the motor prediction burns: the burn report's Predicted column, the live motor prediction and the reruns of saved fires. The list is the grains the motor file defines. Unset, the motor file's own default is used; a motor file without one refuses the prediction and says why. A saved fire that names its grain is rerun with that grain. The pre-fire checklist shows this value; nothing else reads it and it sends no command."
        }
        _ => {
            "The FlightForge motor folder the prediction uses (FlightForge's data folder, motors/NAME). Unset with exactly one motor there, that one is used."
        }
    }
}

/// The list as served, with the provider and the setup a prediction uses now.
pub fn view(offer: &Offer, principal: Option<&AuthPrincipal>) -> Value {
    let editable = principal.is_some_and(|p| p.permissions.allows(Permission::SendCommands));
    with(|i| {
        let c = &i.file.chosen;
        let settings: Vec<Value> = ids(offer)
            .into_iter()
            .map(|id| {
                json!({
                    "id": id,
                    "label": label(id),
                    "section": SECTION,
                    "group": GROUP,
                    "type": "select",
                    "options": choices(offer, c, id),
                    "value": c.get(id),
                    "default": null,
                    "configured": c.get(id).is_some(),
                    "help": help(id),
                    "edit_permission": "send_commands",
                    "editable": editable,
                    "updated_at_ms": i.file.updated_at_ms.get(id),
                    "updated_by": i.file.updated_by.get(id),
                })
            })
            .collect();
        let setup: Setup = super::setup_for(offer, c, None);
        json!({
            "version": 1,
            "revision": i.file.revision,
            "provider": {
                "id": offer.provider,
                "label": offer.label,
                "inactive_reason": offer.inactive_reason,
                "program_version": offer.program_version,
                "program_commit": offer.program_commit,
                "program_release": offer.program_release,
                "api_version": offer.api_version,
                "unavailable": offer.unavailable,
            },
            "settings": settings,
            "setup": setup,
        })
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    expected_revision: u64,
    values: BTreeMap<String, Option<String>>,
}

/// Validates and applies one update against the choices offered now.
pub fn update(
    offer: &Offer,
    principal: &AuthPrincipal,
    body: &[u8],
    now_ms: i64,
) -> Result<Vec<AuditEntry>, (StatusCode, String)> {
    if body.len() > MAX_BODY_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "Request too large".into()));
    }
    if !principal.permissions.allows(Permission::SendCommands) {
        return Err((
            StatusCode::FORBIDDEN,
            "Changing the motor prediction settings requires command permission.".into(),
        ));
    }
    let u: Update = serde_json::from_slice(body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid motor prediction settings: {e}"),
        )
    })?;
    if u.values.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "No setting to change".into()));
    }
    let served = ids(offer);
    let actor = principal
        .username
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "anonymous".into());
    with(|i| {
        if i.file.revision != u.expected_revision {
            return Err((
                StatusCode::CONFLICT,
                "The motor prediction settings changed since they were read. Reload and try again."
                    .into(),
            ));
        }
        let mut next = i.file.chosen.clone();
        // The motor first: the grains offered depend on it.
        let mut order: Vec<_> = u.values.iter().collect();
        order.sort_by_key(|(id, _)| id.as_str() != FLIGHTFORGE_MOTOR);
        for (id, value) in order {
            let Some(id) = served.iter().find(|s| **s == id.as_str()) else {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("Unknown motor prediction setting {id}"),
                ));
            };
            if let Some(v) = value {
                let options = choices(offer, &next, id);
                match options.iter().find(|c| &c.value == v) {
                    Some(c) if c.disabled => {
                        return Err((
                            StatusCode::UNPROCESSABLE_ENTITY,
                            format!(
                                "{} {v} cannot be chosen: {}",
                                label(id),
                                c.reason.clone().unwrap_or_default()
                            ),
                        ));
                    }
                    Some(_) => {}
                    None => {
                        let list: Vec<&str> = options.iter().map(|c| c.value.as_str()).collect();
                        return Err((
                            StatusCode::UNPROCESSABLE_ENTITY,
                            format!(
                                "{} {v} is not offered (choose one of: {}).",
                                label(id),
                                if list.is_empty() {
                                    "none".into()
                                } else {
                                    list.join(", ")
                                }
                            ),
                        ));
                    }
                }
            }
            *next.slot(id) = value.clone();
        }
        let mut entries = Vec::new();
        for id in [FLIGHTFORGE_MOTOR, GRAIN] {
            let (from, to) = (i.file.chosen.get(id).cloned(), next.get(id).cloned());
            if from != to {
                entries.push(AuditEntry {
                    at_ms: now_ms,
                    by: actor.clone(),
                    id: id.into(),
                    from,
                    to,
                });
            }
        }
        if entries.is_empty() {
            return Ok(entries);
        }
        let before = i.file.clone();
        i.file.chosen = next;
        i.file.revision += 1;
        for e in &entries {
            i.file.updated_at_ms.insert(e.id.clone(), now_ms);
            i.file.updated_by.insert(e.id.clone(), actor.clone());
        }
        i.file.audit.extend(entries.iter().cloned());
        let excess = i.file.audit.len().saturating_sub(AUDIT_LIMIT);
        i.file.audit.drain(..excess);
        if let Err(e) = save(i) {
            i.file = before;
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Motor prediction settings were not saved: {e}"),
            ));
        }
        Ok(entries)
    })
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(PATH, get(get_view).put(put_view))
}

fn no_store(v: Value) -> Response {
    ([(axum::http::header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
}

async fn offer_now() -> Offer {
    tokio::task::spawn_blocking(super::status)
        .await
        .unwrap_or_else(|_| super::builtin::offer(Some("The provider check failed.".into())))
}

async fn get_view(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => no_store(view(&offer_now().await, Some(&p))),
        Err(r) => r,
    }
}

async fn put_view(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    let offer = offer_now().await;
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    match update(&offer, &principal, &body, now) {
        Ok(entries) => {
            if !entries.is_empty() {
                let text = format!(
                    "Motor prediction settings changed by {}: {}.",
                    entries[0].by,
                    entries
                        .iter()
                        .map(|e| format!(
                            "{} {} -> {}",
                            label(&e.id),
                            e.from.as_deref().unwrap_or("not set"),
                            e.to.as_deref().unwrap_or("not set")
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                log::info!("{text}");
                crate::web::persist_message_db_only(&state, text);
            }
            no_store(view(&offer, Some(&principal)))
        }
        Err((status, text)) => {
            let mut body = json!({"error": text});
            if status == StatusCode::CONFLICT {
                body["current"] = view(&offer, Some(&principal));
            }
            (status, Json(body)).into_response()
        }
    }
}
