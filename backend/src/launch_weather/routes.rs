//! `GET`/`PUT /api/launch_weather` and `GET /api/launch_weather/places`.
use super::*;
use crate::auth::Permission;
use axum::{
    Json as AxJson, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use std::sync::Arc;

const MAX_BODY_BYTES: usize = 16 * 1024;

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(PATH, get(get_view).put(put_plan))
        .route(PLACES_PATH, get(get_places))
}

fn no_store(value: Json) -> Response {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        AxJson(value),
    )
        .into_response()
}

async fn get_view(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => no_store(view(&state, Some(&p))),
        Err(r) => r,
    }
}

async fn get_places(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(_) => no_store(places(&state, now_ms())),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    expected_revision: u64,
    /// The plan, or null to clear it.
    plan: Option<Plan>,
}

async fn put_plan(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::SimulatorSettings)
        .await
    {
        Ok(p) => p,
        Err(r) => return r,
    };
    let refuse = |status: StatusCode, text: String| {
        let mut body = json!({"error": text});
        if status == StatusCode::CONFLICT {
            body["current"] = view(&state, Some(&p));
        }
        (status, AxJson(body)).into_response()
    };
    if body.len() > MAX_BODY_BYTES {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "Request too large.".into());
    }
    let u: Update = match serde_json::from_slice(&body) {
        Ok(u) => u,
        Err(e) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                format!("Expected {{expected_revision, plan}}: {e}"),
            );
        }
    };
    if u.expected_revision != rt(&state).inner.lock().unwrap().plan.revision {
        return refuse(
            StatusCode::CONFLICT,
            "The launch plan changed since you loaded it; reload and try again.".into(),
        );
    }
    let text = match &u.plan {
        Some(plan) => format!(
            "Launch weather plan set by {}: {} at {}.",
            p.username.clone().unwrap_or_else(|| "unknown".into()),
            match &plan.site {
                SiteChoice::Saved { saved } => saved.replace('_', " "),
                SiteChoice::Typed {
                    latitude,
                    longitude,
                    altitude_m,
                } => format!("{latitude:.4}, {longitude:.4}, {altitude_m:.0} m"),
            },
            plan.time
        ),
        None => format!(
            "Launch weather plan cleared by {}.",
            p.username.clone().unwrap_or_else(|| "unknown".into())
        ),
    };
    match set_plan(&state, &p, u.plan).await {
        Ok(_) => {
            crate::web::persist_message_db_only(&state, text);
            no_store(view(&state, Some(&p)))
        }
        Err(e) => refuse(StatusCode::BAD_REQUEST, e),
    }
}
