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

async fn principal(state: &Arc<AppState>, headers: &HeaderMap) -> Result<AuthPrincipal, Response> {
    let principal = crate::web::authorize_headers(state, headers, Permission::ViewData).await?;
    require_delete(&principal)?;
    Ok(principal)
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

async fn preview(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(response) = principal(&state, &headers).await {
        return response;
    }
    let body = match parse(&body) {
        Ok(b) => b,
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
    let at_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let (who, root) = (user.clone(), ctx.root.clone());
    let results = tokio::task::spawn_blocking(move || {
        let results = execute(&ctx, &items, flags);
        let entries: Vec<AuditEntry> = results
            .iter()
            .map(|p| AuditEntry {
                at_ms,
                user: who.clone(),
                device: device.clone(),
                kind: p.kind.clone(),
                id: p.id.clone(),
                label: p.label.clone(),
                bytes: p.bytes,
                files: p.files.len(),
                result: p.status.into(),
                protected_confirmed: flags.protected,
                accepted_fire_confirmed: flags.accepted_fire,
                detail: p.refusal.clone(),
            })
            .collect();
        if let Err(error) = append_audit(&root, &entries) {
            log::warn!("data delete: audit not written: {error}");
        }
        results
    })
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
    let principal = match principal(&state, &headers).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    let body = match parse(&body) {
        Ok(b) => b,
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
    if let Err(response) = principal(&state, &headers).await {
        return response;
    }
    let root = crate::recording_export::directory(&state);
    let entries = tokio::task::spawn_blocking(move || read_audit(&root, 500))
        .await
        .unwrap_or_default();
    no_store(json!({ "entries": entries }))
}

/// The older single-recording routes (`DELETE /api/recordings/{id}`,
/// `POST /api/recordings/{id}/delete`, query `protected=1`,
/// `accepted_fire=1`): the same checks, one item.
pub(crate) async fn delete_one_recording(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    id: String,
    flags: Flags,
) -> Response {
    let principal = match principal(state, headers).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    let device = device(&Body::default(), headers);
    let item = ItemRef {
        kind: RECORDING.into(),
        id: id.clone(),
    };
    let Some(result) = run(state, &principal, device, vec![item], flags)
        .await
        .into_iter()
        .next()
    else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Not deleted.");
    };
    match result.status {
        "deleted" => Json(json!({"deleted": id, "bytes": result.bytes})).into_response(),
        "not_found" => error(
            StatusCode::NOT_FOUND,
            "Recording not found. Refresh the list.",
        ),
        "refused" if crate::recording_store::RecordingId::parse(&id).is_none() => {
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
