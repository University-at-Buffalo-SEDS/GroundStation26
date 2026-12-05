//! `GET`/`PUT /api/simulator/settings` and `PUT /api/simulator/manual_weather`.
use super::*;
use crate::auth::Permission;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use std::sync::Arc;

const MAX_BODY_BYTES: usize = 32 * 1024;

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(PATH, get(get_settings).put(put_settings))
        .route(MANUAL_PATH, put(put_manual))
}

fn no_store(value: Value) -> Response {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(value),
    )
        .into_response()
}

fn refusal(
    state: &AppState,
    principal: &AuthPrincipal,
    status: StatusCode,
    text: String,
) -> Response {
    let mut body = json!({"error": text});
    if status == StatusCode::CONFLICT {
        body["current"] = view(state, Some(principal));
    }
    (status, Json(body)).into_response()
}

fn actor(p: &AuthPrincipal) -> String {
    p.username.clone().unwrap_or_else(|| "unknown".into())
}

async fn get_settings(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => no_store(view(&state, Some(&p))),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    expected_revision: u64,
    values: BTreeMap<String, Value>,
}

/// Applies a settings update; returns what changed, in words.
pub(crate) fn update(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
) -> Result<Vec<String>, (StatusCode, String)> {
    if body.len() > MAX_BODY_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "Request too large.".into()));
    }
    let u: Update = serde_json::from_slice(body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Expected {{expected_revision, values}}: {e}"),
        )
    })?;
    // Validate everything first: one bad value refuses the whole request.
    let mut changes: Vec<(&'static Definition, Option<Value>)> = Vec::new();
    for (id, value) in &u.values {
        let d = definition(id).ok_or((
            StatusCode::BAD_REQUEST,
            format!("Unknown simulator setting {id}."),
        ))?;
        let v = if value.is_null() {
            None
        } else {
            Some(validate(d, value).map_err(|e| (StatusCode::BAD_REQUEST, e))?)
        };
        changes.push((d, v));
    }
    let now = now_ms();
    let by = actor(principal);
    let mut inner = rt(state).inner.lock().unwrap();
    if u.expected_revision != inner.file.revision {
        return Err((
            StatusCode::CONFLICT,
            "The simulator settings changed since you loaded them; reload and try again.".into(),
        ));
    }
    let mut file = inner.file.clone();
    let mut words = Vec::new();
    for (d, v) in changes {
        let before = file.values.get(d.id).map(|s| s.value.clone());
        match v {
            None => {
                if file.values.remove(d.id).is_some() {
                    words.push(format!("{} back to its default", d.label));
                }
            }
            Some(v) if before.as_ref() != Some(&v) => {
                words.push(format!("{} = {}", d.label, v));
                file.values.insert(
                    d.id.to_string(),
                    Saved {
                        value: v,
                        updated_at_ms: now,
                        updated_by: by.clone(),
                    },
                );
            }
            Some(_) => {}
        }
    }
    if words.is_empty() {
        return Ok(words);
    }
    file.revision += 1;
    if let Some(dir) = inner.dir.clone() {
        write_json(&dir, SETTINGS_FILE, &file).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("The simulator settings were not saved: {e}"),
            )
        })?;
    }
    // A source switched on is fetched at once.
    if u.values.contains_key(SOURCE_PROVIDER) {
        inner.provider.next_surface_ms = 0;
        inner.provider.next_aloft_ms = 0;
        inner.provider.meta_checked_ms = None;
    }
    inner.file = file;
    Ok(words)
}

async fn put_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::SimulatorSettings)
        .await
    {
        Ok(p) => p,
        Err(r) => return r,
    };
    match update(&state, &p, &body) {
        Ok(words) => {
            if !words.is_empty() {
                crate::web::persist_message_db_only(
                    &state,
                    format!(
                        "Simulator settings changed by {}: {}.",
                        actor(&p),
                        words.join(", ")
                    ),
                );
            }
            no_store(view(&state, Some(&p)))
        }
        Err((status, text)) => refusal(&state, &p, status, text),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualUpdate {
    expected_revision: u64,
    /// The entry (its `entered_ms`/`entered_by` are set by the station), or
    /// null to clear it.
    manual: Option<ManualEntry>,
}

/// Saves or clears the manual entry, stamped with the time and the user.
pub(crate) fn update_manual(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
) -> Result<Option<ManualEntry>, (StatusCode, String)> {
    if body.len() > MAX_BODY_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "Request too large.".into()));
    }
    let u: ManualUpdate = serde_json::from_slice(body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Expected {{expected_revision, manual}}: {e}"),
        )
    })?;
    let entry = match u.manual {
        Some(mut m) => {
            m.validate().map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            m.entered_ms = now_ms();
            m.entered_by = actor(principal);
            m.levels.sort_by(|a, b| a.h_agl_m.total_cmp(&b.h_agl_m));
            Some(m)
        }
        None => None,
    };
    let mut inner = rt(state).inner.lock().unwrap();
    if u.expected_revision != inner.file.revision {
        return Err((
            StatusCode::CONFLICT,
            "The simulator settings changed since you loaded them; reload and try again.".into(),
        ));
    }
    let mut file = inner.file.clone();
    file.manual = entry.clone();
    file.revision += 1;
    if let Some(dir) = inner.dir.clone() {
        write_json(&dir, SETTINGS_FILE, &file).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("The manual weather entry was not saved: {e}"),
            )
        })?;
    }
    inner.file = file;
    Ok(entry)
}

async fn put_manual(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::SimulatorSettings)
        .await
    {
        Ok(p) => p,
        Err(r) => return r,
    };
    match update_manual(&state, &p, &body) {
        Ok(entry) => {
            let text = match &entry {
                Some(m) => format!(
                    "Manual weather entered by {}: surface wind {:.1} m/s from {:.0}°, gust {:.1} m/s, {:.1} °C{}, {} winds-aloft rows.",
                    m.entered_by,
                    m.surface.wind_mps,
                    m.surface.wind_from_deg,
                    m.surface.gust_mps,
                    m.surface.temp_c,
                    m.surface
                        .pressure_hpa
                        .map(|p| format!(", {p:.1} hPa"))
                        .unwrap_or_default(),
                    m.levels.len()
                ),
                None => format!("Manual weather entry cleared by {}.", actor(&p)),
            };
            crate::web::persist_message_db_only(&state, text);
            no_store(view(&state, Some(&p)))
        }
        Err((status, text)) => refusal(&state, &p, status, text),
    }
}
