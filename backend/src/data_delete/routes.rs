//! `POST /api/data/delete/preview`, `POST /api/data/delete`,
//! `GET /api/data/delete/audit` (docs/backend-contract.md, "Deleting saved data").
use super::*;
use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use std::sync::Arc;

pub(crate) const PREVIEW_PATH: &str = "/api/data/delete/preview";
pub(crate) const DELETE_PATH: &str = "/api/data/delete";
pub(crate) const AUDIT_PATH: &str = "/api/data/delete/audit";

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(PREVIEW_PATH, post(preview))
        .route(DELETE_PATH, post(delete))
        .route(AUDIT_PATH, get(audit))
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Body {
    pub items: Vec<ItemRef>,
    /// The caller was told which items are protected.
    pub protected: bool,
    /// The caller was told the motor fit uses an item, and the consequence.
    pub accepted_fire: bool,
    /// The device's name, for the audit (else its User-Agent).
    pub device: Option<String>,
}

fn error(status: StatusCode, text: impl Into<String>) -> Response {
    (status, Json(json!({"error": text.into()}))).into_response()
}

fn no_store(value: serde_json::Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

pub(crate) fn ctx(state: &AppState) -> Ctx {
    Ctx {
        root: crate::recording_export::directory(state),
        active_db: state.recording_status_snapshot().db_path.map(PathBuf::from),
    }
}

/// The delete permission: an administrator (`delete_saved_data`).
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API"
)]
pub(crate) fn require_delete(principal: &AuthPrincipal) -> Result<(), Response> {
    if crate::settings_access::Need::Admin.holds(principal) {
        Ok(())
    } else {
        Err(error(
            StatusCode::FORBIDDEN,
            "Deleting saved data needs the delete permission (an administrator).",
        ))
    }
}

/// Audits a refused request: one line per named item (one without an id
/// when none could be read).
pub(crate) fn audit_refused(
    state: &AppState,
    user: &str,
    device: &str,
    items: &[ItemRef],
    result: &str,
    detail: &str,
) {
    let at_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let line = |kind: &str, id: &str| AuditEntry {
        at_ms,
        user: user.into(),
        device: device.into(),
        kind: kind.into(),
        id: id.into(),
        label: String::new(),
        bytes: 0,
        files: 0,
        result: result.into(),
        protected_confirmed: false,
        accepted_fire_confirmed: false,
        detail: Some(detail.chars().take(300).collect()),
    };
    let entries: Vec<AuditEntry> = if items.is_empty() {
        vec![line("", "")]
    } else {
        items
            .iter()
            .take(MAX_ITEMS)
            .map(|i| line(&i.kind, &i.id))
            .collect()
    };
    let root = crate::recording_export::directory(state);
    if let Err(error) = append_audit(&root, &entries) {
        log::warn!("data delete: audit not written: {error}");
    }
}

/// The delete permission, with a refusal audited (`items` as far as known).
async fn principal(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    items: &[ItemRef],
    device: &str,
) -> Result<AuthPrincipal, Response> {
    let principal = match crate::web::authorize_headers(state, headers, Permission::ViewData).await
    {
        Ok(p) => p,
        Err(response) => {
            audit_refused(
                state,
                "not signed in",
                device,
                items,
                "unauthorized",
                "not signed in",
            );
            return Err(response);
        }
    };
    if let Err(response) = require_delete(&principal) {
        let user = principal.username.as_deref().unwrap_or("anonymous");
        audit_refused(
            state,
            user,
            device,
            items,
            "forbidden",
            "no delete permission",
        );
        return Err(response);
    }
    Ok(principal)
}

/// The items of a body that did not parse, as far as they can be read.
fn loose_items(body: &[u8]) -> Vec<ItemRef> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("items").cloned())
        .and_then(|v| serde_json::from_value::<Vec<serde_json::Value>>(v).ok())
        .unwrap_or_default()
        .iter()
        .take(MAX_ITEMS)
        .map(|i| ItemRef {
            kind: i["kind"].as_str().unwrap_or("").chars().take(40).collect(),
            id: i["id"].as_str().unwrap_or("").chars().take(200).collect(),
        })
        .collect()
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API"
)]
fn parse(body: &[u8]) -> Result<Body, Response> {
    let body: Body = serde_json::from_slice(body)
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("Bad request: {e}")))?;
    if body.items.is_empty() || body.items.len() > MAX_ITEMS {
        return Err(error(
            StatusCode::BAD_REQUEST,
            format!("Name 1 to {MAX_ITEMS} items."),
        ));
    }
    Ok(body)
}

fn device(body: &Body, headers: &HeaderMap) -> String {
    let clean = |s: &str, n: usize| -> String {
        s.chars()
            .filter(|c| !c.is_control())
            .take(n)
            .collect::<String>()
            .trim()
            .to_string()
    };
    body.device
        .as_deref()
        .map(|d| clean(d, 80))
        .filter(|d| !d.is_empty())
        .or_else(|| {
            headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(|d| clean(d, 160))
                .filter(|d| !d.is_empty())
        })
        .unwrap_or_else(|| "unknown device".into())
}

/// The permission and the body, each refusal audited.
async fn gate(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    raw: &[u8],
) -> Result<(AuthPrincipal, Body), Response> {
    let items = loose_items(raw);
    let dev = device(&Body::default(), headers);
    let principal = principal(state, headers, &items, &dev).await?;
    match parse(raw) {
        Ok(body) => Ok((principal, body)),
        Err(response) => {
            let user = principal.username.as_deref().unwrap_or("anonymous");
            audit_refused(state, user, &dev, &items, "bad_request", "bad request body");
            Err(response)
        }
    }
}

async fn preview(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let body = match gate(&state, &headers, &body).await {
        Ok((_, b)) => b,
        Err(response) => return response,
    };
    let flags = Flags {
        protected: body.protected,
        accepted_fire: body.accepted_fire,
    };
    let ctx = ctx(&state);
    let items = body.items;
    let plans = tokio::task::spawn_blocking(move || {
        let mut seen: Vec<&ItemRef> = Vec::new();
        let mut out = Vec::new();
        for item in &items {
            if !seen.contains(&item) {
                seen.push(item);
                out.push(plan_item(&ctx, item, flags));
            }
        }
        out
    })
    .await
    .unwrap_or_default();
    let would: Vec<&Plan> = plans
        .iter()
        .filter(|p| p.status == "would_delete")
        .collect();
    let mut needs: Vec<&str> = plans.iter().flat_map(|p| p.needs.clone()).collect();
    needs.sort_unstable();
    needs.dedup();
    no_store(json!({
        "items": plans,
        "would_delete": would.len(),
        "total_bytes": would.iter().map(|p| p.bytes).sum::<u64>(),
        "needs": needs,
    }))
}

/// Deletes the items for `principal` and audits each one.
pub(crate) async fn run(
    state: &Arc<AppState>,
    principal: &AuthPrincipal,
    device: String,
    items: Vec<ItemRef>,
    flags: Flags,
) -> Vec<Plan> {
    let ctx = ctx(state);
    // A replay or export may hold a capture open: let go of it first.
    for item in &items {
        if item.kind == RECORDING
            && let Some(parsed) = crate::recording_store::RecordingId::parse(&item.id)
        {
            let path = ctx.root.join(parsed.relative_path());
            crate::telemetry_db::read_pool::close_for(
                &path.to_string_lossy(),
                std::time::Duration::from_secs(2),
            )
            .await;
        }
    }
    let user = principal
        .username
        .clone()
        .unwrap_or_else(|| "unknown user".into());
    let who = Who {
        user: user.clone(),
        device,
        at_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
    };
    let results = tokio::task::spawn_blocking(move || execute(&ctx, &items, flags, &who))
        .await
        .unwrap_or_default();
    for p in results.iter().filter(|p| p.status == "deleted") {
        let text = format!(
            "{} {} ({}, {} bytes) was deleted by {user}.",
            match p.kind.as_str() {
                RECORDING => "Recording",
                SIM_RUN => "Simulator run",
                _ => "Fire archive record",
            },
            p.id,
            p.label,
            p.bytes
        );
        log::warn!("{text}");
        crate::web::persist_message_db_only(state, text.clone());
        state.add_notification(text);
    }
    results
}

async fn delete(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let (principal, body) = match gate(&state, &headers, &body).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let flags = Flags {
        protected: body.protected,
        accepted_fire: body.accepted_fire,
    };
    let device = device(&body, &headers);
    let results = run(&state, &principal, device, body.items, flags).await;
    let count = |s: &str| results.iter().filter(|p| p.status == s).count();
    no_store(json!({
        "deleted": count("deleted"),
        "bytes_freed": results.iter().filter(|p| p.status == "deleted").map(|p| p.bytes).sum::<u64>(),
        "not_deleted": results.len() - count("deleted"),
        "results": results,
    }))
}

async fn audit(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let dev = device(&Body::default(), &headers);
    if let Err(response) = principal(&state, &headers, &[], &dev).await {
        return response;
    }
    let root = crate::recording_export::directory(&state);
    let entries = tokio::task::spawn_blocking(move || read_audit(&root, 500))
        .await
        .unwrap_or_default();
    no_store(json!({ "entries": entries }))
}

/// One item through the delete checks for the older single-item routes
/// (`DELETE /api/recordings/{id}`, `POST /api/recordings/{id}/delete`,
/// `DELETE /api/sim/runs/{id}`): Ok is the item's result, Err a refusal of
/// the request (401/403).
pub(crate) async fn delete_one(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    kind: &str,
    id: String,
    flags: Flags,
) -> Result<Plan, Response> {
    let item = ItemRef {
        kind: kind.into(),
        id,
    };
    let dev = device(&Body::default(), headers);
    let principal = principal(state, headers, std::slice::from_ref(&item), &dev).await?;
    run(state, &principal, dev, vec![item], flags)
        .await
        .into_iter()
        .next()
        .ok_or_else(|| error(StatusCode::INTERNAL_SERVER_ERROR, "Not deleted."))
}

/// Several items for an older multi-item route (`POST /api/sim/runs/delete`).
pub(crate) async fn delete_many(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    items: Vec<ItemRef>,
    flags: Flags,
) -> Result<Vec<Plan>, Response> {
    let dev = device(&Body::default(), headers);
    let principal = principal(state, headers, &items, &dev).await?;
    Ok(run(state, &principal, dev, items, flags).await)
}

/// An item's result as the older single-item routes answer it: 404 not
/// found, 400 not an id, 500 failed, 409 refused or needing a confirmation
/// (`{error, result}`).
pub(crate) fn refusal_response(result: Plan, valid_id: bool) -> Response {
    match result.status {
        "not_found" => error(StatusCode::NOT_FOUND, "Not found. Refresh the list."),
        "refused" if !valid_id => {
            error(StatusCode::BAD_REQUEST, result.refusal.unwrap_or_default())
        }
        "failed" => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            result.refusal.unwrap_or_default(),
        ),
        _ => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": result
                    .refusal
                    .clone()
                    .or(result.protected_reason.clone())
                    .unwrap_or_default(),
                "result": result,
            })),
        )
            .into_response(),
    }
}

/// The older single-recording routes (query `protected=1`, `accepted_fire=1`).
pub(crate) async fn delete_one_recording(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    id: String,
    flags: Flags,
) -> Response {
    let result = match delete_one(state, headers, RECORDING, id.clone(), flags).await {
        Ok(r) => r,
        Err(response) => return response,
    };
    if result.status == "deleted" {
        return Json(json!({"deleted": id, "bytes": result.bytes})).into_response();
    }
    let valid = crate::recording_store::RecordingId::parse(&id).is_some();
    refusal_response(result, valid)
}
